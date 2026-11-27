//! PDF hybrid: pages with a usable text layer keep pdf-inspector's Markdown;
//! pages the detector flags as needing OCR are rendered with pdfium, recognized
//! locally, and substituted page by page.

use std::path::Path;

use firecrawl_pdfium::{PixelFormat, Pdfium, RenderConfig};
use pdf_inspector::extract_pages_markdown_mem;

use crate::ocr::{LocalOcr, OcrError, OcrOptions};

/// Converts a PDF file, using local OCR for pages that lack a text layer.
pub fn to_markdown(path: &Path, options: &OcrOptions) -> Result<String, OcrError> {
    let bytes = std::fs::read(path).map_err(|error| OcrError::Image(error.to_string()))?;
    to_markdown_bytes(&bytes, options)
}

/// Converts PDF bytes, using local OCR for pages that lack a text layer.
pub fn to_markdown_bytes(bytes: &[u8], options: &OcrOptions) -> Result<String, OcrError> {
    let extraction = extract_pages_markdown_mem(bytes, None)
        .map_err(|error| OcrError::Engine(format!("pdf-inspector: {error}")))?;

    if extraction.pages_needing_ocr.is_empty() {
        return Ok(join_native(&extraction.pages));
    }

    let engine = crate::ocr::engine::engine_for(options)?;
    let pdfium = Pdfium::load().map_err(|error| OcrError::Engine(format!("pdfium: {error}")))?;
    let document = pdfium
        .load_document(bytes.to_vec(), None)
        .map_err(|error| OcrError::Engine(format!("pdfium: {error}")))?;

    let config = RenderConfig::new().dpi(options.dpi);
    let mut ocr_pages = std::collections::BTreeMap::new();
    for &page_number in &extraction.pages_needing_ocr {
        let index = (page_number as usize).saturating_sub(1);
        let page = document
            .page(index)
            .map_err(|error| OcrError::Engine(format!("pdfium page {}: {error}", page_number)))?;
        let rendered = page
            .render(&config)
            .map_err(|error| OcrError::Engine(format!("pdfium page {}: {error}", page_number)))?;
        let (width, height) = (rendered.width(), rendered.height());
        let rgb = to_rgb(rendered.pixels(), rendered.stride(), width, height, rendered.format());
        let lines = engine.recognize_rgb(width, height, &rgb)?;
        let lines: Vec<_> = lines
            .into_iter()
            .filter(|line| line.confidence >= options.min_confidence)
            .collect();
        ocr_pages.insert(
            page_number,
            crate::ocr::text_layout::to_markdown(&lines, width as f32, height as f32),
        );
    }

    let mut pages = Vec::with_capacity(extraction.pages.len());
    for page in &extraction.pages {
        let page_number = page.page + 1;
        match ocr_pages.remove(&page_number) {
            Some(markdown) => pages.push(markdown),
            None => pages.push(page.markdown.clone()),
        }
    }
    Ok(pages.join("\n\n"))
}

fn join_native(pages: &[pdf_inspector::PageMarkdown]) -> String {
    let mut out = String::new();
    for page in pages {
        let trimmed = page.markdown.trim();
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
    out
}

/// Normalizes a pdfium pixel buffer to packed RGB8.
fn to_rgb(pixels: &[u8], stride: usize, width: u32, height: u32, format: PixelFormat) -> Vec<u8> {
    let width = width as usize;
    let height = height as usize;
    let mut out = Vec::with_capacity(width * height * 3);
    match format {
        PixelFormat::Bgra8 | PixelFormat::Rgba8 => {
            let bgra = matches!(format, PixelFormat::Bgra8);
            for row in 0..height {
                let line = &pixels[row * stride..row * stride + width * 4];
                for chunk in line.chunks_exact(4) {
                    let (r, b) = if bgra {
                        (chunk[2], chunk[0])
                    } else {
                        (chunk[0], chunk[2])
                    };
                    out.extend_from_slice(&[r, chunk[1], b]);
                }
            }
        }
        PixelFormat::Bgr8 => {
            for row in 0..height {
                let line = &pixels[row * stride..row * stride + width * 3];
                for chunk in line.chunks_exact(3) {
                    out.extend_from_slice(&[chunk[2], chunk[1], chunk[0]]);
                }
            }
        }
        PixelFormat::Gray8 => {
            for row in 0..height {
                let line = &pixels[row * stride..row * stride + width];
                for &value in line {
                    out.extend_from_slice(&[value, value, value]);
                }
            }
        }
        other => {
            log::warn!("pdfium pixel format {other:?} not handled; rendering blank");
            out.resize(width * height * 3, 0);
        }
    }
    out
}