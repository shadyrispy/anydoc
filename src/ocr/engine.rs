//! OCR engine seam. `QppOcrEngine` wraps qppocr; `FakeOcr` is the deterministic
//! test double used by the layout and CLI tests.

use crate::ocr::models::{ModelPaths, Tier};
use crate::ocr::{OcrError, OcrLine};

/// Recognizes positioned text from an encoded image or raw RGB pixels.
pub trait LocalOcr: Send + Sync {
    /// Engine/model identity, for logs and provenance.
    fn model(&self) -> &str;

    /// Recognizes an encoded image (PNG/JPEG/BMP).
    fn recognize(&self, image_bytes: &[u8]) -> Result<Vec<OcrLine>, OcrError>;

    /// Recognizes raw RGB pixels, `width * height * 3` bytes, row-major.
    fn recognize_rgb(&self, width: u32, height: u32, rgb: &[u8]) -> Result<Vec<OcrLine>, OcrError>;
}

/// PP-OCRv6 through qppocr; loads the tier once and keeps it for the process.
pub struct QppOcrEngine {
    /// Kept alive for the process lifetime.
    engine: qppocr::Engine,
    /// `qppocr 0.5.0/<tier>`.
    identity: String,
}

impl QppOcrEngine {
    /// Builds the engine for `tier`; verifies model files exist.
    pub fn new(tier: Tier, paths: &ModelPaths, threads: usize) -> Result<Self, OcrError> {
        let _ = (tier, paths, threads);
        unimplemented!("QppOcrEngine::new is implemented by the OCR-core task")
    }
}

impl LocalOcr for QppOcrEngine {
    fn model(&self) -> &str {
        &self.identity
    }

    fn recognize(&self, image_bytes: &[u8]) -> Result<Vec<OcrLine>, OcrError> {
        let _ = image_bytes;
        unimplemented!("QppOcrEngine::recognize is implemented by the OCR-core task")
    }

    fn recognize_rgb(&self, width: u32, height: u32, rgb: &[u8]) -> Result<Vec<OcrLine>, OcrError> {
        let _ = (width, height, rgb);
        unimplemented!("QppOcrEngine::recognize_rgb is implemented by the OCR-core task")
    }
}

/// Deterministic double: returns the lines it was built with.
pub struct FakeOcr {
    /// Lines returned for every page.
    lines: Vec<OcrLine>,
    /// Identity string.
    identity: String,
}

impl FakeOcr {
    /// Builds a double that always answers with `lines`.
    pub fn new(lines: Vec<OcrLine>) -> Self {
        Self {
            lines,
            identity: "fake".to_string(),
        }
    }
}

impl LocalOcr for FakeOcr {
    fn model(&self) -> &str {
        &self.identity
    }

    fn recognize(&self, _image_bytes: &[u8]) -> Result<Vec<OcrLine>, OcrError> {
        Ok(self.lines.clone())
    }

    fn recognize_rgb(
        &self,
        _width: u32,
        _height: u32,
        _rgb: &[u8],
    ) -> Result<Vec<OcrLine>, OcrError> {
        Ok(self.lines.clone())
    }
}