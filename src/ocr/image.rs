//! Single-image frontend: decode → recognize → layout.

use std::path::Path;

use crate::ocr::{OcrError, OcrOptions};

/// Converts one image file to Markdown.
pub fn to_markdown(path: &Path, options: &OcrOptions) -> Result<String, OcrError> {
    let _ = (path, options);
    unimplemented!("ocr::image::to_markdown is implemented by the OCR-core task")
}