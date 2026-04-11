use std::path::{Path, PathBuf};

use solar_positioning::time::DeltaT;

use crate::dynamic::{
    loader::WallpaperLoader,
    wallpaper::{Wallpaper, properties::Properties},
};

#[derive(Debug)]
pub struct DynamicWallpaperManager {
    wallpaper: Wallpaper,
    lat: f64,
    lon: f64,
    current_image: (usize, Option<usize>), // (index_in_array, image_index)
}

impl DynamicWallpaperManager {
    pub fn from_path<P: AsRef<Path>>(wall_path: P) -> Result<Self, Box<dyn std::error::Error>> {
        let wallpaper = load_wallpaper(wall_path)?;
        let lat = 50.7755;
        let lon = 6.0826;
        let current_image = get_current_image_index(&wallpaper, lat, lon);
        tracing::debug!(
            image_count = wallpaper.images.len(),
            current_index = current_image.0,
            current_image = current_image.1,
            lat,
            lon,
            "initialized dynamic wallpaper manager"
        );
        Ok(Self {
            wallpaper,
            current_image,
            lat,
            lon,
        })
    }

    pub fn next_image(&mut self) {
        let old_index = self.current_image.0;
        self.current_image = if old_index + 1 < self.wallpaper.images.len() {
            (old_index + 1, None)
        } else {
            (0, None)
        };
        tracing::debug!(old_index, new_index = self.current_image.0, "advanced dynamic wallpaper image index");
    }

    pub fn reset_image(&mut self) {
        tracing::debug!(old_index = self.current_image.0, "reset dynamic wallpaper image index");
        self.current_image = (0, None);
    }

    pub fn get_image_path(&self) -> &PathBuf {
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
                    &self.wallpaper.images[image_index]
                },
                Properties::Appearance(properties_appearance) => todo!(),
            }
        }
    }

    pub fn get_image_path_mut(&mut self) -> &PathBuf {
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
    }

    pub fn get_time_to_next_image(&self) -> Option<u64> {
        match &self.wallpaper.properties {
            Properties::H24(_properties_h24) => todo!(),
            Properties::Solar(properties_solar) => {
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
                    if current_time > next_day {
                        break;
                    }
                }

                tracing::debug!(
                    current_index = self.current_image.0,
                    "could not find next solar transition within 24h, defaulting to immediate recheck"
                );
                None
            },
            Properties::Appearance(_properties_appearance) => todo!(),
        }
    }
}

fn get_current_image_index(wallpaper: &Wallpaper, lat: f64, lon: f64) -> (usize, Option<usize>) {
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
}

fn load_wallpaper<P: AsRef<Path>>(wall_path: P) -> Result<Wallpaper, Box<dyn std::error::Error>> {
    let mut loader = WallpaperLoader::new();
    loader.load(wall_path)
}
