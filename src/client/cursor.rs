//! What a device may send as a cursor shape.

use hbb_common::{bail, message_proto::CursorData, ResultType};

/// The longest side of a shape: 1 MiB of RGBA at most
const MAX_SIDE: i32 = 512;
const RGBA: usize = 4;

/// Unpacks a received shape. Only one whose pixels, size and hotspot fit
/// together is passed on, with its colors as plain RGBA.
pub fn unpack(mut cd: CursorData) -> ResultType<CursorData> {
    if !(1..=MAX_SIDE).contains(&cd.width) || !(1..=MAX_SIDE).contains(&cd.height) {
        bail!("size {}x{}", cd.width, cd.height);
    }
    if !(0..cd.width).contains(&cd.hotx) || !(0..cd.height).contains(&cd.hoty) {
        bail!("hotspot {},{} outside the shape", cd.hotx, cd.hoty);
    }
    let expected = cd.width as usize * cd.height as usize * RGBA;
    let colors = zstd::bulk::decompress(&cd.colors, expected)?;
    if colors.len() != expected {
        bail!("{} bytes of pixels instead of {expected}", colors.len());
    }
    cd.colors = colors.into();
    Ok(cd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(width: i32, height: i32, hot: (i32, i32), pixels: usize) -> CursorData {
        CursorData {
            width,
            height,
            hotx: hot.0,
            hoty: hot.1,
            colors: hbb_common::compress::compress(&vec![7u8; pixels]).into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_shape_that_fits_together_comes_out_as_rgba() {
        for (w, h, hot) in [(32, 32, (0, 0)), (1, 24, (0, 23)), (512, 512, (511, 511))] {
            let len = (w * h * 4) as usize;
            let cd = unpack(shape(w, h, hot, len)).unwrap();
            assert_eq!(cd.colors.len(), len);
            assert!(cd.colors.iter().all(|b| *b == 7));
        }
    }

    #[test]
    fn a_shape_that_does_not_fit_together_is_refused() {
        let len = 32 * 32 * 4;
        assert!(unpack(shape(32, 32, (0, 0), len - 4)).is_err(), "too few pixels");
        assert!(unpack(shape(32, 32, (0, 0), len + 4)).is_err(), "too many pixels");
        assert!(unpack(shape(32, 32, (0, 0), 64 << 20)).is_err(), "unpacks to far more");
        assert!(unpack(shape(0, 32, (0, 0), 0)).is_err(), "no width");
        assert!(unpack(shape(-32, -32, (0, 0), len)).is_err(), "negative size");
        assert!(unpack(shape(513, 1, (0, 0), 513 * 4)).is_err(), "too wide");
        assert!(unpack(shape(32, 32, (32, 0), len)).is_err(), "hotspot outside");
        assert!(unpack(shape(32, 32, (0, -1), len)).is_err(), "hotspot outside");
    }
}
