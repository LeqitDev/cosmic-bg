// SPDX-License-Identifier: MPL-2.0

use crate::{CosmicBg, CosmicBgLayer};

use std::{
    collections::VecDeque,
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

use cosmic_bg_config::{Color, Entry, SamplingMethod, ScalingMode, Source, state::State};
use cosmic_bg_dynamic::DynamicWallpaperManager;
use cosmic_config::CosmicConfigEntry;
use image::{DynamicImage, ImageReader, Limits};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use rand::{rng, seq::SliceRandom};
use sctk::reexports::{
    calloop::{
        self, RegistrationToken,
        timer::{TimeoutAction, Timer},
    },
    client::QueueHandle,
};
use tracing::error;
use walkdir::WalkDir;

// TODO filter images by whether they seem to match dark / light mode
// Alternatively only load from light / dark subdirectories given a directory source when this is active

/// Fallback for a dynamic wallpaper that could not be loaded.
const DYNAMIC_FALLBACK_COLOR: Color = Color::Single([74.0, 78.0, 105.0]);

/// How often a dynamic wallpaper is re-checked when the time of its next
/// transition could not be determined.
const DYNAMIC_POLL_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct Wallpaper {
    pub entry: Entry,
    pub layers: Vec<CosmicBgLayer>,
    pub image_queue: VecDeque<PathBuf>,
    loop_handle: calloop::LoopHandle<'static, CosmicBg>,
    queue_handle: QueueHandle<CosmicBg>,
    current_source: Option<Source>,
    // Cache of source image, if `current_source` is a `Source::Path`
    current_image: Option<image::DynamicImage>,
    // Cache of the last scaled frame as `(source path, width, height, image)`.
    // Avoids re-scaling the same (large) frame to the same size on every draw
    // (e.g. repeated wayland configure events). Invalidated by `clear_image`.
    scaled_image: Option<(PathBuf, u32, u32, image::DynamicImage)>,
    // Cache for dynamic (HEIF/HEIC) wallpapers with multiple frames
    dynamic_manager: Option<DynamicWallpaperManager>,
    timer_token: Option<RegistrationToken>,
}

impl Drop for Wallpaper {
    fn drop(&mut self) {
        if let Some(token) = self.timer_token.take() {
            self.loop_handle.remove(token);
        }
    }
}

impl Wallpaper {
    pub fn new(
        entry: Entry,
        queue_handle: QueueHandle<CosmicBg>,
        loop_handle: calloop::LoopHandle<'static, CosmicBg>,
        source_tx: calloop::channel::SyncSender<(String, notify::Event)>,
    ) -> Self {
        let mut wallpaper = Wallpaper {
            entry,
            layers: Vec::new(),
            current_source: None,
            current_image: None,
            scaled_image: None,
            dynamic_manager: None,
            image_queue: VecDeque::default(),
            timer_token: None,
            loop_handle,
            queue_handle,
        };

        wallpaper.load_images();
        wallpaper.register_timer();
        wallpaper.watch_source(source_tx);
        wallpaper
    }

    pub fn save_state(&self) -> Result<(), cosmic_config::Error> {
        let Some(cur_source) = self.current_source.clone() else {
            return Ok(());
        };
        let state_helper = State::state()?;
        let mut state = State::get_entry(&state_helper).unwrap_or_default();
        for l in &self.layers {
            let name = l.output_info.name.clone().unwrap_or_default();
            if let Some((_, source)) = state
                .wallpapers
                .iter_mut()
                .find(|(output, _)| *output == name)
            {
                *source = cur_source.clone();
            } else {
                state.wallpapers.push((name, cur_source.clone()))
            }
        }
        state.write_entry(&state_helper)
    }

    #[allow(clippy::too_many_lines)]
    pub fn draw(&mut self) {
        let start = Instant::now();
        let mut cur_resized_img: Option<DynamicImage> = None;

        for layer in self.layers.iter_mut().filter(|layer| layer.needs_redraw) {
            let Some(pool) = layer.pool.as_mut() else {
                continue;
            };

            let Some(fractional_scale) = layer.fractional_scale else {
                continue;
            };

            let Some((width, height)) = layer.size else {
                continue;
            };

            let width = width * fractional_scale / 120;
            let height = height * fractional_scale / 120;

            if cur_resized_img
                .as_ref()
                .is_none_or(|img| img.width() != width || img.height() != height)
            {
                let Some(source) = self.current_source.as_ref() else {
                    tracing::info!("No source for wallpaper");
                    continue;
                };

                cur_resized_img = match source {
                    Source::Path(path) => {
                        if self.current_image.is_none() {
                            self.current_image = match ImageReader::open(path)
                                .ok()
                                .and_then(|f| f.with_guessed_format().ok())
                            {
                                Some(mut f) => {
                                    let mut limits = Limits::default();
                                    limits.max_alloc = Some(1024 * 1024 * 1024);
                                    f.limits(limits);

                                    match f.decode() {
                                        Ok(img) => Some(img),
                                        Err(why) => {
                                            tracing::warn!(
                                                ?why,
                                                "Failed to decode image: {}",
                                                path.display()
                                            );
                                            continue;
                                        }
                                    }
                                }
                                None => continue,
                            };
                        }
                        let img = self.current_image.as_ref().unwrap();

                        match self.entry.scaling_mode {
                            ScalingMode::Fit(color) => {
                                Some(crate::scaler::fit(img, &color, width, height))
                            }

                            ScalingMode::Zoom => Some(crate::scaler::zoom(img, width, height)),

                            ScalingMode::Stretch => {
                                Some(crate::scaler::stretch(img, width, height))
                            }
                        }
                    }

                    Source::Color(Color::Single([r, g, b])) => Some(image::DynamicImage::from(
                        crate::colored::single([*r, *g, *b], width, height),
                    )),

                    Source::Color(Color::Gradient(gradient)) => {
                        match crate::colored::gradient(gradient, width, height) {
                            Ok(buffer) => Some(image::DynamicImage::from(buffer)),
                            Err(why) => {
                                tracing::error!(
                                    ?gradient,
                                    ?why,
                                    "color gradient in config is invalid"
                                );
                                None
                            }
                        }
                    }

                    Source::Dynamic(_) => {
                        // For dynamic wallpapers, get the current frame path.
                        let path = match self.dynamic_manager.as_ref() {
                            Some(manager) => manager.image_path().to_path_buf(),
                            None => {
                                tracing::warn!("Dynamic wallpaper not loaded");
                                continue;
                            }
                        };

                        // Re-use a previously scaled frame if it matches this
                        // frame and target size. Scaling these ~8K frames takes
                        // ~10s, and the same frame is drawn repeatedly (wayland
                        // configure events, extra outputs), so without this the
                        // event loop is blocked on every draw and startup looks
                        // frozen. Invalidated by `clear_image` on frame change.
                        if self
                            .scaled_image
                            .as_ref()
                            .is_some_and(|(p, w, h, _)| p == &path && *w == width && *h == height)
                        {
                            Some(self.scaled_image.as_ref().unwrap().3.clone())
                        } else {
                            // Decode the (large) frame only once and cache the
                            // decoded image; only the scaling needs to re-run
                            // when the target size changes.
                            if self.current_image.is_none() {
                                tracing::debug!(?path, "decoding dynamic wallpaper frame");
                                self.current_image = match ImageReader::open(&path)
                                    .ok()
                                    .and_then(|f| f.with_guessed_format().ok())
                                {
                                    Some(mut f) => {
                                        let mut limits = Limits::default();
                                        limits.max_alloc = Some(1024 * 1024 * 1024);
                                        f.limits(limits);

                                        match f.decode() {
                                            Ok(img) => Some(img),
                                            Err(why) => {
                                                tracing::warn!(
                                                    ?why,
                                                    "Failed to decode dynamic wallpaper frame: {}",
                                                    path.display()
                                                );
                                                continue;
                                            }
                                        }
                                    }
                                    None => continue,
                                };
                            }
                            let img = self.current_image.as_ref().unwrap();

                            // Apply scaling mode to the current frame.
                            let scaled = match self.entry.scaling_mode {
                                ScalingMode::Fit(color) => {
                                    crate::scaler::fit(img, &color, width, height)
                                }
                                ScalingMode::Zoom => crate::scaler::zoom(img, width, height),
                                ScalingMode::Stretch => crate::scaler::stretch(img, width, height),
                            };
                            self.scaled_image = Some((path, width, height, scaled.clone()));
                            Some(scaled)
                        }
                    }
                };
            }

            let image = cur_resized_img.as_ref().unwrap();
            let buffer_result =
                crate::draw::canvas(pool, image, width as i32, height as i32, width as i32 * 4);

            match buffer_result {
                Ok(buffer) => {
                    crate::draw::layer_surface(
                        layer,
                        &self.queue_handle,
                        &buffer,
                        (width as i32, height as i32),
                    );
                    layer.needs_redraw = false;

                    let elapsed = Instant::now().duration_since(start);

                    tracing::debug!(?elapsed, source = ?self.entry.source, "wallpaper draw");
                }

                Err(why) => {
                    tracing::error!(?why, "wallpaper could not be drawn");
                }
            }
        }
    }

    pub fn load_images(&mut self) {
        let mut image_queue = VecDeque::new();
        let xdg_data_dirs: Vec<String> = match std::env::var("XDG_DATA_DIRS") {
            Ok(raw_xdg_data_dirs) => raw_xdg_data_dirs
                .split(':')
                .map(|s| format!("{}/backgrounds/", s))
                .collect(),
            Err(_) => Vec::new(),
        };

        match self.entry.source {
            Source::Path(ref source) => {
                tracing::debug!(?source, "loading images");

                if let Ok(source) = source.canonicalize() {
                    if source.is_dir() {
                        if xdg_data_dirs
                            .iter()
                            .any(|xdg_data_dir| source.starts_with(xdg_data_dir))
                        {
                            // Store paths of wallpapers to be used for the slideshow.
                            for img_path in WalkDir::new(source)
                                .follow_links(true)
                                .into_iter()
                                .filter_map(Result::ok)
                                .filter(|p| p.path().is_file())
                            {
                                image_queue.push_front(img_path.path().into());
                            }
                        } else if let Ok(dir) = source.read_dir() {
                            for entry in dir.filter_map(Result::ok) {
                                let Ok(path) = entry.path().canonicalize() else {
                                    continue;
                                };

                                if path.is_file() {
                                    image_queue.push_front(path);
                                }
                            }
                        }
                    } else if source.is_file() {
                        image_queue.push_front(source);
                    }
                }

                if image_queue.len() > 1 {
                    let image_slice = image_queue.make_contiguous();
                    match self.entry.sampling_method {
                        SamplingMethod::Alphanumeric => {
                            image_slice
                                .sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
                        }
                        SamplingMethod::Random => image_slice.shuffle(&mut rng()),
                    };

                    // If a wallpaper from this slideshow was previously set, resume with that wallpaper.
                    if let Some(Source::Path(last_path)) = current_image(&self.entry.output)
                        && image_queue.contains(&last_path)
                    {
                        while let Some(path) = image_queue.pop_front() {
                            if path == last_path {
                                image_queue.push_front(path);
                                break;
                            }

                            image_queue.push_back(path);
                        }
                    }
                }

                if let Some(current_image_path) = image_queue.pop_front() {
                    self.current_source = Some(Source::Path(current_image_path.clone()));
                    image_queue.push_back(current_image_path);
                }
            }

            Source::Color(ref c) => {
                self.current_source = Some(Source::Color(c.clone()));
            }

            Source::Dynamic(ref source) => {
                tracing::debug!(?source, "loading dynamic images");

                let loaded = source
                    .canonicalize()
                    .ok()
                    .filter(|source| source.is_file())
                    .map(|source| (DynamicWallpaperManager::from_path(&source), source));

                match loaded {
                    Some((Ok(manager), source)) => {
                        tracing::debug!(
                            output = self.entry.output,
                            ?source,
                            "dynamic wallpaper initialized"
                        );
                        self.dynamic_manager = Some(manager);
                        self.current_source = Some(Source::Dynamic(source));
                    }

                    Some((Err(err), source)) => {
                        tracing::error!(?err, path = ?source, "failed loading dynamic wallpaper");
                        self.current_source = Some(Source::Color(DYNAMIC_FALLBACK_COLOR));
                    }

                    None => {
                        tracing::error!(path = ?source, "dynamic wallpaper source is not a file");
                        self.current_source = Some(Source::Color(DYNAMIC_FALLBACK_COLOR));
                    }
                }
            }
        };
        if let Err(err) = self.save_state() {
            error!("{err}");
        }
        self.image_queue = image_queue;
    }

    fn watch_source(&self, tx: calloop::channel::SyncSender<(String, notify::Event)>) {
        let Source::Path(ref source) = self.entry.source else {
            return;
        };

        let output = self.entry.output.clone();
        let mut watcher = match RecommendedWatcher::new(
            move |res| {
                if let Ok(e) = res {
                    let _ = tx.send((output.clone(), e));
                }
            },
            notify::Config::default(),
        ) {
            Ok(w) => w,
            Err(_) => return,
        };

        tracing::debug!(output = self.entry.output, "watching source");

        if let Ok(m) = fs::metadata(source) {
            if m.is_dir() {
                let _ = watcher.watch(source, RecursiveMode::Recursive);
            } else if m.is_file() {
                let _ = watcher.watch(source, RecursiveMode::NonRecursive);
            }
        }
    }

    fn register_timer(&mut self) {
        let rotation_freq = self.entry.rotation_frequency;
        let cosmic_bg_clone = self.entry.output.clone();
        let is_dynamic = matches!(self.entry.source, Source::Dynamic(_));

        // set timer for rotation or dynamic wallpaper updates
        if rotation_freq > 0 || is_dynamic {
            let initial_duration = if is_dynamic {
                let next_duration = self
                    .dynamic_manager
                    .as_ref()
                    .and_then(DynamicWallpaperManager::time_to_next_image)
                    .map_or(DYNAMIC_POLL_INTERVAL, Duration::from_secs);
                tracing::debug!(
                    output = self.entry.output,
                    next_check_secs = next_duration.as_secs(),
                    "initial dynamic wallpaper timer duration"
                );
                next_duration
            } else {
                Duration::from_secs(rotation_freq)
            };

            self.timer_token = self
                .loop_handle
                .insert_source(
                    Timer::from_duration(initial_duration),
                    move |_, _, state: &mut CosmicBg| {
                        let span = tracing::debug_span!("Wallpaper::timer");
                        let _handle = span.enter();

                        let Some(item) = state
                            .wallpapers
                            .iter_mut()
                            .find(|w| w.entry.output == cosmic_bg_clone)
                        else {
                            return TimeoutAction::Drop; // Drop if no item found for this timer
                        };

                        // Handle dynamic wallpapers
                        if matches!(item.entry.source, Source::Dynamic(_)) {
                            let Some(manager) = item.dynamic_manager.as_mut() else {
                                tracing::debug!(
                                    output = item.entry.output,
                                    "dynamic wallpaper timer tick without a loaded wallpaper"
                                );
                                return TimeoutAction::ToDuration(DYNAMIC_POLL_INTERVAL);
                            };

                            // Always select the frame matching the current time
                            // rather than stepping to the next one, so the
                            // wallpaper recovers on its own from suspend, clock
                            // changes and missed timers.
                            let frame_changed = manager.update();
                            let next_check = manager
                                .time_to_next_image()
                                .map_or(DYNAMIC_POLL_INTERVAL, Duration::from_secs);

                            if frame_changed {
                                item.clear_image();
                                item.draw();
                            }

                            tracing::debug!(
                                output = item.entry.output,
                                frame_changed,
                                next_check_secs = next_check.as_secs(),
                                "dynamic wallpaper timer tick"
                            );

                            return TimeoutAction::ToDuration(next_check);
                        }

                        // Handle slideshow rotation
                        if let Some(next) = item.image_queue.pop_front() {
                            item.current_source = Some(Source::Path(next.clone()));
                            if let Err(err) = item.save_state() {
                                error!("{err}");
                            }

                            item.image_queue.push_back(next);
                            item.clear_image();
                            item.draw();

                            return TimeoutAction::ToDuration(Duration::from_secs(rotation_freq));
                        }

                        TimeoutAction::Drop
                    },
                )
                .ok();
        }
    }

    fn clear_image(&mut self) {
        self.current_image = None;
        self.scaled_image = None;
        for l in &mut self.layers {
            l.needs_redraw = true;
        }
    }
}

fn current_image(output: &str) -> Option<Source> {
    let state = State::state().ok()?;
    let mut wallpapers = State::get_entry(&state)
        .unwrap_or_default()
        .wallpapers
        .into_iter();

    let wallpaper = if output == "all" {
        wallpapers.next()
    } else {
        wallpapers.into_iter().find(|(name, _path)| name == output)
    };

    wallpaper.map(|(_name, path)| path)
}
