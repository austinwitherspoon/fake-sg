//! Decide from a file's contents whether the source would accept it as a thumbnail.
//!
//! The source ignores the file name and declared content type. It accepts
//! these signatures even when the rest of the file is damaged: PNG (with an
//! `IHDR` chunk header), JPEG, GIF, TIFF, BMP, DPX, OpenEXR, and Targa. It
//! rejects PDF, ZIP, video, text, WebP, SVG, HTML, JSON, ICO, HEIC, JPEG 2000,
//! Photoshop, gzip, PostScript, and unrecognized binary data. Rejections for
//! some detected types name the type; the rest don't.

/// Check that `bytes` look like an image the source accepts.
///
/// Returns the source's message when it would refuse the file, such as
/// `The file must be an image not a text/plain`.
pub(crate) fn check_type(bytes: &[u8]) -> Result<(), String> {
    if is_accepted_image(bytes) {
        return Ok(());
    }
    Err(match named_type(bytes) {
        Some(kind) => format!("The file must be an image not a {kind}"),
        None => "The file must be an image".to_owned(),
    })
}

/// Recognize the image signatures the source accepts.
fn is_accepted_image(bytes: &[u8]) -> bool {
    let png = bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.get(12..16) == Some(b"IHDR");
    let jpeg = bytes.starts_with(b"\xff\xd8\xff");
    let gif = bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a");
    // A 12-byte big-endian TIFF header was refused while 24 bytes were accepted.
    let tiff = (bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*")) && bytes.len() >= 16;
    let bmp = bytes.starts_with(b"BM")
        && bytes
            .get(14..18)
            .map(|size| u32::from_le_bytes([size[0], size[1], size[2], size[3]]))
            .is_some_and(|size| matches!(size, 12 | 16 | 40 | 52 | 56 | 64 | 108 | 124));
    let dpx = bytes.starts_with(b"SDPX") || bytes.starts_with(b"XPDS");
    let exr = bytes.starts_with(b"\x76\x2f\x31\x01");
    png || jpeg || gif || tiff || bmp || dpx || exr || is_targa(bytes)
}

/// Recognize a Targa header, which has no signature, from its field values.
fn is_targa(bytes: &[u8]) -> bool {
    let Some(header) = bytes.get(..18) else {
        return false;
    };
    let colormap = header[1];
    let kind = header[2];
    let width = u16::from_le_bytes([header[12], header[13]]);
    let height = u16::from_le_bytes([header[14], header[15]]);
    matches!(colormap, 0 | 1)
        && matches!(kind, 1 | 2 | 3 | 9 | 10 | 11)
        && matches!(header[16], 8 | 15 | 16 | 24 | 32)
        && (colormap == 1 || header[3..8].iter().all(|byte| *byte == 0))
        && width > 0
        && height > 0
}

/// Return the type the source names when it refuses a file, if it names one.
fn named_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"%PDF-") {
        return Some("application/pdf");
    }
    if bytes.starts_with(b"PK\x03\x04") {
        return Some("application/zip");
    }
    if bytes.get(4..8) == Some(b"ftyp") {
        return match bytes.get(8..12) {
            Some(b"qt  ") => Some("video/quicktime"),
            Some(b"heic" | b"heix" | b"mif1" | b"msf1" | b"avif") => None,
            _ => Some("video/mp4"),
        };
    }
    is_plain_text(bytes).then_some("text/plain")
}

/// Tell whether bytes are plain text rather than markup, JSON, or binary data.
fn is_plain_text(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\x0c' | '\x1b'))
    {
        return false;
    }
    let start = text.trim_start();
    if start.starts_with("{\\rtf") {
        return true;
    }
    !(start.starts_with('<')
        || start.starts_with('{')
        || start.starts_with('[')
        || start.starts_with("%!"))
}

#[cfg(test)]
mod tests {
    //! Compare with the source's observed answers for synthetic files.

    use super::*;

    /// Accept damaged files that still carry an image signature.
    #[test]
    fn accepts_image_signatures() {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x04\0\0\0";
        assert!(check_type(png).is_ok());
        assert!(check_type(b"\xff\xd8\xff").is_ok());
        assert!(check_type(b"GIF87a").is_ok());
        assert!(check_type(&[b"II*\0".as_slice(), &[0; 20]].concat()).is_ok());
        assert!(check_type(&[b"SDPX".as_slice(), &[0; 30]].concat()).is_ok());
        assert!(check_type(&[b"\x76\x2f\x31\x01".as_slice(), &[0; 20]].concat()).is_ok());
        let targa = b"\0\0\x02\0\0\0\0\0\0\0\0\0\x01\0\x01\0\x18\0\0\0\xff";
        assert!(check_type(targa).is_ok());
        let mut bmp = b"BM".to_vec();
        bmp.extend([58, 0, 0, 0, 0, 0, 0, 0, 54, 0, 0, 0, 40, 0, 0, 0]);
        assert!(check_type(&bmp).is_ok());
    }

    /// Refuse other files with the source's messages.
    #[test]
    fn rejects_other_files_like_the_source() {
        let named = "The file must be an image not a ";
        assert_eq!(
            check_type(b"hello").unwrap_err(),
            format!("{named}text/plain")
        );
        assert_eq!(
            check_type(b"{\\rtf1 hi}").unwrap_err(),
            format!("{named}text/plain")
        );
        assert_eq!(
            check_type(b"%PDF-1.4\n").unwrap_err(),
            format!("{named}application/pdf")
        );
        assert_eq!(
            check_type(&[b"PK\x03\x04".as_slice(), &[0; 30]].concat()).unwrap_err(),
            format!("{named}application/zip")
        );
        let mp4 = [b"\0\0\0\x18ftypmp42".as_slice(), &[0; 20]].concat();
        assert_eq!(check_type(&mp4).unwrap_err(), format!("{named}video/mp4"));
        let mov = [b"\0\0\0\x14ftypqt  ".as_slice(), &[0; 20]].concat();
        assert_eq!(
            check_type(&mov).unwrap_err(),
            format!("{named}video/quicktime")
        );
        for unnamed in [
            b"<html><body>x</body></html>".as_slice(),
            b"{\"a\": 1}",
            b"\0\0\0\0",
            b"RIFF\x10\0\0\0WEBPVP8 ",
            b"\x89PNG\r\n\x1a\n",
            b"MM\0*\0\0\0\0\0\0\0\0",
            b"hello\0world",
        ] {
            assert_eq!(
                check_type(unnamed).unwrap_err(),
                "The file must be an image"
            );
        }
    }
}
