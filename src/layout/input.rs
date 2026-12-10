//! Positioned text input shared by every frontend.
//!
//! These are the only types the layout pipeline needs from a document
//! frontend: a page's size and its text runs, all in page points with the
//! origin bottom-left. PDF extraction, OFD pages and OCR boxes are normalized
//! to this shape by their frontends.

use serde::Serialize;

/// One run of text as placed on a page: contiguous glyphs sharing position
/// and style. The atom the layout pipeline works from.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TextRun {
    /// The run's text, decoded to Unicode.
    pub text: String,
    /// Page-space bounding box, points, origin bottom-left: (x0, y0, x1, y1).
    pub bbox: (f32, f32, f32, f32),
    /// Effective (rendered) font size in points.
    pub font_size: f32,
    /// Bold flag. Backend-dependent.
    pub bold: bool,
    /// Italic flag. Backend-dependent.
    pub italic: bool,
    /// Font name, when the backend exposes it.
    pub font: Option<String>,
    /// 0-based page index this run belongs to.
    pub page: usize,
}

/// A page's dimensions plus every run on it, in source (not reading) order.
#[derive(Debug, Clone, Serialize)]
pub struct PageRuns {
    /// Page width in points.
    pub width: f32,
    /// Page height in points.
    pub height: f32,
    /// Every text run on the page, in the order the frontend emits them.
    pub runs: Vec<TextRun>,
}
