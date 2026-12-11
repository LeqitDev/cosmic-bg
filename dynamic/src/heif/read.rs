use std::{fs::File, io::Read, path::Path};

use image::RgbImage;
use libheif_rs::{
    ColorSpace, FileTypeResult, HeifContext, ImageHandle, ItemId, LibHeif, RgbChroma,
    check_file_type,
};

const CHANNELS: usize = 3;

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

/// Number of top level images in the HEIF.
pub fn image_count(heif_ctx: &HeifContext) -> usize {
    heif_ctx.image_ids().len()
}

/// Decode the top level image at `index` (in file order) to RGB.
///
/// Takes a couple of seconds for the 8K+ images dynamic wallpapers are made of.
pub fn decode_image(
    heif_ctx: &HeifContext,
    index: usize,
) -> Result<RgbImage, Box<dyn std::error::Error>> {
    let image_ids = heif_ctx.image_ids();
    let image_id = *image_ids.get(index).ok_or_else(|| {
        format!(
            "HEIF has no image {index}, only {} image(s)",
            image_ids.len()
        )
    })?;

    decode_handle(&heif_ctx.image_handle(image_id)?)
}

/// Decode a small version of the primary image: its embedded thumbnail if it
/// has one, otherwise the full image.
pub fn decode_primary_thumbnail(
    heif_ctx: &HeifContext,
) -> Result<RgbImage, Box<dyn std::error::Error>> {
    let primary = heif_ctx.primary_image_handle()?;

    let mut thumbnail_ids: [ItemId; 1] = [0];
    if primary.thumbnail_ids(&mut thumbnail_ids) == 1 {
        match primary
            .thumbnail(thumbnail_ids[0])
            .map_err(Into::into)
            .and_then(|thumbnail| decode_handle(&thumbnail))
        {
            Ok(image) => return Ok(image),
            Err(why) => tracing::warn!(?why, "cannot decode embedded HEIF thumbnail"),
        }
    }

    decode_handle(&primary)
}

/// Decode an image to RGB.
fn decode_handle(handle: &ImageHandle) -> Result<RgbImage, Box<dyn std::error::Error>> {
    let image = LibHeif::new().decode(handle, ColorSpace::Rgb(RgbChroma::Rgb), None)?;
    let plane = image
        .planes()
        .interleaved
        .ok_or("HEIF image has no interleaved plane")?;

    let line_length = plane.width as usize * CHANNELS;
    let pixels = strip_line_padding(plane.data, plane.stride, line_length, plane.height as usize)?;

    RgbImage::from_raw(plane.width, plane.height, pixels)
        .ok_or_else(|| "decoded HEIF image has an unexpected size".into())
}

/// Copy image data, dropping the padding that follows each line if the lines
/// are stored further apart (`stride`) than they are long.
fn strip_line_padding(
    data: &[u8],
    stride: usize,
    line_length: usize,
    height: usize,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    if stride < line_length || line_length == 0 {
        return Err(
            format!("invalid HEIF image stride {stride} for lines of {line_length}").into(),
        );
    }

    let mut pixels = Vec::with_capacity(line_length * height);
    if stride == line_length {
        pixels.extend_from_slice(
            data.get(..line_length * height)
                .ok_or("HEIF image is truncated")?,
        );
    } else {
        for line in data.chunks(stride).take(height) {
            pixels.extend_from_slice(line.get(..line_length).ok_or("HEIF image is truncated")?);
        }
    }

    Ok(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_line_padding_without_padding() {
        #[rustfmt::skip]
        let data: &[u8] = &[
            1, 1, 1, 2, 2, 2,
            3, 3, 3, 4, 4, 4,
            5, 5, 5, 6, 6, 6,
        ];

        assert_eq!(strip_line_padding(data, 6, 6, 3).unwrap(), data);
    }

    #[test]
    fn strip_line_padding_with_padding() {
        #[rustfmt::skip]
        let data: &[u8] = &[
            1, 1, 1, 2, 2, 2, 0, 0, 0,
            3, 3, 3, 4, 4, 4, 0, 0, 0,
            5, 5, 5, 6, 6, 6, 0, 0, 0,
        ];
        #[rustfmt::skip]
        let expected: &[u8] = &[
            1, 1, 1, 2, 2, 2,
            3, 3, 3, 4, 4, 4,
            5, 5, 5, 6, 6, 6,
        ];

        assert_eq!(strip_line_padding(data, 9, 6, 3).unwrap(), expected);
    }

    #[test]
    fn strip_line_padding_rejects_truncated_data() {
        assert!(strip_line_padding(&[1, 1, 1], 3, 3, 2).is_err());
        assert!(strip_line_padding(&[1, 1, 1], 2, 3, 1).is_err());
    }
}
