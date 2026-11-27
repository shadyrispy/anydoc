//! OFD frontend: text pages keep the document model's Markdown, image pages go
//! through local OCR.
//!
//! Page-level split is what the format gives us: a page either carries text
//! objects, or it is a raster image (the common shape for scanned OFDs). Mixed
//! pages render their text first, then append the OCR of their images.

use std::path::Path;

use crate::model::Document;
use crate::ocr::{engine, text_layout, LocalOcr, OcrError, OcrOptions};

/// Converts an OFD file, OCR-ing image pages with the process-wide engine.
pub fn to_markdown(path: &Path, options: &OcrOptions) -> Result<String, OcrError> {
    let bytes = std::fs::read(path).map_err(|error| OcrError::Image(error.to_string()))?;
    let engine = engine::engine_for(options)?;
    to_markdown_with(engine.as_ref(), &bytes, options)
}

/// Same as [`to_markdown`] but with a caller-provided engine.
pub fn to_markdown_with(
    engine: &dyn LocalOcr,
    bytes: &[u8],
    options: &OcrOptions,
) -> Result<String, OcrError> {
    let pages = crate::formats::ofd::parse_pages(bytes)
        .map_err(|error| OcrError::Engine(format!("ofd: {error}")))?;
    let mut out = String::new();
    for page in pages {
        let mut page_markdown = render_page_text(&page.blocks);
        for asset in &page.assets {
            let image = qppocr::decode_bytes(&asset.bytes)
                .map_err(|error| OcrError::Image(format!("OFD page {}: {error}", page.index)))?;
            let mut lines = engine.recognize_rgb(image.w as u32, image.h as u32, &image.data)?;
            lines.retain(|line| line.confidence >= options.min_confidence);
            let markdown =
                text_layout::to_markdown(&lines, image.w as f32, image.h as f32);
            if !markdown.trim().is_empty() {
                if !page_markdown.is_empty() {
                    page_markdown.push_str("\n\n");
                }
                page_markdown.push_str(markdown.trim_end());
            }
        }
        let trimmed = page_markdown.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(trimmed);
    }
    if !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

/// Renders one page's blocks through the shared Markdown writer.
fn render_page_text(blocks: &[crate::model::Block]) -> String {
    if blocks.is_empty() {
        return String::new();
    }
    let document = Document {
        blocks: blocks.to_vec(),
        notes: Vec::new(),
        assets: Vec::new(),
    };
    crate::render::markdown::document_to_markdown(&document)
}