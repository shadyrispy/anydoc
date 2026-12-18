//! Text Recognition Model
//!
//! Provides text recognition functionality based on PaddleOCR recognition models

use image::{DynamicImage, RgbImage};
use ndarray::{Array4, ArrayD, ArrayViewD, Axis};
use rayon::prelude::*;
use std::{borrow::Cow, path::Path};

use crate::crop::{batch_ratio, crop_pads, crop_text_box, pack_crop, REC_MIN_WIDTH};
use crate::error::{OcrError, OcrResult};
use crate::mnn::{InferenceConfig, InferenceEngine};
use crate::postprocess::TextBox;
use crate::preprocess::{preprocess_for_rec, NormalizeParams};

/// Bench-only width-bucketed batching.
///
/// `OCR_RS_WIDTH_BUCKETS=1` enables it; `OCR_RS_BUCKET_RATIO` (default 1.35)
/// caps the max/min resized width inside one batch; `OCR_RS_BUCKET_LONG` (px)
/// forces wider rows to run alone (default: 2x the page median width).
fn bench_bucket_config() -> Option<(f32, Option<f32>)> {
    if std::env::var("OCR_RS_WIDTH_BUCKETS").ok().as_deref() != Some("1") {
        return None;
    }
    let ratio = std::env::var("OCR_RS_BUCKET_RATIO")
        .ok()
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|value| *value > 1.0)
        .unwrap_or(1.35);
    let long = std::env::var("OCR_RS_BUCKET_LONG")
        .ok()
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|value| *value > 0.0);
    Some((ratio, long))
}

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

        // Inference (using dynamic shape)
        let output = self.engine.run_dynamic(input.view().into_dyn())?;

        // Decode
        self.decode_output_view(output.view())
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

    pub(crate) fn recognize_regions(
        &self,
        image: &DynamicImage,
        boxes: &[TextBox],
    ) -> OcrResult<Vec<RecognitionResult>> {
        if boxes.is_empty() {
            return Ok(Vec::new());
        }

        let source = image.to_rgb8();
        self.recognize_regions_rgb(&source, boxes)
    }

    /// Same as [`Self::recognize_regions`] but reuses an already-decoded RGB
    /// page. Parallel engines share one buffer instead of converting (and thus
    /// copying) the full page once per engine.
    pub(crate) fn recognize_regions_rgb(
        &self,
        source: &RgbImage,
        boxes: &[TextBox],
    ) -> OcrResult<Vec<RecognitionResult>> {
        if boxes.is_empty() {
            return Ok(Vec::new());
        }

        let mut results = Vec::with_capacity(boxes.len());
        let batch_size = self.options.batch_size.max(1);

        let _prof = std::env::var("OCR_RS_PROFILE").is_ok();
        let _tp = std::time::Instant::now();

        // Bench-only width bucketing: sort rows by their resized width, group
        // near-equal widths into one batch and send long rows alone. Batches
        // padded to a similar width forward faster than batches padded to the
        // page's widest row, and the narrower padding changes fewer outputs.
        // Results are written back through the original row index, so the
        // returned sequence is unchanged.
        if let Some((ratio, long_override)) = bench_bucket_config() {
            if batch_size > 1 {
                let target_height = self.options.target_height;
                let crops = self.crop_regions(source, boxes)?;
                let pad_min_h = crate::crop::REC_PAD_MIN_H;
                let widths: Vec<f32> = crops
                    .iter()
                    .map(|crop| {
                        (target_height as f32 * batch_ratio(crop, target_height, pad_min_h))
                            .ceil()
                            .max(REC_MIN_WIDTH as f32)
                    })
                    .collect();
                let long_threshold = match long_override {
                    Some(width) => width,
                    None => {
                        let mut sorted = widths.clone();
                        sorted.sort_by(f32::total_cmp);
                        let median = sorted[sorted.len() / 2].max(1.0);
                        2.0 * median
                    }
                };
                let mut order: Vec<usize> = (0..crops.len()).collect();
                order.sort_by(|a, b| {
                    widths[*a].total_cmp(&widths[*b]).then_with(|| a.cmp(b))
                });
                let mut groups: Vec<Vec<usize>> = Vec::new();
                let mut cursor = 0;
                while cursor < order.len() {
                    let first = order[cursor];
                    cursor += 1;
                    if widths[first] > long_threshold {
                        groups.push(vec![first]);
                        continue;
                    }
                    let mut group = vec![first];
                    while cursor < order.len() && group.len() < batch_size {
                        let candidate = order[cursor];
                        if widths[candidate] > long_threshold
                            || widths[candidate] > widths[first] * ratio
                        {
                            break;
                        }
                        group.push(candidate);
                        cursor += 1;
                    }
                    groups.push(group);
                }
                let mut slots: Vec<Option<RecognitionResult>> =
                    (0..boxes.len()).map(|_| None).collect();
                for group in &groups {
                    let refs: Vec<&RgbImage> = group.iter().map(|index| &crops[*index]).collect();
                    let _t0 = std::time::Instant::now();
                    let batch_input = self.pack_crops_batch(&refs)?;
                    let _pre = _t0.elapsed().as_secs_f64() * 1000.0;
                    let _t1 = std::time::Instant::now();
                    let batch_output = self.engine.run_dynamic(batch_input.view().into_dyn())?;
                    let _run = _t1.elapsed().as_secs_f64() * 1000.0;
                    let _t2 = std::time::Instant::now();
                    let shape = batch_output.shape();
                    if shape.len() != 3 {
                        return Err(OcrError::PostprocessError(format!(
                            "Region batch inference output shape error: {:?}",
                            shape
                        )));
                    }
                    for (offset, index) in group.iter().enumerate() {
                        let sample_output = batch_output.index_axis(Axis(0), offset).into_dyn();
                        slots[*index] = Some(self.decode_output_view(sample_output)?);
                    }
                    if _prof {
                        eprintln!(
                            "PROFILE rec batch={:?} group_first={:.1} group_max={:.1} pre={:.2} run={:.2} decode={:.2}",
                            batch_input.shape(),
                            widths[group[0]],
                            widths[group[group.len() - 1]],
                            _pre,
                            _run,
                            _t2.elapsed().as_secs_f64() * 1000.0
                        );
                    }
                }
                if _prof {
                    eprintln!(
                        "PROFILE rec_total boxes={} batches={} wall={:.2} ms bucket_ratio={:.2} long={:.1}",
                        boxes.len(),
                        groups.len(),
                        _tp.elapsed().as_secs_f64() * 1000.0,
                        ratio,
                        long_threshold
                    );
                }
                return Ok(slots
                    .into_iter()
                    .map(|slot| slot.expect("every bucketed recognition slot is filled"))
                    .collect());
            }
        }

        for chunk in boxes.chunks(batch_size) {
            let _t0 = std::time::Instant::now();
            let batch_input = self.preprocess_regions_batch(source, chunk)?;
            let _pre = _t0.elapsed().as_secs_f64() * 1000.0;
            let _t1 = std::time::Instant::now();
            let batch_output = self.engine.run_dynamic(batch_input.view().into_dyn())?;
            let _run = _t1.elapsed().as_secs_f64() * 1000.0;
            let _t2 = std::time::Instant::now();

            let shape = batch_output.shape();
            if shape.len() != 3 {
                return Err(OcrError::PostprocessError(format!(
                    "Region batch inference output shape error: {:?}",
                    shape
                )));
            }

            for i in 0..shape[0] {
                let sample_output = batch_output.index_axis(Axis(0), i).into_dyn();
                results.push(self.decode_output_view(sample_output)?);
            }
            if _prof {
                eprintln!(
                    "PROFILE rec batch={:?} pre={:.2} run={:.2} decode={:.2}",
                    batch_input.shape(), _pre, _run, _t2.elapsed().as_secs_f64() * 1000.0
                );
            }
        }
        if _prof {
            eprintln!(
                "PROFILE rec_total boxes={} batches={} wall={:.2} ms",
                boxes.len(), boxes.len().div_ceil(batch_size),
                _tp.elapsed().as_secs_f64() * 1000.0
            );
        }

        Ok(results)
    }

    pub(crate) fn recognize_regions_exact_parallel(
        &self,
        image: &DynamicImage,
        boxes: &[TextBox],
    ) -> OcrResult<Vec<RecognitionResult>> {
        if boxes.is_empty() {
            return Ok(Vec::new());
        }

        let source = image.to_rgb8();
        boxes
            .par_iter()
            .map(|text_box| {
                let input =
                    self.preprocess_regions_batch(&source, std::slice::from_ref(text_box))?;
                let output = self.engine.run_dynamic(input.view().into_dyn())?;
                self.decode_output_view(output.view())
            })
            .collect()
    }

    fn preprocess_regions_batch(
        &self,
        source: &RgbImage,
        boxes: &[TextBox],
    ) -> OcrResult<Array4<f32>> {
        if boxes.is_empty() {
            return Ok(Array4::<f32>::zeros((
                0,
                3,
                self.options.target_height as usize,
                0,
            )));
        }

        let crops = self.crop_regions(source, boxes)?;
        let refs: Vec<&RgbImage> = crops.iter().collect();
        self.pack_crops_batch(&refs)
    }

    /// Crop every box at native resolution, exactly like qppocr's pipeline:
    /// perspective crop (with the vertical-strip rotation).
    fn crop_regions(&self, source: &RgbImage, boxes: &[TextBox]) -> OcrResult<Vec<RgbImage>> {
        let mut crops = Vec::with_capacity(boxes.len());
        for text_box in boxes {
            let points = source_points_for_text_box(text_box, source.width(), source.height())
                .ok_or_else(|| {
                    OcrError::PreprocessError(format!(
                        "Failed to render recognition region: {:?}",
                        text_box.rect
                    ))
                })?;
            crops.push(crop_text_box(source, &points));
        }
        Ok(crops)
    }

    /// Pack already-cropped rows into one batch canvas sized to the widest row.
    fn pack_crops_batch(&self, crops: &[&RgbImage]) -> OcrResult<Array4<f32>> {
        if crops.is_empty() {
            return Ok(Array4::<f32>::zeros((
                0,
                3,
                self.options.target_height as usize,
                0,
            )));
        }

        if self.options.target_height == 0 {
            return Err(OcrError::InvalidParameter(
                "Recognition target height must be greater than 0".into(),
            ));
        }

        let target_height = self.options.target_height;
        let pad_min_h = crate::crop::REC_PAD_MIN_H;
        let max_ratio = crops
            .iter()
            .map(|crop| batch_ratio(crop, target_height, pad_min_h))
            .fold(REC_MIN_WIDTH as f32 / target_height as f32, f32::max);
        let max_width = ((target_height as f32 * max_ratio) as u32)
            .max(REC_MIN_WIDTH)
            .max(1) as usize;
        let batch_size = crops.len();
        let target_height_usize = target_height as usize;
        let sample_size = 3 * target_height_usize * max_width;

        let mut batch = Array4::<f32>::zeros((batch_size, 3, target_height_usize, max_width));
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
}
