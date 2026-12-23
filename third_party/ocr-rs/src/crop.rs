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

/// Width/height ratio below which a crop is a "short line": a single glyph, a
/// table dash or a short label rather than prose. At the 48px recognition
/// height this is ~156px wide, so it covers the narrow table cells that share
/// a batched page but must not be stretched to the widest row's canvas.
pub(crate) const SHORT_LINE_MAX_RATIO: f32 = 3.25;

/// Fraction of the crop height kept by the short-line canvas. A det box around
/// a single thin glyph is much taller than the glyph itself (qppocr's tight
/// box for a table dash is 53×36; the detector hands us 63×48), so the canvas
/// tightens vertically to a normal line height instead of keeping the slack.
pub(crate) const SHORT_LINE_HEIGHT_FRACTION: f32 = 0.75;

/// Width/height ratio of the short-line canvas. It supplies the horizontal
/// context ppocr's line box normally has: wide enough for the recognizer to
/// read one glyph as a line, not so wide that the glyph shrinks again.
pub(crate) const SHORT_LINE_CANVAS_RATIO: f32 = 4.4;

/// Luminance distance from the crop background that marks a pixel as ink.
const INK_DISTANCE: u8 = 60;

/// Share of the crop that may be ink before short-line normalization gives up.
/// A crop that is almost entirely ink has no background to pad with.
const MAX_SHORT_LINE_INK_SHARE: f32 = 0.85;

/// Four-point perspective crop, same semantics as qppocr's `crop_text_box`.
///
/// `pts` are ordered top-left, top-right, bottom-right, bottom-left. The
/// returned image is `cw × ch` where `cw`/`ch` are the longest opposing
/// edges; strips with `ch / cw >= 1.5` come back rotated clockwise
/// (`ch × cw`) so the recognition model reads them horizontally.
pub fn crop_text_box(source: &RgbImage, pts: &[[f32; 2]; 4]) -> RgbImage {
    let (cw, ch) = crop_text_box_raw_dimensions(pts);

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

    if hm[1] == 0.0 && hm[3] == 0.0 && hm[6] == 0.0 && hm[7] == 0.0 {
        let mut columns = Vec::with_capacity(cw as usize);
        for x in 0..cw {
            let xf = x as f64;
            let den = (hm[6] * xf + hm[7] * 0.0) + hm[8];
            let sx = (hm[0] * xf + hm[1] * 0.0 + hm[2]) / den;
            let mut ix = sx.floor() as i32;
            let fx = (sx - ix as f64) as f32;
            ix = ix.clamp(0, src_w - 1);
            columns.push((ix as usize, (ix + 1).min(src_w - 1) as usize, fx));
        }
        for y in 0..ch {
            let yf = y as f64;
            let den = (hm[6] * 0.0 + hm[7] * yf) + hm[8];
            let sy = (hm[3] * 0.0 + hm[4] * yf + hm[5]) / den;
            let mut iy = sy.floor() as i32;
            let fy = (sy - iy as f64) as f32;
            iy = iy.clamp(0, src_h - 1);
            let iy1 = (iy + 1).min(src_h - 1);
            let r0 = &src_data_slice[(iy as usize) * row_stride..];
            let r1 = &src_data_slice[(iy1 as usize) * row_stride..];
            let row_out = &mut dst_data[(y as usize) * (cw as usize) * 3..][..(cw as usize) * 3];
            for (x, &(ix, ix1, fx)) in columns.iter().enumerate() {
                let o = &mut row_out[x * 3..][..3];
                for (channel, out) in o.iter_mut().enumerate() {
                    let v00 = r0[ix * 3 + channel] as f32;
                    let v01 = r0[ix1 * 3 + channel] as f32;
                    let v10 = r1[ix * 3 + channel] as f32;
                    let v11 = r1[ix1 * 3 + channel] as f32;
                    // Bit-level mirror of qppocr: first term two products, rest FMA.
                    let t = v00 * (1.0 - fx) * (1.0 - fy);
                    let t = (v01 * fx).mul_add(1.0 - fy, t);
                    let t = (v10 * (1.0 - fx)).mul_add(fy, t);
                    let v = (v11 * fx).mul_add(fy, t);
                    *out = (v + 0.5).clamp(0.0, 255.0) as u8;
                }
            }
        }
    } else {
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

/// Dimensions of [`crop_text_box`]'s output without sampling any pixels.
///
/// Recognition planning only needs a crop's width/height ratio. Computing the
/// geometry first lets long prose rows skip a full perspective crop when they
/// are checked for short-line normalization.
pub(crate) fn crop_text_box_dimensions(pts: &[[f32; 2]; 4]) -> (i32, i32) {
    let (cw, ch) = crop_text_box_raw_dimensions(pts);
    if ch as f32 / cw as f32 >= VERTICAL_ROTATE_RATIO {
        (ch, cw)
    } else {
        (cw, ch)
    }
}

fn crop_text_box_raw_dimensions(pts: &[[f32; 2]; 4]) -> (i32, i32) {
    let w1 = (pts[0][0] - pts[1][0]).hypot(pts[0][1] - pts[1][1]);
    let w2 = (pts[2][0] - pts[3][0]).hypot(pts[2][1] - pts[3][1]);
    let h1 = (pts[0][0] - pts[3][0]).hypot(pts[0][1] - pts[3][1]);
    let h2 = (pts[1][0] - pts[2][0]).hypot(pts[1][1] - pts[2][1]);
    let cw = 1.max(w1.max(w2) as i32);
    let ch = 1.max(h1.max(h2) as i32);
    (cw, ch)
}

/// Normalizes a short-line crop into a line-like canvas, or returns `None` when
/// the crop is already a normal line or has no usable background.
///
/// The recognition tensor is a shared, `img_h`-tall canvas whose width is set
/// by the widest row in the batch. A 60×48 table dash packed into a 1300-wide
/// canvas is stretched into an unreadable sliver, while the same glyph on its
/// own reads reliably. qppocr avoids this because its tight crops rarely share
/// a batch with full-width prose. This function reconstructs that geometry at
/// the crop level: keep the ink, tighten the height to [`SHORT_LINE_HEIGHT_FRACTION`]
/// of the crop, and pad horizontally to a line aspect with the crop's own
/// background colour. The result is then recognized on its own width.
///
/// Everything scales with the crop height, so the same rule works at any DPI.
pub(crate) fn normalize_short_line_crop(crop: &RgbImage, target_height: u32) -> Option<RgbImage> {
    let (width, height) = (crop.width(), crop.height());
    if width == 0 || height == 0 || target_height == 0 {
        return None;
    }
    if width as f32 / height as f32 >= SHORT_LINE_MAX_RATIO {
        return None;
    }

    let (background, ink) = crop_background_and_ink(crop)?;
    let (x0, y0, x1, y1) = ink;
    let ink_width = x1 - x0 + 1;
    let ink_height = y1 - y0 + 1;

    let canvas_height = ((height as f32 * SHORT_LINE_HEIGHT_FRACTION).round() as u32)
        .max(ink_height + 2)
        .min(height);
    let canvas_width = ((canvas_height as f32 * SHORT_LINE_CANVAS_RATIO).round() as u32)
        .max(ink_width + 2);
    if canvas_height == 0 || canvas_width == 0 {
        return None;
    }
    // Nothing to gain when the crop is already the canvas the recognizer wants.
    if canvas_height == height && canvas_width <= width {
        return None;
    }

    // Integer window centred on the ink, in crop coordinates. Outside the crop
    // is filled with the background colour: the padding replaces page pixels
    // the det box clipped away.
    let ink_cx = (x0 as f32 + x1 as f32 + 1.0) / 2.0;
    let ink_cy = (y0 as f32 + y1 as f32 + 1.0) / 2.0;
    let left = (ink_cx - canvas_width as f32 / 2.0).round() as i32;
    let top = (ink_cy - canvas_height as f32 / 2.0).round() as i32;

    let mut out = RgbImage::from_pixel(canvas_width, canvas_height, image::Rgb(background));
    for y in 0..canvas_height as i32 {
        let sy = top + y;
        if sy < 0 || sy >= height as i32 {
            continue;
        }
        for x in 0..canvas_width as i32 {
            let sx = left + x;
            if sx < 0 || sx >= width as i32 {
                continue;
            }
            out.put_pixel(x as u32, y as u32, *crop.get_pixel(sx as u32, sy as u32));
        }
    }
    Some(out)
}

/// Finds the crop's background colour and ink bounding box.
///
/// The background is the modal luminance of the crop (documents are mostly
/// background), which also works for dark scans where the ink is lighter. Ink
/// is any pixel far enough from that luminance; a crop that is nearly all ink
/// has no background to pad with and is left alone.
fn crop_background_and_ink(
    crop: &RgbImage,
) -> Option<([u8; 3], (u32, u32, u32, u32))> {
    let (width, height) = crop.dimensions();
    let mut histogram = [0u32; 256];
    for pixel in crop.pixels() {
        histogram[luminance(pixel.0) as usize] += 1;
    }
    let background_luminance = histogram
        .iter()
        .enumerate()
        .max_by_key(|(_, count)| **count)
        .map(|(value, _)| value as u8)?;

    let mut sums = [0u64; 3];
    let mut background_pixels = 0u64;
    let mut ink_pixels = 0u64;
    let mut ink: Option<(u32, u32, u32, u32)> = None;
    for (x, y, pixel) in crop.enumerate_pixels() {
        let value = luminance(pixel.0);
        let distance = value.abs_diff(background_luminance);
        if distance <= 8 {
            for (channel, sum) in sums.iter_mut().enumerate() {
                *sum += pixel.0[channel] as u64;
            }
            background_pixels += 1;
        } else if distance > INK_DISTANCE {
            ink_pixels += 1;
            ink = Some(match ink {
                Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                None => (x, y, x, y),
            });
        }
    }

    let ink = ink?;
    if ink_pixels as f32 / (width as f32 * height as f32) > MAX_SHORT_LINE_INK_SHARE {
        return None;
    }
    let background = if background_pixels == 0 {
        [background_luminance; 3]
    } else {
        [
            (sums[0] / background_pixels) as u8,
            (sums[1] / background_pixels) as u8,
            (sums[2] / background_pixels) as u8,
        ]
    };
    Some((background, ink))
}

fn luminance(pixel: [u8; 3]) -> u8 {
    ((pixel[0] as u32 * 299 + pixel[1] as u32 * 587 + pixel[2] as u32 * 114) / 1000) as u8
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
    let (sw, sh) = (crop.width() as i32, crop.height() as i32);
    if resized_w == 0 || img_h == 0 || sw <= 0 || sh <= 0 {
        return;
    }
    let scale_x = sw as f32 / resized_w as f32;
    let scale_y = sh as f32 / img_h as f32;
    let mut columns = Vec::with_capacity(resized_w);
    for x in 0..resized_w as i32 {
        let fx = ((x as f32 + 0.5) * scale_x - 0.5).max(0.0);
        let ix = (fx as i32).min(sw - 1);
        let wx = fx - ix as f32;
        let ix1 = (ix + 1).min(sw - 1);
        columns.push((ix as usize, ix1 as usize, wx));
    }
    let src_data = crop.as_raw();
    let row_stride = (sw as usize) * 3;
    for y in 0..img_h {
        let fy = ((y as f32 + 0.5) * scale_y - 0.5).max(0.0);
        let iy = (fy as i32).min(sh - 1);
        let wy = fy - iy as f32;
        let iy1 = (iy + 1).min(sh - 1);
        let r0 = &src_data[(iy as usize) * row_stride..];
        let r1 = &src_data[(iy1 as usize) * row_stride..];
        for (x, &(ix, ix1, wx)) in columns.iter().enumerate() {
            let mut rounded = [0u8; 3];
            for (channel, out) in rounded.iter_mut().enumerate() {
                let v00 = r0[ix * 3 + channel] as f32;
                let v01 = r0[ix1 * 3 + channel] as f32;
                let v10 = r1[ix * 3 + channel] as f32;
                let v11 = r1[ix1 * 3 + channel] as f32;
                let t = v00 * (1.0 - wx) * (1.0 - wy);
                let t = (v01 * wx).mul_add(1.0 - wy, t);
                let t = (v10 * (1.0 - wx)).mul_add(wy, t);
                let v = (v11 * wx).mul_add(wy, t);
                *out = (v + 0.5).clamp(0.0, 255.0) as u8;
            }
            for ch in 0..3 {
                dst[(ch * img_h + y) * img_w + x] =
                    rounded[ch] as f32 * scales[ch] + offsets[ch];
            }
        }
    }
}

/// Bilinear resize with half-pixel centers (`cv2.INTER_LINEAR`), u8 in/out,
/// `+0.5` truncation. Mirrors qppocr's scalar implementation.
#[cfg(test)]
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
    fn short_line_crop_pads_a_dash_into_a_line_canvas() {
        // Detector box around a table dash: 63x48 white, ink 45x3 in the middle.
        let mut crop = solid(63, 48, [255, 255, 255]);
        for y in 25..28 {
            for x in 10..55 {
                crop.put_pixel(x, y, Rgb([0, 0, 0]));
            }
        }
        let normalized = normalize_short_line_crop(&crop, REC_HEIGHT).expect("short line");
        // 0.75 * 48 = 36 high; 4.4 * 36 = 158 wide.
        assert_eq!((normalized.width(), normalized.height()), (158, 36));
        // The dash survives 1:1 and sits in the canvas centre.
        assert_eq!(normalized.get_pixel(79, 18), &Rgb([0, 0, 0]));
        assert_eq!(normalized.get_pixel(57, 18), &Rgb([0, 0, 0]));
        assert_eq!(normalized.get_pixel(101, 18), &Rgb([0, 0, 0]));
        assert_eq!(normalized.get_pixel(56, 18), &Rgb([255, 255, 255]));
        assert_eq!(normalized.get_pixel(102, 18), &Rgb([255, 255, 255]));
        // Padding uses the crop background, not a hard-coded white.
        assert_eq!(normalized.get_pixel(0, 0), &Rgb([255, 255, 255]));
        assert_eq!(normalized.get_pixel(157, 35), &Rgb([255, 255, 255]));
    }

    #[test]
    fn short_line_crop_keeps_dark_scan_background() {
        let mut crop = solid(60, 48, [12, 12, 12]);
        for y in 22..26 {
            for x in 12..48 {
                crop.put_pixel(x, y, Rgb([240, 240, 240]));
            }
        }
        let normalized = normalize_short_line_crop(&crop, REC_HEIGHT).expect("short line");
        assert_eq!(normalized.get_pixel(0, 0), &Rgb([12, 12, 12]));
        assert_eq!(normalized.get_pixel(normalized.width() / 2, 18), &Rgb([240, 240, 240]));
    }

    #[test]
    fn short_line_crop_leaves_normal_lines_and_blank_crops_alone() {
        // A prose-width crop is already line-like.
        let wide = solid(400, 48, [255, 255, 255]);
        assert!(normalize_short_line_crop(&wide, REC_HEIGHT).is_none());
        // No ink: nothing to centre on.
        let blank = solid(60, 48, [255, 255, 255]);
        assert!(normalize_short_line_crop(&blank, REC_HEIGHT).is_none());
    }

    #[test]
    fn short_line_crop_height_follows_tall_ink() {
        // Ink taller than the 0.75 line height must not be clipped.
        let mut crop = solid(60, 48, [255, 255, 255]);
        for y in 2..46 {
            for x in 20..28 {
                crop.put_pixel(x, y, Rgb([0, 0, 0]));
            }
        }
        let normalized = normalize_short_line_crop(&crop, REC_HEIGHT).expect("short line");
        assert_eq!(normalized.height(), 46);
        assert!(normalized.width() as f32 / normalized.height() as f32 > 4.0);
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

    #[test]
    fn fused_pack_matches_resize_then_normalize_bit_for_bit() {
        let img = quadrants(37, 23);
        let crop = crop_text_box(&img, &[[0.0, 0.0], [37.0, 0.0], [37.0, 23.0], [0.0, 23.0]]);
        let (img_h, img_w) = (48u32, 96u32);
        let resized_w = resized_width(&crop, img_h, img_w);
        let resized = resize_bilinear_rgb(&crop, resized_w, img_h);
        let scales = [1.0 / 127.5, 1.0 / 127.5, 1.0 / 127.5];
        let offsets = [-1.0, -1.0, -1.0];
        let mut expected = vec![0.0f32; 3 * img_h as usize * img_w as usize];
        for y in 0..img_h as usize {
            for x in 0..resized_w as usize {
                for ch in 0..3 {
                    let v = resized.as_raw()[(y * resized_w as usize + x) * 3 + ch] as f32;
                    expected[(ch * img_h as usize + y) * img_w as usize + x] =
                        v * scales[ch] + offsets[ch];
                }
            }
        }
        let mut actual = vec![0.0f32; expected.len()];
        pack_crop(&crop, img_h, img_w, &mut actual, false, &scales, &offsets);
        assert_eq!(actual.len(), expected.len());
        for (index, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "packed value {index} differs: {actual} vs {expected}"
            );
        }
    }
}
