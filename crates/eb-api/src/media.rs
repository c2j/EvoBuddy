//! Image sniffing and header dimension parsing for artifact V1.
//!
//! Pure byte inspection — no decoder, no GTK. The reading pipeline uses this
//! to classify a snapshot as PNG/JPEG, to learn the decoded size *before*
//! paying for a decode, and to enforce the image limits. Anything that is
//! not confidently a PNG or JPEG stays on the text path and fails its UTF-8
//! check there, exactly like before.

/// Which container the bytes claim to be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ImageFormat {
    Png,
    Jpeg,
}

/// Dimensions parsed from the image header, plus the format. `decoded_bytes`
/// is the RGBA footprint a decode would cost — the number the snapshot
/// budget accounts, never the encoded size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageMeta {
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
}

impl ImageMeta {
    /// RGBA bytes a full decode would allocate. Saturates rather than
    /// overflowing on absurd headers.
    pub fn decoded_bytes(&self) -> u64 {
        u64::from(self.width)
            .saturating_mul(u64::from(self.height))
            .saturating_mul(4)
    }
}

/// Sniff the container from magic bytes. Needs only the first few bytes, so
/// a truncated read still classifies — dimension parsing is what fails.
pub fn image_format(bytes: &[u8]) -> Option<ImageFormat> {
    const PNG_SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if bytes.starts_with(PNG_SIG) {
        return Some(ImageFormat::Png);
    }
    // JPEG: SOI marker then an APPn/other marker — FFD8 alone is enough to
    // claim JPEG; dimension parsing decides if it is real.
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(ImageFormat::Jpeg);
    }
    None
}

/// Parse width/height from the header without decoding pixels.
/// `bytes` must start with the format's magic (see [`image_format`]).
pub fn image_dimensions(bytes: &[u8], format: ImageFormat) -> Option<(u32, u32)> {
    match format {
        ImageFormat::Png => png_dimensions(bytes),
        ImageFormat::Jpeg => jpeg_dimensions(bytes),
    }
}

/// Format + dimensions in one call; `None` when the header is unreadable.
pub fn image_meta(bytes: &[u8]) -> Option<ImageMeta> {
    let format = image_format(bytes)?;
    let (width, height) = image_dimensions(bytes, format)?;
    Some(ImageMeta {
        format,
        width,
        height,
    })
}

/// PNG: 8-byte signature, then the IHDR chunk — length(4) "IHDR"(4)
/// width(4) height(4) at fixed offsets.
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

/// JPEG: walk marker segments until a start-of-frame marker. SOF markers
/// carry `precision(1) height(2) width(2)` right after the length field.
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // SOF markers: C0..=CF except DHT(C4), JPG(C8) and DAC(CC).
    fn is_sof(marker: u8) -> bool {
        (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC)
    }
    let mut pos = 2usize; // past FFD8
    for _ in 0..4096 {
        // Skip fill bytes and stray non-FF bytes between segments.
        while pos < bytes.len() && bytes[pos] != 0xFF {
            pos += 1;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            return None;
        }
        let marker = bytes[pos];
        pos += 1;
        // Standalone markers carry no length field.
        if marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
            continue;
        }
        if pos + 2 > bytes.len() {
            return None;
        }
        let len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if len < 2 || pos + len > bytes.len() {
            return None;
        }
        if is_sof(marker) {
            // Segment payload starts at pos+2: precision, height, width.
            if len < 7 {
                return None;
            }
            let height = u16::from_be_bytes([bytes[pos + 3], bytes[pos + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[pos + 5], bytes[pos + 6]]) as u32;
            return (width > 0 && height > 0).then_some((width, height));
        }
        if marker == 0xDA {
            // Start of scan: headers are done, no SOF found.
            return None;
        }
        pos += len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PNG header carrying only what the parser reads: signature + IHDR
    /// length/type + width/height. The rest of IHDR is zeroed.
    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes()); // IHDR length
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]); // depth, RGBA, rest
        bytes.extend_from_slice(&[0, 0, 0, 0]); // crc (unchecked)
        bytes
    }

    /// FFD8 + APP0 segment + SOF0 with the given dimensions.
    fn jpeg_header(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8];
        // APP0: length 16, "JFIF\0" payload.
        bytes.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        bytes.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        // SOF0: length 17, precision 8, height, width, 3 components.
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        bytes
    }

    #[test]
    fn png_dimensions_come_from_ihdr() {
        let bytes = png_header(640, 480);
        assert_eq!(image_format(&bytes), Some(ImageFormat::Png));
        let meta = image_meta(&bytes).unwrap();
        assert_eq!((meta.width, meta.height), (640, 480));
        assert_eq!(meta.decoded_bytes(), 640 * 480 * 4);
    }

    #[test]
    fn jpeg_dimensions_come_from_the_first_sof() {
        let bytes = jpeg_header(1024, 768);
        assert_eq!(image_format(&bytes), Some(ImageFormat::Jpeg));
        let meta = image_meta(&bytes).unwrap();
        assert_eq!((meta.width, meta.height), (1024, 768));
    }

    #[test]
    fn text_and_truncated_headers_do_not_classify() {
        assert_eq!(image_format(b"hello world"), None);
        assert_eq!(image_format(b"\x89PNG"), None);
        // The signature alone is enough to claim PNG; dimensions then fail.
        assert_eq!(
            image_format(&png_header(10, 10)[..20]),
            Some(ImageFormat::Png)
        );
        assert_eq!(image_meta(&png_header(10, 10)[..20]), None);
        assert_eq!(image_meta(&jpeg_header(0, 10)), None);
    }
}
