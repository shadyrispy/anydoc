//! Column detection and per-page reading order.
//!
//! Court-rule PDFs are mostly single-column, so a page is treated as
//! two-column only when the evidence is strong: a cluster of line-start x0
//! values near mid-page that persists across many rows (the right column's
//! starts), and a run of consecutive rows in which no line's *estimated*
//! width crosses the candidate gutter. Width estimates err low (see
//! [`rows::advance_est`]), which keeps the crossing test reliable: a genuine
//! full-width line crosses mid-page even when underestimated, while true
//! two-column lines stop well short of the gutter.
//!
//! Pages are segmented vertically: rows whose text crosses the gutter form
//! full-width segments, and contiguous stretches of gutter-respecting rows
//! form two-column segments (the CT Practice Book mixes both on one page).
//! Reading order is segments top-to-bottom; within a two-column segment, the
//! left column is read before the right.
//!
//! Everything keys on run-start x0 — never on reported end-x, which drifts
//! under the pure backend (docs/DESIGN.md Phase 1). Only one- and two-column
//! layouts are recognized in v1; that covers the corpus.

use super::input::{PageRuns, TextRun, TextSource};

use super::rows::{self, Row};
use super::Line;

/// x0 values within this distance cluster together (points).
const X0_CLUSTER_TOL: f32 = 4.0;
/// A candidate gutter must lie within this band of the page width.
const SPLIT_BAND: (f32, f32) = (0.33, 0.75);
/// Minimum rows on a page before a split is even considered.
const MIN_ROWS: usize = 8;
/// The right-column start cluster must cover at least this fraction of rows.
const MIN_CLUSTER_ROW_FRACTION: f32 = 0.35;
/// Minimum consecutive gutter-respecting rows for a two-column segment.
const MIN_SEGMENT_ROWS: usize = 6;
/// Clearance (points) treated as "inside the gutter" for the crossing test.
const GUTTER_CLEARANCE: f32 = 24.0;
/// Recursive column discovery stops at this depth (up to 2^depth columns).
const MAX_COLUMN_DEPTH: usize = 3;
/// A region is split only when each side keeps at least this many runs.
const MIN_SIDE_RUNS: usize = 4;
/// Median line length (characters) of a prose column; shorter regions are
/// forms or tables, whose label/value pairs must not be read column-first.
const MIN_PROSE_LINE_CHARS: usize = 12;
/// A column must span at least this fraction of the page height.
const TALL_FRACTION: f32 = 0.25;
/// A recursive gutter candidate lies in this band of the region's width.
const GAP_BAND: (f32, f32) = (0.25, 0.75);
/// A gutter is wider than typographic spacing: at least this many ems (and
/// this many points) of clear space. Without it a justified line's inter-run
/// gap reads as a column boundary.
const MIN_GUTTER_EMS: f32 = 1.5;
const MIN_GUTTER_PT: f32 = 8.0;

/// Find the candidate gutter x for a page: a persistent cluster of run-start
/// x0 values near mid-page. Pure support test — the crossing evidence is
/// evaluated per row segment afterwards.
fn detect_candidate(page_rows: &[Row], page_width: f32) -> Option<f32> {
    if page_rows.len() < MIN_ROWS {
        return None;
    }
    let mut starts: Vec<(f32, usize)> = Vec::new(); // (x0, row index)
    for (i, row) in page_rows.iter().enumerate() {
        for run in &row.runs {
            starts.push((run.bbox.0, i));
        }
    }
    starts.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut clusters: Vec<(f32, Vec<usize>)> = Vec::new(); // (center, rows)
    for (x, row) in starts {
        match clusters.last_mut() {
            Some((center, members)) if (x - *center).abs() <= X0_CLUSTER_TOL => {
                if members.last() != Some(&row) {
                    members.push(row);
                }
            }
            _ => clusters.push((x, vec![row])),
        }
    }

    let min_rows = ((page_rows.len() as f32 * MIN_CLUSTER_ROW_FRACTION) as usize).max(6);
    let mut candidates: Vec<(f32, usize)> = clusters
        .iter()
        .filter(|(center, members)| {
            *center >= SPLIT_BAND.0 * page_width
                && *center <= SPLIT_BAND.1 * page_width
                && members.len() >= min_rows
        })
        .map(|(center, members)| (*center, members.len()))
        .collect();
    if candidates.is_empty() {
        return None;
    }
    // Prefer the leftmost strong cluster (the right column's flush margin,
    // not its indented paragraph starts).
    let best_count = candidates.iter().map(|c| c.1).max().unwrap_or(0);
    candidates.retain(|c| c.1 * 5 >= best_count * 3);
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
    Some(candidates[0].0 - X0_CLUSTER_TOL)
}

/// Does any of the row's text start left of the gutter and (by estimated
/// extent) reach into or past it? Such a row is full-width, not columnar.
fn crosses_gutter(row: &Row, split: f32) -> bool {
    row.runs.iter().any(|run| {
        let x0 = run.bbox.0;
        if x0 < split - GUTTER_CLEARANCE {
            x0 + rows::width_est(run) > split
        } else {
            x0 < split // starts inside the gutter clearance
        }
    })
}

/// A maximal stretch of rows sharing a layout: full-width or two-column.
struct Segment {
    start: usize,
    end: usize, // exclusive
    columnar: bool,
}

/// Segment a page's rows at the candidate gutter. Returns `None` when the
/// page has no two-column region worth the name (the single-column case).
fn segment(page_rows: &[Row], split: f32) -> Option<Vec<Segment>> {
    let mut classes: Vec<bool> = page_rows
        .iter()
        .map(|row| !crosses_gutter(row, split))
        .collect();
    // Smooth: one or two "crossing" rows inside a columnar stretch are
    // almost always long column lines whose width estimate overflowed, not
    // genuine full-width banners — chopping the columns there loses lines
    // from the reading flow. Flip them back to columnar.
    let mut i = 0;
    while i < classes.len() {
        if !classes[i] {
            let start = i;
            while i < classes.len() && !classes[i] {
                i += 1;
            }
            let sandwiched = start > 0 && i < classes.len();
            if sandwiched && i - start <= 2 {
                for class in &mut classes[start..i] {
                    *class = true;
                }
            }
        } else {
            i += 1;
        }
    }

    let mut segments: Vec<Segment> = Vec::new();
    for (i, &columnar) in classes.iter().enumerate() {
        match segments.last_mut() {
            Some(seg) if seg.columnar == columnar => seg.end = i + 1,
            _ => segments.push(Segment {
                start: i,
                end: i + 1,
                columnar,
            }),
        }
    }
    // Columnar stretches too short to be trusted fold into full-width flow.
    for seg in &mut segments {
        if seg.columnar && seg.end - seg.start < MIN_SEGMENT_ROWS {
            seg.columnar = false;
        }
    }
    segments.iter().any(|s| s.columnar).then_some(segments)
}

/// Horizontal extent of a region: leftmost run start and rightmost estimated
/// end.
fn region_span(rows: &[Row]) -> Option<(f32, f32)> {
    let (mut left, mut right) = (f32::INFINITY, f32::NEG_INFINITY);
    for row in rows {
        for run in &row.runs {
            left = left.min(run.bbox.0);
            right = right.max(run.bbox.0 + rows::width_est(run));
        }
    }
    (left.is_finite() && right > left).then_some((left, right))
}

/// Is this region prose columns rather than a form? Prose columns carry full
/// sentence lines and span a real part of the page; label/value rows and
/// table bands do not.
fn prose_region(rows: &[Row], page_height: f32) -> bool {
    let mut lengths: Vec<usize> =
        rows.iter().map(|row| rows::join_runs(&row.runs).trim().chars().count()).collect();
    lengths.sort_unstable();
    if lengths.get(lengths.len() / 2).copied().unwrap_or(0) < MIN_PROSE_LINE_CHARS {
        return false;
    }
    let top = rows.iter().map(|row| row.baseline).fold(f32::INFINITY, f32::min);
    let bottom = rows.iter().map(|row| row.baseline).fold(f32::NEG_INFINITY, f32::max);
    page_height <= 0.0 || bottom - top >= page_height * TALL_FRACTION
}

/// Candidate gutter for a sub-region: the widest gap between run edges whose
/// midpoint lies in the middle half of the region and which almost no run
/// crosses. This is what finds the second gutter of a three-column page,
/// where the remaining region's split sits right of the 0.75 band a
/// page-relative cluster search would use.
fn gap_candidate(rows: &[Row], span: (f32, f32)) -> Option<f32> {
    let width = span.1 - span.0;
    let runs: Vec<&TextRun> = rows.iter().flat_map(|row| &row.runs).collect();
    if width <= 0.0 || runs.len() < MIN_SIDE_RUNS * 2 {
        return None;
    }
    let mut edges: Vec<f32> = runs
        .iter()
        .flat_map(|run| [run.bbox.0, run.bbox.0 + rows::width_est(run)])
        .collect();
    edges.sort_by(f32::total_cmp);
    let mut sizes: Vec<f32> = runs.iter().map(|run| run.font_size).filter(|size| *size > 0.0).collect();
    sizes.sort_by(f32::total_cmp);
    let font_size = sizes.get(sizes.len() / 2).copied().unwrap_or(10.0);
    let min_gap = (font_size * MIN_GUTTER_EMS).max(MIN_GUTTER_PT);
    let tolerated = ((runs.len() as f32 * 0.10).floor() as usize).max(1);
    let mut best: Option<(f32, f32)> = None; // (gap, midpoint)
    for pair in edges.windows(2) {
        let mid = 0.5 * (pair[0] + pair[1]);
        if mid < span.0 + GAP_BAND.0 * width || mid > span.0 + GAP_BAND.1 * width {
            continue;
        }
        let crossing = runs
            .iter()
            .filter(|run| run.bbox.0 < mid && mid < run.bbox.0 + rows::width_est(run))
            .count();
        if crossing > tolerated {
            continue;
        }
        let gap = pair[1] - pair[0];
        if gap < min_gap {
            continue;
        }
        if best.is_none_or(|(best_gap, _)| gap > best_gap) {
            best = Some((gap, mid));
        }
    }
    let split = best.map(|(_, mid)| mid)?;
    let left = runs.iter().filter(|run| run.bbox.0 < split).count();
    (left >= MIN_SIDE_RUNS && runs.len() - left >= MIN_SIDE_RUNS).then_some(split)
}

/// Places a region's rows into reading order, recursively: a detected gutter
/// splits the region into left and right halves (each may split again), and
/// full-width bands keep their own place in the flow.
#[allow(clippy::too_many_arguments)]
fn place_region(
    rows: &[Row],
    depth: usize,
    page: &PageRuns,
    page_index: usize,
    page_right: f32,
    next_column: &mut u8,
    placed: &mut Vec<(Line, f32)>,
) {
    if rows.is_empty() {
        return;
    }
    let Some(span) = region_span(rows) else { return };
    let split = if depth == 0 {
        // The page-level search keeps the tuned x0-cluster rule (its crossing
        // evidence is what keeps tables and forms in one flow); recursion
        // inside a found column then looks for further gutters with the gap
        // rule, which reaches a third column the page-relative band misses.
        detect_candidate(rows, page.width)
    } else if depth < MAX_COLUMN_DEPTH && prose_region(rows, page.height) {
        gap_candidate(rows, span)
    } else {
        None
    };

    let segments = split.and_then(|split_x| segment(rows, split_x));
    match (split, segments) {
        (Some(split_x), Some(segments)) => {
            for seg in segments {
                let seg_rows = &rows[seg.start..seg.end];
                if !seg.columnar {
                    let column = *next_column;
                    *next_column = next_column.wrapping_add(1);
                    for row in seg_rows {
                        if let Some(line) = make_line(row.baseline, &row.runs, column, page_index) {
                            placed.push((line, page_right));
                        }
                    }
                    continue;
                }
                let mut left_rows: Vec<Row> = Vec::new();
                let mut right_rows: Vec<Row> = Vec::new();
                for row in seg_rows {
                    let left_runs: Vec<TextRun> =
                        row.runs.iter().filter(|run| run.bbox.0 < split_x).cloned().collect();
                    let right_runs: Vec<TextRun> =
                        row.runs.iter().filter(|run| run.bbox.0 >= split_x).cloned().collect();
                    if !left_runs.is_empty() {
                        left_rows.push(Row { baseline: row.baseline, runs: left_runs });
                    }
                    if !right_runs.is_empty() {
                        right_rows.push(Row { baseline: row.baseline, runs: right_runs });
                    }
                }
                let left_runs: usize = left_rows.iter().map(|row| row.runs.len()).sum();
                let right_runs: usize = right_rows.iter().map(|row| row.runs.len()).sum();
                if left_runs < MIN_SIDE_RUNS || right_runs < MIN_SIDE_RUNS {
                    // Not two columns after all: keep the segment together.
                    let column = *next_column;
                    *next_column = next_column.wrapping_add(1);
                    for row in seg_rows {
                        if let Some(line) = make_line(row.baseline, &row.runs, column, page_index) {
                            placed.push((line, page_right));
                        }
                    }
                    continue;
                }
                place_region(
                    &left_rows,
                    depth + 1,
                    page,
                    page_index,
                    page_right,
                    next_column,
                    placed,
                );
                place_region(
                    &right_rows,
                    depth + 1,
                    page,
                    page_index,
                    page_right,
                    next_column,
                    placed,
                );
            }
        }
        _ => {
            let column = *next_column;
            *next_column = next_column.wrapping_add(1);
            for row in rows {
                if let Some(line) = make_line(row.baseline, &row.runs, column, page_index) {
                    placed.push((line, page_right));
                }
            }
        }
    }
}

/// Turn a page's rows into [`Line`]s in reading order: segments top to
/// bottom; within a columnar segment, left columns before right, recursively.
/// Sets every field except `indent` (quantized later, document-wide pass).
pub fn lines_in_reading_order(
    page_rows: Vec<Row>,
    page: &PageRuns,
    page_index: usize,
) -> Vec<Line> {
    // (line, right edge of its column) in reading order.
    let mut placed: Vec<(Line, f32)> = Vec::new();
    let page_left = page_rows
        .iter()
        .flat_map(|r| &r.runs)
        .map(|r| r.bbox.0)
        .fold(f32::INFINITY, f32::min);
    let page_right = (page.width - page_left).max(page_left + 1.0);
    let mut next_column = 0u8;
    place_region(
        &page_rows,
        0,
        page,
        page_index,
        page_right,
        &mut next_column,
        &mut placed,
    );

    // Centered flags need column geometry plus x0 popularity: lines starting
    // at a popular x0 (a shared indent stop) are indented text, not centered
    // — a truly centered line's start position is a function of its own
    // width and rarely repeats.
    let x0s: Vec<f32> = placed.iter().map(|(l, _)| l.x0).collect();
    let popular = |x0: f32| {
        x0s.iter()
            .filter(|&&x| (x - x0).abs() <= X0_CLUSTER_TOL)
            .count()
            >= 3
    };
    let mut col_lefts: Vec<f32> = Vec::new();
    for (line, right) in &placed {
        let left = placed
            .iter()
            .filter(|(l, r)| l.column == line.column && r == right)
            .map(|(l, _)| l.x0)
            .fold(f32::INFINITY, f32::min);
        col_lefts.push(left);
    }
    let mut out = Vec::with_capacity(placed.len());
    for (i, (mut line, right)) in placed.into_iter().enumerate() {
        line.centered = is_centered(&line, col_lefts[i], right) && !popular(line.x0);
        out.push(line);
    }
    out
}

/// Assemble one line from a row's runs (all in one column). `None` when the
/// runs are empty or hold no visible text.
fn make_line(baseline: f32, runs: &[TextRun], column: u8, page_index: usize) -> Option<Line> {
    if runs.is_empty() {
        return None;
    }
    let text = rows::join_runs(runs);
    if text.trim().is_empty() {
        return None;
    }
    let x0 = runs[0].bbox.0;
    // Dominant font size and bold flag, weighted by character count.
    let total_chars: usize = runs.iter().map(|r| r.text.chars().count()).sum();
    let mut best = (0usize, runs[0].font_size);
    for run in runs {
        let same: usize = runs
            .iter()
            .filter(|r| (r.font_size - run.font_size).abs() <= 0.25)
            .map(|r| r.text.chars().count())
            .sum();
        if same > best.0 {
            best = (same, run.font_size);
        }
    }
    let bold_chars: usize = runs
        .iter()
        .filter(|r| r.bold)
        .map(|r| r.text.chars().count())
        .sum();
    let ocr_chars: usize = runs
        .iter()
        .filter(|r| r.source == TextSource::Ocr)
        .map(|r| r.text.chars().count())
        .sum();
    let source = if total_chars > 0 && ocr_chars * 2 > total_chars {
        TextSource::Ocr
    } else {
        TextSource::TextLayer
    };
    Some(Line {
        text,
        x0,
        baseline,
        indent: 0,
        font_size: best.1,
        bold: total_chars > 0 && bold_chars * 2 > total_chars,
        centered: false,
        source,
        column,
        pages: vec![page_index],
    })
}

/// A line is centered when its estimated width falls well short of the
/// column and its midpoint sits near the column midpoint. Works without
/// backend style flags; tolerances are loose because widths are estimates.
fn is_centered(line: &Line, col_left: f32, col_right: f32) -> bool {
    let col_width = col_right - col_left;
    if col_width <= 0.0 || line.text.trim().len() < 2 {
        return false;
    }
    let width = rows::advance_est(line.text.trim_end(), line.font_size);
    if width >= 0.75 * col_width {
        return false;
    }
    if line.x0 - col_left < 0.08 * col_width {
        return false; // flush-left short lines are not centered
    }
    let line_mid = line.x0 + width / 2.0;
    let col_mid = (col_left + col_right) / 2.0;
    (line_mid - col_mid).abs() <= (0.045 * col_width).max(6.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::testutil::{page, run};
    use crate::layout::{reconstruct, Layout};

    /// A synthetic two-column page shaped like the CT Practice Book body:
    /// left column at x=80, right column at x=313, page 612pt wide.
    fn two_column_page() -> crate::layout::PageRuns {
        let mut runs = Vec::new();
        for i in 0..12 {
            let y = 700.0 - i as f32 * 11.0;
            runs.push(run(
                &format!("left column line {i} of body"),
                80.0,
                y,
                10.0,
                0,
            ));
            runs.push(run(
                &format!("right column line {i} of body"),
                313.0,
                y,
                10.0,
                0,
            ));
        }
        page(runs)
    }

    fn full_text(layout: &Layout) -> String {
        layout.text()
    }

    #[test]
    fn two_column_page_reads_left_column_first() {
        let layout = reconstruct(&[two_column_page()]);
        let text = full_text(&layout);
        let left_last = text.find("left column line 11").expect("left col present");
        let right_first = text.find("right column line 0").expect("right col present");
        assert!(
            left_last < right_first,
            "left column must be read before the right column:\n{text}"
        );
    }

    #[test]
    fn full_width_lines_veto_a_false_split() {
        // Single-column page whose lines happen to contain runs starting
        // near mid-page (size-change fragments): must stay one column.
        let mut runs = Vec::new();
        for i in 0..12 {
            let y = 700.0 - i as f32 * 12.0;
            let left = run(
                "a full width single column line of text that runs on",
                72.0,
                y,
                10.0,
                0,
            );
            let right_x = 72.0 + rows::width_est(&left) + 3.0;
            runs.push(left);
            runs.push(run(
                "and keeps going to the right margin",
                right_x,
                y,
                10.0,
                0,
            ));
        }
        let layout = reconstruct(&[page(runs)]);
        assert_eq!(layout.blocks.iter().flat_map(|b| &b.lines).count(), 12);
        let first = &layout.blocks[0].lines[0];
        assert!(
            first.text.contains("that runs on and keeps going"),
            "row fragments must join into one line, got {:?}",
            first.text
        );
    }

    #[test]
    fn mixed_page_keeps_full_width_band_above_columns() {
        // A full-width paragraph on top, a two-column region below — like
        // the CT Practice Book's oath page. The band must be read first and
        // stay uninterleaved.
        let mut runs = Vec::new();
        for i in 0..7 {
            runs.push(run(
                &format!("full width oath sentence number {i} spanning the whole page width here"),
                95.0,
                700.0 - i as f32 * 11.0,
                10.0,
                0,
            ));
        }
        for i in 0..8 {
            let y = 600.0 - i as f32 * 11.0;
            runs.push(run(&format!("narrow left {i} text"), 84.0, y, 10.0, 0));
            runs.push(run(&format!("narrow right {i} text"), 317.0, y, 10.0, 0));
        }
        let layout = reconstruct(&[page(runs)]);
        let text = full_text(&layout);
        let oath_end = text.find("oath sentence number 6").expect("band present");
        let left_start = text.find("narrow left 0").expect("left col present");
        let left_end = text.find("narrow left 7").expect("left col present");
        let right_start = text.find("narrow right 0").expect("right col present");
        assert!(
            oath_end < left_start,
            "band reads before the columns:\n{text}"
        );
        assert!(left_end < right_start, "left column before right:\n{text}");
        assert!(
            !text.contains("narrow left 0 text narrow right 0"),
            "columns must not interleave:\n{text}"
        );
    }

    #[test]
    fn three_columns_read_left_to_right() {
        let mut runs = Vec::new();
        for i in 0..30 {
            let y = 700.0 - i as f32 * 11.0;
            runs.push(run(&format!("column a line {i} of body text"), 50.0, y, 10.0, 0));
            runs.push(run(&format!("column b line {i} of body text"), 240.0, y, 10.0, 0));
            runs.push(run(&format!("column c line {i} of body text"), 430.0, y, 10.0, 0));
        }
        let layout = reconstruct(&[page(runs)]);
        let text = full_text(&layout);
        let a_last = text.find("column a line 29").expect("a present");
        let b_first = text.find("column b line 0").expect("b present");
        let b_last = text.find("column b line 29").expect("b present");
        let c_first = text.find("column c line 0").expect("c present");
        assert!(a_last < b_first, "a before b:\n{text}");
        assert!(b_last < c_first, "b before c:\n{text}");
        let columns: std::collections::BTreeSet<u8> =
            layout.blocks.iter().flat_map(|b| &b.lines).map(|l| l.column).collect();
        assert_eq!(columns.len(), 3, "one column id per column: {columns:?}");
    }

    #[test]
    fn a_typographic_gap_is_not_a_gutter() {
        // Runs of one line split at a near-constant x, 14pt apart (just over
        // one em): justified inter-run spacing, not a column gutter.
        let mut rows_v = Vec::new();
        for i in 0..10 {
            let baseline = 700.0 - i as f32 * 11.0;
            rows_v.push(Row {
                baseline,
                runs: vec![
                    run("first fragment of the line", 60.0, baseline, 10.0, 0),
                    run("second fragment here", 199.0, baseline, 10.0, 0),
                ],
            });
        }
        let span = region_span(&rows_v).expect("span");
        assert_eq!(gap_candidate(&rows_v, span), None);
    }

    #[test]
    fn short_pages_are_never_split() {
        let runs = vec![
            run("left", 80.0, 700.0, 10.0, 0),
            run("right", 313.0, 700.0, 10.0, 0),
        ];
        let rows_v = rows::assemble(&page(runs), 0);
        assert_eq!(detect_candidate(&rows_v, 612.0), None);
    }

    #[test]
    fn tab_layout_near_left_margin_is_not_a_column() {
        // Guam-style TOC: "§ 100." at x=72, heading text at x=136.8 — the
        // second cluster is left of the split band, so no split.
        let mut runs = Vec::new();
        for i in 0..12 {
            let y = 700.0 - i as f32 * 12.0;
            runs.push(run(&format!("§ 10{i}."), 72.0, y, 11.0, 0));
            runs.push(run("Some Section Heading Here.", 136.8, y, 11.0, 0));
        }
        let rows_v = rows::assemble(&page(runs), 0);
        assert_eq!(detect_candidate(&rows_v, 612.0), None);
    }

    #[test]
    fn centered_heading_is_flagged() {
        let mut runs = vec![run("PART 2. OFFICE OF THE GOVERNOR", 216.6, 700.0, 10.0, 0)];
        for i in 1..5 {
            runs.push(run(
                "body text line that is long enough to reach toward the right margin",
                126.0,
                700.0 - i as f32 * 12.0,
                10.0,
                0,
            ));
        }
        let layout = reconstruct(&[page(runs)]);
        let lines: Vec<&Line> = layout.blocks.iter().flat_map(|b| &b.lines).collect();
        assert!(lines[0].centered, "heading should be centered");
        assert!(!lines[1].centered, "body must not be centered");
    }
}
