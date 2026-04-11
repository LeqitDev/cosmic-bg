use std::{fs, hash::Hasher, io::Read, path::Path};

use crate::dynamic::{cache::Cache, wallpaper::{Wallpaper, unpack}};

/// Unpacks HEIF files and loads them into `Wallpaper` structs, while transparently caching them.
#[derive(Debug)]
pub struct WallpaperLoader {
    cache: Cache,
}

impl WallpaperLoader {
    pub fn new() -> Self {
        Self {
            cache: Cache::find("wallpapers"),
        }
    }

    /// Load given file into `Wallpaper` struct.
    ///
    /// Each loaded file is persistently cached and will be loaded from cache if requested again.
    pub fn load<P: AsRef<Path>>(&mut self, path: P) -> Result<Wallpaper, Box<dyn std::error::Error>> {
        tracing::debug!(path = ?path.as_ref(), "loading dynamic wallpaper from path");
        let hash = hash_file(&path)?;
        let cache_dir = self.cache.entry(&hash);
        if cache_dir.read_dir().unwrap().next().is_none() {
            tracing::debug!(cache_dir = ?cache_dir, hash, "dynamic wallpaper cache miss, unpacking");
            unpack(&path, &cache_dir)?;
        }

        tracing::debug!(cache_dir = ?cache_dir, "loading dynamic wallpaper from cache");
        Wallpaper::load(&cache_dir)
    }

    /// Clear the wallpaper loader cache. Optionally skips one wallpaper with a given pahth.
    pub fn clear_cache<P: AsRef<Path>>(&mut self, skip_wall_path: Option<P>) {
        let mut entries_to_clear = self.cache.entries.clone();

        if let Some(skip_wall_path) = skip_wall_path {
            let skip_wall_hash = hash_file(&skip_wall_path).expect("wallpaper hashing failed");
            entries_to_clear.remove(&skip_wall_hash);
        }

        for hash in entries_to_clear {
            self.cache.remove_entry(&hash);
        }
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