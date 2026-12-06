//! OFD frontend: text pages keep the document model's Markdown; scanned pages
//! OCR every image placed on the page and feed one page-level line set into the
//! shared document assembler.
//!
//! This mirrors the PDF path (`crate::ocr::pdf`): a page is either text or
//! scanned, never both. Text pages keep their text and ignore decorative
//! images (seals, logos); scanned pages replace their empty text with OCR of
//! the page's images, mapped from image pixels into page millimetres so that
//! multi-image pages share one coordinate system with the rest of the document.

use std::collections::BTreeMap;
use std::path::Path;

use crate::formats::ofd::PageAssets;
use crate::model::Document;
use crate::ocr::{LocalOcr, OcrError, OcrOptions, assemble, engine};

/// Converts an OFD file, OCR-ing scanned pages with the process-wide engine.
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

    // One slot per page, in page order. Text pages keep their Markdown;
    // scanned pages start empty and receive the assembled OCR below.
    let mut page_text: Vec<String> = Vec::with_capacity(pages.len());
    let mut scanned: Vec<assemble::PageLines> = Vec::new();

    for page in &pages {
        let number = page.index + 1;
        let text = render_page_text(&page.blocks);
        // A page with text keeps it; decorative images are ignored, exactly
        // like a PDF page with a text layer.
        if !text.trim().is_empty() || page.images.is_empty() {
            page_text.push(text);
            continue;
        }

        let (width, height) = page_size(page);
        let mut lines = Vec::new();
        for placement in &page.images {
            let Some(asset) = page.assets.get(placement.asset) else {
                continue;
            };
            let image = match qppocr::decode_bytes(&asset.bytes) {
                Ok(image) => image,
                Err(error) => {
                    // One unreadable image must not fail the document; the PDF
                    // path likewise keeps going when a page render still works.
                    log::warn!("OFD page {number}: image decode failed ({error}); skipping");
                    continue;
                }
            };
            let mut recognized =
                engine.recognize_rgb(image.w as u32, image.h as u32, &image.data)?;
            recognized.retain(|line| line.confidence >= options.min_confidence);
            for mut line in recognized {
                line.quad = map_quad(line.quad, image.w as f32, image.h as f32, placement.quad);
                lines.push(line);
            }
        }

        page_text.push(String::new());
        if !lines.is_empty() {
            scanned.push(assemble::PageLines { number, width, height, lines });
        }
    }

    // Every scanned page is a line-level page, so the whole document goes
    // through the same furniture / cross-page / column pipeline as PDF OCR.
    let mut ocr_text: BTreeMap<u32, String> = BTreeMap::new();
    for run in consecutive_runs(&scanned) {
        for (number, markdown) in assemble::assemble(run) {
            ocr_text.insert(number, markdown);
        }
    }
    for (number, markdown) in ocr_text {
        if let Some(slot) = page_text.get_mut(number.saturating_sub(1) as usize) {
            *slot = markdown;
        }
    }

    let mut out = String::new();
    for markdown in page_text {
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

/// Physical page size in millimetres, falling back to the union of image
/// placements (and finally to A4 in points) when the page declares no box.
fn page_size(page: &PageAssets) -> (f32, f32) {
    if page.width_mm > 0.0 && page.height_mm > 0.0 {
        return (page.width_mm as f32, page.height_mm as f32);
    }
    let mut width: f64 = 0.0;
    let mut height: f64 = 0.0;
    for placement in &page.images {
        for [x, y] in placement.quad {
            width = width.max(x);
            height = height.max(y);
        }
    }
    if width > 0.0 && height > 0.0 { (width as f32, height as f32) } else { (595.0, 842.0) }
}

/// Maps an OCR line's quad from image pixels into the page-space quad of the
/// placed image, using bilinear interpolation so rotated/skewed placements are
/// handled without a full raster resample.
fn map_quad(
    quad: [[f32; 2]; 4],
    image_width: f32,
    image_height: f32,
    dst: [[f64; 2]; 4],
) -> [[f32; 2]; 4] {
    let width = image_width.max(1.0);
    let height = image_height.max(1.0);
    let map = |[px, py]: [f32; 2]| {
        let u = (px / width).clamp(0.0, 1.0) as f64;
        let v = (py / height).clamp(0.0, 1.0) as f64;
        let top = [dst[0][0] * (1.0 - u) + dst[1][0] * u, dst[0][1] * (1.0 - u) + dst[1][1] * u];
        let bottom = [dst[3][0] * (1.0 - u) + dst[2][0] * u, dst[3][1] * (1.0 - u) + dst[2][1] * u];
        [(top[0] * (1.0 - v) + bottom[0] * v) as f32, (top[1] * (1.0 - v) + bottom[1] * v) as f32]
    };
    [map(quad[0]), map(quad[1]), map(quad[2]), map(quad[3])]
}

/// Splits pages into maximal runs of consecutive page numbers.
fn consecutive_runs(pages: &[assemble::PageLines]) -> Vec<&[assemble::PageLines]> {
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
    let document = Document { blocks: blocks.to_vec(), notes: Vec::new(), assets: Vec::new() };
    let markdown = crate::render::markdown::document_to_markdown(&document);
    // 源文档里括号常是半角（生产方版式决定），中文语境下统一还原为
    // 全角，与 OCR 通路的标点行为一致（restore 的配对判断在整篇上做）。
    crate::ocr::assemble::restore_cjk_punct(&markdown)
}

#[cfg(test)]
mod tests {
    use super::map_quad;

    #[test]
    fn map_quad_maps_pixels_into_the_placed_rectangle() {
        let dst = [[10.0, 20.0], [110.0, 20.0], [110.0, 70.0], [10.0, 70.0]];
        let quad = [[0.0, 0.0], [100.0, 0.0], [100.0, 50.0], [0.0, 50.0]];
        let mapped = map_quad(quad, 100.0, 50.0, dst);
        assert_eq!(mapped, [[10.0, 20.0], [110.0, 20.0], [110.0, 70.0], [10.0, 70.0]]);
    }

    #[test]
    fn map_quad_interpolates_intermediate_points() {
        let dst = [[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0]];
        let quad = [[50.0, 25.0], [100.0, 25.0], [100.0, 75.0], [50.0, 75.0]];
        let mapped = map_quad(quad, 100.0, 100.0, dst);
        assert_eq!(mapped[0], [50.0, 25.0]);
        assert_eq!(mapped[1], [100.0, 25.0]);
        assert_eq!(mapped[2], [100.0, 75.0]);
        assert_eq!(mapped[3], [50.0, 75.0]);
    }
}
