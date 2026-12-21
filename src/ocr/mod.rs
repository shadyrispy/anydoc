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

pub use engine::{LocalOcr, PagePixels, PageSource, QppOcrEngine};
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

/// Recognizes one page, retrying with the pixels turned upright when the first
/// pass reads predominantly vertically.
///
/// Rotating recognized *boxes* after the fact restores reading order but not
/// the text: the recognizer reads sideways glyphs as garbage (the owner's
/// page 4). Turning the pixels and recognizing again is what actually recovers
/// the page. Returns the (possibly swapped) pixel size and lines.
pub fn recognize_page_upright(
    engine: &dyn crate::ocr::engine::LocalOcr,
    width: u32,
    height: u32,
    rgb: &[u8],
) -> Result<(u32, u32, Vec<OcrLine>), OcrError> {
    let lines = engine.recognize_rgb(width, height, rgb)?;
    let Some(turn) = assemble::page_turn(&lines) else {
        return Ok((width, height, lines));
    };
    log::info!("orientation: page turn {turn:?}");
    let (turned_width, turned_height, turned) = turn_rgb(width, height, rgb, turn);
    let lines = engine.recognize_rgb(turned_width, turned_height, &turned)?;
    log::info!(
        "orientation: recognized {width}x{height} page upright as {turned_width}x{turned_height}"
    );
    Ok((turned_width, turned_height, lines))
}

/// Rotates tightly packed RGB pixels to undo a whole-page turn.
fn turn_rgb(width: u32, height: u32, rgb: &[u8], turn: assemble::PageTurn) -> (u32, u32, Vec<u8>) {
    use assemble::PageTurn;
    let (out_width, out_height) = match turn {
        PageTurn::Ccw | PageTurn::Cw => (height, width),
        PageTurn::Half => (width, height),
    };
    let mut out = vec![0u8; rgb.len()];
    let stride = width as usize * 3;
    for y in 0..height {
        for x in 0..width {
            let (dx, dy) = match turn {
                PageTurn::Ccw => (y, width - 1 - x),
                PageTurn::Cw => (height - 1 - y, x),
                PageTurn::Half => (width - 1 - x, height - 1 - y),
            };
            let source = y as usize * stride + x as usize * 3;
            let target = dy as usize * (out_width as usize * 3) + dx as usize * 3;
            out[target..target + 3].copy_from_slice(&rgb[source..source + 3]);
        }
    }
    (out_width, out_height, out)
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
            options.timing =
                !matches!(value.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false");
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

/// How the PDF front-end schedules recognition across scanned pages.
///
/// The default is [`CrossPageMode::Auto`]: documents with at least
/// [`PagePipelineConfig::min_pages`] scanned pages use the bounded pipeline
/// when the engine supports it and the estimated buffers fit the budget;
/// shorter documents and every other fallback keep the page-at-a-time path.
/// `off` and `on` remain available through the environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CrossPageMode {
    /// One page at a time; forces the serial path.
    Off,
    /// Cross-page for long documents when the engine supports it and the
    /// estimated buffers fit the budget (default).
    #[default]
    Auto,
    /// Cross-page from [`PagePipelineConfig::min_pages`] upwards, still
    /// falling back when the engine or the memory budget says no.
    On,
}

impl CrossPageMode {
    /// Parses `off`/`auto`/`on` (and the usual boolean spellings).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "no" | "" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            "on" | "1" | "true" | "yes" => Some(Self::On),
            _ => None,
        }
    }
}

/// Knobs for the bounded cross-page det/rec pipeline.
///
/// Read from the environment by [`PagePipelineConfig::from_env`]. The default
/// mode is [`CrossPageMode::Auto`], which only engages for documents of at
/// least [`Self::min_pages`] pages on a supporting engine within the memory
/// budget; short documents keep the page-at-a-time path.
#[derive(Debug, Clone, Copy)]
pub struct PagePipelineConfig {
    /// Off / auto / on.
    pub mode: CrossPageMode,
    /// Pages the detection/recognition pipeline may keep in flight (2–4).
    pub window: usize,
    /// Documents with fewer OCR pages stay page-at-a-time.
    pub min_pages: usize,
    /// Upper bound for the estimated in-flight RGB page buffers.
    pub budget_bytes: usize,
}

impl Default for PagePipelineConfig {
    fn default() -> Self {
        Self { mode: CrossPageMode::Auto, window: 3, min_pages: 5, budget_bytes: 192 << 20 }
    }
}

impl PagePipelineConfig {
    /// Reads the cross-page knobs:
    ///
    /// - `ANYDOC_CROSS_PAGE`: `auto` (default), `off` or `on`;
    ///   `ANYDOC_CROSS_PAGE_PIPELINE` is accepted as an alias.
    /// - `ANYDOC_CROSS_PAGE_WINDOW`: pages in flight, clamped to `2..=4`
    ///   (default 3).
    /// - `ANYDOC_CROSS_PAGE_MIN_PAGES`: shorter OCR runs stay page-at-a-time
    ///   (default 5).
    /// - `ANYDOC_CROSS_PAGE_BUDGET_MB`: estimated in-flight buffer ceiling in
    ///   MiB (default 192).
    pub fn from_env() -> Self {
        let mut config = Self::default();
        let mode = std::env::var("ANYDOC_CROSS_PAGE")
            .or_else(|_| std::env::var("ANYDOC_CROSS_PAGE_PIPELINE"));
        if let Ok(value) = mode {
            match CrossPageMode::parse(&value) {
                Some(parsed) => config.mode = parsed,
                None => log::warn!(
                    "ignoring unknown ANYDOC_CROSS_PAGE value {value:?} (use off, auto or on)"
                ),
            }
        }
        if let Ok(value) = std::env::var("ANYDOC_CROSS_PAGE_WINDOW")
            && let Ok(window) = value.parse::<usize>()
        {
            config.window = window.clamp(2, 4);
        }
        if let Ok(value) = std::env::var("ANYDOC_CROSS_PAGE_MIN_PAGES")
            && let Ok(min_pages) = value.parse::<usize>()
        {
            config.min_pages = min_pages.max(2);
        }
        if let Ok(value) = std::env::var("ANYDOC_CROSS_PAGE_BUDGET_MB")
            && let Ok(mib) = value.parse::<usize>()
        {
            config.budget_bytes = mib.max(1) << 20;
        }
        config
    }

    /// Returns the window to use, or `None` to keep the page-at-a-time path.
    ///
    /// `supported` is the engine's
    /// [`LocalOcr::supports_page_pipeline`](engine::LocalOcr::supports_page_pipeline);
    /// `window_bytes` estimates the RGB buffers one window would hold.
    pub fn plan(&self, pages: usize, supported: bool, window_bytes: usize) -> Option<usize> {
        if self.mode == CrossPageMode::Off || !supported {
            return None;
        }
        if pages < self.min_pages || pages < 2 {
            return None;
        }
        if window_bytes > self.budget_bytes {
            return None;
        }
        Some(self.window.clamp(1, pages))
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

    #[test]
    fn cross_page_mode_parses_spellings_and_defaults_auto() {
        assert_eq!(CrossPageMode::parse("off"), Some(CrossPageMode::Off));
        assert_eq!(CrossPageMode::parse(" AUTO "), Some(CrossPageMode::Auto));
        assert_eq!(CrossPageMode::parse("on"), Some(CrossPageMode::On));
        assert_eq!(CrossPageMode::parse("1"), Some(CrossPageMode::On));
        assert_eq!(CrossPageMode::parse("true"), Some(CrossPageMode::On));
        assert_eq!(CrossPageMode::parse("maybe"), None);
        assert_eq!(CrossPageMode::default(), CrossPageMode::Auto);
        assert_eq!(PagePipelineConfig::default().mode, CrossPageMode::Auto);
        assert_eq!(PagePipelineConfig::default().window, 3);
        assert_eq!(PagePipelineConfig::default().min_pages, 5);
        assert_eq!(PagePipelineConfig::default().budget_bytes, 192 << 20);
    }

    #[test]
    fn cross_page_plan_requires_support_pages_and_budget() {
        let config = PagePipelineConfig {
            mode: CrossPageMode::Auto,
            window: 3,
            min_pages: 5,
            budget_bytes: 192 << 20,
        };
        assert_eq!(config.plan(13, true, 30 << 20), Some(3));
        // The default policy engages at the threshold and stays serial below.
        let defaults = PagePipelineConfig::default();
        assert_eq!(defaults.plan(5, true, 30 << 20), Some(3));
        assert_eq!(defaults.plan(4, true, 30 << 20), None);
        assert_eq!(config.plan(4, true, 30 << 20), None);
        assert_eq!(config.plan(1, true, 30 << 20), None);
        // An engine without cross-page support never engages.
        assert_eq!(config.plan(13, false, 30 << 20), None);
        // A window that cannot fit the budget falls back.
        assert_eq!(config.plan(13, true, 193 << 20), None);
        // `off` forces the serial path regardless of the other knobs.
        let off = PagePipelineConfig { mode: CrossPageMode::Off, ..config };
        assert_eq!(off.plan(13, true, 1), None);
        // `on` keeps every fallback but does not require anything extra.
        let on = PagePipelineConfig { mode: CrossPageMode::On, ..config };
        assert_eq!(on.plan(5, true, 30 << 20), Some(3));
        assert_eq!(on.plan(4, true, 30 << 20), None);
        assert_eq!(on.plan(13, false, 30 << 20), None);
    }

    #[test]
    fn cross_page_window_never_exceeds_page_count() {
        let config = PagePipelineConfig {
            mode: CrossPageMode::On,
            window: 4,
            min_pages: 5,
            budget_bytes: 192 << 20,
        };
        assert_eq!(config.plan(5, true, 0), Some(4));
        assert_eq!(config.plan(6, true, 0), Some(4));
        let short_window = PagePipelineConfig { window: 2, ..config };
        assert_eq!(short_window.plan(13, true, 0), Some(2));
    }
}
