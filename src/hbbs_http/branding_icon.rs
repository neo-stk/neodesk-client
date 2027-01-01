//! The hoster's square icon from the branding answer (`icon`).
//!
//! The picture comes from the server and is untrusted. Before the client
//! stores it, it must say `image/png`, be at most [ICON_MAX_BYTES] once
//! decoded from base64, start with the PNG signature and decode as a PNG
//! of at most [ICON_MAX_SIDE] pixels a side. Anything else is dropped and
//! the client shows what it showed without an icon.
//!
//! The file needs only hbb_common's base64 and the image crate, so its
//! tests run in a scratch crate that includes it with `#[path]`, next to
//! branding_answer.rs.

use std::io::Cursor;

use hbb_common::base64::{engine::general_purpose::STANDARD, Engine as _};
use image::{imageops::FilterType, io::Limits, DynamicImage, ImageFormat, RgbaImage};

use super::branding_answer::BrandingIconPayload;

pub const ICON_MIME: &str = "image/png";
/// Decoded size, the server's limit as well.
pub const ICON_MAX_BYTES: usize = 512_000;
/// Width and height; keeps a small file from decoding into a huge bitmap.
pub const ICON_MAX_SIDE: u32 = 2048;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconError {
    Mime,
    Base64,
    Size,
    NotPng,
}

impl std::fmt::Display for IconError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            IconError::Mime => "icon is not image/png",
            IconError::Base64 => "icon is not valid base64",
            IconError::Size => "icon size out of range",
            IconError::NotPng => "icon does not decode as a PNG",
        })
    }
}

/// The PNG bytes of the answer's icon, once they passed every check.
pub fn icon_png(icon: &BrandingIconPayload) -> Result<Vec<u8>, IconError> {
    if !icon.mime.trim().eq_ignore_ascii_case(ICON_MIME) {
        return Err(IconError::Mime);
    }
    let data = icon.data_base64.trim();
    // Base64 is 4 characters for 3 bytes: anything longer can't be small
    // enough, so it isn't decoded at all.
    if data.is_empty() || data.len() > (ICON_MAX_BYTES + 2) / 3 * 4 {
        return Err(IconError::Size);
    }
    let raw = STANDARD.decode(data).map_err(|_| IconError::Base64)?;
    decode_png(&raw)?;
    Ok(raw)
}

/// Decodes a stored or received icon, with the same checks as [icon_png].
pub fn decode_png(raw: &[u8]) -> Result<DynamicImage, IconError> {
    if raw.is_empty() || raw.len() > ICON_MAX_BYTES {
        return Err(IconError::Size);
    }
    if !raw.starts_with(PNG_SIGNATURE) {
        return Err(IconError::NotPng);
    }
    let mut reader = image::io::Reader::with_format(Cursor::new(raw), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(ICON_MAX_SIDE);
    limits.max_image_height = Some(ICON_MAX_SIDE);
    reader.limits(limits);
    let image = reader.decode().map_err(|_| IconError::NotPng)?;
    if image.width() == 0 || image.height() == 0 {
        return Err(IconError::NotPng);
    }
    Ok(image)
}

/// The icon at the tray's size: centred on a transparent square first, so
/// an icon that isn't quite square keeps its shape.
pub fn tray_image(icon: &DynamicImage, width: u32, height: u32) -> RgbaImage {
    let src = icon.to_rgba8();
    let side = src.width().max(src.height());
    let mut square = RgbaImage::new(side, side);
    image::imageops::overlay(
        &mut square,
        &src,
        ((side - src.width()) / 2) as i64,
        ((side - src.height()) / 2) as i64,
    );
    image::imageops::resize(&square, width, height, FilterType::Lanczos3)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = RgbaImage::from_pixel(width, height, image::Rgba([0x3a, 0xa3, 0x5c, 0xff]));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image)
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn payload(mime: &str, raw: &[u8]) -> BrandingIconPayload {
        BrandingIconPayload {
            mime: mime.to_owned(),
            data_base64: STANDARD.encode(raw),
        }
    }

    #[test]
    fn a_png_icon_is_taken() {
        let raw = png(64, 64);
        assert_eq!(icon_png(&payload("image/png", &raw)), Ok(raw.clone()));
        assert_eq!(icon_png(&payload(" Image/PNG ", &raw)), Ok(raw));
    }

    #[test]
    fn another_mime_is_dropped() {
        let raw = png(64, 64);
        for mime in ["image/jpeg", "image/svg+xml", "image/webp", "", "image/png; x=1"] {
            assert_eq!(icon_png(&payload(mime, &raw)), Err(IconError::Mime), "{mime}");
        }
    }

    #[test]
    fn something_that_is_not_a_png_is_dropped() {
        // A JPEG's first bytes, and text
        assert_eq!(
            icon_png(&payload("image/png", b"\xff\xd8\xff\xe0\x00\x10JFIF\x00")),
            Err(IconError::NotPng)
        );
        assert_eq!(
            icon_png(&payload("image/png", b"<svg xmlns='http://www.w3.org/2000/svg'/>")),
            Err(IconError::NotPng)
        );
        // The signature and then garbage, and a PNG cut off halfway
        let mut fake = PNG_SIGNATURE.to_vec();
        fake.extend_from_slice(&[0u8; 64]);
        assert_eq!(icon_png(&payload("image/png", &fake)), Err(IconError::NotPng));
        let raw = png(64, 64);
        assert_eq!(
            icon_png(&payload("image/png", &raw[..raw.len() / 2])),
            Err(IconError::NotPng)
        );
        // Not base64
        let bad = BrandingIconPayload {
            mime: "image/png".to_owned(),
            data_base64: "not base64!".to_owned(),
        };
        assert_eq!(icon_png(&bad), Err(IconError::Base64));
    }

    #[test]
    fn an_icon_over_the_limit_is_dropped() {
        let mut big = png(64, 64);
        big.resize(ICON_MAX_BYTES + 1, 0);
        assert_eq!(icon_png(&payload("image/png", &big)), Err(IconError::Size));
        assert_eq!(decode_png(&big).unwrap_err(), IconError::Size);
        assert_eq!(icon_png(&payload("image/png", b"")), Err(IconError::Size));
        // A small file that would decode into a huge bitmap
        let wide = png(ICON_MAX_SIDE + 1, 1);
        assert!(wide.len() < ICON_MAX_BYTES);
        assert_eq!(icon_png(&payload("image/png", &wide)), Err(IconError::NotPng));
        // Exactly the limits still pass
        assert!(icon_png(&payload("image/png", &png(ICON_MAX_SIDE, 1))).is_ok());
    }

    #[test]
    fn the_tray_gets_the_icon_at_its_own_size() {
        let icon = decode_png(&png(512, 256)).unwrap();
        let tray = tray_image(&icon, 32, 32);
        assert_eq!(tray.dimensions(), (32, 32));
        // A wide icon sits in the middle, with clear space above and below
        assert_eq!(tray.get_pixel(16, 0)[3], 0);
        assert_eq!(tray.get_pixel(16, 16).0, [0x3a, 0xa3, 0x5c, 0xff]);
    }
}
