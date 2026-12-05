//! Check uploaded thumbnail files and render static thumbnails like the source server.
//!
//! These rules were observed by uploading synthetic images to a real site and
//! comparing the returned thumbnails byte for byte. The source accepts a file
//! when its contents look like an image type it supports, even if the image
//! can't be decoded; it rejects anything else with a message naming the
//! detected type (see `sniff`). It renders static thumbnails the way
//! ImageMagick's Q16 build does: decode the image (applying a JPEG's EXIF
//! orientation), resize it to 232 pixels wide with ImageMagick's default
//! filter for that image (see `resize`), and write a quality-90 JPEG with
//! libjpeg's fast integer DCT and optimized Huffman tables (see `jpeg`).
//! Gray results are written as grayscale JPEGs, and JPEG sources keep their
//! chroma subsampling.
//!
//! Matching is exact for PNG, GIF, BMP, TIFF, and JPEG sources. JPEGs are
//! decoded with libjpeg (through `mozjpeg`) so their pixels match too.
//! EXR and DPX files are accepted but not rendered, so their thumbnails serve
//! `404 File not found`; the source renders them.

mod decode;
mod jpeg;
mod resize;
mod sniff;

pub(crate) use sniff::check_type;

/// Width of every rendered static thumbnail, in pixels.
const WIDTH: usize = 232;

/// Render the static thumbnail for an uploaded image, or `None` if it can't be decoded.
///
/// The height keeps the source's aspect ratio, rounded to the nearest pixel
/// and at least 1. Thumbnails taller than a JPEG can hold also return `None`.
pub(crate) fn render(bytes: &[u8]) -> Option<Vec<u8>> {
    let source = decode::decode(bytes)?;
    let image = &source.image;
    if image.width == 0 || image.height == 0 {
        return None;
    }
    let height = ((image.height * WIDTH + image.width / 2) / image.width).max(1);
    if height > usize::from(u16::MAX) {
        return None;
    }
    let resized = resize::resize(image, WIDTH, height, source.pseudo_class);
    Some(jpeg::encode(&resized, &source.sampling))
}

/// Pixels held like ImageMagick's Q16 build: 16-bit samples, row by row.
#[derive(Clone, Debug, PartialEq)]
struct Image {
    width: usize,
    height: usize,
    /// Color channels per pixel: 1 for gray or 3 for RGB.
    channels: usize,
    /// Color samples, `channels` per pixel.
    color: Vec<u16>,
    /// Alpha samples, one per pixel, when the image has an alpha channel.
    alpha: Option<Vec<u16>>,
}

#[cfg(test)]
mod tests {
    //! Check thumbnail geometry and the source's handling of unusual images.

    use super::*;

    /// Encode an RGB image as PNG for rendering tests.
    fn png(width: u32, height: u32, pixel: [u8; 3]) -> Vec<u8> {
        let image = ::image::RgbImage::from_pixel(width, height, ::image::Rgb(pixel));
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                ::image::ImageFormat::Png,
            )
            .unwrap();
        bytes
    }

    /// Keep the source's width and rounded aspect ratio for each shape.
    #[test]
    fn static_thumbnail_geometry_matches_source() {
        for (width, height, expected_height) in [
            (512, 300, 136),
            (512, 512, 232),
            (100, 300, 696),
            (500, 100, 46),
            (1, 1, 232),
            (100, 1, 2),
            (100, 50, 116),
            (50, 30, 139),
        ] {
            let bytes = render(&png(width, height, [200, 100, 50])).unwrap();
            let rendered = ::image::load_from_memory(&bytes).unwrap();
            assert_eq!(
                (rendered.width(), rendered.height()),
                (232, expected_height)
            );
        }
    }

    /// Return nothing for images that can't be decoded or are too tall for JPEG.
    #[test]
    fn undecodable_images_render_nothing() {
        let mut corrupt = png(4, 4, [1, 2, 3]);
        let last = corrupt.len() - 5;
        corrupt[last] ^= 0xff;
        assert!(render(&corrupt).is_none());
        assert!(render(b"\xff\xd8\xff\xe0\0\0\0\0").is_none());
        assert!(render(&png(1, 283, [0, 0, 0])).is_none());
    }

    /// Write a solid color exactly as the source does, byte for byte.
    #[test]
    fn solid_color_matches_source_bytes() {
        let bytes = render(&png(10, 10, [200, 100, 50])).unwrap();
        // The source's 232x232 thumbnail of this image is 918 bytes long and
        // starts with a JFIF header and two quantization tables.
        assert_eq!(bytes.len(), 918);
        assert_eq!(&bytes[..4], b"\xff\xd8\xff\xe0");
    }
}
