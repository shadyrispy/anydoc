//! Table grid recovery for recognized pages.
//!
//! Recognition returns one line per cell, and the prose frontend has no row
//! band model: without geometry a table either becomes one paragraph per cell
//! or loses cells the detector missed. The grid is visible in the pixels, so
//! detect the ruling lines, rebuild the cell matrix, re-recognize weak or
//! empty cells from their crops, and emit one line per table row.
//!
//! Only pages with a real grid (at least 2×2 cells bounded by long dark
//! horizontal and vertical runs) are touched; prose pages have no such runs.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use crate::ocr::OcrLine;
use crate::ocr::engine::LocalOcr;
use crate::ocr::timing::{SegmentTimings, millis};

/// A horizontal ruling line must cover this share of the page width.
const MIN_HORIZONTAL: f32 = 0.25;
/// A vertical ruling line must cover this share of the page height.
const MIN_VERTICAL: f32 = 0.12;
/// Ignore cell crops smaller than this (pixels).
const MIN_CELL: u32 = 16;
/// A recognized line may overhang its cell's ruling by at most this many
/// pixels and still belong to that cell. Recognition boxes pad a few pixels
/// past the glyph; a line that only grazes a rule stays put. A line that
/// genuinely crosses into a neighbour (the fused label+content read that the
/// 0.2.14 grid rebuild produced) overshoots by far more and is rejected for
/// both cells, so neither keeps a copy of the shared glyphs.
const CELL_EDGE_TOL: f32 = 3.0;
/// A fused two-cell split may only drop this many characters from the
/// recognized line. The neighbour's share is a short cell label (1–2 chars:
/// 序号/项目/名称/内容/数量/单位…); dropping 3+ means the line more likely
/// wraps inside one merged cell than sits across two cells, so keep it whole.
const SPLIT_MAX_DROPPED: usize = 2;
/// Re-recognize a cell when its recognized lines are weaker than this.
const TRUST_CONFIDENCE: f32 = 0.85;
/// Never issue more than this many cell crops on one page.
const MAX_CELL_CROPS: usize = 48;
/// No tested threshold preserved byte-identical output, so the skip ships off.
const DEFAULT_CELL_INSET_SKIP_CONF: Option<f32> = None;
/// Overrides [`DEFAULT_CELL_INSET_SKIP_CONF`]; `off` also restores two insets.
const CELL_INSET_SKIP_ENV: &str = "ANYDOC_TABLE_CELL_INSET_CONF";

fn cell_inset_skip_conf() -> Option<f32> {
    let raw = std::env::var(CELL_INSET_SKIP_ENV).ok();
    let parsed = parse_cell_inset_skip_conf(raw.as_deref());
    if let Some(raw) = raw.as_deref()
        && parsed.is_none()
        && !matches!(raw.trim().to_ascii_lowercase().as_str(), "off" | "false" | "no" | "0")
    {
        log::warn!("table: ignoring invalid {CELL_INSET_SKIP_ENV}={raw:?}");
    }
    parsed
}

/// Parses the second-inset skip threshold: `off`/`0` disables the skip,
/// a number in `0..=1` sets the confidence floor, and empty/invalid values
/// keep the built-in default.
fn parse_cell_inset_skip_conf(value: Option<&str>) -> Option<f32> {
    let Some(raw) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return DEFAULT_CELL_INSET_SKIP_CONF;
    };
    match raw.to_ascii_lowercase().as_str() {
        "off" | "false" | "no" | "0" => None,
        _ => raw
            .parse::<f32>()
            .ok()
            .filter(|confidence| (0.0..=1.0).contains(confidence))
            .or(DEFAULT_CELL_INSET_SKIP_CONF),
    }
}

fn skip_second_inset(
    index: usize,
    found_text: bool,
    confidence: f32,
    skip_conf: Option<f32>,
) -> bool {
    index == 0 && found_text && skip_conf.is_some_and(|minimum| confidence >= minimum)
}

/// `ANYDOC_TABLE_CELL_PARALLEL=N` fans a page's cell crops out over `N`
/// worker threads. Unset/`0` keeps the serial path (default). It is only used
/// when the second-inset skip is off: the skip makes a cell's second crop
/// depend on its first read, which a deterministic pre-built job table cannot
/// know without serializing that decision.
const TABLE_CELL_PARALLEL_ENV: &str = "ANYDOC_TABLE_CELL_PARALLEL";
/// `ANYDOC_TABLE_CELL_PARALLEL_VERIFY=1` re-runs a parallel batch serially and
/// compares the reads, falling back to serial on any drift. Off by default.
const TABLE_CELL_PARALLEL_VERIFY_ENV: &str = "ANYDOC_TABLE_CELL_PARALLEL_VERIFY";

fn table_cell_parallelism() -> usize {
    let raw = std::env::var(TABLE_CELL_PARALLEL_ENV).ok();
    let parsed = parse_table_cell_parallel(raw.as_deref());
    if let Some(raw) = raw.as_deref()
        && parsed == 0
        && !matches!(raw.trim().to_ascii_lowercase().as_str(), "" | "0" | "off" | "false" | "no")
    {
        log::warn!("table: ignoring invalid {TABLE_CELL_PARALLEL_ENV}={raw:?}");
    }
    parsed
}

/// `0`/unset/`off` disables the parallel cell loop; a positive integer is the
/// worker count.
fn parse_table_cell_parallel(value: Option<&str>) -> usize {
    let Some(raw) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return 0;
    };
    if matches!(raw.to_ascii_lowercase().as_str(), "off" | "false" | "no") {
        return 0;
    }
    raw.parse::<usize>().unwrap_or(0)
}

fn table_cell_parallel_verify() -> bool {
    std::env::var(TABLE_CELL_PARALLEL_VERIFY_ENV).ok().is_some_and(|raw| {
        matches!(raw.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
    })
}

/// `ANYDOC_CELL_TIMING_SAMPLE=N` logs det/rec splits for the first `N` cell
/// recognition calls in the process. Off by default; it only changes logging.
fn cell_timing_sample_budget() -> usize {
    static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        std::env::var("ANYDOC_CELL_TIMING_SAMPLE")
            .ok()
            .and_then(|raw| raw.trim().parse::<usize>().ok())
            .filter(|count| *count > 0)
            .unwrap_or(0)
    })
}

/// Consumes one sample slot; true while the process-wide budget lasts.
fn take_cell_timing_sample() -> bool {
    let budget = cell_timing_sample_budget();
    if budget == 0 {
        return false;
    }
    static LEFT: std::sync::OnceLock<std::sync::atomic::AtomicUsize> = std::sync::OnceLock::new();
    let left = LEFT.get_or_init(|| std::sync::atomic::AtomicUsize::new(budget));
    loop {
        let current = left.load(std::sync::atomic::Ordering::Relaxed);
        if current == 0 {
            return false;
        }
        if left
            .compare_exchange_weak(
                current,
                current - 1,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
        {
            return true;
        }
    }
}

/// Ruling-line positions of a detected table: vertical lines (xs) and
/// horizontal lines (ys), both ascending in top-left pixel coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grid {
    /// Vertical ruling positions (x), ascending.
    pub xs: Vec<u32>,
    /// Horizontal ruling positions (y), ascending.
    pub ys: Vec<u32>,
}

impl Grid {
    fn contains(&self, x: f32, y: f32) -> bool {
        let (x0, x1) = (self.xs[0] as f32, *self.xs.last().unwrap() as f32);
        let (y0, y1) = (self.ys[0] as f32, *self.ys.last().unwrap() as f32);
        x >= x0 && x <= x1 && y >= y0 && y <= y1
    }
}

fn luma(rgb: &[u8], width: usize, x: usize, y: usize) -> u8 {
    let i = (y * width + x) * 3;
    ((rgb[i] as u32 * 299 + rgb[i + 1] as u32 * 587 + rgb[i + 2] as u32 * 114) / 1000) as u8
}

/// Luminance below which a pixel can belong to a ruling line.
///
/// Higher than the OCR ink threshold: a one-pixel rule that lands between
/// render pixels antialiases to ~142–210 even though it is a solid black line
/// in the PDF. At 150 dpi the left-rotated sample's right border sits at 142
/// and the binarizer (ink < 140) erased it, so the 4-column table came back
/// as 3 columns. Text stays a short run at this threshold, so the long-run
/// requirement still keeps glyphs out of the grid.
const RULE_INK: u8 = 210;

fn dark(rgb: &[u8], width: usize, x: usize, y: usize) -> bool {
    luma(rgb, width, x, y) < RULE_INK
}

/// A ruling-line candidate: its fixed coordinate and the run it covers.
#[derive(Debug, Clone, Copy)]
struct Segment {
    pos: u32,
    start: u32,
    end: u32,
}

impl Segment {
    fn length(&self) -> u32 {
        self.end.saturating_sub(self.start)
    }
}

/// Longest continuous dark run in one row.
fn row_segment(rgb: &[u8], width: usize, y: usize) -> Option<Segment> {
    let (mut best, mut run, mut start) = (0u32, 0u32, 0usize);
    for x in 0..=width {
        let ink = x < width && dark(rgb, width, x, y);
        if ink {
            if run == 0 {
                start = x;
            }
            run += 1;
            best = best.max(run);
        } else {
            run = 0;
        }
    }
    if best == 0 {
        return None;
    }
    // Re-scan for the winning run's extent (cheap relative to the scan).
    let mut run = 0u32;
    let mut begin = 0u32;
    let mut best_start = 0u32;
    for x in 0..=width {
        let ink = x < width && dark(rgb, width, x, y);
        if ink {
            if run == 0 {
                begin = x as u32;
            }
            run += 1;
            if run == best {
                best_start = begin;
            }
        } else {
            run = 0;
        }
    }
    Some(Segment { pos: y as u32, start: best_start, end: best_start + best })
}

/// Longest continuous dark run in one column.
fn column_segment(rgb: &[u8], width: usize, height: usize, x: usize) -> Option<Segment> {
    let (mut best, mut run) = (0u32, 0u32);
    for y in 0..height {
        if dark(rgb, width, x, y) {
            run += 1;
            best = best.max(run);
        } else {
            run = 0;
        }
    }
    if best == 0 {
        return None;
    }
    let mut run = 0u32;
    let mut begin = 0u32;
    let mut best_start = 0u32;
    for y in 0..=height {
        let ink = y < height && dark(rgb, width, x, y);
        if ink {
            if run == 0 {
                begin = y as u32;
            }
            run += 1;
            if run == best {
                best_start = begin;
            }
        } else {
            run = 0;
        }
    }
    Some(Segment { pos: x as u32, start: best_start, end: best_start + best })
}

/// Collapses candidates that sit within `gap` pixels, merging their extents.
fn cluster_segments(mut segments: Vec<Segment>, gap: u32) -> Vec<Segment> {
    segments.sort_unstable_by_key(|segment| segment.pos);
    let mut out: Vec<Segment> = Vec::new();
    let mut group: Vec<Segment> = Vec::new();
    for segment in segments {
        if group.last().is_some_and(|last| segment.pos.saturating_sub(last.pos) > gap) {
            out.push(merge_group(&group));
            group.clear();
        }
        group.push(segment);
    }
    if !group.is_empty() {
        out.push(merge_group(&group));
    }
    out
}

fn merge_group(group: &[Segment]) -> Segment {
    let pos = group.iter().map(|s| s.pos as u64).sum::<u64>() / group.len() as u64;
    Segment {
        pos: pos as u32,
        start: group.iter().map(|s| s.start).min().unwrap_or(0),
        end: group.iter().map(|s| s.end).max().unwrap_or(0),
    }
}

/// Detects a rectangular ruling grid, or `None` for a page without one.
pub fn detect_grid(rgb: &[u8], width: u32, height: u32) -> Option<Grid> {
    let (w, h) = (width as usize, height as usize);
    if w < 32 || h < 32 || rgb.len() < w * h * 3 {
        return None;
    }
    let min_h = (w as f32 * MIN_HORIZONTAL) as u32;
    let min_v = (h as f32 * MIN_VERTICAL) as u32;
    let ys: Vec<Segment> = (0..h)
        .filter_map(|y| {
            let segment = row_segment(rgb, w, y)?;
            (segment.length() >= min_h).then_some(segment)
        })
        .collect();
    let xs: Vec<Segment> = (0..w)
        .filter_map(|x| {
            let segment = column_segment(rgb, w, h, x)?;
            (segment.length() >= min_v).then_some(segment)
        })
        .collect();
    let ys = cluster_segments(ys, 3);
    let xs = cluster_segments(xs, 3);
    if xs.len() < 3 || ys.len() < 3 {
        return None;
    }
    // Keep only lines that cross at least two lines of the other axis. A page
    // rule above a table (header separator) has no vertical line running
    // through it, even though its own pixels sit at the same x positions.
    let xs: Vec<Segment> = xs
        .into_iter()
        .filter(|x| {
            ys.iter()
                .filter(|y| {
                    y.pos >= x.start && y.pos <= x.end && x.pos >= y.start && x.pos <= y.end
                })
                .count()
                >= 2
        })
        .collect();
    let ys: Vec<Segment> = ys
        .into_iter()
        .filter(|y| {
            xs.iter()
                .filter(|x| {
                    y.pos >= x.start && y.pos <= x.end && x.pos >= y.start && x.pos <= y.end
                })
                .count()
                >= 2
        })
        .collect();
    if xs.len() < 3 || ys.len() < 3 {
        return None;
    }
    let mut grid = Grid {
        xs: xs.iter().map(|segment| segment.pos).collect(),
        ys: ys.iter().map(|segment| segment.pos).collect(),
    };
    // A dense body page can produce accidental runs; require plausible cells.
    let min_cell_w = grid.xs.windows(2).map(|p| p[1] - p[0]).min()?;
    let min_cell_h = grid.ys.windows(2).map(|p| p[1] - p[0]).min()?;
    if min_cell_w < MIN_CELL || min_cell_h < MIN_CELL {
        return None;
    }
    grid.xs.dedup();
    grid.ys.dedup();
    Some(grid)
}

fn crop(
    rgb: &[u8],
    width: usize,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    inset: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let x0 = (x0 + inset).min(x1);
    let y0 = (y0 + inset).min(y1);
    let x1 = x1.saturating_sub(inset);
    let y1 = y1.saturating_sub(inset);
    let (cw, ch) = (x1.checked_sub(x0)?, y1.checked_sub(y0)?);
    if cw < 8 || ch < 8 {
        return None;
    }
    let mut out = Vec::with_capacity(cw as usize * ch as usize * 3);
    for y in y0..y1 {
        let start = (y as usize * width + x0 as usize) * 3;
        out.extend_from_slice(&rgb[start..start + cw as usize * 3]);
    }
    Some((cw, ch, out))
}

fn lines_in_cell(lines: &[OcrLine], x0: u32, y0: u32, x1: u32, y1: u32) -> Vec<&OcrLine> {
    lines
        .iter()
        .filter(|line| {
            let cx = line.quad.iter().map(|p| p[0]).sum::<f32>() / 4.0;
            let cy = line.quad.iter().map(|p| p[1]).sum::<f32>() / 4.0;
            cx > x0 as f32 && cx < x1 as f32 && cy > y0 as f32 && cy < y1 as f32
        })
        .collect()
}

/// Horizontal span of a recognized line's bounding quad.
fn line_span_x(line: &crate::ocr::OcrLine) -> (f32, f32) {
    let mut left = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    for point in line.quad {
        left = left.min(point[0]);
        right = right.max(point[0]);
    }
    (left, right)
}

/// Vertical span of a recognized line's bounding quad.
fn line_span_y(line: &crate::ocr::OcrLine) -> (f32, f32) {
    let mut top = f32::INFINITY;
    let mut bottom = f32::NEG_INFINITY;
    for point in line.quad {
        top = top.min(point[1]);
        bottom = bottom.max(point[1]);
    }
    (top, bottom)
}

/// Number of ruling positions strictly between `lo` and `hi`.
fn rules_between(rules: &[u32], lo: f32, hi: f32) -> usize {
    rules.iter().filter(|&&rule| rule as f32 > lo && (rule as f32) < hi).count()
}

/// What the initial recognition says about one cell before any re-crop.
struct CellScan {
    /// Cell text joined from the non-empty lines whose centre lands inside.
    existing: String,
    /// Weakest confidence among those lines (`1.0` when there are none).
    existing_conf: f32,
    /// That joined text is confident enough to trust without a crop.
    existing_ok: bool,
    /// A line crosses exactly one inner column rule and no horizontal rule, so
    /// it is a two-cell read fused across that rule (`项目` + `内容` read as one
    /// line, its centre somewhere near the border) rather than a cell that
    /// merely spans several columns (a merged cell or a false grid). Only then
    /// do we re-read the cell's own crop and drop the neighbour's slice; a
    /// multi-column title stays exactly as recognized.
    split: bool,
}

fn scan_cell(lines: &[OcrLine], grid: &Grid, cx0: u32, ry0: u32, cx1: u32, ry1: u32) -> CellScan {
    let found = lines_in_cell(lines, cx0, ry0, cx1, ry1);
    let existing = found
        .iter()
        .map(|line| line.text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let existing_conf = found.iter().map(|line| line.confidence).fold(1.0f32, f32::min);
    let existing_ok = !existing.is_empty() && existing_conf >= TRUST_CONFIDENCE;
    let col_rules = &grid.xs[1..grid.xs.len().saturating_sub(1)];
    let row_rules = &grid.ys[1..grid.ys.len().saturating_sub(1)];
    let split = found.iter().any(|line| {
        let (left, right) = line_span_x(line);
        let (top, bottom) = line_span_y(line);
        let crosses_border =
            left < cx0 as f32 - CELL_EDGE_TOL || right > cx1 as f32 + CELL_EDGE_TOL;
        crosses_border
            && rules_between(col_rules, left, right) == 1
            && rules_between(row_rules, top, bottom) == 0
    });
    CellScan { existing, existing_conf, existing_ok, split }
}

/// Whether taking the crop is safe for a fused two-cell split: only when the
/// crop drops fewer than [`SPLIT_MAX_DROPPED`]+1 characters from the line. A
/// larger drop is a wrapped/merged cell, not a neighbour label, so the caller
/// keeps the original text instead of the shorter crop.
fn split_share_ok(existing: &str, candidate: &str) -> bool {
    existing.chars().count() <= candidate.chars().count() + SPLIT_MAX_DROPPED
}

/// One re-recognition of a cropped cell, scheduled in the exact row-major
/// order the serial loop would have issued it.
struct CellJob {
    cw: u32,
    ch: u32,
    pixels: Vec<u8>,
}

/// A cell's serial-loop inputs, plus the indices of the planned jobs that
/// re-read its crop (tight inset first, then loose).
struct CellPlan {
    existing: String,
    existing_conf: f32,
    existing_ok: bool,
    split: bool,
    reads: Vec<usize>,
}

struct RowPlan {
    ry0: u32,
    ry1: u32,
    cells: Vec<CellPlan>,
}

/// The original serial cell loop, moved verbatim. Used both as the default
/// and whenever a config cannot be planned up front (second-inset skip on).
#[allow(clippy::too_many_arguments)]
fn recover_rows_serial(
    engine: &dyn LocalOcr,
    rgb: &[u8],
    width: u32,
    grid: &Grid,
    lines: &[OcrLine],
    x0: u32,
    x1: u32,
    skip_conf: Option<f32>,
    timing: &mut SegmentTimings,
) -> (Vec<(u32, OcrLine)>, usize) {
    let mut crops = 0usize;
    let mut rows: Vec<(u32, OcrLine)> = Vec::new();
    for band in grid.ys.windows(2) {
        let (ry0, ry1) = (band[0], band[1]);
        let mut cells: Vec<String> = Vec::new();
        let mut confidences: Vec<f32> = Vec::new();
        for column in grid.xs.windows(2) {
            let (cx0, cx1) = (column[0], column[1]);
            let scan = scan_cell(lines, grid, cx0, ry0, cx1, ry1);
            let existing_conf = scan.existing_conf;
            let mut text = scan.existing.clone();
            if (!scan.existing_ok || scan.split) && crops < MAX_CELL_CROPS {
                // A tight crop can clip the top stroke of a glyph: `含` read
                // as `合` at a 3 px inset on the 300 dpi table. Try a tight
                // and a looser inset and keep the more confident read. A
                // confident tight read already found the cell, so the second
                // full det+rec call is pure cost; the env switch can force
                // both insets while validating a corpus.
                let mut best: Option<(String, f32)> = None;
                for (index, inset) in [2u32, 5].into_iter().enumerate() {
                    if crops >= MAX_CELL_CROPS {
                        break;
                    }
                    let Some((cw, ch, pixels)) =
                        crop(rgb, width as usize, cx0, ry0, cx1, ry1, inset)
                    else {
                        continue;
                    };
                    crops += 1;
                    let call = Instant::now();
                    let recognized = if take_cell_timing_sample() {
                        let result = engine.recognize_cell_rgb_timed(cw, ch, &pixels);
                        if let Ok((_, split)) = &result {
                            log::info!(
                                "table: cell sample {cw}x{ch} ocr={:.1}ms det={:?} rec={:?}",
                                split.ocr_ms,
                                split.det_ms,
                                split.rec_ms
                            );
                        }
                        result.map(|(lines, _)| lines)
                    } else {
                        engine.recognize_cell_rgb(cw, ch, &pixels)
                    };
                    timing.ocr_ms += millis(call.elapsed());
                    let Ok(recognized) = recognized else {
                        continue;
                    };
                    let candidate = recognized
                        .iter()
                        .map(|line| line.text.trim())
                        .filter(|t| !t.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let confidence =
                        recognized.iter().map(|line| line.confidence).fold(0.0f32, f32::max);
                    let found_text = !candidate.is_empty();
                    if found_text
                        && best.as_ref().is_none_or(|(_, best_conf)| confidence > *best_conf)
                    {
                        best = Some((candidate, confidence));
                    }
                    if skip_second_inset(index, found_text, confidence, skip_conf) {
                        break;
                    }
                }
                if let Some((candidate, confidence)) = best {
                    // For a fused two-cell read keep the crop even when the
                    // recognition was confident: the crop is the cell's own
                    // slice, while the fused line also carried the neighbour.
                    let take = if scan.split && scan.existing_ok {
                        !candidate.is_empty() && split_share_ok(&scan.existing, &candidate)
                    } else {
                        text.is_empty() || confidence > existing_conf + 0.05
                    };
                    if take {
                        text = candidate;
                    }
                }
            }
            cells.push(text);
            confidences.push(existing_conf);
        }
        // Cells keep their boundaries with a sentinel so the markdown layer can
        // emit one GFM row instead of a run of glued cell text. Empty cells
        // stay in place: dropping them shifts every following column.
        let row_text = cells.join(&crate::ocr::TABLE_CELL_SEP.to_string());
        if row_text.trim_matches(crate::ocr::TABLE_CELL_SEP).trim().is_empty() {
            continue;
        }
        let size = ((ry1 - ry0) as f32 * 0.55).max(8.0);
        let quad = [
            [x0 as f32, ry0 as f32],
            [x1 as f32, ry0 as f32],
            [x1 as f32, ry1 as f32],
            [x0 as f32, ry1 as f32],
        ];
        rows.push((
            ry0,
            OcrLine {
                text: row_text,
                confidence: confidences.iter().copied().fold(1.0f32, f32::min),
                quad,
                size: Some(size),
                source: crate::layout::TextSource::Ocr,
                fill_color: None,
                alpha: None,
            },
        ));
    }
    (rows, crops)
}

/// Builds the deterministic cell job table in row-major order (same crops,
/// same `MAX_CELL_CROPS` quota, same order as [`recover_rows_serial`] with
/// the second-inset skip off), recognizes the crops on a bounded worker
/// pool, then replays the unchanged selection logic over the stored reads.
#[allow(clippy::too_many_arguments)]
fn recover_rows_parallel(
    engine: &dyn LocalOcr,
    rgb: &[u8],
    width: u32,
    grid: &Grid,
    lines: &[OcrLine],
    x0: u32,
    x1: u32,
    parallel: usize,
) -> (Vec<(u32, OcrLine)>, usize, f64) {
    let (plans, jobs, crops) = build_cell_plans(rgb, width, grid, lines);
    let (results, elapsed) = run_cell_jobs(engine, &jobs, parallel);

    let mut ocr_ms = 0.0;
    let mut rows: Vec<(u32, OcrLine)> = Vec::new();
    for row in plans {
        let mut cells: Vec<String> = Vec::new();
        let mut confidences: Vec<f32> = Vec::new();
        for cell in row.cells {
            let mut text = cell.existing.clone();
            let mut best: Option<(String, f32)> = None;
            for job in &cell.reads {
                ocr_ms += elapsed[*job];
                let Ok(recognized) = &results[*job] else {
                    continue;
                };
                let candidate = recognized
                    .iter()
                    .map(|line| line.text.trim())
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                let confidence =
                    recognized.iter().map(|line| line.confidence).fold(0.0f32, f32::max);
                let found_text = !candidate.is_empty();
                if found_text && best.as_ref().is_none_or(|(_, best_conf)| confidence > *best_conf)
                {
                    best = Some((candidate, confidence));
                }
            }
            if let Some((candidate, confidence)) = best {
                let take = if cell.split && cell.existing_ok {
                    !candidate.is_empty() && split_share_ok(&cell.existing, &candidate)
                } else {
                    text.is_empty() || confidence > cell.existing_conf + 0.05
                };
                if take {
                    text = candidate;
                }
            }
            cells.push(text);
            confidences.push(cell.existing_conf);
        }
        let row_text = cells.join(&crate::ocr::TABLE_CELL_SEP.to_string());
        if row_text.trim_matches(crate::ocr::TABLE_CELL_SEP).trim().is_empty() {
            continue;
        }
        let size = ((row.ry1 - row.ry0) as f32 * 0.55).max(8.0);
        let quad = [
            [x0 as f32, row.ry0 as f32],
            [x1 as f32, row.ry0 as f32],
            [x1 as f32, row.ry1 as f32],
            [x0 as f32, row.ry1 as f32],
        ];
        rows.push((
            row.ry0,
            OcrLine {
                text: row_text,
                confidence: confidences.iter().copied().fold(1.0f32, f32::min),
                quad,
                size: Some(size),
                source: crate::layout::TextSource::Ocr,
                fill_color: None,
                alpha: None,
            },
        ));
    }
    (rows, crops, ocr_ms)
}

/// Builds the deterministic cell plan: the same row-major crop order, the same
/// two insets, and the same `MAX_CELL_CROPS` quota the serial loop uses (with
/// the second-inset skip off). Pure: no engine calls.
fn build_cell_plans(
    rgb: &[u8],
    width: u32,
    grid: &Grid,
    lines: &[OcrLine],
) -> (Vec<RowPlan>, Vec<CellJob>, usize) {
    let mut crops = 0usize;
    let mut jobs: Vec<CellJob> = Vec::new();
    let mut plans: Vec<RowPlan> = Vec::new();
    for band in grid.ys.windows(2) {
        let (ry0, ry1) = (band[0], band[1]);
        let mut plans_cells: Vec<CellPlan> = Vec::new();
        for column in grid.xs.windows(2) {
            let (cx0, cx1) = (column[0], column[1]);
            let scan = scan_cell(lines, grid, cx0, ry0, cx1, ry1);
            let (existing, existing_conf, existing_ok, split) =
                (scan.existing, scan.existing_conf, scan.existing_ok, scan.split);
            let mut reads = Vec::new();
            if (!existing_ok || split) && crops < MAX_CELL_CROPS {
                for inset in [2u32, 5] {
                    if crops >= MAX_CELL_CROPS {
                        break;
                    }
                    let Some((cw, ch, pixels)) =
                        crop(rgb, width as usize, cx0, ry0, cx1, ry1, inset)
                    else {
                        continue;
                    };
                    crops += 1;
                    reads.push(jobs.len());
                    jobs.push(CellJob { cw, ch, pixels });
                }
            }
            plans_cells.push(CellPlan { existing, existing_conf, existing_ok, split, reads });
        }
        plans.push(RowPlan { ry0, ry1, cells: plans_cells });
    }
    (plans, jobs, crops)
}

/// Recognizes every job. `parallel <= 1` runs inline on the caller (the
/// baseline pool behaviour). Above that, each worker thread disables the
/// fork-join pool for its own calls: qppocr then runs the same chunks with the
/// same accumulation order on that thread, which keeps the output
/// byte-identical while avoiding the `fork_mu` contention that concurrent
/// default-mode calls would hit.
fn run_cell_jobs(
    engine: &dyn LocalOcr,
    jobs: &[CellJob],
    parallel: usize,
) -> (Vec<Result<Vec<OcrLine>, String>>, Vec<f64>) {
    let count = jobs.len();
    let mut results: Vec<Option<Result<Vec<OcrLine>, String>>> = (0..count).map(|_| None).collect();
    let mut elapsed = vec![0.0f64; count];

    let run_one = |job: &CellJob| -> (Result<Vec<OcrLine>, String>, f64) {
        let started = Instant::now();
        let result = engine
            .recognize_cell_rgb(job.cw, job.ch, &job.pixels)
            .map_err(|error| error.to_string());
        (result, millis(started.elapsed()))
    };

    if parallel <= 1 || count <= 1 {
        for (index, job) in jobs.iter().enumerate() {
            let (result, ms) = run_one(job);
            results[index] = Some(result);
            elapsed[index] = ms;
        }
    } else {
        let workers = parallel.min(count);
        let next = AtomicUsize::new(0);
        let collected = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                handles.push(scope.spawn(|| {
                    qppocr_kernels::par::set_serial_execution(true);
                    qppocr_kernels::par::enable_flush_denormals();
                    let mut local = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= count {
                            break;
                        }
                        let (result, ms) = run_one(&jobs[index]);
                        local.push((index, result, ms));
                    }
                    local
                }));
            }
            let mut all = Vec::with_capacity(count);
            for handle in handles {
                match handle.join() {
                    Ok(local) => all.extend(local),
                    Err(_) => return None,
                }
            }
            Some(all)
        });
        match collected {
            Some(all) => {
                for (index, result, ms) in all {
                    results[index] = Some(result);
                    elapsed[index] = ms;
                }
            }
            None => {
                log::warn!(
                    "table: parallel cell batch panicked; falling back to serial for this page"
                );
                for (index, job) in jobs.iter().enumerate() {
                    let (result, ms) = run_one(job);
                    results[index] = Some(result);
                    elapsed[index] = ms;
                }
            }
        }
    }

    // Optional safety net: re-run the batch on the caller (the serial
    // baseline path) and compare reads. Any drift means the parallel calls
    // were not independent; keep the serial reads so output is unchanged.
    if parallel > 1 && count > 1 && table_cell_parallel_verify() {
        let snapshot = results.clone();
        let mut drift = 0usize;
        for (index, job) in jobs.iter().enumerate() {
            let (result, ms) = run_one(job);
            if snapshot[index].as_ref() != Some(&result) {
                drift += 1;
            }
            results[index] = Some(result);
            elapsed[index] = ms;
        }
        if drift > 0 {
            log::warn!("table: cell parallel drift on {drift}/{count} reads; using serial results");
        }
    }

    let results: Vec<Result<Vec<OcrLine>, String>> =
        results.into_iter().map(|slot| slot.expect("every job runs")).collect();
    (results, elapsed)
}

/// Rebuilds a grid page as one line per row. `None` keeps the original lines.
pub fn recover_table_rows(
    engine: &dyn LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
    lines: &[OcrLine],
) -> Option<Vec<OcrLine>> {
    let mut timing = SegmentTimings::default();
    let page = TablePage { width, height, rgb, rule_rgb: rgb };
    recover_table_rows_impl(engine, page, lines, false, &mut timing)
}

/// Like [`recover_table_rows`], but detects the ruling grid on `rule_rgb` and
/// crops cells from `rgb`.
///
/// The OCR frontends binarize the page for recognition, which erases a thin
/// antialiased rule (the left-rotated table's right border at luminance 142
/// against the 140 cutoff). Detection uses the pixels before binarization;
/// crops still use the cleaned page the recognizer saw.
pub fn recover_table_rows_with_rules(
    engine: &dyn LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
    rule_rgb: &[u8],
    lines: &[OcrLine],
) -> Option<Vec<OcrLine>> {
    let mut timing = SegmentTimings::default();
    let page = TablePage { width, height, rgb, rule_rgb };
    recover_table_rows_impl(engine, page, lines, true, &mut timing)
}

/// [`recover_table_rows_with_rules`] plus the segment's wall and engine time.
pub(crate) fn recover_table_rows_with_rules_timed(
    engine: &dyn LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
    rule_rgb: &[u8],
    lines: &[OcrLine],
) -> (Option<Vec<OcrLine>>, SegmentTimings) {
    let started = Instant::now();
    let mut timing = SegmentTimings::default();
    let page = TablePage { width, height, rgb, rule_rgb };
    let rebuilt = recover_table_rows_impl(engine, page, lines, true, &mut timing);
    (rebuilt, SegmentTimings { total_ms: millis(started.elapsed()), ocr_ms: timing.ocr_ms })
}

struct TablePage<'a> {
    width: u32,
    height: u32,
    rgb: &'a [u8],
    rule_rgb: &'a [u8],
}

fn recover_table_rows_impl(
    engine: &dyn LocalOcr,
    page: TablePage<'_>,
    lines: &[OcrLine],
    require_table_like: bool,
    timing: &mut SegmentTimings,
) -> Option<Vec<OcrLine>> {
    let TablePage { width, height, rgb, rule_rgb } = page;
    // Detection scans every row and column of the page. Prose pages cannot
    // yield a grid, and their OCR lines already show that: skip the scan
    // unless the lines carry table geometry.
    if require_table_like && !crate::ocr::assemble::table_like_page(lines) {
        return None;
    }
    let grid = detect_grid(rule_rgb, width, height)?;
    let (x0, x1) = (grid.xs[0], *grid.xs.last()?);
    let inside: Vec<&OcrLine> = lines
        .iter()
        .filter(|line| {
            let cx = line.quad.iter().map(|p| p[0]).sum::<f32>() / 4.0;
            let cy = line.quad.iter().map(|p| p[1]).sum::<f32>() / 4.0;
            grid.contains(cx, cy)
        })
        .collect();
    if inside.len() < 3 {
        return None;
    }

    let skip_conf = cell_inset_skip_conf();
    let parallel = table_cell_parallelism();
    let (mut rows, crops) = if parallel > 0 && skip_conf.is_none() {
        let (rows, crops, ocr_ms) =
            recover_rows_parallel(engine, rgb, width, &grid, lines, x0, x1, parallel);
        timing.ocr_ms += ocr_ms;
        (rows, crops)
    } else {
        recover_rows_serial(engine, rgb, width, &grid, lines, x0, x1, skip_conf, timing)
    };
    if rows.len() < 2 {
        return None;
    }
    rows.sort_by_key(|(y, _)| *y);
    let mut rebuilt: Vec<OcrLine> = rows.into_iter().map(|(_, line)| line).collect();

    // Replace the original cell lines with the rebuilt row lines at the
    // position of the first cell line, keeping the page's reading order.
    let mut out = Vec::with_capacity(lines.len());
    let mut inserted = false;
    for line in lines {
        let cx = line.quad.iter().map(|p| p[0]).sum::<f32>() / 4.0;
        let cy = line.quad.iter().map(|p| p[1]).sum::<f32>() / 4.0;
        if grid.contains(cx, cy) {
            if !inserted {
                out.append(&mut rebuilt);
                inserted = true;
            }
        } else {
            out.push(line.clone());
        }
    }
    log::debug!("table: grid xs={:?} ys={:?}", grid.xs, grid.ys);
    log::info!(
        "table: rebuilt {}x{} grid, {} row line(s), {} cell crop(s)",
        grid.ys.len() - 1,
        grid.xs.len() - 1,
        out.len(),
        crops
    );
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank(w: usize, h: usize) -> Vec<u8> {
        vec![255u8; w * h * 3]
    }

    fn hline(rgb: &mut [u8], w: usize, y: usize, x0: usize, x1: usize) {
        for x in x0..x1 {
            let i = (y * w + x) * 3;
            rgb[i..i + 3].copy_from_slice(&[0, 0, 0]);
        }
    }

    fn vline(rgb: &mut [u8], w: usize, x: usize, y0: usize, y1: usize) {
        for y in y0..y1 {
            let i = (y * w + x) * 3;
            rgb[i..i + 3].copy_from_slice(&[0, 0, 0]);
        }
    }

    #[test]
    fn detects_a_two_by_two_grid_and_ignores_a_page_rule() {
        let (w, h) = (400usize, 300usize);
        let mut rgb = blank(w, h);
        // Page-wide header rule: must not become a table row.
        hline(&mut rgb, w, 20, 2, 398);
        for y in [80usize, 150, 220] {
            hline(&mut rgb, w, y, 60, 340);
        }
        for x in [60usize, 200, 340] {
            vline(&mut rgb, w, x, 80, 220);
        }
        let grid = detect_grid(&rgb, w as u32, h as u32).expect("grid");
        assert_eq!(grid.ys, vec![80, 150, 220]);
        assert_eq!(grid.xs, vec![60, 200, 340]);
    }

    fn cell_line(text: &str, cx: f32, cy: f32) -> OcrLine {
        OcrLine {
            text: text.to_string(),
            confidence: 0.99,
            quad: [
                [cx - 8.0, cy - 6.0],
                [cx + 8.0, cy - 6.0],
                [cx + 8.0, cy + 6.0],
                [cx - 8.0, cy + 6.0],
            ],
            size: Some(12.0),
            source: crate::layout::TextSource::Ocr,
            fill_color: None,
            alpha: None,
        }
    }

    #[test]
    fn rows_are_rebuilt_from_cells_and_empty_cells_are_re_recognized() {
        let (w, h) = (400usize, 300usize);
        let mut rgb = blank(w, h);
        for y in [80usize, 150, 220] {
            hline(&mut rgb, w, y, 60, 340);
        }
        for x in [60usize, 200, 340] {
            vline(&mut rgb, w, x, 80, 220);
        }
        let lines = vec![
            cell_line("序号", 130.0, 115.0),
            cell_line("项目", 270.0, 115.0),
            cell_line("1", 130.0, 185.0),
            // bottom-right cell is empty; the engine crop supplies "补".
        ];
        let engine = crate::ocr::engine::FakeOcr::new(vec![cell_line("补", 5.0, 5.0)]);
        let rows = recover_table_rows(&engine, w as u32, h as u32, &rgb, &lines).expect("rows");
        let texts: Vec<&str> = rows.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, vec!["序号\u{e000}项目", "1\u{e000}补"]);
    }

    #[test]
    fn straddling_line_does_not_duplicate_a_column() {
        // Regression for the 0.2.14 grid rebuild: recognition sometimes fuses
        // the row label and the content column into one line whose centre
        // lands in the content column. The old centre-bin logic kept that whole
        // fused line in the content cell and re-recognized the label cell from
        // its crop, so the label appeared twice (a duplicated column, with the
        // row name bled into the content column). The column-containment rule
        // must reject the straddling line for both cells and re-read each from
        // its own crop.
        let (w, h) = (400usize, 300usize);
        let mut rgb = blank(w, h);
        // Tag each cell interior with a distinct blue value so the mock crop
        // can tell which cell it received without relying on call order. Red
        // and green stay white, so the page luminance is unchanged and grid
        // detection is unaffected. The quantity cells are never cropped.
        let fill = |rgb: &mut [u8], x0: usize, x1: usize, y0: usize, y1: usize, blue: u8| {
            for y in y0..y1 {
                for x in x0..x1 {
                    let at = (y * w + x) * 3;
                    rgb[at] = 255;
                    rgb[at + 1] = 255;
                    rgb[at + 2] = blue;
                }
            }
        };
        fill(&mut rgb, 61, 119, 81, 149, 10); // row 0 label -> 项目
        fill(&mut rgb, 121, 299, 81, 149, 20); // row 0 content -> 内容
        fill(&mut rgb, 301, 339, 81, 149, 50); // row 0 quantity
        fill(&mut rgb, 61, 119, 151, 219, 30); // row 1 label -> 名称
        fill(&mut rgb, 121, 299, 151, 219, 40); // row 1 content -> 北太平庄中压线改造
        fill(&mut rgb, 301, 339, 151, 219, 50); // row 1 quantity
        for y in [80usize, 150, 220] {
            hline(&mut rgb, w, y, 60, 340);
        }
        // Narrow label column, wide content column, narrow quantity column.
        for x in [60usize, 120, 300, 340] {
            vline(&mut rgb, w, x, 80, 220);
        }
        let wide = |text: &str, x0: f32, x1: f32, cy: f32| OcrLine {
            text: text.to_string(),
            confidence: 0.99,
            quad: [[x0, cy - 6.0], [x1, cy - 6.0], [x1, cy + 6.0], [x0, cy + 6.0]],
            size: Some(12.0),
            source: crate::layout::TextSource::Ocr,
            fill_color: None,
            alpha: None,
        };
        let lines = vec![
            // Header: "项目内容" is one fused line crossing the label/content
            // rule; its centre sits in the content column. "数量" is intact.
            wide("项目内容", 70.0, 250.0, 115.0),
            cell_line("数量", 320.0, 115.0),
            // Data row: same fusing of "名称" + content. "1" is intact.
            wide("名称北太平庄中压线改造", 70.0, 260.0, 185.0),
            cell_line("1", 320.0, 185.0),
        ];
        // The crop hook reads the cell's shade and returns that cell's own
        // slice of the fused line. The label slice is the 2-char neighbour
        // prefix the fused read swallowed, so the guard accepts it (drops 2).
        struct CellOcr;
        impl LocalOcr for CellOcr {
            fn model(&self) -> &str {
                "cell"
            }
            fn recognize(&self, _b: &[u8]) -> Result<Vec<OcrLine>, crate::ocr::OcrError> {
                unreachable!("cells use raw RGB")
            }
            fn recognize_rgb(
                &self,
                _w: u32,
                _h: u32,
                _b: &[u8],
            ) -> Result<Vec<OcrLine>, crate::ocr::OcrError> {
                unreachable!("cells must use recognize_cell_rgb")
            }
            fn recognize_cell_rgb(
                &self,
                _width: u32,
                _height: u32,
                rgb: &[u8],
            ) -> Result<Vec<OcrLine>, crate::ocr::OcrError> {
                let text = match rgb.get(2).copied() {
                    Some(10) => "项目",
                    Some(20) => "内容",
                    Some(30) => "名称",
                    Some(40) => "北太平庄中压线改造",
                    other => unreachable!("unexpected cell blue tag {other:?}"),
                };
                Ok(vec![OcrLine {
                    text: text.to_string(),
                    confidence: 0.99,
                    quad: [[1.0, 1.0], [2.0, 1.0], [2.0, 2.0], [1.0, 2.0]],
                    size: Some(10.0),
                    source: crate::layout::TextSource::Ocr,
                    fill_color: None,
                    alpha: None,
                }])
            }
        }
        let rows = recover_table_rows(&CellOcr, w as u32, h as u32, &rgb, &lines).expect("rows");
        let texts: Vec<&str> = rows.iter().map(|line| line.text.as_str()).collect();
        // Three distinct columns: the fused copies are gone. Were the straddling
        // line trusted, the content cell would keep "项目内容"/"名称北太平庄中压线改造"
        // and the label column a copy of the row name.
        assert_eq!(
            texts,
            vec!["项目\u{e000}内容\u{e000}数量", "名称\u{e000}北太平庄中压线改造\u{e000}1",]
        );
        for text in &texts {
            assert!(!text.contains("项目内容"), "duplicate header leaked: {text}");
            assert!(!text.contains("名称北太平庄"), "row name bled into content: {text}");
        }
    }

    #[test]
    fn split_guard_accepts_a_short_prefix_drop_and_rejects_losing_most_of_the_line() {
        // A fused read differs from the cell's own slice only by the 2-char
        // neighbour prefix the fused line swallowed: keep the crop.
        assert!(split_share_ok("名称北太平庄中压线改造", "北太平庄中压线改造"));
        // A crop that would drop most of the line is not that cell's slice
        // (e.g. a misaligned crop): keep the fused line rather than truncate.
        assert!(!split_share_ok("项目内容数量", "数量"));
    }

    #[test]
    fn prose_page_without_a_grid_is_untouched() {
        let (w, h) = (400usize, 300usize);
        let mut rgb = blank(w, h);
        for y in (40..260).step_by(20) {
            hline(&mut rgb, w, y, 40, 120); // short text-like runs
        }
        assert!(detect_grid(&rgb, w as u32, h as u32).is_none());
    }

    #[test]
    fn inset_skip_threshold_parses_and_disables() {
        assert_eq!(parse_cell_inset_skip_conf(None), None);
        assert_eq!(parse_cell_inset_skip_conf(Some("")), None);
        assert_eq!(parse_cell_inset_skip_conf(Some("0.90")), Some(0.90));
        assert_eq!(parse_cell_inset_skip_conf(Some("0.98")), Some(0.98));
        assert_eq!(parse_cell_inset_skip_conf(Some("off")), None);
        assert_eq!(parse_cell_inset_skip_conf(Some("OFF")), None);
        assert_eq!(parse_cell_inset_skip_conf(Some("0")), None);
        assert_eq!(parse_cell_inset_skip_conf(Some("bogus")), None);
        assert_eq!(parse_cell_inset_skip_conf(Some("1.5")), None);
    }

    #[test]
    fn second_inset_is_skipped_only_for_a_confident_first_read() {
        assert!(skip_second_inset(0, true, 0.96, Some(0.95)));
        assert!(skip_second_inset(0, true, 0.95, Some(0.95)));
        assert!(!skip_second_inset(0, true, 0.94, Some(0.95)));
        assert!(!skip_second_inset(0, false, 0.99, Some(0.95)));
        assert!(!skip_second_inset(1, true, 0.99, Some(0.95)));
        assert!(!skip_second_inset(0, true, 0.99, None));
    }

    /// Table cells must go through the cell hook, never the page hook, so a
    /// backend can route them to a second engine.
    struct CellHookOcr {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl LocalOcr for CellHookOcr {
        fn model(&self) -> &str {
            "cell-hook"
        }

        fn recognize(&self, _image_bytes: &[u8]) -> Result<Vec<OcrLine>, crate::ocr::OcrError> {
            unreachable!("table cells use raw RGB")
        }

        fn recognize_rgb(
            &self,
            _width: u32,
            _height: u32,
            _rgb: &[u8],
        ) -> Result<Vec<OcrLine>, crate::ocr::OcrError> {
            unreachable!("table cells must call recognize_cell_rgb")
        }

        fn recognize_cell_rgb(
            &self,
            _width: u32,
            _height: u32,
            _rgb: &[u8],
        ) -> Result<Vec<OcrLine>, crate::ocr::OcrError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(vec![cell_line("补", 5.0, 5.0)])
        }
    }

    #[test]
    fn table_recovery_calls_the_cell_hook() {
        let (w, h) = (400usize, 300usize);
        let mut rgb = blank(w, h);
        for y in [80usize, 150, 220] {
            hline(&mut rgb, w, y, 60, 340);
        }
        for x in [60usize, 200, 340] {
            vline(&mut rgb, w, x, 80, 220);
        }
        let lines = vec![
            cell_line("序号", 130.0, 115.0),
            cell_line("项目", 270.0, 115.0),
            cell_line("1", 130.0, 185.0),
        ];
        let engine = CellHookOcr { calls: std::sync::atomic::AtomicUsize::new(0) };
        let rows = recover_table_rows(&engine, w as u32, h as u32, &rgb, &lines).expect("rows");
        assert!(engine.calls.load(std::sync::atomic::Ordering::Relaxed) > 0);
        assert_eq!(rows[1].text, "1\u{e000}补");
    }

    #[test]
    fn parallel_switch_parses_counts_and_off_spellings() {
        assert_eq!(parse_table_cell_parallel(None), 0);
        assert_eq!(parse_table_cell_parallel(Some("")), 0);
        assert_eq!(parse_table_cell_parallel(Some("0")), 0);
        assert_eq!(parse_table_cell_parallel(Some("off")), 0);
        assert_eq!(parse_table_cell_parallel(Some("FALSE")), 0);
        assert_eq!(parse_table_cell_parallel(Some("no")), 0);
        assert_eq!(parse_table_cell_parallel(Some("1")), 1);
        assert_eq!(parse_table_cell_parallel(Some(" 4 ")), 4);
        assert_eq!(parse_table_cell_parallel(Some("8")), 8);
        assert_eq!(parse_table_cell_parallel(Some("bogus")), 0);
    }

    #[test]
    fn cell_plan_is_row_major_and_stops_at_the_crop_budget() {
        // 2 rows x 13 empty cells = 26 cells. Two insets each would be 52
        // crops, so the quota cuts it at MAX_CELL_CROPS in row-major order.
        let (w, h) = (300usize, 250usize);
        let rgb = blank(w, h);
        let grid = Grid { xs: (0..=13).map(|index| index * 20).collect(), ys: vec![0, 100, 200] };
        let (plans, jobs, crops) = build_cell_plans(&rgb, w as u32, &grid, &[]);
        assert_eq!(plans.len(), 2);
        assert_eq!(crops, MAX_CELL_CROPS);
        assert_eq!(jobs.len(), MAX_CELL_CROPS);
        // Every read index is used once, in row-major, inset-first order.
        let read_order: Vec<usize> = plans
            .iter()
            .flat_map(|row| row.cells.iter())
            .flat_map(|cell| cell.reads.iter().copied())
            .collect();
        assert_eq!(read_order, (0..MAX_CELL_CROPS).collect::<Vec<_>>());
        // The 24th cell (0-based) filled the budget; the next one gets nothing.
        assert_eq!(plans[1].cells[10].reads.len(), 2);
        assert!(plans[1].cells[11].reads.is_empty());
        assert!(plans[1].cells[12].reads.is_empty());
    }

    /// Deterministic cell reader: text and confidence depend only on the crop,
    /// so the serial and parallel paths must agree exactly.
    struct EchoOcr;

    impl LocalOcr for EchoOcr {
        fn model(&self) -> &str {
            "echo"
        }

        fn recognize(&self, _image_bytes: &[u8]) -> Result<Vec<OcrLine>, crate::ocr::OcrError> {
            unreachable!("table cells use raw RGB")
        }

        fn recognize_rgb(
            &self,
            _width: u32,
            _height: u32,
            _rgb: &[u8],
        ) -> Result<Vec<OcrLine>, crate::ocr::OcrError> {
            unreachable!("table cells use recognize_cell_rgb")
        }

        fn recognize_cell_rgb(
            &self,
            width: u32,
            height: u32,
            rgb: &[u8],
        ) -> Result<Vec<OcrLine>, crate::ocr::OcrError> {
            let checksum: u32 = rgb.iter().map(|byte| *byte as u32).sum();
            let confidence = 0.5 + (width % 7) as f32 / 10.0;
            Ok(vec![OcrLine {
                text: format!("w{width}h{height}s{checksum}"),
                confidence,
                quad: [[1.0, 1.0], [2.0, 1.0], [2.0, 2.0], [1.0, 2.0]],
                size: Some(10.0),
                source: crate::layout::TextSource::Ocr,
                fill_color: None,
                alpha: None,
            }])
        }
    }

    #[test]
    fn parallel_rows_match_the_serial_rows() {
        let (w, h) = (300usize, 250usize);
        let rgb = blank(w, h);
        let grid = Grid { xs: (0..=5).map(|index| index * 50).collect(), ys: vec![0, 100, 200] };
        let (x0, x1) = (grid.xs[0], *grid.xs.last().unwrap());
        let mut timing = SegmentTimings::default();
        let (serial_rows, serial_crops) =
            recover_rows_serial(&EchoOcr, &rgb, w as u32, &grid, &[], x0, x1, None, &mut timing);
        let (parallel_rows, parallel_crops, _) =
            recover_rows_parallel(&EchoOcr, &rgb, w as u32, &grid, &[], x0, x1, 4);
        assert_eq!(serial_rows, parallel_rows);
        assert_eq!(serial_crops, parallel_crops);
    }
}
