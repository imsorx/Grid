use image::{ImageFormat, ImageReader, Limits};
use std::io::Cursor;

pub const MAX_IMAGE_WIDTH: u32 = 8192;
pub const MAX_IMAGE_HEIGHT: u32 = 8192;
pub const MAX_IMAGE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_THUMB_INPUT_BYTES: i64 = 32 * 1024 * 1024;
pub const CONTENT_SECURITY_POLICY_SANDBOX: &str = "default-src 'none'; sandbox";

/// Sniffs MIME type strictly from magic bytes. Never trusts client headers or extensions.
pub fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    infer::get(bytes).map(|kind| kind.mime_type())
}

/// Returns true only for safe, non-active raster image formats that may be thumbnailed
/// and served inline under `nosniff` + sandbox CSP.
pub fn is_safe_inline_image(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    )
}

fn format_for_mime(mime: &str) -> Option<ImageFormat> {
    match mime {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/webp" => Some(ImageFormat::WebP),
        "image/gif" => Some(ImageFormat::Gif),
        _ => None,
    }
}

/// Decodes a safe raster image with strict dimension and allocation limits and re-encodes it
/// as a PNG thumbnail bounded by `max_dim`. Returns `(png_bytes, original_width, original_height)`,
/// or `None` if decoding fails or limits are exceeded.
///
/// Always run this inside `tokio::task::spawn_blocking`.
pub fn generate_thumbnail(bytes: Vec<u8>, max_dim: u32) -> Option<(Vec<u8>, u32, u32)> {
    let mime = sniff_mime(&bytes)?;
    generate_thumbnail_with_mime(bytes, mime, max_dim)
}

/// Like [`generate_thumbnail`], using a pre-sniffed safe raster MIME type so only that exact
/// decoder is invoked.
pub fn generate_thumbnail_with_mime(
    bytes: Vec<u8>,
    mime: &str,
    max_dim: u32,
) -> Option<(Vec<u8>, u32, u32)> {
    if !is_safe_inline_image(mime) {
        return None;
    }
    let format = format_for_mime(mime)?;

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_WIDTH);
    limits.max_image_height = Some(MAX_IMAGE_HEIGHT);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC_BYTES);

    let mut reader = ImageReader::with_format(Cursor::new(&bytes), format);
    reader.limits(limits);

    let img = reader.decode().ok()?;
    let orig_w = img.width();
    let orig_h = img.height();
    let bounded = max_dim.max(1);
    let thumb = if orig_w > bounded || orig_h > bounded {
        img.thumbnail(bounded, bounded)
    } else {
        img
    };

    let mut out = Vec::new();
    thumb
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .ok()?;
    Some((out, orig_w, orig_h))
}

/// Builds a quoted, injection-safe `Content-Disposition` header value.
/// Uses an ASCII-safe fallback filename and appends RFC 5987 `filename*` when non-ASCII bytes occur.
pub fn content_disposition_value(disposition: &str, filename: &str) -> String {
    let mut ascii = String::with_capacity(filename.len());
    let mut has_non_ascii = false;
    for ch in filename.chars() {
        if ch.is_ascii() && !ch.is_ascii_control() && ch != '"' && ch != '\\' && ch != ';' {
            ascii.push(ch);
        } else if ch.is_ascii_control() {
            continue;
        } else {
            if !ch.is_ascii() {
                has_non_ascii = true;
            }
            ascii.push('_');
        }
    }
    let fallback = ascii.trim();
    let fallback = if fallback.is_empty() {
        "download"
    } else {
        fallback
    };

    if !has_non_ascii {
        return format!("{disposition}; filename=\"{fallback}\"");
    }

    let mut encoded = String::new();
    for byte in filename.as_bytes() {
        let is_attr_char = byte.is_ascii_alphanumeric()
            || matches!(
                *byte,
                b'!' | b'#'
                    | b'$'
                    | b'&'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            );
        if is_attr_char {
            encoded.push(*byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("{disposition}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_content_is_never_safe_inline() {
        for mime in [
            "image/svg+xml",
            "text/html",
            "application/javascript",
            "text/javascript",
            "application/xml",
            "text/xml",
            "application/xhtml+xml",
        ] {
            assert!(!is_safe_inline_image(mime), "{mime} must not be inline-safe");
        }
        for mime in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
            assert!(is_safe_inline_image(mime), "{mime} should be inline-safe");
        }
    }

    #[test]
    fn content_disposition_quotes_and_sanitizes() {
        assert_eq!(
            content_disposition_value("attachment", "evil.svg"),
            "attachment; filename=\"evil.svg\""
        );
        assert_eq!(
            content_disposition_value("attachment", "a\"b\\c;d\r\n.txt"),
            "attachment; filename=\"a_b_c_d.txt\""
        );
        let unicode = content_disposition_value("attachment", "réport.pdf");
        assert!(unicode.starts_with("attachment; filename=\"r_port.pdf\"; filename*=UTF-8''"));
    }
}
