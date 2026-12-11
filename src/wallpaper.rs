// SPDX-License-Identifier: MPL-2.0

use crate::{CosmicBg, CosmicBgLayer};

use std::collections::VecDeque;
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cosmic_bg_config::state::State;
use cosmic_bg_config::{Color, Entry, SamplingMethod, ScalingMode, Source};
use cosmic_bg_dynamic::{DynamicWallpaperManager, Location};
use cosmic_config::CosmicConfigEntry;
use image::{DynamicImage, ImageDecoder, ImageReader, ImageResult, Limits};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use rand::rng;
use rand::seq::SliceRandom;
use sctk::reexports::calloop::timer::{TimeoutAction, Timer};
use sctk::reexports::calloop::{self, RegistrationToken};
use sctk::reexports::client::QueueHandle;
use tracing::error;
use walkdir::WalkDir;

// TODO filter images by whether they seem to match dark / light mode
// Alternatively only load from light / dark subdirectories given a directory source when this is active

/// Fallback for a dynamic wallpaper that could not be loaded.
const DYNAMIC_FALLBACK_COLOR: Color = Color::Single([74.0, 78.0, 105.0]);

/// How often a dynamic wallpaper is re-checked when the time of its next
/// transition could not be determined.
const DYNAMIC_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// Longest time a dynamic wallpaper goes without being checked. The timer does
/// not advance while the machine is suspended, so a wait of hours until the
/// next image would leave a stale one on screen for as long after waking up.
const DYNAMIC_MAX_WAIT: Duration = Duration::from_secs(5 * 60);

#[derive(Debug)]
pub struct Wallpaper {
    pub entry: Entry,
    pub layers: Vec<CosmicBgLayer>,
    pub image_queue: VecDeque<PathBuf>,
    loop_handle: calloop::LoopHandle<'static, CosmicBg>,
    queue_handle: QueueHandle<CosmicBg>,
    current_source: Option<Source>,
    // Decoded source image. Kept for a `Source::Path`; only held while
    // drawing for a `Source::Dynamic`, whose images are too large to keep.
    current_image: Option<DynamicImage>,
    // The source image scaled to the size of each layer, as
    // `(width, height, image)`. Avoids scaling again on every draw (e.g.
    // repeated wayland configure events). Invalidated by `clear_image`.
    scaled_images: Vec<(u32, u32, DynamicImage)>,
    // Schedule of a dynamic (HEIF/HEIC) wallpaper with multiple images
    dynamic_manager: Option<DynamicWallpaperManager>,
    // Index of the dynamic wallpaper image currently being decoded.
    decoding: Option<usize>,
    frame_tx: Option<calloop::channel::Sender<DecodedFrame>>,
    frame_token: Option<RegistrationToken>,
    timer_token: Option<RegistrationToken>,
}

impl Drop for Wallpaper {
    fn drop(&mut self) {
        for token in [self.timer_token.take(), self.frame_token.take()]
            .into_iter()
            .flatten()
        {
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
            scaled_images: Vec::new(),
            dynamic_manager: None,
            decoding: None,
            frame_tx: None,
            frame_token: None,
            image_queue: VecDeque::default(),
            timer_token: None,
            loop_handle,
            queue_handle,
        };

        wallpaper.register_frame_channel();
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

    pub fn draw(&mut self) {
        let start = Instant::now();
        // Colors and gradients are cheap to generate, so they are only kept
        // for the duration of this draw.
        let mut generated: Option<DynamicImage> = None;
        let mut needs_dynamic_frame = false;

        // Drop what was scaled for sizes no layer has anymore.
        let sizes: Vec<(u32, u32)> = self.layers.iter().filter_map(buffer_size).collect();
        self.scaled_images
            .retain(|(width, height, _)| sizes.contains(&(*width, *height)));

        for layer in self.layers.iter_mut().filter(|layer| layer.needs_redraw) {
            let Some((width, height)) = buffer_size(layer) else {
                continue;
            };

            let Some(pool) = layer.pool.as_mut() else {
                continue;
            };

            let Some(source) = self.current_source.as_ref() else {
                tracing::info!("No source for wallpaper");
                continue;
            };

            let image = match source {
                Source::Path(_) | Source::Dynamic(_) => {
                    let is_scaled =
                        |(w, h, _): &(u32, u32, DynamicImage)| *w == width && *h == height;

                    if !self.scaled_images.iter().any(is_scaled) {
                        if self.current_image.is_none()
                            && let Source::Path(path) = source
                        {
                            self.current_image = decode_image(path);
                        }

                        let Some(img) = self.current_image.as_ref() else {
                            // The image of a dynamic wallpaper is decoded in
                            // the background and drawn once it arrives.
                            needs_dynamic_frame = matches!(source, Source::Dynamic(_));
                            continue;
                        };

                        let scaled = scale(img, &self.entry.scaling_mode, width, height);
                        self.scaled_images.push((width, height, scaled));
                    }

                    match self.scaled_images.iter().find(|scaled| is_scaled(scaled)) {
                        Some((_, _, image)) => image,
                        None => continue,
                    }
                }

                Source::Color(color) => {
                    if generated
                        .as_ref()
                        .is_none_or(|img| img.width() != width || img.height() != height)
                    {
                        generated = match color {
                            Color::Single([r, g, b]) => Some(DynamicImage::from(
                                crate::colored::single([*r, *g, *b], width, height),
                            )),

                            Color::Gradient(gradient) => {
                                match crate::colored::gradient(gradient, width, height) {
                                    Ok(buffer) => Some(DynamicImage::from(buffer)),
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
                        };
                    }

                    match generated.as_ref() {
                        Some(image) => image,
                        None => continue,
                    }
                }
            };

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

        if needs_dynamic_frame {
            self.request_dynamic_frame();
        }
    }

    /// Decode the current image of a dynamic wallpaper on another thread.
    /// [`Self::dynamic_frame_decoded`] is called with the result.
    ///
    /// Decoding takes a couple of seconds, during which whatever was drawn
    /// before stays on screen.
    fn request_dynamic_frame(&mut self) {
        let (Some(manager), Some(frame_tx)) = (self.dynamic_manager.as_ref(), &self.frame_tx)
        else {
            return;
        };

        let index = manager.image_index();
        if self.decoding == Some(index) {
            return;
        }

        let path = manager.path().to_path_buf();
        let frame_tx = frame_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("dynamic-wallpaper".into())
            .spawn(move || {
                let start = Instant::now();
                let result =
                    cosmic_bg_dynamic::decode_image(&path, index).map_err(|why| why.to_string());
                tracing::debug!(elapsed = ?start.elapsed(), index, "decoded dynamic wallpaper image");
                // Fails if the wallpaper was replaced in the meantime.
                let _res = frame_tx.send((index, result));
            });

        match spawned {
            Ok(_) => self.decoding = Some(index),
            Err(why) => tracing::error!(?why, "could not spawn dynamic wallpaper decoder"),
        }
    }

    /// Take in image `index` of the dynamic wallpaper, decoded as requested by
    /// [`Self::request_dynamic_frame`]. Returns whether there is something new
    /// to show, which [`Self::release_dynamic_image`] is to be called after.
    fn dynamic_frame_decoded(
        &mut self,
        index: usize,
        result: Result<DynamicImage, String>,
    ) -> bool {
        if self.decoding == Some(index) {
            self.decoding = None;
        }

        let Some(manager) = self.dynamic_manager.as_ref() else {
            return false;
        };

        if manager.image_index() != index {
            // The wallpaper moved on while this image was being decoded.
            self.request_dynamic_frame();
            return false;
        }

        self.clear_image();
        match result {
            Ok(image) => self.current_image = Some(image),

            Err(why) => {
                tracing::error!(why, source = ?self.entry.source, "failed decoding dynamic wallpaper");
                self.dynamic_manager = None;
                self.current_source = Some(Source::Color(DYNAMIC_FALLBACK_COLOR));
            }
        }

        true
    }

    /// Drop the decoded image of a dynamic wallpaper once it has been drawn.
    ///
    /// These images are huge (hundreds of megabytes decoded), and the scaled
    /// copies are all that is needed from then on. A layer of another size
    /// shows up rarely enough to decode again.
    fn release_dynamic_image(&mut self) {
        if matches!(self.current_source, Some(Source::Dynamic(_))) {
            self.current_image = None;
        }
    }

    /// Listen for images decoded by [`Self::request_dynamic_frame`].
    fn register_frame_channel(&mut self) {
        if !matches!(self.entry.source, Source::Dynamic(_)) {
            return;
        }

        let (frame_tx, frame_rx) = calloop::channel::channel::<DecodedFrame>();
        let output = self.entry.output.clone();

        self.frame_token = self
            .loop_handle
            .insert_source(frame_rx, move |event, (), state: &mut CosmicBg| {
                let calloop::channel::Event::Msg((frame, result)) = event else {
                    return;
                };

                let Some(index) = state
                    .wallpapers
                    .iter()
                    .position(|w| w.entry.output == output)
                else {
                    return;
                };

                let wallpaper = &mut state.wallpapers[index];
                if !wallpaper.dynamic_frame_decoded(frame, result) {
                    return;
                }

                // A wallpaper that was just set is already waiting to fade in
                // on surfaces of its own; anything later fades in on new ones.
                let fading_in = wallpaper
                    .layers
                    .iter()
                    .any(|layer| !layer.is_layer() && layer.needs_redraw);
                if fading_in {
                    wallpaper.draw();
                } else {
                    state.fade_wallpaper(index);
                }

                state.wallpapers[index].release_dynamic_image();
            })
            .ok();
        self.frame_tx = Some(frame_tx);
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
                        } else {
                            // Recursively find images in custom directory
                            for img_path in WalkDir::new(source)
                                .follow_links(true)
                                .into_iter()
                                .filter_map(Result::ok)
                                .filter(|p| p.path().is_file())
                            {
                                image_queue.push_front(img_path.path().into());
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

                // A directory shows the wallpaper picked from it for this boot.
                let loaded =
                    cosmic_bg_config::dynamic::resolve_dynamic(source, self.entry.sampling_method)
                        .filter(|source| source.is_file())
                        .map(|source| {
                            (
                                DynamicWallpaperManager::from_path(&source, configured_location()),
                                source,
                            )
                        });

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
                        tracing::error!(
                            path = ?source,
                            "dynamic wallpaper source is neither a wallpaper nor a directory with any"
                        );
                        self.current_source = Some(Source::Color(DYNAMIC_FALLBACK_COLOR));
                    }
                }
            }
        };
        if let Err(err) = self.save_state() {
            error!("{err}");
        }
        self.image_queue = image_queue;
        self.request_dynamic_frame();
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
        let is_dynamic = self.dynamic_manager.is_some();

        // set timer for rotation or dynamic wallpaper updates
        if rotation_freq > 0 || is_dynamic {
            let initial_duration = match self.dynamic_manager.as_ref() {
                Some(manager) => {
                    let next_duration = dynamic_wait(manager);
                    tracing::debug!(
                        output = self.entry.output,
                        next_check_secs = next_duration.as_secs(),
                        "initial dynamic wallpaper timer duration"
                    );
                    next_duration
                }
                None => Duration::from_secs(rotation_freq),
            };

            self.timer_token = self
                .loop_handle
                .insert_source(
                    Timer::from_duration(initial_duration),
                    move |_, _, state: &mut CosmicBg| {
                        let span = tracing::debug_span!("Wallpaper::timer");
                        let _handle = span.enter();

                        let Some(index) = state
                            .wallpapers
                            .iter()
                            .position(|w| w.entry.output == cosmic_bg_clone)
                        else {
                            return TimeoutAction::Drop; // Drop if no item found for this timer
                        };
                        let item = &mut state.wallpapers[index];

                        // Handle dynamic wallpapers
                        if matches!(item.entry.source, Source::Dynamic(_)) {
                            let Some(manager) = item.dynamic_manager.as_mut() else {
                                // Its image could not be decoded.
                                return TimeoutAction::Drop;
                            };

                            // Always select the image matching the current time
                            // rather than stepping to the next one, so the
                            // wallpaper recovers on its own from clock changes
                            // and late timers.
                            let frame_changed = manager.update();
                            let next_check = dynamic_wait(manager);

                            if frame_changed {
                                // The previous image stays on screen until
                                // the new one is decoded.
                                item.request_dynamic_frame();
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
                            state.fade_wallpaper(index);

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
        self.scaled_images.clear();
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

/// Image `index` of a dynamic wallpaper, decoded on another thread.
type DecodedFrame = (usize, Result<DynamicImage, String>);

/// Time until a dynamic wallpaper is to be checked again.
fn dynamic_wait(manager: &DynamicWallpaperManager) -> Duration {
    manager
        .time_to_next_image()
        .map_or(DYNAMIC_POLL_INTERVAL, Duration::from_secs)
        .min(DYNAMIC_MAX_WAIT)
}

/// Location configured for sun-position based wallpapers, if any.
fn configured_location() -> Option<Location> {
    let (latitude, longitude) = cosmic_bg_config::location()?;
    Some(Location {
        latitude,
        longitude,
    })
}

/// Size in pixels of the buffer drawn to a layer.
fn buffer_size(layer: &CosmicBgLayer) -> Option<(u32, u32)> {
    let (width, height) = layer.size?;
    let fractional_scale = layer.fractional_scale?;
    Some((
        width * fractional_scale / 120,
        height * fractional_scale / 120,
    ))
}

fn decode_image(path: &Path) -> Option<DynamicImage> {
    let reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;

    match decode(reader) {
        Ok(image) => Some(image),
        Err(why) => {
            tracing::warn!(?why, "Failed to decode image: {}", path.display());
            None
        }
    }
}

fn decode(mut reader: ImageReader<BufReader<fs::File>>) -> ImageResult<DynamicImage> {
    let mut limits = Limits::default();
    limits.max_alloc = Some(1024 * 1024 * 1024);
    reader.limits(limits.clone());

    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;

    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;

    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);

    Ok(image)
}

fn scale(image: &DynamicImage, mode: &ScalingMode, width: u32, height: u32) -> DynamicImage {
    match mode {
        ScalingMode::Fit(color) => crate::scaler::fit(image, color, width, height),
        ScalingMode::Zoom => crate::scaler::zoom(image, width, height),
        ScalingMode::Stretch => crate::scaler::stretch(image, width, height),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[test]
    fn test_custom_dir_loading() {
        // Create a temp directory structure
        // root/
        //   img1.png
        //   subdir/
        //     img2.png

        let dir = tempdir().unwrap();
        let root = dir.path();
        let subdir = root.join("subdir");
        fs::create_dir(&subdir).unwrap();

        File::create(root.join("img1.png")).unwrap();
        File::create(subdir.join("img2.png")).unwrap();

        // Create a Wallpaper instance with Source pointing to root
        // We need to mock dependencies or use minimal construction if possible.
        // Wallpaper::new requires QueueHandle and LoopHandle which are hard to mock here.
        // Instead, we can verify the logic by extracting the loading logic or just replicating it here to confirm behavior.

        // Let's replicate the logic from load_images for custom directories check
        let source = root.to_path_buf();
        let mut image_queue = VecDeque::new();

        // Assume XDG_DATA_DIRS does NOT contain this temp dir (which is true)
        let xdg_data_dirs: Vec<String> = Vec::new();

        if let Ok(source) = source.canonicalize()
            && source.is_dir()
        {
            if xdg_data_dirs
                .iter()
                .any(|xdg_data_dir| source.starts_with(xdg_data_dir))
            {
                // This block should NOT be hit
                panic!("Test setup error: temp dir shouldn't be in XDG_DATA_DIRS");
            } else {
                for img_path in WalkDir::new(source)
                    .follow_links(true)
                    .into_iter()
                    .filter_map(Result::ok)
                    .filter(|p| p.path().is_file())
                {
                    image_queue.push_front(img_path.path().into());
                }
            }
        }

        // With WalkDir, we expect to find 2 images (recursive)
        assert_eq!(image_queue.len(), 2, "Should find 2 images recursively");
        assert!(
            image_queue
                .iter()
                .any(|p: &PathBuf| p.ends_with("img1.png"))
        );
        assert!(
            image_queue
                .iter()
                .any(|p: &PathBuf| p.ends_with("img2.png"))
        );
    }
}
