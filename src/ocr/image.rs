//! Single-image frontend: decode → recognize → shared assembly.
//!
//! The recognized lines go through [`crate::ocr::assemble`] like every other
//! OCR frontend, so a lone image gets the same paragraph flow, running-head and
//! folio removal, and watermark filtering as a scanned PDF page. The old
//! direct [`crate::ocr::text_layout`] call is gone: that layout is the form
//! path inside the assembler, not a separate output.

use std::path::Path;

use crate::ocr::assemble;
use crate::ocr::engine::{self, LocalOcr};
use crate::ocr::{OcrError, OcrLine, OcrOptions};

/// Converts one image file to Markdown.
pub fn to_markdown(path: &Path, options: &OcrOptions) -> Result<String, OcrError> {
    let (width, height) = dimensions(path)?;
    let engine = engine::engine_for(options)?;
    render(engine.as_ref(), path, width, height, options)
}

/// Same as [`to_markdown`] but with a caller-provided engine.
pub fn to_markdown_with(
    engine: &dyn LocalOcr,
    path: &Path,
    options: &OcrOptions,
) -> Result<String, OcrError> {
    let (width, height) = dimensions(path)?;
    render(engine, path, width, height, options)
}

/// Recognizes one image and returns its pixel size with the lines.
pub fn lines_for(
    engine: &dyn LocalOcr,
    path: &Path,
    options: &OcrOptions,
) -> Result<(u32, u32, Vec<OcrLine>), OcrError> {
    let (width, height) = dimensions(path)?;
    let bytes = std::fs::read(path)
        .map_err(|error| OcrError::Image(format!("{}: {error}", path.display())))?;
    let lines: Vec<OcrLine> = engine
        .recognize(&bytes)?
        .into_iter()
        .filter(|line| line.confidence >= options.min_confidence)
        .collect();
    Ok((width, height, lines))
}

/// Reads the pixel dimensions from the image header without decoding it.
fn dimensions(path: &Path) -> Result<(u32, u32), OcrError> {
    qppocr::probe_dimensions(path)
        .map_err(|error| OcrError::Image(format!("{}: {error}", path.display())))
}

/// Decodes `path`, recognizes it with `engine`, and lays the lines out.
fn render(
    engine: &dyn LocalOcr,
    path: &Path,
    width: u32,
    height: u32,
    options: &OcrOptions,
) -> Result<String, OcrError> {
    let bytes = std::fs::read(path)
        .map_err(|error| OcrError::Image(format!("{}: {error}", path.display())))?;
    let lines: Vec<OcrLine> = engine
        .recognize(&bytes)?
        .into_iter()
        .filter(|line| line.confidence >= options.min_confidence)
        .collect();
    Ok(assemble::assemble_page(lines, width as f32, height as f32, options.strip_furniture))
}
