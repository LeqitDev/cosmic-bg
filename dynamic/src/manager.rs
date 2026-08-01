use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, TimeDelta};
use solar_positioning::time::DeltaT;

use crate::{
    loader::{OnCacheMiss, WallpaperLoader},
    wallpaper::{self, Wallpaper},
};

/// Location used to compute the sun's position.
// TODO: read this from the configuration instead of assuming a fixed location.
const DEFAULT_LOCATION: Location = Location {
    latitude: 50.7755,
    longitude: 6.0826,
};

/// How far ahead the next transition is searched for.
const SEARCH_HORIZON: TimeDelta = TimeDelta::days(1);

/// Step size of the coarse pass of the transition search. Must be smaller than
/// the shortest gap between two keyframes; frames cluster around sunrise and
/// sunset, but never closer than ~30 minutes in practice.
const COARSE_STEP: TimeDelta = TimeDelta::minutes(5);

/// Resolution the transition search is refined to, and therefore the maximum
/// delay between a transition being due and the wallpaper being redrawn.
const FINE_STEP: TimeDelta = TimeDelta::minutes(1);

/// Geographic location on Earth, in degrees.
#[derive(Debug, Clone, Copy)]
pub struct Location {
    pub latitude: f64,
    pub longitude: f64,
}

impl Location {
    fn validate(self) -> Result<Self, Box<dyn std::error::Error>> {
        if !(-90.0..=90.0).contains(&self.latitude)
            || !(-180.0..=180.0).contains(&self.longitude)
            || self.latitude.is_nan()
            || self.longitude.is_nan()
        {
            return Err(format!("invalid location: {}, {}", self.latitude, self.longitude).into());
        }
        Ok(self)
    }
}

/// A single keyframe of a sun-position based wallpaper: the image to show when
/// the sun stands at `azimuth` / `altitude` (degrees).
#[derive(Debug)]
struct SolarFrame {
    src: PathBuf,
    azimuth: f64,
    altitude: f64,
}

/// The keyframes of a solar wallpaper plus the one currently displayed.
#[derive(Debug)]
struct SolarSchedule {
    frames: Vec<SolarFrame>,
    current: usize,
}

impl SolarSchedule {
    /// Build a schedule from the wallpaper's properties. Fails for wallpapers
    /// without usable keyframes, so the caller can fall back to a static source.
    fn new(wallpaper: Wallpaper) -> Result<Self, Box<dyn std::error::Error>> {
        let properties = match wallpaper.properties {
            wallpaper::properties::Properties::Solar(properties) => properties,
            // TODO: time-based and appearance-based wallpapers are unsupported.
            wallpaper::properties::Properties::H24(_) => {
                return Err("time based (h24) dynamic wallpapers are not supported yet".into());
            }
            wallpaper::properties::Properties::Appearance(_) => {
                return Err(
                    "appearance based (light/dark) dynamic wallpapers are not supported yet".into(),
                );
            }
        };

        let mut frames = Vec::with_capacity(properties.solar_info.len());
        for item in properties.solar_info {
            let Some(src) = wallpaper.images.get(item.index) else {
                return Err(format!(
                    "wallpaper properties reference image {}, but only {} were unpacked",
                    item.index,
                    wallpaper.images.len()
                )
                .into());
            };

            frames.push(SolarFrame {
                src: src.clone(),
                azimuth: f64::from(item.azimuth),
                altitude: f64::from(item.altitude),
            });
        }

        if frames.is_empty() {
            return Err("dynamic wallpaper has no keyframes".into());
        }

        Ok(Self { frames, current: 0 })
    }

    fn current(&self) -> &Path {
        &self.frames[self.current].src
    }

    /// Index of the keyframe whose solar position is closest to the given one,
    /// measured as angular distance on the sphere (azimuth *and* altitude).
    ///
    /// Altitude is what distinguishes a day frame (sun above the horizon) from a
    /// night frame (below it), so matching on azimuth alone could select a bright
    /// frame at night.
    fn select(&self, azimuth: f64, altitude: f64) -> usize {
        self.frames
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                let dist_a = angular_distance(a.azimuth, a.altitude, azimuth, altitude);
                let dist_b = angular_distance(b.azimuth, b.altitude, azimuth, altitude);
                dist_a.total_cmp(&dist_b)
            })
            .map_or(0, |(index, _)| index)
    }

    /// Index of the keyframe to display at the given point in time.
    fn index_at(&self, time: DateTime<Local>, location: Location, delta_t: f64) -> Option<usize> {
        let (azimuth, altitude) = sun_position(time, location, delta_t)?;
        Some(self.select(azimuth, altitude))
    }

    /// Select the keyframe matching the sun's position at `now`. Returns whether
    /// this changed the displayed image.
    fn update(&mut self, now: DateTime<Local>, location: Location) -> bool {
        let Some(delta_t) = delta_t(now) else {
            return false;
        };
        let Some(index) = self.index_at(now, location, delta_t) else {
            return false;
        };

        // Compare paths rather than indices: a wallpaper may reference the same
        // image from several keyframes, and redrawing costs a decode plus a
        // rescale of a very large image.
        let changed = self.frames[index].src != self.frames[self.current].src;

        tracing::debug!(
            from_index = self.current,
            to_index = index,
            src = ?self.frames[index].src,
            changed,
            "selected dynamic wallpaper keyframe"
        );

        self.current = index;
        changed
    }

    /// Seconds until the displayed keyframe stops being the closest one, i.e.
    /// until [`Self::update`] would pick a different frame.
    ///
    /// Searches forward in coarse steps and refines the bracket it finds, so a
    /// full day is covered with a few hundred solar position computations
    /// instead of one per minute.
    fn time_till_next(&self, now: DateTime<Local>, location: Location) -> Option<u64> {
        // A single frame never transitions.
        if self.frames.len() < 2 {
            return None;
        }

        let delta_t = delta_t(now)?;
        let mut coarse = TimeDelta::zero();

        while coarse < SEARCH_HORIZON {
            let next_coarse = (coarse + COARSE_STEP).min(SEARCH_HORIZON);

            if self.index_at(now + next_coarse, location, delta_t)? == self.current {
                coarse = next_coarse;
                continue;
            }

            // The transition lies within (coarse, next_coarse]; walk it out at
            // the finer resolution.
            let mut fine = coarse + FINE_STEP;
            while fine < next_coarse {
                if self.index_at(now + fine, location, delta_t)? != self.current {
                    break;
                }
                fine += FINE_STEP;
            }

            let fine = fine.min(next_coarse);
            tracing::debug!(
                at = (now + fine).format("%Y-%m-%d %H:%M:%S").to_string(),
                from_index = self.current,
                seconds = fine.num_seconds(),
                "found next solar transition"
            );
            return u64::try_from(fine.num_seconds()).ok();
        }

        tracing::debug!("no solar transition within the search horizon");
        None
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

/// Difference between terrestrial and universal time, in seconds. Varies on the
/// scale of years, so one estimate covers the whole search.
fn delta_t(time: DateTime<Local>) -> Option<f64> {
    match DeltaT::estimate_from_date_like(time) {
        Ok(delta_t) => Some(delta_t),
        Err(why) => {
            tracing::warn!(?why, "could not estimate delta t for dynamic wallpaper");
            None
        }
    }
}

/// Sun position as `(azimuth, altitude)` in degrees for the given time and
/// location, using the SPA algorithm.
fn sun_position(time: DateTime<Local>, location: Location, delta_t: f64) -> Option<(f64, f64)> {
    match solar_positioning::spa::solar_position(
        time,
        location.latitude,
        location.longitude,
        0.0,
        delta_t,
        None,
    ) {
        // `solar_positioning` reports the zenith angle; altitude is its complement.
        Ok(position) => Some((position.azimuth(), 90.0 - position.zenith_angle())),
        Err(why) => {
            tracing::warn!(?why, "could not compute solar position");
            None
        }
    }
}

#[derive(Debug)]
pub struct DynamicWallpaperManager {
    schedule: SolarSchedule,
    location: Location,
}

impl DynamicWallpaperManager {
    /// Load a wallpaper, unpacking it into the cache if that has not happened
    /// yet. The first load of a file takes tens of seconds.
    pub fn from_path<P: AsRef<Path>>(wall_path: P) -> Result<Self, Box<dyn std::error::Error>> {
        Self::load(wall_path, OnCacheMiss::Unpack)
    }

    /// Load a wallpaper only if it has already been unpacked into the cache,
    /// failing instead of unpacking it.
    ///
    /// For callers that must not block for a long time and can fall back to
    /// something else — the greeter, which reads a user's wallpaper while
    /// gathering their settings, relies on cosmic-bg having unpacked it during
    /// the user's session.
    pub fn from_cache<P: AsRef<Path>>(wall_path: P) -> Result<Self, Box<dyn std::error::Error>> {
        Self::load(wall_path, OnCacheMiss::Fail)
    }

    fn load<P: AsRef<Path>>(
        wall_path: P,
        on_cache_miss: OnCacheMiss,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let location = DEFAULT_LOCATION.validate()?;
        let wallpaper = WallpaperLoader::new()?.load(wall_path, on_cache_miss)?;
        let mut schedule = SolarSchedule::new(wallpaper)?;

        schedule.update(Local::now(), location);

        tracing::debug!(
            frame_count = schedule.frames.len(),
            current_image = ?schedule.current(),
            latitude = location.latitude,
            longitude = location.longitude,
            "initialized dynamic wallpaper manager"
        );

        Ok(Self { schedule, location })
    }

    /// Select the keyframe matching the current time. Returns whether this
    /// changed the displayed image.
    pub fn update(&mut self) -> bool {
        self.schedule.update(Local::now(), self.location)
    }

    pub fn image_path(&self) -> &Path {
        self.schedule.current()
    }

    /// Seconds until the displayed image is due to change, if that can be
    /// determined.
    pub fn time_to_next_image(&self) -> Option<u64> {
        self.schedule.time_till_next(Local::now(), self.location)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(azimuth: f64, altitude: f64) -> SolarFrame {
        SolarFrame {
            src: PathBuf::from(format!("{azimuth}_{altitude}.png")),
            azimuth,
            altitude,
        }
    }

    /// Frames from the real "Kueste" wallpaper. Note there is no keyframe in the
    /// northern sky (azimuth 340°..57°), which is where the sun sits during the
    /// night in Germany.
    fn kueste() -> SolarSchedule {
        SolarSchedule {
            frames: vec![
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
            ],
            current: 0,
        }
    }

    fn at(hour: u32, minute: u32) -> DateTime<Local> {
        Local::now()
            .with_time(chrono::NaiveTime::from_hms_opt(hour, minute, 0).unwrap())
            .unwrap()
    }

    /// Regression test for the original bug: at night the sun is below the
    /// horizon, so a frame with negative altitude must be selected even though
    /// some bright (positive-altitude) frame may have a closer azimuth.
    #[test]
    fn night_selects_below_horizon_frame() {
        let schedule = kueste();
        // ~01:00 in Germany in summer: sun in the NNE, well below the horizon.
        let index = schedule.select(25.0, -15.0);
        let altitude = schedule.frames[index].altitude;
        assert!(
            altitude < 0.0,
            "expected a below-horizon (dark) frame at night, got altitude {altitude}"
        );
    }

    /// The wallpaper must actually advance over the course of a day: stepping a
    /// virtual clock by the reported wait must land on a different frame each
    /// time, and must cover the whole day without stalling.
    #[test]
    fn advances_through_the_day() {
        let mut schedule = kueste();
        let start = at(0, 0);
        let mut now = start;
        let mut seen = Vec::new();

        schedule.update(now, DEFAULT_LOCATION);
        seen.push(schedule.current().to_path_buf());

        while let Some(seconds) = schedule.time_till_next(now, DEFAULT_LOCATION) {
            assert!(
                seconds >= FINE_STEP.num_seconds() as u64,
                "transition must be at least one step away, got {seconds}s"
            );

            now += TimeDelta::seconds(seconds as i64);
            if now >= start + SEARCH_HORIZON {
                break;
            }

            assert!(
                schedule.update(now, DEFAULT_LOCATION),
                "frame must change at the reported transition time ({now})"
            );
            seen.push(schedule.current().to_path_buf());
        }

        assert!(
            seen.len() >= schedule.frames.len(),
            "expected every keyframe to be shown over a day, got {} of {}",
            seen.len(),
            schedule.frames.len()
        );
    }

    /// The coarse/fine search must find the same transition a naive minute by
    /// minute scan would.
    #[test]
    fn search_matches_exhaustive_scan() {
        let mut schedule = kueste();

        for hour in 0..24 {
            let now = at(hour, 0);
            schedule.update(now, DEFAULT_LOCATION);
            let delta_t = delta_t(now).unwrap();

            let exhaustive = (1..=SEARCH_HORIZON.num_minutes())
                .map(|minute| now + TimeDelta::minutes(minute))
                .find(|time| {
                    schedule.index_at(*time, DEFAULT_LOCATION, delta_t) != Some(schedule.current)
                })
                .map(|time| (time - now).num_seconds() as u64);

            assert_eq!(
                schedule.time_till_next(now, DEFAULT_LOCATION),
                exhaustive,
                "mismatch at {hour}:00"
            );
        }
    }
}
