use std::{fs, hash::Hasher, io::Read, path::Path};

use crate::{
    cache::Cache,
    heif,
    wallpaper::{self, Wallpaper, unpack},
};

/// What to do when a wallpaper has not been unpacked into the cache yet.
///
/// Unpacking is slow — tens of seconds for a large file — so callers that must
/// not block can refuse it and use the wallpaper only once something else has
/// prepared it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnCacheMiss {
    Unpack,
    Fail,
}

/// Unpacks HEIF files and loads them into `Wallpaper` structs, while transparently caching them.
#[derive(Debug)]
pub struct WallpaperLoader {
    cache: Cache,
}

impl WallpaperLoader {
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            cache: Cache::find("wallpapers")?,
        })
    }

    /// Load given file into `Wallpaper` struct.
    ///
    /// Each loaded file is persistently cached and will be loaded from cache if requested again.
    pub fn load<P: AsRef<Path>>(
        &mut self,
        path: P,
        on_cache_miss: OnCacheMiss,
    ) -> Result<Wallpaper, Box<dyn std::error::Error>> {
        tracing::debug!(path = ?path.as_ref(), "loading dynamic wallpaper from path");
        heif::validate_file(&path)?;

        let hash = hash_file(&path)?;
        let cache_dir = self.cache.entry(&hash)?;
        if !wallpaper::is_unpacked(&cache_dir) {
            if on_cache_miss == OnCacheMiss::Fail {
                return Err(format!(
                    "dynamic wallpaper {} has not been unpacked yet",
                    path.as_ref().display()
                )
                .into());
            }

            tracing::debug!(cache_dir = ?cache_dir, hash, "dynamic wallpaper cache miss, unpacking");
            if let Err(why) = unpack(&path, &cache_dir) {
                // Leave no half-unpacked entry behind for the next attempt.
                self.cache.remove_entry(&hash);
                return Err(why);
            }
        }

        tracing::debug!(cache_dir = ?cache_dir, "loading dynamic wallpaper from cache");
        Wallpaper::load(&cache_dir)
    }
}

fn hash_file<P: AsRef<Path>>(path: P) -> Result<String, Box<dyn std::error::Error>> {
    const BUFFER_LEN: usize = 1024;
    let mut buffer = [0u8; BUFFER_LEN];

    let mut file = fs::File::open(&path)?;
    let mut hasher = seahash::SeaHasher::new();

    loop {
        let read_count = file.read(&mut buffer)?;
        hasher.write(&buffer[..read_count]);

        if read_count != BUFFER_LEN {
            break;
        }
    }

    let hash_bytes = hasher.finish();
    Ok(format!("{hash_bytes:x}"))
}
