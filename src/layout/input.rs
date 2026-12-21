//! Positioned text input shared by every frontend.
//!
//! These are the only types the layout pipeline needs from a document
//! frontend: a page's size and its text runs, all in page points with the
//! origin bottom-left. PDF extraction, OFD pages and OCR boxes are normalized
//! to this shape by their frontends.

use serde::Serialize;

/// Where a run's text came from, which decides how it may be cleaned:
/// text-layer spacing and punctuation are the document's own, while OCR
/// output is an estimate that needs normalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub enum TextSource {
    /// The document's own text layer (PDF text, OFD text objects).
    #[default]
    TextLayer,
    /// Machine recognition of pixels.
    Ocr,
}

/// One run of text as placed on a page: contiguous glyphs sharing position
/// and style. The atom the layout pipeline works from.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TextRun {
    /// The run's text, decoded to Unicode.
    pub text: String,
    /// Page-space bounding box, points, origin bottom-left: (x0, y0, x1, y1).
    pub bbox: (f32, f32, f32, f32),
    /// Effective (rendered) font size in points, when the frontend knows it.
    pub font_size: f32,
    /// Bold flag. Backend-dependent.
    pub bold: bool,
    /// Italic flag. Backend-dependent.
    pub italic: bool,
    /// Font name, when the backend exposes it.
    pub font: Option<String>,
    /// 0-based page index this run belongs to.
    pub page: usize,
    /// Text origin, which rules out cleanup meant for recognition noise.
    pub source: TextSource,
    /// Text-layer fill colour (RGB), when the frontend exposes it.
    pub fill_color: Option<[u8; 3]>,
    /// Text-layer fill alpha, page-level when the frontend knows the page uses
    /// transparency. `None` when unknown or opaque.
    pub alpha: Option<f32>,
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
