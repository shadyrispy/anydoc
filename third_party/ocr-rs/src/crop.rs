//! Perspective crop and recognition packing for text boxes.
//!
//! This module mirrors `qppocr-core`'s `pipeline/crop.rs`:
//!
//! * [`crop_text_box`] solves the dst→src homography over the box's four
//!   corners, samples it bilinearly with `BORDER_REPLICATE` semantics, and
//!   rotates strips whose height/width ratio reaches 1.5 clockwise by 90°
//!   (the ppocr vertical-strip rule).
//! * [`crop_pads`] / [`batch_ratio`] / [`pack_crop`] reproduce ppocr's
//!   vertical padding decision and its resize-to-48px packing.
//!
//! The arithmetic (including the order of FMA terms) intentionally follows
//! qppocr so both pipelines crop the same box to the same pixels.

use image::RgbImage;

/// ppocr height for recognition input, mirrored from qppocr's `rec_height`.
#[allow(dead_code)] // documented reference value; rec uses the runtime option
pub(crate) const REC_HEIGHT: u32 = 48;

/// Minimum batch canvas width (`rec_min_width`) used by qppocr.
pub(crate) const REC_MIN_WIDTH: u32 = 16;

/// ppocr's `rec_pad_min_h`: crops at least this fraction of `rec_height`
/// are padded instead of upscaled. qppocr's default is 0 (always resize).
pub(crate) const REC_PAD_MIN_H: f32 = 0.0;

/// Vertical-strip threshold from ppocr: `h / w >= 1.5` is rotated clockwise.
pub(crate) const VERTICAL_ROTATE_RATIO: f32 = 1.5;

/// Four-point perspective crop, same semantics as qppocr's `crop_text_box`.
///
/// `pts` are ordered top-left, top-right, bottom-right, bottom-left. The
/// returned image is `cw × ch` where `cw`/`ch` are the longest opposing
/// edges; strips with `ch / cw >= 1.5` come back rotated clockwise
/// (`ch × cw`) so the recognition model reads them horizontally.
pub fn crop_text_box(source: &RgbImage, pts: &[[f32; 2]; 4]) -> RgbImage {
    let w1 = (pts[0][0] - pts[1][0]).hypot(pts[0][1] - pts[1][1]);
    let w2 = (pts[2][0] - pts[3][0]).hypot(pts[2][1] - pts[3][1]);
    let h1 = (pts[0][0] - pts[3][0]).hypot(pts[0][1] - pts[3][1]);
    let h2 = (pts[1][0] - pts[2][0]).hypot(pts[1][1] - pts[2][1]);
    let cw = 1.max(w1.max(w2) as i32);
    let ch = 1.max(h1.max(h2) as i32);

    let mut a = [[0f64; 9]; 8];
    for i in 0..4 {
        let dx = if i == 1 || i == 2 { cw as f64 } else { 0.0 };
        let dy = if i >= 2 { ch as f64 } else { 0.0 };
        let (sx, sy) = (pts[i][0] as f64, pts[i][1] as f64);
        a[i * 2] = [dx, dy, 1.0, 0.0, 0.0, 0.0, -dx * sx, -dy * sx, sx];
        a[i * 2 + 1] = [0.0, 0.0, 0.0, dx, dy, 1.0, -dx * sy, -dy * sy, sy];
    }

    // Gaussian elimination in f64: this is where the sub-pixel position of
    // every sample is decided.
    for col in 0..8 {
        let mut piv = col;
        for r in col + 1..8 {
            if a[r][col].abs() > a[piv][col].abs() {
                piv = r;
            }
        }
        if piv != col {
            a.swap(col, piv);
        }
        let d = a[col][col];
        if d.abs() < 1e-12 {
            continue;
        }
        for c in col..9 {
            a[col][c] /= d;
        }
        for r in 0..8 {
            if r == col {
                continue;
            }
            let f = a[r][col];
            if f == 0.0 {
                continue;
            }
            for c in col..9 {
                a[r][c] -= f * a[col][c];
            }
        }
    }
    let mut hm = [0f64; 9];
    for (i, h) in hm.iter_mut().take(8).enumerate() {
        *h = a[i][8];
    }
    hm[8] = 1.0;

    let src_w = source.width() as i32;
    let src_h = source.height() as i32;
    let src_data = source.as_raw();
    if src_w <= 0 || src_h <= 0 {
        return RgbImage::new(cw as u32, ch as u32);
    }

    let mut dst = RgbImage::new(cw as u32, ch as u32);
    let dst_data = dst.as_mut();
    let row_stride = (src_w as usize) * 3;
    let src_data_slice: &[u8] = src_data.as_slice();

    for y in 0..ch {
        for x in 0..cw {
            let (xf, yf) = (x as f64, y as f64);
            let den = hm[6] * xf + hm[7] * yf + hm[8];
            let sx = (hm[0] * xf + hm[1] * yf + hm[2]) / den;
            let sy = (hm[3] * xf + hm[4] * yf + hm[5]) / den;
            let mut ix = sx.floor() as i32;
            let mut iy = sy.floor() as i32;
            let fx = (sx - ix as f64) as f32;
            let fy = (sy - iy as f64) as f32;
            ix = ix.clamp(0, src_w - 1);
            iy = iy.clamp(0, src_h - 1);
            let ix1 = (ix + 1).min(src_w - 1);
            let iy1 = (iy + 1).min(src_h - 1);
            let r0 = &src_data_slice[(iy as usize) * row_stride..];
            let r1 = &src_data_slice[(iy1 as usize) * row_stride..];
            let o = &mut dst_data[((y as usize) * (cw as usize) + x as usize) * 3..][..3];
            for (channel, out) in o.iter_mut().enumerate() {
                let v00 = r0[(ix as usize) * 3 + channel] as f32;
                let v01 = r0[(ix1 as usize) * 3 + channel] as f32;
                let v10 = r1[(ix as usize) * 3 + channel] as f32;
                let v11 = r1[(ix1 as usize) * 3 + channel] as f32;
                // Bit-level mirror of qppocr: first term two products, rest FMA.
                let t = v00 * (1.0 - fx) * (1.0 - fy);
                let t = (v01 * fx).mul_add(1.0 - fy, t);
                let t = (v10 * (1.0 - fx)).mul_add(fy, t);
                let v = (v11 * fx).mul_add(fy, t);
                *out = (v + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }

    if ch as f32 / cw as f32 >= VERTICAL_ROTATE_RATIO {
        let mut rot = RgbImage::new(ch as u32, cw as u32);
        let rot_data = rot.as_mut();
        for y in 0..ch {
            for x in 0..cw {
                for channel in 0..3 {
                    // (x, y) -> (ch - 1 - y, x): clockwise quarter turn.
                    let d = ((x as usize) * (ch as usize) + (ch as usize - 1 - y as usize)) * 3
                        + channel;
                    let s = ((y as usize) * (cw as usize) + x as usize) * 3 + channel;
                    rot_data[d] = dst_data[s];
                }
            }
        }
        return rot;
    }
    dst
}

/// ppocr's `crop_pads`: a crop close to the recognition height is padded on
/// the canvas instead of being upscaled. `min_h` is qppocr's
/// `rec_pad_min_h` (0 disables padding).
pub(crate) fn crop_pads(crop: &RgbImage, img_h: u32, min_h: f32) -> bool {
    min_h > 0.0
        && crop.height() > 0
        && crop.height() <= img_h
        && crop.height() as f32 >= min_h * img_h as f32
}

/// Batch width ratio for a crop (qppocr's `batch_ratio`).
pub(crate) fn batch_ratio(crop: &RgbImage, img_h: u32, pad_min_h: f32) -> f32 {
    if crop.height() == 0 {
        return 1.0;
    }
    if crop_pads(crop, img_h, pad_min_h) {
        crop.width() as f32 / img_h as f32
    } else {
        crop.width() as f32 / crop.height() as f32
    }
}

/// Width the crop occupies inside the `img_h`-tall recognition canvas.
pub(crate) fn resized_width(crop: &RgbImage, img_h: u32, img_w: u32) -> u32 {
    let ratio = crop.width() as f32 / crop.height().max(1) as f32;
    ((img_h as f32 * ratio).ceil() as u32).min(img_w).max(1)
}

/// Pack one crop into a `[3, img_h, img_w]` normalized sample (qppocr's
/// `pack_crop`). Unused canvas stays at the tensor's zero fill, which maps to
/// mid-gray after normalization, exactly like qppocr.
pub(crate) fn pack_crop(
    crop: &RgbImage,
    img_h: u32,
    img_w: u32,
    dst: &mut [f32],
    pad_only: bool,
    scales: &[f32; 3],
    offsets: &[f32; 3],
) {
    let (img_h, img_w) = (img_h as usize, img_w as usize);
    if pad_only {
        let y0 = (img_h - crop.height() as usize) / 2;
        let cols = (crop.width() as usize).min(img_w);
        for y in 0..crop.height() as usize {
            let base = (y + y0) * img_w;
            for x in 0..cols {
                for ch in 0..3 {
                    let v = crop.as_raw()[(y * crop.width() as usize + x) * 3 + ch] as f32;
                    dst[ch * img_h * img_w + base + x] = v * scales[ch] + offsets[ch];
                }
            }
        }
        return;
    }

    let resized_w = resized_width(crop, img_h as u32, img_w as u32) as usize;
    let resized = resize_bilinear_rgb(crop, resized_w as u32, img_h as u32);
    for y in 0..img_h {
        for x in 0..resized_w {
            for ch in 0..3 {
                let v = resized.as_raw()[(y * resized_w + x) * 3 + ch] as f32;
                dst[(ch * img_h + y) * img_w + x] = v * scales[ch] + offsets[ch];
            }
        }
    }
}

/// Bilinear resize with half-pixel centers (`cv2.INTER_LINEAR`), u8 in/out,
/// `+0.5` truncation. Mirrors qppocr's scalar implementation.
pub(crate) fn resize_bilinear_rgb(src: &RgbImage, dw: u32, dh: u32) -> RgbImage {
    let mut dst = RgbImage::new(dw, dh);
    if dw == 0 || dh == 0 {
        return dst;
    }
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    if sw <= 0 || sh <= 0 {
        return dst;
    }
    let src_data = src.as_raw();
    let dst_data = dst.as_mut();
    let row_stride = (sw as usize) * 3;
    let src_slice: &[u8] = src_data.as_slice();
    let scale_x = sw as f32 / dw as f32;
    let scale_y = sh as f32 / dh as f32;

    for y in 0..dh as i32 {
        // qppocr clamps the source coordinate to 0 before the cast, so the
        // fractional weight of the first row/column is exactly zero.
        let fy = (((y as f32 + 0.5) * scale_y - 0.5).max(0.0)) as f32;
        let iy = (fy as i32).min(sh - 1);
        let wy = fy - iy as f32;
        let iy1 = (iy + 1).min(sh - 1);
        let r0 = &src_slice[(iy as usize) * row_stride..];
        let r1 = &src_slice[(iy1 as usize) * row_stride..];
        for x in 0..dw as i32 {
            let fx = (((x as f32 + 0.5) * scale_x - 0.5).max(0.0)) as f32;
            let ix = (fx as i32).min(sw - 1);
            let wx = fx - ix as f32;
            let ix1 = (ix + 1).min(sw - 1);
            let o = &mut dst_data[((y as usize) * (dw as usize) + x as usize) * 3..][..3];
            for (channel, out) in o.iter_mut().enumerate() {
                let v00 = r0[(ix as usize) * 3 + channel] as f32;
                let v01 = r0[(ix1 as usize) * 3 + channel] as f32;
                let v10 = r1[(ix as usize) * 3 + channel] as f32;
                let v11 = r1[(ix1 as usize) * 3 + channel] as f32;
                let t = v00 * (1.0 - wx) * (1.0 - wy);
                let t = (v01 * wx).mul_add(1.0 - wy, t);
                let t = (v10 * (1.0 - wx)).mul_add(wy, t);
                let v = (v11 * wx).mul_add(wy, t);
                *out = (v + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }
    dst
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    fn solid(width: u32, height: u32, color: [u8; 3]) -> RgbImage {
        RgbImage::from_pixel(width, height, Rgb(color))
    }

    fn quadrants(width: u32, height: u32) -> RgbImage {
        let mut img = RgbImage::new(width, height);
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            *pixel = if x < width / 2 {
                if y < height / 2 {
                    Rgb([255, 0, 0])
                } else {
                    Rgb([0, 255, 0])
                }
            } else if y < height / 2 {
                Rgb([0, 0, 255])
            } else {
                Rgb([255, 255, 0])
            };
        }
        img
    }

    #[test]
    fn horizontal_box_keeps_dimensions_and_order() {
        let img = quadrants(200, 100);
        let crop = crop_text_box(&img, &[[10.0, 20.0], [110.0, 20.0], [110.0, 60.0], [10.0, 60.0]]);
        assert_eq!((crop.width(), crop.height()), (100, 40));
        // TL of the crop is the red quadrant, TR blue, BL green, BR yellow.
        assert_eq!(crop.get_pixel(5, 5), &Rgb([255, 0, 0]));
        assert_eq!(crop.get_pixel(95, 5), &Rgb([0, 0, 255]));
        assert_eq!(crop.get_pixel(5, 35), &Rgb([0, 255, 0]));
        assert_eq!(crop.get_pixel(95, 35), &Rgb([255, 255, 0]));
    }

    #[test]
    fn vertical_box_is_rotated_clockwise() {
        // 40 wide x 120 tall => ch/cw = 3 >= 1.5, so the crop comes back as
        // 120 wide x 40 tall with the top edge on the right.
        let mut img = solid(200, 200, [255, 255, 255]);
        // Paint the source box's top-left corner red and bottom-left green.
        for y in 10..30 {
            for x in 10..30 {
                img.put_pixel(x, y, Rgb([255, 0, 0]));
                img.put_pixel(x, y + 100, Rgb([0, 255, 0]));
            }
        }
        let crop = crop_text_box(&img, &[[10.0, 10.0], [50.0, 10.0], [50.0, 130.0], [10.0, 130.0]]);
        assert_eq!((crop.width(), crop.height()), (120, 40));
        // Clockwise rotation: source TL (red) ends at the crop's top-right,
        // source BL (green) at the crop's top-left.
        assert_eq!(crop.get_pixel(110, 10), &Rgb([255, 0, 0]));
        assert_eq!(crop.get_pixel(5, 10), &Rgb([0, 255, 0]));
    }

    #[test]
    fn just_below_ratio_threshold_is_not_rotated() {
        let img = solid(100, 100, [255, 255, 255]);
        let crop = crop_text_box(&img, &[[0.0, 0.0], [10.0, 0.0], [10.0, 14.0], [0.0, 14.0]]);
        assert_eq!((crop.width(), crop.height()), (10, 14));
    }

    #[test]
    fn extreme_aspect_ratio_is_padded_not_upscaled() {
        let img = solid(300, 30, [255, 255, 255]);
        let crop = crop_text_box(&img, &[[0.0, 0.0], [300.0, 0.0], [300.0, 30.0], [0.0, 30.0]]);
        assert_eq!((crop.width(), crop.height()), (300, 30));
        // At the default min_h = 0 padding is disabled and the crop is
        // resized to 480x48.
        assert!(!crop_pads(&crop, REC_HEIGHT, REC_PAD_MIN_H));
        assert_eq!(resized_width(&crop, REC_HEIGHT, 600), 480);
        // With pad_min_h = 0.5, crops at least 24px tall (and at most 48)
        // are centered instead of upscaled.
        assert!(crop_pads(&crop, REC_HEIGHT, 0.5));
        let mut dst = vec![0.0f32; 3 * 48 * 600];
        pack_crop(
            &crop,
            REC_HEIGHT,
            600,
            &mut dst,
            true,
            &[1.0 / 127.5, 1.0 / 127.5, 1.0 / 127.5],
            &[-1.0, -1.0, -1.0],
        );
        // Centered vertically: rows 9..39 carry white (value 1.0).
        assert_eq!(dst[9 * 600 + 10], 1.0);
        assert_eq!(dst[5 * 600 + 10], 0.0);
        // A 10px-tall crop is below the threshold and is upscaled instead.
        let thin = solid(100, 10, [255, 255, 255]);
        assert!(!crop_pads(&thin, REC_HEIGHT, 0.5));
    }

    #[test]
    fn pack_uses_ceil_width_and_min_canvas() {
        let img = solid(7, 10, [0, 0, 0]);
        let crop = crop_text_box(&img, &[[0.0, 0.0], [7.0, 0.0], [7.0, 10.0], [0.0, 10.0]]);
        // 48 * 7/10 = 33.6 -> 34.
        assert_eq!(resized_width(&crop, REC_HEIGHT, 100), 34);
        assert_eq!(REC_MIN_WIDTH, 16);
    }
}
