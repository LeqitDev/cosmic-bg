pub mod metadata;
pub mod properties;

use libheif_rs::HeifContext;
use metadata::AppleDesktop;
use properties::Properties;

/// Read the schedule a dynamic wallpaper describes for its images.
pub fn read_properties(heif_ctx: &HeifContext) -> Result<Properties, Box<dyn std::error::Error>> {
    let apple_desktop_meta = AppleDesktop::from_heif(heif_ctx)?;
    Properties::from_apple_desktop(&apple_desktop_meta)
}
