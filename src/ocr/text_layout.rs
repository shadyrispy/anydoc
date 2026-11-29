//! Line-first text layout: one detection box is one output line.
//!
//! Rules (validated on four real image-only OFD certificates):
//! 1. find a vertical gutter in the x projection (mid-page, crossed by few lines);
//! 2. assign lines to columns by center x, sort by y inside a column;
//! 3. group y-overlapping lines into row bands, sort by x inside a band;
//! 4. emit one line per band, `\t` between far-apart items;
//! 5. one blank line between columns.
//!
//! No paragraph merging and no heading inference: without a layout model both
//! were measured to hurt on form-like pages.

use std::cmp::Ordering;

use crate::ocr::OcrLine;

/// Renders recognized lines as Markdown.
///
/// `page_width` bounds where a column gutter may sit; `page_height` is part of
/// the frontend seam but the rules above need only widths.
pub fn to_markdown(lines: &[OcrLine], page_width: f32, page_height: f32) -> String {
    // Kept in the signature for the image frontend; vertical position comes
    // from the quads themselves.
    let _ = page_height;

    let lines: Vec<&OcrLine> = lines.iter().filter(|line| !line.text.trim().is_empty()).collect();
    if lines.is_empty() {
        return String::new();
    }
    let height = median_height(&lines);

    let mut blocks: Vec<String> = Vec::new();
    match gutter(&lines, page_width) {
        Some(split) => {
            let mut left: Vec<&OcrLine> = Vec::new();
            let mut right: Vec<&OcrLine> = Vec::new();
            for line in &lines {
                if center_x(line) < split {
                    left.push(line);
                } else {
                    right.push(line);
                }
            }
            for mut column in [left, right] {
                if !column.is_empty() {
                    blocks.push(column_rows(&mut column, height));
                }
            }
        }
        None => {
            let mut column = lines.clone();
            blocks.push(column_rows(&mut column, height));
        }
    }
    if blocks.is_empty() {
        return String::new();
    }
    let mut markdown = blocks.join("\n\n");
    markdown.push('\n');
    markdown
}

/// Finds the column gutter: the widest gap between adjacent quad x values
/// whose midpoint lies in the middle half of the page and that few lines cross.
/// Column gutter of a page, when one exists.
///
/// The assembler uses this to tell form pages (columns must be preserved) from
/// prose pages (which go through the paragraph-flow pipeline).
pub fn column_split(lines: &[OcrLine], page_width: f32) -> Option<f32> {
    let lines: Vec<&OcrLine> = lines.iter().filter(|line| !line.text.trim().is_empty()).collect();
    if lines.is_empty() {
        return None;
    }
    gutter(&lines, page_width)
}

/// 上限保护：gutter 对每条候选缝隙重扫全部行（O(n²)）。真实页面的文本行
/// 只有几十到几百条；超过上限的对抗输入直接按单栏处理，别让它把 serve
/// worker 拖住（catch_unwind 接不住"没有 panic 只是慢"的工作量）。
const MAX_GUTTER_LINES: usize = 2_000;

fn gutter(lines: &[&OcrLine], page_width: f32) -> Option<f32> {
    if lines.len() > MAX_GUTTER_LINES {
        return None;
    }
    let mut xs: Vec<f32> =
        lines.iter().flat_map(|line| line.quad.iter().map(|point| point[0])).collect();
    xs.sort_by(|a, b| cmp(*a, *b));

    let low = 0.25 * page_width;
    let high = 0.75 * page_width;
    let tolerated = 0.10 * lines.len() as f32;
    let mut best: Option<(f32, f32)> = None;
    for pair in xs.windows(2) {
        let (left, right) = (pair[0], pair[1]);
        let mid = 0.5 * (left + right);
        if mid < low || mid > high {
            continue;
        }
        let crossing = lines
            .iter()
            .filter(|line| {
                let (x0, x1) = x_range(line);
                x0 < mid && mid < x1
            })
            .count();
        if crossing as f32 > tolerated {
            continue;
        }
        let gap = right - left;
        if best.is_none_or(|(best_gap, _)| gap > best_gap) {
            best = Some((gap, mid));
        }
    }
    best.map(|(_, mid)| mid)
}

/// Renders one column: rows sorted by y, split into row bands, one line per
/// band.
fn column_rows(column: &mut [&OcrLine], height: f32) -> String {
    column.sort_by(|a, b| cmp(y0(a), y0(b)).then_with(|| cmp(x0(a), x0(b))));

    let mut rows: Vec<String> = Vec::new();
    let mut band: Vec<&OcrLine> = Vec::new();
    let mut previous_y = 0.0;
    for line in column {
        // A line that starts well below the previous one begins a new band;
        // otherwise it shares the band (cells, a title with its subtitle).
        if !band.is_empty() && y0(line) > previous_y + 0.5 * height {
            let mut finished = std::mem::take(&mut band);
            rows.push(render_band(&mut finished, height));
        }
        previous_y = y0(line);
        band.push(line);
    }
    if !band.is_empty() {
        rows.push(render_band(&mut band, height));
    }
    rows.join("\n")
}

/// Renders one row band left to right, `\t` between far-apart cells.
fn render_band(band: &mut [&OcrLine], height: f32) -> String {
    band.sort_by(|a, b| cmp(x0(a), x0(b)));

    let mut row = String::new();
    let mut previous_x1: Option<f32> = None;
    for line in band {
        if let Some(previous) = previous_x1 {
            let (x0, _) = x_range(line);
            let separator = if x0 - previous > 4.0 * height { '\t' } else { ' ' };
            row.push(separator);
        }
        row.push_str(&line.text);
        previous_x1 = Some(x_range(line).1);
    }
    row
}

/// Median line height, floored at 1.0 so a page of degenerate quads still
/// produces finite thresholds.
fn median_height(lines: &[&OcrLine]) -> f32 {
    let mut heights: Vec<f32> = lines
        .iter()
        .map(|line| {
            let (y0, y1) = y_range(line);
            y1 - y0
        })
        .collect();
    heights.sort_by(|a, b| cmp(*a, *b));
    let count = heights.len();
    let median = if count % 2 == 1 {
        heights[count / 2]
    } else {
        0.5 * (heights[count / 2 - 1] + heights[count / 2])
    };
    median.max(1.0)
}

/// Horizontal extent of a quad.
fn x_range(line: &OcrLine) -> (f32, f32) {
    min_max(line.quad.iter().map(|point| point[0]))
}

/// Vertical extent of a quad.
fn y_range(line: &OcrLine) -> (f32, f32) {
    min_max(line.quad.iter().map(|point| point[1]))
}

/// Top edge of a quad.
fn y0(line: &OcrLine) -> f32 {
    y_range(line).0
}

/// Left edge of a quad.
fn x0(line: &OcrLine) -> f32 {
    x_range(line).0
}

/// Horizontal center of a quad.
fn center_x(line: &OcrLine) -> f32 {
    let sum: f32 = line.quad.iter().map(|point| point[0]).sum();
    sum / line.quad.len() as f32
}

/// Minimum and maximum of an iterator of coordinates.
fn min_max(values: impl Iterator<Item = f32>) -> (f32, f32) {
    let mut min = f32::INFINITY;
    let mut max = f32::NEG_INFINITY;
    for value in values {
        min = min.min(value);
        max = max.max(value);
    }
    (min, max)
}

/// Total order for pixel coordinates; NaN sorts as equal.
fn cmp(a: f32, b: f32) -> Ordering {
    a.partial_cmp(&b).unwrap_or(Ordering::Equal)
}
