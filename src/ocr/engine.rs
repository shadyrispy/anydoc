//! OCR engine seam. `QppOcrEngine` wraps qppocr; `FakeOcr` is the deterministic
//! test double used by the layout and CLI tests.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use crate::ocr::models::{self, ModelError, ModelPaths, Tier};
use crate::ocr::timing::{StageTimings, millis};
use crate::ocr::{EngineChoice, OcrError, OcrLine, OcrOptions};

/// Recognizes positioned text from an encoded image or raw RGB pixels.
pub trait LocalOcr: Send + Sync {
    /// Engine/model identity, for logs and provenance.
    fn model(&self) -> &str;

    /// Recognizes an encoded image (PNG/JPEG/BMP).
    fn recognize(&self, image_bytes: &[u8]) -> Result<Vec<OcrLine>, OcrError>;

    /// Recognizes raw RGB pixels, `width * height * 3` bytes, row-major.
    fn recognize_rgb(&self, width: u32, height: u32, rgb: &[u8]) -> Result<Vec<OcrLine>, OcrError>;

    /// Same as [`LocalOcr::recognize`] plus a stage breakdown.
    ///
    /// Backends that expose their internal stages override this; others report
    /// the whole call as `ocr` with the stage fields left unknown.
    fn recognize_timed(
        &self,
        image_bytes: &[u8],
    ) -> Result<(Vec<OcrLine>, StageTimings), OcrError> {
        let started = Instant::now();
        let lines = self.recognize(image_bytes)?;
        Ok((lines, StageTimings::from_engine_wall(millis(started.elapsed()))))
    }

    /// Same as [`LocalOcr::recognize_rgb`] plus a stage breakdown.
    fn recognize_rgb_timed(
        &self,
        width: u32,
        height: u32,
        rgb: &[u8],
    ) -> Result<(Vec<OcrLine>, StageTimings), OcrError> {
        let started = Instant::now();
        let lines = self.recognize_rgb(width, height, rgb)?;
        Ok((lines, StageTimings::from_engine_wall(millis(started.elapsed()))))
    }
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
        let builder = || qppocr::Engine::builder().tier(qppocr_tier(tier)).threads(threads);
        // SHA-256 verification is on by default. qppocr 0.5.0 hashes files only
        // for `ModelSource::Dir`; this `Bytes` source is accepted unchecked. The
        // guarded retry stays for a release that starts verifying bytes: copies
        // of the same upstream files from a NAS share are the mismatch we hit,
        // so log why and load unchecked instead of refusing to run.
        let engine = match builder().build_with(model_source(paths)?) {
            Ok(engine) => engine,
            Err(qppocr::Error::Model(reason)) if reason.contains("SHA-256") => {
                log::warn!(
                    "OCR models for tier {tier} failed the SHA-256 check; loading them \
                     without verification: {reason}"
                );
                builder()
                    .verify_sha256(false)
                    .build_with(model_source(paths)?)
                    .map_err(engine_error)?
            }
            Err(error) => return Err(engine_error(error)),
        };
        Ok(Self { engine, identity: format!("qppocr 0.5.0/{tier}") })
    }
}

impl LocalOcr for QppOcrEngine {
    fn model(&self) -> &str {
        &self.identity
    }

    fn recognize(&self, image_bytes: &[u8]) -> Result<Vec<OcrLine>, OcrError> {
        Ok(self.recognize_timed(image_bytes)?.0)
    }

    fn recognize_rgb(&self, width: u32, height: u32, rgb: &[u8]) -> Result<Vec<OcrLine>, OcrError> {
        Ok(self.recognize_rgb_timed(width, height, rgb)?.0)
    }

    fn recognize_timed(
        &self,
        image_bytes: &[u8],
    ) -> Result<(Vec<OcrLine>, StageTimings), OcrError> {
        let started = Instant::now();
        let qppocr::OcrResult { lines, timings, .. } =
            self.engine.run_image_bytes(image_bytes).map_err(engine_error)?;
        let ocr_ms = millis(started.elapsed());
        Ok((text_lines(lines), StageTimings::from_qppocr(&timings, ocr_ms)))
    }

    fn recognize_rgb_timed(
        &self,
        width: u32,
        height: u32,
        rgb: &[u8],
    ) -> Result<(Vec<OcrLine>, StageTimings), OcrError> {
        let started = Instant::now();
        let image = qppocr::rgb_from_bytes(width, height, rgb.to_vec()).map_err(engine_error)?;
        let qppocr::OcrResult { lines, timings, .. } =
            self.engine.run(&image).map_err(engine_error)?;
        let ocr_ms = millis(started.elapsed());
        Ok((text_lines(lines), StageTimings::from_qppocr(&timings, ocr_ms)))
    }
}

/// Key for the process-wide engine cache: backend, tier, model directory,
/// threads, and MNN engine count (`0` for qppocr).
type EngineKey = (&'static str, &'static str, PathBuf, usize, usize);

/// Returns the process-wide engine for these options, building it once.
pub fn engine_for(options: &OcrOptions) -> Result<Arc<dyn LocalOcr>, OcrError> {
    Ok(get_or_build(options)?.0)
}

/// Ensures the engine for these options is cached, for callers that want to
/// time the model load separately from inference. `true` when this call built
/// (and therefore paid for) the engine.
pub fn preload(options: &OcrOptions) -> Result<bool, OcrError> {
    Ok(get_or_build(options)?.1)
}

/// Identity of the cached engine serving these options, if one was built.
///
/// Serve uses this to report which backend actually ran (MNN or the qppocr
/// fallback) without rebuilding anything.
pub fn cached_model(options: &OcrOptions) -> Option<String> {
    let home = match &options.models_dir {
        Some(dir) => dir.clone(),
        None => models::default_home()?,
    };
    let tier = options.tier.as_str();
    let engines = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    candidate_kinds(options.engine)
        .iter()
        .find_map(|kind| {
            let parallel = if *kind == "mnn" { options.mnn_engines() } else { 0 };
            engines.get(&(kind, tier, home.clone(), options.threads, parallel))
        })
        .map(|engine| engine.model().to_string())
}

/// Cache lookup plus build; the flag reports whether the engine was just built.
fn get_or_build(options: &OcrOptions) -> Result<(Arc<dyn LocalOcr>, bool), OcrError> {
    let home = match &options.models_dir {
        Some(dir) => dir.clone(),
        None => models::default_home().ok_or(ModelError::NoHome)?,
    };
    let tier = options.tier.as_str();
    let kinds = candidate_kinds(options.engine);
    let mut engines = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for kind in kinds {
        let parallel = if *kind == "mnn" { options.mnn_engines() } else { 0 };
        if let Some(engine) = engines.get(&(kind, tier, home.clone(), options.threads, parallel)) {
            return Ok((Arc::clone(engine), false));
        }
    }
    let (kind, engine): (&'static str, Arc<dyn LocalOcr>) = match options.engine {
        EngineChoice::Qppocr => ("qppocr", build_qppocr(options, &home)?),
        EngineChoice::Mnn => ("mnn", build_mnn(options, &home)?),
        EngineChoice::Auto => {
            if cfg!(feature = "mnn") {
                match build_mnn(options, &home) {
                    Ok(engine) => ("mnn", engine),
                    Err(error) => {
                        // Missing libMNN/.mnn or an MNN init failure must not
                        // take OCR down: auto is explicitly a preference.
                        log::warn!("MNN OCR unavailable ({error}); falling back to qppocr");
                        ("qppocr", build_qppocr(options, &home)?)
                    }
                }
            } else {
                ("qppocr", build_qppocr(options, &home)?)
            }
        }
    };
    // 每个不同的 (backend, tier, models_dir, threads) 都会缓存一份引擎（每份
    // 常驻 50–190MB）。正常用法只有 1–2 份；超出上界直接清表重建，缓存不增长。
    if engines.len() >= 4 {
        engines.clear();
    }
    let parallel = if kind == "mnn" { options.mnn_engines() } else { 0 };
    engines.insert((kind, tier, home, options.threads, parallel), Arc::clone(&engine));
    log::info!("OCR engine: {}", engine.model());
    Ok((engine, true))
}

/// Cache keys to look for, in preference order, for a backend choice.
fn candidate_kinds(choice: EngineChoice) -> &'static [&'static str] {
    match choice {
        EngineChoice::Auto => &["mnn", "qppocr"],
        EngineChoice::Mnn => &["mnn"],
        EngineChoice::Qppocr => &["qppocr"],
    }
}

/// Builds the pure-Rust engine.
fn build_qppocr(options: &OcrOptions, home: &Path) -> Result<Arc<dyn LocalOcr>, OcrError> {
    let paths = models::paths_for(options.tier, home)?;
    Ok(Arc::new(QppOcrEngine::new(options.tier, &paths, options.threads)?))
}

/// Builds the MNN engine; on a build without the feature this is an error, and
/// `Auto` never reaches it.
fn build_mnn(options: &OcrOptions, home: &Path) -> Result<Arc<dyn LocalOcr>, OcrError> {
    #[cfg(feature = "mnn")]
    {
        let paths = models::mnn_paths_for(options.tier, home)?;
        Ok(Arc::new(crate::ocr::mnn::MnnOcrEngine::new(
            options.tier,
            &paths,
            options.threads,
            options.mnn_engines(),
        )?))
    }
    #[cfg(not(feature = "mnn"))]
    {
        let _ = (options, home);
        Err(OcrError::Engine(
            "this anydoc build has no MNN support (build with --features mnn)".to_string(),
        ))
    }
}

/// The process-wide cache itself; created on first use.
fn cache() -> &'static Mutex<HashMap<EngineKey, Arc<dyn LocalOcr>>> {
    static CACHE: OnceLock<Mutex<HashMap<EngineKey, Arc<dyn LocalOcr>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Maps a local tier onto qppocr's.
fn qppocr_tier(tier: Tier) -> qppocr::Tier {
    match tier {
        Tier::Tiny => qppocr::Tier::Tiny,
        Tier::Small => qppocr::Tier::Small,
        Tier::Medium => qppocr::Tier::Medium,
    }
}

/// Reads the resolved model files into the byte source qppocr takes.
fn model_source(paths: &ModelPaths) -> Result<qppocr::ModelSource, OcrError> {
    let det = read_model(&paths.det)?;
    let rec = read_model(&paths.rec)?;
    let dict = std::fs::read_to_string(&paths.dict)
        .map_err(|error| OcrError::Engine(format!("read {}: {error}", paths.dict.display())))?;
    let cls = match &paths.cls {
        Some(path) => Some(read_model(path)?),
        None => None,
    };
    Ok(qppocr::ModelSource::Bytes { det, rec, cls, dict: Some(dict) })
}

/// Reads one model file, naming it on failure.
fn read_model(path: &std::path::Path) -> Result<Vec<u8>, OcrError> {
    std::fs::read(path)
        .map_err(|error| OcrError::Engine(format!("read {}: {error}", path.display())))
}

/// Maps a qppocr error onto the local one; images stay distinguishable.
fn engine_error(error: qppocr::Error) -> OcrError {
    match error {
        qppocr::Error::Image(reason) => OcrError::Image(reason),
        other => OcrError::Engine(other.to_string()),
    }
}

/// Converts qppocr lines to local ones, dropping empty recognitions.
fn text_lines(lines: Vec<qppocr::TextLine>) -> Vec<OcrLine> {
    lines
        .into_iter()
        .filter(|line| !line.text.trim().is_empty())
        .map(|line| OcrLine {
            text: line.text,
            confidence: line.confidence,
            quad: line.pts,
            size: None,
            source: crate::layout::TextSource::Ocr,
        })
        .collect()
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
        Self { lines, identity: "fake".to_string() }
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
