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

use crate::ocr::OcrLine;

/// Renders recognized lines as Markdown.
pub fn to_markdown(lines: &[OcrLine], page_width: f32, page_height: f32) -> String {
    let _ = (lines, page_width, page_height);
    unimplemented!("text_layout::to_markdown is implemented by the OCR-core task")
}