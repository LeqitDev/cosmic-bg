use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

/// Unpacked wallpapers are large (an 8K frame per keyframe), so entries that
/// have not been used for a while are dropped when the cache is opened.
const ENTRY_LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Abstraction over a cache directory. Manges multiple cache subdirectories accessed by
/// a string key.
#[derive(Debug)]
pub struct Cache {
    base_dir: PathBuf,
    pub entries: HashSet<String>,
}

impl Cache {
    /// Find user's cache directory and and create or load a cache of given name in it.
    ///
    /// E.g. `Cache::find("wallpapers")` will create a 'wallpapers' directory in
    /// the cosmic-bg directory in user's main cache directory.
    pub fn find(name: &str) -> Result<Self, Box<dyn std::error::Error>> {
        Self::in_dir(get_cache_dir()?.join(name))
    }

    /// Load cache from a given directory. Create it if it doesn't exist.
    fn in_dir<P: AsRef<Path>>(path: P) -> Result<Self, Box<dyn std::error::Error>> {
        let path = path.as_ref();

        if !path.exists() {
            fs::create_dir_all(path)?;
        }
        let entry_dirs = path
            .read_dir()?
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .flat_map(|entry| entry.file_name().into_string())
            .collect();

        let mut cache = Self {
            base_dir: path.to_path_buf(),
            entries: entry_dirs,
        };
        cache.remove_stale_entries();

        Ok(cache)
    }

    /// Get path to the dir for a given key. Create the dir if it doesn't exist.
    pub fn entry(&mut self, key: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let entry_path = self.get_entry(key);

        if self.entries.contains(key) {
            // Keep the entry alive: `remove_stale_entries` evicts by mtime.
            let _res = touch(&entry_path);
        } else {
            fs::create_dir(&entry_path)?;
            self.entries.insert(key.to_owned());
        }

        Ok(entry_path)
    }

    /// Remove the cache dir for a given key.
    pub fn remove_entry(&mut self, key: &str) {
        let entry_path = self.get_entry(key);
        if entry_path.is_dir()
            && let Err(why) = fs::remove_dir_all(&entry_path)
        {
            tracing::warn!(?why, path = ?entry_path, "could not remove cache entry");
            return;
        }
        self.entries.remove(key);
    }

    /// Drop entries that have not been used within [`ENTRY_LIFETIME`].
    fn remove_stale_entries(&mut self) {
        let stale: Vec<String> = self
            .entries
            .iter()
            .filter(|key| {
                let Ok(modified) = fs::metadata(self.get_entry(key)).and_then(|m| m.modified())
                else {
                    return false;
                };
                modified
                    .elapsed()
                    .is_ok_and(|elapsed| elapsed > ENTRY_LIFETIME)
            })
            .cloned()
            .collect();

        for key in stale {
            tracing::debug!(key, "removing stale dynamic wallpaper cache entry");
            self.remove_entry(&key);
        }
    }

    /// Construct path to cache dir for a given key. Does not check whether the dir exists or not!
    fn get_entry(&self, key: &str) -> PathBuf {
        self.base_dir.join(key)
    }
}

/// Set a directory's modification time to now.
fn touch(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    Ok(fs::File::open(path)?.set_times(fs::FileTimes::new().set_modified(SystemTime::now()))?)
}

fn get_cache_dir() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let cache = dirs::cache_dir()
        .ok_or("could not determine the user's cache directory")?
        .join("cosmic-bg");
    fs::create_dir_all(&cache)?;
    Ok(cache)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cache directory under the test's own temporary directory.
    fn tmp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("cosmic-bg-cache-test-{name}"));
        let _res = fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn creates_and_lists_entries() {
        let dir = tmp_dir("entries");
        let mut cache = Cache::in_dir(&dir).unwrap();
        assert!(cache.entries.is_empty());

        let entry = cache.entry("abc").unwrap();
        assert!(entry.is_dir());
        assert_eq!(cache.entry("abc").unwrap(), entry);

        let reopened = Cache::in_dir(&dir).unwrap();
        assert_eq!(reopened.entries, HashSet::from([String::from("abc")]));

        let _res = fs::remove_dir_all(&dir);
    }

    #[test]
    fn removes_stale_entries_only() {
        let dir = tmp_dir("stale");
        let mut cache = Cache::in_dir(&dir).unwrap();
        let fresh = cache.entry("fresh").unwrap();
        let stale = cache.entry("stale").unwrap();

        let long_ago = SystemTime::now() - ENTRY_LIFETIME - Duration::from_secs(60);
        fs::File::open(&stale)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(long_ago))
            .unwrap();

        let reopened = Cache::in_dir(&dir).unwrap();
        assert_eq!(reopened.entries, HashSet::from([String::from("fresh")]));
        assert!(fresh.is_dir());
        assert!(!stale.exists());

        let _res = fs::remove_dir_all(&dir);
    }
}
