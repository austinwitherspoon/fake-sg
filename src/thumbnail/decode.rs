//! Decode an uploaded image into 16-bit samples and the facts that steer its resize.
//!
//! ImageMagick picks its resize filter partly by whether it read the image
//! as a colormapped ("PseudoClass") image. Observed on the source: palette
//! PNGs, GIFs, and gray PNGs or JPEGs of 8 bits or fewer are colormapped;
//! RGB images and 16-bit gray PNGs are not. JPEGs are decoded with libjpeg's
//! default settings, rotated by their EXIF orientation, and remember their
//! chroma subsampling, which the thumbnail keeps.

use std::panic::{AssertUnwindSafe, catch_unwind};

use super::Image;

/// A decoded upload and what ImageMagick would know about it.
pub(super) struct Source {
    pub image: Image,
    /// Whether ImageMagick reads this image with a colormap.
    pub pseudo_class: bool,
    /// Each JPEG component's horizontal and vertical sampling factors, or
    /// empty for other formats.
    pub sampling: Vec<(u8, u8)>,
}

/// Decode an image, or return `None` when it is damaged or unsupported.
pub(super) fn decode(bytes: &[u8]) -> Option<Source> {
    if bytes.starts_with(b"\xff\xd8\xff") {
        return decode_jpeg(bytes);
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && !png_checksums_valid(bytes) {
        return None;
    }
    let format = ::image::guess_format(bytes).ok()?;
    let decoded = ::image::load_from_memory_with_format(bytes, format).ok()?;
    let pseudo_class = match format {
        ::image::ImageFormat::Png => {
            // IHDR: bit depth at byte 24, color type at byte 25.
            let depth = *bytes.get(24)?;
            let color_type = *bytes.get(25)?;
            color_type == 3 || (color_type == 0 && depth <= 8)
        }
        ::image::ImageFormat::Gif => true,
        ::image::ImageFormat::Bmp => bytes
            .get(28..30)
            .is_some_and(|bits| u16::from_le_bytes([bits[0], bits[1]]) <= 8),
        ::image::ImageFormat::Tga => matches!(bytes.get(2), Some(1 | 3 | 9 | 11)),
        _ => matches!(
            decoded.color(),
            ::image::ColorType::L8 | ::image::ColorType::La8
        ),
    };
    Some(Source {
        image: from_dynamic(decoded),
        pseudo_class,
        sampling: Vec::new(),
    })
}

/// Reject PNG checksums the source's image decoder would treat as damaged.
fn png_checksums_valid(bytes: &[u8]) -> bool {
    let mut position = 8;
    while position < bytes.len() {
        let Some(length_bytes) = bytes.get(position..position + 4) else {
            return false;
        };
        let length = u32::from_be_bytes(length_bytes.try_into().unwrap()) as usize;
        let Some(end) = position
            .checked_add(12)
            .and_then(|start| start.checked_add(length))
        else {
            return false;
        };
        let Some(chunk) = bytes.get(position + 4..end) else {
            return false;
        };
        let data_end = 4 + length;
        let expected = u32::from_be_bytes(chunk[data_end..data_end + 4].try_into().unwrap());
        if crc32fast::hash(&chunk[..data_end]) != expected {
            return false;
        }
        position = end;
        if &chunk[..4] == b"IEND" {
            return position == bytes.len();
        }
    }
    false
}

/// Convert a decoded image to 16-bit samples, scaling 8-bit samples by 257.
fn from_dynamic(decoded: ::image::DynamicImage) -> Image {
    use ::image::DynamicImage as D;
    let width = decoded.width() as usize;
    let height = decoded.height() as usize;
    let widen = |samples: Vec<u8>| samples.into_iter().map(|s| u16::from(s) * 257).collect();
    let (channels, has_alpha, samples): (usize, bool, Vec<u16>) = match decoded {
        D::ImageLuma8(image) => (1, false, widen(image.into_raw())),
        D::ImageLumaA8(image) => (1, true, widen(image.into_raw())),
        D::ImageRgb8(image) => (3, false, widen(image.into_raw())),
        D::ImageRgba8(image) => (3, true, widen(image.into_raw())),
        D::ImageLuma16(image) => (1, false, image.into_raw()),
        D::ImageLumaA16(image) => (1, true, image.into_raw()),
        D::ImageRgb16(image) => (3, false, image.into_raw()),
        other if other.color().has_alpha() => (3, true, other.to_rgba16().into_raw()),
        other => (3, false, other.to_rgb16().into_raw()),
    };
    split_alpha(width, height, channels, has_alpha, samples)
}

/// Separate interleaved alpha samples from color samples.
fn split_alpha(
    width: usize,
    height: usize,
    channels: usize,
    has_alpha: bool,
    samples: Vec<u16>,
) -> Image {
    if !has_alpha {
        return Image {
            width,
            height,
            channels,
            color: samples,
            alpha: None,
        };
    }
    let stride = channels + 1;
    let mut color = Vec::with_capacity(width * height * channels);
    let mut alpha = Vec::with_capacity(width * height);
    for pixel in samples.chunks_exact(stride) {
        color.extend_from_slice(&pixel[..channels]);
        alpha.push(pixel[channels]);
    }
    Image {
        width,
        height,
        channels,
        color,
        alpha: Some(alpha),
    }
}

/// Decode a JPEG with libjpeg, as the source does, and apply its EXIF orientation.
///
/// libjpeg reports fatal errors by unwinding, so they are caught here and
/// treated as an image that can't be decoded.
fn decode_jpeg(bytes: &[u8]) -> Option<Source> {
    let decoded = catch_unwind(AssertUnwindSafe(|| -> std::io::Result<_> {
        let decompress = mozjpeg::Decompress::new_mem(bytes)?;
        let sampling: Vec<(u8, u8)> = decompress
            .components()
            .iter()
            .map(|component| (component.h_samp_factor as u8, component.v_samp_factor as u8))
            .collect();
        let gray = decompress.color_space() == mozjpeg::ColorSpace::JCS_GRAYSCALE;
        let (width, height) = decompress.size();
        let mut started = if gray {
            decompress.grayscale()?
        } else {
            decompress.rgb()?
        };
        let samples = started.read_scanlines::<u8>()?;
        started.finish()?;
        Ok((width, height, gray, sampling, samples))
    }));
    let (width, height, gray, sampling, samples) = decoded.ok()?.ok()?;
    let channels = if gray { 1 } else { 3 };
    if samples.len() != width * height * channels {
        return None;
    }
    let image = Image {
        width,
        height,
        channels,
        color: samples.into_iter().map(|s| u16::from(s) * 257).collect(),
        alpha: None,
    };
    Some(Source {
        image: orient(image, exif_orientation(bytes)),
        pseudo_class: gray,
        sampling,
    })
}

/// Read the EXIF orientation (1 to 8) from a JPEG's APP1 segment, if present.
fn exif_orientation(bytes: &[u8]) -> u16 {
    let mut position = 2;
    while position + 4 <= bytes.len() && bytes[position] == 0xff {
        let marker = bytes[position + 1];
        if marker == 0xda || marker == 0xd9 {
            break;
        }
        let length = usize::from(u16::from_be_bytes([
            bytes[position + 2],
            bytes[position + 3],
        ]));
        let Some(segment) = bytes.get(position + 4..position + 2 + length) else {
            break;
        };
        if marker == 0xe1
            && let Some(tiff) = segment.strip_prefix(b"Exif\0\0")
            && let Some(orientation) = tiff_orientation(tiff)
        {
            return orientation;
        }
        position += 2 + length;
    }
    1
}

/// Find the orientation tag (0x0112) in a TIFF header's first image directory.
fn tiff_orientation(tiff: &[u8]) -> Option<u16> {
    let little = match tiff.get(..4)? {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let u16_at = |offset: usize| -> Option<u16> {
        let b = tiff.get(offset..offset + 2)?;
        Some(if little {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    };
    let u32_at = |offset: usize| -> Option<u32> {
        let b = tiff.get(offset..offset + 4)?;
        Some(if little {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    };
    let directory = u32_at(4)? as usize;
    let count = usize::from(u16_at(directory)?);
    (0..count).find_map(|index| {
        let entry = directory + 2 + index * 12;
        (u16_at(entry)? == 0x0112)
            .then(|| u16_at(entry + 8))
            .flatten()
            .filter(|value| (1..=8).contains(value))
    })
}

/// Rotate or flip pixels so EXIF orientation `orientation` becomes upright.
fn orient(image: Image, orientation: u16) -> Image {
    if orientation <= 1 || orientation > 8 {
        return image;
    }
    let (width, height, channels) = (image.width, image.height, image.channels);
    let swap = orientation >= 5;
    let (out_width, out_height) = if swap {
        (height, width)
    } else {
        (width, height)
    };
    let mut color = vec![0; image.color.len()];
    for y in 0..out_height {
        for x in 0..out_width {
            // Find the stored pixel shown at (x, y) once upright.
            let (sx, sy) = match orientation {
                2 => (width - 1 - x, y),
                3 => (width - 1 - x, height - 1 - y),
                4 => (x, height - 1 - y),
                5 => (y, x),
                6 => (y, height - 1 - x),
                7 => (width - 1 - y, height - 1 - x),
                _ => (width - 1 - y, x),
            };
            let from = (sy * width + sx) * channels;
            let to = (y * out_width + x) * channels;
            color[to..to + channels].copy_from_slice(&image.color[from..from + channels]);
        }
    }
    Image {
        width: out_width,
        height: out_height,
        channels,
        color,
        alpha: None,
    }
}

#[cfg(test)]
mod tests {
    //! Check orientation handling and colormap detection.

    use super::*;

    /// Turn a 2x1 image upright for each EXIF orientation.
    #[test]
    fn orientations_turn_images_upright() {
        let image = Image {
            width: 2,
            height: 1,
            channels: 1,
            color: vec![1, 2],
            alpha: None,
        };
        let turned = |orientation| {
            let image = orient(image.clone(), orientation);
            (image.width, image.height, image.color)
        };
        assert_eq!(turned(1), (2, 1, vec![1, 2]));
        assert_eq!(turned(2), (2, 1, vec![2, 1]));
        assert_eq!(turned(3), (2, 1, vec![2, 1]));
        assert_eq!(turned(4), (2, 1, vec![1, 2]));
        assert_eq!(turned(5), (1, 2, vec![1, 2]));
        assert_eq!(turned(6), (1, 2, vec![1, 2]));
        assert_eq!(turned(7), (1, 2, vec![2, 1]));
        assert_eq!(turned(8), (1, 2, vec![2, 1]));
    }

    /// Read an orientation from a minimal little-endian EXIF segment.
    #[test]
    fn reads_exif_orientation() {
        let mut tiff = b"II*\0\x08\0\0\0\x01\0".to_vec();
        tiff.extend([0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
        let mut segment = b"Exif\0\0".to_vec();
        segment.extend(&tiff);
        let mut jpeg = b"\xff\xd8\xff\xe1".to_vec();
        jpeg.extend(((segment.len() + 2) as u16).to_be_bytes());
        jpeg.extend(&segment);
        jpeg.extend(b"\xff\xda");
        assert_eq!(exif_orientation(&jpeg), 6);
        assert_eq!(exif_orientation(b"\xff\xd8\xff\xda"), 1);
    }
}
