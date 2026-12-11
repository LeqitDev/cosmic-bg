// SPDX-License-Identifier: MPL-2.0

//! Dynamic (HEIF/HEIC) wallpaper sources.
//!
//! A [`Source::Dynamic`](crate::Source::Dynamic) either names one wallpaper
//! file, or a directory of them. For a directory, one of its wallpapers is
//! picked once per boot: the pick is remembered in the background state,
//! along with the kernel's boot ID, so that logging in again, switching
//! between dark and light mode, or restarting cosmic-bg all keep showing the
//! same wallpaper until the machine is rebooted.

use std::path::{Path, PathBuf};

use rand::seq::IndexedRandom;
use serde::{Deserialize, Serialize};

use crate::SamplingMethod;
use crate::state::State;
use cosmic_config::{ConfigGet, ConfigSet};

/// Key in the background state holding this boot's picks.
pub const BOOT_PICKS: &str = "boot-picks";

/// Identifies the running boot. Changes on every reboot.
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

/// Wallpapers picked from directories, and the boot they were picked in.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct BootPicks {
    /// The boot `picks` were made in.
    pub boot_id: String,
    /// `(directory, wallpaper)` picked in this boot.
    pub picks: Vec<(PathBuf, PathBuf)>,
    /// `(directory, wallpaper)` picked in the boot before, so that a new
    /// boot can avoid showing the same wallpaper again.
    pub previous: Vec<(PathBuf, PathBuf)>,
}

impl BootPicks {
    fn pick_for<'a>(list: &'a [(PathBuf, PathBuf)], dir: &Path) -> Option<&'a Path> {
        list.iter()
            .find(|(picked_dir, _)| picked_dir == dir)
            .map(|(_, file)| file.as_path())
    }

    /// Start a new boot, keeping what the last one picked as `previous`.
    fn start_boot(&mut self, boot_id: &str) {
        if self.boot_id == boot_id {
            return;
        }

        self.boot_id = boot_id.to_owned();
        if !self.picks.is_empty() {
            self.previous = std::mem::take(&mut self.picks);
        }
    }

    /// This boot's wallpaper from `dir`, out of `candidates`, picking one if
    /// there is none yet or it is no longer among them. Returns the wallpaper
    /// and whether `self` changed.
    fn resolve<R: rand::Rng + ?Sized>(
        &mut self,
        boot_id: &str,
        dir: &Path,
        candidates: &[PathBuf],
        sampling: SamplingMethod,
        rng: &mut R,
    ) -> (Option<PathBuf>, bool) {
        let before = self.clone();
        self.start_boot(boot_id);

        if let Some(file) = Self::pick_for(&self.picks, dir)
            && candidates.iter().any(|candidate| candidate == file)
        {
            let file = file.to_path_buf();
            let changed = *self != before;
            return (Some(file), changed);
        }

        let previous = Self::pick_for(&self.picks, dir)
            .or_else(|| Self::pick_for(&self.previous, dir))
            .map(Path::to_path_buf);
        let picked = choose(candidates, previous.as_deref(), sampling, rng);

        self.picks.retain(|(picked_dir, _)| picked_dir != dir);
        if let Some(file) = &picked {
            self.picks.push((dir.to_path_buf(), file.clone()));
        }

        let changed = *self != before;
        (picked, changed)
    }
}

/// Whether `path` names a HEIF/HEIC file, judging by its extension.
#[must_use]
pub fn is_dynamic_wallpaper(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("heic") || ext.eq_ignore_ascii_case("heif"))
}

/// The dynamic wallpapers directly within `dir`, sorted by path.
#[must_use]
pub fn dynamic_wallpapers(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut wallpapers = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && is_dynamic_wallpaper(path))
        .collect::<Vec<_>>();
    wallpapers.sort();
    wallpapers
}

/// The wallpaper file a dynamic source shows: `path` itself if it is a file,
/// or the wallpaper picked from it for this boot if it is a directory.
///
/// Picking writes to the background state. Returns `None` for a directory
/// without wallpapers, or a path that does not exist.
#[must_use]
pub fn resolve_dynamic(path: &Path, sampling: SamplingMethod) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    if path.is_file() {
        return Some(path);
    }
    if !path.is_dir() {
        return None;
    }

    let candidates = dynamic_wallpapers(&path);
    let state = State::state()
        .inspect_err(|why| tracing::error!(?why, "cannot open background state"))
        .ok();
    let mut picks = state
        .as_ref()
        .and_then(|state| state.get::<BootPicks>(BOOT_PICKS).ok())
        .unwrap_or_default();

    let (picked, changed) =
        picks.resolve(&boot_id(), &path, &candidates, sampling, &mut rand::rng());

    if changed
        && let Some(state) = state
        && let Err(why) = state.set(BOOT_PICKS, picks)
    {
        tracing::error!(
            ?why,
            "failed to remember the dynamic wallpaper picked for this boot"
        );
    }

    tracing::debug!(dir = ?path, ?picked, changed, "resolved dynamic wallpaper directory");
    picked
}

/// The wallpaper already picked from directory `dir` in this boot, if any,
/// without picking one. For showing what cosmic-bg displays.
#[must_use]
pub fn current_pick(dir: &Path) -> Option<PathBuf> {
    let dir = dir.canonicalize().ok()?;
    let picks = State::state().ok()?.get::<BootPicks>(BOOT_PICKS).ok()?;
    if picks.boot_id != boot_id() {
        return None;
    }

    BootPicks::pick_for(&picks.picks, &dir)
        .filter(|file| file.is_file())
        .map(Path::to_path_buf)
}

/// The running boot's ID. Without one, every process counts as a new boot.
fn boot_id() -> String {
    std::fs::read_to_string(BOOT_ID_PATH)
        .map(|id| id.trim().to_owned())
        .ok()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("process-{}", std::process::id()))
}

/// Pick a wallpaper out of `candidates`, given the one picked last time.
///
/// `Random` picks any but `previous`, unless that is the only one;
/// `Alphanumeric` picks the one following `previous`.
fn choose<R: rand::Rng + ?Sized>(
    candidates: &[PathBuf],
    previous: Option<&Path>,
    sampling: SamplingMethod,
    rng: &mut R,
) -> Option<PathBuf> {
    match sampling {
        SamplingMethod::Random => {
            let others = candidates
                .iter()
                .filter(|candidate| Some(candidate.as_path()) != previous)
                .collect::<Vec<_>>();

            if others.is_empty() {
                candidates.first().cloned()
            } else {
                others.choose(rng).map(|file| (*file).clone())
            }
        }

        SamplingMethod::Alphanumeric => {
            let next = previous
                .and_then(|previous| candidates.iter().position(|c| c == previous))
                .map_or(0, |index| index + 1);
            candidates.get(next).or_else(|| candidates.first()).cloned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|name| PathBuf::from("/walls").join(name))
            .collect()
    }

    #[test]
    fn extension_filter() {
        assert!(is_dynamic_wallpaper(Path::new("a/Kueste_6k.heic")));
        assert!(is_dynamic_wallpaper(Path::new("a/b.HEIF")));
        assert!(!is_dynamic_wallpaper(Path::new("a/b.png")));
        assert!(!is_dynamic_wallpaper(Path::new("a/heic")));
    }

    #[test]
    fn lists_only_dynamic_wallpapers_sorted() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["b.heic", "a.HEIC", "c.png", "d.heif"] {
            std::fs::File::create(dir.path().join(name)).unwrap();
        }
        std::fs::create_dir(dir.path().join("sub.heic")).unwrap();

        let found = dynamic_wallpapers(dir.path());
        let names = found
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, ["a.HEIC", "b.heic", "d.heif"]);
    }

    #[test]
    fn random_avoids_previous() {
        let candidates = paths(&["a.heic", "b.heic"]);
        let mut rng = StdRng::seed_from_u64(7);
        for _ in 0..32 {
            let picked = choose(
                &candidates,
                Some(&candidates[0]),
                SamplingMethod::Random,
                &mut rng,
            );
            assert_eq!(picked.as_ref(), Some(&candidates[1]));
        }
    }

    #[test]
    fn random_with_single_candidate_repeats_it() {
        let candidates = paths(&["a.heic"]);
        let mut rng = StdRng::seed_from_u64(7);
        let picked = choose(
            &candidates,
            Some(&candidates[0]),
            SamplingMethod::Random,
            &mut rng,
        );
        assert_eq!(picked.as_ref(), Some(&candidates[0]));
        assert_eq!(choose(&[], None, SamplingMethod::Random, &mut rng), None);
    }

    #[test]
    fn alphanumeric_steps_and_wraps() {
        let candidates = paths(&["a.heic", "b.heic", "c.heic"]);
        let mut rng = StdRng::seed_from_u64(7);
        let next = |previous: Option<&PathBuf>, rng: &mut StdRng| {
            choose(
                &candidates,
                previous.map(PathBuf::as_path),
                SamplingMethod::Alphanumeric,
                rng,
            )
        };
        assert_eq!(next(None, &mut rng).as_ref(), Some(&candidates[0]));
        assert_eq!(
            next(Some(&candidates[0]), &mut rng).as_ref(),
            Some(&candidates[1])
        );
        assert_eq!(
            next(Some(&candidates[2]), &mut rng).as_ref(),
            Some(&candidates[0])
        );
    }

    #[test]
    fn keeps_pick_within_a_boot_and_changes_on_reboot() {
        let dir = Path::new("/walls");
        let candidates = paths(&["a.heic", "b.heic", "c.heic"]);
        let mut rng = StdRng::seed_from_u64(1);
        let mut picks = BootPicks::default();

        let (first, changed) =
            picks.resolve("boot-1", dir, &candidates, SamplingMethod::Random, &mut rng);
        assert!(changed);
        let first = first.unwrap();

        for _ in 0..16 {
            let (again, changed) =
                picks.resolve("boot-1", dir, &candidates, SamplingMethod::Random, &mut rng);
            assert_eq!(again.as_ref(), Some(&first));
            assert!(!changed);
        }

        let (rebooted, changed) =
            picks.resolve("boot-2", dir, &candidates, SamplingMethod::Random, &mut rng);
        assert!(changed);
        assert_ne!(rebooted.as_ref(), Some(&first));
        assert_eq!(picks.previous, vec![(dir.to_path_buf(), first)]);
    }

    #[test]
    fn repicks_when_the_picked_file_is_gone() {
        let dir = Path::new("/walls");
        let all = paths(&["a.heic", "b.heic"]);
        let mut rng = StdRng::seed_from_u64(3);
        let mut picks = BootPicks {
            boot_id: "boot-1".into(),
            picks: vec![(dir.to_path_buf(), all[0].clone())],
            previous: Vec::new(),
        };

        let (picked, changed) =
            picks.resolve("boot-1", dir, &all[1..], SamplingMethod::Random, &mut rng);
        assert!(changed);
        assert_eq!(picked.as_ref(), Some(&all[1]));
        assert_eq!(picks.picks, vec![(dir.to_path_buf(), all[1].clone())]);
    }

    #[test]
    fn directories_are_picked_independently() {
        let mut rng = StdRng::seed_from_u64(5);
        let mut picks = BootPicks::default();
        let one = vec![PathBuf::from("/one/a.heic")];
        let two = vec![PathBuf::from("/two/b.heic")];

        picks.resolve(
            "boot",
            Path::new("/one"),
            &one,
            SamplingMethod::Random,
            &mut rng,
        );
        let (picked, _) = picks.resolve(
            "boot",
            Path::new("/two"),
            &two,
            SamplingMethod::Random,
            &mut rng,
        );
        assert_eq!(picked.as_ref(), Some(&two[0]));
        assert_eq!(picks.picks.len(), 2);
    }
}
