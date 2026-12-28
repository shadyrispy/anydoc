//! OFD frontend: every page becomes one line set for the shared assembler.
//!
//! This mirrors the PDF path (`crate::ocr::pdf`): a page is either text or
//! scanned, never both. A text page contributes its text layer and ignores
//! decorative images (seals, logos); a scanned page contributes OCR of every
//! image placed on it, mapped from image pixels into page points so that
//! multi-image pages share the document's coordinate system. Furniture,
//! columns and page-break stitching then run once over the whole document.

use std::path::Path;

use crate::ocr::timing::millis;
use crate::ocr::{LocalOcr, OcrError, OcrOptions, assemble, engine};

/// Converts an OFD file, OCR-ing scanned pages with the process-wide engine.
pub fn to_markdown(path: &Path, options: &OcrOptions) -> Result<String, OcrError> {
    let bytes = std::fs::read(path).map_err(|error| OcrError::Image(error.to_string()))?;
    let engine = engine::engine_for(options)?;
    to_markdown_with(engine.as_ref(), &bytes, options)
}

/// Converts OFD bytes with the process-wide OCR engine.
pub fn to_markdown_bytes(bytes: &[u8], options: &OcrOptions) -> Result<String, OcrError> {
    let engine = engine::engine_for(options)?;
    to_markdown_with(engine.as_ref(), bytes, options)
}

/// Same as [`to_markdown`] but with a caller-provided engine.
pub fn to_markdown_with(
    engine: &dyn LocalOcr,
    bytes: &[u8],
    options: &OcrOptions,
) -> Result<String, OcrError> {
    let pages = crate::formats::ofd::parse_pages(bytes)
        .map_err(|error| OcrError::Engine(format!("ofd: {error}")))?;
    let scale = crate::formats::ofd::MM_TO_PT as f32;

    let mut page_lines: Vec<assemble::PageLines> = Vec::with_capacity(pages.len());
    for page in &pages {
        let number = page.index + 1;
        let (width, height) = crate::formats::ofd::page_points(page);

        // A page with a text layer keeps it; decorative images are ignored,
        // exactly like a PDF page with a text layer.
        if !page.lines.is_empty() || page.images.is_empty() {
            page_lines.push(assemble::PageLines {
                number,
                width,
                height,
                lines: page.lines.clone(),
            });
            continue;
        }

        let mut lines = Vec::new();
        for (placement_index, placement) in page.images.iter().enumerate() {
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
            let started = std::time::Instant::now();
            let (mut recognized, mut timings) = if options.timing {
                let (lines, timings) =
                    engine.recognize_rgb_timed(image.w as u32, image.h as u32, &image.data)?;
                (lines, Some(timings))
            } else {
                (engine.recognize_rgb(image.w as u32, image.h as u32, &image.data)?, None)
            };
            recognized.retain(|line| line.confidence >= options.min_confidence);
            for mut line in recognized {
                // Image pixels → page millimetres → page points.
                line.quad = map_quad(line.quad, image.w as f32, image.h as f32, placement.quad);
                for point in &mut line.quad {
                    point[0] *= scale;
                    point[1] *= scale;
                }
                lines.push(line);
            }
            if let Some(timings) = timings.as_mut() {
                let total = millis(started.elapsed());
                let ocr_ms = timings.ocr_ms;
                *timings = timings.with_post(total - ocr_ms);
                log::info!(
                    "OCR timing page {number} image {}: {}",
                    placement_index + 1,
                    timings.describe()
                );
            }
        }
        page_lines.push(assemble::PageLines { number, width, height, lines });
    }

    // One pass over the whole document: text and scanned pages share the
    // furniture, cross-page and column logic. `--keep-furniture` must reach
    // this frontend too, not just images and PDFs.
    Ok(assemble::join_pages(assemble::assemble_with_options(
        &page_lines,
        options.strip_furniture,
        options.merge_cross_page,
        options.strip_page_numbers,
    )))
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
