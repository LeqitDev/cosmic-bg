// SPDX-License-Identifier: MPL-2.0

//! Sun-position based dynamic wallpapers, as found in Apple's HEIF/HEIC
//! wallpaper files.
//!
//! A [`DynamicWallpaperManager`] reads the schedule stored in such a file, then
//! reports which of its images matches the sun's current position and when
//! that is due to change. The image itself is decoded straight from the file
//! with [`decode_image`] whenever it is needed.

mod heif;
mod manager;
mod wallpaper;

pub use manager::{DynamicWallpaperManager, Location, decode_image, decode_thumbnail};
