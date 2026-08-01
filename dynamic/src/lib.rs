// SPDX-License-Identifier: MPL-2.0

//! Sun-position based dynamic wallpapers, as found in Apple's HEIF/HEIC
//! wallpaper files.
//!
//! A [`DynamicWallpaperManager`] unpacks such a file into the user's cache
//! directory once, then reports which of its keyframes matches the sun's current
//! position and when that is due to change.

mod cache;
mod heif;
mod loader;
mod manager;
mod wallpaper;

pub use manager::DynamicWallpaperManager;
