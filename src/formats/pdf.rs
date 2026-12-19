//! PDF via [pdf-inspector]: classification plus direct Markdown extraction.
//!
//! Unlike the other frontends, pdf-inspector emits Markdown itself, so PDFs
//! bypass the document model and the shared GFM writer.
//!
//! With local OCR enabled (fork addition) the whole document is assembled at
//! line level: text-layer pages and scanned pages both go through
//! [`crate::ocr::pdf`], so furniture and paragraphs across page breaks are
//! handled uniformly. The text-only path below is the fallback and what
//! callers get when OCR is off; a document with scanned pages only errors
//! there, naming the pages that yielded no text.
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
    if !result.pages_needing_ocr.is_empty() {
        // Detection samples content streams and over-reports short or
        // image-heavy text pages; extraction knows which of them yielded none.
        let flagged: Vec<u32> = result.pages_needing_ocr.iter().map(|page| page - 1).collect();
        let pages = pdf_inspector::extract_pages_markdown_mem(bytes, Some(&flagged))
            .map_err(map_error)?
            .pages_needing_ocr;
        if !pages.is_empty() {
            return Err(ConvertError::NeedsOcr { pages, page_count: result.page_count });
        }
    }
    if result.has_encoding_issues {
        log::warn!("broken font encodings detected; extracted text may be garbled");
    }
    match result.markdown {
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

fn map_error(e: PdfError) -> ConvertError {
    match e {
        PdfError::Encrypted => ConvertError::Encrypted,
        PdfError::Io(e) => ConvertError::Io(e),
        PdfError::NotAPdf(detail) => ConvertError::malformed(format!("not a PDF: {detail}")),
        PdfError::InvalidStructure => ConvertError::malformed("invalid PDF structure"),
        PdfError::Parse(detail) => ConvertError::malformed(detail),
    }
}
