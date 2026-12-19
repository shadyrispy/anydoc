//! PDF via [pdf-inspector]: classification plus direct Markdown extraction.
//!
//! Unlike the other frontends, pdf-inspector emits Markdown itself, so PDFs
//! bypass the document model and the shared GFM writer.
//!
//! With local OCR enabled (fork addition) the whole document is assembled at
//! line level: text-layer pages and scanned pages both go through
//! [`crate::ocr::pdf`], so furniture and paragraphs across page breaks are
//! handled uniformly. The text-only path below is the fallback and what
//! callers get when OCR is off. There a document the classifier called
//! text-based keeps its readable pages and warns about the confirmed-OCR pages
//! instead of discarding everything (upstream #166); a document with no
//! whole-document markdown still errors naming the pages that need OCR.
//!
//! [pdf-inspector]: https://github.com/firecrawl/pdf-inspector

use crate::error::ConvertError;
use crate::shared::text::expand_ligatures;
use pdf_inspector::PdfError;

/// Runs `frontend` behind the parser panic boundary.
///
/// A dependency panic must not unwind out of the library and abort its host
/// (lopdf has shipped unwraps that abort on malformed inline images —
/// firecrawl/anydoc#189, fixed at this boundary by upstream PR #218). No
/// partial conversion state escapes this boundary, so catching here converts
/// the crash into an ordinary `Malformed` error. Ported from upstream
/// firecrawl/anydoc#218 (still unmerged there as of 2026-11-29).
///
/// Both format entry points — [`to_markdown`] (OCR plus its text-layer
/// fallback) and [`to_markdown_text_only`] — go through here, so `flow`'s
/// `None` path and the server's `text_only` requests share the same boundary.
fn catching_parser_panics(
    frontend: impl FnOnce() -> Result<String, ConvertError>,
) -> Result<String, ConvertError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(frontend)).unwrap_or_else(|payload| {
        let detail = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".to_string());
        log::warn!("pdf parser panicked: {detail}");
        Err(ConvertError::malformed(format!("PDF parser panicked during conversion: {detail}")))
    })
}

/// Converts PDF bytes to Markdown.
///
/// With local OCR enabled the whole document goes through the line-level
/// assembler (text-layer and scanned pages alike), so furniture and paragraphs
/// across page breaks are handled uniformly. The text-only path below stays as
/// the fallback, and is what callers get when OCR is off.
///
/// A dependency panic becomes `Malformed` instead of unwinding (see
/// [`catching_parser_panics`]).
pub fn to_markdown(bytes: &[u8]) -> Result<String, ConvertError> {
    catching_parser_panics(|| convert(bytes))
}

fn convert(bytes: &[u8]) -> Result<String, ConvertError> {
    if crate::ocr::enabled() {
        let options = crate::ocr::OcrOptions::from_env();
        match crate::ocr::pdf::to_markdown_bytes(bytes, &options) {
            Ok(markdown) => return Ok(markdown),
            Err(error) => {
                log::warn!("local OCR pipeline failed ({error}); using text-only extraction");
            }
        }
    }
    to_markdown_text_only(bytes)
}

/// Text-layer-only conversion through pdf-inspector, ignoring local OCR.
///
/// This is the path used when OCR is disabled, and the one `anydoc --serve`
/// takes for `text_only` requests; the document-assembly path lives in
/// [`to_markdown`]. Like that entry it runs behind
/// [`catching_parser_panics`], because pdf-inspector shares the same parser.
pub fn to_markdown_text_only(bytes: &[u8]) -> Result<String, ConvertError> {
    catching_parser_panics(|| extract_text_layer(bytes))
}

fn extract_text_layer(bytes: &[u8]) -> Result<String, ConvertError> {
    let result = pdf_inspector::process_pdf_mem(bytes).map_err(map_error)?;
    let mut markdown = result.markdown;
    // Upstream #166's yardstick: did the whole-document pass classify this as
    // a text document? Only then does one unreadable page degrade to a warning.
    let has_markdown = markdown.as_deref().is_some_and(|m| !m.trim().is_empty());
    if !result.pages_needing_ocr.is_empty() {
        // Detection samples content streams and over-reports short or
        // image-heavy text pages; extraction knows which of them yielded none.
        //
        // When the whole-document pass produced no markdown (Scanned or
        // ImageBased), review every page in one pass: it confirms which pages
        // really need OCR and recovers caption text the classifier missed, so
        // an image page with a short caption no longer errors (upstream #234).
        // Otherwise only the flagged pages need a look.
        let needs_full_markdown = !has_markdown;
        let flagged: Vec<u32> = result.pages_needing_ocr.iter().map(|page| page - 1).collect();
        let page_filter = (!needs_full_markdown).then_some(flagged.as_slice());
        let extracted =
            pdf_inspector::extract_pages_markdown_mem(bytes, page_filter).map_err(map_error)?;
        if !extracted.pages_needing_ocr.is_empty() {
            // Pages still yielding no text genuinely need OCR. A document the
            // classifier called text-based keeps its readable pages and warns
            // about the rest (upstream #166). A document with no whole-document
            // markdown keeps the typed error even when a stray page has text:
            // callers must see that OCR is needed, not a silently short result.
            if !has_markdown {
                return Err(ConvertError::NeedsOcr {
                    pages: extracted.pages_needing_ocr,
                    page_count: result.page_count,
                });
            }
            log::warn!(
                "{} of {} pages need OCR and were not extracted",
                extracted.pages_needing_ocr.len(),
                result.page_count
            );
        } else if needs_full_markdown {
            // Nothing needs OCR after all: the classifier misread caption
            // pages, so their per-page extraction is the document (#234).
            let joined = join_page_markdown(&extracted.pages);
            if !joined.trim().is_empty() {
                markdown = Some(joined);
            }
        }
    }
    if result.has_encoding_issues {
        log::warn!("broken font encodings detected; extracted text may be garbled");
    }
    match markdown {
        Some(markdown) if !markdown.trim().is_empty() => {
            let mut markdown = expand_ligatures(&markdown);
            if !markdown.ends_with('\n') {
                markdown.push('\n');
            }
            Ok(markdown)
        }
        _ => Err(ConvertError::Unsupported(format!(
            "PDF has no extractable text ({:?}, {} pages)",
            result.pdf_type, result.page_count
        ))),
    }
}

/// Joins per-page extraction results into one document, skipping pages that
/// yielded nothing so a blank page does not become an empty block.
fn join_page_markdown(pages: &[pdf_inspector::PageMarkdown]) -> String {
    pages
        .iter()
        .map(|page| page.markdown.trim())
        .filter(|markdown| !markdown.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn map_error(e: PdfError) -> ConvertError {
    match e {
        PdfError::Encrypted => ConvertError::Encrypted,
        PdfError::Io(e) => ConvertError::Io(e),
        PdfError::NotAPdf(detail) => ConvertError::malformed(format!("not a PDF: {detail}")),
        PdfError::InvalidStructure => ConvertError::malformed("invalid PDF structure"),
        PdfError::Parse(detail) => ConvertError::malformed(detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/tests/fixtures/pdf/{name}", env!("CARGO_MANIFEST_DIR")))
            .expect("fixture is checked in")
    }

    fn handmade_pdf(pages: &[&[u8]]) -> Vec<u8> {
        let n = pages.len();
        let mut objs: Vec<(usize, Vec<u8>)> = Vec::new();
        objs.push((1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()));
        let mut kids = String::new();
        for i in 0..n {
            if i > 0 {
                kids.push(' ');
            }
            let _ = write!(kids, "{} 0 R", 5 + 2 * i);
        }
        objs.push((2, format!("<< /Type /Pages /Kids [{kids}] /Count {n} >>").into_bytes()));
        objs.push((3, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()));
        objs.push((
            4,
            b"<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length 1 >>\nstream\n\x80\nendstream".to_vec(),
        ));
        for (i, content) in pages.iter().enumerate() {
            let page = 5 + 2 * i;
            let stream = 6 + 2 * i;
            objs.push((
                page,
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> /XObject << /Im1 4 0 R >> >> /Contents {stream} 0 R >>"
                )
                .into_bytes(),
            ));
            let mut s = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
            s.extend_from_slice(content);
            s.extend_from_slice(b"\nendstream");
            objs.push((stream, s));
        }

        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::with_capacity(objs.len());
        for (num, body) in &objs {
            offsets.push(out.len());
            out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes(),
        );
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objs.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    #[test]
    fn image_only_page_reports_needs_ocr() {
        // Upstream firecrawl/anydoc#234. The text-only path must keep naming
        // pages that truly need OCR, so callers can still route them.
        let pdf = handmade_pdf(&[b"q 468 0 0 648 72 72 cm /Im1 Do Q"]);
        assert!(matches!(
            to_markdown_text_only(&pdf),
            Err(ConvertError::NeedsOcr { pages, page_count: 1 }) if pages == vec![1]
        ));
    }

    #[test]
    fn image_with_short_caption_extracts_caption_markdown() {
        // Upstream firecrawl/anydoc#234: the image-only classification sampled
        // the content stream and missed the caption, which extraction finds.
        let pdf = handmade_pdf(&[
            b"q 468 0 0 648 72 72 cm /Im1 Do Q\nBT /F1 12 Tf 72 50 Td (Photo 1) Tj ET",
        ]);
        let md = to_markdown_text_only(&pdf).expect("caption text should be extracted");
        assert!(md.contains("Photo 1"), "unexpected markdown: {md:?}");
    }

    #[test]
    fn image_document_with_a_text_page_still_reports_the_ocr_pages() {
        // No whole-document markdown (Scanned/ImageBased), even though page 1
        // carries a caption. #166's warning downgrade is for documents the
        // classifier called text-based; here a page still needs OCR, so the
        // typed error stays and names it. Otherwise an OCR-failed caller would
        // get a short "success" instead of learning that OCR is required.
        let pdf = handmade_pdf(&[
            b"q 468 0 0 648 72 72 cm /Im1 Do Q\nBT /F1 12 Tf 72 50 Td (Photo 1) Tj ET",
            b"q 468 0 0 648 72 72 cm /Im1 Do Q",
        ]);
        match to_markdown_text_only(&pdf) {
            Err(ConvertError::NeedsOcr { pages, page_count }) => {
                assert_eq!((pages, page_count), (vec![2], 2), "the caption page is readable");
            }
            other => panic!("expected NeedsOcr naming page 2, got {other:?}"),
        }
    }

    #[test]
    fn text_document_with_one_undecodable_page_keeps_the_rest() {
        // Upstream firecrawl/anydoc#166: 7 readable pages plus one whose font
        // cannot be decoded. Dropping the document would lose the 7; count
        // blocks rather than substrings so a lost page cannot pass.
        let pdf = fixture("handmade-partial-ocr.pdf");
        let markdown = to_markdown_text_only(&pdf).expect("readable pages must convert");
        let readable_blocks = markdown
            .split("\n\n")
            .filter(|block| block.contains("substantial born digital text"))
            .count();
        assert_eq!(readable_blocks, 7, "all readable pages must survive: {markdown:?}");
    }
}
