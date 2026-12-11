use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, NaiveTime, TimeDelta};
use image::DynamicImage;
use solar_positioning::time::DeltaT;

use crate::{
    heif,
    wallpaper::{self, properties::Properties},
};

/// Location used to compute the sun's position when the caller has none.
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

/// How far ahead the sun's altitude is compared to tell rising from setting.
const RISING_PROBE: TimeDelta = TimeDelta::minutes(1);

/// Spacing of the samples used to find the sun's highest altitude of a day.
/// The altitude is nearly flat around solar noon, so this is plenty.
const PEAK_SAMPLE_STEP: TimeDelta = TimeDelta::minutes(5);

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
    /// Index of the image within the wallpaper file.
    image: usize,
    azimuth: f64,
    altitude: f64,
}

/// The keyframes of a solar wallpaper plus the one currently displayed.
#[derive(Debug)]
struct SolarSchedule {
    frames: Vec<SolarFrame>,
    current: usize,
    /// Indices of the keyframes shot while the sun was rising (in the east).
    rising: Vec<usize>,
    /// Indices of the keyframes shot while the sun was setting (in the west).
    setting: Vec<usize>,
    /// Highest sun altitude among the keyframes.
    peak_altitude: f64,
}

/// What is needed to turn a point in time into a keyframe, computed once per
/// update or transition search.
#[derive(Debug, Clone, Copy)]
struct SunContext {
    delta_t: f64,
    /// Highest altitude the sun reaches on the day in question.
    day_peak: f64,
}

impl SunContext {
    fn new(time: DateTime<Local>, location: Location) -> Option<Self> {
        let delta_t = delta_t(time)?;

        // Sample a fixed (UTC) day rather than a window around `time`, so every
        // point in time of that day yields the same peak.
        let day_start = time.to_utc().with_time(NaiveTime::MIN).single()?;
        let mut day_peak = f64::NEG_INFINITY;
        let mut offset = TimeDelta::zero();
        while offset < TimeDelta::days(1) {
            let sample = (day_start + offset).with_timezone(&Local);
            let (_, altitude) = sun_position(sample, location, delta_t)?;
            day_peak = day_peak.max(altitude);
            offset += PEAK_SAMPLE_STEP;
        }

        Some(Self { delta_t, day_peak })
    }
}

impl SolarSchedule {
    /// Build a schedule from the wallpaper's properties. Fails for wallpapers
    /// without usable keyframes, so the caller can fall back to a static source.
    fn new(properties: Properties, image_count: usize) -> Result<Self, Box<dyn std::error::Error>> {
        let properties = match properties {
            Properties::Solar(properties) => properties,
            // TODO: time-based and appearance-based wallpapers are unsupported.
            Properties::H24(_) => {
                return Err("time based (h24) dynamic wallpapers are not supported yet".into());
            }
            Properties::Appearance(_) => {
                return Err(
                    "appearance based (light/dark) dynamic wallpapers are not supported yet".into(),
                );
            }
        };

        let mut frames = Vec::with_capacity(properties.solar_info.len());
        for item in properties.solar_info {
            if item.index >= image_count {
                return Err(format!(
                    "wallpaper properties reference image {}, but the file holds only {image_count}",
                    item.index,
                )
                .into());
            }

            frames.push(SolarFrame {
                image: item.index,
                azimuth: f64::from(item.azimuth),
                altitude: f64::from(item.altitude),
            });
        }

        if frames.is_empty() {
            return Err("dynamic wallpaper has no keyframes".into());
        }

        Ok(Self::from_frames(frames))
    }

    /// `frames` must not be empty.
    fn from_frames(frames: Vec<SolarFrame>) -> Self {
        let by_altitude =
            |a: &usize, b: &usize| frames[*a].altitude.total_cmp(&frames[*b].altitude);
        let highest = (0..frames.len()).max_by(by_altitude).unwrap_or(0);
        let lowest = (0..frames.len()).min_by(by_altitude).unwrap_or(0);

        // The sun rises in the east everywhere on Earth, so the azimuth tells
        // on which half of the day a keyframe was shot. The highest and lowest
        // keyframes belong to both halves: they are where one hands over to
        // the other, at noon and in the middle of the night.
        let half = |rising: bool| -> Vec<usize> {
            (0..frames.len())
                .filter(|&index| {
                    index == highest
                        || index == lowest
                        || (frames[index].azimuth.rem_euclid(360.0) < 180.0) == rising
                })
                .collect()
        };

        Self {
            rising: half(true),
            setting: half(false),
            peak_altitude: frames[highest].altitude,
            current: 0,
            frames,
        }
    }

    /// Index of the image of the keyframe currently displayed.
    fn current(&self) -> usize {
        self.frames[self.current].image
    }

    /// Index of the keyframe matching a sun at `altitude` (degrees) that is
    /// either rising or setting, on a day where it peaks at `day_peak`.
    ///
    /// Keyframes are matched on altitude, because that is what decides how
    /// bright it is outside. Matching on the position in the sky instead goes
    /// wrong whenever the sun takes another path than on the day the wallpaper
    /// was shot: a winter sun sets far further south than a summer one, where
    /// the closest keyframes are those of a bright afternoon.
    fn select(&self, altitude: f64, rising: bool, day_peak: f64) -> usize {
        // Below the horizon the altitude is used as is, so twilight and night
        // frames show when it is actually that dark. Above it, the altitude is
        // stretched to the range of the keyframes: sunrise and sunset stay
        // where they are, and the midday frames are shown even on days where
        // the sun stays lower than on the day the wallpaper was shot.
        let target = if altitude > 0.0 && day_peak > 0.0 && self.peak_altitude > 0.0 {
            (altitude * self.peak_altitude / day_peak).min(self.peak_altitude)
        } else {
            altitude
        };

        let candidates = if rising { &self.rising } else { &self.setting };
        candidates
            .iter()
            .copied()
            .min_by(|a, b| {
                let dist_a = (self.frames[*a].altitude - target).abs();
                let dist_b = (self.frames[*b].altitude - target).abs();
                dist_a.total_cmp(&dist_b)
            })
            .unwrap_or(0)
    }

    /// Index of the keyframe to display at the given point in time.
    fn index_at(
        &self,
        time: DateTime<Local>,
        location: Location,
        sun: SunContext,
    ) -> Option<usize> {
        let (_, altitude) = sun_position(time, location, sun.delta_t)?;
        let (_, altitude_soon) = sun_position(time + RISING_PROBE, location, sun.delta_t)?;
        Some(self.select(altitude, altitude_soon > altitude, sun.day_peak))
    }

    /// Select the keyframe matching the sun's position at `now`. Returns whether
    /// this changed the displayed image.
    fn update(&mut self, now: DateTime<Local>, location: Location) -> bool {
        let Some(sun) = SunContext::new(now, location) else {
            return false;
        };
        let Some(index) = self.index_at(now, location, sun) else {
            return false;
        };

        // Compare images rather than keyframes: a wallpaper may reference the same
        // image from several keyframes, and redrawing costs a decode plus a
        // rescale of a very large image.
        let changed = self.frames[index].image != self.frames[self.current].image;

        tracing::debug!(
            from_index = self.current,
            to_index = index,
            image = self.frames[index].image,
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

        let sun = SunContext::new(now, location)?;
        let mut coarse = TimeDelta::zero();

        while coarse < SEARCH_HORIZON {
            let next_coarse = (coarse + COARSE_STEP).min(SEARCH_HORIZON);

            if self.index_at(now + next_coarse, location, sun)? == self.current {
                coarse = next_coarse;
                continue;
            }

            // The transition lies within (coarse, next_coarse]; walk it out at
            // the finer resolution.
            let mut fine = coarse + FINE_STEP;
            while fine < next_coarse {
                if self.index_at(now + fine, location, sun)? != self.current {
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

/// Decode image `index` of the dynamic wallpaper at `path`.
///
/// Takes a couple of seconds for the 8K+ images these wallpapers are made of,
/// so this is a free function that can run on another thread than the one
/// holding the [`DynamicWallpaperManager`].
pub fn decode_image<P: AsRef<Path>>(
    path: P,
    index: usize,
) -> Result<DynamicImage, Box<dyn std::error::Error>> {
    let heif_ctx = heif::from_file(path)?;
    Ok(DynamicImage::ImageRgb8(heif::decode_image(
        &heif_ctx, index,
    )?))
}

/// A preview of the dynamic wallpaper at `path`, at most `max_size` pixels
/// wide and high: its embedded thumbnail if it has one, otherwise its primary
/// image scaled down.
///
/// Without an embedded thumbnail this decodes a whole image, which takes as
/// long as [`decode_image`].
pub fn decode_thumbnail<P: AsRef<Path>>(
    path: P,
    max_size: u32,
) -> Result<DynamicImage, Box<dyn std::error::Error>> {
    let heif_ctx = heif::from_file(path)?;
    let image = DynamicImage::ImageRgb8(heif::decode_primary_thumbnail(&heif_ctx)?);

    Ok(if image.width() > max_size || image.height() > max_size {
        image.thumbnail(max_size, max_size)
    } else {
        image
    })
}

/// Tracks which image of a dynamic wallpaper matches the sun's position.
#[derive(Debug)]
pub struct DynamicWallpaperManager {
    path: PathBuf,
    schedule: SolarSchedule,
    location: Location,
}

impl DynamicWallpaperManager {
    /// Read a wallpaper's schedule and select the image for the current time.
    ///
    /// Only reads the file's metadata, which is quick; no image is decoded.
    /// Without a `location`, a default one in western Germany is assumed.
    pub fn from_path<P: AsRef<Path>>(
        wall_path: P,
        location: Option<Location>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let path = wall_path.as_ref().to_path_buf();
        let location = location.unwrap_or(DEFAULT_LOCATION).validate()?;

        heif::validate_file(&path)?;
        let heif_ctx = heif::from_file(&path)?;
        let properties = wallpaper::read_properties(&heif_ctx)?;
        let mut schedule = SolarSchedule::new(properties, heif::image_count(&heif_ctx))?;

        schedule.update(Local::now(), location);

        tracing::debug!(
            ?path,
            frame_count = schedule.frames.len(),
            current_image = schedule.current(),
            latitude = location.latitude,
            longitude = location.longitude,
            "initialized dynamic wallpaper manager"
        );

        Ok(Self {
            path,
            schedule,
            location,
        })
    }

    /// Select the keyframe matching the current time. Returns whether this
    /// changed the displayed image.
    pub fn update(&mut self) -> bool {
        self.schedule.update(Local::now(), self.location)
    }

    /// The wallpaper file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Index of the image within the file that is to be displayed now. Pass it
    /// to [`decode_image`] along with [`Self::path`].
    pub fn image_index(&self) -> usize {
        self.schedule.current()
    }

    /// Decode the image that is to be displayed now. See [`decode_image`].
    pub fn decode_image(&self) -> Result<DynamicImage, Box<dyn std::error::Error>> {
        decode_image(&self.path, self.image_index())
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

    /// Frames from the real "Kueste" wallpaper, shot on a summer day: the sun
    /// sets at azimuth ~285° and peaks at 42°.
    fn kueste() -> SolarSchedule {
        let frames = [
            (57.48, -11.39),
            (75.31, 0.42),
            (83.75, 6.07),
            (108.06, 22.79),
            (156.0, 42.02),
            (219.71, 38.03),
            (255.38, 20.44),
            (276.88, 5.4),
            (285.01, 0.02),
            (291.57, -4.92),
            (306.72, -13.96),
            (340.25, -25.41),
        ];

        SolarSchedule::from_frames(
            frames
                .into_iter()
                .enumerate()
                .map(|(image, (azimuth, altitude))| SolarFrame {
                    image,
                    azimuth,
                    altitude,
                })
                .collect(),
        )
    }

    /// Winter and summer solstice: the days on which the sun's path differs
    /// the most from each other, and so from whatever day a wallpaper was shot.
    const DAYS: [(i32, u32, u32); 2] = [(2025, 12, 21), (2026, 6, 21)];

    /// A point in time given in UTC, so the tests do not depend on the time
    /// zone they run in. The default location is one to two hours ahead.
    fn at((year, month, day): (i32, u32, u32), hour: u32, minute: u32) -> DateTime<Local> {
        chrono::NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap()
            .and_utc()
            .with_timezone(&Local)
    }

    fn shown_altitude(schedule: &SolarSchedule, time: DateTime<Local>) -> f64 {
        let sun = SunContext::new(time, DEFAULT_LOCATION).unwrap();
        let index = schedule.index_at(time, DEFAULT_LOCATION, sun).unwrap();
        schedule.frames[index].altitude
    }

    /// Regression test: an hour after a winter sunset (16:30 local time) the
    /// sun stands in the south-west, where the closest keyframes in the sky
    /// are those of a summer afternoon. A dusk or night frame must be shown.
    #[test]
    fn winter_evening_selects_below_horizon_frame() {
        let altitude = shown_altitude(&kueste(), at(DAYS[0], 16, 30));
        assert!(
            altitude < 0.0,
            "expected a below-horizon (dark) frame, got altitude {altitude}"
        );
    }

    /// At no time of the day may a daylight frame be shown in the dark, or a
    /// night frame in daylight.
    #[test]
    fn brightness_matches_the_sun() {
        let schedule = kueste();

        for day in DAYS {
            for minute in 0..24 * 60 {
                let time = at(day, 0, 0) + TimeDelta::minutes(minute);
                let delta_t = delta_t(time).unwrap();
                let (_, sun_altitude) = sun_position(time, DEFAULT_LOCATION, delta_t).unwrap();
                let shown = shown_altitude(&schedule, time);

                // Around the horizon either kind of frame is a fair match.
                if sun_altitude < -6.0 {
                    assert!(
                        shown < 0.0,
                        "frame {shown}° with the sun at {sun_altitude}° ({time})"
                    );
                } else if sun_altitude > 6.0 {
                    assert!(
                        shown > 0.0,
                        "frame {shown}° with the sun at {sun_altitude}° ({time})"
                    );
                }
            }
        }
    }

    /// The wallpaper must actually advance over the course of a day: stepping a
    /// virtual clock by the reported wait must land on a different frame each
    /// time, and must cover the whole day without stalling.
    #[test]
    fn advances_through_the_day() {
        for day in DAYS {
            let mut schedule = kueste();
            let start = at(day, 0, 0);
            let mut now = start;
            let mut seen = Vec::new();

            schedule.update(now, DEFAULT_LOCATION);
            seen.push(schedule.current());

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
                seen.push(schedule.current());
            }

            seen.sort();
            seen.dedup();

            // The darkest frame is not reached in a summer night this far
            // north, where the sun stays within 16° of the horizon.
            assert!(
                seen.len() >= schedule.frames.len() - 1,
                "expected the keyframes to be shown over a day, got {} of {} on {day:?}",
                seen.len(),
                schedule.frames.len()
            );
        }
    }

    /// The coarse/fine search must find the same transition a naive minute by
    /// minute scan would.
    #[test]
    fn search_matches_exhaustive_scan() {
        let mut schedule = kueste();

        for day in DAYS {
            for hour in 0..24 {
                let now = at(day, hour, 0);
                schedule.update(now, DEFAULT_LOCATION);
                let sun = SunContext::new(now, DEFAULT_LOCATION).unwrap();

                let exhaustive = (1..=SEARCH_HORIZON.num_minutes())
                    .map(|minute| now + TimeDelta::minutes(minute))
                    .find(|time| {
                        schedule.index_at(*time, DEFAULT_LOCATION, sun) != Some(schedule.current)
                    })
                    .map(|time| (time - now).num_seconds() as u64);

                assert_eq!(
                    schedule.time_till_next(now, DEFAULT_LOCATION),
                    exhaustive,
                    "mismatch at {hour}:00 UTC on {day:?}"
                );
            }
        }
    }
}
