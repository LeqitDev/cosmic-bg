use std::path::Path;

use libheif_rs::{HeifContext, SecurityLimits};

pub fn from_file(
    path: impl AsRef<Path>,
) -> Result<HeifContext<'static>, Box<dyn std::error::Error>> {
    let path = path.as_ref();
    let mut heif_context = HeifContext::new()?;

    // The default limits are too low for some big wallpaper files.
    let mut security_limits = SecurityLimits::new();
    security_limits.set_max_items(6000);
    security_limits.set_max_children_per_box(500);
    heif_context.set_security_limits(&security_limits)?;

    let path_str = path
        .to_str()
        .ok_or_else(|| format!("path {} is not valid UTF-8", path.display()))?;
    heif_context.read_file(path_str)?;

    Ok(heif_context)
}
