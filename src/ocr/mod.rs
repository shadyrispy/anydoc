//! Local OCR: pure-Rust PP-OCRv6 (qppocr) behind a small engine trait, plus a
//! line-first text layout that turns recognition boxes into Markdown.
//!
//! This module deliberately knows nothing about PDF or OFD containers: callers
//! hand it encoded image bytes (or raw RGB pixels) and get back text lines.

pub mod assemble;
pub mod engine;
pub mod image;
pub mod models;
pub mod ofd;
pub mod pdf;
pub mod text_layout;

pub use engine::{LocalOcr, QppOcrEngine};
pub use models::{ModelError, ModelPaths, Tier};

use std::path::PathBuf;

/// One recognized text line, with its quad in source-image pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrLine {
    /// Recognized text.
    pub text: String,
    /// CTC confidence in `0.0..=1.0`.
    pub confidence: f32,
    /// Quad in source-image pixels: top-left, top-right, bottom-right, bottom-left.
    pub quad: [[f32; 2]; 4],
    /// Line height in source pixels when the frontend knows it (text-layer
    /// font size, OFD line height); `None` for recognition output, where the
    /// quad is the only measure.
    pub size: Option<f32>,
    /// Where this line's text came from.
    pub source: crate::layout::TextSource,
}

/// Errors from model resolution, decoding, inference, or layout.
#[derive(Debug)]
pub enum OcrError {
    /// Model files are missing or unusable.
    Models(ModelError),
    /// Engine construction or inference failed.
    Engine(String),
    /// The input image could not be decoded.
    Image(String),
}

impl std::fmt::Display for OcrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OcrError::Models(e) => write!(f, "{e}"),
            OcrError::Engine(e) => write!(f, "OCR engine: {e}"),
            OcrError::Image(e) => write!(f, "image: {e}"),
        }
    }
}

impl std::error::Error for OcrError {}

impl From<ModelError> for OcrError {
    fn from(value: ModelError) -> Self {
        OcrError::Models(value)
    }
}

/// Runtime OCR settings, resolved once per process.
#[derive(Debug, Clone)]
pub struct OcrOptions {
    /// Model tier.
    pub tier: Tier,
    /// Threads passed to the engine; `0` means all logical cores.
    pub threads: usize,
    /// Model directory override; `None` uses [`models::default_home`].
    pub models_dir: Option<PathBuf>,
    /// Drop lines below this confidence.
    pub min_confidence: f32,
    /// DPI used when a PDF page has to be rendered before OCR.
    pub dpi: f32,
}

impl Default for OcrOptions {
    fn default() -> Self {
        Self {
            tier: Tier::Small,
            threads: 0,
            models_dir: None,
            min_confidence: 0.0,
            dpi: 150.0,
        }
    }
}

impl OcrOptions {
    /// Reads `ANYDOC_OCR_TIER`, `ANYDOC_MODELS`, `ANYDOC_THREADS`, `ANYDOC_DPI`.
    pub fn from_env() -> Self {
        let mut options = Self::default();
        if let Ok(tier) = std::env::var("ANYDOC_OCR_TIER")
            && let Some(parsed) = Tier::parse(&tier) {
                options.tier = parsed;
            }
        if let Ok(dir) = std::env::var("ANYDOC_MODELS")
            && !dir.is_empty() {
                options.models_dir = Some(PathBuf::from(dir));
            }
        if let Ok(threads) = std::env::var("ANYDOC_THREADS")
            && let Ok(n) = threads.parse() {
                options.threads = n;
            }
        if let Ok(dpi) = std::env::var("ANYDOC_DPI")
            && let Ok(n) = dpi.parse() {
                options.dpi = n;
            }
        options
    }
}

/// Local OCR is on unless `ANYDOC_OCR` is `off` or `0`.
pub fn enabled() -> bool {
    match std::env::var("ANYDOC_OCR") {
        Ok(value) => {
            let value = value.trim().to_ascii_lowercase();
            value != "off" && value != "0" && value != "false"
        }
        Err(_) => true,
    }
}