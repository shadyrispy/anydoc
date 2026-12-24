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
//! background and mid-tone ink: photos, dark scans, colored screenshots and
//! blank pages are left untouched.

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
/// Original mid-tone share exemption, retained for zero regression.
///
/// The threshold only helps when the page has solid ink to keep. Small type
/// captured at low resolution (594×1252 synthetic calibration pages, phone
/// screenshots) is almost entirely anti-aliased mid-tone: only the stroke
/// cores fall below 140, so binarizing shreds the glyphs into specks and the
/// recognizer returns garbage. The 594×1252 page-text sample measures 0.926
/// and must keep this exemption; removing it destroys the recognized text.
const MIN_MIDTONE_SHARE_OF_INK_ORIGINAL: f64 = 0.70;
/// Lower mid-tone share accepted only when the page also has dense ink.
const MIN_MIDTONE_SHARE_OF_INK_DENSE: f64 = 0.60;
/// Minimum page-wide ink density for the additional low-resolution exemption.
///
/// Watermark pages are mostly white paper: only 2.3–4% of their pixels are ink,
/// while the degraded screenshot is 29.5% ink and the 300 dpi page-text sample
/// is 11.4%. The 626×1006 degraded screenshot has share 0.688, just below the
/// original 0.70 threshold, but 29.5% ink. Requiring a substantial anti-
/// aliased text field keeps sparse watermark pages (share 0.63–0.66, ink
/// 2.3–3.95%) on the binarization path.
const MIN_INK_DENSITY_FOR_ANTIALIASED_TEXT: f64 = 0.12;
/// Long edge below which a capture is low resolution.
///
/// At 150–200 dpi type is a couple of anti-aliased pixels tall, so the
/// threshold destroys it. At 300 dpi (the PDF render, the batch fixtures at
/// 3509×2480) glyph strokes are several pixels thick and survive. Restrict the
/// mid-tone guard to small pages so dense table and watermark pages keep their
/// cleanup.
const MIN_LONG_EDGE_FOR_BINARIZATION: u32 = 1600;
/// Channel spread above which a pixel is visibly colored rather than grey.
///
/// A slightly tinted scan stays below this (paper at `#f5f0e0` spreads 21),
/// while saturated UI fills and icon colors spread far more.
const CHROMATIC_SPREAD: u8 = 40;
/// Share of colored pixels above which the page may be a screenshot.
///
/// Screenshots are flattened UI, not paper: white-on-blue banners, colored
/// icons and colored links spread over the page. Binarizing them by luminance
/// turns a blue banner black and its white title into holes, and shreds the
/// anti-aliased UI text. This is only treated as a screenshot when the ink is
/// also mid-tone dominated, so a colored scan with solid body text still gets
/// its watermark cleanup.
const MAX_CHROMATIC_SHARE: f64 = 0.02;
/// Luminance under which a pixel counts as solid body ink.
const DARK_INK: u8 = 90;
/// Share of sampled pixels that must be light mid-tone with no dark neighbour
/// before the page is treated as carrying a watermark.
///
/// Anti-aliased glyph edges are mid-tone too, but they always touch a dark
/// stroke core; a watermark is a light mark floating on the paper. Sampling
/// a small neighbourhood separates the two cheaply, without the full-page
/// binarization that used to run on every clean scan. A clean 300 dpi scan
/// measures 0.16–0.28% here; the watermark fixture measures ~2.5% at both 150
/// and 300 dpi.
const MIN_ISOLATED_LIGHT_SHARE: f64 = 0.004;
/// Radius of the dark-ink neighbourhood sampled around each mid-tone pixel.
/// Three pixels reaches past the anti-aliasing shell of a glyph stroke while a
/// watermark stroke floating between text lines stays clear of it.
const ISOLATION_RADIUS: usize = 3;

fn luminance(r: u8, g: u8, b: u8) -> u8 {
    ((r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000) as u8
}

/// Returns cleaned RGB pixels when the page should be binarized.
///
/// `None` means "leave the page alone" (blank, photo, dark scan, a clean scan
/// with no watermark signal, or any Leptonica error); OCR then uses the
/// original pixels exactly as before.
pub fn clean_for_ocr(width: u32, height: u32, rgb: &[u8]) -> Option<Vec<u8>> {
    clean_for_ocr_mode(width, height, rgb, true)
}

/// Like [`clean_for_ocr`], but never skips a clean page.
///
/// Rotation recovery re-recognizes pixels that were already turned once; that
/// second pass must see the same binarized frame as a normal upright page, so
/// the fast clean-page skip is disabled there.
pub(crate) fn clean_for_ocr_force(width: u32, height: u32, rgb: &[u8]) -> Option<Vec<u8>> {
    clean_for_ocr_mode(width, height, rgb, false)
}

fn clean_for_ocr_mode(
    width: u32,
    height: u32,
    rgb: &[u8],
    allow_clean_skip: bool,
) -> Option<Vec<u8>> {
    if std::env::var_os("ANYDOC_NO_PREPROCESS").is_some() {
        return None;
    }
    if width == 0 || height == 0 || rgb.len() < width as usize * height as usize * 3 {
        return None;
    }
    let mut background = 0u64;
    let mut midtone = 0u64;
    let mut dark = 0u64;
    let mut chromatic = 0u64;
    let mut isolated_light = 0u64;
    let mut sampled = 0u64;
    // Small synthetic pages need every fourth pixel to see their sparse test
    // marks; full pages can afford a coarser census.
    let step = if u64::from(width) * u64::from(height) > 1_000_000 { 8 } else { 4 };
    for y in (0..height as usize).step_by(step) {
        for x in (0..width as usize).step_by(step) {
            let i = (y * width as usize + x) * 3;
            let (r, g, b) = (rgb[i], rgb[i + 1], rgb[i + 2]);
            let l = luminance(r, g, b);
            match l {
                236..=255 => background += 1,
                110..=235 => midtone += 1,
                _ => dark += 1,
            }
            if r.max(g).max(b) - r.min(g).min(b) > CHROMATIC_SPREAD {
                chromatic += 1;
            }
            if (110..=235).contains(&l) && !has_dark_neighbour(rgb, width, height, x, y) {
                isolated_light += 1;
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
    let chromatic = chromatic as f64 / sampled as f64;
    let isolated_light = isolated_light as f64 / sampled as f64;
    if background < MIN_BACKGROUND
        || midtone < MIN_MIDTONE
        || midtone > MAX_MIDTONE
        || dark < MIN_DARK
    {
        return None;
    }
    // Binarization protects body ink only if enough of it is already dark.
    // On a low-resolution capture nearly all ink is anti-aliased mid-tone, so
    // thresholding keeps just the stroke cores and destroys the glyphs; the
    // original pixels are the better input there. The same holds for a
    // screenshot rendered at 300 dpi: its pixels are many, but the UI text
    // and graphics are still anti-aliased/flat color, not paper ink.
    let ink = midtone + dark;
    let midtone_share_of_ink = if ink > 0.0 { midtone / ink } else { 0.0 };
    let exemption_shape =
        width.max(height) < MIN_LONG_EDGE_FOR_BINARIZATION || chromatic > MAX_CHROMATIC_SHARE;
    let original_exemption = midtone_share_of_ink > MIN_MIDTONE_SHARE_OF_INK_ORIGINAL;
    let dense_exemption = midtone_share_of_ink > MIN_MIDTONE_SHARE_OF_INK_DENSE
        && ink > MIN_INK_DENSITY_FOR_ANTIALIASED_TEXT;
    if exemption_shape && (original_exemption || dense_exemption) {
        let reason =
            if chromatic > MAX_CHROMATIC_SHARE { "colored screenshot" } else { "low resolution" };
        log::info!(
            "preprocess: skipped binarization on {width}x{height} page \
             ({reason}, midtone {:.0}% of ink, ink {:.1}%, chromatic {:.1}%)",
            midtone_share_of_ink * 100.0,
            ink * 100.0,
            chromatic * 100.0
        );
        return None;
    }
    // Clean scans and already-bitonal pages have no light mark floating away
    // from the glyphs: their mid-tones are anti-aliasing, and binarizing them
    // costs a full-page conversion while changing glyph edges. Only pay for
    // the cleanup when a watermark-shaped signal is actually present.
    if allow_clean_skip && isolated_light < MIN_ISOLATED_LIGHT_SHARE {
        log::info!(
            "preprocess: skipped binarization on {width}x{height} page \
             (clean, isolated light ink {:.2}%)",
            isolated_light * 100.0
        );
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

/// True when the neighbourhood around `(x, y)` holds solid dark ink.
fn has_dark_neighbour(rgb: &[u8], width: u32, height: u32, x: usize, y: usize) -> bool {
    let x0 = x.saturating_sub(ISOLATION_RADIUS);
    let y0 = y.saturating_sub(ISOLATION_RADIUS);
    let x1 = (x + ISOLATION_RADIUS).min(width as usize - 1);
    let y1 = (y + ISOLATION_RADIUS).min(height as usize - 1);
    for yy in y0..=y1 {
        for xx in x0..=x1 {
            let i = (yy * width as usize + xx) * 3;
            if luminance(rgb[i], rgb[i + 1], rgb[i + 2]) < DARK_INK {
                return true;
            }
        }
    }
    false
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

    fn dots(rgb: &mut [u8], width: usize, points: &[(usize, usize)], color: [u8; 3]) {
        for &(x, y) in points {
            let i = (y * width + x) * 3;
            rgb[i..i + 3].copy_from_slice(&color);
        }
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
    fn low_resolution_antialiased_text_is_left_alone() {
        // A clean small page whose glyphs are mostly anti-aliased mid-tone,
        // like the degraded 626×1006 screenshot: binarizing at 140 would keep
        // only the stroke cores and shred the text into specks. The anti-
        // aliased text covers 30% of the page, well above the ink-density
        // guard, so this stays on the skip path.
        let mut rgb = page(255, &[]);
        for &(x, y) in &[(0usize, 0usize), (8, 4), (16, 8), (24, 12)] {
            let i = (y * 40 + x) * 3;
            rgb[i..i + 3].copy_from_slice(&[0, 0, 0]);
        }
        for &(x, y) in &[
            (0usize, 4usize),
            (4, 8),
            (8, 12),
            (12, 16),
            (16, 0),
            (20, 4),
            (24, 8),
            (28, 12),
            (32, 16),
            (36, 0),
            (36, 4),
        ] {
            let i = (y * 40 + x) * 3;
            rgb[i..i + 3].copy_from_slice(&[185, 185, 185]);
        }
        assert!(
            clean_for_ocr(40, 20, &rgb).is_none(),
            "mid-tone-dominated ink must not be binarized"
        );
    }

    #[test]
    fn high_resolution_midtone_heavy_pages_are_still_binarized() {
        // The same ink statistics at 300 dpi size (dense table page with a
        // watermark): glyph strokes are thick, so cleanup must still run even
        // when mid-tone ink dominates and density is above the low-resolution
        // guard.
        let (w, h) = (2000usize, 400usize);
        let mut rgb = vec![255u8; w * h * 3];
        for y in (20..400).step_by(12) {
            for x in (100..1900).step_by(8) {
                let i = (y * w + x) * 3;
                rgb[i..i + 3].copy_from_slice(&[185, 185, 185]);
            }
        }
        for y in (4..400).step_by(50) {
            for x in (100..1900).step_by(8) {
                let i = (y * w + x) * 3;
                rgb[i..i + 3].copy_from_slice(&[0, 0, 0]);
            }
        }
        let cleaned =
            clean_for_ocr(w as u32, h as u32, &rgb).expect("300 dpi pages keep watermark cleanup");
        let i = (20 * w + 1200) * 3;
        assert_eq!(&cleaned[i..i + 3], &[255, 255, 255], "watermark must become white");
    }

    fn fill(
        rgb: &mut [u8],
        width: usize,
        x0: usize,
        y0: usize,
        w: usize,
        h: usize,
        color: [u8; 3],
    ) {
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                let i = (y * width + x) * 3;
                rgb[i..i + 3].copy_from_slice(&color);
            }
        }
    }

    #[test]
    fn colored_screenshot_is_left_alone() {
        // A flat blue banner with a white title over dark anti-aliased UI text:
        // the 140 threshold would blacken the banner and punch the title into
        // holes. The page is 300 dpi sized, so only colorfulness can tell it
        // apart from a scanned document.
        let (w, h) = (2000usize, 400usize);
        let mut rgb = vec![255u8; w * h * 3];
        fill(&mut rgb, w, 0, 0, w, 80, [47, 128, 237]);
        fill(&mut rgb, w, 600, 20, 800, 30, [255, 255, 255]);
        fill(&mut rgb, w, 100, 200, 1600, 8, [90, 90, 90]);
        assert!(
            clean_for_ocr(w as u32, h as u32, &rgb).is_none(),
            "colored UI pages must not be binarized"
        );
    }

    #[test]
    fn colored_scan_with_solid_body_ink_keeps_binarization() {
        // A colored seal/header takes 2.5% of the page, but the body ink is
        // solid dark and dominates the mid-tone budget. Watermark cleanup
        // must still run.
        let (w, h) = (2000usize, 400usize);
        let mut rgb = vec![255u8; w * h * 3];
        fill(&mut rgb, w, 100, 100, 200, 100, [120, 180, 240]);
        fill(&mut rgb, w, 900, 100, 200, 100, [0, 0, 0]);
        assert!(
            clean_for_ocr(w as u32, h as u32, &rgb).is_some(),
            "a colored scan with solid body ink still needs watermark cleanup"
        );
    }

    #[test]
    fn colored_screenshots_keep_the_original_threshold_regardless_of_ink_density() {
        // 2000x400 is sampled every 4 px: 500*100 = 50,000 samples. The blue
        // column is chromatic and dark (luminance 29), the black bar is dark
        // ink, and the 260x260 grey patch adds 65*65 = 4,225 mid-tone samples.
        // The bar overwrites 24 blue samples, so dark = 1,528 and ink = 5,753
        // (11.5%, below the new 12% gate); mid-tone share of ink is
        // 4,225/5,753 = 73.4% (> 0.70) and chromatic share is 1,128/50,000 =
        // 2.26% (> 2%). This covers the original `share > 0.70` branch, which
        // does not look at ink density: the colored screenshot must still be
        // left alone even though its ink is sparse.
        let midtone = 4_225.0 / 50_000.0;
        let dark = 1_528.0 / 50_000.0;
        assert!(midtone + dark < MIN_INK_DENSITY_FOR_ANTIALIASED_TEXT);
        assert!(midtone / (midtone + dark) > MIN_MIDTONE_SHARE_OF_INK_ORIGINAL);
        let chromatic = 1_128.0 / 50_000.0;
        assert!(chromatic > MAX_CHROMATIC_SHARE);
        let (w, h) = (2000usize, 400usize);
        let mut rgb = vec![255u8; w * h * 3];
        fill(&mut rgb, w, 100, 8, 48, 384, [0, 0, 255]);
        fill(&mut rgb, w, 100, 200, 800, 8, [0, 0, 0]);
        fill(&mut rgb, w, 1000, 100, 260, 260, [185, 185, 185]);
        assert!(
            clean_for_ocr(w as u32, h as u32, &rgb).is_none(),
            "a colored page above the original share threshold must skip binarization"
        );
    }

    #[test]
    fn low_resolution_sparse_watermark_is_still_binarized() {
        // 6 mid-tone + 3 dark samples out of 100 sampled pixels = 9% ink and
        // 0.667 mid-tone share: the new branch needs share > 0.60 but rejects
        // this sparse watermark on ink density.
        let mut rgb = vec![255u8; 40 * 40 * 3];
        for &(x, y) in &[(0usize, 0usize), (0, 36), (36, 36)] {
            let i = (y * 40 + x) * 3;
            rgb[i..i + 3].copy_from_slice(&[0, 0, 0]);
        }
        for &(x, y) in &[(16usize, 4usize), (20, 8), (24, 12), (28, 16), (32, 20), (36, 24)] {
            let i = (y * 40 + x) * 3;
            rgb[i..i + 3].copy_from_slice(&[185, 185, 185]);
        }
        let cleaned = clean_for_ocr(40, 40, &rgb).expect("sparse watermark page is cleaned");
        assert_eq!(pixel(&cleaned, 16, 4), (255, 255, 255));
        assert_eq!(pixel(&cleaned, 0, 0), (0, 0, 0));
    }

    #[test]
    fn dense_midtone_below_original_share_uses_the_new_exemption() {
        // 9 mid-tone + 4 dark samples out of 100 = 13% ink at 0.692 share.
        // This is the degraded-screenshot regime: below the original 0.70
        // share, but dense enough for the new exemption.
        let mut rgb = vec![255u8; 40 * 40 * 3];
        for &(x, y) in &[(0usize, 0usize), (0, 36), (36, 0), (36, 36)] {
            let i = (y * 40 + x) * 3;
            rgb[i..i + 3].copy_from_slice(&[0, 0, 0]);
        }
        for &(x, y) in &[
            (12usize, 12usize),
            (16, 8),
            (20, 4),
            (24, 16),
            (28, 12),
            (32, 8),
            (12, 28),
            (20, 28),
            (28, 28),
        ] {
            let i = (y * 40 + x) * 3;
            rgb[i..i + 3].copy_from_slice(&[185, 185, 185]);
        }
        assert!(clean_for_ocr(40, 40, &rgb).is_none());
    }

    #[test]
    fn midtone_share_exactly_060_does_not_use_the_dense_exemption() {
        // 24 mid-tone + 16 dark samples out of 100 sampled pixels: share is
        // exactly 24/40 = 0.60 and ink is 40%. The dense clause is a strict
        // `> 0.60`, so equality must not exempt the page and it is binarized.
        let midtone = 24.0 / 100.0;
        let dark = 16.0 / 100.0;
        assert_eq!(midtone / (midtone + dark), MIN_MIDTONE_SHARE_OF_INK_DENSE);
        let (w, h) = (40usize, 40usize);
        let mut rgb = vec![255u8; w * h * 3];
        fill(&mut rgb, w, 0, 0, 24, 16, [185, 185, 185]);
        fill(&mut rgb, w, 24, 16, 16, 16, [0, 0, 0]);
        assert!(
            clean_for_ocr(w as u32, h as u32, &rgb).is_some(),
            "share exactly 0.60 must not trigger the dense exemption"
        );
    }

    #[test]
    fn midtone_share_exactly_070_does_not_use_the_original_exemption() {
        // 7 mid-tone + 3 dark samples out of 128: share is exactly 7/10 =
        // 0.70 and ink is 10/128 = 0.078125 (<= 0.12). 32x64 is chosen so
        // 7/128, 3/128 and their sum are exact binary fractions; with 100
        // samples the same counts compute as 0.7000000000000001. The original
        // clause is a strict `> 0.70` and the dense clause also needs ink >
        // 0.12, so equality must not exempt the page and it is binarized.
        let midtone = 7.0 / 128.0;
        let dark = 3.0 / 128.0;
        assert_eq!(midtone / (midtone + dark), MIN_MIDTONE_SHARE_OF_INK_ORIGINAL);
        let (w, h) = (32usize, 64usize);
        let mut rgb = vec![255u8; w * h * 3];
        dots(
            &mut rgb,
            w,
            &[(0, 0), (4, 0), (8, 0), (12, 0), (16, 0), (20, 0), (24, 0)],
            [185, 185, 185],
        );
        dots(&mut rgb, w, &[(0, 8), (4, 8), (8, 8)], [0, 0, 0]);
        assert!(
            clean_for_ocr(w as u32, h as u32, &rgb).is_some(),
            "share exactly 0.70 must not trigger the original exemption"
        );
    }

    #[test]
    fn ink_density_exactly_012_does_not_use_the_dense_exemption() {
        // 8 mid-tone + 4 dark samples out of 100: share is 8/12 = 0.667
        // (below the original 0.70) and ink is exactly 12/100 = 0.12. The
        // dense clause is a strict `> 0.12`, so equality must not exempt the
        // page and it is binarized.
        let midtone = 8.0 / 100.0;
        let dark = 4.0 / 100.0;
        assert_eq!(midtone + dark, MIN_INK_DENSITY_FOR_ANTIALIASED_TEXT);
        let (w, h) = (40usize, 40usize);
        let mut rgb = vec![255u8; w * h * 3];
        dots(
            &mut rgb,
            w,
            &[(0, 0), (4, 0), (8, 0), (12, 0), (16, 0), (20, 0), (24, 0), (28, 0)],
            [185, 185, 185],
        );
        dots(&mut rgb, w, &[(0, 8), (4, 8), (8, 8), (12, 8)], [0, 0, 0]);
        assert!(
            clean_for_ocr(w as u32, h as u32, &rgb).is_some(),
            "ink exactly 0.12 must not trigger the dense exemption"
        );
    }

    #[test]
    fn original_share_above_070_stays_exempt_with_sparse_ink() {
        // 3 mid-tone + 1 dark sample out of 50 = 8% ink at 0.75 share. The
        // original branch must keep this page exempt even though the new
        // density branch would reject it.
        let mut rgb = page(255, &[(0, 0)]);
        for &(x, y) in &[(16usize, 4usize), (24, 12), (32, 16)] {
            let i = (y * 40 + x) * 3;
            rgb[i..i + 3].copy_from_slice(&[185, 185, 185]);
        }
        assert!(clean_for_ocr(40, 20, &rgb).is_none());
    }

    #[test]
    fn zero_sized_and_short_buffers_are_ignored() {
        assert!(clean_for_ocr(0, 20, &[]).is_none());
        assert!(clean_for_ocr(40, 0, &[]).is_none());
        let short = vec![255u8; 40 * 20 * 3 - 1];
        assert!(clean_for_ocr(40, 20, &short).is_none());
    }

    #[test]
    fn blank_and_photo_pages_are_left_alone() {
        let blank = page(255, &[]);
        assert!(clean_for_ocr(40, 20, &blank).is_none());
        let photo = vec![128u8; 40 * 20 * 3];
        assert!(clean_for_ocr(40, 20, &photo).is_none());
    }
}
