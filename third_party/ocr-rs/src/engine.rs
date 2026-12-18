//! OCR Engine
//!
//! Provides complete OCR pipeline encapsulation, performs detection and recognition in one call

use image::{DynamicImage, GenericImageView};
use imageproc::point::Point;
use imageproc::rect::Rect;
use std::path::{Path, PathBuf};

use crate::det::{DetModel, DetOptions};
use crate::error::{OcrError, OcrResult};
use crate::mnn::{Backend, InferenceConfig, PrecisionMode};
use crate::ori::{OriModel, OriOptions};
use crate::postprocess::{compute_iou, TextBox};
use crate::rec::{RecModel, RecOptions, RecognitionResult};

const PARALLEL_RECOGNITION_MIN_REGIONS: usize = 5;
const ROTATED_RESULT_IOU_THRESHOLD: f32 = 0.5;

/// Strategy for recognizing text whose baseline is rotated by 90 or 270 degrees.
///
/// This is independent of the optional document-orientation model. The latter
/// rotates a whole page, while this mode handles mixed horizontal and vertical
/// text regions in the same image.
#[non_exhaustive]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RotatedTextMode {
    /// Keep the original single-pass OCR pipeline.
    #[default]
    Disabled,
    /// Re-orient tall regions already found by the normal detection pass.
    DetectedOnly,
    /// Also detect on 90° and 270° copies to recover regions missed by the
    /// normal detection pass.
    Robust,
}

/// Per-call recognition options.
///
/// Engine configuration and the existing [`OcrEngine::recognize`] API remain
/// unchanged. Rotated-text support is opt-in so existing users pay no extra
/// detection or recognition cost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecognizeOptions {
    rotated_text_mode: RotatedTextMode,
    vertical_aspect_ratio: f32,
}

impl Default for RecognizeOptions {
    fn default() -> Self {
        Self {
            rotated_text_mode: RotatedTextMode::Disabled,
            vertical_aspect_ratio: 1.5,
        }
    }
}

impl RecognizeOptions {
    /// Create default per-call recognition options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Select how rotated text is handled.
    pub fn with_rotated_text_mode(mut self, mode: RotatedTextMode) -> Self {
        self.rotated_text_mode = mode;
        self
    }

    /// Set the minimum long-side/short-side ratio for a vertical-text candidate.
    ///
    /// Invalid values are ignored and the current value is retained.
    pub fn with_vertical_aspect_ratio(mut self, ratio: f32) -> Self {
        if ratio.is_finite() && ratio >= 1.0 {
            self.vertical_aspect_ratio = ratio;
        }
        self
    }

    /// Return the configured rotated-text strategy.
    pub fn rotated_text_mode(&self) -> RotatedTextMode {
        self.rotated_text_mode
    }

    /// Return the vertical candidate aspect-ratio threshold.
    pub fn vertical_aspect_ratio(&self) -> f32 {
        self.vertical_aspect_ratio
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegionRecognitionStrategy {
    Batch,
    ExactWidthParallel,
}

/// Rejects configurations the row-parallel path cannot honor: independent
/// engines are CPU-only (each owns one MNN session), and asking for more
/// engines than the machine has cores only adds memory and startup cost.
fn normalize_parallel_config(mut config: OcrEngineConfig) -> OcrResult<OcrEngineConfig> {
    if config.parallel_engines > 1 {
        if config.backend != Backend::CPU {
            return Err(OcrError::InvalidParameter(
                "parallel_engines requires the CPU backend".into(),
            ));
        }
        let cores = std::thread::available_parallelism().map(|value| value.get()).unwrap_or(1);
        config.parallel_engines = config.parallel_engines.min(cores.max(1));
    }
    Ok(config)
}

/// Benchmark-only knob: read a positive `usize` from the environment.
///
/// Production paths never set these variables; they exist so `bench/` builds
/// can vary experimental scheduling without changing any default or API.
fn bench_env_usize(name: &str) -> Option<usize> {
    std::env::var(name).ok()?.trim().parse::<usize>().ok().filter(|value| *value > 0)
}

fn bench_trace_enabled() -> bool {
    std::env::var_os("OCR_RS_BENCH_TRACE").is_some()
}

/// Bench-only page-level detection/recognition pipeline settings.
///
/// Enabled by `OCR_RS_PAGE_PIPELINE=1`; band count and overlap are tuned with
/// `OCR_RS_PAGE_BANDS` (default 6) and `OCR_RS_PAGE_OVERLAP` (default 64 px).
/// The default single-pass path never reads these variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PagePipelineConfig {
    bands: usize,
    overlap: u32,
    /// Detect each band at the pixel scale the whole page would use.
    match_det_scale: bool,
}

impl PagePipelineConfig {
    fn from_env() -> Option<Self> {
        let enabled = std::env::var("OCR_RS_PAGE_PIPELINE").ok()?;
        let enabled = enabled.trim().to_ascii_lowercase();
        if enabled.is_empty() || matches!(enabled.as_str(), "0" | "false" | "off" | "no") {
            return None;
        }
        Some(Self {
            bands: bench_env_usize("OCR_RS_PAGE_BANDS").unwrap_or(6),
            overlap: bench_env_usize("OCR_RS_PAGE_OVERLAP").unwrap_or(64) as u32,
            match_det_scale: std::env::var("OCR_RS_PAGE_MATCH_DET_SCALE")
                .map(|value| {
                    !matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "" | "0" | "false" | "off" | "no"
                    )
                })
                .unwrap_or(false),
        })
    }
}

/// One horizontal slice of a page.
///
/// `core_*` is the half-open vertical range this band owns; `band_*` is the
/// image actually handed to the detector, extended by half the configured
/// overlap on both sides so lines near a core edge keep their context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PageBand {
    core_top: u32,
    core_bottom: u32,
    band_top: u32,
    band_bottom: u32,
}

/// Split `height` into `bands` cores that tile `0..height` exactly and widen
/// each core into a detection band with `overlap` pixels shared by neighbours.
fn page_bands(height: u32, bands: usize, overlap: u32) -> Vec<PageBand> {
    if height == 0 {
        return Vec::new();
    }
    let bands = bands.max(1).min(height as usize);
    let core = (height as u64).div_ceil(bands as u64);
    let pad = (overlap as u64).div_ceil(2);
    let mut out = Vec::with_capacity(bands);
    for index in 0..bands {
        let core_top = index as u64 * core;
        if core_top >= height as u64 {
            break;
        }
        let core_bottom = ((index as u64 + 1) * core).min(height as u64);
        out.push(PageBand {
            core_top: core_top as u32,
            core_bottom: core_bottom as u32,
            band_top: core_top.saturating_sub(pad) as u32,
            band_bottom: (core_bottom + pad).min(height as u64) as u32,
        });
    }
    out
}

/// Map a box detected in a band image back into page coordinates.
fn shift_text_box(mut text_box: TextBox, dy: u32) -> TextBox {
    if dy == 0 {
        return text_box;
    }
    let dy_i32 = dy as i32;
    text_box.rect = Rect::at(text_box.rect.left(), text_box.rect.top() + dy_i32)
        .of_size(text_box.rect.width(), text_box.rect.height());
    if let Some(points) = text_box.points.as_mut() {
        for point in points.iter_mut() {
            point.y += dy as f32;
        }
    }
    text_box
}

fn box_center_y(text_box: &TextBox) -> f32 {
    text_box.rect.top() as f32 + text_box.rect.height() as f32 / 2.0
}

/// True when `candidate` repeats a `previous` detection.
///
/// Plain IoU catches two full detections of the same line. The containment
/// arm catches the common cross-band case where one pass clips a line at the
/// band edge: the fragment lies almost entirely inside the complete box but
/// its IoU stays below the threshold.
fn duplicate_text_box(candidate: &Rect, previous: &Rect) -> bool {
    const IOU_THRESHOLD: f32 = 0.5;
    const CONTAINMENT_THRESHOLD: f32 = 0.8;
    if compute_iou(candidate, previous) > IOU_THRESHOLD {
        return true;
    }
    let x1 = candidate.left().max(previous.left());
    let y1 = candidate.top().max(previous.top());
    let x2 = (candidate.left() + candidate.width() as i32)
        .min(previous.left() + previous.width() as i32);
    let y2 = (candidate.top() + candidate.height() as i32)
        .min(previous.top() + previous.height() as i32);
    if x2 <= x1 || y2 <= y1 {
        return false;
    }
    let intersection = (x2 - x1) as f32 * (y2 - y1) as f32;
    let candidate_area = candidate.width() as f32 * candidate.height() as f32;
    let previous_area = previous.width() as f32 * previous.height() as f32;
    let smaller = candidate_area.min(previous_area);
    smaller > 0.0 && intersection / smaller > CONTAINMENT_THRESHOLD
}

fn is_duplicate_text_box(candidate: &TextBox, accepted: &[TextBox]) -> bool {
    accepted.iter().any(|previous| duplicate_text_box(&candidate.rect, &previous.rect))
}

/// One per-engine unit of work in the page pipeline.
struct PipelineTask {
    task_id: usize,
    band_index: usize,
    indices: Vec<usize>,
    boxes: Vec<TextBox>,
}

/// Result of one pipeline task, carrying the page-wide row indices back.
struct PipelineTaskOutcome {
    task_id: usize,
    engine_index: usize,
    band_index: usize,
    rows: usize,
    indices: Vec<usize>,
    ms: f64,
    outcome: OcrResult<Vec<RecognitionResult>>,
}

#[derive(Debug, Clone, Copy)]
struct PipelineBandReport {
    band_index: usize,
    band_top: u32,
    band_bottom: u32,
    det_ms: f64,
    detected: usize,
    kept: usize,
    deduped: usize,
}

fn select_region_recognition_strategy(
    enable_parallel: bool,
    region_count: usize,
) -> RegionRecognitionStrategy {
    if enable_parallel && region_count >= PARALLEL_RECOGNITION_MIN_REGIONS {
        RegionRecognitionStrategy::ExactWidthParallel
    } else {
        RegionRecognitionStrategy::Batch
    }
}

/// Estimated recognition cost of one text row.
///
/// The recognition canvas is 48 px high and keeps the crop's aspect ratio, so a
/// forward pass costs roughly proportional to the resized width. Rows narrower
/// than tall are padded to the canvas width, hence the lower bound of 1.0.
fn recognition_row_cost(text_box: &TextBox) -> f32 {
    let width = text_box.rect.width().max(1) as f32;
    let height = text_box.rect.height().max(1) as f32;
    48.0 * (width / height).max(1.0)
}

/// Assign row indices to `engines` buckets with LPT (longest processing time
/// first): visit rows by descending estimated cost and append each to the
/// engine with the smallest current load. Returns one index list per engine;
/// concatenating the lists is a permutation of `0..boxes.len()`.
fn partition_rows_lpt(boxes: &[TextBox], engines: usize) -> Vec<Vec<usize>> {
    let mut chunks: Vec<Vec<usize>> = (0..engines).map(|_| Vec::new()).collect();
    if engines == 0 {
        return chunks;
    }
    let mut order: Vec<usize> = (0..boxes.len()).collect();
    order.sort_by(|&a, &b| {
        recognition_row_cost(&boxes[b])
            .total_cmp(&recognition_row_cost(&boxes[a]))
            .then_with(|| a.cmp(&b))
    });
    let mut loads = vec![0.0f32; engines];
    for index in order {
        let engine_index = (0..engines)
            .min_by(|&a, &b| loads[a].total_cmp(&loads[b]).then_with(|| a.cmp(&b)))
            .expect("engines > 0");
        loads[engine_index] += recognition_row_cost(&boxes[index]);
        chunks[engine_index].push(index);
    }
    chunks
}

/// Write one engine's results back into the page-wide row slots.
///
/// `indices[i]` is the original row index of `results[i]`, so the final page
/// order follows the input boxes regardless of how rows were scheduled. The
/// length check keeps a misbehaving engine from silently shifting later rows.
fn place_engine_results(
    slots: &mut [Option<RecognitionResult>],
    indices: &[usize],
    results: Vec<RecognitionResult>,
) -> OcrResult<()> {
    if results.len() != indices.len() {
        return Err(OcrError::InvalidParameter(format!(
            "parallel recognition returned {} results for {} regions",
            results.len(),
            indices.len()
        )));
    }
    for (result, &index) in results.into_iter().zip(indices) {
        slots[index] = Some(result);
    }
    Ok(())
}

/// OCR result
#[derive(Debug, Clone)]
pub struct OcrResult_ {
    /// Recognized text
    pub text: String,
    /// Confidence score
    pub confidence: f32,
    /// Bounding box
    pub bbox: TextBox,
}

impl OcrResult_ {
    /// Create a new OCR result
    pub fn new(text: String, confidence: f32, bbox: TextBox) -> Self {
        Self {
            text,
            confidence,
            bbox,
        }
    }
}

/// OCR engine configuration
#[derive(Debug, Clone)]
pub struct OcrEngineConfig {
    /// Inference backend
    pub backend: Backend,
    /// Thread count
    pub thread_count: i32,
    /// Precision mode
    pub precision_mode: PrecisionMode,
    /// Detection options
    pub det_options: DetOptions,
    /// Recognition options
    pub rec_options: RecOptions,
    /// Orientation options (used when orientation model is enabled)
    pub ori_options: OriOptions,
    /// Whether to enable exact-width parallel recognition for multi-line images
    pub enable_parallel: bool,
    /// Number of independent recognition engines used for row-level parallelism
    /// (0 or 1 disables). Each engine owns its MNN interpreter/session and runs
    /// with one thread; rows are fanned out across engines.
    pub parallel_engines: usize,
    /// Minimum confidence threshold at result level (recognition results below this value will be filtered)
    pub min_result_confidence: f32,
    /// Minimum confidence threshold for orientation correction
    pub ori_min_confidence: f32,
}

impl Default for OcrEngineConfig {
    fn default() -> Self {
        Self {
            backend: Backend::CPU,
            thread_count: 4,
            precision_mode: PrecisionMode::Normal,
            det_options: DetOptions::default(),
            rec_options: RecOptions::default(),
            ori_options: OriOptions::default(),
            enable_parallel: true,
            parallel_engines: 0,
            min_result_confidence: 0.5,
            ori_min_confidence: 0.3,
        }
    }
}

impl OcrEngineConfig {
    /// Create new configuration
    pub fn new() -> Self {
        Self::default()
    }

    /// Set inference backend
    pub fn with_backend(mut self, backend: Backend) -> Self {
        self.backend = backend;
        self
    }

    /// Set thread count
    pub fn with_threads(mut self, threads: i32) -> Self {
        self.thread_count = threads;
        self
    }

    /// Set precision mode
    pub fn with_precision(mut self, precision: PrecisionMode) -> Self {
        self.precision_mode = precision;
        self
    }

    /// Set detection options
    pub fn with_det_options(mut self, options: DetOptions) -> Self {
        self.det_options = options;
        self
    }

    /// Set recognition options
    pub fn with_rec_options(mut self, options: RecOptions) -> Self {
        self.rec_options = options;
        self
    }

    /// Set orientation options
    pub fn with_ori_options(mut self, options: OriOptions) -> Self {
        self.ori_options = options;
        self
    }

    /// Enable/disable parallel processing
    ///
    /// When at least five text regions are detected, preprocessing is parallelized and each
    /// region keeps its exact tensor width to avoid padded batch inference.
    pub fn with_parallel(mut self, enable: bool) -> Self {
        self.enable_parallel = enable;
        self
    }

    /// Set the number of independent recognition engines for row-level parallelism
    pub fn with_parallel_engines(mut self, engines: usize) -> Self {
        self.parallel_engines = engines;
        self
    }

    /// Set minimum confidence threshold at result level
    ///
    /// Recognition results below this threshold will be filtered out.
    /// Recommended values: 0.5 (lenient), 0.7 (balanced), 0.9 (strict)
    pub fn with_min_result_confidence(mut self, threshold: f32) -> Self {
        self.min_result_confidence = threshold;
        self
    }

    /// Set minimum confidence threshold for orientation correction
    pub fn with_ori_min_confidence(mut self, threshold: f32) -> Self {
        self.ori_min_confidence = threshold;
        self
    }

    /// Fast mode preset
    pub fn fast() -> Self {
        Self {
            precision_mode: PrecisionMode::Low,
            det_options: DetOptions::fast(),
            ..Default::default()
        }
    }

    /// GPU mode preset (Metal)
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub fn gpu() -> Self {
        Self {
            backend: Backend::Metal,
            ..Default::default()
        }
    }

    /// GPU mode preset (OpenCL)
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    pub fn gpu() -> Self {
        Self {
            backend: Backend::OpenCL,
            ..Default::default()
        }
    }

    fn to_inference_config(&self) -> InferenceConfig {
        InferenceConfig {
            thread_count: self.thread_count,
            precision_mode: self.precision_mode,
            backend: self.backend,
            ..Default::default()
        }
    }
}

/// OCR engine
///
/// Encapsulates complete OCR pipeline, including text detection and recognition
///
/// # Example
///
/// ```ignore
/// use ocr_rs::{OcrEngine, OcrEngineConfig};
///
/// // Create engine
/// let engine = OcrEngine::new(
///     "det_model.mnn",
///     "rec_model.mnn",
///     "ppocr_keys.txt",
///     None,
/// )?;
///
/// // Recognize image
/// let image = image::open("test.jpg")?;
/// let results = engine.recognize(&image)?;
///
/// for result in results {
///     println!("{}: {:.2}", result.text, result.confidence);
/// }
/// ```
pub struct OcrEngine {
    det_model: DetModel,
    rec_model: RecModel,
    /// Extra per-row recognition engines used when `config.parallel_engines > 1`.
    parallel_rec_models: Vec<RecModel>,
    ori_model: Option<OriModel>,
    config: OcrEngineConfig,
}

impl OcrEngine {
    fn build_with_paths(
        det_model_path: &Path,
        rec_model_path: &Path,
        charset_path: &Path,
        ori_model_path: Option<&Path>,
        config: Option<OcrEngineConfig>,
    ) -> OcrResult<Self> {
        let config = normalize_parallel_config(config.unwrap_or_default())?;
        let inference_config = config.to_inference_config();

        // Optimization: Directly move the configuration to avoid multiple clones
        let det_options = config.det_options.clone();
        let rec_options = config.rec_options.clone();
        let ori_options = config.ori_options.clone();

        let det_model = DetModel::from_file(det_model_path, Some(inference_config.clone()))?
            .with_options(det_options);

        let rec_model =
            RecModel::from_file(rec_model_path, charset_path, Some(inference_config.clone()))?
                .with_options(rec_options);

        let parallel_rec_models = if config.parallel_engines > 1 {
            let mut per_engine = inference_config.clone();
            per_engine.thread_count = 1;
            let mut per_engine_options = config.rec_options.clone();
            per_engine_options.batch_size = 1;
            let mut models = Vec::with_capacity(config.parallel_engines);
            for _ in 0..config.parallel_engines {
                models.push(
                    RecModel::from_file(rec_model_path, charset_path, Some(per_engine.clone()))?
                        .with_options(per_engine_options.clone()),
                );
            }
            models
        } else {
            Vec::new()
        };

        let ori_model = match ori_model_path {
            Some(path) => {
                Some(OriModel::from_file(path, Some(inference_config))?.with_options(ori_options))
            }
            None => None,
        };

        Ok(Self {
            det_model,
            rec_model,
            parallel_rec_models,
            ori_model,
            config,
        })
    }

    /// Create OCR engine from model files
    ///
    /// # Parameters
    /// - `det_model_path`: Detection model file path
    /// - `rec_model_path`: Recognition model file path
    /// - `charset_path`: Charset file path
    /// - `config`: Optional engine configuration
    pub fn new(
        det_model_path: impl AsRef<Path>,
        rec_model_path: impl AsRef<Path>,
        charset_path: impl AsRef<Path>,
        config: Option<OcrEngineConfig>,
    ) -> OcrResult<Self> {
        Self::build_with_paths(
            det_model_path.as_ref(),
            rec_model_path.as_ref(),
            charset_path.as_ref(),
            None,
            config,
        )
    }

    /// Create OCR engine from model files with orientation model
    pub fn new_with_ori(
        det_model_path: impl AsRef<Path>,
        rec_model_path: impl AsRef<Path>,
        charset_path: impl AsRef<Path>,
        ori_model_path: impl AsRef<Path>,
        config: Option<OcrEngineConfig>,
    ) -> OcrResult<Self> {
        Self::build_with_paths(
            det_model_path.as_ref(),
            rec_model_path.as_ref(),
            charset_path.as_ref(),
            Some(ori_model_path.as_ref()),
            config,
        )
    }

    /// Create OCR engine from model bytes
    pub fn from_bytes(
        det_model_bytes: &[u8],
        rec_model_bytes: &[u8],
        charset_bytes: &[u8],
        config: Option<OcrEngineConfig>,
    ) -> OcrResult<Self> {
        let config = normalize_parallel_config(config.unwrap_or_default())?;
        let inference_config = config.to_inference_config();

        // Optimization: Directly move the configuration to avoid multiple clones
        let det_options = config.det_options.clone();
        let rec_options = config.rec_options.clone();

        let det_model = DetModel::from_bytes(det_model_bytes, Some(inference_config.clone()))?
            .with_options(det_options);

        let rec_model = RecModel::from_bytes_with_charset(
            rec_model_bytes,
            charset_bytes,
            Some(inference_config.clone()),
        )?
        .with_options(rec_options);

        let parallel_rec_models = if config.parallel_engines > 1 {
            let mut per_engine = inference_config;
            per_engine.thread_count = 1;
            let mut per_engine_options = config.rec_options.clone();
            per_engine_options.batch_size = 1;
            let mut models = Vec::with_capacity(config.parallel_engines);
            for _ in 0..config.parallel_engines {
                models.push(
                    RecModel::from_bytes_with_charset(
                        rec_model_bytes,
                        charset_bytes,
                        Some(per_engine.clone()),
                    )?
                    .with_options(per_engine_options.clone()),
                );
            }
            models
        } else {
            Vec::new()
        };

        Ok(Self {
            det_model,
            rec_model,
            parallel_rec_models,
            ori_model: None,
            config,
        })
    }

    /// Create OCR engine from model bytes with orientation model
    pub fn from_bytes_with_ori(
        det_model_bytes: &[u8],
        rec_model_bytes: &[u8],
        charset_bytes: &[u8],
        ori_model_bytes: &[u8],
        config: Option<OcrEngineConfig>,
    ) -> OcrResult<Self> {
        let config = config.unwrap_or_default();
        let inference_config = config.to_inference_config();

        let det_options = config.det_options.clone();
        let rec_options = config.rec_options.clone();
        let ori_options = config.ori_options.clone();

        let det_model = DetModel::from_bytes(det_model_bytes, Some(inference_config.clone()))?
            .with_options(det_options);

        let rec_model = RecModel::from_bytes_with_charset(
            rec_model_bytes,
            charset_bytes,
            Some(inference_config.clone()),
        )?
        .with_options(rec_options);

        let ori_model = OriModel::from_bytes(ori_model_bytes, Some(inference_config))?
            .with_options(ori_options);

        let parallel_rec_models = if config.parallel_engines > 1 {
            let mut per_engine = config.to_inference_config();
            per_engine.thread_count = 1;
            let mut per_engine_options = config.rec_options.clone();
            per_engine_options.batch_size = 1;
            let mut models = Vec::with_capacity(config.parallel_engines);
            for _ in 0..config.parallel_engines {
                models.push(
                    RecModel::from_bytes_with_charset(
                        rec_model_bytes,
                        charset_bytes,
                        Some(per_engine.clone()),
                    )?
                    .with_options(per_engine_options.clone()),
                );
            }
            models
        } else {
            Vec::new()
        };

        Ok(Self {
            det_model,
            rec_model,
            parallel_rec_models,
            ori_model: Some(ori_model),
            config,
        })
    }

    /// Create detection-only engine
    pub fn det_only(
        det_model_path: impl AsRef<Path>,
        config: Option<OcrEngineConfig>,
    ) -> OcrResult<DetOnlyEngine> {
        let config = config.unwrap_or_default();
        let inference_config = config.to_inference_config();

        let det_model = DetModel::from_file(det_model_path, Some(inference_config))?
            .with_options(config.det_options);

        Ok(DetOnlyEngine { det_model })
    }

    /// Create recognition-only engine
    pub fn rec_only(
        rec_model_path: impl AsRef<Path>,
        charset_path: impl AsRef<Path>,
        config: Option<OcrEngineConfig>,
    ) -> OcrResult<RecOnlyEngine> {
        let config = config.unwrap_or_default();
        let inference_config = config.to_inference_config();

        let rec_model = RecModel::from_file(rec_model_path, charset_path, Some(inference_config))?
            .with_options(config.rec_options);

        Ok(RecOnlyEngine { rec_model })
    }

    /// Perform complete OCR recognition
    ///
    /// # Parameters
    /// - `image`: Input image
    ///
    /// # Returns
    /// List of OCR results, each result contains text, confidence and bounding box
    pub fn recognize(&self, image: &DynamicImage) -> OcrResult<Vec<OcrResult_>> {
        self.recognize_with_options(image, &RecognizeOptions::default())
    }

    /// Perform OCR recognition with per-call options.
    ///
    /// [`RotatedTextMode::Disabled`] is the default and runs the same one-pass
    /// pipeline as [`Self::recognize`]. [`RotatedTextMode::Robust`] performs two
    /// additional detection passes and only recognizes horizontal candidates
    /// from those rotated images, keeping the added recognition work small.
    pub fn recognize_with_options(
        &self,
        image: &DynamicImage,
        options: &RecognizeOptions,
    ) -> OcrResult<Vec<OcrResult_>> {
        // 0. Orientation correction for full image (optional)
        let corrected_image = if let Some(ori_model) = self.ori_model.as_ref() {
            self.correct_orientation_with_model(ori_model, image.clone())
        } else {
            image.clone()
        };

        match options.rotated_text_mode {
            RotatedTextMode::Disabled => self.recognize_single_pass(&corrected_image),
            RotatedTextMode::DetectedOnly => {
                self.recognize_detected_text(&corrected_image, options.vertical_aspect_ratio)
            }
            RotatedTextMode::Robust => {
                self.recognize_robust(&corrected_image, options.vertical_aspect_ratio)
            }
        }
    }

    fn recognize_single_pass(&self, image: &DynamicImage) -> OcrResult<Vec<OcrResult_>> {
        // Bench-only experimental path; production never sets this variable.
        if let Some(config) = PagePipelineConfig::from_env() {
            if self.parallel_rec_models.len() > 1 {
                return self.recognize_page_pipeline(image, config);
            }
        }

        let trace = bench_trace_enabled();
        let page_started = std::time::Instant::now();
        let boxes = self.det_model.detect_expanded(image)?;
        if boxes.is_empty() {
            return Ok(Vec::new());
        }
        let box_count = boxes.len();
        let det_ms = page_started.elapsed().as_secs_f64() * 1000.0;

        let rec_started = std::time::Instant::now();
        let rec_results = self.recognize_regions(image, &boxes)?;
        let rec_ms = rec_started.elapsed().as_secs_f64() * 1000.0;
        let results = self.combine_results(rec_results, boxes);
        if trace {
            eprintln!(
                "[bench-page] mode=whole boxes={} results={} det_ms={:.2} rec_ms={:.2} total_ms={:.2}",
                box_count,
                results.len(),
                det_ms,
                rec_ms,
                page_started.elapsed().as_secs_f64() * 1000.0,
            );
        }
        Ok(results)
    }

    /// Bench-only page-level pipeline: split the page into horizontal bands,
    /// detect them one at a time on the calling thread, and hand each band's
    /// rows to independent recognition engines while the next band is detected.
    ///
    /// Reading order is preserved: cores tile the page top to bottom and each
    /// band keeps its detector's order. Rows are mapped back through page-wide
    /// slots, so scheduling across engines cannot reorder output. Cross-band
    /// duplicates are removed by owning each row's center in exactly one core
    /// and rejecting containment duplicates against already accepted rows.
    fn recognize_page_pipeline(
        &self,
        image: &DynamicImage,
        config: PagePipelineConfig,
    ) -> OcrResult<Vec<OcrResult_>> {
        let (width, height) = image.dimensions();
        let bands = page_bands(height, config.bands, config.overlap);
        if width == 0 || height == 0 || bands.is_empty() {
            let boxes = self.det_model.detect_expanded(image)?;
            if boxes.is_empty() {
                return Ok(Vec::new());
            }
            let rec_results = self.recognize_regions(image, &boxes)?;
            return Ok(self.combine_results(rec_results, boxes));
        }

        let engines = self.parallel_rec_models.len();
        let trace = bench_trace_enabled();
        let page_started = std::time::Instant::now();
        // Decode the page once; every band and engine reads the same buffer.
        let source = image.to_rgb8();

        let mut all_boxes: Vec<TextBox> = Vec::new();
        let mut slots: Vec<Option<RecognitionResult>> = Vec::new();
        let mut task_starts: Vec<(usize, usize)> = Vec::new();
        let mut band_reports: Vec<PipelineBandReport> = Vec::with_capacity(bands.len());
        let mut task_reports: Vec<(usize, usize, usize, f64)> = Vec::new();
        let mut duplicate_count = 0usize;

        let pipeline = std::thread::scope(|scope| -> OcrResult<()> {
            let (result_tx, result_rx) =
                std::sync::mpsc::channel::<PipelineTaskOutcome>();
            let mut senders = Vec::with_capacity(engines);
            let mut handles = Vec::with_capacity(engines);
            for (engine_index, model) in self.parallel_rec_models.iter().enumerate() {
                let (task_tx, task_rx) = std::sync::mpsc::channel::<PipelineTask>();
                senders.push(task_tx);
                let result_tx = result_tx.clone();
                let source = &source;
                handles.push(scope.spawn(move || {
                    while let Ok(task) = task_rx.recv() {
                        let started = std::time::Instant::now();
                        let outcome = model.recognize_regions_rgb(source, &task.boxes);
                        let ms = started.elapsed().as_secs_f64() * 1000.0;
                        let report = PipelineTaskOutcome {
                            task_id: task.task_id,
                            engine_index,
                            band_index: task.band_index,
                            rows: task.boxes.len(),
                            indices: task.indices,
                            ms,
                            outcome,
                        };
                        if result_tx.send(report).is_err() {
                            break;
                        }
                    }
                }));
            }
            drop(result_tx);

            let mut task_id = 0usize;
            let mut accepted: Vec<TextBox> = Vec::new();
            for (band_index, band) in bands.iter().enumerate() {
                let started = std::time::Instant::now();
                let band_height = band.band_bottom - band.band_top;
                let band_image = image.crop_imm(0, band.band_top, width, band_height);
                let detected = if config.match_det_scale {
                    let det_max_side = self.det_model.options().max_side_len;
                    let page_long_side = width.max(height);
                    let scale = if page_long_side > det_max_side {
                        det_max_side as f64 / page_long_side as f64
                    } else {
                        1.0
                    };
                    let band_max_side =
                        (width.max(band_height) as f64 * scale).round().max(1.0) as u32;
                    self.det_model
                        .detect_expanded_with_max_side(&band_image, band_max_side)?
                } else {
                    self.det_model.detect_expanded(&band_image)?
                };
                let det_ms = started.elapsed().as_secs_f64() * 1000.0;

                let detected_count = detected.len();
                let mut kept: Vec<TextBox> = Vec::with_capacity(detected_count);
                let mut band_duplicates = 0usize;
                for text_box in detected {
                    let text_box = shift_text_box(text_box, band.band_top);
                    let center = box_center_y(&text_box);
                    if center < band.core_top as f32 || center >= band.core_bottom as f32 {
                        // Neighbouring band owns this row; skipping it is not
                        // a duplicate, it is the core hand-off.
                        continue;
                    }
                    if is_duplicate_text_box(&text_box, &accepted) {
                        band_duplicates += 1;
                        continue;
                    }
                    kept.push(text_box);
                }
                duplicate_count += band_duplicates;

                // Reserve page-wide slots in detector order, then let each
                // engine receive an LPT-balanced subset of those row indices.
                let base = all_boxes.len();
                let kept_count = kept.len();
                all_boxes.extend(kept.iter().cloned());
                slots.extend(std::iter::repeat_with(|| None).take(kept_count));
                accepted.extend(kept.iter().cloned());
                let assignments = partition_rows_lpt(&kept, engines);
                for (engine_index, indices) in assignments.iter().enumerate() {
                    if indices.is_empty() {
                        continue;
                    }
                    let page_indices: Vec<usize> =
                        indices.iter().map(|&index| base + index).collect();
                    let chunk: Vec<TextBox> =
                        indices.iter().map(|&index| kept[index].clone()).collect();
                    task_starts.push((base, kept_count));
                    let task = PipelineTask {
                        task_id,
                        band_index,
                        indices: page_indices,
                        boxes: chunk,
                    };
                    senders[engine_index].send(task).map_err(|_| {
                        OcrError::InvalidParameter(
                            "page pipeline recognition worker exited early".into(),
                        )
                    })?;
                    task_id += 1;
                }

                band_reports.push(PipelineBandReport {
                    band_index,
                    band_top: band.band_top,
                    band_bottom: band.band_bottom,
                    det_ms,
                    detected: detected_count,
                    kept: kept_count,
                    deduped: band_duplicates,
                });
            }
            drop(senders);

            for handle in handles {
                if handle.join().is_err() {
                    return Err(OcrError::InvalidParameter(
                        "page pipeline recognition worker panicked".into(),
                    ));
                }
            }

            for task in result_rx {
                let (start, len) = task_starts[task.task_id];
                let results = task.outcome?;
                if results.len() != task.indices.len() {
                    return Err(OcrError::InvalidParameter(format!(
                        "page pipeline returned {} results for {} regions",
                        results.len(),
                        task.indices.len()
                    )));
                }
                task_reports.push((task.engine_index, task.band_index, task.rows, task.ms));
                for (result, &index) in results.into_iter().zip(task.indices.iter()) {
                    if index < start || index >= start + len {
                        return Err(OcrError::InvalidParameter(
                            "page pipeline result index out of its band range".into(),
                        ));
                    }
                    slots[index] = Some(result);
                }
            }
            Ok(())
        });
        pipeline?;

        if slots.iter().any(Option::is_none) {
            return Err(OcrError::InvalidParameter(
                "page pipeline left recognition slots unfilled".into(),
            ));
        }
        let rec_results: Vec<RecognitionResult> =
            slots.into_iter().map(|slot| slot.expect("slot checked above")).collect();
        let box_count = all_boxes.len();
        let results = self.combine_results(rec_results, all_boxes);

        if trace {
            let det_ms: f64 = band_reports.iter().map(|band| band.det_ms).sum();
            let rec_task_ms: f64 = task_reports.iter().map(|task| task.3).sum();
            let total_ms = page_started.elapsed().as_secs_f64() * 1000.0;
            eprintln!(
                "[bench-page] mode=pipeline bands={} overlap={} match_det_scale={} boxes={} results={} dup={} tasks={} det_ms={:.2} rec_span_ms={:.2} rec_task_ms={:.2} total_ms={:.2}",
                bands.len(),
                config.overlap,
                config.match_det_scale,
                box_count,
                results.len(),
                duplicate_count,
                task_reports.len(),
                det_ms,
                (total_ms - det_ms).max(0.0),
                rec_task_ms,
                total_ms,
            );
            for band in &band_reports {
                eprintln!(
                    "[bench-band] band={} y={}..{} detected={} kept={} dup={} det_ms={:.2}",
                    band.band_index,
                    band.band_top,
                    band.band_bottom,
                    band.detected,
                    band.kept,
                    band.deduped,
                    band.det_ms
                );
            }
            for (engine_index, band_index, rows, ms) in &task_reports {
                eprintln!(
                    "[bench-task] engine={} band={} rows={} ms={:.2}",
                    engine_index, band_index, rows, ms
                );
            }
        }
        Ok(results)
    }


    fn recognize_detected_text(
        &self,
        image: &DynamicImage,
        vertical_aspect_ratio: f32,
    ) -> OcrResult<Vec<OcrResult_>> {
        let boxes = self.det_model.detect_expanded(image)?;

        if boxes.is_empty() {
            return Ok(Vec::new());
        }

        let mut rec_results = self.recognize_regions(image, &boxes)?;

        for (index, text_box) in boxes.iter().enumerate() {
            if !is_vertical_box(text_box, vertical_aspect_ratio) {
                continue;
            }

            let variants = vertical_recognition_variants(text_box);
            let variant_results = self.rec_model.recognize_regions(image, &variants)?;
            if let Some(best) = variant_results
                .into_iter()
                .max_by(|a, b| a.confidence.total_cmp(&b.confidence))
            {
                if best.confidence > rec_results[index].confidence {
                    rec_results[index] = best;
                }
            }
        }

        Ok(self.combine_results(rec_results, boxes))
    }

    fn recognize_robust(
        &self,
        image: &DynamicImage,
        vertical_aspect_ratio: f32,
    ) -> OcrResult<Vec<OcrResult_>> {
        let mut results = self.recognize_detected_text(image, vertical_aspect_ratio)?;
        let (original_width, original_height) = image.dimensions();

        for turn in [QuarterTurn::Clockwise90, QuarterTurn::Clockwise270] {
            let rotated_image = turn.rotate(image);
            let rotated_boxes = self
                .det_model
                .detect_expanded(&rotated_image)?
                .into_iter()
                .filter(|text_box| is_horizontal_box(text_box, vertical_aspect_ratio))
                .collect::<Vec<_>>();

            if rotated_boxes.is_empty() {
                continue;
            }

            let rec_results = self.recognize_regions(&rotated_image, &rotated_boxes)?;
            let rotated_results = rec_results
                .into_iter()
                .zip(rotated_boxes)
                .filter(|(rec, _)| {
                    !rec.text.is_empty() && rec.confidence >= self.config.min_result_confidence
                })
                .map(|(rec, text_box)| {
                    OcrResult_::new(
                        rec.text,
                        rec.confidence,
                        turn.map_box_to_original(&text_box, original_width, original_height),
                    )
                });

            for result in rotated_results {
                merge_spatial_result(&mut results, result);
            }
        }

        sort_results_by_reading_order(&mut results);
        Ok(results)
    }

    fn recognize_regions(
        &self,
        image: &DynamicImage,
        boxes: &[TextBox],
    ) -> OcrResult<Vec<RecognitionResult>> {
        // Render regions directly into recognition tensors. Large pages use
        // exact-width tensors to avoid padding every line to the widest region.
        if self.parallel_rec_models.len() > 1 && boxes.len() >= PARALLEL_RECOGNITION_MIN_REGIONS {
            return self.recognize_regions_parallel_engines(image, boxes);
        }
        match select_region_recognition_strategy(self.config.enable_parallel, boxes.len()) {
            RegionRecognitionStrategy::Batch => self.rec_model.recognize_regions(image, boxes),
            RegionRecognitionStrategy::ExactWidthParallel => self
                .rec_model
                .recognize_regions_exact_parallel(image, boxes),
        }
    }

    /// Fan text rows out across independent recognition engines. Each engine
    /// owns its own MNN interpreter/session and runs single-threaded.
    fn recognize_regions_parallel_engines(
        &self,
        image: &DynamicImage,
        boxes: &[TextBox],
    ) -> OcrResult<Vec<RecognitionResult>> {
        let engines = self.parallel_rec_models.len();
        // Balance independent engines by estimated recognition cost instead of
        // round-robin: pages are dense, so `index % engines` can leave one
        // engine with every long row. The original row index travels with each
        // chunk so results are restored to input order below.
        let assignments = partition_rows_lpt(boxes, engines);
        let chunks: Vec<Vec<TextBox>> = assignments
            .iter()
            .map(|indices| indices.iter().map(|&index| boxes[index].clone()).collect())
            .collect();
        // Decode the page once; every engine reads the same RGB buffer.
        let source = image.to_rgb8();
        let outcomes = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(engines);
            for (engine_index, chunk) in chunks.into_iter().enumerate() {
                let model = &self.parallel_rec_models[engine_index];
                let source = &source;
                handles.push((
                    engine_index,
                    scope.spawn(move || model.recognize_regions_rgb(source, &chunk)),
                ));
            }
            handles
                .into_iter()
                .map(|(engine_index, handle)| {
                    let outcome = match handle.join() {
                        Ok(outcome) => outcome,
                        Err(_) => Err(OcrError::InvalidParameter(
                            "parallel recognition worker panicked".into(),
                        )),
                    };
                    (engine_index, outcome)
                })
                .collect::<Vec<_>>()
        });
        let mut slots: Vec<Option<RecognitionResult>> =
            (0..boxes.len()).map(|_| None).collect();
        for (engine_index, outcome) in outcomes {
            place_engine_results(&mut slots, &assignments[engine_index], outcome?)?;
        }
        Ok(slots
            .into_iter()
            .map(|slot| slot.expect("every parallel recognition slot is filled"))
            .collect())
    }

    fn combine_results(
        &self,
        rec_results: Vec<RecognitionResult>,
        boxes: Vec<TextBox>,
    ) -> Vec<OcrResult_> {
        rec_results
            .into_iter()
            .zip(boxes)
            .filter(|(rec, _)| {
                !rec.text.is_empty() && rec.confidence >= self.config.min_result_confidence
            })
            .map(|(rec, bbox)| OcrResult_::new(rec.text, rec.confidence, bbox))
            .collect()
    }

    /// Perform detection only
    pub fn detect(&self, image: &DynamicImage) -> OcrResult<Vec<TextBox>> {
        self.det_model.detect(image)
    }

    /// Perform recognition only (requires pre-cropped text line images)
    pub fn recognize_text(&self, image: &DynamicImage) -> OcrResult<RecognitionResult> {
        self.rec_model.recognize(image)
    }

    /// Batch recognize text line images
    pub fn recognize_batch(&self, images: &[DynamicImage]) -> OcrResult<Vec<RecognitionResult>> {
        self.rec_model.recognize_batch(images)
    }

    /// Get orientation model reference (if enabled)
    pub fn ori_model(&self) -> Option<&OriModel> {
        self.ori_model.as_ref()
    }

    /// Get detection model reference
    pub fn det_model(&self) -> &DetModel {
        &self.det_model
    }

    /// Get recognition model reference
    pub fn rec_model(&self) -> &RecModel {
        &self.rec_model
    }

    /// Get configuration
    pub fn config(&self) -> &OcrEngineConfig {
        &self.config
    }

    fn correct_orientation_with_model(
        &self,
        ori_model: &OriModel,
        image: DynamicImage,
    ) -> DynamicImage {
        let result = match ori_model.classify(&image) {
            Ok(result) => result,
            Err(_) => return image,
        };

        if !result.is_valid(self.config.ori_min_confidence) {
            return image;
        }

        if result.angle.rem_euclid(360) == 0 {
            return image;
        }

        rotate_by_angle(&image, result.angle)
    }
}

#[derive(Debug, Clone, Copy)]
enum QuarterTurn {
    Clockwise90,
    Clockwise270,
}

impl QuarterTurn {
    fn rotate(self, image: &DynamicImage) -> DynamicImage {
        match self {
            Self::Clockwise90 => image.rotate90(),
            Self::Clockwise270 => image.rotate270(),
        }
    }

    fn map_box_to_original(
        self,
        text_box: &TextBox,
        original_width: u32,
        original_height: u32,
    ) -> TextBox {
        let points = text_box_points(text_box).map(|point| {
            let mapped = match self {
                Self::Clockwise90 => {
                    Point::new(point.y, original_height.saturating_sub(1) as f32 - point.x)
                }
                Self::Clockwise270 => {
                    Point::new(original_width.saturating_sub(1) as f32 - point.y, point.x)
                }
            };
            Point::new(
                mapped.x.clamp(0.0, original_width.saturating_sub(1) as f32),
                mapped
                    .y
                    .clamp(0.0, original_height.saturating_sub(1) as f32),
            )
        });
        let points = order_box_points(points);
        let rect = rect_for_points(&points, original_width, original_height)
            .unwrap_or_else(|| Rect::at(0, 0).of_size(1, 1));

        TextBox::with_points(rect, text_box.score, points)
    }
}

fn box_dimensions(text_box: &TextBox) -> (f32, f32) {
    if let Some(points) = text_box.points {
        let width = point_distance(points[0], points[1]).max(point_distance(points[3], points[2]));
        let height = point_distance(points[0], points[3]).max(point_distance(points[1], points[2]));
        (width.max(1.0), height.max(1.0))
    } else {
        (
            text_box.rect.width().max(1) as f32,
            text_box.rect.height().max(1) as f32,
        )
    }
}

fn is_vertical_box(text_box: &TextBox, aspect_ratio: f32) -> bool {
    let (width, height) = box_dimensions(text_box);
    height / width.max(1.0) >= aspect_ratio
}

fn is_horizontal_box(text_box: &TextBox, aspect_ratio: f32) -> bool {
    let (width, height) = box_dimensions(text_box);
    width / height.max(1.0) >= aspect_ratio
}

fn vertical_recognition_variants(text_box: &TextBox) -> [TextBox; 2] {
    let [top_left, top_right, bottom_right, bottom_left] = text_box_points(text_box);
    [
        TextBox::with_points(
            text_box.rect,
            text_box.score,
            [bottom_left, top_left, top_right, bottom_right],
        ),
        TextBox::with_points(
            text_box.rect,
            text_box.score,
            [top_right, bottom_right, bottom_left, top_left],
        ),
    ]
}

fn text_box_points(text_box: &TextBox) -> [Point<f32>; 4] {
    text_box.points.unwrap_or_else(|| {
        let left = text_box.rect.left() as f32;
        let top = text_box.rect.top() as f32;
        let right = left + text_box.rect.width().saturating_sub(1) as f32;
        let bottom = top + text_box.rect.height().saturating_sub(1) as f32;
        [
            Point::new(left, top),
            Point::new(right, top),
            Point::new(right, bottom),
            Point::new(left, bottom),
        ]
    })
}

fn order_box_points(points: [Point<f32>; 4]) -> [Point<f32>; 4] {
    let mut top_left = points[0];
    let mut top_right = points[0];
    let mut bottom_right = points[0];
    let mut bottom_left = points[0];

    for point in points {
        if point.x + point.y < top_left.x + top_left.y {
            top_left = point;
        }
        if point.x + point.y > bottom_right.x + bottom_right.y {
            bottom_right = point;
        }
        if point.x - point.y > top_right.x - top_right.y {
            top_right = point;
        }
        if point.x - point.y < bottom_left.x - bottom_left.y {
            bottom_left = point;
        }
    }

    [top_left, top_right, bottom_right, bottom_left]
}

fn rect_for_points(points: &[Point<f32>; 4], image_width: u32, image_height: u32) -> Option<Rect> {
    let min_x = points
        .iter()
        .map(|point| point.x)
        .fold(f32::INFINITY, f32::min)
        .floor()
        .max(0.0) as u32;
    let min_y = points
        .iter()
        .map(|point| point.y)
        .fold(f32::INFINITY, f32::min)
        .floor()
        .max(0.0) as u32;
    let max_x = points
        .iter()
        .map(|point| point.x)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil()
        .min(image_width as f32) as u32;
    let max_y = points
        .iter()
        .map(|point| point.y)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil()
        .min(image_height as f32) as u32;

    if max_x <= min_x || max_y <= min_y {
        return None;
    }

    Some(Rect::at(min_x as i32, min_y as i32).of_size(max_x - min_x, max_y - min_y))
}

fn point_distance(a: Point<f32>, b: Point<f32>) -> f32 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    (dx * dx + dy * dy).sqrt()
}

fn merge_spatial_result(results: &mut Vec<OcrResult_>, candidate: OcrResult_) {
    if let Some(existing) = results.iter_mut().find(|result| {
        compute_iou(&result.bbox.rect, &candidate.bbox.rect) >= ROTATED_RESULT_IOU_THRESHOLD
    }) {
        if candidate.confidence > existing.confidence {
            *existing = candidate;
        }
    } else {
        results.push(candidate);
    }
}

fn sort_results_by_reading_order(results: &mut [OcrResult_]) {
    // Mirrors qppocr's `sort_reading_order`: sort by the top-left corner's y
    // (the x-sorted corner order makes pts[0] the left-upper one), then pull
    // each box left while it shares a line (|dy| < 10) with its neighbour.
    // Using the rect's top instead scrambles 90°-rotated columns, whose
    // bounding boxes have different tops even on the same visual line.
    let anchor = |r: &OcrResult_| {
        r.bbox
            .points
            .map(|p| (p[0].x, p[0].y))
            .unwrap_or((r.bbox.rect.left() as f32, r.bbox.rect.top() as f32))
    };
    results.sort_by(|a, b| {
        let (ax, ay) = anchor(a);
        let (bx, by) = anchor(b);
        ay.partial_cmp(&by)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(ax.partial_cmp(&bx).unwrap_or(std::cmp::Ordering::Equal))
    });
    let n = results.len();
    for i in 0..n.saturating_sub(1) {
        let mut j = i + 1;
        while j > 0 {
            j -= 1;
            let (ax, ay) = anchor(&results[j + 1]);
            let (bx, by) = anchor(&results[j]);
            if (ay - by).abs() < 10.0 && ax < bx {
                results.swap(j, j + 1);
            } else {
                break;
            }
        }
    }
}

/// Builder for OCR engine
pub struct OcrEngineBuilder {
    det_model_path: Option<PathBuf>,
    rec_model_path: Option<PathBuf>,
    charset_path: Option<PathBuf>,
    ori_model_path: Option<PathBuf>,
    config: Option<OcrEngineConfig>,
}

impl Default for OcrEngineBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl OcrEngineBuilder {
    /// Create a new builder
    pub fn new() -> Self {
        Self {
            det_model_path: None,
            rec_model_path: None,
            charset_path: None,
            ori_model_path: None,
            config: None,
        }
    }

    /// Set detection model path
    pub fn with_det_model_path(mut self, path: impl AsRef<Path>) -> Self {
        self.det_model_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Set recognition model path
    pub fn with_rec_model_path(mut self, path: impl AsRef<Path>) -> Self {
        self.rec_model_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Set charset path
    pub fn with_charset_path(mut self, path: impl AsRef<Path>) -> Self {
        self.charset_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Set orientation model path
    pub fn with_ori_model_path(mut self, path: impl AsRef<Path>) -> Self {
        self.ori_model_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Set engine configuration
    pub fn with_config(mut self, config: OcrEngineConfig) -> Self {
        self.config = Some(config);
        self
    }

    /// Build OCR engine
    pub fn build(self) -> OcrResult<OcrEngine> {
        let det_model_path = self
            .det_model_path
            .ok_or_else(|| OcrError::InvalidParameter("Missing det_model_path".to_string()))?;
        let rec_model_path = self
            .rec_model_path
            .ok_or_else(|| OcrError::InvalidParameter("Missing rec_model_path".to_string()))?;
        let charset_path = self
            .charset_path
            .ok_or_else(|| OcrError::InvalidParameter("Missing charset_path".to_string()))?;

        OcrEngine::build_with_paths(
            det_model_path.as_path(),
            rec_model_path.as_path(),
            charset_path.as_path(),
            self.ori_model_path.as_deref(),
            self.config,
        )
    }
}

/// Detection-only engine
pub struct DetOnlyEngine {
    det_model: DetModel,
}

impl DetOnlyEngine {
    /// Detect text regions in image
    pub fn detect(&self, image: &DynamicImage) -> OcrResult<Vec<TextBox>> {
        self.det_model.detect(image)
    }

    /// Detect and return cropped images
    pub fn detect_and_crop(&self, image: &DynamicImage) -> OcrResult<Vec<(DynamicImage, TextBox)>> {
        self.det_model.detect_and_crop(image)
    }

    /// Get detection model reference
    pub fn model(&self) -> &DetModel {
        &self.det_model
    }
}

/// Recognition-only engine
pub struct RecOnlyEngine {
    rec_model: RecModel,
}

impl RecOnlyEngine {
    /// Recognize a single image
    pub fn recognize(&self, image: &DynamicImage) -> OcrResult<RecognitionResult> {
        self.rec_model.recognize(image)
    }

    /// Return text only
    pub fn recognize_text(&self, image: &DynamicImage) -> OcrResult<String> {
        self.rec_model.recognize_text(image)
    }

    /// Batch recognition
    pub fn recognize_batch(&self, images: &[DynamicImage]) -> OcrResult<Vec<RecognitionResult>> {
        self.rec_model.recognize_batch(images)
    }

    /// Get recognition model reference
    pub fn model(&self) -> &RecModel {
        &self.rec_model
    }
}

/// Convenience function: recognize from file
///
/// # Example
///
/// ```ignore
/// let results = ocr_rs::ocr_file(
///     "test.jpg",
///     "det_model.mnn",
///     "rec_model.mnn",
///     "ppocr_keys.txt",
/// )?;
/// ```
pub fn ocr_file(
    image_path: impl AsRef<Path>,
    det_model_path: impl AsRef<Path>,
    rec_model_path: impl AsRef<Path>,
    charset_path: impl AsRef<Path>,
) -> OcrResult<Vec<OcrResult_>> {
    let image = image::open(image_path)?;
    let engine = OcrEngine::new(det_model_path, rec_model_path, charset_path, None)?;
    engine.recognize(&image)
}

/// Convenience function: recognize from file with orientation model
pub fn ocr_file_with_ori(
    image_path: impl AsRef<Path>,
    det_model_path: impl AsRef<Path>,
    rec_model_path: impl AsRef<Path>,
    charset_path: impl AsRef<Path>,
    ori_model_path: impl AsRef<Path>,
) -> OcrResult<Vec<OcrResult_>> {
    let image = image::open(image_path)?;
    let engine = OcrEngine::new_with_ori(
        det_model_path,
        rec_model_path,
        charset_path,
        ori_model_path,
        None,
    )?;
    engine.recognize(&image)
}

fn rotate_by_angle(image: &DynamicImage, angle: i32) -> DynamicImage {
    // The model reports rotation from horizontal; rotate back to correct.
    match angle.rem_euclid(360) {
        90 => DynamicImage::ImageRgb8(image::imageops::rotate270(&image.to_rgb8())),
        180 => DynamicImage::ImageRgb8(image::imageops::rotate180(&image.to_rgb8())),
        270 => DynamicImage::ImageRgb8(image::imageops::rotate90(&image.to_rgb8())),
        _ => image.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_strategy_uses_exact_width_only_for_multi_line_pages() {
        assert_eq!(
            select_region_recognition_strategy(true, 5),
            RegionRecognitionStrategy::ExactWidthParallel
        );
        assert_eq!(
            select_region_recognition_strategy(true, 4),
            RegionRecognitionStrategy::Batch
        );
        assert_eq!(
            select_region_recognition_strategy(false, 12),
            RegionRecognitionStrategy::Batch
        );
    }

    #[test]
    fn test_ocr_result() {
        let bbox = TextBox::new(imageproc::rect::Rect::at(0, 0).of_size(100, 20), 0.9);
        let result = OcrResult_::new("Hello".to_string(), 0.95, bbox);

        assert_eq!(result.text, "Hello");
        assert_eq!(result.confidence, 0.95);
    }

    #[test]
    fn recognize_options_are_disabled_by_default() {
        let options = RecognizeOptions::default();

        assert_eq!(options.rotated_text_mode(), RotatedTextMode::Disabled);
        assert_eq!(options.vertical_aspect_ratio(), 1.5);
    }

    #[test]
    fn recognize_options_ignore_invalid_aspect_ratios() {
        let options = RecognizeOptions::new()
            .with_vertical_aspect_ratio(2.0)
            .with_vertical_aspect_ratio(f32::NAN)
            .with_vertical_aspect_ratio(0.5);

        assert_eq!(options.vertical_aspect_ratio(), 2.0);
    }

    #[test]
    fn quarter_turns_map_boxes_back_to_original_coordinates() {
        let clockwise_90_box = TextBox::with_points(
            Rect::at(30, 10).of_size(9, 29),
            0.9,
            [
                Point::new(30.0, 10.0),
                Point::new(39.0, 10.0),
                Point::new(39.0, 39.0),
                Point::new(30.0, 39.0),
            ],
        );
        let clockwise_270_box = TextBox::with_points(
            Rect::at(20, 60).of_size(9, 29),
            0.9,
            [
                Point::new(20.0, 60.0),
                Point::new(29.0, 60.0),
                Point::new(29.0, 89.0),
                Point::new(20.0, 89.0),
            ],
        );

        let from_90 = QuarterTurn::Clockwise90.map_box_to_original(&clockwise_90_box, 100, 60);
        let from_270 = QuarterTurn::Clockwise270.map_box_to_original(&clockwise_270_box, 100, 60);

        for mapped in [from_90, from_270] {
            assert_eq!(mapped.rect.left(), 10);
            assert_eq!(mapped.rect.top(), 20);
            assert_eq!(mapped.rect.width(), 29);
            assert_eq!(mapped.rect.height(), 9);
            assert!(is_horizontal_box(&mapped, 1.5));
        }
    }

    #[test]
    fn vertical_variants_turn_a_tall_box_into_horizontal_regions() {
        let text_box = TextBox::new(Rect::at(10, 20).of_size(20, 80), 0.9);

        let variants = vertical_recognition_variants(&text_box);

        assert!(variants
            .iter()
            .all(|variant| is_horizontal_box(variant, 1.5)));
    }

    #[test]
    fn merge_spatial_result_keeps_only_the_highest_confidence() {
        let bbox = TextBox::new(Rect::at(10, 20).of_size(20, 80), 0.9);
        let mut results = vec![OcrResult_::new("低".into(), 0.6, bbox.clone())];

        merge_spatial_result(&mut results, OcrResult_::new("高".into(), 0.9, bbox));

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].text, "高");
        assert_eq!(results[0].confidence, 0.9);
    }

    fn row_box(width: u32, height: u32) -> TextBox {
        TextBox::new(Rect::at(0, 0).of_size(width, height), 0.9)
    }

    fn chunk_load(boxes: &[TextBox], indices: &[usize]) -> f32 {
        indices
            .iter()
            .map(|&index| recognition_row_cost(&boxes[index]))
            .sum()
    }

    #[test]
    fn lpt_balances_estimated_width_across_engines() {
        let boxes: Vec<TextBox> = [100, 80, 60, 40, 20]
            .into_iter()
            .map(|width| row_box(width, 10))
            .collect();

        let chunks = partition_rows_lpt(&boxes, 2);

        assert_eq!(chunks.len(), 2);
        assert!(chunks.iter().all(|chunk| !chunk.is_empty()));
        let loads: Vec<f32> = chunks
            .iter()
            .map(|chunk| chunk_load(&boxes, chunk))
            .collect();
        // LPT leaves at most the cost of the last (shortest) row unmatched.
        assert!((loads[0] - loads[1]).abs() <= recognition_row_cost(&boxes[4]));
    }

    #[test]
    fn lpt_assigns_the_widest_row_first() {
        let boxes = vec![row_box(10, 10), row_box(100, 10)];

        let chunks = partition_rows_lpt(&boxes, 2);

        assert_eq!(chunks[0], vec![1]);
        assert_eq!(chunks[1], vec![0]);
    }

    #[test]
    fn lpt_visits_rows_in_descending_cost_for_a_single_engine() {
        let boxes = vec![row_box(30, 10), row_box(100, 10), row_box(50, 10)];

        let chunks = partition_rows_lpt(&boxes, 1);

        assert_eq!(chunks, vec![vec![1, 2, 0]]);
    }

    #[test]
    fn lpt_handles_empty_single_and_asymmetric_pages() {
        assert!(partition_rows_lpt(&[], 4).iter().all(Vec::is_empty));
        assert!(partition_rows_lpt(&[], 0).is_empty());

        let boxes = vec![row_box(10, 10), row_box(1, 500), row_box(3, 400)];
        for engines in [1, 2, 4] {
            let chunks = partition_rows_lpt(&boxes, engines);
            assert_eq!(chunks.len(), engines);
            let mut assigned: Vec<usize> = chunks.into_iter().flatten().collect();
            assigned.sort_unstable();
            assert_eq!(assigned, vec![0, 1, 2], "engines={engines}");
        }
        // A tall thin row is padded to the 48 px canvas rather than costing
        // less than a short one.
        assert_eq!(recognition_row_cost(&row_box(1, 500)), 48.0);
    }

    #[test]
    fn lpt_partitions_cover_every_row_exactly_once() {
        let boxes: Vec<TextBox> = (0..17)
            .map(|index| row_box(7 + (index * 13) % 61, 8 + (index * 5) % 23))
            .collect();

        for engines in [1, 2, 3, 4, 8] {
            let chunks = partition_rows_lpt(&boxes, engines);
            let mut assigned: Vec<usize> = chunks.into_iter().flatten().collect();
            assigned.sort_unstable();
            assert_eq!(assigned, (0..boxes.len()).collect::<Vec<_>>(), "engines={engines}");
        }
    }

    #[test]
    fn engine_results_are_restored_to_input_row_order() {
        let boxes: Vec<TextBox> = (0..9).map(|index| row_box(10 + index * 9, 10)).collect();
        let chunks = partition_rows_lpt(&boxes, 4);
        let mut slots: Vec<Option<RecognitionResult>> =
            (0..boxes.len()).map(|_| None).collect();

        for indices in &chunks {
            let results = indices
                .iter()
                .map(|&index| RecognitionResult::new(format!("row-{index}"), 0.9, Vec::new()))
                .collect();
            place_engine_results(&mut slots, indices, results).unwrap();
        }

        let texts: Vec<String> = slots
            .into_iter()
            .map(|slot| slot.expect("all rows filled").text)
            .collect();
        let expected: Vec<String> = (0..boxes.len()).map(|index| format!("row-{index}")).collect();
        assert_eq!(texts, expected);
    }

    #[test]
    fn page_bands_tile_the_page_and_share_the_requested_overlap() {
        let bands = page_bands(300, 3, 60);

        assert_eq!(bands.len(), 3);
        assert_eq!(bands[0].core_top, 0);
        assert_eq!(bands[0].core_bottom, 100);
        assert_eq!(bands[1].core_top, 100);
        assert_eq!(bands[1].core_bottom, 200);
        assert_eq!(bands[2].core_top, 200);
        assert_eq!(bands[2].core_bottom, 300);
        assert_eq!(bands[0].band_top, 0);
        assert_eq!(bands[0].band_bottom, 130);
        assert_eq!(bands[1].band_top, 70);
        assert_eq!(bands[1].band_bottom, 230);
        assert_eq!(bands[2].band_top, 170);
        assert_eq!(bands[2].band_bottom, 300);
        // Neighbouring detection bands share exactly the configured overlap.
        assert_eq!(bands[0].band_bottom - bands[1].band_top, 60);
        assert_eq!(bands[1].band_bottom - bands[2].band_top, 60);
    }

    #[test]
    fn page_bands_handle_tiny_zero_and_overlapping_inputs() {
        assert!(page_bands(0, 6, 64).is_empty());

        let tiny = page_bands(5, 8, 64);
        assert_eq!(tiny.len(), 5);
        assert_eq!(
            tiny.iter().map(|band| (band.core_top, band.core_bottom)).collect::<Vec<_>>(),
            vec![(0, 1), (1, 2), (2, 3), (3, 4), (4, 5)]
        );
        assert!(tiny.iter().all(|band| band.band_top == 0 && band.band_bottom == 5));

        // Overlap larger than a core must not make the page range invalid.
        let wide = page_bands(100, 4, 500);
        assert_eq!(wide.len(), 4);
        assert!(wide.iter().all(|band| band.band_top == 0 && band.band_bottom == 100));
    }

    #[test]
    fn shift_text_box_moves_vertical_coordinates_only() {
        let text_box = TextBox::with_points(
            Rect::at(20, 10).of_size(80, 30),
            0.9,
            [
                Point::new(20.0, 10.0),
                Point::new(100.0, 10.0),
                Point::new(100.0, 40.0),
                Point::new(20.0, 40.0),
            ],
        );

        let shifted = shift_text_box(text_box, 140);

        assert_eq!(shifted.rect.left(), 20);
        assert_eq!(shifted.rect.top(), 150);
        assert_eq!(shifted.rect.width(), 80);
        assert_eq!(shifted.rect.height(), 30);
        let points = shifted.points.expect("points survive the shift");
        assert_eq!(points[0], Point::new(20.0, 150.0));
        assert_eq!(points[2], Point::new(100.0, 180.0));
    }

    #[test]
    fn duplicate_text_box_rejects_full_overlap_and_contained_fragments() {
        let full = Rect::at(100, 100).of_size(200, 30);
        let nearby = Rect::at(104, 101).of_size(200, 30);
        let clipped = Rect::at(100, 100).of_size(200, 10);
        let next_line = Rect::at(100, 140).of_size(200, 30);

        assert!(duplicate_text_box(&nearby, &full));
        assert!(duplicate_text_box(&clipped, &full));
        assert!(!duplicate_text_box(&next_line, &full));
        assert!(!duplicate_text_box(&Rect::at(320, 100).of_size(150, 30), &full));
    }

    #[test]
    fn band_core_ownership_covers_multi_line_rows_exactly_once() {
        let bands = page_bands(640, 4, 64);
        // Four line-height rows straddling the core boundaries at 160/320/480.
        let centers = [10.0, 159.0, 161.0, 319.0, 321.0, 479.0, 481.0, 630.0];

        for center in centers {
            let owners: Vec<usize> = bands
                .iter()
                .enumerate()
                .filter(|(_, band)| {
                    center >= band.core_top as f32 && center < band.core_bottom as f32
                })
                .map(|(index, _)| index)
                .collect();
            assert_eq!(owners.len(), 1, "center {center} owned by {owners:?}");
        }
    }
}
