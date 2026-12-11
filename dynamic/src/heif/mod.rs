mod context;
mod read;

pub use context::from_file;
pub use read::{
    decode_image, decode_primary_thumbnail, get_xmp_metadata, image_count, validate_file,
};
