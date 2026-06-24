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

    fn time_till_next_image(&self, lat: f64, lon: f64) -> Option<u64> {
        match self.wallpaper_type {
            WallpaperType::H24 => todo!(),
            WallpaperType::Solar => {
                // A single (or empty) frame never transitions.
                if self.buffer.len() < 2 {
                    return None;
                }

                // Step forward in time and find the first moment at which the
                // closest keyframe (by full solar position, azimuth *and*
                // altitude) differs from the one currently displayed. Using the
                // same selection metric as `select_index` keeps the transition
                // timing consistent with the frame that will actually be shown.
                let now = chrono::Local::now();
                let current = self.current;
                let next_day = now + chrono::Duration::days(1);

                let mut current_time = now;
                while current_time < next_day {
                    current_time += chrono::Duration::minutes(1);

                    let (azimuth, altitude) = sun_position(current_time, lat, lon);
                    if let Some(index) = self.select_index(azimuth, altitude) {
                        if index != current {
                            let seconds = (current_time - now).num_seconds().max(0) as u64;
                            tracing::debug!(
                                current_time = current_time.format("%Y-%m-%d %H:%M:%S").to_string(),
                                azimuth,
                                altitude,
                                from_index = current,
                                to_index = index,
                                seconds,
                                "found next solar transition, computed time until next dynamic wallpaper image"
                            );
                            return Some(seconds);
                        }
                    }
                }

                tracing::debug!(
                    "could not find next solar transition within 24h, defaulting to periodic recheck"
                );
                None
            },
            WallpaperType::Appearance => todo!(),
        }
    }

    /// Index of the keyframe whose solar position is closest to the given one,
    /// measured as angular distance on the sphere (azimuth *and* altitude).
    fn select_index(&self, azimuth: f64, altitude: f64) -> Option<usize> {
        self.buffer
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                let a = a.properties.as_solar().unwrap();
                let b = b.properties.as_solar().unwrap();
                let dist_a = angular_distance(
                    f64::from(a.azimuth),
                    f64::from(a.altitude),
                    azimuth,
                    altitude,
                );
                let dist_b = angular_distance(
                    f64::from(b.azimuth),
                    f64::from(b.altitude),
                    azimuth,
                    altitude,
                );
                dist_a.partial_cmp(&dist_b).unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(index, _)| index)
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

    fn set_current_position(&mut self, azimuth: f64, altitude: f64) {
        // Pick the keyframe closest to the current sun position, taking both
        // azimuth and altitude into account. Altitude is what distinguishes a
        // day frame (sun above the horizon) from a night frame (below it), so
        // matching on azimuth alone could select a bright frame at night.
        let index = self.select_index(azimuth, altitude).unwrap_or(0);

        tracing::debug!(
            target_azimuth = azimuth,
            target_altitude = altitude,
            matched_index = index,
            matched_src = self.buffer.get(index).map(|item| item.src.display().to_string()).unwrap_or_else(|| "none".to_string()),
            "setting current wallpaper index based on current solar position"
        );

        self.current = index;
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

/// Great-circle angular distance (in radians) between two points on the sky,
/// each given as `(azimuth, altitude)` in degrees.
fn angular_distance(az1: f64, alt1: f64, az2: f64, alt2: f64) -> f64 {
    let (az1, alt1, az2, alt2) = (
        az1.to_radians(),
        alt1.to_radians(),
        az2.to_radians(),
        alt2.to_radians(),
    );
    let cos_d = alt1.sin() * alt2.sin() + alt1.cos() * alt2.cos() * (az1 - az2).cos();
    cos_d.clamp(-1.0, 1.0).acos()
}

/// Current sun position as `(azimuth, altitude)` in degrees for the given time
/// and location, using the SPA algorithm (consistent everywhere else).
fn sun_position(time: chrono::DateTime<chrono::Local>, lat: f64, lon: f64) -> (f64, f64) {
    let delta_t = DeltaT::estimate_from_date_like(time).unwrap();
    let pos = solar_positioning::spa::solar_position(time, lat, lon, 0.0, delta_t, None).unwrap();
    // `solar_positioning` reports the zenith angle; altitude is its complement.
    (pos.azimuth(), 90.0 - pos.zenith_angle())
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
                let (azimuth, altitude) = sun_position(current_time, lat, lon);

                tracing::debug!(
                    current_azimuth = azimuth,
                    current_altitude = altitude,
                    "computed current solar position for dynamic wallpaper initialization"
                );

                buffer.set_current_position(azimuth, altitude);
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
        self.buffer.time_till_next_image(self.lat, self.lon)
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

#[cfg(test)]
mod tests {
    use super::*;
    use ordered_float::NotNan;

    fn frame(az: f64, alt: f64) -> ParsedWallpaper {
        ParsedWallpaper {
            src: PathBuf::from(format!("{az}_{alt}.png")),
            properties: Properties::Solar(SolarProperties {
                azimuth: NotNan::new(az).unwrap(),
                altitude: NotNan::new(alt).unwrap(),
            }),
        }
    }

    /// Frames from the real "Kueste" wallpaper, sorted by azimuth as the buffer
    /// is. Note there is no keyframe in the northern sky (azimuth 340°..57°),
    /// which is where the sun sits during the night in Germany.
    fn kueste() -> CircularWallpaperBuffer {
        let buffer = vec![
            frame(57.48, -11.39),
            frame(75.31, 0.42),
            frame(83.75, 6.07),
            frame(108.06, 22.79),
            frame(156.0, 42.02),
            frame(219.71, 38.03),
            frame(255.38, 20.44),
            frame(276.88, 5.4),
            frame(285.01, 0.02),
            frame(291.57, -4.92),
            frame(306.72, -13.96),
            frame(340.25, -25.41),
        ];
        let capacity = buffer.len();
        CircularWallpaperBuffer {
            buffer,
            wallpaper_type: WallpaperType::Solar,
            capacity,
            current: 0,
        }
    }

    /// Regression test for the original bug: at night the sun is below the
    /// horizon, so a frame with negative altitude must be selected even though
    /// some bright (positive-altitude) frame may have a closer azimuth.
    #[test]
    fn night_selects_below_horizon_frame() {
        let buffer = kueste();
        // ~01:00 in Germany in summer: sun in the NNE, well below the horizon.
        let index = buffer.select_index(25.0, -15.0).unwrap();
        let altitude = f64::from(buffer.buffer[index].properties.as_solar().unwrap().altitude);
        assert!(
            altitude < 0.0,
            "expected a below-horizon (dark) frame at night, got altitude {altitude}"
        );
    }

    /// The time-until-next-image search must terminate quickly and never report
    /// an instant (0s) transition, which previously caused rapid cycling.
    #[test]
    fn time_till_next_is_bounded_and_nonzero() {
        let mut buffer = kueste();
        for current in 0..buffer.len() {
            buffer.current = current;
            if let Some(secs) = buffer.time_till_next_image(50.7755, 6.0826) {
                assert!(secs >= 60, "transition should be at least one step away");
            }
        }
    }
}
