//! Capped PNG/JPEG loading for the artifact files page.
//!
//! Every image — a snapshot's encoded bytes or a markdown-embedded file —
//! passes the same gates before anything reaches the panel: an encoded
//! byte cap, header dimensions checked against the decoded hard cap, and
//! a real `gdk-pixbuf` decode whose own dimensions are checked again.
//! Refusals come back as reasons the UI shows verbatim.

use std::path::Path;

use gtk::prelude::*;

use crate::widgets::text;

/// Encoded-byte cap for one image read off disk (markdown-embedded files).
/// Snapshot images are already held to the reading cap upstream.
pub const IMAGE_FILE_CAP: u64 = 32 * 1024 * 1024;

/// How wide/tall the panel lets an image grow before letterboxing stops
/// mattering — the files page is ~579px wide with an 8px gutter.
const MAX_IMAGE_W: i32 = 540;
const MAX_IMAGE_H: i32 = 480;

/// A decoded pixbuf plus the RGBA bytes it actually occupies — the number
/// the snapshot budget's aux accounting charges for embedded images.
pub struct Decoded {
    pub pixbuf: gtk::gdk_pixbuf::Pixbuf,
    pub decoded_bytes: usize,
}

/// Read `path` under [`IMAGE_FILE_CAP`] and decode it. `admit` is the
/// caller's budget check, asked with the header-estimated decoded size
/// BEFORE pixbuf allocates and again with the real size after — a refusal
/// comes back as a reason, never a decode the budget cannot hold.
/// Authorization is the caller's job — this only enforces size and
/// decodability.
pub fn decode_file(path: &Path, admit: &dyn Fn(u64) -> bool) -> Result<Decoded, String> {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    use std::io::Read;
    file.take(IMAGE_FILE_CAP + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > IMAGE_FILE_CAP {
        return Err(format!(
            "image exceeds the {} MiB encoded size limit",
            IMAGE_FILE_CAP / (1024 * 1024)
        ));
    }
    // Header dimensions are known before any decode: refuse an image the
    // remaining budget cannot hold without paying for the pixbuf.
    if let Some(meta) = eb_api::media::image_meta(&bytes) {
        if !admit(meta.decoded_bytes()) {
            return Err("image exceeds the remaining snapshot budget".into());
        }
    }
    let decoded = decode_bytes(&bytes)?;
    if !admit(decoded.decoded_bytes as u64) {
        return Err("image exceeds the remaining snapshot budget".into());
    }
    Ok(decoded)
}

/// Decode encoded PNG/JPEG bytes already in hand (a snapshot). Header
/// dimensions are checked first so an absurd file fails before pixbuf
/// allocates; the decoded pixbuf's own size is checked again after.
pub fn decode_bytes(bytes: &[u8]) -> Result<Decoded, String> {
    let meta = eb_api::media::image_meta(bytes)
        .ok_or_else(|| "not a readable PNG or JPEG image".to_string())?;
    if meta.decoded_bytes() > eb_api::reading::IMAGE_DECODED_HARD_CAP {
        return Err(format!(
            "image is {}x{} — too large to decode within the image limit",
            meta.width, meta.height
        ));
    }
    let loader = gtk::gdk_pixbuf::PixbufLoader::new();
    loader.write(bytes).map_err(|error| error.to_string())?;
    loader.close().map_err(|error| error.to_string())?;
    let pixbuf = loader
        .pixbuf()
        .ok_or_else(|| "image could not be decoded".to_string())?;
    let decoded_bytes = (pixbuf.width() as u64)
        .saturating_mul(pixbuf.height() as u64)
        .saturating_mul(4);
    if decoded_bytes > eb_api::reading::IMAGE_DECODED_HARD_CAP {
        return Err("decoded image exceeds the image limit".into());
    }
    Ok(Decoded {
        pixbuf,
        decoded_bytes: decoded_bytes as usize,
    })
}

/// The widget for an authorized on-disk image plus its decoded footprint,
/// for the caller's budget accounting. `admit` gates decoding on the
/// remaining snapshot budget (see [`decode_file`]). Errors render as a
/// reason label — the panel never shows a blank for a refused image.
pub fn widget_for_path(path: &Path, admit: &dyn Fn(u64) -> bool) -> (gtk::Widget, usize) {
    match decode_file(path, admit) {
        Ok(decoded) => (image_widget(&decoded.pixbuf), decoded.decoded_bytes),
        Err(reason) => (error_widget(&reason), 0),
    }
}

/// The widget for image bytes already held in a snapshot. No budget report
/// — the snapshot's `charge()` already counts the decoded size.
pub fn widget_for_bytes(bytes: &[u8]) -> gtk::Widget {
    match decode_bytes(bytes) {
        Ok(decoded) => image_widget(&decoded.pixbuf),
        Err(reason) => error_widget(&reason),
    }
}

/// Scale to fit the panel, keeping aspect; never upscale.
fn image_widget(pixbuf: &gtk::gdk_pixbuf::Pixbuf) -> gtk::Widget {
    let (width, height) = (pixbuf.width(), pixbuf.height());
    let scale = (MAX_IMAGE_W as f64 / width.max(1) as f64)
        .min(MAX_IMAGE_H as f64 / height.max(1) as f64)
        .min(1.0);
    let shown = if scale >= 1.0 {
        pixbuf.clone()
    } else {
        pixbuf
            .scale_simple(
                (width as f64 * scale) as i32,
                (height as f64 * scale) as i32,
                gtk::gdk_pixbuf::InterpType::Bilinear,
            )
            .unwrap_or_else(|| pixbuf.clone())
    };
    let image = gtk::Image::from_pixbuf(Some(&shown));
    image.set_halign(gtk::Align::Start);
    image.set_valign(gtk::Align::Start);
    image.set_margin_start(12);
    image.set_margin_top(8);
    image.set_margin_bottom(8);
    image.upcast()
}

fn error_widget(reason: &str) -> gtk::Widget {
    let note = text(&format!("Image not shown: {reason}"), "eb-files-note");
    note.set_line_wrap(true);
    note.set_margin_start(12);
    note.set_margin_top(8);
    note.set_margin_bottom(8);
    note.upcast()
}
