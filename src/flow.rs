//! One Markdown entry for the line-based formats (PDF and OFD).
//!
//! Both formats produce positioned text, go through the shared layout
//! pipeline in [`crate::layout`], and are assembled by
//! [`crate::ocr::assemble`]; this module is the only place that decides
//! between the text-layer and OCR frontends for them.

use crate::error::ConvertError;
use crate::ocr::OcrOptions;
use crate::Format;

/// Converts a line-based format to Markdown.
///
/// `ocr` selects the frontend: `Some(options)` recognizes scanned pages
/// (falling back to the text layer when recognition fails); `None` reads the
/// text layer only and never initializes an OCR engine, whatever the
/// process-wide `ANYDOC_OCR` switch says.
pub fn to_markdown(
    bytes: &[u8],
    format: Format,
    ocr: Option<&OcrOptions>,
) -> Result<String, ConvertError> {
    match (format, ocr) {
        (Format::Pdf, Some(options)) => match crate::ocr::pdf::to_markdown_bytes(bytes, options) {
            Ok(markdown) => Ok(markdown),
            Err(ocr_error) => {
                log::warn!("local OCR pipeline failed ({ocr_error}); using text-only extraction");
                // A text-layer failure must not hide the OCR root cause. The
                // fallback must not consult the process-wide switch either, or
                // it would run OCR a second time.
                crate::formats::pdf::to_markdown_text_only(bytes).map_err(|text_error| {
                    ConvertError::Unsupported(format!(
                        "local OCR pipeline failed ({ocr_error}); \
                         text-only extraction failed ({text_error})"
                    ))
                })
            }
        },
        (Format::Pdf, None) => crate::formats::pdf::to_markdown_text_only(bytes),
        (Format::Ofd, Some(options)) => {
            match crate::ocr::ofd::to_markdown_bytes(bytes, options) {
                Ok(markdown) => Ok(markdown),
                Err(ocr_error) => {
                    log::warn!("OFD OCR failed ({ocr_error}); using the text layer only");
                    crate::formats::ofd::to_markdown(bytes).map_err(|text_error| {
                        ConvertError::Unsupported(format!(
                            "OFD OCR failed ({ocr_error}); text-layer extraction failed \
                             ({text_error})"
                        ))
                    })
                }
            }
        }
        (Format::Ofd, None) => crate::formats::ofd::to_markdown(bytes),
        _ => Err(ConvertError::Unsupported(format!(
            "{format:?} is not a line-based format"
        ))),
    }
}
