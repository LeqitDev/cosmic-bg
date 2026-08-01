pub mod metadata;
pub mod properties;

use std::path::{Path, PathBuf};

use libheif_rs::HeifContext;
use metadata::AppleDesktop;
use properties::Properties;

use crate::dynamic::heif;

const PROPERTIES_NAME: &str = "properties.xml";

/// Unpacked wallpaper laying somewhere in the filesystem.
#[derive(Debug)]
pub struct Wallpaper {
    /// Paths of extracted images.
    pub images: Vec<PathBuf>,
    /// Wallpaper properties.
    pub properties: Properties,
}

impl Wallpaper {
    /// Load wallpaper from a directory it was unpacked to.
    pub fn load<P: AsRef<Path>>(dir_path: P) -> Result<Self, Box<dyn std::error::Error>> {
        let dir_path = dir_path.as_ref();

        let properties = Properties::from_xml_file(dir_path.join(PROPERTIES_NAME))?;
        let mut images: Vec<PathBuf> = Vec::with_capacity(properties.num_images());

        for i in 0..properties.num_images() {
            let image_path = dir_path.join(format!("{i}.png"));
            if !image_path.is_file() {
                return Err(format!("image {i} present in properties but not in dir").into());
            }
            images.push(image_path.canonicalize()?);
        }

        Ok(Self { images, properties })
    }
}

/// Whether a directory holds a completely unpacked wallpaper.
///
/// [`unpack`] writes the properties last, so their presence means the images
/// next to them are complete.
pub fn is_unpacked<P: AsRef<Path>>(dir_path: P) -> bool {
    dir_path.as_ref().join(PROPERTIES_NAME).is_file()
}

/// Unpack wallpaper images and properties from HEIF into a directory.
pub fn unpack<IP: AsRef<Path>, DP: AsRef<Path>>(
    wall_path: IP,
    dest_dir_path: DP,
) -> Result<(), Box<dyn std::error::Error>> {
    let image_path = wall_path.as_ref();
    let dest_dir_path = dest_dir_path.as_ref();
    eprintln!("Unpacking '{}'...", image_path.display());

    if !dest_dir_path.is_dir() {
        return Err(format!("{} is not a directory", dest_dir_path.display()).into());
    }

    let heif_ctx = heif::from_file(wall_path)?;
    heif::unpack_images(&heif_ctx, dest_dir_path)?;
    unpack_properties(&heif_ctx, dest_dir_path.join(PROPERTIES_NAME))?;

    Ok(())
}

fn unpack_properties<P: AsRef<Path>>(
    heif_ctx: &HeifContext,
    dest_path: P,
) -> Result<(), Box<dyn std::error::Error>> {
    let dest_path = dest_path.as_ref();
    let apple_desktop_meta = AppleDesktop::from_heif(heif_ctx)?;
    let properties = Properties::from_apple_desktop(&apple_desktop_meta)?;
    properties.to_xml_file(dest_path)
}
