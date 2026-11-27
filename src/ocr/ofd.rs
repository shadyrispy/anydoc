//! OFD frontend: text pages keep the document model's Markdown, image pages go
//! through local OCR.
//!
//! Page-level split is what the format gives us: a page either carries text
//! objects, or it is a raster image (the common shape for scanned OFDs). Mixed
//! pages render their text first, then append the OCR of their images.

use std::path::Path;

use crate::model::Document;
use crate::ocr::{engine, LocalOcr, OcrError, OcrOptions};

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

    // Text pages keep the document model's Markdown.
    let mut page_text: Vec<(u32, String)> = pages
        .iter()
        .map(|page| (page.index + 1, render_page_text(&page.blocks)))
        .collect();

    // Image pages go through local OCR. A page with exactly one image can join
    // the document-level pipeline (furniture, cross-page flow); a page with
    // several images keeps each image's own layout, because their coordinate
    // systems differ.
    let mut recognized: Vec<crate::ocr::assemble::PageLines> = Vec::new();
    let mut standalone: Vec<(usize, String)> = Vec::new();
    for (position, page) in pages.iter().enumerate() {
        if page.assets.is_empty() {
            continue;
        }
        if page.assets.len() > 1 {
            let mut text = String::new();
            for asset in &page.assets {
                let image = qppocr::decode_bytes(&asset.bytes)
                    .map_err(|error| OcrError::Image(format!("OFD page {}: {error}", page.index)))?;
                let mut lines = engine.recognize_rgb(image.w as u32, image.h as u32, &image.data)?;
                lines.retain(|line| line.confidence >= options.min_confidence);
                let markdown = crate::ocr::text_layout::to_markdown(
                    &lines,
                    image.w as f32,
                    image.h as f32,
                );
                if !markdown.trim().is_empty() {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(markdown.trim_end());
                }
            }
            standalone.push((position, text));
            continue;
        }
        let asset = &page.assets[0];
        let image = qppocr::decode_bytes(&asset.bytes)
            .map_err(|error| OcrError::Image(format!("OFD page {}: {error}", page.index)))?;
        let mut lines = engine.recognize_rgb(image.w as u32, image.h as u32, &image.data)?;
        lines.retain(|line| line.confidence >= options.min_confidence);
        recognized.push(crate::ocr::assemble::PageLines {
            number: page.index + 1,
            width: image.w as f32,
            height: image.h as f32,
            lines,
        });
    }
    let mut ocr_text: std::collections::BTreeMap<u32, String> = std::collections::BTreeMap::new();
    for run in consecutive_runs(&recognized) {
        for (number, markdown) in crate::ocr::assemble::assemble(run) {
            ocr_text.insert(number, markdown);
        }
    }
    for (number, markdown) in ocr_text {
        if let Some(slot) = page_text.iter_mut().find(|(page, _)| *page == number) {
            if !markdown.trim().is_empty() {
                if !slot.1.trim().is_empty() {
                    slot.1.push_str("\n\n");
                }
                slot.1.push_str(markdown.trim_end());
            }
        }
    }
    for (position, markdown) in standalone {
        if !markdown.trim().is_empty() {
            let slot = &mut page_text[position].1;
            if !slot.trim().is_empty() {
                slot.push_str("\n\n");
            }
            slot.push_str(markdown.trim_end());
        }
    }

    let mut out = String::new();
    for (_, markdown) in page_text {
        let trimmed = markdown.trim();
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

/// Splits pages into maximal runs of consecutive page numbers.
fn consecutive_runs(pages: &[crate::ocr::assemble::PageLines]) -> Vec<&[crate::ocr::assemble::PageLines]> {
    let mut runs = Vec::new();
    let mut start = 0usize;
    for index in 1..pages.len() {
        if pages[index].number != pages[index - 1].number + 1 {
            runs.push(&pages[start..index]);
            start = index;
        }
    }
    if start < pages.len() {
        runs.push(&pages[start..]);
    }
    runs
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