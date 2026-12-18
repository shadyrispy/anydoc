//! Local OCR: pure-Rust PP-OCRv6 (qppocr) behind a small engine trait, plus a
//! line-first text layout that turns recognition boxes into Markdown.
//!
//! This module deliberately knows nothing about PDF or OFD containers: callers
//! hand it encoded image bytes (or raw RGB pixels) and get back text lines.

pub mod assemble;
pub mod engine;
pub mod image;
#[cfg(feature = "mnn")]
pub mod mnn;
pub mod models;
pub mod ofd;
pub mod pdf;
pub mod text_layout;
pub mod timing;

pub use engine::{LocalOcr, QppOcrEngine};
pub use models::{ModelError, ModelPaths, Tier};
pub use timing::StageTimings;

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

/// Which local OCR backend to use.
///
/// `Auto` prefers MNN when this build supports it and both the bridge library
/// and the tier's `.mnn` models are present, otherwise it falls back to the
/// pure-Rust qppocr engine. `Mnn` and `Qppocr` force a backend; forcing MNN on
/// a build without the `mnn` feature is an error rather than a silent fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EngineChoice {
    /// MNN when available, qppocr otherwise.
    #[default]
    Auto,
    /// Force the MNN engine (ocr-rs in `libanydoc_mnn.so`).
    Mnn,
    /// Force the pure-Rust qppocr engine.
    Qppocr,
}

impl EngineChoice {
    /// Parses the CLI/env spelling.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "mnn" => Some(Self::Mnn),
            "qppocr" | "qpp" => Some(Self::Qppocr),
            _ => None,
        }
    }

    /// Stable lowercase spelling used in logs and cache keys.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Mnn => "mnn",
            Self::Qppocr => "qppocr",
        }
    }
}

impl std::fmt::Display for EngineChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Runtime OCR settings, resolved once per process.
#[derive(Debug, Clone)]
pub struct OcrOptions {
    /// Model tier.
    pub tier: Tier,
    /// OCR backend preference.
    pub engine: EngineChoice,
    /// Threads passed to the engine; `0` means all logical cores.
    pub threads: usize,
    /// Independent MNN recognition engines. `None` (or 0) means one per
    /// available core, capped at 8; `1` keeps the serial single-engine path.
    pub mnn_parallel: Option<usize>,
    /// Model directory override; `None` uses [`models::default_home`].
    pub models_dir: Option<PathBuf>,
    /// Drop lines below this confidence.
    pub min_confidence: f32,
    /// DPI used when a PDF page has to be rendered before OCR.
    pub dpi: f32,
    /// Remove repeated running heads/footers, page numbers and diagonal
    /// watermarks from recognized pages (single images included). `false`
    /// (`--keep-furniture`) favors duplicates over any chance of dropping body
    /// text.
    pub strip_furniture: bool,
    /// Record and log per-page stage timings (`--timing`). Purely
    /// observational; it does not change recognition or layout.
    pub timing: bool,
}

impl Default for OcrOptions {
    fn default() -> Self {
        Self {
            tier: Tier::Tiny,
            engine: EngineChoice::Auto,
            threads: 0,
            mnn_parallel: None,
            models_dir: None,
            min_confidence: 0.0,
            dpi: 150.0,
            strip_furniture: true,
            timing: false,
        }
    }
}

impl OcrOptions {
    /// Reads `ANYDOC_OCR_TIER`, `ANYDOC_ENGINE`, `ANYDOC_MODELS`,
    /// `ANYDOC_THREADS`, `ANYDOC_DPI`, `ANYDOC_TIMING`.
    pub fn from_env() -> Self {
        let mut options = Self::default();
        if let Ok(tier) = std::env::var("ANYDOC_OCR_TIER")
            && let Some(parsed) = Tier::parse(&tier)
        {
            options.tier = parsed;
        }
        if let Ok(engine) = std::env::var("ANYDOC_ENGINE")
            && let Some(parsed) = EngineChoice::parse(&engine)
        {
            options.engine = parsed;
        }
        if let Ok(dir) = std::env::var("ANYDOC_MODELS")
            && !dir.is_empty()
        {
            options.models_dir = Some(PathBuf::from(dir));
        }
        if let Ok(threads) = std::env::var("ANYDOC_THREADS")
            && let Ok(n) = threads.parse()
        {
            options.threads = n;
        }
        if let Ok(engines) = std::env::var("ANYDOC_MNN_ENGINES")
            && let Ok(n) = engines.parse()
        {
            options.mnn_parallel = Some(n);
        }
        if let Ok(dpi) = std::env::var("ANYDOC_DPI")
            && let Ok(n) = dpi.parse()
        {
            options.dpi = n;
        }
        if let Ok(value) = std::env::var("ANYDOC_FURNITURE") {
            options.strip_furniture = !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "keep"
            );
        }
        if let Ok(value) = std::env::var("ANYDOC_TIMING") {
            options.timing = !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false"
            );
        }
        options
    }

    /// Number of MNN recognition engines to build: the configured value, or
    /// one per available core capped at 8. `0` is treated as "auto" so a
    /// caller that means "serial" asks for `1`.
    pub fn mnn_engines(&self) -> usize {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(1);
        match self.mnn_parallel {
            // Clamp like the vendored engine does, so the reported identity
            // (`…/8eng`) is the number actually built.
            Some(n) if n > 0 => n.min(cores),
            _ => cores.min(8),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_choice_parses_cli_spellings() {
        assert_eq!(EngineChoice::parse("auto"), Some(EngineChoice::Auto));
        assert_eq!(EngineChoice::parse(" MNN "), Some(EngineChoice::Mnn));
        assert_eq!(EngineChoice::parse("qppocr"), Some(EngineChoice::Qppocr));
        assert_eq!(EngineChoice::parse("qpp"), Some(EngineChoice::Qppocr));
        assert_eq!(EngineChoice::parse("onnx"), None);
    }

    #[test]
    fn engine_choice_round_trips_and_defaults_to_auto() {
        for choice in [EngineChoice::Auto, EngineChoice::Mnn, EngineChoice::Qppocr] {
            assert_eq!(EngineChoice::parse(choice.as_str()), Some(choice));
            assert_eq!(choice.to_string(), choice.as_str());
        }
        assert_eq!(EngineChoice::default(), EngineChoice::Auto);
        assert_eq!(OcrOptions::default().engine, EngineChoice::Auto);
    }

    #[test]
    fn mnn_engine_count_honors_override_and_caps_auto_at_eight() {
        let three = OcrOptions { mnn_parallel: Some(3), ..Default::default() };
        assert_eq!(three.mnn_engines(), 3);
        let serial = OcrOptions { mnn_parallel: Some(1), ..Default::default() };
        assert_eq!(serial.mnn_engines(), 1, "1 keeps the serial path");
        let auto = OcrOptions::default().mnn_engines();
        assert!((1..=8).contains(&auto), "auto must be 1..=8, got {auto}");
    }

    #[test]
    fn furniture_switch_defaults_on_and_env_can_disable_it() {
        assert!(OcrOptions::default().strip_furniture);
    }
}
