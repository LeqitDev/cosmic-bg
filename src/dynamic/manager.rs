use std::path::{Path, PathBuf};

use ordered_float::NotNan;
use solar_positioning::time::DeltaT;

use crate::dynamic::{
    loader::WallpaperLoader,
    wallpaper::{self, Wallpaper},
};

#[derive(Debug)]
enum Properties {
    Solar(SolarProperties),
}

impl Properties {
    fn as_solar(&self) -> Option<&SolarProperties> {
        match self {
            Properties::Solar(solar_properties) => Some(solar_properties),
        }
    }
}

#[derive(Debug)]
struct SolarProperties {
    azimuth: NotNan<f64>,
    altitude: NotNan<f64>,
}

#[derive(Debug)]
struct ParsedWallpaper {
    src: PathBuf,
    properties: Properties,
}

#[derive(Debug)]
enum WallpaperType {
    H24,
    Solar,
    Appearance,
}

#[derive(Debug)]
struct CircularWallpaperBuffer {
    buffer: Vec<ParsedWallpaper>,
    wallpaper_type: WallpaperType,
    capacity: usize,
    current: usize,
}

impl CircularWallpaperBuffer {
    fn from_wallpaper(wallpaper: Wallpaper) -> Self {
        let (buffer, wallpaper_type) = match wallpaper.properties {
            wallpaper::properties::Properties::H24(properties_h24) => {
                (vec![], WallpaperType::H24)
            },
            wallpaper::properties::Properties::Solar(properties_solar) => {
                let mut solar_info = properties_solar.solar_info;
                solar_info.sort_by_key(|item| item.azimuth);
                

                (solar_info.into_iter().map(|item| {
                    let src = wallpaper.images[item.index].clone();
                    let properties = Properties::Solar(SolarProperties {
                        azimuth: item.azimuth,
                        altitude: item.altitude,
                    });
                    ParsedWallpaper { src, properties }
                }).collect(), WallpaperType::Solar)
            },
            wallpaper::properties::Properties::Appearance(properties_appearance) => {
                (vec![], WallpaperType::Appearance) // TODO: implement appearance-based properties handling
            },
        };


        let capacity = buffer.len();
        Self {
            buffer,
            wallpaper_type,
            capacity,
            current: 0,
        }
    }

    fn time_till_next_image(&self) -> Option<u64> {
        match self.wallpaper_type {
            WallpaperType::H24 => todo!(),
            WallpaperType::Solar => {
                // Get current azimuth
                let now = chrono::Local::now();
                let delta_t = DeltaT::estimate_from_date_like(now).unwrap();
                let pos = solar_positioning::grena3::solar_position(
                    now,
                    50.7755, // TODO: use actual lat/lon
                    6.0826,
                    delta_t,
                    None,
                ).unwrap();
                let current_azimuth = pos.azimuth();

                tracing::debug!(
                    current_azimuth,
                    "computed current solar azimuth for time until next image calculation"
                );

                // Determine the next buffer index after the current one and compute
                // how long until that target azimuth is reached. This avoids
                // returning 0 when another unrelated azimuth threshold is already
                // satisfied and prevents rapid cycling.
                if self.buffer.is_empty() {
                    return None;
                }

                let capacity = self.buffer.len();
                let next_index = (self.current + 1) % capacity;
                let target_azimuth = f64::from(self.buffer[next_index].properties.as_solar().unwrap().azimuth);

                let mut current_time = now;
                let start_time = current_time.clone();
                let delta_t = DeltaT::estimate_from_date_like(current_time).unwrap();
                let next_day = current_time + chrono::Duration::days(1);
                
                // Track if we've wrapped through 0° (for cases where target < current)
                let mut crossed_zero = false;

                loop {
                    let pos = solar_positioning::grena3::solar_position(
                        current_time,
                        50.7755, // TODO: use actual lat/lon
                        6.0826,
                        delta_t,
                        None,
                    ).unwrap();

                    let pos_azimuth = pos.azimuth();

                    tracing::debug!(
                        current_time = current_time.format("%Y-%m-%d %H:%M:%S").to_string(),
                        current_azimuth = pos_azimuth,
                        target_azimuth,
                        next_index,
                        crossed_zero,
                        "checking solar azimuth against target index for time until next image calculation"
                    );

                    // Detect if we've wrapped through 0 degrees
                    if pos_azimuth < 90.0 && current_azimuth > 270.0 {
                        crossed_zero = true;
                    }

                    // Check if we've reached the target
                    let found = if target_azimuth >= current_azimuth {
                        // Normal case: target is ahead of current in the same rotation
                        pos_azimuth >= target_azimuth
                    } else {
                        // Wraparound case: target is "behind" in azimuth space (lower number)
                        // but comes next chronologically (after wrapping through 0)
                        crossed_zero && pos_azimuth >= target_azimuth
                    };

                    if found {
                        tracing::debug!(
                            current_time = current_time.format("%Y-%m-%d %H:%M:%S").to_string(),
                            target_azimuth,
                            next_index,
                            seconds = (current_time - start_time).num_seconds(),
                            "found next solar transition for target index, computed time until next dynamic wallpaper image"
                        );
                        return Some((current_time - start_time).num_seconds() as u64);
                    }

                    current_time += chrono::Duration::minutes(1);
                    if current_time >= next_day {
                        tracing::debug!(
                            "could not find next solar transition within 24h for target index {}, defaulting to immediate recheck",
                            next_index
                        );
                        break;
                    }
                }

                None
            },
            WallpaperType::Appearance => todo!(),
        }
    }

    fn get(&self, index: usize) -> Option<&ParsedWallpaper> {
        if index >= self.buffer.len() {
            None
        } else {
            let real_index = index % self.capacity;
            Some(&self.buffer[real_index])
        }
    }

    fn next(&mut self) {
        if self.capacity > 0 {
            self.current = (self.current + 1) % self.capacity;
        }
    }

    fn next_ret(&mut self) -> Option<&ParsedWallpaper> {
        if self.buffer.is_empty() {
            None
        } else {
            let index = self.current;
            self.current = (self.current + 1) % self.capacity;
            let wallpaper = self.get(index);
            wallpaper
        }
    }

    fn set(&mut self, index: usize) {
        if index < self.buffer.len() {
            self.current = index % self.capacity;
        }
    }

    fn set_current_azimuth(&mut self, azimuth: NotNan<f64>) {
        // Find the first wallpaper with azimuth greater than current, or wrap to first
        let index = self.buffer.iter().min_by(|pos_a, pos_b| {
            let dist_a = shortest_angular_distance(f64::from(pos_a.properties.as_solar().unwrap().azimuth), f64::from(azimuth));
            let dist_b = shortest_angular_distance(f64::from(pos_b.properties.as_solar().unwrap().azimuth), f64::from(azimuth));

            dist_a.partial_cmp(&dist_b).unwrap_or(std::cmp::Ordering::Equal)
        });

        tracing::debug!(
            target_azimuth = f64::from(azimuth),
            matched_src = index.map(|item| item.src.display().to_string()).unwrap_or_else(|| "none".to_string()),
            "setting current wallpaper index based on current solar azimuth"
        );

        self.current = index.map(|item| {
            self.buffer.iter().position(|x| x.src == item.src).unwrap_or(0)
        }).unwrap_or(0);
    }

    fn get_current(&self) -> Option<&ParsedWallpaper> {
        self.get(self.current)
    }

    fn index(&self) -> usize {
        self.current
    }

    fn len(&self) -> usize {
        self.buffer.len()
    }
}

fn shortest_angular_distance(target: f64, current: f64) -> f64 {
    let diff = (target - current).abs() % 360.0;
    if diff > 180.0 {
        360.0 - diff
    } else {
        diff
    }
}

#[derive(Debug)]
pub struct DynamicWallpaperManager {
    buffer: CircularWallpaperBuffer,
    lat: f64,
    lon: f64,
}

impl DynamicWallpaperManager {
    pub fn from_path<P: AsRef<Path>>(wall_path: P) -> Result<Self, Box<dyn std::error::Error>> {
        let wallpaper = load_wallpaper(wall_path)?;
        let lat = 50.7755;
        let lon = 6.0826;
        let mut buffer = CircularWallpaperBuffer::from_wallpaper(wallpaper);
        match buffer.wallpaper_type {
            WallpaperType::H24 => todo!(),
            WallpaperType::Solar => {
                let current_time = chrono::Local::now();
                let delta_t = DeltaT::estimate_from_date_like(current_time).unwrap();

                let pos = solar_positioning::spa::solar_position(
                    current_time,
                    lat,
                    lon,
                    0.0,
                    delta_t,
                    None,
                )?;

                tracing::debug!(
                    current_azimuth = pos.azimuth(),
                    current_altitude = pos.zenith_angle(),
                    "computed current solar position for dynamic wallpaper initialization"
                );

                buffer.set_current_azimuth(NotNan::new(pos.azimuth())?);
            },
            WallpaperType::Appearance => todo!(),
        }
        tracing::debug!(
            image_count = buffer.len(),
            current_image = buffer.get_current().map(|p| p.src.display().to_string()).unwrap_or_else(|| "none".to_string()),
            lat,
            lon,
            "initialized dynamic wallpaper manager"
        );
        Ok(Self {
            buffer,
            lat,
            lon,
        })
    }

    pub fn next_image(&mut self) {
        let old_index = self.buffer.index();
        self.buffer.next();
        tracing::debug!(old_index, new_index = self.buffer.index(), "advanced dynamic wallpaper image index");
    }

    pub fn reset_image(&mut self) {
        tracing::debug!(old_index = self.buffer.index(), "reset dynamic wallpaper image index");
        self.buffer.set(0);
    }

    pub fn get_image_path(&self) -> &PathBuf {
        if let Some(current) = self.buffer.get_current() {
            &current.src
        } else {
            panic!("no images in dynamic wallpaper buffer");
        }
    }

    /* pub fn get_image_path_mut(&mut self) -> &PathBuf {
        if let Some(image_index) = self.current_image.1 {
            &self.wallpaper.images[image_index]
        } else {
            match &self.wallpaper.properties {
                Properties::H24(properties_h24) => todo!(),
                Properties::Solar(properties_solar) => {
                    let mut solar_items = properties_solar.solar_info.clone();
                    solar_items.sort_by_key(|item| item.azimuth);
                    let current_item = &solar_items[self.current_image.0];
                    let image_index = current_item.index;
                    self.current_image.1 = Some(image_index);
                    &self.wallpaper.images[image_index]
                },
                Properties::Appearance(properties_appearance) => todo!(),
            }
        }
    } */

    pub fn get_time_to_next_image(&self) -> Option<u64> {
        self.buffer.time_till_next_image()
    }

    /* pub fn get_time_to_next_image(&self) -> Option<u64> {
        match &self.buffer.wallpaper_type {
            WallpaperType::H24 => todo!(),
            WallpaperType::Solar => {
                let mut solar_items = properties_solar.solar_info.clone();
                solar_items.sort_by_key(|item| item.azimuth);

                // Get current azimuth
                let now = chrono::Local::now();
                let delta_t = DeltaT::estimate_from_date_like(now).unwrap();
                let pos = solar_positioning::grena3::solar_position(
                    now,
                    self.lat,
                    self.lon,
                    delta_t,
                    None,
                ).unwrap();
                let current_azimuth = pos.azimuth();

                // Find the next image with azimuth greater than current, or wrap to first
                let next_item = solar_items.iter()
                    .find(|item| *item.azimuth > current_azimuth)
                    .unwrap_or(&solar_items[0]); // TODO: handle case where no items exist

                let mut current_time = now;
                let start_time = current_time.clone();
                let delta_t = DeltaT::estimate_from_date_like(current_time).unwrap();
                let next_day = current_time + chrono::Duration::days(1);

                loop {
                    let pos = solar_positioning::grena3::solar_position(
                        current_time,
                        self.lat,
                        self.lon,
                        delta_t,
                        None,
                    ).unwrap();

                    if pos.azimuth() >= *next_item.azimuth {
                        let seconds = (current_time - start_time).num_seconds() as u64;
                        tracing::debug!(
                            current_index = self.current_image.0,
                            next_azimuth = *next_item.azimuth,
                            seconds,
                            "computed time until next dynamic wallpaper image"
                        );
                        return Some(seconds);
                    }

                    current_time += chrono::Duration::minutes(1);
                    if current_time >= next_day {
                        break;
                    }
                }

                tracing::debug!(
                    current_index = self.current_image.0,
                    "could not find next solar transition within 24h, defaulting to immediate recheck"
                );
                None
            },
            WallpaperType::Appearance => todo!(),
        }
    } */
}

/* fn get_current_image_index(wallpaper: &Wallpaper, lat: f64, lon: f64) -> (usize, Option<usize>) {
    match &wallpaper.properties {
        Properties::H24(_properties_h24) => todo!(),
        Properties::Solar(properties_solar) => {
            let mut solar_items = properties_solar.solar_info.clone();
            solar_items.sort_by_key(|item| item.azimuth);

            let current_time = chrono::Local::now();
            let delta_t = DeltaT::estimate_from_date_like(current_time).unwrap();
            let pos = solar_positioning::spa::solar_position(
                current_time,
                lat,
                lon,
                0.0,
                delta_t,
                None,
            ).ok();

            if let Some(pos) = pos {
                // Find the last image with azimuth less than or equal to current
                let idx = solar_items.iter().rposition(|item| *item.azimuth <= pos.azimuth());
                if let Some(index) = idx {
                    return (index, Some(solar_items[index].index));
                }
                // If none found, wrap to last
                let last = solar_items.len() - 1;
                return (last, Some(solar_items[last].index));
            }
            // Fallback
            (0, None)
        }
        Properties::Appearance(_properties_appearance) => todo!(),
    }
} */

fn load_wallpaper<P: AsRef<Path>>(wall_path: P) -> Result<Wallpaper, Box<dyn std::error::Error>> {
    let mut loader = WallpaperLoader::new();
    loader.load(wall_path)
}
