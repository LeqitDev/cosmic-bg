use std::{fs::File, io::Read, path::Path};

use libheif_rs::{
    ColorSpace, FileTypeResult, HeifContext, HeifError, Image, ItemId, LibHeif, RgbChroma,
    check_file_type,
};

/// Check whether file at a given path is HEIF and is supported.
pub fn validate_file<P: AsRef<Path>>(path: P) -> Result<(), Box<dyn std::error::Error>> {
    let mut file = File::open(path)?;
    let mut first_bytes = [0; 12];
    file.read_exact(&mut first_bytes)?;
    match check_file_type(&first_bytes) {
        FileTypeResult::Supported => Ok(()),
        FileTypeResult::No => Err("only HEIF files are supported".into()),
        FileTypeResult::Unsupported | FileTypeResult::MayBe => {
            Err("this HEIF is not supported".into())
        }
    }
}

/// Extract XMP metadata bytes from HEIF image.
pub fn get_xmp_metadata(heif_ctx: &HeifContext) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let primary_image_handle = heif_ctx.primary_image_handle()?;

    let mut metadata_ids: [ItemId; 1] = [0];
    let metdata_blocks_number = primary_image_handle.metadata_block_ids(&mut metadata_ids, b"mime");
    if metdata_blocks_number != 1 {
        return Err(format!("unexpected XMP blocks number: {metdata_blocks_number}").into());
    }
    let xmp_metadata_id = metadata_ids[0];

    let xmp_metadata = primary_image_handle.metadata(xmp_metadata_id)?;

    Ok(xmp_metadata)
}

/// Get all available top level image handles from HEIF.
pub fn get_images(heif_ctx: &HeifContext) -> Result<Vec<Image>, Box<dyn std::error::Error>> {
    let lib_heif = LibHeif::new();
    let image_ids = heif_ctx.image_ids();
    image_ids
        .iter()
        .map(|image_id| heif_ctx.image_handle(*image_id))
        .collect::<Result<Vec<_>, HeifError>>()?
        .iter()
        .map(|image_handle| lib_heif.decode(image_handle, ColorSpace::Rgb(RgbChroma::Rgb), None))
        .collect::<Result<Vec<_>, HeifError>>()
        .map_err(|_| "couldn't extract some images from HEIF".into())
}
