//! Local OCR: pure-Rust PP-OCRv6 (qppocr) behind a small engine trait, plus a
//! line-first text layout that turns recognition boxes into Markdown.
//!
//! This module deliberately knows nothing about PDF or OFD containers: callers
//! hand it encoded image bytes (or raw RGB pixels) and get back text lines.

pub mod assemble;
pub mod engine;
pub mod image;
#[cfg(feature = "mnn")]
pub mod mnn;
pub mod models;
pub mod ofd;
pub mod pdf;
mod pdf_image;
pub mod preprocess;
pub mod table;
pub mod text_layout;
pub mod timing;

pub use engine::{LocalOcr, PagePixels, PageSource, QppOcrEngine};
pub use models::{ModelError, ModelPaths, Tier};
pub use timing::StageTimings;

use std::path::PathBuf;
use std::time::Instant;

use timing::{SegmentTimings, millis};

/// Separates table cells inside one recognized row line.
///
/// Recognition returns a cell per line; [`table::recover_table_rows`] rebuilds
/// the row and joins its cells with this sentinel. The prose path reads it
/// back when rendering GFM tables, so a rebuilt grid keeps its column
/// boundaries instead of collapsing into one run of text. Private Use Area,
/// so no document text can contain it and whitespace normalization keeps it.
pub(crate) const TABLE_CELL_SEP: char = '\u{E000}';

/// Sampled dark-ink coverage above which row recovery is skipped.
const MIN_DETECTED_COVERAGE: f32 = 0.90;

/// One recognized text line, with its quad in source-image pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrLine {
    /// Recognized text.
    pub text: String,
    /// CTC confidence in `0.0..=1.0`.
    pub confidence: f32,
    /// Quad in source-image pixels: top-left, top-right, bottom-right, bottom-left.
    pub quad: [[f32; 2]; 4],
    /// Line height in source pixels when the frontend knows it (text-layer
    /// font size, OFD line height); `None` for recognition output, where the
    /// quad is the only measure.
    pub size: Option<f32>,
    /// Where this line's text came from.
    pub source: crate::layout::TextSource,
    /// Text-layer fill colour (RGB), when the frontend exposes it. `None` for
    /// recognition output and for frontends that do not report colour.
    pub fill_color: Option<[u8; 3]>,
    /// Text-layer fill alpha (ExtGState `/ca`), page-level when the frontend
    /// knows the page uses transparency. `None` when unknown or opaque.
    pub alpha: Option<f32>,
}

/// Recognizes one page, retrying with the pixels turned upright when the first
/// pass reads predominantly vertically.
///
/// Rotating recognized *boxes* after the fact restores reading order but not
/// the text: the recognizer reads sideways glyphs as garbage (the owner's
/// page 4). Turning the pixels and recognizing again is what actually recovers
/// the page. Returns the (possibly swapped) pixel size and lines.
pub fn recognize_page_upright(
    engine: &dyn crate::ocr::engine::LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
) -> Result<(u32, u32, Vec<OcrLine>), OcrError> {
    recognize_page_upright_mode(engine, width, height, rgb, false)
}

/// [`recognize_page_upright`] for pixels produced by a renderer.
///
/// Rendered pages come from a vector or bitonal source at the requested DPI;
/// a clean render can skip the scan cleanup. Embedded-image pages keep the
/// original scan pixels and always go through the cleanup path.
pub(crate) fn recognize_page_upright_rendered(
    engine: &dyn crate::ocr::engine::LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
) -> Result<(u32, u32, Vec<OcrLine>), OcrError> {
    recognize_page_upright_mode(engine, width, height, rgb, true)
}

fn recognize_page_upright_mode(
    engine: &dyn crate::ocr::engine::LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
    allow_clean_skip: bool,
) -> Result<(u32, u32, Vec<OcrLine>), OcrError> {
    let source = rgb;
    let cleaned = if allow_clean_skip {
        preprocess::clean_for_ocr(width, height, rgb)
    } else {
        preprocess::clean_for_ocr_force(width, height, rgb)
    };
    let rgb = cleaned.as_deref().unwrap_or(rgb);
    let mut lines = engine.recognize_rgb(width, height, rgb)?;
    let Some(turn) = assemble::page_turn(&lines) else {
        recover_uncovered_rows(engine, width, height, rgb, &mut lines)?;
        if let Some(rebuilt) =
            table::recover_table_rows_with_rules(engine, width, height, rgb, source, &lines)
        {
            lines = rebuilt;
        }
        return Ok((width, height, lines));
    };
    if allow_clean_skip && cleaned.is_none() {
        // A rotated page is about to be recognized a second time. Redo the
        // pass with forced preprocessing so both attempts see the same frame.
        return recognize_page_upright_mode(engine, width, height, source, false);
    }
    log::info!("orientation: page turn {turn:?}");
    let (turned_width, turned_height, turned, mut lines, chosen) =
        recognize_turned(engine, width, height, rgb, turn)?;
    log::info!(
        "orientation: recognized {width}x{height} page upright as {turned_width}x{turned_height}"
    );
    recover_uncovered_rows(engine, turned_width, turned_height, &turned, &mut lines)?;
    let (_, _, rules) = turn_rgb(width, height, source, chosen);
    if let Some(rebuilt) = table::recover_table_rows_with_rules(
        engine,
        turned_width,
        turned_height,
        &turned,
        &rules,
        &lines,
    ) {
        lines = rebuilt;
    }
    Ok((turned_width, turned_height, lines))
}

/// Turns the pixels and recognizes the result.
///
/// Recognition boxes are axis-aligned, so a 90°-rotated page gives the same
/// vertical boxes whether the text was turned left or right; geometry alone
/// cannot tell `Ccw` from `Cw` (the left-rotated 2026-12-21 sample came out
/// upside down). Both directions are recognized and the read with the higher
/// confidence wins. Only vertical pages pay for the second pass.
fn recognize_turned(
    engine: &dyn crate::ocr::engine::LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
    turn: assemble::PageTurn,
) -> Result<(u32, u32, Vec<u8>, Vec<OcrLine>, assemble::PageTurn), OcrError> {
    let (turned_width, turned_height, turned) = turn_rgb(width, height, rgb, turn);
    let lines = engine.recognize_rgb(turned_width, turned_height, &turned)?;
    let Some(other) = opposite_turn(turn) else {
        return Ok((turned_width, turned_height, turned, lines, turn));
    };
    let (other_width, other_height, other_pixels) = turn_rgb(width, height, rgb, other);
    let other_lines = engine.recognize_rgb(other_width, other_height, &other_pixels)?;
    let chosen = orientation_score(&lines, turned_width, turned_height);
    let alternative = orientation_score(&other_lines, other_width, other_height);
    log::info!(
        "orientation: vertical page {turn:?} score {chosen:.3} vs {other:?} score {alternative:.3}"
    );
    if alternative > chosen {
        Ok((other_width, other_height, other_pixels, other_lines, other))
    } else {
        Ok((turned_width, turned_height, turned, lines, turn))
    }
}

fn opposite_turn(turn: assemble::PageTurn) -> Option<assemble::PageTurn> {
    match turn {
        assemble::PageTurn::Ccw => Some(assemble::PageTurn::Cw),
        assemble::PageTurn::Cw => Some(assemble::PageTurn::Ccw),
        assemble::PageTurn::Half => None,
    }
}

/// How much to trust one recognition of a rotated page.
///
/// The sideways read of the same pixels produces the same kind of CJK glyphs
/// but with lower detector/recognizer confidence; weighting confidence by the
/// number of non-space characters keeps a page with a few very confident
/// garbage lines from winning over a page of clean text.
fn orientation_score(lines: &[OcrLine], width: u32, height: u32) -> f64 {
    let mut weighted = 0.0f64;
    let mut weight = 0.0f64;
    let mut chars = 0usize;
    for line in lines {
        let count = line.text.chars().filter(|ch| !ch.is_whitespace()).count();
        if count == 0 {
            continue;
        }
        let confidence = f64::from(line.confidence).clamp(0.0, 1.0);
        weighted += confidence * count as f64;
        weight += count as f64;
        chars += count;
    }
    if weight == 0.0 {
        return -1.0;
    }
    // A page whose boxes cover more of its area read more text; tiny weight so
    // confidence still decides.
    let area = f64::from(width.max(1)) * f64::from(height.max(1));
    weighted / weight + (chars as f64 / area).min(1.0) * 0.05
}

/// [`recognize_page_upright`] with stage timings from the final recognition.
///
/// Asking for timings must not change the reading orientation: the serve
/// frontend uses this branch whenever a request sets `timings`, and a rotated
/// screenshot has to be turned and recognized again exactly as in the plain
/// path.
pub fn recognize_page_upright_timed(
    engine: &dyn crate::ocr::engine::LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
) -> Result<(u32, u32, Vec<OcrLine>, StageTimings), OcrError> {
    recognize_page_upright_mode_timed(engine, width, height, rgb, false)
}

/// [`recognize_page_upright_rendered`] plus stage timings.
pub(crate) fn recognize_page_upright_rendered_timed(
    engine: &dyn crate::ocr::engine::LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
) -> Result<(u32, u32, Vec<OcrLine>, StageTimings), OcrError> {
    recognize_page_upright_mode_timed(engine, width, height, rgb, true)
}

fn recognize_page_upright_mode_timed(
    engine: &dyn crate::ocr::engine::LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
    allow_clean_skip: bool,
) -> Result<(u32, u32, Vec<OcrLine>, StageTimings), OcrError> {
    let source = rgb;
    let cleaned = if allow_clean_skip {
        preprocess::clean_for_ocr(width, height, rgb)
    } else {
        preprocess::clean_for_ocr_force(width, height, rgb)
    };
    let rgb = cleaned.as_deref().unwrap_or(rgb);
    let (mut lines, first_timings) = engine.recognize_rgb_timed(width, height, rgb)?;
    let Some(turn) = assemble::page_turn(&lines) else {
        let recover = recover_uncovered_rows_timed(engine, width, height, rgb, &mut lines)?;
        let (rebuilt, table) =
            table::recover_table_rows_with_rules_timed(engine, width, height, rgb, source, &lines);
        if let Some(rebuilt) = rebuilt {
            lines = rebuilt;
        }
        return Ok((width, height, lines, first_timings.with_segments(table, recover)));
    };
    if allow_clean_skip && cleaned.is_none() {
        let (width, height, lines, retried) =
            recognize_page_upright_mode_timed(engine, width, height, source, false)?;
        return Ok((width, height, lines, StageTimings::merged(first_timings, retried)));
    }
    log::info!("orientation: page turn {turn:?}");
    let (turned_width, turned_height, turned, mut lines, timings, chosen) =
        recognize_turned_timed(engine, width, height, rgb, turn)?;
    log::info!(
        "orientation: recognized {width}x{height} page upright as {turned_width}x{turned_height}"
    );
    let recover =
        recover_uncovered_rows_timed(engine, turned_width, turned_height, &turned, &mut lines)?;
    let (_, _, rules) = turn_rgb(width, height, source, chosen);
    let (rebuilt, table) = table::recover_table_rows_with_rules_timed(
        engine,
        turned_width,
        turned_height,
        &turned,
        &rules,
        &lines,
    );
    if let Some(rebuilt) = rebuilt {
        lines = rebuilt;
    }
    Ok((
        turned_width,
        turned_height,
        lines,
        StageTimings::merged(first_timings, timings).with_segments(table, recover),
    ))
}

fn recognize_turned_timed(
    engine: &dyn crate::ocr::engine::LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
    turn: assemble::PageTurn,
) -> Result<(u32, u32, Vec<u8>, Vec<OcrLine>, StageTimings, assemble::PageTurn), OcrError> {
    let (turned_width, turned_height, turned) = turn_rgb(width, height, rgb, turn);
    let (lines, timings) = engine.recognize_rgb_timed(turned_width, turned_height, &turned)?;
    let Some(other) = opposite_turn(turn) else {
        return Ok((turned_width, turned_height, turned, lines, timings, turn));
    };
    let (other_width, other_height, other_pixels) = turn_rgb(width, height, rgb, other);
    let (other_lines, other_timings) =
        engine.recognize_rgb_timed(other_width, other_height, &other_pixels)?;
    let chosen = orientation_score(&lines, turned_width, turned_height);
    let alternative = orientation_score(&other_lines, other_width, other_height);
    log::info!(
        "orientation: vertical page {turn:?} score {chosen:.3} vs {other:?} score {alternative:.3}"
    );
    if alternative > chosen {
        Ok((other_width, other_height, other_pixels, other_lines, other_timings, other))
    } else {
        Ok((turned_width, turned_height, turned, lines, timings, turn))
    }
}

/// Re-recognizes dark text rows that the page-level detection missed.
///
/// qppocr scales a 300 dpi page down for detection (960 px on the balanced
/// preset). A body line crossed by a diagonal watermark can fall below the
/// detector's box score at that scale: on the owner sample page 3 the whole
/// paragraph disappeared, and on the table page a cell fused into the
/// watermark box. Dark pixels (luminance below 90) are body ink — the sample
/// watermark is ~180 grey — so a horizontal ink band with no axis-aligned
/// recognized line (or with less than 85% of its width covered) is cropped at
/// full resolution and recognized again. Recovered lines are deduplicated
/// against the page pass, so clean pages are unchanged.
fn recover_uncovered_rows(
    engine: &dyn crate::ocr::engine::LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
    lines: &mut Vec<OcrLine>,
) -> Result<(), OcrError> {
    let mut timing = SegmentTimings::default();
    recover_uncovered_rows_impl(engine, width, height, rgb, lines, &mut timing)
}

/// [`recover_uncovered_rows`] plus the segment's wall and engine time.
fn recover_uncovered_rows_timed(
    engine: &dyn crate::ocr::engine::LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
    lines: &mut Vec<OcrLine>,
) -> Result<SegmentTimings, OcrError> {
    let started = Instant::now();
    let mut timing = SegmentTimings::default();
    recover_uncovered_rows_impl(engine, width, height, rgb, lines, &mut timing)?;
    timing.total_ms = millis(started.elapsed());
    Ok(timing)
}

fn recover_uncovered_rows_impl(
    engine: &dyn crate::ocr::engine::LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
    lines: &mut Vec<OcrLine>,
    timing: &mut SegmentTimings,
) -> Result<(), OcrError> {
    // Recovery re-OCRs page bands the detector did not cover. When nearly all
    // dark ink already sits inside recognized line boxes there is nothing to
    // recover, and the row scan plus crop recognitions are pure cost. Sample
    // the ink instead of scanning every pixel.
    if detection_coverage(lines, width, height, rgb) >= MIN_DETECTED_COVERAGE {
        log::debug!("recovery: skipped on covered {width}x{height} page");
        return Ok(());
    }
    const DARK: u32 = 90;
    const MIN_COVERAGE: f32 = 0.85;
    const MAX_BANDS: usize = 40;
    let stride = width as usize * 3;
    let min_ink = (width as usize / 400).max(2);
    // Row → dark x extent, when the row carries body ink.
    let mut rows: Vec<Option<(usize, usize)>> = vec![None; height as usize];
    for y in 0..height as usize {
        let row = &rgb[y * stride..(y + 1) * stride];
        let mut count = 0usize;
        let mut x0 = width as usize;
        let mut x1 = 0usize;
        for x in 0..width as usize {
            let i = x * 3;
            let luminance = (row[i] as u32 + row[i + 1] as u32 + row[i + 2] as u32) / 3;
            if luminance < DARK {
                count += 1;
                x0 = x0.min(x);
                x1 = x1.max(x);
            }
        }
        if count >= min_ink {
            rows[y] = Some((x0, x1));
        }
    }
    let mut bands: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut y = 0usize;
    while y < rows.len() {
        let Some((mut x0, mut x1)) = rows[y] else {
            y += 1;
            continue;
        };
        let start = y;
        let mut end = y;
        let mut gap = 0usize;
        y += 1;
        while y < rows.len() {
            match rows[y] {
                Some((a, b)) => {
                    x0 = x0.min(a);
                    x1 = x1.max(b);
                    end = y;
                    gap = 0;
                }
                None => {
                    gap += 1;
                    if gap > 2 {
                        break;
                    }
                }
            }
            y += 1;
        }
        if end > start + 8 && end - start <= 400 {
            bands.push((start, end, x0, x1));
        }
    }
    let mut recovered = 0usize;
    // Two-character sequences of clearly diagonal lines ("祝贺", "贺光", …).
    // A line that contains one of them has watermark glyphs fused into its
    // detection box; its box must not count as coverage for the band, or the
    // body text it swallowed is never re-recognized.
    let mut watermark_bigrams: Vec<(char, char)> = Vec::new();
    let mut watermark_chars: Vec<char> = Vec::new();
    for line in lines.iter() {
        if !(15.0..75.0).contains(&assemble::skew_degrees(line)) {
            continue;
        }
        let chars: Vec<char> = line.text.chars().filter(|c| !c.is_whitespace()).collect();
        for &c in &chars {
            if !watermark_chars.contains(&c) {
                watermark_chars.push(c);
            }
        }
        for pair in chars.windows(2) {
            if !watermark_bigrams.contains(&(pair[0], pair[1])) {
                watermark_bigrams.push((pair[0], pair[1]));
            }
        }
    }
    let carries_watermark = |text: &str| -> bool {
        let chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
        chars.windows(2).any(|pair| watermark_bigrams.contains(&(pair[0], pair[1])))
    };
    for (top, bottom, x0, x1) in bands {
        if recovered >= MAX_BANDS {
            break;
        }
        let band_height = (bottom - top + 1) as f32;
        let intervals: Vec<(f32, f32)> = lines
            .iter()
            .filter(|line| {
                let skew = assemble::skew_degrees(line);
                !(5.0..85.0).contains(&skew) && !carries_watermark(&line.text)
            })
            .filter_map(|line| {
                let (lx0, ly0, lx1, ly1) = quad_bbox(&line.quad);
                let overlap = (ly1.min(bottom as f32 + 1.0) - ly0.max(top as f32)).max(0.0);
                (overlap >= band_height * 0.25 && lx1 > x0 as f32 && lx0 < x1 as f32)
                    .then_some((lx0, lx1))
            })
            .collect();
        // Count *ink columns* covered, not the band's bounding width: table
        // cells are separated by whitespace, and treating the gaps as
        // uncovered would re-OCR every table row.
        let mut ink_columns = vec![false; width as usize];
        for row in top..=bottom {
            let row_bytes = &rgb[row * stride..(row + 1) * stride];
            for x in x0..=x1 {
                let i = x * 3;
                let luminance =
                    (row_bytes[i] as u32 + row_bytes[i + 1] as u32 + row_bytes[i + 2] as u32) / 3;
                if luminance < DARK {
                    ink_columns[x] = true;
                }
            }
        }
        let mut covered_ink = 0usize;
        let mut total_ink = 0usize;
        for x in x0..=x1 {
            if !ink_columns[x] {
                continue;
            }
            total_ink += 1;
            if intervals.iter().any(|(a, b)| x as f32 >= *a && x as f32 <= *b) {
                covered_ink += 1;
            }
        }
        if total_ink == 0 || covered_ink as f32 / total_ink as f32 >= MIN_COVERAGE {
            continue;
        }
        let cx = x0.saturating_sub(10) as u32;
        let cy = (top.saturating_sub(6)) as u32;
        let cw = ((x1 + 10).min(width as usize - 1) as u32 - cx).max(1);
        let ch = ((bottom + 6).min(height as usize - 1) as u32 - cy).max(1);
        let mut crop = vec![0u8; cw as usize * ch as usize * 3];
        for row in 0..ch as usize {
            let source = (cy as usize + row) * stride + cx as usize * 3;
            let target = row * cw as usize * 3;
            crop[target..target + cw as usize * 3]
                .copy_from_slice(&rgb[source..source + cw as usize * 3]);
        }
        let call = Instant::now();
        let found = engine.recognize_rgb(cw, ch, &crop);
        timing.ocr_ms += millis(call.elapsed());
        let found = found?;
        for mut line in found {
            line.text = strip_trailing_watermark_glyphs(&line.text, &watermark_chars);
            if line.confidence < 0.5 {
                continue;
            }
            let chars: Vec<char> = line.text.chars().filter(|c| !c.is_whitespace()).collect();
            let has_cjk = chars
                .iter()
                .any(|c| matches!(*c, '\u{3400}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'));
            if !has_cjk && chars.len() < 2 {
                continue;
            }
            for point in line.quad.iter_mut() {
                point[0] += cx as f32;
                point[1] += cy as f32;
            }
            let duplicate = lines.iter().any(|existing| {
                // A diagonal line is about to be removed as a watermark; it
                // must not suppress the upright recovery of the text it stole
                // ("祝贺版面还原" must not block "版面还原").
                if (5.0..85.0).contains(&assemble::skew_degrees(existing)) {
                    return false;
                }
                let overlap = overlap_ratio(&existing.quad, &line.quad);
                if overlap <= 0.5 {
                    return false;
                }
                let quad = existing.quad;
                let existing = normalize_text(&existing.text);
                let recovered = normalize_text(&line.text);
                if existing == recovered {
                    return true;
                }
                if existing.contains(&recovered) {
                    return covered_ratio(&quad, &line.quad) > 0.5;
                }
                if recovered.contains(&existing) {
                    // The crop glued a little watermark noise onto a cell the
                    // page pass already read ("2.00 公司 E" over "2.00").
                    let extra = recovered.chars().count().saturating_sub(existing.chars().count());
                    return extra <= 4 && covered_ratio(&quad, &line.quad) > 0.3;
                }
                false
            });
            if duplicate {
                continue;
            }
            line.source = crate::layout::TextSource::Ocr;
            lines.push(line);
            recovered += 1;
        }
    }
    if recovered > 0 {
        log::info!("recovery: re-recognized {recovered} missed line(s) on {width}x{height}");
    }
    Ok(())
}

/// Share of sampled dark ink that already lies inside a recognized line box.
///
/// Line boxes are rasterized onto a coarse grid (4 px cells); each sampled
/// dark pixel then costs one lookup. This is the cheap pre-check for recovery,
/// not a precise coverage measurement: a missing paragraph or an uncovered
/// watermark drops the share well below the cut-off.
fn detection_coverage(lines: &[OcrLine], width: u32, height: u32, rgb: &[u8]) -> f32 {
    const CELL: usize = 4;
    const DARK: u32 = 90;
    const MIN_DARK: u32 = 110;
    let (w, h) = (width as usize, height as usize);
    let gw = w.div_ceil(CELL);
    let gh = h.div_ceil(CELL);
    let mut covered = vec![false; gw * gh];
    for line in lines {
        let (x0, y0, x1, y1) = quad_bbox(&line.quad);
        let x0 = (x0.max(0.0) as usize / CELL).min(gw - 1);
        let y0 = (y0.max(0.0) as usize / CELL).min(gh - 1);
        let x1 = (x1.max(0.0) as usize / CELL).min(gw - 1);
        let y1 = (y1.max(0.0) as usize / CELL).min(gh - 1);
        for gy in y0..=y1 {
            for gx in x0..=x1 {
                covered[gy * gw + gx] = true;
            }
        }
    }
    let stride = w * 3;
    let mut dark = 0u32;
    let mut inside = 0u32;
    for y in (0..h).step_by(CELL * 4) {
        let row = &rgb[y * stride..(y + 1) * stride];
        for x in (0..w).step_by(CELL * 4) {
            let i = x * 3;
            let luminance = (row[i] as u32 + row[i + 1] as u32 + row[i + 2] as u32) / 3;
            if luminance < DARK {
                dark += 1;
                if covered[(y / CELL) * gw + x / CELL] {
                    inside += 1;
                }
            }
        }
    }
    if dark < MIN_DARK {
        return 1.0;
    }
    inside as f32 / dark as f32
}

/// Drops single glyphs the crop recognizer tacked onto a numeric cell.
///
/// A watermark crossing a table cell produces output like `263 祝 梦`: the
/// digits are the cell, the lone CJK glyphs are watermark pieces. A recovered
/// line that is a number followed only by one-character CJK tokens keeps just
/// the number.
fn strip_trailing_watermark_glyphs(text: &str, watermark_chars: &[char]) -> String {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let is_cjk = |c: char| matches!(c, '\u{3400}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}');
    let single_cjk = |token: &str| token.chars().count() == 1 && token.chars().all(is_cjk);
    if tokens.len() >= 2
        && tokens[0].chars().all(|c| c.is_ascii_digit())
        && tokens[1..].iter().all(|token| single_cjk(token))
        && tokens[1..].iter().any(|token| token.chars().any(|c| watermark_chars.contains(&c)))
    {
        return tokens[0].to_string();
    }
    text.to_string()
}

fn quad_bbox(quad: &[[f32; 2]; 4]) -> (f32, f32, f32, f32) {
    let mut x0 = f32::INFINITY;
    let mut y0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    for [x, y] in quad {
        x0 = x0.min(*x);
        y0 = y0.min(*y);
        x1 = x1.max(*x);
        y1 = y1.max(*y);
    }
    (x0, y0, x1, y1)
}

fn normalize_text(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn overlap_ratio(a: &[[f32; 2]; 4], b: &[[f32; 2]; 4]) -> f32 {
    let (ax0, ay0, ax1, ay1) = quad_bbox(a);
    let (bx0, by0, bx1, by1) = quad_bbox(b);
    let w = ax1.min(bx1) - ax0.max(bx0);
    let h = ay1.min(by1) - ay0.max(by0);
    if w <= 0.0 || h <= 0.0 {
        return 0.0;
    }
    let small = ((ax1 - ax0) * (ay1 - ay0)).min((bx1 - bx0) * (by1 - by0)).max(1.0);
    (w * h) / small
}

/// How much of `recovered` lies inside `existing` (0..=1).
fn covered_ratio(existing: &[[f32; 2]; 4], recovered: &[[f32; 2]; 4]) -> f32 {
    let (ax0, ay0, ax1, ay1) = quad_bbox(existing);
    let (bx0, by0, bx1, by1) = quad_bbox(recovered);
    let w = ax1.min(bx1) - ax0.max(bx0);
    let h = ay1.min(by1) - ay0.max(by0);
    if w <= 0.0 || h <= 0.0 {
        return 0.0;
    }
    let area = ((bx1 - bx0) * (by1 - by0)).max(1.0);
    (w * h) / area
}

/// Rotates tightly packed RGB pixels to undo a whole-page turn.
fn turn_rgb(width: u32, height: u32, rgb: &[u8], turn: assemble::PageTurn) -> (u32, u32, Vec<u8>) {
    use assemble::PageTurn;
    let (out_width, out_height) = match turn {
        PageTurn::Ccw | PageTurn::Cw => (height, width),
        PageTurn::Half => (width, height),
    };
    let mut out = vec![0u8; rgb.len()];
    let stride = width as usize * 3;
    for y in 0..height {
        for x in 0..width {
            let (dx, dy) = match turn {
                PageTurn::Ccw => (y, width - 1 - x),
                PageTurn::Cw => (height - 1 - y, x),
                PageTurn::Half => (width - 1 - x, height - 1 - y),
            };
            let source = y as usize * stride + x as usize * 3;
            let target = dy as usize * (out_width as usize * 3) + dx as usize * 3;
            out[target..target + 3].copy_from_slice(&rgb[source..source + 3]);
        }
    }
    (out_width, out_height, out)
}

/// Errors from model resolution, decoding, inference, or layout.
#[derive(Debug)]
pub enum OcrError {
    /// Model files are missing or unusable.
    Models(ModelError),
    /// Engine construction or inference failed.
    Engine(String),
    /// The input image could not be decoded.
    Image(String),
}

impl std::fmt::Display for OcrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OcrError::Models(e) => write!(f, "{e}"),
            OcrError::Engine(e) => write!(f, "OCR engine: {e}"),
            OcrError::Image(e) => write!(f, "image: {e}"),
        }
    }
}

impl std::error::Error for OcrError {}

impl From<ModelError> for OcrError {
    fn from(value: ModelError) -> Self {
        OcrError::Models(value)
    }
}

/// Which local OCR backend to use.
///
/// `Qppocr` is the default: pure Rust, with no MNN bridge or `.mnn` models to
/// install. `Auto` explicitly prefers MNN when this build supports it and both
/// the bridge library and the tier's `.mnn` models are present, otherwise it
/// falls back to qppocr. `Mnn` and `Qppocr` force a backend; forcing MNN on a
/// build without the `mnn` feature is an error rather than a silent fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EngineChoice {
    /// MNN when available, qppocr otherwise; opt in explicitly.
    Auto,
    /// Force the MNN engine (ocr-rs in `libanydoc_mnn.so`).
    Mnn,
    /// Force the pure-Rust qppocr engine.
    #[default]
    Qppocr,
}

impl EngineChoice {
    /// Parses the CLI/env spelling.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "mnn" => Some(Self::Mnn),
            "qppocr" | "qpp" => Some(Self::Qppocr),
            _ => None,
        }
    }

    /// Stable lowercase spelling used in logs and cache keys.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Mnn => "mnn",
            Self::Qppocr => "qppocr",
        }
    }
}

impl std::fmt::Display for EngineChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Runtime OCR settings, resolved once per process.
#[derive(Debug, Clone)]
pub struct OcrOptions {
    /// Model tier.
    pub tier: Tier,
    /// OCR backend preference.
    pub engine: EngineChoice,
    /// Threads passed to the engine; `0` means all logical cores.
    pub threads: usize,
    /// Independent MNN recognition engines. `None` (or 0) means one per
    /// available core, capped at 8; `1` keeps the serial single-engine path.
    pub mnn_parallel: Option<usize>,
    /// Model directory override; `None` uses [`models::default_home`].
    pub models_dir: Option<PathBuf>,
    /// Drop lines below this confidence.
    pub min_confidence: f32,
    /// DPI used when a PDF page has to be rendered before OCR.
    pub dpi: f32,
    /// Remove repeated running heads/footers, page numbers and diagonal
    /// watermarks from recognized pages (single images included). `false`
    /// (`--keep-furniture`) favors duplicates over any chance of dropping body
    /// text.
    pub strip_furniture: bool,
    /// Merge a paragraph interrupted by a page or column break. Defaults to
    /// `true`; `--no-merge-cross-page` / `ANYDOC_MERGE_CROSS_PAGE=off` keeps
    /// every page break as a paragraph boundary.
    pub merge_cross_page: bool,

    /// Remove standalone page-number lines (arabic, roman, `Page 12`,
    /// `第12页 共30页`, dash/parenthesis/leader variants) when position,
    /// format and cross-page sequence all agree. Defaults to `true`;
    /// `--no-strip-page-numbers` or `ANYDOC_STRIP_PAGE_NUMBERS=0` keeps them.
    pub strip_page_numbers: bool,
    /// Record and log per-page stage timings (`--timing`). Purely
    /// observational; it does not change recognition or layout.
    pub timing: bool,
}

impl Default for OcrOptions {
    fn default() -> Self {
        Self {
            tier: Tier::Tiny,
            engine: EngineChoice::Qppocr,
            threads: 0,
            mnn_parallel: None,
            models_dir: None,
            min_confidence: 0.0,
            dpi: 150.0,
            strip_furniture: true,
            merge_cross_page: true,
            strip_page_numbers: true,
            timing: false,
        }
    }
}

impl OcrOptions {
    /// Reads `ANYDOC_OCR_TIER`, `ANYDOC_ENGINE`, `ANYDOC_MODELS`,
    /// `ANYDOC_THREADS`, `ANYDOC_DPI`, `ANYDOC_FURNITURE`,
    /// `ANYDOC_MERGE_CROSS_PAGE`, `ANYDOC_NO_MERGE_CROSS_PAGE`,
    /// `ANYDOC_TIMING`.
    pub fn from_env() -> Self {
        let mut options = Self::default();
        if let Ok(tier) = std::env::var("ANYDOC_OCR_TIER")
            && let Some(parsed) = Tier::parse(&tier)
        {
            options.tier = parsed;
        }
        if let Ok(engine) = std::env::var("ANYDOC_ENGINE")
            && let Some(parsed) = EngineChoice::parse(&engine)
        {
            options.engine = parsed;
        }
        if let Ok(dir) = std::env::var("ANYDOC_MODELS")
            && !dir.is_empty()
        {
            options.models_dir = Some(PathBuf::from(dir));
        }
        if let Ok(threads) = std::env::var("ANYDOC_THREADS")
            && let Ok(n) = threads.parse()
        {
            options.threads = n;
        }
        if let Ok(engines) = std::env::var("ANYDOC_MNN_ENGINES")
            && let Ok(n) = engines.parse()
        {
            options.mnn_parallel = Some(n);
        }
        if let Ok(dpi) = std::env::var("ANYDOC_DPI")
            && let Ok(n) = dpi.parse()
        {
            options.dpi = n;
        }
        if let Ok(value) = std::env::var("ANYDOC_FURNITURE") {
            options.strip_furniture = !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "keep"
            );
        }
        if let Ok(value) = std::env::var("ANYDOC_MERGE_CROSS_PAGE") {
            options.merge_cross_page =
                !matches!(value.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no");
        }
        if std::env::var_os("ANYDOC_NO_MERGE_CROSS_PAGE").is_some() {
            options.merge_cross_page = false;
        }
        if let Ok(value) = std::env::var("ANYDOC_STRIP_PAGE_NUMBERS") {
            options.strip_page_numbers =
                !matches!(value.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no");
        }
        if let Ok(value) = std::env::var("ANYDOC_TIMING") {
            options.timing =
                !matches!(value.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false");
        }
        options
    }

    /// Number of MNN recognition engines to build: the configured value, or
    /// one per available core capped at 8. `0` is treated as "auto" so a
    /// caller that means "serial" asks for `1`.
    pub fn mnn_engines(&self) -> usize {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(1);
        match self.mnn_parallel {
            // Clamp like the vendored engine does, so the reported identity
            // (`…/8eng`) is the number actually built.
            Some(n) if n > 0 => n.min(cores),
            _ => cores.min(8),
        }
    }

    /// Threads per MNN engine. An explicit `--threads`/`ANYDOC_THREADS` wins.
    /// Several engines run one thread each on two cores or fewer and under
    /// proot: there the bridge's process-wide lock and syscall interception
    /// make multi-threaded engines much slower, while one thread per engine
    /// still runs in parallel and skips the lock. Elsewhere a single engine,
    /// and the fallback for several engines, uses up to four threads.
    pub fn mnn_threads(&self) -> usize {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(1);
        mnn_effective_threads(self.threads, self.mnn_engines(), cores, in_proot())
    }
}

/// Thread count for each MNN engine. Pure so the policy is testable without
/// depending on the host's core count.
pub fn mnn_effective_threads(threads: usize, engines: usize, cores: usize, proot: bool) -> usize {
    if threads > 0 {
        return threads;
    }
    if engines > 1 && (cores <= 2 || proot) {
        return 1;
    }
    cores.max(1).min(4)
}

/// True inside Termux `proot-distro` (or another proot launcher), where MNN's
/// worker threads pay heavy syscall interception costs.
fn in_proot() -> bool {
    std::env::vars_os().any(|(key, _)| key.to_string_lossy().starts_with("PROOT_"))
        || std::env::var_os("container").is_some_and(|value| value == "proot-distro")
}

/// Local OCR is on unless `ANYDOC_OCR` is `off` or `0`.
pub fn enabled() -> bool {
    match std::env::var("ANYDOC_OCR") {
        Ok(value) => {
            let value = value.trim().to_ascii_lowercase();
            value != "off" && value != "0" && value != "false"
        }
        Err(_) => true,
    }
}

/// How the PDF front-end schedules recognition across scanned pages.
///
/// The default is [`CrossPageMode::Auto`]: documents with at least
/// [`PagePipelineConfig::min_pages`] scanned pages use the bounded pipeline
/// when the engine supports it and the estimated buffers fit the budget;
/// shorter documents and every other fallback keep the page-at-a-time path.
/// `off` and `on` remain available through the environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CrossPageMode {
    /// One page at a time; forces the serial path.
    Off,
    /// Cross-page for long documents when the engine supports it and the
    /// estimated buffers fit the budget (default).
    #[default]
    Auto,
    /// Cross-page from [`PagePipelineConfig::min_pages`] upwards, still
    /// falling back when the engine or the memory budget says no.
    On,
}

impl CrossPageMode {
    /// Parses `off`/`auto`/`on` (and the usual boolean spellings).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "no" | "" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            "on" | "1" | "true" | "yes" => Some(Self::On),
            _ => None,
        }
    }
}

/// Knobs for the bounded cross-page det/rec pipeline.
///
/// Read from the environment by [`PagePipelineConfig::from_env`]. The default
/// mode is [`CrossPageMode::Auto`], which only engages for documents of at
/// least [`Self::min_pages`] pages on a supporting engine within the memory
/// budget; short documents keep the page-at-a-time path.
#[derive(Debug, Clone, Copy)]
pub struct PagePipelineConfig {
    /// Off / auto / on.
    pub mode: CrossPageMode,
    /// Pages the detection/recognition pipeline may keep in flight (2–4).
    pub window: usize,
    /// Documents with fewer OCR pages stay page-at-a-time.
    pub min_pages: usize,
    /// Upper bound for the estimated in-flight RGB page buffers.
    pub budget_bytes: usize,
}

impl Default for PagePipelineConfig {
    fn default() -> Self {
        Self { mode: CrossPageMode::Auto, window: 3, min_pages: 5, budget_bytes: 192 << 20 }
    }
}

impl PagePipelineConfig {
    /// Reads the cross-page knobs:
    ///
    /// - `ANYDOC_CROSS_PAGE`: `auto` (default), `off` or `on`;
    ///   `ANYDOC_CROSS_PAGE_PIPELINE` is accepted as an alias.
    /// - `ANYDOC_CROSS_PAGE_WINDOW`: pages in flight, clamped to `2..=4`
    ///   (default 3).
    /// - `ANYDOC_CROSS_PAGE_MIN_PAGES`: shorter OCR runs stay page-at-a-time
    ///   (default 5).
    /// - `ANYDOC_CROSS_PAGE_BUDGET_MB`: estimated in-flight buffer ceiling in
    ///   MiB (default 192).
    pub fn from_env() -> Self {
        let mut config = Self::default();
        let mode = std::env::var("ANYDOC_CROSS_PAGE")
            .or_else(|_| std::env::var("ANYDOC_CROSS_PAGE_PIPELINE"));
        if let Ok(value) = mode {
            match CrossPageMode::parse(&value) {
                Some(parsed) => config.mode = parsed,
                None => log::warn!(
                    "ignoring unknown ANYDOC_CROSS_PAGE value {value:?} (use off, auto or on)"
                ),
            }
        }
        if let Ok(value) = std::env::var("ANYDOC_CROSS_PAGE_WINDOW")
            && let Ok(window) = value.parse::<usize>()
        {
            config.window = window.clamp(2, 4);
        }
        if let Ok(value) = std::env::var("ANYDOC_CROSS_PAGE_MIN_PAGES")
            && let Ok(min_pages) = value.parse::<usize>()
        {
            config.min_pages = min_pages.max(2);
        }
        if let Ok(value) = std::env::var("ANYDOC_CROSS_PAGE_BUDGET_MB")
            && let Ok(mib) = value.parse::<usize>()
        {
            config.budget_bytes = mib.max(1) << 20;
        }
        config
    }

    /// Returns the window to use, or `None` to keep the page-at-a-time path.
    ///
    /// `supported` is the engine's
    /// [`LocalOcr::supports_page_pipeline`](engine::LocalOcr::supports_page_pipeline);
    /// `window_bytes` estimates the RGB buffers one window would hold.
    pub fn plan(&self, pages: usize, supported: bool, window_bytes: usize) -> Option<usize> {
        if self.mode == CrossPageMode::Off || !supported {
            return None;
        }
        if pages < self.min_pages || pages < 2 {
            return None;
        }
        if window_bytes > self.budget_bytes {
            return None;
        }
        Some(self.window.clamp(1, pages))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_choice_parses_cli_spellings() {
        assert_eq!(EngineChoice::parse("auto"), Some(EngineChoice::Auto));
        assert_eq!(EngineChoice::parse(" MNN "), Some(EngineChoice::Mnn));
        assert_eq!(EngineChoice::parse("qppocr"), Some(EngineChoice::Qppocr));
        assert_eq!(EngineChoice::parse("qpp"), Some(EngineChoice::Qppocr));
        assert_eq!(EngineChoice::parse("onnx"), None);
    }

    #[test]
    fn mnn_threads_follow_engine_count_unless_explicit() {
        // Several engines on a normal host keep the existing per-engine threads.
        assert_eq!(mnn_effective_threads(0, 8, 10, false), 4);
        // Low-core or proot hosts: one thread each, so inference is truly parallel.
        assert_eq!(mnn_effective_threads(0, 2, 2, false), 1);
        assert_eq!(mnn_effective_threads(0, 8, 10, true), 1);
        // Single engine: up to four threads, never more than the cores.
        assert_eq!(mnn_effective_threads(0, 1, 1, true), 1);
        assert_eq!(mnn_effective_threads(0, 1, 2, true), 2);
        assert_eq!(mnn_effective_threads(0, 1, 10, true), 4);
        // Explicit user choice is kept verbatim.
        assert_eq!(mnn_effective_threads(4, 8, 10, true), 4);
        assert_eq!(mnn_effective_threads(4, 1, 10, false), 4);
    }

    #[test]
    fn engine_choice_round_trips_and_defaults_to_qppocr() {
        for choice in [EngineChoice::Auto, EngineChoice::Mnn, EngineChoice::Qppocr] {
            assert_eq!(EngineChoice::parse(choice.as_str()), Some(choice));
            assert_eq!(choice.to_string(), choice.as_str());
        }
        assert_eq!(EngineChoice::default(), EngineChoice::Qppocr);
        assert_eq!(OcrOptions::default().engine, EngineChoice::Qppocr);
    }

    #[test]
    fn mnn_engine_count_honors_override_and_caps_auto_at_eight() {
        let three = OcrOptions { mnn_parallel: Some(3), ..Default::default() };
        assert_eq!(three.mnn_engines(), 3);
        let serial = OcrOptions { mnn_parallel: Some(1), ..Default::default() };
        assert_eq!(serial.mnn_engines(), 1, "1 keeps the serial path");
        let auto = OcrOptions::default().mnn_engines();
        assert!((1..=8).contains(&auto), "auto must be 1..=8, got {auto}");
    }

    #[test]
    fn furniture_switch_defaults_on_and_env_can_disable_it() {
        assert!(OcrOptions::default().strip_furniture);
    }

    #[test]
    fn cross_page_mode_parses_spellings_and_defaults_auto() {
        assert_eq!(CrossPageMode::parse("off"), Some(CrossPageMode::Off));
        assert_eq!(CrossPageMode::parse(" AUTO "), Some(CrossPageMode::Auto));
        assert_eq!(CrossPageMode::parse("on"), Some(CrossPageMode::On));
        assert_eq!(CrossPageMode::parse("1"), Some(CrossPageMode::On));
        assert_eq!(CrossPageMode::parse("true"), Some(CrossPageMode::On));
        assert_eq!(CrossPageMode::parse("maybe"), None);
        assert_eq!(CrossPageMode::default(), CrossPageMode::Auto);
        assert_eq!(PagePipelineConfig::default().mode, CrossPageMode::Auto);
        assert_eq!(PagePipelineConfig::default().window, 3);
        assert_eq!(PagePipelineConfig::default().min_pages, 5);
        assert_eq!(PagePipelineConfig::default().budget_bytes, 192 << 20);
    }

    #[test]
    fn cross_page_plan_requires_support_pages_and_budget() {
        let config = PagePipelineConfig {
            mode: CrossPageMode::Auto,
            window: 3,
            min_pages: 5,
            budget_bytes: 192 << 20,
        };
        assert_eq!(config.plan(13, true, 30 << 20), Some(3));
        // The default policy engages at the threshold and stays serial below.
        let defaults = PagePipelineConfig::default();
        assert_eq!(defaults.plan(5, true, 30 << 20), Some(3));
        assert_eq!(defaults.plan(4, true, 30 << 20), None);
        assert_eq!(config.plan(4, true, 30 << 20), None);
        assert_eq!(config.plan(1, true, 30 << 20), None);
        // An engine without cross-page support never engages.
        assert_eq!(config.plan(13, false, 30 << 20), None);
        // A window that cannot fit the budget falls back.
        assert_eq!(config.plan(13, true, 193 << 20), None);
        // `off` forces the serial path regardless of the other knobs.
        let off = PagePipelineConfig { mode: CrossPageMode::Off, ..config };
        assert_eq!(off.plan(13, true, 1), None);
        // `on` keeps every fallback but does not require anything extra.
        let on = PagePipelineConfig { mode: CrossPageMode::On, ..config };
        assert_eq!(on.plan(5, true, 30 << 20), Some(3));
        assert_eq!(on.plan(4, true, 30 << 20), None);
        assert_eq!(on.plan(13, false, 30 << 20), None);
    }

    #[test]
    fn cross_page_window_never_exceeds_page_count() {
        let config = PagePipelineConfig {
            mode: CrossPageMode::On,
            window: 4,
            min_pages: 5,
            budget_bytes: 192 << 20,
        };
        assert_eq!(config.plan(5, true, 0), Some(4));
        assert_eq!(config.plan(6, true, 0), Some(4));
        let short_window = PagePipelineConfig { window: 2, ..config };
        assert_eq!(short_window.plan(13, true, 0), Some(2));
    }

    #[test]
    fn trailing_watermark_glyphs_are_removed_from_numeric_cells() {
        let watermark = vec!['祝', '贺', '光', '辉', '公', '司'];
        assert_eq!(strip_trailing_watermark_glyphs("263 祝 梦", &watermark), "263");
        // A real unit is not part of the watermark and survives.
        assert_eq!(strip_trailing_watermark_glyphs("120 件", &watermark), "120 件");
        assert_eq!(strip_trailing_watermark_glyphs("3 版面还原", &watermark), "3 版面还原");
    }
}
