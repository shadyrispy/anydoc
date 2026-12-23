//! Text Recognition Model
//!
//! Provides text recognition functionality based on PaddleOCR recognition models

use image::{DynamicImage, RgbImage};
use ndarray::{Array4, ArrayD, ArrayViewD, Axis};
use rayon::prelude::*;
use std::{borrow::Cow, path::Path};
use std::time::Instant;

use crate::crop::{
    batch_ratio, crop_pads, crop_text_box, crop_text_box_dimensions, normalize_short_line_crop,
    pack_crop, REC_MIN_WIDTH, SHORT_LINE_MAX_RATIO,
};
use crate::error::{OcrError, OcrResult};
use crate::mnn::{env_flag, InferenceConfig, InferenceEngine};
use crate::postprocess::TextBox;
use crate::preprocess::{preprocess_for_rec, NormalizeParams};

/// Recognition result
#[derive(Debug, Clone)]
pub struct RecognitionResult {
    /// Recognized text
    pub text: String,
    /// Confidence score (0.0 - 1.0)
    pub confidence: f32,
    /// Confidence score for each character
    pub char_scores: Vec<(char, f32)>,
}

impl RecognitionResult {
    /// Create a new recognition result
    pub fn new(text: String, confidence: f32, char_scores: Vec<(char, f32)>) -> Self {
        Self {
            text,
            confidence,
            char_scores,
        }
    }

    /// Check if the result is valid (confidence above threshold)
    pub fn is_valid(&self, threshold: f32) -> bool {
        self.confidence >= threshold
    }
}

/// One recognition forward: the row indices that share a canvas and that
/// canvas's width.
#[derive(Debug, Clone)]
pub(crate) struct RecognitionBatch {
    /// Row indices into the caller's box slice, in input order.
    pub indices: Vec<usize>,
    /// Shared recognition canvas width in pixels.
    pub max_width: usize,
}

/// One row of a recognition plan: its crop (when planning had to materialize
/// it) and the canvas width its serial batch uses.
pub(crate) struct RecognitionRow {
    /// Normalized crop for short rows. Long rows keep `None` so the worker
    /// that recognizes them performs the single perspective crop itself.
    pub crop: Option<RgbImage>,
    pub narrow: bool,
    pub ratio: f32,
    pub max_width: usize,
}

/// Recognition-side stage split for one call, in milliseconds.
///
/// `preprocess_ms` covers the crop plan, per-row crop/resize/normalize and
/// `pack_crops_batch`; `rec_ms` covers the forward passes and CTC decoding.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RecTimings {
    pub preprocess_ms: f64,
    pub rec_ms: f64,
}

impl RecTimings {
    pub(crate) fn add(&mut self, other: Self) {
        self.preprocess_ms += other.preprocess_ms;
        self.rec_ms += other.rec_ms;
    }

    fn elapsed(started: Instant) -> f64 {
        started.elapsed().as_secs_f64() * 1000.0
    }
}

/// A page's rows and the recognition batches they form.
pub(crate) struct RecognitionPlan {
    pub rows: Vec<RecognitionRow>,
    pub batches: Vec<RecognitionBatch>,
}

/// Groups rows into recognition forwards. `rows[i]` is the row's width/height
/// ratio and whether it came from [`normalize_short_line_crop`].
///
/// Normalized short lines each get their own forward at their exact width,
/// because their decode is sensitive even to a 1.5× wider canvas. Other rows
/// are bucketed by the power of two above their resized width (≤2× spread) and
/// chunked in input order within each bucket.
pub(crate) fn plan_recognition_batches(
    rows: &[(f32, bool)],
    target_height: u32,
    batch_size: usize,
) -> Vec<RecognitionBatch> {
    let target_height = target_height.max(1);
    let batch_size = batch_size.max(1);
    let min_ratio = REC_MIN_WIDTH as f32 / target_height as f32;
    let width_for = |ratio: f32| {
        (target_height as f32 * ratio)
            .ceil()
            .max(REC_MIN_WIDTH as f32)
            .max(1.0) as usize
    };

    let mut batches = Vec::new();
    let mut buckets: std::collections::BTreeMap<u32, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (index, (ratio, narrow)) in rows.iter().enumerate() {
        if *narrow {
            batches.push(RecognitionBatch {
                indices: vec![index],
                max_width: width_for(*ratio),
            });
        } else {
            let key = (width_for(*ratio) as u32)
                .max(REC_MIN_WIDTH)
                .next_power_of_two();
            buckets.entry(key).or_default().push(index);
        }
    }
    for indices in buckets.into_values() {
        for chunk in indices.chunks(batch_size) {
            let max_ratio = chunk
                .iter()
                .map(|&index| rows[index].0)
                .fold(min_ratio, f32::max);
            batches.push(RecognitionBatch {
                indices: chunk.to_vec(),
                max_width: width_for(max_ratio),
            });
        }
    }
    if crate::mnn::env_flag("OCR_RS_MNN_MERGE_SAME_WIDTH", true) {
        batches = merge_batches_with_same_width(batches, batch_size);
    }
    batches
}

/// Merge batches that already share the same canvas width. This keeps every
/// row's padding identical and only changes how many rows share one forward,
/// so it is safe even for short lines whose decode is width sensitive.
fn merge_batches_with_same_width(
    batches: Vec<RecognitionBatch>,
    batch_size: usize,
) -> Vec<RecognitionBatch> {
    let mut merged: Vec<RecognitionBatch> = Vec::with_capacity(batches.len());
    let mut open: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for batch in batches {
        if let Some(&slot) = open.get(&batch.max_width) {
            let target = &mut merged[slot];
            if target.indices.len() + batch.indices.len() <= batch_size {
                target.indices.extend(batch.indices);
                continue;
            }
        }
        let slot = merged.len();
        open.insert(batch.max_width, slot);
        merged.push(batch);
    }
    merged
}

/// Recognition options
#[derive(Debug, Clone)]
pub struct RecOptions {
    /// Target height (recognition model input height)
    pub target_height: u32,
    /// Minimum confidence threshold (characters below this value will be filtered)
    pub min_score: f32,
    /// Minimum confidence threshold for punctuation
    pub punct_min_score: f32,
    /// Batch size
    pub batch_size: usize,
    /// Whether to enable batch processing
    pub enable_batch: bool,
}

impl Default for RecOptions {
    fn default() -> Self {
        Self {
            target_height: 48,
            min_score: 0.3, // Lower threshold, model output is raw logit
            punct_min_score: 0.1,
            batch_size: 8,
            enable_batch: true,
        }
    }
}

impl RecOptions {
    /// Create new recognition options
    pub fn new() -> Self {
        Self::default()
    }

    /// Set target height
    pub fn with_target_height(mut self, height: u32) -> Self {
        self.target_height = height;
        self
    }

    /// Set minimum confidence
    pub fn with_min_score(mut self, score: f32) -> Self {
        self.min_score = score;
        self
    }

    /// Set punctuation minimum confidence
    pub fn with_punct_min_score(mut self, score: f32) -> Self {
        self.punct_min_score = score;
        self
    }

    /// Set batch size
    pub fn with_batch_size(mut self, size: usize) -> Self {
        self.batch_size = size;
        self
    }

    /// Enable/disable batch processing
    pub fn with_batch(mut self, enable: bool) -> Self {
        self.enable_batch = enable;
        self
    }
}

/// Text recognition model
pub struct RecModel {
    engine: InferenceEngine,
    /// Character set (index to character mapping)
    charset: Vec<char>,
    options: RecOptions,
    normalize_params: NormalizeParams,
}

/// Common punctuation marks
const PUNCTUATIONS: [char; 49] = [
    ',', '.', '!', '?', ';', ':', '"', '\'', '(', ')', '[', ']', '{', '}', '-', '_', '/', '\\',
    '|', '@', '#', '$', '%', '&', '*', '+', '=', '~', '，', '。', '！', '？', '；', '：', '、',
    '「', '」', '『', '』', '（', '）', '【', '】', '《', '》', '—', '…', '·', '～',
];

impl RecModel {
    /// Create recognizer from model file and charset file
    ///
    /// # Parameters
    /// - `model_path`: Model file path (.mnn format)
    /// - `charset_path`: Charset file path (one character per line)
    /// - `config`: Optional inference config
    pub fn from_file(
        model_path: impl AsRef<Path>,
        charset_path: impl AsRef<Path>,
        config: Option<InferenceConfig>,
    ) -> OcrResult<Self> {
        let engine = InferenceEngine::from_file(model_path, config)?;
        let charset = Self::load_charset_from_file(charset_path)?;

        Ok(Self {
            engine,
            charset,
            options: RecOptions::default(),
            normalize_params: NormalizeParams::paddle_rec(),
        })
    }

    /// Create recognizer from model bytes and charset file
    pub fn from_bytes(
        model_bytes: &[u8],
        charset_path: impl AsRef<Path>,
        config: Option<InferenceConfig>,
    ) -> OcrResult<Self> {
        let engine = InferenceEngine::from_buffer(model_bytes, config)?;
        let charset = Self::load_charset_from_file(charset_path)?;

        Ok(Self {
            engine,
            charset,
            options: RecOptions::default(),
            normalize_params: NormalizeParams::paddle_rec(),
        })
    }

    /// Create recognizer from model bytes and charset bytes
    pub fn from_bytes_with_charset(
        model_bytes: &[u8],
        charset_bytes: &[u8],
        config: Option<InferenceConfig>,
    ) -> OcrResult<Self> {
        let engine = InferenceEngine::from_buffer(model_bytes, config)?;
        let charset = Self::parse_charset(charset_bytes)?;

        Ok(Self {
            engine,
            charset,
            options: RecOptions::default(),
            normalize_params: NormalizeParams::paddle_rec(),
        })
    }

    /// Load charset from file
    fn load_charset_from_file(path: impl AsRef<Path>) -> OcrResult<Vec<char>> {
        let content = std::fs::read_to_string(path)?;
        Self::parse_charset(content.as_bytes())
    }

    /// Parse charset data
    fn parse_charset(data: &[u8]) -> OcrResult<Vec<char>> {
        let content = std::str::from_utf8(data)
            .map_err(|e| OcrError::CharsetError(format!("UTF-8 decode error: {}", e)))?;

        // Charset format: one character per line
        // Add space at beginning and end as blank and padding
        let mut charset: Vec<char> = vec![' ']; // blank token at start

        for ch in content.chars() {
            if ch != '\n' && ch != '\r' {
                charset.push(ch);
            }
        }

        charset.push(' '); // padding token at end

        if charset.len() < 3 {
            return Err(OcrError::CharsetError("Charset too small".to_string()));
        }

        Ok(charset)
    }

    /// Set recognition options
    pub fn with_options(mut self, options: RecOptions) -> Self {
        self.options = options;
        self
    }

    /// Get current recognition options
    pub fn options(&self) -> &RecOptions {
        &self.options
    }

    /// Modify recognition options
    pub fn options_mut(&mut self) -> &mut RecOptions {
        &mut self.options
    }

    /// Run a recognition tensor and hand the output view to `f`. With the
    /// default switch the wrapper writes/reads the MNN host tensor directly;
    /// `OCR_RS_MNN_IO_ZEROCOPY=0` keeps the old copy-through-Rust path for A/B.
    fn run_rec_dynamic<R>(
        &self,
        input: ArrayViewD<f32>,
        f: impl FnOnce(ArrayViewD<f32>) -> OcrResult<R>,
    ) -> OcrResult<R> {
        if env_flag("OCR_RS_MNN_IO_ZEROCOPY", true) {
            self.engine.run_dynamic_inplace(input, f)
        } else {
            let output = self.engine.run_dynamic(input)?;
            f(output.view())
        }
    }

    fn decode_batch_output(
        &self,
        batch_output: ArrayViewD<f32>,
        indices: &[usize],
        results: &mut [Option<RecognitionResult>],
    ) -> OcrResult<()> {
        let shape = batch_output.shape();
        if shape.len() != 3 || shape[0] != indices.len() {
            return Err(OcrError::PostprocessError(format!(
                "Region batch inference output shape error: {:?}",
                shape
            )));
        }
        for (sample, &index) in indices.iter().enumerate() {
            let sample_output = batch_output.index_axis(Axis(0), sample).into_dyn();
            results[index] = Some(self.decode_output_view(sample_output)?);
        }
        Ok(())
    }

    /// Get charset size
    pub fn charset_size(&self) -> usize {
        self.charset.len()
    }

    /// Recognize a single image
    ///
    /// # Parameters
    /// - `image`: Input image (text line image)
    ///
    /// # Returns
    /// Recognition result
    pub fn recognize(&self, image: &DynamicImage) -> OcrResult<RecognitionResult> {
        // Preprocess
        let input = preprocess_for_rec(image, self.options.target_height, &self.normalize_params)?;

        // Inference (using dynamic shape) + decode straight from the tensor.
        self.run_rec_dynamic(input.view().into_dyn(), |output| {
            self.decode_output_view(output)
        })
    }

    /// Recognize a single image, return text only
    pub fn recognize_text(&self, image: &DynamicImage) -> OcrResult<String> {
        let result = self.recognize(image)?;
        Ok(result.text)
    }

    /// Batch recognize images
    ///
    /// # Parameters
    /// - `images`: List of input images
    ///
    /// # Returns
    /// List of recognition results
    pub fn recognize_batch(&self, images: &[DynamicImage]) -> OcrResult<Vec<RecognitionResult>> {
        if images.is_empty() {
            return Ok(Vec::new());
        }

        // For small number of images, process individually
        if images.len() <= 2 || !self.options.enable_batch {
            return images.iter().map(|img| self.recognize(img)).collect();
        }

        // Batch processing
        let mut results = Vec::with_capacity(images.len());

        for chunk in images.chunks(self.options.batch_size) {
            let batch_results = self.recognize_batch_internal(chunk)?;
            results.extend(batch_results);
        }

        Ok(results)
    }

    /// Batch recognize images (borrowed version, avoid cloning)
    ///
    /// # Parameters
    /// - `images`: List of input image references
    ///
    /// # Returns
    /// List of recognition results
    pub fn recognize_batch_ref(
        &self,
        images: &[&DynamicImage],
    ) -> OcrResult<Vec<RecognitionResult>> {
        if images.is_empty() {
            return Ok(Vec::new());
        }

        // For small number of images, process individually
        if images.len() <= 2 || !self.options.enable_batch {
            return images.iter().map(|img| self.recognize(img)).collect();
        }

        // Batch processing
        let mut results = Vec::with_capacity(images.len());

        for chunk in images.chunks(self.options.batch_size) {
            // Dereference and convert to Vec<DynamicImage>
            let chunk_owned: Vec<DynamicImage> = chunk.iter().map(|img| (*img).clone()).collect();
            let batch_results = self.recognize_batch_internal(&chunk_owned)?;
            results.extend(batch_results);
        }

        Ok(results)
    }

    /// Recognize text boxes with the crop/pack and inference/decode split for
    /// the caller's timing envelope.
    pub(crate) fn recognize_regions_timed(
        &self,
        image: &DynamicImage,
        boxes: &[TextBox],
    ) -> OcrResult<(Vec<RecognitionResult>, RecTimings)> {
        if boxes.is_empty() {
            return Ok((Vec::new(), RecTimings::default()));
        }

        let started = Instant::now();
        let source_owned;
        let source = match image.as_rgb8() {
            Some(source) => source,
            None => {
                source_owned = image.to_rgb8();
                &source_owned
            }
        };
        let convert_ms = RecTimings::elapsed(started);
        if std::env::var("OCR_RS_PROFILE").is_ok() {
            eprintln!("PROFILE preprocess page_rgb_copy={convert_ms:.2}");
        }
        let (results, mut timings) = self.recognize_regions_rgb_bucketed(source, boxes)?;
        timings.preprocess_ms += convert_ms;
        Ok((results, timings))
    }

    /// Same as [`Self::recognize_regions`] but reuses an already-decoded RGB
    /// page. Parallel engines share one buffer instead of converting (and thus
    /// copying) the full page once per engine.
    /// Recognize boxes from an already-decoded RGB page, plus the stage split.
    pub(crate) fn recognize_regions_rgb_timed(
        &self,
        source: &RgbImage,
        boxes: &[TextBox],
    ) -> OcrResult<(Vec<RecognitionResult>, RecTimings)> {
        if boxes.is_empty() {
            return Ok((Vec::new(), RecTimings::default()));
        }
        self.recognize_regions_rgb_bucketed(source, boxes)
    }

    /// Serial recognition with width-bucketed batches.
    ///
    /// Short rows (a table's `—`, a lone digit, a short label) are recognized on
    /// their own width instead of the widest prose row's, and the remaining
    /// rows are grouped by width class. Results are scattered back to input
    /// order, so callers never see the grouping.
    fn recognize_regions_rgb_bucketed(
        &self,
        source: &RgbImage,
        boxes: &[TextBox],
    ) -> OcrResult<(Vec<RecognitionResult>, RecTimings)> {
        let plan_started = Instant::now();
        let mut plan = self.recognition_plan(source, boxes)?;
        let mut timings = RecTimings {
            preprocess_ms: RecTimings::elapsed(plan_started),
            rec_ms: 0.0,
        };
        let batch_count = plan.batches.len();
        let mut results: Vec<Option<RecognitionResult>> =
            (0..boxes.len()).map(|_| None).collect();
        let _prof = std::env::var("OCR_RS_PROFILE").is_ok();
        let _tp = std::time::Instant::now();
        let mut crop_ms = 0.0;
        let mut pack_ms = 0.0;
        let page_parallel = row_parallelism_enabled(plan.rows.len());
        if page_parallel {
            let crops_started = Instant::now();
            let materialized = plan
                .rows
                .par_iter_mut()
                .enumerate()
                .filter(|(_, row)| row.crop.is_none())
                .map(|(index, row)| -> OcrResult<()> {
                    row.crop = Some(self.rec_crop(source, &boxes[index])?.0);
                    Ok(())
                })
                .collect::<OcrResult<Vec<_>>>()?;
            drop(materialized);
            crop_ms += RecTimings::elapsed(crops_started);
            timings.preprocess_ms += crop_ms;
        }
        for batch in plan.batches {
            let crops_started = Instant::now();
            let parallel_rows = row_parallelism_enabled(batch.indices.len());
            let crops = if page_parallel {
                batch
                    .indices
                    .iter()
                    .map(|&index| {
                        Cow::Borrowed(
                            plan.rows[index]
                                .crop
                                .as_ref()
                                .expect("page-parallel crop was materialized"),
                        )
                    })
                    .collect::<Vec<_>>()
            } else if parallel_rows {
                batch
                    .indices
                    .par_iter()
                    .map(|&index| self.plan_row_crop(source, &boxes[index], &plan.rows[index]))
                    .collect::<OcrResult<Vec<_>>>()?
            } else {
                batch
                    .indices
                    .iter()
                    .map(|&index| self.plan_row_crop(source, &boxes[index], &plan.rows[index]))
                    .collect::<OcrResult<Vec<_>>>()?
            };
            let batch_crop_ms = RecTimings::elapsed(crops_started);
            crop_ms += batch_crop_ms;
            timings.preprocess_ms += batch_crop_ms;
            let crops: Vec<&RgbImage> = crops.iter().map(Cow::as_ref).collect();
            let _t0 = std::time::Instant::now();
            let batch_input =
                self.pack_crops_batch(&crops, Some(batch.max_width), parallel_rows)?;
            let _pre = _t0.elapsed().as_secs_f64() * 1000.0;
            pack_ms += _pre;
            timings.preprocess_ms += _pre;
            let _t1 = std::time::Instant::now();
            let decode_ms = std::cell::Cell::new(0.0f64);
            self.run_rec_dynamic(batch_input.view().into_dyn(), |batch_output| {
                let decode_started = Instant::now();
                let decoded =
                    self.decode_batch_output(batch_output, &batch.indices, &mut results);
                decode_ms.set(decode_started.elapsed().as_secs_f64() * 1000.0);
                decoded
            })?;
            let total_ms = _t1.elapsed().as_secs_f64() * 1000.0;
            let _run = total_ms - decode_ms.get();
            timings.rec_ms += total_ms;
            if _prof {
                eprintln!(
                    "PROFILE rec batch={:?} rows={} pre={:.2} run={:.2} decode={:.2}",
                    batch_input.shape(),
                    batch.indices.len(),
                    _pre,
                    _run,
                    decode_ms.get()
                );
            }
        }
        if _prof {
            let plan_ms = timings.preprocess_ms - crop_ms - pack_ms;
            eprintln!(
                "PROFILE preprocess plan={plan_ms:.2} crop={crop_ms:.2} pack={pack_ms:.2} \
                 boxes={} batches={}",
                boxes.len(),
                batch_count
            );
            eprintln!(
                "PROFILE rec_total boxes={} buckets={} wall={:.2} ms",
                boxes.len(),
                batch_count,
                _tp.elapsed().as_secs_f64() * 1000.0
            );
        }
        let results = results
            .into_iter()
            .map(|result| {
                result.ok_or_else(|| {
                    OcrError::PostprocessError(
                        "recognition bucket left a row without a result".into(),
                    )
                })
            })
            .collect::<OcrResult<Vec<_>>>()?;
        Ok((results, timings))
    }

    pub(crate) fn recognize_regions_exact_parallel_rgb_timed(
        &self,
        source: &RgbImage,
        boxes: &[TextBox],
    ) -> OcrResult<(Vec<RecognitionResult>, RecTimings)> {
        if boxes.is_empty() {
            return Ok((Vec::new(), RecTimings::default()));
        }

        let rows = boxes
            .par_iter()
            .map(|text_box| -> OcrResult<(RecognitionResult, RecTimings)> {
                let pre_started = Instant::now();
                let input =
                    self.preprocess_regions_batch(source, std::slice::from_ref(text_box))?;
                let preprocess_ms = RecTimings::elapsed(pre_started);
                let rec_started = Instant::now();
                let result = self.run_rec_dynamic(input.view().into_dyn(), |output| {
                    self.decode_output_view(output)
                })?;
                let rec_ms = RecTimings::elapsed(rec_started);
                Ok((result, RecTimings { preprocess_ms, rec_ms }))
            })
            .collect::<OcrResult<Vec<_>>>()?;
        let mut timings = RecTimings::default();
        let mut results = Vec::with_capacity(rows.len());
        for (result, row_timing) in rows {
            results.push(result);
            timings.add(row_timing);
        }
        Ok((results, timings))
    }

    /// Crops one det box for recognition and normalizes its canvas.
    ///
    /// Returns the crop and whether it was recomposed as a short line; the
    /// ratio used for batching must be computed from this crop, not the raw
    /// box, so the serial and parallel paths agree.
    fn rec_crop(&self, source: &RgbImage, text_box: &TextBox) -> OcrResult<(RgbImage, bool)> {
        let target_height = self.options.target_height;
        let points = source_points_for_text_box(text_box, source.width(), source.height())
            .ok_or_else(|| {
                OcrError::PreprocessError(format!(
                    "Failed to render recognition region: {:?}",
                    text_box.rect
                ))
            })?;
        let crop = crop_text_box(source, &points);
        let normalized = normalize_short_line_crop(&crop, target_height);
        let narrow = normalized.is_some();
        let crop = normalized.unwrap_or(crop);
        Ok((crop, narrow))
    }

    /// Crop and bucket a page once.
    ///
    /// Long rows are classified from the crop's geometry alone: the short-line
    /// normalizer cannot change a row whose width/height ratio is already at
    /// least [`SHORT_LINE_MAX_RATIO`]. Their crop is therefore left to the
    /// recognition worker, which needs the pixels anyway. Short rows are
    /// materialized here so the same normalized crop is packed instead of
    /// being rebuilt by every pass.
    pub(crate) fn recognition_plan(
        &self,
        source: &RgbImage,
        boxes: &[TextBox],
    ) -> OcrResult<RecognitionPlan> {
        if boxes.is_empty() {
            return Ok(RecognitionPlan {
                rows: Vec::new(),
                batches: Vec::new(),
            });
        }
        let target_height = self.options.target_height;
        if target_height == 0 {
            return Err(OcrError::InvalidParameter(
                "Recognition target height must be greater than 0".into(),
            ));
        }
        let pad_min_h = crate::crop::REC_PAD_MIN_H;
        let batch_size = self.options.batch_size.max(1);

        let mut rows: Vec<RecognitionRow> = boxes
            .par_iter()
            .map(|text_box| self.plan_row(source, text_box, target_height, pad_min_h))
            .collect::<OcrResult<_>>()?;

        let row_shapes: Vec<(f32, bool)> = rows.iter().map(|row| (row.ratio, row.narrow)).collect();
        let batches = plan_recognition_batches(&row_shapes, target_height, batch_size);
        for batch in &batches {
            for &index in &batch.indices {
                rows[index].max_width = batch.max_width;
            }
        }
        Ok(RecognitionPlan { rows, batches })
    }

    fn plan_row(
        &self,
        source: &RgbImage,
        text_box: &TextBox,
        target_height: u32,
        pad_min_h: f32,
    ) -> OcrResult<RecognitionRow> {
        let points = source_points_for_text_box(text_box, source.width(), source.height())
            .ok_or_else(|| {
                OcrError::PreprocessError(format!(
                    "Failed to render recognition region: {:?}",
                    text_box.rect
                ))
            })?;
        let (width, height) = crop_text_box_dimensions(&points);
        let raw_ratio = width as f32 / height.max(1) as f32;
        if raw_ratio >= SHORT_LINE_MAX_RATIO {
            return Ok(RecognitionRow {
                crop: None,
                narrow: false,
                ratio: raw_ratio,
                max_width: 0,
            });
        }

        let crop = crop_text_box(source, &points);
        let normalized = normalize_short_line_crop(&crop, target_height);
        let narrow = normalized.is_some();
        let crop = normalized.unwrap_or(crop);
        Ok(RecognitionRow {
            ratio: batch_ratio(&crop, target_height, pad_min_h),
            crop: Some(crop),
            narrow,
            max_width: 0,
        })
    }

    fn plan_row_crop<'a>(
        &self,
        source: &RgbImage,
        text_box: &TextBox,
        row: &'a RecognitionRow,
    ) -> OcrResult<Cow<'a, RgbImage>> {
        match &row.crop {
            Some(crop) => Ok(Cow::Borrowed(crop)),
            None => Ok(Cow::Owned(self.rec_crop(source, text_box)?.0)),
        }
    }

    /// Recognize a subset of planned rows, one forward per row at the width
    /// its serial batch uses. Used by the row-parallel engines, which borrow
    /// the shared plan instead of re-cropping every line.
    pub(crate) fn recognize_plan_rows(
        &self,
        source: &RgbImage,
        boxes: &[TextBox],
        rows: &[RecognitionRow],
        indices: &[usize],
    ) -> OcrResult<(Vec<RecognitionResult>, RecTimings)> {
        let mut timings = RecTimings::default();
        let _prof = std::env::var("OCR_RS_PROFILE").is_ok();
        let mut slots: Vec<Option<RecognitionResult>> = vec![None; indices.len()];
        for (pos, &index) in indices.iter().enumerate() {
            let crop_started = Instant::now();
            let crop = self.plan_row_crop(source, &boxes[index], &rows[index])?;
            timings.preprocess_ms += RecTimings::elapsed(crop_started);
            let _t0 = std::time::Instant::now();
            let input =
                self.pack_crops_batch(&[crop.as_ref()], Some(rows[index].max_width), false)?;
            let _pre = _t0.elapsed().as_secs_f64() * 1000.0;
            timings.preprocess_ms += _pre;
            let _t1 = std::time::Instant::now();
            self.run_rec_dynamic(input.view().into_dyn(), |output| {
                let shape = output.shape();
                if shape.len() != 3 || shape[0] != 1 {
                    return Err(OcrError::PostprocessError(format!(
                        "Region batch inference output shape error: {:?}",
                        shape
                    )));
                }
                let sample_output = output.index_axis(Axis(0), 0).into_dyn();
                slots[pos] = Some(self.decode_output_view(sample_output)?);
                Ok(())
            })?;
            let _run = _t1.elapsed().as_secs_f64() * 1000.0;
            timings.rec_ms += _run;
            if _prof {
                eprintln!("PROFILE rec batch={:?} pre={:.2} run={:.2}", input.shape(), _pre, _run);
            }
        }
        let results = slots
            .into_iter()
            .collect::<Option<Vec<RecognitionResult>>>()
            .ok_or_else(|| OcrError::RecognitionError("missing row result".to_string()))?;
        Ok((results, timings))
    }

    fn preprocess_regions_batch(
        &self,
        source: &RgbImage,
        boxes: &[TextBox],
    ) -> OcrResult<Array4<f32>> {
        self.preprocess_regions_batch_padded(source, boxes, None)
    }

    fn preprocess_regions_batch_padded(
        &self,
        source: &RgbImage,
        boxes: &[TextBox],
        fixed_max_width: Option<usize>,
    ) -> OcrResult<Array4<f32>> {
        if boxes.is_empty() {
            return Ok(Array4::<f32>::zeros((
                0,
                3,
                self.options.target_height as usize,
                0,
            )));
        }

        // Crop every box at native resolution first, exactly like qppocr's
        // pipeline: perspective crop (with the vertical-strip rotation), then
        // resize each crop into the shared batch canvas. Short lines are
        // recomposed into a line-like canvas first; see `rec_crop`.
        let mut crops = Vec::with_capacity(boxes.len());
        for text_box in boxes {
            crops.push(self.rec_crop(source, text_box)?.0);
        }
        let crops: Vec<&RgbImage> = crops.iter().collect();
        self.pack_crops_batch(&crops, fixed_max_width, false)
    }

    /// Pack already-cropped rows into one recognition canvas.
    fn pack_crops_batch(
        &self,
        crops: &[&RgbImage],
        fixed_max_width: Option<usize>,
        parallel: bool,
    ) -> OcrResult<Array4<f32>> {
        if self.options.target_height == 0 {
            return Err(OcrError::InvalidParameter(
                "Recognition target height must be greater than 0".into(),
            ));
        }
        if crops.is_empty() {
            return Ok(Array4::<f32>::zeros((
                0,
                3,
                self.options.target_height as usize,
                0,
            )));
        }

        let target_height = self.options.target_height;
        let pad_min_h = crate::crop::REC_PAD_MIN_H;
        let max_width = match fixed_max_width {
            Some(width) => width.max(1),
            None => {
                let max_ratio = crops
                    .iter()
                    .map(|crop| batch_ratio(crop, target_height, pad_min_h))
                    .fold(REC_MIN_WIDTH as f32 / target_height as f32, f32::max);
                ((target_height as f32 * max_ratio) as u32)
                    .max(REC_MIN_WIDTH)
                    .max(1) as usize
            }
        };
        let batch_size = crops.len();
        let target_height_usize = target_height as usize;
        let sample_size = 3 * target_height_usize * max_width;

        let mut batch = Array4::<f32>::zeros((batch_size, 3, target_height_usize, max_width));
        // The unused right edge of the canvas is normally the tensor's zero
        // fill, which normalizes to mid-gray. A glyph that ends at the crop's
        // right edge (a line-final `OCR`) then sits against a gray block and
        // can lose its last character. Filling the canvas with the page
        // background keeps that margin white. On by default; set
        // `ANYDOC_MNN_REC_WHITE_PAD=0` to restore the zero fill for ablation.
        if std::env::var("ANYDOC_MNN_REC_WHITE_PAD").map_or(true, |value| value != "0") {
            for (channel, (mean, std)) in self
                .normalize_params
                .mean
                .iter()
                .zip(self.normalize_params.std.iter())
                .enumerate()
            {
                if *std != 0.0 {
                    batch
                        .index_axis_mut(Axis(1), channel)
                        .fill((1.0 - mean) / std);
                }
            }
        }
        let data = batch
            .as_slice_mut()
            .expect("Array4 created by zeros should be contiguous");
        let scales = [
            1.0 / (255.0 * self.normalize_params.std[0]),
            1.0 / (255.0 * self.normalize_params.std[1]),
            1.0 / (255.0 * self.normalize_params.std[2]),
        ];
        let offsets = [
            -self.normalize_params.mean[0] / self.normalize_params.std[0],
            -self.normalize_params.mean[1] / self.normalize_params.std[1],
            -self.normalize_params.mean[2] / self.normalize_params.std[2],
        ];

        if parallel && crops.len() > 1 {
            data.par_chunks_mut(sample_size)
                .zip(crops.par_iter())
                .for_each(|(sample, crop)| {
                    pack_crop(
                        crop,
                        target_height,
                        max_width as u32,
                        sample,
                        crop_pads(crop, target_height, pad_min_h),
                        &scales,
                        &offsets,
                    );
                });
        } else {
            for (i, crop) in crops.iter().enumerate() {
                let sample_offset = i * sample_size;
                pack_crop(
                    crop,
                    target_height,
                    max_width as u32,
                    &mut data[sample_offset..sample_offset + sample_size],
                    crop_pads(crop, target_height, pad_min_h),
                    &scales,
                    &offsets,
                );
            }
        }

        Ok(batch)
    }

    /// Internal batch recognition
    fn recognize_batch_internal(
        &self,
        images: &[DynamicImage],
    ) -> OcrResult<Vec<RecognitionResult>> {
        if images.is_empty() {
            return Ok(Vec::new());
        }

        // If only one image, process individually
        if images.len() == 1 {
            return Ok(vec![self.recognize(&images[0])?]);
        }

        // Batch preprocessing
        let batch_input = crate::preprocess::preprocess_batch_for_rec(
            images,
            self.options.target_height,
            &self.normalize_params,
        )?;

        // Batch inference
        let batch_output = self.engine.run_dynamic(batch_input.view().into_dyn())?;

        // Decode output for each sample
        let shape = batch_output.shape();
        if shape.len() != 3 {
            return Err(OcrError::PostprocessError(format!(
                "Batch inference output shape error: {:?}",
                shape
            )));
        }

        let batch_size = shape[0];
        let mut results = Vec::with_capacity(batch_size);

        for i in 0..batch_size {
            let sample_output = batch_output.index_axis(Axis(0), i).into_dyn();
            let result = self.decode_output_view(sample_output)?;
            results.push(result);
        }

        Ok(results)
    }

    fn decode_output_view(&self, output: ArrayViewD<'_, f32>) -> OcrResult<RecognitionResult> {
        let shape = output.shape();
        let output_data = match output.as_slice_memory_order() {
            Some(slice) => Cow::Borrowed(slice),
            None => Cow::Owned(output.iter().copied().collect()),
        };

        // Output shape should be [batch, seq_len, num_classes] or [seq_len, num_classes]
        let (seq_len, num_classes) = if shape.len() == 3 {
            (shape[1], shape[2])
        } else if shape.len() == 2 {
            (shape[0], shape[1])
        } else {
            return Err(OcrError::PostprocessError(format!(
                "Invalid output shape: {:?}",
                shape
            )));
        };

        if num_classes == 0 {
            return Err(OcrError::PostprocessError(
                "Invalid output shape with zero classes".into(),
            ));
        }

        // CTC decoding
        let mut char_scores = Vec::with_capacity(seq_len.min(32));
        let mut text = String::new();
        let mut score_sum = 0.0f32;
        let mut prev_idx = 0usize;

        for t in 0..seq_len {
            // Find character with maximum probability at current time step
            let start = t * num_classes;
            let end = start + num_classes;
            let probs = &output_data[start..end];

            let mut max_idx = 0usize;
            let mut max_prob = f32::NEG_INFINITY;
            for (idx, &prob) in probs.iter().enumerate() {
                if prob > max_prob {
                    max_idx = idx;
                    max_prob = prob;
                }
            }

            // CTC decoding rule: skip blank (index 0) and duplicate characters
            if max_idx != 0 && max_idx != prev_idx && max_idx < self.charset.len() {
                let ch = self.charset[max_idx];

                // Use raw logit value as confidence (model output is already softmax probability)
                // For large character sets, softmax scores can be very small, so use max_prob directly
                let score = max_prob;

                // Only filter out very low confidence characters
                let threshold = if Self::is_punctuation(ch) {
                    self.options.punct_min_score
                } else {
                    self.options.min_score
                };

                if score >= threshold {
                    text.push(ch);
                    score_sum += score;
                    char_scores.push((ch, score));
                }
            }

            prev_idx = max_idx;
        }

        // Calculate average confidence
        let confidence = if char_scores.is_empty() {
            0.0
        } else {
            score_sum / char_scores.len() as f32
        };

        Ok(RecognitionResult::new(text, confidence, char_scores))
    }

    /// Check if character is punctuation
    fn is_punctuation(ch: char) -> bool {
        PUNCTUATIONS.contains(&ch)
    }
}

fn row_parallelism_enabled(row_count: usize) -> bool {
    if row_count < 2 {
        return false;
    }
    if std::env::var("ANYDOC_MNN_ROW_PARALLEL")
        .is_ok_and(|value| value == "0" || value.eq_ignore_ascii_case("false"))
    {
        return false;
    }
    std::thread::available_parallelism().is_ok_and(|cores| cores.get() > 1)
}


fn source_points_for_text_box(
    text_box: &TextBox,
    image_width: u32,
    image_height: u32,
) -> Option<[[f32; 2]; 4]> {
    if let Some(points) = text_box.points {
        // qppocr feeds the detector's corners into the homography unchanged
        // (the sampler itself replicates/clamps), so do not pre-clamp here:
        // clamping the control points would shift the whole crop.
        return Some(points.map(|point| [point.x, point.y]));
    }

    rect_source_points_for_text_box(text_box, image_width, image_height)
}

fn rect_source_points_for_text_box(
    text_box: &TextBox,
    image_width: u32,
    image_height: u32,
) -> Option<[[f32; 2]; 4]> {
    let left = text_box.rect.left().max(0) as u32;
    let top = text_box.rect.top().max(0) as u32;
    let right = left
        .saturating_add(text_box.rect.width())
        .min(image_width);
    let bottom = top
        .saturating_add(text_box.rect.height())
        .min(image_height);

    if right <= left || bottom <= top {
        return None;
    }

    Some([
        [left as f32, top as f32],
        [right as f32, top as f32],
        [right as f32, bottom as f32],
        [left as f32, bottom as f32],
    ])
}

/// Low-level recognition API
impl RecModel {
    /// Raw inference interface
    ///
    /// Execute model inference directly without preprocessing and postprocessing
    ///
    /// # Parameters
    /// - `input`: Preprocessed input tensor [1, 3, H, W]
    ///
    /// # Returns
    /// Model raw output
    pub fn run_raw(&self, input: ndarray::ArrayViewD<f32>) -> OcrResult<ArrayD<f32>> {
        Ok(self.engine.run_dynamic(input)?)
    }

    /// Get model input shape
    pub fn input_shape(&self) -> &[usize] {
        self.engine.input_shape()
    }

    /// Get model output shape
    pub fn output_shape(&self) -> &[usize] {
        self.engine.output_shape()
    }

    /// Get charset
    pub fn charset(&self) -> &[char] {
        &self.charset
    }

    /// Get character by index
    pub fn get_char(&self, index: usize) -> Option<char> {
        self.charset.get(index).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rec_options_default() {
        let opts = RecOptions::default();
        assert_eq!(opts.target_height, 48);
        assert_eq!(opts.min_score, 0.3);
        assert_eq!(opts.punct_min_score, 0.1);
        assert_eq!(opts.batch_size, 8);
        assert!(opts.enable_batch);
    }

    #[test]
    fn test_rec_options_builder() {
        let opts = RecOptions::new()
            .with_target_height(32)
            .with_min_score(0.6)
            .with_punct_min_score(0.2)
            .with_batch_size(16)
            .with_batch(false);

        assert_eq!(opts.target_height, 32);
        assert_eq!(opts.min_score, 0.6);
        assert_eq!(opts.punct_min_score, 0.2);
        assert_eq!(opts.batch_size, 16);
        assert!(!opts.enable_batch);
    }

    #[test]
    fn test_recognition_result_new() {
        let char_scores = vec![
            ('H', 0.99),
            ('e', 0.94),
            ('l', 0.93),
            ('l', 0.95),
            ('o', 0.94),
        ];
        let result = RecognitionResult::new("Hello".to_string(), 0.95, char_scores.clone());

        assert_eq!(result.text, "Hello");
        assert_eq!(result.confidence, 0.95);
        assert_eq!(result.char_scores.len(), 5);
        assert_eq!(result.char_scores[0].0, 'H');
        assert_eq!(result.char_scores[0].1, 0.99);
    }

    #[test]
    fn test_recognition_result_is_valid() {
        let result = RecognitionResult::new(
            "Hello".to_string(),
            0.95,
            vec![
                ('H', 0.99),
                ('e', 0.94),
                ('l', 0.93),
                ('l', 0.95),
                ('o', 0.94),
            ],
        );

        assert!(result.is_valid(0.9));
        assert!(result.is_valid(0.95));
        assert!(!result.is_valid(0.96));
        assert!(!result.is_valid(0.99));
    }

    #[test]
    fn test_recognition_result_empty() {
        let result = RecognitionResult::new(String::new(), 0.0, vec![]);

        assert!(result.text.is_empty());
        assert_eq!(result.confidence, 0.0);
        assert!(!result.is_valid(0.1));
    }

    #[test]
    fn test_vertical_box_is_cropped_then_rotated_before_packing() {
        let source = RgbImage::from_pixel(200, 200, image::Rgb([255, 255, 255]));
        let text_box = TextBox::with_points(
            imageproc::rect::Rect::at(50, 20).of_size(10, 120),
            0.9,
            [
                imageproc::point::Point::new(50.0, 20.0),
                imageproc::point::Point::new(60.0, 20.0),
                imageproc::point::Point::new(60.0, 140.0),
                imageproc::point::Point::new(50.0, 140.0),
            ],
        );

        let points = source_points_for_text_box(&text_box, 200, 200).unwrap();
        let crop = crop_text_box(&source, &points);
        // 10x120 vertical strip -> clockwise rotation to 120x10.
        assert_eq!((crop.width(), crop.height()), (120, 10));
    }

    #[test]
    fn crop_dimensions_match_sampled_crop() {
        let source = RgbImage::from_pixel(200, 200, image::Rgb([255, 255, 255]));
        for points in [
            [[50.0, 20.0], [150.0, 20.0], [150.0, 40.0], [50.0, 40.0]],
            [[50.0, 20.0], [60.0, 20.0], [60.0, 140.0], [50.0, 140.0]],
        ] {
            let crop = crop_text_box(&source, &points);
            let (width, height) = crop_text_box_dimensions(&points);
            assert_eq!((width as u32, height as u32), crop.dimensions());
        }
    }

    #[test]
    fn test_rect_points_are_not_pre_clamped() {
        let text_box = TextBox::new(imageproc::rect::Rect::at(90, 10).of_size(20, 30), 0.9);
        let points = source_points_for_text_box(&text_box, 100, 100).unwrap();
        // Right/bottom stay at the image edge (width/height), matching the
        // detector's own clamp to dest_w/dest_h in qppocr.
        assert_eq!(
            points,
            [[90.0, 10.0], [100.0, 10.0], [100.0, 40.0], [90.0, 40.0]]
        );
    }

    #[test]
    fn test_is_punctuation_common() {
        // English punctuation
        assert!(RecModel::is_punctuation(','));
        assert!(RecModel::is_punctuation('.'));
        assert!(RecModel::is_punctuation('!'));
        assert!(RecModel::is_punctuation('?'));
        assert!(RecModel::is_punctuation(';'));
        assert!(RecModel::is_punctuation(':'));
        assert!(RecModel::is_punctuation('"'));
        assert!(RecModel::is_punctuation('\''));
    }

    #[test]
    fn test_is_punctuation_chinese() {
        // Chinese punctuation
        assert!(RecModel::is_punctuation('，'));
        assert!(RecModel::is_punctuation('。'));
        assert!(RecModel::is_punctuation('！'));
        assert!(RecModel::is_punctuation('？'));
        assert!(RecModel::is_punctuation('；'));
        assert!(RecModel::is_punctuation('：'));
        assert!(RecModel::is_punctuation('、'));
        assert!(RecModel::is_punctuation('—'));
        assert!(RecModel::is_punctuation('…'));
    }

    #[test]
    fn test_is_punctuation_brackets() {
        assert!(RecModel::is_punctuation('('));
        assert!(RecModel::is_punctuation(')'));
        assert!(RecModel::is_punctuation('['));
        assert!(RecModel::is_punctuation(']'));
        assert!(RecModel::is_punctuation('{'));
        assert!(RecModel::is_punctuation('}'));
        assert!(RecModel::is_punctuation('「'));
        assert!(RecModel::is_punctuation('」'));
        assert!(RecModel::is_punctuation('《'));
        assert!(RecModel::is_punctuation('》'));
    }

    #[test]
    fn test_is_punctuation_false() {
        // Non-punctuation characters
        assert!(!RecModel::is_punctuation('A'));
        assert!(!RecModel::is_punctuation('z'));
        assert!(!RecModel::is_punctuation('0'));
        assert!(!RecModel::is_punctuation('中'));
        assert!(!RecModel::is_punctuation('文'));
        assert!(!RecModel::is_punctuation(' '));
    }

    #[test]
    fn plan_batches_keeps_short_rows_out_of_prose_width() {
        let rows = [(40.0, false), (4.4, true), (20.0, false), (21.0, false)];
        let batches = plan_recognition_batches(&rows, 48, 8);
        // The short row is alone at its own width.
        let short = batches
            .iter()
            .find(|batch| batch.indices == vec![1])
            .expect("short row has its own batch");
        assert_eq!(short.max_width, 212);
        // No batch mixes it with a prose row.
        for batch in &batches {
            assert!(!(batch.indices.contains(&1) && batch.indices.len() > 1));
        }
        // The prose rows keep their own width class (40 and 21 ratios differ
        // by more than 2x, so they do not share a canvas either).
        let prose = batches
            .iter()
            .find(|batch| batch.indices.contains(&0))
            .expect("prose row batched");
        assert_eq!(prose.indices, vec![0]);
        assert_eq!(prose.max_width, (48.0f32 * 40.0).ceil() as usize);
        let ordinary = batches
            .iter()
            .find(|batch| batch.indices.contains(&2))
            .expect("ordinary rows batched");
        assert_eq!(ordinary.indices, vec![2, 3]);
        assert_eq!(ordinary.max_width, (48.0f32 * 21.0).ceil() as usize);
    }

    #[test]
    fn plan_batches_separates_width_classes() {
        // 48*8 = 384 and 48*12 = 576 land in different power-of-two buckets;
        // grouping them would pad the narrow row by more than 2x.
        let rows = [(8.0, false), (12.0, false), (8.2, false)];
        let batches = plan_recognition_batches(&rows, 48, 8);
        assert_eq!(batches.len(), 2);
        // Input order is preserved inside a bucket.
        let first = batches.iter().find(|b| b.indices.contains(&0)).unwrap();
        assert_eq!(first.indices, vec![0, 2]);
        let second = batches.iter().find(|b| b.indices.contains(&1)).unwrap();
        assert_eq!(second.indices, vec![1]);
    }

    #[test]
    fn plan_batches_respects_batch_size() {
        let rows = vec![(10.0, false); 10];
        let batches = plan_recognition_batches(&rows, 48, 4);
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].indices, vec![0, 1, 2, 3]);
        assert_eq!(batches[2].indices, vec![8, 9]);
    }
}
