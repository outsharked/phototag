//! Downscaling images before they go to the vision model.

use std::io::Cursor;

use anyhow::{Context, Result};
use image::{
    codecs::jpeg::JpegEncoder, metadata::Orientation, DynamicImage, ImageDecoder, ImageReader,
};

const JPEG_QUALITY: u8 = 90;

/// A prepared image: the bytes to send and their content type.
pub struct Prepared {
    pub bytes: Vec<u8>,
    pub content_type: String,
}

/// Fits `bytes` within `max_edge` x `max_edge`, applying EXIF orientation, and
/// re-encodes as JPEG. Returns the input unchanged when `max_edge` is 0, or
/// when the image already fits and needs no rotation. Fails when the image
/// can't be decoded (e.g. HEIC), rather than sending a full-size original.
pub fn prepare(bytes: &[u8], content_type: &str, max_edge: u32) -> Result<Prepared> {
    let unchanged = || Prepared {
        bytes: bytes.to_vec(),
        content_type: content_type.to_string(),
    };
    if max_edge == 0 {
        return Ok(unchanged());
    }

    let (decoder, orientation) = open(bytes)?;
    let (w, h) = decoder.dimensions();
    if w.max(h) <= max_edge && orientation == Orientation::NoTransforms {
        return Ok(unchanged());
    }

    let mut img = DynamicImage::from_decoder(decoder).context("decoding image")?;
    img.apply_orientation(orientation);
    if img.width().max(img.height()) > max_edge {
        img = img.resize(max_edge, max_edge, image::imageops::FilterType::Lanczos3);
    }

    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
        .encode_image(&img.to_rgb8())
        .context("encoding JPEG")?;
    Ok(Prepared {
        bytes: out,
        content_type: "image/jpeg".into(),
    })
}

/// A decoder for `bytes`, and how to turn the image to get it the right way up.
fn open(bytes: &[u8]) -> Result<(impl ImageDecoder + '_, Orientation)> {
    let mut decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("reading image header")?
        .into_decoder()
        .context("unsupported or unrecognised image format")?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    Ok((decoder, orientation))
}

/// Decodes `bytes` and turns the image the right way up by its EXIF orientation.
pub fn decode_oriented(bytes: &[u8]) -> Result<DynamicImage> {
    let (decoder, orientation) = open(bytes)?;
    let mut img = DynamicImage::from_decoder(decoder).context("decoding image")?;
    img.apply_orientation(orientation);
    Ok(img)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, RgbImage};

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        RgbImage::new(w, h)
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn dims(bytes: &[u8]) -> (u32, u32) {
        image::load_from_memory(bytes)
            .unwrap()
            .into_rgb8()
            .dimensions()
    }

    #[test]
    fn large_image_is_downscaled_keeping_aspect() {
        let p = prepare(&png(4000, 3000), "image/png", 1280).unwrap();
        assert_eq!(p.content_type, "image/jpeg");
        assert_eq!(dims(&p.bytes), (1280, 960));
    }

    #[test]
    fn portrait_image_limits_the_long_edge() {
        let p = prepare(&png(3000, 4000), "image/png", 1280).unwrap();
        assert_eq!(dims(&p.bytes), (960, 1280));
    }

    #[test]
    fn small_image_is_sent_unchanged() {
        let input = png(800, 600);
        let p = prepare(&input, "image/png", 1280).unwrap();
        assert_eq!(p.bytes, input);
        assert_eq!(p.content_type, "image/png");
    }

    #[test]
    fn zero_disables_resizing() {
        let input = png(4000, 3000);
        let p = prepare(&input, "image/png", 0).unwrap();
        assert_eq!(p.bytes, input);
    }

    #[test]
    fn undecodable_input_is_an_error() {
        assert!(prepare(b"not an image", "image/heic", 1280).is_err());
    }
}
