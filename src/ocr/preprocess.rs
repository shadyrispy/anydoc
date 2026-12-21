//! Scanned-page cleanup before OCR, on the pure-Rust Leptonica port.
//!
//! This is deliberately narrow: recognition needs black glyphs, not a
//! photograph. A visible watermark is painted with reduced opacity, so its
//! pixels are lighter than the body ink even when the watermark colour is
//! black (`black at 0.22` lands near luminance 199 on white). A luminance
//! threshold removes those pixels before detection, which stops the detector
//! from fusing watermark glyphs into body lines and from losing body rows
//! behind a dark mark.
//!
//! It runs only when the page actually looks like a document with a light
//! background and mid-tone ink: photos, dark scans and blank pages are left
//! untouched.

use leptonica::color::threshold::threshold_to_binary;
use leptonica::core::pixel::{compose_rgba, extract_rgb};
use leptonica::core::{Pix, PixelDepth};

/// Watermark ink at the strongest opacity in the regression batch is ~158 on
/// white, but only ~139 over the table's 12% grey header fill. The threshold
/// must stay below that 139 and high enough to keep thin Songti strokes:
/// 120 erased Songti glyph edges (v15/v19 lost body characters), 140 keeps
/// them and still drops the strongest watermark tone in the matrix.
const INK_THRESHOLD: u8 = 140;

/// Minimum share of near-white pixels for a page to count as a document.
const MIN_BACKGROUND: f64 = 0.55;
/// Mid-tone share below which a page has no watermark/scan noise to clean.
const MIN_MIDTONE: f64 = 0.002;
/// Mid-tone share above which the page is probably a photo, not a document.
const MAX_MIDTONE: f64 = 0.25;
/// Dark share below which a page is blank.
const MIN_DARK: f64 = 0.005;

fn luminance(r: u8, g: u8, b: u8) -> u8 {
    ((r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000) as u8
}

/// Returns cleaned RGB pixels when the page should be binarized.
///
/// `None` means "leave the page alone" (blank, photo, dark scan, or any
/// Leptonica error); OCR then uses the original pixels exactly as before.
pub fn clean_for_ocr(width: u32, height: u32, rgb: &[u8]) -> Option<Vec<u8>> {
    if std::env::var_os("ANYDOC_NO_PREPROCESS").is_some() {
        return None;
    }
    if width == 0 || height == 0 || rgb.len() < width as usize * height as usize * 3 {
        return None;
    }
    let mut background = 0u64;
    let mut midtone = 0u64;
    let mut dark = 0u64;
    let mut sampled = 0u64;
    for y in (0..height as usize).step_by(4) {
        for x in (0..width as usize).step_by(4) {
            let i = (y * width as usize + x) * 3;
            let l = luminance(rgb[i], rgb[i + 1], rgb[i + 2]);
            match l {
                236..=255 => background += 1,
                110..=235 => midtone += 1,
                _ => dark += 1,
            }
            sampled += 1;
        }
    }
    if sampled == 0 {
        return None;
    }
    let background = background as f64 / sampled as f64;
    let midtone = midtone as f64 / sampled as f64;
    let dark = dark as f64 / sampled as f64;
    if background < MIN_BACKGROUND
        || midtone < MIN_MIDTONE
        || midtone > MAX_MIDTONE
        || dark < MIN_DARK
    {
        return None;
    }

    let mut pix = Pix::new(width, height, PixelDepth::Bit32).ok()?;
    {
        let mut mutable = pix.to_mut();
        let wpl = mutable.wpl() as usize;
        let data = mutable.data_mut();
        for y in 0..height as usize {
            let row = &rgb[y * width as usize * 3..(y + 1) * width as usize * 3];
            let line = &mut data[y * wpl..y * wpl + width as usize];
            for (x, chunk) in row.as_chunks::<3>().0.iter().enumerate() {
                line[x] = compose_rgba(chunk[0], chunk[1], chunk[2], 255);
            }
        }
        pix = Pix::from(mutable);
    }
    let gray = pix.convert_rgb_to_luminance().ok()?;
    let binary = threshold_to_binary(&gray, INK_THRESHOLD).ok()?;
    let cleaned = binary.convert_to_32().ok()?;

    let wpl = cleaned.wpl() as usize;
    let data = cleaned.data();
    let mut out = vec![0u8; width as usize * height as usize * 3];
    for y in 0..height as usize {
        let line = &data[y * wpl..y * wpl + width as usize];
        let row = &mut out[y * width as usize * 3..(y + 1) * width as usize * 3];
        for (x, word) in line.iter().enumerate() {
            let (r, g, b) = extract_rgb(*word);
            row[x * 3] = r;
            row[x * 3 + 1] = g;
            row[x * 3 + 2] = b;
        }
    }
    // Thin ruling lines lose too much contrast in the 150 dpi recognition
    // render and the 120 threshold would erase them. Long horizontal/vertical
    // runs are structural, not watermark ink (a diagonal mark never makes a
    // page-wide run), so restore them as black in the cleaned page. The table
    // detector then sees the same grid the original page has.
    paint_rules(rgb, width as usize, height as usize, &mut out);

    log::info!(
        "preprocess: leptonica binarized {width}x{height} page (ink < {INK_THRESHOLD}, \
         background {:.0}% midtone {:.1}% dark {:.1}%)",
        background * 100.0,
        midtone * 100.0,
        dark * 100.0
    );
    Some(out)
}

/// Repaints long dark runs (ruling lines) that the ink threshold erased.
fn paint_rules(rgb: &[u8], width: usize, height: usize, out: &mut [u8]) {
    const RULE: u8 = 215;
    let dark = |x: usize, y: usize| {
        let i = (y * width + x) * 3;
        luminance(rgb[i], rgb[i + 1], rgb[i + 2]) < RULE
    };
    let min_h = (width as f32 * 0.25) as usize;
    let min_v = (height as f32 * 0.12) as usize;
    for y in 0..height {
        let (mut run, mut start) = (0usize, 0usize);
        for x in 0..=width {
            let ink = x < width && dark(x, y);
            if ink {
                if run == 0 {
                    start = x;
                }
                run += 1;
            } else {
                if run >= min_h {
                    for xx in start..start + run {
                        let i = (y * width + xx) * 3;
                        out[i] = 0;
                        out[i + 1] = 0;
                        out[i + 2] = 0;
                    }
                }
                run = 0;
            }
        }
    }
    for x in 0..width {
        let (mut run, mut start) = (0usize, 0usize);
        for y in 0..=height {
            let ink = y < height && dark(x, y);
            if ink {
                if run == 0 {
                    start = y;
                }
                run += 1;
            } else {
                if run >= min_v {
                    for yy in start..start + run {
                        let i = (yy * width + x) * 3;
                        out[i] = 0;
                        out[i + 1] = 0;
                        out[i + 2] = 0;
                    }
                }
                run = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(background: u8, ink: &[(u8, u8)]) -> Vec<u8> {
        let (w, h) = (40usize, 20usize);
        let mut rgb = vec![background; w * h * 3];
        for &(x, y) in ink {
            let i = (y as usize * w + x as usize) * 3;
            rgb[i..i + 3].copy_from_slice(&[0, 0, 0]);
        }
        rgb
    }

    fn pixel(rgb: &[u8], x: usize, y: usize) -> (u8, u8, u8) {
        let i = (y * 40 + x) * 3;
        (rgb[i], rgb[i + 1], rgb[i + 2])
    }

    #[test]
    fn light_watermark_pixels_are_removed_and_body_stays_black() {
        // Body ink (black) plus one 200-luminance watermark stroke.
        let mut rgb = page(255, &[(4, 4), (5, 4), (6, 4)]);
        let wm = (200, 200, 200);
        let i = (4 * 40 + 20) * 3;
        rgb[i..i + 3].copy_from_slice(&[wm.0, wm.1, wm.2]);
        let cleaned = clean_for_ocr(40, 20, &rgb).expect("watermarked page is cleaned");
        assert_eq!(pixel(&cleaned, 4, 4), (0, 0, 0), "body ink must stay black");
        assert_eq!(pixel(&cleaned, 20, 4), (255, 255, 255), "watermark must become white");
    }

    #[test]
    fn black_low_opacity_watermark_is_removed_too() {
        // Black at 22% over white renders near 199, like the batch's v04.
        let mut rgb = page(255, &[(4, 4)]);
        let i = (8 * 40 + 24) * 3;
        rgb[i..i + 3].copy_from_slice(&[199, 199, 199]);
        let cleaned = clean_for_ocr(40, 20, &rgb).expect("dark watermark is still a document");
        assert_eq!(pixel(&cleaned, 24, 8), (255, 255, 255));
    }

    #[test]
    fn blank_and_photo_pages_are_left_alone() {
        let blank = page(255, &[]);
        assert!(clean_for_ocr(40, 20, &blank).is_none());
        let photo = vec![128u8; 40 * 20 * 3];
        assert!(clean_for_ocr(40, 20, &photo).is_none());
    }
}
