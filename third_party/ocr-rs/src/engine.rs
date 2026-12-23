//! OCR Engine
//!
//! Provides complete OCR pipeline encapsulation, performs detection and recognition in one call

use image::{DynamicImage, GenericImageView, RgbImage};
use imageproc::point::Point;
use imageproc::rect::Rect;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::det::{DetModel, DetOptions};
use crate::error::{OcrError, OcrResult};
use crate::mnn::{Backend, InferenceConfig, PrecisionMode};
use crate::ori::{OriModel, OriOptions};
use crate::postprocess::{compute_iou, TextBox};
use crate::rec::{RecModel, RecOptions, RecTimings, RecognitionResult};

const PARALLEL_RECOGNITION_MIN_REGIONS: usize = 5;
const ROTATED_RESULT_IOU_THRESHOLD: f32 = 0.5;

/// Stage timings for one engine call, in milliseconds.
///
/// The values are observational only: they never feed back into detection,
/// recognition or layout. `ocr_ms` is the wall clock of the whole call, so
/// `preprocess_ms + det_ms + rec_ms` may be smaller when work such as image
/// decoding, the orientation model or result assembly is not part of a stage.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Timings {
    /// Crop plan, per-row crop/resize/normalize and batch packing.
    pub preprocess_ms: f64,
    /// Detection inference and box post-processing.
    pub det_ms: f64,
    /// Recognition inference and CTC decoding.
    pub rec_ms: f64,
    /// Wall clock of the whole engine call.
    pub ocr_ms: f64,
}

impl Timings {
    fn add_det(&mut self, ms: f64) {
        self.det_ms += ms;
    }

    fn add_rec(&mut self, rec: RecTimings) {
        self.preprocess_ms += rec.preprocess_ms;
        self.rec_ms += rec.rec_ms;
    }
}

/// Bench-only stderr tracing, off unless the harness asks for it.
fn bench_trace_enabled() -> bool {
    matches!(std::env::var("OCR_RS_BENCH_TRACE").as_deref(), Ok("1"))
}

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

/// Split rows into the same contiguous batches the serial recognizer builds,
/// then hand whole batches to engines round-robin.
///
/// The serial path feeds `batch_size` consecutive rows to one forward and pads
/// them to the widest row *in that batch*. Recognition output depends on that
/// padding, so a parallel run only reproduces the serial output byte for byte
/// when every forward keeps the same padding group. Assigning whole batches
/// preserves the serial grouping; with `batch_size == 1` any assignment is
/// equivalent, and the cost-balanced LPT split schedules long rows better.
fn partition_recognition_rows(
    boxes: &[TextBox],
    engines: usize,
    batch_size: usize,
) -> Vec<Vec<usize>> {
    let batch_size = batch_size.max(1);
    if batch_size == 1 {
        return partition_rows_lpt(boxes, engines);
    }
    let mut chunks: Vec<Vec<usize>> = (0..engines).map(|_| Vec::new()).collect();
    if engines == 0 {
        return chunks;
    }
    for (batch, rows) in boxes.chunks(batch_size).enumerate() {
        let start = batch * batch_size;
        chunks[batch % engines].extend(start..start + rows.len());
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
            // Keep the serial recognizer's batch size: the parallel split then
            // hands each engine whole serial batches, so per-row padding (and
            // therefore the decoded text) matches a single-engine run exactly.
            per_engine_options.batch_size = config.rec_options.batch_size.max(1);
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
            // Keep the serial recognizer's batch size: the parallel split then
            // hands each engine whole serial batches, so per-row padding (and
            // therefore the decoded text) matches a single-engine run exactly.
            per_engine_options.batch_size = config.rec_options.batch_size.max(1);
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
            // Keep the serial recognizer's batch size: the parallel split then
            // hands each engine whole serial batches, so per-row padding (and
            // therefore the decoded text) matches a single-engine run exactly.
            per_engine_options.batch_size = config.rec_options.batch_size.max(1);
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
        self.recognize_with_options_inner(image, options, None)
    }

    /// [`Self::recognize`] plus a stage breakdown.
    pub fn recognize_timed(
        &self,
        image: &DynamicImage,
    ) -> OcrResult<(Vec<OcrResult_>, Timings)> {
        self.recognize_with_options_timed(image, &RecognizeOptions::default())
    }

    /// [`Self::recognize_with_options`] plus a stage breakdown.
    pub fn recognize_with_options_timed(
        &self,
        image: &DynamicImage,
        options: &RecognizeOptions,
    ) -> OcrResult<(Vec<OcrResult_>, Timings)> {
        let overall = Instant::now();
        let mut timings = Timings::default();
        let results = self.recognize_with_options_inner(image, options, Some(&mut timings))?;
        timings.ocr_ms = overall.elapsed().as_secs_f64() * 1000.0;
        Ok((results, timings))
    }

    fn recognize_with_options_inner(
        &self,
        image: &DynamicImage,
        options: &RecognizeOptions,
        mut timings: Option<&mut Timings>,
    ) -> OcrResult<Vec<OcrResult_>> {
        // 0. Orientation correction for full image (optional)
        let profile = std::env::var("OCR_RS_PROFILE").is_ok();
        let clone_started = Instant::now();
        let corrected_image;
        let image = if let Some(ori_model) = self.ori_model.as_ref() {
            corrected_image = self.correct_orientation_with_model(ori_model, image.clone());
            &corrected_image
        } else {
            image
        };
        if profile {
            let (width, height) = image.dimensions();
            eprintln!(
                "PROFILE preprocess page_clone={:.2} page={}x{}",
                clone_started.elapsed().as_secs_f64() * 1000.0,
                width,
                height
            );
        }

        match options.rotated_text_mode {
            RotatedTextMode::Disabled => {
                self.recognize_single_pass_inner(image, timings.as_deref_mut())
            }
            RotatedTextMode::DetectedOnly => self.recognize_detected_text(
                image,
                options.vertical_aspect_ratio,
                timings,
            ),
            RotatedTextMode::Robust => self.recognize_robust(
                image,
                options.vertical_aspect_ratio,
                timings,
            ),
        }
    }

    fn recognize_single_pass_inner(
        &self,
        image: &DynamicImage,
        mut timings: Option<&mut Timings>,
    ) -> OcrResult<Vec<OcrResult_>> {
        let trace = bench_trace_enabled();
        let started = Instant::now();
        let boxes = self.det_model.detect_expanded(image)?;
        let det_ms = started.elapsed().as_secs_f64() * 1000.0;
        if let Some(timings) = timings.as_mut() {
            timings.add_det(det_ms);
        }
        if boxes.is_empty() {
            if trace {
                eprintln!(
                    "[bench-page] mode=whole boxes=0 results=0 det_ms={det_ms:.2} \
                     rec_ms=0.00 total_ms={det_ms:.2}"
                );
            }
            return Ok(Vec::new());
        }

        let rec_started = Instant::now();
        let box_count = boxes.len();
        let (rec_results, rec_timings) = self.recognize_regions_timed(image, &boxes)?;
        let rec_ms = rec_started.elapsed().as_secs_f64() * 1000.0;
        if let Some(timings) = timings.as_mut() {
            timings.add_rec(rec_timings);
        }
        let results = self.combine_results(rec_results, boxes);
        if trace {
            eprintln!(
                "[bench-page] mode=whole boxes={box_count} results={} det_ms={det_ms:.2} \
                 rec_ms={rec_ms:.2} total_ms={:.2}",
                results.len(),
                det_ms + rec_ms
            );
        }
        Ok(results)
    }

    fn recognize_detected_text(
        &self,
        image: &DynamicImage,
        vertical_aspect_ratio: f32,
        mut timings: Option<&mut Timings>,
    ) -> OcrResult<Vec<OcrResult_>> {
        let det_started = Instant::now();
        let boxes = self.det_model.detect_expanded(image)?;
        if let Some(timings) = timings.as_deref_mut() {
            timings.add_det(det_started.elapsed().as_secs_f64() * 1000.0);
        }

        if boxes.is_empty() {
            return Ok(Vec::new());
        }

        let (mut rec_results, rec_timings) = self.recognize_regions_timed(image, &boxes)?;
        if let Some(timings) = timings.as_deref_mut() {
            timings.add_rec(rec_timings);
        }

        for (index, text_box) in boxes.iter().enumerate() {
            if !is_vertical_box(text_box, vertical_aspect_ratio) {
                continue;
            }

            let variants = vertical_recognition_variants(text_box);
            let (variant_results, variant_timings) =
                self.rec_model.recognize_regions_timed(image, &variants)?;
            if let Some(timings) = timings.as_deref_mut() {
                timings.add_rec(variant_timings);
            }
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
        mut timings: Option<&mut Timings>,
    ) -> OcrResult<Vec<OcrResult_>> {
        let mut results = self.recognize_detected_text(
            image,
            vertical_aspect_ratio,
            timings.as_deref_mut(),
        )?;
        let (original_width, original_height) = image.dimensions();

        for turn in [QuarterTurn::Clockwise90, QuarterTurn::Clockwise270] {
            let rotated_image = turn.rotate(image);
            let det_started = Instant::now();
            let rotated_boxes = self
                .det_model
                .detect_expanded(&rotated_image)?
                .into_iter()
                .filter(|text_box| is_horizontal_box(text_box, vertical_aspect_ratio))
                .collect::<Vec<_>>();
            if let Some(timings) = timings.as_deref_mut() {
                timings.add_det(det_started.elapsed().as_secs_f64() * 1000.0);
            }

            if rotated_boxes.is_empty() {
                continue;
            }

            let (rec_results, rec_timings) =
                self.recognize_regions_timed(&rotated_image, &rotated_boxes)?;
            if let Some(timings) = timings.as_deref_mut() {
                timings.add_rec(rec_timings);
            }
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

    fn recognize_regions_timed(
        &self,
        image: &DynamicImage,
        boxes: &[TextBox],
    ) -> OcrResult<(Vec<RecognitionResult>, RecTimings)> {
        let convert_started = Instant::now();
        let source_owned;
        let source = match image.as_rgb8() {
            Some(source) => source,
            None => {
                source_owned = image.to_rgb8();
                &source_owned
            }
        };
        let convert_ms = convert_started.elapsed().as_secs_f64() * 1000.0;
        if std::env::var("OCR_RS_PROFILE").is_ok() {
            eprintln!("PROFILE preprocess page_rgb_copy={convert_ms:.2}");
        }
        // Render regions directly into recognition tensors. Large pages use
        // exact-width tensors to avoid padding every line to the widest region.
        if self.parallel_rec_models.len() > 1 && boxes.len() >= PARALLEL_RECOGNITION_MIN_REGIONS {
            let (results, mut timings) =
                self.recognize_regions_parallel_engines_timed(source, boxes)?;
            timings.preprocess_ms += convert_ms;
            return Ok((results, timings));
        }
        let (results, mut timings) =
            match select_region_recognition_strategy(self.config.enable_parallel, boxes.len()) {
                RegionRecognitionStrategy::Batch => {
                    self.rec_model.recognize_regions_rgb_timed(source, boxes)?
                }
                RegionRecognitionStrategy::ExactWidthParallel => self
                    .rec_model
                    .recognize_regions_exact_parallel_rgb_timed(source, boxes)?,
            };
        timings.preprocess_ms += convert_ms;
        Ok((results, timings))
    }

    /// Fan text rows out across independent recognition engines. Each engine
    /// owns its own MNN interpreter/session and runs single-threaded.
    fn recognize_regions_parallel_engines_timed(
        &self,
        source: &RgbImage,
        boxes: &[TextBox],
    ) -> OcrResult<(Vec<RecognitionResult>, RecTimings)> {
        let engines = self.parallel_rec_models.len();
        // Every engine reads the same already-decoded RGB buffer.
        let mut timings = RecTimings::default();
        // The serial recognizer groups rows into width buckets and pads each
        // batch to its widest row, and that padding can change the decoded
        // text. Plan those buckets once, then run rows one per forward with
        // the same width. Results match the serial path exactly while the
        // engines still work in parallel.
        let model = self
            .parallel_rec_models
            .first()
            .ok_or_else(|| {
                OcrError::RecognitionError("parallel recognition engines are not loaded".into())
            })?;
        let plan_started = Instant::now();
        let plan = model.recognition_plan(source, boxes)?;
        timings.preprocess_ms += plan_started.elapsed().as_secs_f64() * 1000.0;
        // Balance independent engines by estimated recognition cost instead of
        // round-robin: pages are dense, so `index % engines` can leave one
        // engine with every long row. The original row index travels with each
        // chunk so results are restored to input order below.
        let assignments = partition_rows_lpt(boxes, engines);
        let outcomes = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(engines);
            for (engine_index, chunk) in assignments.iter().enumerate() {
                let model = &self.parallel_rec_models[engine_index];
                let rows = &plan.rows;
                handles.push((
                    engine_index,
                    scope.spawn(move || model.recognize_plan_rows(source, boxes, rows, chunk)),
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
            let (results, worker_timings) = outcome?;
            timings.add(worker_timings);
            place_engine_results(&mut slots, &assignments[engine_index], results)?;
        }
        let results = slots
            .into_iter()
            .map(|slot| slot.expect("every parallel recognition slot is filled"))
            .collect();
        Ok((results, timings))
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

    /// Recognizes several pages with a bounded cross-page det/rec window.
    ///
    /// Detection still runs page by page on the calling thread. Each page's
    /// rows are split with the same LPT partition a single-page `recognize`
    /// call uses, but they go to the independent recognition engines as soon
    /// as that page is detected, so page N's recognition overlaps page N+1's
    /// detection. At most `window` pages are in flight — detected but not yet
    /// fully recognized — at any time; `fetch` is called for page N+1 only
    /// when a slot frees up, so the caller's page pixel buffers are bounded by
    /// the window too.
    ///
    /// Results stay in page order and, because every chunk sees the same
    /// boxes, source pixels and model, are identical to calling `recognize`
    /// on each page in turn.
    ///
    /// Pages with fewer than [`PARALLEL_RECOGNITION_MIN_REGIONS`] rows (and
    /// pages without text) take the single-page path synchronously, matching
    /// `recognize`. `window` is clamped to `1..=page_count`.
    pub fn recognize_pages_streaming<F>(
        &self,
        page_count: usize,
        window: usize,
        fetch: F,
    ) -> OcrResult<Vec<Vec<OcrResult_>>>
    where
        F: FnMut(usize) -> OcrResult<DynamicImage>,
    {
        Ok(self.recognize_pages_streaming_timed(page_count, window, fetch)?.0)
    }

    /// [`Self::recognize_pages_streaming`] plus one stage breakdown per page.
    pub fn recognize_pages_streaming_timed<F>(
        &self,
        page_count: usize,
        window: usize,
        mut fetch: F,
    ) -> OcrResult<(Vec<Vec<OcrResult_>>, Vec<Timings>)>
    where
        F: FnMut(usize) -> OcrResult<DynamicImage>,
    {
        if page_count == 0 {
            return Ok((Vec::new(), Vec::new()));
        }
        // `recognize` may rotate a page through the orientation model before
        // detection; that per-page correction has no cross-page equivalent
        // here, so keep the sequential path when it is configured.
        if self.parallel_rec_models.len() <= 1 || self.ori_model.is_some() {
            let mut pages = Vec::with_capacity(page_count);
            let mut timings = Vec::with_capacity(page_count);
            for index in 0..page_count {
                let (page, timing) = self.recognize_timed(&fetch(index)?)?;
                pages.push(page);
                timings.push(timing);
            }
            return Ok((pages, timings));
        }

        struct PageTask {
            page: usize,
            chunk: usize,
            indices: Vec<usize>,
            boxes: Vec<TextBox>,
            source: std::sync::Arc<RgbImage>,
        }
        struct PageOutcome {
            page: usize,
            chunk: usize,
            indices: Vec<usize>,
            rows: usize,
            task_ms: f64,
            finished_ms: f64,
            outcome: OcrResult<(Vec<RecognitionResult>, RecTimings)>,
        }

        let engines = self.parallel_rec_models.len();
        let trace = bench_trace_enabled();
        let started = Instant::now();
        let elapsed_ms = move || started.elapsed().as_secs_f64() * 1000.0;
        let window = window.clamp(1, page_count);
        let mut page_boxes: Vec<Vec<TextBox>> = (0..page_count).map(|_| Vec::new()).collect();
        let mut page_results: Vec<Option<Vec<RecognitionResult>>> =
            (0..page_count).map(|_| None).collect();
        let mut slots: Vec<Option<Vec<Option<RecognitionResult>>>> =
            (0..page_count).map(|_| None).collect();
        let mut expected: Vec<usize> = vec![0; page_count];
        let mut completed: Vec<usize> = vec![0; page_count];
        let mut page_start_ms: Vec<f64> = vec![0.0; page_count];
        let mut page_done_ms: Vec<f64> = vec![0.0; page_count];
        let mut page_det_ms: Vec<f64> = vec![0.0; page_count];
        let mut page_rec_timings: Vec<RecTimings> = vec![RecTimings::default(); page_count];
        let mut task_count = 0usize;
        let mut task_ms_total = 0.0f64;

        std::thread::scope(|scope| -> OcrResult<()> {
            let (outcome_tx, outcome_rx) = std::sync::mpsc::channel::<PageOutcome>();
            let mut senders = Vec::with_capacity(engines);
            for model in self.parallel_rec_models.iter() {
                let (task_tx, task_rx) = std::sync::mpsc::channel::<PageTask>();
                senders.push(task_tx);
                let outcome_tx = outcome_tx.clone();
                scope.spawn(move || {
                    while let Ok(task) = task_rx.recv() {
                        let task_started = Instant::now();
                        let outcome =
                            model.recognize_regions_rgb_timed(&task.source, &task.boxes);
                        let _ = outcome_tx.send(PageOutcome {
                            page: task.page,
                            chunk: task.chunk,
                            indices: task.indices,
                            rows: task.boxes.len(),
                            task_ms: task_started.elapsed().as_secs_f64() * 1000.0,
                            finished_ms: started.elapsed().as_secs_f64() * 1000.0,
                            outcome,
                        });
                    }
                });
            }
            drop(outcome_tx);

            // Next page to fetch. Detection runs while the engines chew
            // through the previous pages; a page leaves the window only when
            // every one of its chunks has come back.
            let mut next_page = 0usize;
            let mut in_flight = 0usize;
            while next_page < page_count || in_flight > 0 {
                while next_page < page_count && in_flight < window {
                    let page = next_page;
                    let image = fetch(page)?;
                    next_page += 1;
                    page_start_ms[page] = elapsed_ms();
                    let det_started = Instant::now();
                    let boxes = self.det_model.detect_expanded(&image)?;
                    page_det_ms[page] = det_started.elapsed().as_secs_f64() * 1000.0;
                    if boxes.is_empty() {
                        page_results[page] = Some(Vec::new());
                        page_done_ms[page] = elapsed_ms();
                        continue;
                    }
                    if boxes.len() < PARALLEL_RECOGNITION_MIN_REGIONS {
                        let (rec, rec_timings) = self.recognize_regions_timed(&image, &boxes)?;
                        page_rec_timings[page].add(rec_timings);
                        page_results[page] = Some(rec);
                        page_done_ms[page] = elapsed_ms();
                        page_boxes[page] = boxes;
                        continue;
                    }

                    let convert_started = Instant::now();
                    let source = std::sync::Arc::new(image.to_rgb8());
                    page_rec_timings[page].preprocess_ms +=
                        convert_started.elapsed().as_secs_f64() * 1000.0;
                    let assignments = partition_recognition_rows(
                        &boxes,
                        engines,
                        self.config.rec_options.batch_size,
                    );
                    slots[page] = Some((0..boxes.len()).map(|_| None).collect());
                    for (chunk, indices) in assignments.iter().enumerate() {
                        if indices.is_empty() {
                            continue;
                        }
                        let chunk_boxes: Vec<TextBox> =
                            indices.iter().map(|&index| boxes[index].clone()).collect();
                        senders[chunk]
                            .send(PageTask {
                                page,
                                chunk,
                                indices: indices.clone(),
                                boxes: chunk_boxes,
                                source: std::sync::Arc::clone(&source),
                            })
                            .map_err(|_| {
                                OcrError::InvalidParameter(
                                    "cross-page recognition worker exited early".into(),
                                )
                            })?;
                        expected[page] += 1;
                        task_count += 1;
                    }
                    page_boxes[page] = boxes;
                    in_flight += 1;
                }

                if in_flight == 0 {
                    continue;
                }
                // Reap until one whole page finishes, which frees a slot for
                // the next fetch. A page may have several chunk outcomes, so
                // keep receiving until its expected count is reached.
                loop {
                    let PageOutcome { page, chunk, indices, rows, task_ms, finished_ms, outcome } =
                        outcome_rx.recv().map_err(|_| {
                            OcrError::InvalidParameter(
                                "cross-page recognition worker exited early".into(),
                            )
                        })?;
                    let slot_set = slots[page].as_mut().ok_or_else(|| {
                        OcrError::InvalidParameter("cross-page result for unknown page".into())
                    })?;
                    let (row_results, rec_timings) = outcome?;
                    page_rec_timings[page].add(rec_timings);
                    place_engine_results(slot_set, &indices, row_results)?;
                    completed[page] += 1;
                    page_done_ms[page] = page_done_ms[page].max(finished_ms);
                    task_ms_total += task_ms;
                    if trace {
                        eprintln!(
                            "[bench-task] page={} engine={} rows={rows} ms={task_ms:.2}",
                            page + 1,
                            chunk
                        );
                    }
                    if completed[page] == expected[page] {
                        in_flight -= 1;
                        break;
                    }
                }
            }

            drop(senders);
            Ok(())
        })?;

        let mut pages = Vec::with_capacity(page_count);
        let mut timings = Vec::with_capacity(page_count);
        for page in 0..page_count {
            let rec_results = if let Some(rec) = page_results[page].take() {
                rec
            } else {
                if completed[page] != expected[page] {
                    return Err(OcrError::InvalidParameter(format!(
                        "page {} recognition incomplete: {}/{} tasks",
                        page + 1,
                        completed[page],
                        expected[page]
                    )));
                }
                let filled = slots[page].take().unwrap_or_default();
                if filled.iter().any(Option::is_none) {
                    return Err(OcrError::InvalidParameter(format!(
                        "page {} recognition left an empty row",
                        page + 1
                    )));
                }
                filled.into_iter().map(|slot| slot.expect("checked above")).collect()
            };
            let box_count = page_boxes[page].len();
            let page_total = (page_done_ms[page] - page_start_ms[page]).max(0.0);
            let rec_ms = (page_total - page_det_ms[page]).max(0.0);
            let rec_timings = page_rec_timings[page];
            let results = self.combine_results(rec_results, std::mem::take(&mut page_boxes[page]));
            if trace {
                eprintln!(
                    "[bench-page] mode=cross_page page={} boxes={box_count} results={} \
                     det_ms={:.2} rec_ms={rec_ms:.2} total_ms={page_total:.2}",
                    page + 1,
                    results.len(),
                    page_det_ms[page]
                );
            }
            pages.push(results);
            timings.push(Timings {
                preprocess_ms: rec_timings.preprocess_ms,
                det_ms: page_det_ms[page],
                rec_ms: rec_timings.rec_ms.max(0.0),
                ocr_ms: page_total,
            });
        }

        if trace {
            let total_ms = elapsed_ms();
            let det_ms: f64 = page_det_ms.iter().sum();
            eprintln!(
                "[bench-batch] pages={page_count} window={window} det_ms={det_ms:.2} \
                 total_ms={total_ms:.2} rec_span_ms={:.2} rec_task_ms={task_ms_total:.2} \
                 tasks={task_count}",
                (total_ms - det_ms).max(0.0)
            );
        }
        Ok((pages, timings))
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
    fn timed_entry_matches_untimed_when_models_are_configured() {
        let (Ok(image), Ok(det), Ok(rec), Ok(dict)) = (
            std::env::var("OCR_RS_TEST_IMAGE"),
            std::env::var("OCR_RS_TEST_DET"),
            std::env::var("OCR_RS_TEST_REC"),
            std::env::var("OCR_RS_TEST_DICT"),
        ) else {
            return;
        };
        // The bridge runs the serial bucket path (`ANYDOC_MNN_PARALLEL` is off
        // by default), where the stage sum is directly comparable to the wall.
        let config = OcrEngineConfig { enable_parallel: false, ..Default::default() };
        let engine = OcrEngine::new(det, rec, dict, Some(config)).expect("engine");
        let image = image::open(image).expect("image");

        let plain = engine.recognize(&image).expect("untimed");
        let (timed, timings) = engine.recognize_timed(&image).expect("timed");
        assert_eq!(plain.len(), timed.len());
        for (plain, timed) in plain.iter().zip(&timed) {
            assert_eq!(plain.text, timed.text);
            assert_eq!(plain.confidence, timed.confidence);
        }

        assert!(timings.ocr_ms > 0.0);
        assert!(timings.det_ms > 0.0, "det stage was not measured");
        if !timed.is_empty() {
            assert!(timings.rec_ms > 0.0, "rec stage was not measured");
        }
        let staged = timings.preprocess_ms + timings.det_ms + timings.rec_ms;
        assert!(
            staged <= timings.ocr_ms * 1.5 + 50.0,
            "staged {staged:.2}ms dwarfs wall {:.2}ms",
            timings.ocr_ms
        );
    }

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

    #[test]
    fn serial_batch_partition_never_splits_a_padding_group() {
        let boxes: Vec<TextBox> = (0..20).map(|_| row_box(20, 10)).collect();

        let chunks = partition_recognition_rows(&boxes, 3, 8);

        let mut seen = vec![false; boxes.len()];
        for chunk in &chunks {
            assert!(chunk.windows(2).all(|pair| pair[0] < pair[1]));
            for &index in chunk {
                assert!(!seen[index], "row {index} assigned twice");
                seen[index] = true;
            }
        }
        assert!(seen.iter().all(|&assigned| assigned));
        // Every serial batch stays on one engine: only then does each forward
        // pad to the same width as the page-at-a-time recognizer.
        for start in (0..boxes.len()).step_by(8) {
            let end = (start + 8).min(boxes.len());
            let engine = (0..chunks.len())
                .find(|&engine| chunks[engine].contains(&start))
                .expect("first row of a batch is assigned");
            for index in start..end {
                assert!(
                    chunks[engine].contains(&index),
                    "batch at {start} split at row {index}"
                );
            }
        }
    }

    #[test]
    fn serial_batch_partition_of_one_row_is_a_plain_cover() {
        let boxes: Vec<TextBox> = (0..5).map(|_| row_box(20, 10)).collect();

        let chunks = partition_recognition_rows(&boxes, 2, 1);

        let mut assigned: Vec<usize> = chunks.into_iter().flatten().collect();
        assigned.sort_unstable();
        assert_eq!(assigned, (0..5).collect::<Vec<_>>());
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
    fn engine_result_count_mismatch_is_an_error() {
        let mut slots = vec![None, None];
        let results = vec![
            RecognitionResult::new("a".into(), 0.9, Vec::new()),
            RecognitionResult::new("b".into(), 0.9, Vec::new()),
        ];

        assert!(place_engine_results(&mut slots, &[0], results).is_err());
    }
}
