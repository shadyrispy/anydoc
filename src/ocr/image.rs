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
use crate::ocr::timing::millis;
use crate::ocr::{OcrError, OcrLine, OcrOptions};

/// Converts one image file to Markdown.
pub fn to_markdown(path: &Path, options: &OcrOptions) -> Result<String, OcrError> {
    let engine = engine::engine_for(options)?;
    render(engine.as_ref(), path, options)
}

/// Same as [`to_markdown`] but with a caller-provided engine.
pub fn to_markdown_with(
    engine: &dyn LocalOcr,
    path: &Path,
    options: &OcrOptions,
) -> Result<String, OcrError> {
    render(engine, path, options)
}

/// Recognizes one image and returns its pixel size with the lines.
pub fn lines_for(
    engine: &dyn LocalOcr,
    path: &Path,
    options: &OcrOptions,
) -> Result<(u32, u32, Vec<OcrLine>), OcrError> {
    let bytes = std::fs::read(path)
        .map_err(|error| OcrError::Image(format!("{}: {error}", path.display())))?;
    recognize_bytes(engine, &bytes, options, &path.display().to_string())
}

/// Decodes `path`, recognizes it with `engine` (turning and recovering missed
/// rows), and lays the lines out.
fn render(engine: &dyn LocalOcr, path: &Path, options: &OcrOptions) -> Result<String, OcrError> {
    let bytes = std::fs::read(path)
        .map_err(|error| OcrError::Image(format!("{}: {error}", path.display())))?;
    let (width, height, lines) =
        recognize_bytes(engine, &bytes, options, &path.display().to_string())?;
    Ok(assemble::assemble_page_with_options(
        lines,
        width as f32,
        height as f32,
        options.strip_furniture,
        options.merge_cross_page,
        options.strip_page_numbers,
    ))
}

/// Recognizes one encoded image (turning rotated pages and recovering missed
/// rows) and applies the confidence floor; with `options.timing`, logs the
/// wall time under `label`.
fn recognize_bytes(
    engine: &dyn LocalOcr,
    bytes: &[u8],
    options: &OcrOptions,
    label: &str,
) -> Result<(u32, u32, Vec<OcrLine>), OcrError> {
    let started = std::time::Instant::now();
    let image = qppocr::decode_bytes(bytes)
        .map_err(|error| OcrError::Image(format!("{}: {error}", label)))?;
    let (width, height, lines, timings) = if options.timing {
        let (width, height, lines, timings) = crate::ocr::recognize_page_upright_timed(
            engine,
            image.w as u32,
            image.h as u32,
            &image.data,
        )?;
        (width, height, lines, Some(timings))
    } else {
        let (width, height, lines) = crate::ocr::recognize_page_upright(
            engine,
            image.w as u32,
            image.h as u32,
            &image.data,
        )?;
        (width, height, lines, None)
    };
    let lines: Vec<OcrLine> =
        lines.into_iter().filter(|line| line.confidence >= options.min_confidence).collect();
    if options.timing {
        let wall = millis(started.elapsed());
        match timings {
            Some(timings) => {
                log::info!("OCR timing {label}: {} wall={wall:.2}ms", timings.describe())
            }
            None => log::info!("OCR timing {label}: {wall:.2}ms"),
        }
    }
    Ok((width, height, lines))
}
