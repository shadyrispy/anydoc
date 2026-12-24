//! OCR engine seam. `QppOcrEngine` wraps qppocr; `FakeOcr` is the deterministic
//! test double used by the layout and CLI tests.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use crate::ocr::models::{self, ModelError, ModelPaths, Tier};
use crate::ocr::timing::{StageTimings, millis};
use crate::ocr::{EngineChoice, OcrError, OcrLine, OcrOptions};

/// One rendered page handed to a streaming recognizer.
pub struct PagePixels {
    /// Page width in pixels.
    pub width: u32,
    /// Page height in pixels.
    pub height: u32,
    /// `width * height * 3` row-major RGB bytes.
    pub rgb: Vec<u8>,
}

/// Renders pages on demand for [`LocalOcr::recognize_pages_streaming`].
///
/// `page` is called at most once per index, in increasing order, from the
/// thread that entered `recognize_pages_streaming`, and never concurrently.
/// Implementations may therefore borrow non-`Send` state such as a PDF
/// document.
pub trait PageSource {
    /// Renders page `index` (0-based among the pages being recognized).
    fn page(&mut self, index: usize) -> Result<PagePixels, OcrError>;
}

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

    /// Recognizes a table-cell crop. Backends with a cheaper cell-only path
    /// override this; the default is the ordinary page path, so backends that
    /// have no distinction (MNN) are byte-for-byte unchanged.
    fn recognize_cell_rgb(
        &self,
        width: u32,
        height: u32,
        rgb: &[u8],
    ) -> Result<Vec<OcrLine>, OcrError> {
        self.recognize_rgb(width, height, rgb)
    }

    /// [`LocalOcr::recognize_cell_rgb`] plus a stage breakdown.
    fn recognize_cell_rgb_timed(
        &self,
        width: u32,
        height: u32,
        rgb: &[u8],
    ) -> Result<(Vec<OcrLine>, StageTimings), OcrError> {
        let started = Instant::now();
        let lines = self.recognize_cell_rgb(width, height, rgb)?;
        Ok((lines, StageTimings::from_engine_wall(millis(started.elapsed()))))
    }

    /// Whether [`Self::recognize_pages_streaming`] can overlap one page's
    /// recognition with the next page's detection on this backend. When this
    /// is false, callers keep the page-at-a-time path.
    fn supports_page_pipeline(&self) -> bool {
        false
    }

    /// Recognizes `page_count` pages pulled from `source`, preserving page
    /// order and keeping at most `window` page buffers in flight.
    ///
    /// Backends that can overlap recognition and detection override this; the
    /// default drains the source one page at a time, exactly like the previous
    /// serial path. Output must not depend on `window`.
    fn recognize_pages_streaming(
        &self,
        page_count: usize,
        _window: usize,
        source: &mut dyn PageSource,
    ) -> Result<Vec<Vec<OcrLine>>, OcrError> {
        let mut pages = Vec::with_capacity(page_count);
        for index in 0..page_count {
            let page = source.page(index)?;
            pages.push(self.recognize_rgb(page.width, page.height, &page.rgb)?);
        }
        Ok(pages)
    }
}

/// PP-OCRv6 through qppocr; loads the tier once and keeps it for the process.
pub struct QppOcrEngine {
    /// Kept alive for the process lifetime.
    engine: qppocr::Engine,
    /// Lazily built only when table cells ask for a cheaper detector input.
    /// `None` means the switch is off or the extra engine failed to load; both
    /// fall back to `engine`, so recognition output is unchanged.
    cell_engine: OnceLock<Option<qppocr::Engine>>,
    /// Inputs needed to build `cell_engine` on first use.
    tier: Tier,
    paths: ModelPaths,
    /// Thread count requested for the optional cell engine
    /// (`ANYDOC_QPPOCR_CELL_THREADS`, default 1). qppocr sizes its fork/join
    /// pool once, on first use, so this only takes effect when the cell engine
    /// is the first engine to run a parallel op — never on the page → table
    /// path, where page OCR has already sized the pool. The per-cell lever
    /// that does work there is `set_serial_execution` in `table.rs`.
    cell_threads: usize,
    /// `qppocr 0.5.0/<tier>`.
    identity: String,
}

/// `qppocr` detector sizing knobs, grouped so the main and cell engines share
/// one construction path.
#[derive(Clone, Copy)]
struct DetSizing {
    det_max_side: i32,
    max_side_len: i32,
    det_limit_side_len: i32,
}

impl QppOcrEngine {
    /// Builds the engine for `tier`; verifies model files exist.
    pub fn new(tier: Tier, paths: &ModelPaths, threads: usize) -> Result<Self, OcrError> {
        let det_side = qppocr_det_side();
        let sizing = det_side.map(|side| DetSizing {
            det_max_side: side,
            max_side_len: side,
            det_limit_side_len: (side * 4 / 5).max(736),
        });
        let engine =
            build_qppocr_engine(tier, paths, threads, sizing, qppocr_rec_shards(tier, threads))?;
        let cell_threads = qppocr_cell_threads();
        Ok(Self {
            engine,
            cell_engine: OnceLock::new(),
            tier,
            paths: paths.clone(),
            cell_threads,
            identity: match det_side {
                Some(side) => format!("qppocr 0.5.0/{tier} det{side}"),
                None => format!("qppocr 0.5.0/{tier}"),
            }
            .to_string(),
        })
    }

    /// Builds the optional cell engine once. Returned `None` means the env
    /// switch is off or the build failed; callers then use the main engine.
    fn cell_engine(&self) -> Option<&qppocr::Engine> {
        self.cell_engine
            .get_or_init(|| {
                let side = qppocr_cell_side()?;
                let sizing = DetSizing {
                    det_max_side: side,
                    max_side_len: side,
                    det_limit_side_len: cell_det_limit(side),
                };
                let rss_before = current_rss_bytes();
                let started = Instant::now();
                match build_qppocr_engine(
                    self.tier,
                    &self.paths,
                    self.cell_threads,
                    Some(sizing),
                    None,
                ) {
                    Ok(engine) => {
                        let build_ms = millis(started.elapsed());
                        let extra_rss = match (rss_before, current_rss_bytes()) {
                            (Some(before), Some(after)) => format!(
                                "+{} MiB",
                                after.saturating_sub(before) / (1024 * 1024)
                            ),
                            _ => "unknown".to_string(),
                        };
                        log::info!(
                            "table: cell OCR engine ready (side={side} det_limit={} threads={} pool={} build={build_ms:.1}ms rss={extra_rss})",
                            sizing.det_limit_side_len,
                            self.cell_threads,
                            qppocr_kernels::par::threads()
                        );
                        Some(engine)
                    }
                    Err(error) => {
                        log::warn!(
                            "table: cell OCR engine (side={side}) failed to load, using the main engine: {error}"
                        );
                        None
                    }
                }
            })
            .as_ref()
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

    fn recognize_cell_rgb(
        &self,
        width: u32,
        height: u32,
        rgb: &[u8],
    ) -> Result<Vec<OcrLine>, OcrError> {
        Ok(self.recognize_cell_rgb_timed(width, height, rgb)?.0)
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

    fn recognize_cell_rgb_timed(
        &self,
        width: u32,
        height: u32,
        rgb: &[u8],
    ) -> Result<(Vec<OcrLine>, StageTimings), OcrError> {
        let Some(engine) = self.cell_engine() else {
            return self.recognize_rgb_timed(width, height, rgb);
        };
        let started = Instant::now();
        let image = qppocr::rgb_from_bytes(width, height, rgb.to_vec()).map_err(engine_error)?;
        let qppocr::OcrResult { lines, timings, .. } = engine.run(&image).map_err(engine_error)?;
        let ocr_ms = millis(started.elapsed());
        Ok((text_lines(lines), StageTimings::from_qppocr(&timings, ocr_ms)))
    }
}

/// Loads one qppocr engine with an optional detector sizing override.
///
/// SHA-256 verification is on by default. qppocr 0.5.0 hashes files only for
/// `ModelSource::Dir`; this `Bytes` source is accepted unchecked. The guarded
/// retry stays for a release that starts verifying bytes: copies of the same
/// upstream files from a NAS share are the mismatch we hit, so log why and load
/// unchecked instead of refusing to run.
fn build_qppocr_engine(
    tier: Tier,
    paths: &ModelPaths,
    threads: usize,
    sizing: Option<DetSizing>,
    rec_shards: Option<usize>,
) -> Result<qppocr::Engine, OcrError> {
    let builder = || {
        let builder = qppocr::Engine::builder().tier(qppocr_tier(tier)).threads(threads);
        if sizing.is_some() || rec_shards.is_some() {
            builder.advanced(move |advanced| {
                if let Some(sizing) = sizing {
                    advanced.det_max_side = sizing.det_max_side;
                    advanced.max_side_len = sizing.max_side_len;
                    advanced.det_limit_side_len = sizing.det_limit_side_len;
                }
                if let Some(shards) = rec_shards {
                    advanced.rec_shards = shards;
                }
            })
        } else {
            builder
        }
    };
    match builder().build_with(model_source(paths)?) {
        Ok(engine) => Ok(engine),
        Err(qppocr::Error::Model(reason)) if reason.contains("SHA-256") => {
            log::warn!(
                "OCR models for tier {tier} failed the SHA-256 check; loading them \
                 without verification: {reason}"
            );
            builder().verify_sha256(false).build_with(model_source(paths)?).map_err(engine_error)
        }
        Err(error) => Err(engine_error(error)),
    }
}

/// Parses `ANYDOC_QPPOCR_CELL_SIDE`. Unset, empty, zero, negative, or
/// non-numeric all disable the cell engine.
fn parse_cell_side(raw: Option<&str>) -> Option<i32> {
    raw?.trim().parse::<i32>().ok().filter(|side| *side > 0)
}

fn qppocr_cell_side() -> Option<i32> {
    parse_cell_side(std::env::var("ANYDOC_QPPOCR_CELL_SIDE").ok().as_deref())
}

/// Parses `ANYDOC_QPPOCR_CELL_THREADS` (default 1, positive integers only).
/// qppocr sizes one process-wide fork/join pool on first use, so a per-engine
/// value cannot take effect once page OCR has built the pool; see the
/// `cell_threads` field comment.
fn qppocr_cell_threads() -> usize {
    parse_cell_threads(std::env::var("ANYDOC_QPPOCR_CELL_THREADS").ok().as_deref())
}

/// rec 外层分片数（R3）。
///
/// qppocr 的自动规则只按档位定型（tiny=12、small/medium=4），不看核数；
/// 在核数更少的机器上会白建分片池并让外层并发超订。这里取
/// `min(实际线程数, 档位上限)`；`ANYDOC_QPPOCR_REC_SHARDS` 显式覆盖，
/// `ANYDOC_ZD_R3=0` 回到 qppocr 原规则（默认开：只改调度，输出不变）。
fn qppocr_rec_shards(tier: Tier, threads: usize) -> Option<usize> {
    if let Some(shards) = std::env::var("ANYDOC_QPPOCR_REC_SHARDS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|shards| *shards > 0)
    {
        return Some(shards);
    }
    if !zd_switch("ANYDOC_ZD_R3", true) {
        return None;
    }
    let cap = match tier {
        Tier::Tiny => 12,
        Tier::Small | Tier::Medium => 4,
    };
    // `threads` 是 anydoc 传入的显式线程数（0 = 自动）；qppocr 的
    // planned_threads 还会尊重 QPPOCR_THREADS，二者都对分片池布局生效。
    let total = if threads > 0 { threads } else { qppocr_kernels::par::planned_threads() };
    Some(total.max(1).min(cap))
}

/// `ANYDOC_ZD_*` 开关（与 qppocr-core 内同名解析一致）。
fn zd_switch(name: &str, default_on: bool) -> bool {
    match std::env::var(name) {
        Ok(value) => {
            let value = value.trim().to_ascii_lowercase();
            if matches!(value.as_str(), "0" | "off" | "false" | "no" | "") {
                false
            } else if matches!(value.as_str(), "1" | "on" | "true" | "yes") {
                true
            } else {
                default_on
            }
        }
        Err(_) => default_on,
    }
}

fn parse_cell_threads(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|threads| *threads > 0)
        .unwrap_or(1)
}

/// Detector short-side target for a cell engine. Keeping it at 4/5 of the long
/// side cap keeps typical cells from being blown up as hard as the 736 default,
/// while the floor stops a tiny value from asking the detector for a 0-pixel
/// input.
fn cell_det_limit(side: i32) -> i32 {
    (side * 4 / 5).max(64)
}

/// Resident set size in bytes (`VmRSS`), Linux only.
fn current_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    let kib = line.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    Some(kib * 1024)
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
            options.mnn_threads(),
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

/// Opt-in detector resolution (`ANYDOC_OCR_DET_SIDE`, pixels).
///
/// qppocr's balanced default scales a 300 dpi page down to 960 px, which loses
/// body lines that a diagonal watermark crosses (the owner sample's page 3
/// paragraph). Raising the detection input to 1600 px recovers them on that
/// page for ~1.4x the page's OCR time; default stays 960 so ordinary scans do
/// not pay for it. Values below the default are ignored.
fn qppocr_det_side() -> Option<i32> {
    std::env::var("ANYDOC_OCR_DET_SIDE")
        .ok()
        .and_then(|value| value.trim().parse::<i32>().ok())
        .filter(|side| *side > 960)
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
            fill_color: None,
            alpha: None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::TextSource;

    /// Hands out fixed-size pages and records the pull order.
    struct RecordingSource {
        sizes: Vec<(u32, u32)>,
        seen: Vec<usize>,
    }

    impl PageSource for RecordingSource {
        fn page(&mut self, index: usize) -> Result<PagePixels, OcrError> {
            self.seen.push(index);
            let (width, height) = self.sizes[index];
            Ok(PagePixels { width, height, rgb: vec![7; (width as usize) * (height as usize) * 3] })
        }
    }

    fn line(text: &str) -> OcrLine {
        OcrLine {
            text: text.to_string(),
            confidence: 0.9,
            quad: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            size: None,
            source: TextSource::Ocr,
            fill_color: None,
            alpha: None,
        }
    }

    #[test]
    fn default_streaming_pulls_every_page_once_in_order() {
        let engine = FakeOcr::new(vec![line("第一行")]);
        let mut source = RecordingSource { sizes: vec![(2, 2), (3, 1), (1, 4)], seen: Vec::new() };
        let pages = engine.recognize_pages_streaming(3, 2, &mut source).unwrap();
        assert_eq!(source.seen, vec![0, 1, 2]);
        assert_eq!(pages.len(), 3);
        for page in pages {
            assert_eq!(page.len(), 1);
            assert_eq!(page[0].text, "第一行");
        }
    }

    #[test]
    fn engines_without_a_pipeline_keep_the_serial_contract() {
        assert!(!FakeOcr::new(vec![]).supports_page_pipeline());
    }

    #[test]
    fn cell_side_parsing_only_accepts_positive_values() {
        assert_eq!(parse_cell_side(None), None);
        assert_eq!(parse_cell_side(Some("")), None);
        assert_eq!(parse_cell_side(Some("   ")), None);
        assert_eq!(parse_cell_side(Some("0")), None);
        assert_eq!(parse_cell_side(Some("-320")), None);
        assert_eq!(parse_cell_side(Some("abc")), None);
        assert_eq!(parse_cell_side(Some("320")), Some(320));
        assert_eq!(parse_cell_side(Some(" 640 ")), Some(640));
    }

    #[test]
    fn cell_det_limit_keeps_the_short_side_below_the_cap() {
        assert_eq!(cell_det_limit(960), 768);
        assert_eq!(cell_det_limit(736), 588);
        assert_eq!(cell_det_limit(320), 256);
        assert_eq!(cell_det_limit(40), 64);
    }

    /// Only overrides `recognize_rgb`, so the cell default must reach it.
    struct CellSpy {
        rgb_calls: std::sync::atomic::AtomicUsize,
    }

    impl LocalOcr for CellSpy {
        fn model(&self) -> &str {
            "spy"
        }

        fn recognize(&self, _image_bytes: &[u8]) -> Result<Vec<OcrLine>, OcrError> {
            unreachable!("cell path must not decode encoded images")
        }

        fn recognize_rgb(
            &self,
            _width: u32,
            _height: u32,
            _rgb: &[u8],
        ) -> Result<Vec<OcrLine>, OcrError> {
            self.rgb_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(vec![line("rgb")])
        }
    }

    #[test]
    fn default_cell_path_forwards_to_recognize_rgb() {
        let engine = CellSpy { rgb_calls: std::sync::atomic::AtomicUsize::new(0) };
        let lines = engine.recognize_cell_rgb(4, 4, &[255, 255, 255]).unwrap();
        assert_eq!(lines[0].text, "rgb");
        assert_eq!(engine.rgb_calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn cell_threads_parse_to_positive_values_with_one_default() {
        assert_eq!(parse_cell_threads(None), 1);
        assert_eq!(parse_cell_threads(Some("")), 1);
        assert_eq!(parse_cell_threads(Some("0")), 1);
        assert_eq!(parse_cell_threads(Some("-4")), 1);
        assert_eq!(parse_cell_threads(Some("bogus")), 1);
        assert_eq!(parse_cell_threads(Some("1")), 1);
        assert_eq!(parse_cell_threads(Some(" 8 ")), 8);
    }
}
