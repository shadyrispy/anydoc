//! Text Detection Model
//!
//! Provides text region detection functionality based on PaddleOCR detection models

use image::{DynamicImage, GenericImageView, Rgb, RgbImage};
use imageproc::geometric_transformations::{warp_into, Interpolation, Projection};
use imageproc::point::Point;
use imageproc::rect::Rect;
use ndarray::ArrayD;
use std::path::Path;

use crate::error::{OcrError, OcrResult};
use crate::mnn::{InferenceConfig, InferenceEngine};
use crate::postprocess::{
    extract_boxes_with_unclip_scored, merge_same_line_boxes, sort_boxes_by_reading_order,
    TextBox,
};
use crate::preprocess::{preprocess_for_det, resize_to_max_side, NormalizeParams};

/// Bench-only detection ROI: crop away page margins before detection.
///
/// Enabled with `OCR_RS_DET_ROI=1`. The crop is expanded by
/// `OCR_RS_DET_ROI_MARGIN` pixels (default 24) and boxes are mapped back to
/// full-page coordinates, so recognition still crops from the original page.
fn det_roi_enabled() -> bool {
    matches!(std::env::var("OCR_RS_DET_ROI").as_deref(), Ok("1"))
}

fn det_roi_env_u32(name: &str, default: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(default)
}

/// Bounding box of non-background pixels, ignoring isolated speckles.
///
/// Returns `(x, y, width, height)` in page coordinates, or `None` when the
/// page is blank or the content box covers (almost) the whole page.
fn content_bbox(image: &DynamicImage, threshold: u8, margin: u32) -> Option<(u32, u32, u32, u32)> {
    let rgb = image.to_rgb8();
    let (width, height) = rgb.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let mut row_counts = vec![0u32; height as usize];
    let mut col_counts = vec![0u32; width as usize];
    let raw = rgb.as_raw();
    let stride = width as usize * 3;
    for y in 0..height as usize {
        let row = &raw[y * stride..(y + 1) * stride];
        let mut count = 0u32;
        for x in 0..width as usize {
            let pixel = &row[x * 3..x * 3 + 3];
            if pixel[0].min(pixel[1]).min(pixel[2]) < threshold {
                count += 1;
                col_counts[x] += 1;
            }
        }
        row_counts[y] = count;
    }
    let min_row = 2u32.max(width / 400);
    let min_col = 2u32.max(height / 400);
    let y0 = row_counts.iter().position(|&count| count >= min_row)?;
    let y1 = row_counts.iter().rposition(|&count| count >= min_row)?;
    let x0 = col_counts.iter().position(|&count| count >= min_col)?;
    let x1 = col_counts.iter().rposition(|&count| count >= min_col)?;
    let x0 = (x0 as u32).saturating_sub(margin);
    let y0 = (y0 as u32).saturating_sub(margin);
    let x1 = ((x1 as u32) + margin).min(width - 1);
    let y1 = ((y1 as u32) + margin).min(height - 1);
    let crop_w = x1 - x0 + 1;
    let crop_h = y1 - y0 + 1;
    // A crop that keeps nearly the whole page only adds work.
    if crop_w.saturating_mul(crop_h) as f64 > 0.985 * (width as f64 * height as f64) {
        return None;
    }
    Some((x0, y0, crop_w, crop_h))
}

/// Shift a box from cropped-image coordinates back into full-page coordinates.
fn translate_box(text_box: TextBox, dx: i32, dy: i32, max_width: u32, max_height: u32) -> TextBox {
    let left = (text_box.rect.left() + dx).max(0) as u32;
    let top = (text_box.rect.top() + dy).max(0) as u32;
    let width = text_box.rect.width().min(max_width.saturating_sub(left));
    let height = text_box.rect.height().min(max_height.saturating_sub(top));
    let points = text_box.points.map(|points| {
        points.map(|point| Point::new(point.x + dx as f32, point.y + dy as f32))
    });
    TextBox {
        rect: Rect::at(left as i32, top as i32).of_size(width, height),
        score: text_box.score,
        points,
    }
}

/// Detection precision mode
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DetPrecisionMode {
    /// Fast mode - single detection
    #[default]
    Fast,
}

/// Detection options
#[derive(Debug, Clone)]
pub struct DetOptions {
    /// Maximum image side length limit (will be scaled if exceeded)
    pub max_side_len: u32,
    /// Bounding box binarization threshold (0.0 - 1.0)
    pub box_threshold: f32,
    /// Text box expansion ratio
    pub unclip_ratio: f32,
    /// Pixel-level segmentation threshold
    pub score_threshold: f32,
    /// Minimum bounding box area
    pub min_area: u32,
    /// Bounding box border expansion
    pub box_border: u32,
    /// Merge fragments of the same horizontal line (qppocr `merge_same_line`)
    pub merge_boxes: bool,
    /// Same-line merge gap, as a fraction of the smaller line height (0.5 = qppocr)
    pub merge_line_gap: f32,
    /// Split tall boxes that contain several stacked text lines
    pub split_tall_boxes: bool,
    /// Legacy AABB merge distance (kept for API compatibility)
    pub merge_threshold: i32,
    /// Precision mode
    pub precision_mode: DetPrecisionMode,
    /// Scale ratios for multi-scale detection (high precision mode only)
    pub multi_scales: Vec<f32>,
    /// Block size for block detection (high precision mode only)
    pub block_size: u32,
    /// Overlap area for block detection
    pub block_overlap: u32,
    /// NMS IoU threshold
    pub nms_threshold: f32,
}

impl Default for DetOptions {
    fn default() -> Self {
        Self {
            max_side_len: 960,
            box_threshold: 0.5,
            unclip_ratio: 1.5,
            score_threshold: 0.3,
            min_area: 16,
            box_border: 5,
            merge_boxes: false,
            merge_line_gap: 0.5,
            split_tall_boxes: false,
            merge_threshold: 10,
            precision_mode: DetPrecisionMode::Fast,
            multi_scales: vec![0.5, 1.0, 1.5],
            block_size: 640,
            block_overlap: 100,
            nms_threshold: 0.3,
        }
    }
}

impl DetOptions {
    /// Create new detection options
    pub fn new() -> Self {
        Self::default()
    }

    /// Set maximum side length
    pub fn with_max_side_len(mut self, len: u32) -> Self {
        self.max_side_len = len;
        self
    }

    /// Set bounding box threshold
    pub fn with_box_threshold(mut self, threshold: f32) -> Self {
        self.box_threshold = threshold;
        self
    }

    /// Set segmentation threshold
    pub fn with_score_threshold(mut self, threshold: f32) -> Self {
        self.score_threshold = threshold;
        self
    }

    /// Set minimum area
    pub fn with_min_area(mut self, area: u32) -> Self {
        self.min_area = area;
        self
    }

    /// Set box border expansion
    pub fn with_box_border(mut self, border: u32) -> Self {
        self.box_border = border;
        self
    }

    /// Enable box merging
    pub fn with_merge_boxes(mut self, merge: bool) -> Self {
        self.merge_boxes = merge;
        self
    }

    /// Set merge threshold
    pub fn with_merge_threshold(mut self, threshold: i32) -> Self {
        self.merge_threshold = threshold;
        self
    }

    /// Set precision mode
    pub fn with_precision_mode(mut self, mode: DetPrecisionMode) -> Self {
        self.precision_mode = mode;
        self
    }

    /// Set multi-scale ratios
    pub fn with_multi_scales(mut self, scales: Vec<f32>) -> Self {
        self.multi_scales = scales;
        self
    }

    /// Set block size
    pub fn with_block_size(mut self, size: u32) -> Self {
        self.block_size = size;
        self
    }

    /// Fast mode preset
    pub fn fast() -> Self {
        Self {
            max_side_len: 960,
            precision_mode: DetPrecisionMode::Fast,
            ..Default::default()
        }
    }
}

/// ppocr `use_vertical_padding` thresholds, matching qppocr's defaults.
const VERTICAL_PADDING_WIDTH_HEIGHT_RATIO: f64 = 8.0;
const VERTICAL_PADDING_MIN_HEIGHT: u32 = 30;

/// Pad extremely wide or short strips top/bottom with black so their aspect
/// ratio stays within what the detector was trained on. Mirrors qppocr's
/// `vertical_padding` block: the source is scaled first, then padded, and the
/// padding is removed from boxes afterwards.
fn pad_vertical(image: &DynamicImage) -> (Option<DynamicImage>, u32) {
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return (None, 0);
    }
    if !(height <= VERTICAL_PADDING_MIN_HEIGHT
        || width as f64 / height as f64 > VERTICAL_PADDING_WIDTH_HEIGHT_RATIO)
    {
        return (None, 0);
    }
    let want = (width as f64 / VERTICAL_PADDING_WIDTH_HEIGHT_RATIO)
        .max(VERTICAL_PADDING_MIN_HEIGHT as f64)
        * 2.0;
    let pad = ((want - height as f64).abs() / 2.0) as u32;
    if pad == 0 {
        return (None, 0);
    }

    let source = image.to_rgb8();
    let mut padded = RgbImage::new(width, height + pad * 2);
    let stride = width as usize * 3;
    for row in 0..height as usize {
        let src = &source.as_raw()[row * stride..(row + 1) * stride];
        let dst = &mut padded.as_mut()[(row + pad as usize) * stride..][..stride];
        dst.copy_from_slice(src);
    }
    (Some(DynamicImage::ImageRgb8(padded)), pad)
}

/// Map a box from processed-image coordinates back to the original image,
/// removing `pad_top` first (qppocr's `to_image`).
fn remap_text_box(
    text_box: TextBox,
    ratio_x: f32,
    ratio_y: f32,
    pad_top: u32,
    width: u32,
    height: u32,
) -> TextBox {
    let Some(points) = text_box.points else {
        return text_box;
    };
    let max_x = width.saturating_sub(1) as f32;
    let max_y = height.saturating_sub(1) as f32;
    let points = points.map(|point| {
        Point::new(
            (point.x * ratio_x).clamp(0.0, max_x),
            ((point.y - pad_top as f32) * ratio_y).clamp(0.0, max_y),
        )
    });
    let min_x = points.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
    let min_y = points.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
    let max_x = points.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
    let max_y = points.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max);
    let rect = imageproc::rect::Rect::at(min_x.floor() as i32, min_y.floor() as i32).of_size(
        (max_x - min_x).ceil().max(1.0) as u32,
        (max_y - min_y).ceil().max(1.0) as u32,
    );
    TextBox::with_points(rect, text_box.score, points)
}

#[derive(Debug, Clone, Copy)]
struct DetectionGeometry {
    output_width: u32,
    output_height: u32,
    scaled_width: u32,
    scaled_height: u32,
    original_width: u32,
    original_height: u32,
}

/// Text detection model
pub struct DetModel {
    engine: InferenceEngine,
    options: DetOptions,
    normalize_params: NormalizeParams,
}

impl DetModel {
    /// Create detector from model file
    ///
    /// # Parameters
    /// - `model_path`: Model file path (.mnn format)
    /// - `config`: Optional inference config
    pub fn from_file(
        model_path: impl AsRef<Path>,
        config: Option<InferenceConfig>,
    ) -> OcrResult<Self> {
        let engine = InferenceEngine::from_file(model_path, config)?;
        Ok(Self {
            engine,
            options: DetOptions::default(),
            normalize_params: NormalizeParams::paddle_det(),
        })
    }

    /// Create detector from model bytes
    pub fn from_bytes(model_bytes: &[u8], config: Option<InferenceConfig>) -> OcrResult<Self> {
        let engine = InferenceEngine::from_buffer(model_bytes, config)?;
        Ok(Self {
            engine,
            options: DetOptions::default(),
            normalize_params: NormalizeParams::paddle_det(),
        })
    }

    /// Set detection options
    pub fn with_options(mut self, options: DetOptions) -> Self {
        self.options = options;
        self
    }

    /// Get current detection options
    pub fn options(&self) -> &DetOptions {
        &self.options
    }

    /// Modify detection options
    pub fn options_mut(&mut self) -> &mut DetOptions {
        &mut self.options
    }

    /// Detect text regions in image
    ///
    /// # Parameters
    /// - `image`: Input image
    ///
    /// # Returns
    /// List of detected text bounding boxes
    pub fn detect(&self, image: &DynamicImage) -> OcrResult<Vec<TextBox>> {
        self.detect_fast(image)
    }

    /// Detect and return cropped text images
    ///
    /// # Parameters
    /// - `image`: Input image
    ///
    /// # Returns
    /// List of (text image, corresponding bounding box)
    pub fn detect_and_crop(&self, image: &DynamicImage) -> OcrResult<Vec<(DynamicImage, TextBox)>> {
        let boxes = self.detect_expanded(image)?;
        let rotated_source = if boxes.iter().any(|text_box| text_box.points.is_some()) {
            Some(image.to_rgb8())
        } else {
            None
        };

        let mut results = Vec::with_capacity(boxes.len());
        let _prof = std::env::var("OCR_RS_PROFILE").is_ok();
        let _tc = std::time::Instant::now();

        for text_box in boxes {
            // Crop image
            let cropped = crop_text_region(image, rotated_source.as_ref(), &text_box);

            results.push((cropped, text_box));
        }
        if _prof {
            eprintln!(
                "PROFILE crop n={} total={:.2} ms",
                results.len(),
                _tc.elapsed().as_secs_f64() * 1000.0
            );
        }

        Ok(results)
    }

    pub(crate) fn detect_expanded(&self, image: &DynamicImage) -> OcrResult<Vec<TextBox>> {
        // `detect` already returns reading order; re-sorting here would
        // interleave the segments of a split tall box with neighbouring
        // columns and destroy table reading order.
        let boxes = self.detect(image)?;
        let (width, height) = image.dimensions();

        Ok(boxes
            .into_iter()
            .map(|text_box| text_box.expand(self.options.box_border, width, height))
            .collect())
    }

    /// Fast detection (single inference)
    fn detect_fast(&self, image: &DynamicImage) -> OcrResult<Vec<TextBox>> {
        let (full_width, full_height) = image.dimensions();

        let _prof = std::env::var("OCR_RS_PROFILE").is_ok();
        let _t0 = std::time::Instant::now();
        // Bench-only ROI: detect on the content box so page margins do not
        // pay for the detector. The crop is mapped back after post-processing.
        let roi = if det_roi_enabled() {
            let threshold = det_roi_env_u32("OCR_RS_DET_ROI_THRESHOLD", 230) as u8;
            let margin = det_roi_env_u32("OCR_RS_DET_ROI_MARGIN", 24);
            content_bbox(image, threshold, margin)
                .map(|(x, y, w, h)| (x, y, w, h, image.crop_imm(x, y, w, h)))
        } else {
            None
        };
        let source = roi.as_ref().map(|(_, _, _, _, cropped)| cropped).unwrap_or(image);
        let (original_width, original_height) = source.dimensions();
        // Keep the same detector pixel scale as a full-page run, so only the
        // amount of processed pixels shrinks.
        let max_side = if roi.is_some() {
            let full_long = full_width.max(full_height).max(1) as f64;
            let crop_long = original_width.max(original_height) as f64;
            ((self.options.max_side_len as f64 * crop_long / full_long).round() as u32).max(1)
        } else {
            self.options.max_side_len
        };
        // Scale image
        let scaled = resize_to_max_side(source, max_side)?;
        let (scaled_width, scaled_height) = scaled.dimensions();

        // ppocr's `use_vertical_padding`: extremely wide or short strips are
        // padded top/bottom with black after the scale step so the detector
        // sees a saner aspect ratio. Boxes are mapped back below.
        let (padded, pad_top) = pad_vertical(&scaled);
        let processed = padded.as_ref().unwrap_or(&scaled);
        let (processed_width, processed_height) = processed.dimensions();

        // Preprocess
        let input = preprocess_for_det(processed, &self.normalize_params)?;
        let _t_pre = _t0.elapsed().as_secs_f64() * 1000.0;
        let _t1 = std::time::Instant::now();

        // Inference (using dynamic shape)
        let output = self.engine.run_dynamic(input.view().into_dyn())?;
        let _t_run = _t1.elapsed().as_secs_f64() * 1000.0;
        let _t2 = std::time::Instant::now();

        // Post-processing - output shape matches input (including padding)
        let output_shape = output.shape();
        let out_w = output_shape[3] as u32;
        let out_h = output_shape[2] as u32;

        let geometry = DetectionGeometry {
            output_width: out_w,
            output_height: out_h,
            // Post-processing maps back into the processed (possibly padded)
            // image; the mapping below then removes the padding and applies
            // the scale to the real image bounds.
            scaled_width: processed_width,
            scaled_height: processed_height,
            original_width: if pad_top > 0 {
                processed_width
            } else {
                original_width
            },
            original_height: if pad_top > 0 {
                processed_height
            } else {
                original_height
            },
        };
        let mut boxes = self.postprocess_output(&output, geometry)?;
        if pad_top > 0 {
            let ratio_x = original_width as f32 / scaled_width as f32;
            let ratio_y = original_height as f32 / scaled_height as f32;
            boxes = boxes
                .into_iter()
                .map(|text_box| {
                    remap_text_box(
                        text_box,
                        ratio_x,
                        ratio_y,
                        pad_top,
                        original_width,
                        original_height,
                    )
                })
                .collect();
        }
        if let Some((roi_x, roi_y, _, _, _)) = &roi {
            let (dx, dy) = (*roi_x as i32, *roi_y as i32);
            boxes = boxes
                .into_iter()
                .map(|text_box| translate_box(text_box, dx, dy, full_width, full_height))
                .collect();
        }
        if _prof {
            eprintln!(
                "PROFILE det input={:?} roi={} pre={:.2} run={:.2} post={:.2}",
                input.shape(),
                if roi.is_some() { "on" } else { "off" },
                _t_pre,
                _t_run,
                _t2.elapsed().as_secs_f64() * 1000.0
            );
        }

        Ok(boxes)
    }

    /// Balanced mode detection (multi-scale)
    /// Scale image to maximum side length limit
    fn scale_image(&self, image: &DynamicImage) -> OcrResult<DynamicImage> {
        resize_to_max_side(image, self.options.max_side_len)
    }

    /// Post-process inference output
    fn postprocess_output(
        &self,
        output: &ArrayD<f32>,
        geometry: DetectionGeometry,
    ) -> OcrResult<Vec<TextBox>> {
        // Retrieve output data
        let output_shape = output.shape();
        if output_shape.len() < 3 {
            return Err(OcrError::PostprocessError(
                "Detection model output shape invalid".to_string(),
            ));
        }

        // Binarization
        let binary_mask: Vec<u8> = output
            .iter()
            .map(|&v| {
                if v > self.options.score_threshold {
                    255u8
                } else {
                    0u8
                }
            })
            .collect();

        // Extract bounding boxes (with unclip expansion). Boxes are scored
        // against the raw probability map before unclip (qppocr
        // `box_score_fast`) so `box_threshold` filters weak contour noise.
        let mut boxes = extract_boxes_with_unclip_scored(
            &binary_mask,
            geometry.output_width,
            geometry.output_height,
            geometry.scaled_width,
            geometry.scaled_height,
            geometry.original_width,
            geometry.original_height,
            output.as_slice().unwrap_or(&[]),
            self.options.min_area,
            self.options.unclip_ratio,
            self.options.box_threshold,
        );

        if self.options.merge_boxes {
            boxes = merge_same_line_boxes(boxes, self.options.merge_line_gap);
        }
        // Sort first, then split, so the segments of a column stay together in
        // reading order (a table is emitted column by column, like pdftotext).
        sort_boxes_by_reading_order(&mut boxes);
        if self.options.split_tall_boxes {
            boxes = split_tall_multi_row_boxes(
                boxes,
                output.as_slice().unwrap_or(&[]),
                geometry,
                self.options.score_threshold,
            );
        }

        Ok(boxes)
    }
}

/// Split tall, line-shaped boxes that contain several stacked text lines.
///
/// A table column whose row gaps are below the DB threshold can come out of
/// the detector as one tall box. The recognition crop then rotates the whole
/// column as if it were a single sideways line and the text is lost. For
/// axis-aligned boxes that are at least two page line-heights tall *and* at
/// least one and a half line-heights wide (a stack of horizontal lines, not a
/// single rotated line), cut them at the row valleys of the DB map.
///
/// Table columns share one row grid but a single column's projection can be
/// too weak to cut (tall glyphs almost touch). Columns that overlap vertically
/// are therefore clustered and cut on the **union** profile; the resulting
/// cut rows apply to every column of the table. The page line height is the
/// median height of horizontal boxes in the same detection pass; boxes that do
/// not clear the gates (rotated single lines, narrow vertical text) stay as is.
///
/// Boxes whose centre falls inside a split column are absorbed: they are
/// fragments of the same cells (typically the column header detected twice)
/// and would otherwise duplicate lines.
fn split_tall_multi_row_boxes(
    boxes: Vec<TextBox>,
    pred: &[f32],
    geometry: DetectionGeometry,
    score_threshold: f32,
) -> Vec<TextBox> {
    if pred.len() < (geometry.output_width * geometry.output_height) as usize {
        return boxes;
    }
    let mut heights: Vec<f32> = boxes
        .iter()
        .filter_map(axis_aligned_dims)
        .filter(|&(w, h)| w >= 1.5 * h && h >= 6.0)
        .map(|(_, h)| h)
        .collect();
    if heights.len() < 5 {
        return boxes;
    }
    heights.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let line_height = heights[heights.len() / 2];
    if line_height <= 0.0 {
        return boxes;
    }

    let sx = geometry.scaled_width as f32 / geometry.original_width as f32;
    let sy = geometry.scaled_height as f32 / geometry.original_height as f32;
    let inv_sx = geometry.original_width as f32 / geometry.scaled_width as f32;
    let inv_sy = geometry.original_height as f32 / geometry.scaled_height as f32;
    let out_w = geometry.output_width as usize;
    let out_h = geometry.output_height as usize;
    let valid_w = geometry.scaled_width as f32;
    let valid_h = geometry.scaled_height as f32;
    let strong = score_threshold.max(0.5);
    let min_segment = (0.5 * line_height * sy).max(3.0) as usize;

    let rect_in_map = |b: &TextBox| -> Option<(usize, usize, usize, usize)> {
        let x0 = b.rect.left().max(0) as f32;
        let y0 = b.rect.top().max(0) as f32;
        let x1 = (b.rect.left() + b.rect.width() as i32).max(0) as f32;
        let y1 = (b.rect.top() + b.rect.height() as i32).max(0) as f32;
        let mx0 = (x0 * sx).clamp(0.0, valid_w - 1.0) as usize;
        let mx1 = (x1 * sx).clamp(1.0, valid_w).min(out_w as f32) as usize;
        let my0 = (y0 * sy).clamp(0.0, valid_h - 1.0) as usize;
        let my1 = (y1 * sy).clamp(1.0, valid_h).min(out_h as f32) as usize;
        (mx1 > mx0 + 2 && my1 > my0 + 4).then_some((mx0, mx1, my0, my1))
    };

    let mut candidates: Vec<usize> = Vec::new();
    for (i, b) in boxes.iter().enumerate() {
        if let Some((w, h)) = axis_aligned_dims(b) {
            if h >= 2.0 * line_height && w >= 1.5 * line_height && rect_in_map(b).is_some() {
                candidates.push(i);
            }
        }
    }
    if candidates.is_empty() {
        return boxes;
    }

    // Cluster columns that share a vertical span (same table).
    let mut clusters: Vec<Vec<usize>> = Vec::new();
    for &i in &candidates {
        let (_, _, iy0, iy1) = rect_in_map(&boxes[i]).unwrap();
        let mut joined = false;
        for cluster in clusters.iter_mut() {
            let any_overlap = cluster.iter().any(|&j| {
                let (_, _, my0, my1) = rect_in_map(&boxes[j]).unwrap();
                let overlap = my1.min(iy1).saturating_sub(my0.max(iy0));
                overlap * 2 >= (my1 - my0).min(iy1 - iy0)
            });
            if any_overlap {
                cluster.push(i);
                joined = true;
                break;
            }
        }
        if !joined {
            clusters.push(vec![i]);
        }
    }

    struct Column {
        idx: usize,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    }

    let mut replacements: Vec<Option<Vec<TextBox>>> = (0..boxes.len()).map(|_| None).collect();
    let mut cluster_output: Vec<Option<Vec<TextBox>>> = (0..boxes.len()).map(|_| None).collect();
    let mut drop = vec![false; boxes.len()];

    for cluster in &clusters {
        // A column is the tall box plus the cell fragments above/below it
        // within the same x band (typically the header and the last rows,
        // which the DB mask split off). Extend the span to cover them so the
        // split emits the whole column, and drop the fragments.
        let mut columns: Vec<Column> = Vec::new();
        let mut taken = vec![false; boxes.len()];
        for &i in cluster {
            let r = boxes[i].rect;
            let mut col = Column {
                idx: i,
                x0: r.left() as f32,
                y0: r.top() as f32,
                x1: (r.left() + r.width() as i32) as f32,
                y1: (r.top() + r.height() as i32) as f32,
            };
            let own_area = (col.x1 - col.x0) * (col.y1 - col.y0);
            loop {
                let mut changed = false;
                for j in 0..boxes.len() {
                    if j == i || taken[j] || candidates.contains(&j) {
                        continue;
                    }
                    let rj = boxes[j].rect;
                    if (rj.width() * rj.height()) as f32 > 0.7 * own_area {
                        continue;
                    }
                    let cx = rj.left() as f32 + rj.width() as f32 * 0.5;
                    if cx < col.x0 || cx > col.x1 {
                        continue;
                    }
                    let (jy0, jy1) = (
                        rj.top() as f32,
                        (rj.top() + rj.height() as i32) as f32,
                    );
                    if jy1 < col.y0 - 0.6 * line_height || jy0 > col.y1 + 0.6 * line_height {
                        continue;
                    }
                    col.x0 = col.x0.min(rj.left() as f32);
                    col.x1 = col.x1.max((rj.left() + rj.width() as i32) as f32);
                    col.y0 = col.y0.min(jy0);
                    col.y1 = col.y1.max(jy1);
                    taken[j] = true;
                    changed = true;
                }
                if !changed {
                    break;
                }
            }
            columns.push(col);
        }
        if columns.is_empty() {
            continue;
        }

        let map_span = |c: &Column| -> Option<(usize, usize, usize, usize)> {
            let mx0 = (c.x0 * sx).clamp(0.0, valid_w - 1.0) as usize;
            let mx1 = (c.x1 * sx).clamp(1.0, valid_w).min(out_w as f32) as usize;
            let my0 = (c.y0 * sy).clamp(0.0, valid_h - 1.0) as usize;
            let my1 = (c.y1 * sy).clamp(1.0, valid_h).min(out_h as f32) as usize;
            (mx1 > mx0 + 2 && my1 > my0 + 4).then_some((mx0, mx1, my0, my1))
        };
        let spans: Vec<Option<(usize, usize, usize, usize)>> =
            columns.iter().map(map_span).collect();
        let valid_spans: Vec<&(usize, usize, usize, usize)> = spans.iter().flatten().collect();
        if valid_spans.is_empty() {
            continue;
        }
        let cy0 = valid_spans.iter().map(|s| s.2).min().unwrap();
        let cy1 = valid_spans.iter().map(|s| s.3).max().unwrap();
        let rows = cy1 - cy0;
        if rows < 2 * min_segment {
            continue;
        }
        let mut ink = vec![0u32; rows];
        for &&(mx0, mx1, my0, my1) in &valid_spans {
            for y in my0..my1 {
                let base = y * out_w;
                ink[y - cy0] += (mx0..mx1).filter(|&x| pred[base + x] > strong).count() as u32;
            }
        }
        let row_cuts = find_row_cuts(&ink, min_segment);
        if row_cuts.is_empty() {
            continue;
        }
        let cuts: Vec<usize> = row_cuts.iter().map(|&cut| cy0 + cut).collect();

        let mut split_columns: Vec<(f32, usize, Vec<TextBox>)> = Vec::new();
        for (column, span) in columns.iter().zip(spans.iter()) {
            let Some(&(mx0, mx1, my0, my1)) = span.as_ref() else {
                continue;
            };
            let mut bounds: Vec<usize> = vec![my0];
            for &cut in &cuts {
                if cut >= my0 + min_segment && cut + min_segment <= my1 {
                    bounds.push(cut);
                }
            }
            bounds.push(my1);
            if bounds.len() < 3 {
                continue;
            }
            let mut segments: Vec<(usize, usize)> = Vec::new();
            let mut previous = bounds[0];
            for &bound in bounds.iter().skip(1) {
                if bound.saturating_sub(previous) >= min_segment {
                    segments.push((previous, bound));
                    previous = bound;
                }
            }
            if my1.saturating_sub(previous) >= min_segment {
                segments.push((previous, my1));
            } else if let Some(last) = segments.last_mut() {
                last.1 = my1;
            }
            if segments.len() < 2 {
                continue;
            }
            let mut split = Vec::with_capacity(segments.len());
            for (top, bottom) in segments {
                let seg_y0 = (top as f32 * inv_sy).clamp(0.0, valid_h);
                let seg_y1 = (bottom as f32 * inv_sy).clamp(0.0, valid_h);
                let seg_x0 = mx0 as f32 * inv_sx;
                let seg_x1 = mx1 as f32 * inv_sx;
                if seg_y1 - seg_y0 < 2.0 || seg_x1 - seg_x0 < 2.0 {
                    continue;
                }
                let points = [
                    Point::new(seg_x0, seg_y0),
                    Point::new(seg_x1, seg_y0),
                    Point::new(seg_x1, seg_y1),
                    Point::new(seg_x0, seg_y1),
                ];
                let rect = Rect::at(seg_x0.round() as i32, seg_y0.round() as i32).of_size(
                    (seg_x1 - seg_x0).round().max(1.0) as u32,
                    (seg_y1 - seg_y0).round().max(1.0) as u32,
                );
                split.push(TextBox::with_points(rect, boxes[column.idx].score, points));
            }
            if split.len() >= 2 {
                split_columns.push((column.x0, column.idx, split));
            }
        }
        if split_columns.is_empty() {
            continue;
        }
        // Emit the table's columns left to right, as one block at the first
        // column's reading-order slot (pdftotext reads a table column-wise).
        split_columns.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let anchor = split_columns.iter().map(|c| c.1).min().unwrap();
        let mut block = Vec::new();
        for (_, idx, split) in split_columns {
            block.extend(split);
            replacements[idx] = Some(Vec::new());
            if idx != anchor {
                drop[idx] = true;
            }
        }
        cluster_output[anchor] = Some(block);
        for (j, is_taken) in taken.iter().enumerate() {
            if *is_taken {
                drop[j] = true;
            }
        }
    }

    let mut out = Vec::with_capacity(boxes.len());
    for (i, b) in boxes.iter().enumerate() {
        if drop[i] {
            continue;
        }
        if let Some(block) = cluster_output[i].take() {
            out.extend(block);
        } else if let Some(segments) = replacements[i].take() {
            out.extend(segments);
        } else {
            out.push(b.clone());
        }
    }
    out
}

/// Cut offsets (relative to the profile start) between text rows.
///
/// A row is a gap when its ink is at or below the Otsu threshold of the
/// profile; each gap run is cut at its darkest row. Cuts closer than
/// `min_segment` rows are suppressed so a one-row dip cannot produce a
/// sliver box.
fn find_row_cuts(ink: &[u32], min_segment: usize) -> Vec<usize> {
    let Some(gap_level) = otsu_gap_threshold(ink) else {
        return Vec::new();
    };
    let mut cuts = Vec::new();
    let mut row = 0;
    while row < ink.len() {
        if ink[row] <= gap_level {
            let start = row;
            while row < ink.len() && ink[row] <= gap_level {
                row += 1;
            }
            let cut = (start..row).min_by_key(|&k| ink[k]).unwrap_or(start);
            if cuts
                .last()
                .is_none_or(|&c| cut.saturating_sub(c) >= min_segment)
            {
                cuts.push(cut);
            }
        } else {
            row += 1;
        }
    }
    cuts
}

/// Otsu threshold separating gap rows from text rows in a row-ink profile.
///
/// Returns `None` when the profile is not bimodal enough (text rows must carry
/// at least twice the mean ink of the rows below the threshold). That guard
/// keeps a densely packed column with no real row gaps from being cut through
/// the glyphs.
fn otsu_gap_threshold(ink: &[u32]) -> Option<u32> {
    let max = *ink.iter().max()?;
    if max == 0 {
        return None;
    }
    let mut hist = vec![0u32; max as usize + 1];
    for &v in ink {
        hist[v as usize] += 1;
    }
    let total: u64 = ink.iter().map(|&v| v as u64).sum();
    let n = ink.len() as u64;
    let (mut weight_below, mut sum_below) = (0u64, 0u64);
    let (mut best_var, mut best_thr) = (0f64, 0u32);
    for (level, &count) in hist.iter().enumerate() {
        weight_below += count as u64;
        if weight_below == 0 {
            continue;
        }
        let weight_above = n - weight_below;
        if weight_above == 0 {
            break;
        }
        sum_below += level as u64 * count as u64;
        let mean_below = sum_below as f64 / weight_below as f64;
        let mean_above = (total - sum_below) as f64 / weight_above as f64;
        let var = weight_below as f64 * weight_above as f64
            * (mean_below - mean_above).powi(2);
        if var > best_var {
            best_var = var;
            best_thr = level as u32;
        }
    }
    let (mut below_sum, mut below_n, mut above_sum, mut above_n) = (0u64, 0u64, 0u64, 0u64);
    for &v in ink {
        if v <= best_thr {
            below_sum += v as u64;
            below_n += 1;
        } else {
            above_sum += v as u64;
            above_n += 1;
        }
    }
    if below_n == 0 || above_n == 0 {
        return None;
    }
    let below_mean = below_sum as f64 / below_n as f64;
    let above_mean = above_sum as f64 / above_n as f64;
    if above_mean >= 2.0 * below_mean.max(1.0) {
        Some(best_thr)
    } else {
        None
    }
}

/// Width/height of an (almost) axis-aligned box, from its corner points.
fn axis_aligned_dims(b: &TextBox) -> Option<(f32, f32)> {
    let points = b.points?;
    let w = ((points[1].x - points[0].x) + (points[2].x - points[3].x)) * 0.5;
    let h = ((points[3].y - points[0].y) + (points[2].y - points[1].y)) * 0.5;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let skew = (points[1].y - points[0].y)
        .abs()
        .max((points[2].y - points[3].y).abs())
        .max((points[3].x - points[0].x).abs())
        .max((points[2].x - points[1].x).abs());
    if skew > 0.12 * h.max(w) {
        return None;
    }
    Some((w, h))
}

fn crop_text_region(
    image: &DynamicImage,
    rotated_source: Option<&RgbImage>,
    text_box: &TextBox,
) -> DynamicImage {
    if let (Some(points), Some(source)) = (text_box.points, rotated_source) {
        if let Some(cropped) = crop_rotated_region(source, points) {
            return cropped;
        }
    }

    crop_axis_aligned_region(image, text_box)
}

fn crop_axis_aligned_region(image: &DynamicImage, text_box: &TextBox) -> DynamicImage {
    let (image_width, image_height) = image.dimensions();
    let x = text_box.rect.left().max(0) as u32;
    let y = text_box.rect.top().max(0) as u32;
    let width = text_box
        .rect
        .width()
        .min(image_width.saturating_sub(x))
        .max(1);
    let height = text_box
        .rect
        .height()
        .min(image_height.saturating_sub(y))
        .max(1);

    image.crop_imm(x, y, width, height)
}

fn crop_rotated_region(source: &RgbImage, points: [Point<f32>; 4]) -> Option<DynamicImage> {
    let crop_width = distance(points[0], points[1])
        .max(distance(points[3], points[2]))
        .round()
        .max(1.0) as u32;
    let crop_height = distance(points[0], points[3])
        .max(distance(points[1], points[2]))
        .round()
        .max(1.0) as u32;

    if crop_width <= 1 || crop_height <= 1 {
        return None;
    }

    let source_points = points.map(|point| (point.x, point.y));
    let target_points = [
        (0.0, 0.0),
        (crop_width.saturating_sub(1) as f32, 0.0),
        (
            crop_width.saturating_sub(1) as f32,
            crop_height.saturating_sub(1) as f32,
        ),
        (0.0, crop_height.saturating_sub(1) as f32),
    ];

    let projection = Projection::from_control_points(source_points, target_points)?;
    let mut output = RgbImage::new(crop_width, crop_height);
    warp_into(
        source,
        &projection,
        Interpolation::Bilinear,
        Rgb([255, 255, 255]),
        &mut output,
    );

    Some(DynamicImage::ImageRgb8(output))
}

fn distance(a: Point<f32>, b: Point<f32>) -> f32 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    (dx * dx + dy * dy).sqrt()
}

/// Low-level detection API
impl DetModel {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_det_options_default() {
        let opts = DetOptions::default();
        assert_eq!(opts.max_side_len, 960);
        assert_eq!(opts.box_threshold, 0.5);
        assert_eq!(opts.unclip_ratio, 1.5);
        assert_eq!(opts.score_threshold, 0.3);
        assert_eq!(opts.min_area, 16);
        assert_eq!(opts.box_border, 5);
        assert!(!opts.merge_boxes);
        assert_eq!(opts.merge_threshold, 10);
        assert_eq!(opts.precision_mode, DetPrecisionMode::Fast);
        assert_eq!(opts.nms_threshold, 0.3);
    }

    #[test]
    fn test_det_options_fast() {
        let opts = DetOptions::fast();
        assert_eq!(opts.max_side_len, 960);
        assert_eq!(opts.precision_mode, DetPrecisionMode::Fast);
    }

    #[test]
    fn test_det_options_builder() {
        let opts = DetOptions::new()
            .with_max_side_len(1280)
            .with_box_threshold(0.6)
            .with_score_threshold(0.4)
            .with_min_area(32)
            .with_box_border(10)
            .with_merge_boxes(true)
            .with_merge_threshold(20)
            .with_precision_mode(DetPrecisionMode::Fast)
            .with_multi_scales(vec![0.5, 1.0, 1.5])
            .with_block_size(800);

        assert_eq!(opts.max_side_len, 1280);
        assert_eq!(opts.box_threshold, 0.6);
        assert_eq!(opts.score_threshold, 0.4);
        assert_eq!(opts.min_area, 32);
        assert_eq!(opts.box_border, 10);
        assert!(opts.merge_boxes);
        assert_eq!(opts.merge_threshold, 20);
        assert_eq!(opts.precision_mode, DetPrecisionMode::Fast);
        assert_eq!(opts.multi_scales, vec![0.5, 1.0, 1.5]);
        assert_eq!(opts.block_size, 800);
    }

    #[test]
    fn test_det_precision_mode_default() {
        let mode = DetPrecisionMode::default();
        assert_eq!(mode, DetPrecisionMode::Fast);
    }

    #[test]
    fn test_det_precision_mode_equality() {
        assert_eq!(DetPrecisionMode::Fast, DetPrecisionMode::Fast);
    }

    #[test]
    fn test_det_options_chaining() {
        // Test that chaining calls do not lose previous settings
        let opts = DetOptions::new()
            .with_max_side_len(1000)
            .with_box_threshold(0.7);

        assert_eq!(opts.max_side_len, 1000);
        assert_eq!(opts.box_threshold, 0.7);
        // Other values should be default values
        assert_eq!(opts.score_threshold, 0.3);
    }

    #[test]
    fn test_det_options_presets_are_valid() {
        // Ensure preset parameter values are within valid ranges
        let fast = DetOptions::fast();
        assert!(fast.box_threshold >= 0.0 && fast.box_threshold <= 1.0);
        assert!(fast.score_threshold >= 0.0 && fast.score_threshold <= 1.0);
        assert!(fast.nms_threshold >= 0.0 && fast.nms_threshold <= 1.0);
    }

    #[test]
    fn test_vertical_padding_only_for_extreme_aspect_ratio() {
        let normal = DynamicImage::ImageRgb8(RgbImage::new(800, 1200));
        assert!(pad_vertical(&normal).0.is_none());

        // 1000x20: h <= 30 triggers padding to 2*max(1000/8, 30) = 250.
        let strip = DynamicImage::ImageRgb8(RgbImage::new(1000, 20));
        let (padded, pad_top) = pad_vertical(&strip);
        let padded = padded.expect("short strip must be padded");
        assert_eq!(pad_top, 115);
        assert_eq!(padded.dimensions(), (1000, 250));

        // 5000x200: w/h = 25 > 8, want = 2*(5000/8) = 1250.
        let wide = DynamicImage::ImageRgb8(RgbImage::new(5000, 200));
        let (padded, pad_top) = pad_vertical(&wide);
        assert_eq!(padded.expect("wide strip must be padded").dimensions(), (5000, 1250));
        assert_eq!(pad_top, 525);

        // A 1000x130 image is under the ratio limit and above min height.
        let barely = DynamicImage::ImageRgb8(RgbImage::new(1000, 130));
        assert!(pad_vertical(&barely).0.is_none());
    }

    #[test]
    fn test_find_row_cuts_splits_stacked_lines() {
        // Nine text bands (a header plus eight table rows) separated by two
        // blank rows each, as a downscaled DB map shows them.
        let mut ink = Vec::new();
        for _ in 0..9 {
            ink.extend([18u32; 10]);
            ink.extend([0u32; 2]);
        }
        let cuts = find_row_cuts(&ink, 3);
        assert_eq!(cuts.len(), 9);
        assert_eq!(cuts[0], 10);
        assert_eq!(cuts[1], 22);
    }

    #[test]
    fn test_find_row_cuts_keeps_single_vertical_line() {
        // A rotated single text line: one dense band, no interior blank rows.
        let ink = vec![20u32; 60];
        assert!(find_row_cuts(&ink, 3).is_empty());
    }

    #[test]
    fn test_find_row_cuts_rejects_unimodal_profile() {
        // Tall glyphs that almost touch: only shallow valleys, no row gap.
        let ink: Vec<u32> = (0..60).map(|i| if i % 2 == 0 { 20 } else { 17 }).collect();
        assert!(find_row_cuts(&ink, 3).is_empty());
    }

    #[test]
    fn test_axis_aligned_dims_rejects_rotated_box() {
        let rect = Rect::at(0, 0).of_size(40, 120);
        let axis = TextBox::with_points(
            rect,
            1.0,
            [
                Point::new(10.0, 10.0),
                Point::new(50.0, 10.0),
                Point::new(50.0, 130.0),
                Point::new(10.0, 130.0),
            ],
        );
        assert_eq!(axis_aligned_dims(&axis), Some((40.0, 120.0)));
        let rotated = TextBox::with_points(
            rect,
            1.0,
            [
                Point::new(10.0, 10.0),
                Point::new(50.0, 30.0),
                Point::new(30.0, 150.0),
                Point::new(-10.0, 130.0),
            ],
        );
        assert!(axis_aligned_dims(&rotated).is_none());
    }

    #[test]
    fn test_merge_same_line_joins_fragments() {
        let a = horizontal_box(0, 100, 100, 20);
        let b = horizontal_box(105, 100, 100, 20);
        let merged = crate::postprocess::merge_same_line_boxes(vec![a, b], 0.5);
        assert_eq!(merged.len(), 1);
        assert!(merged[0].rect.width() >= 205);
    }

    #[test]
    fn test_merge_same_line_keeps_distant_boxes() {
        let a = horizontal_box(0, 100, 100, 20);
        let b = horizontal_box(140, 100, 100, 20);
        let merged = crate::postprocess::merge_same_line_boxes(vec![a, b], 0.5);
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn test_merge_same_line_ignores_vertical_boxes() {
        // Two stacked vertical text lines must not be merged laterally.
        let a = vertical_box(0, 0, 20, 100);
        let b = vertical_box(30, 0, 20, 100);
        let merged = crate::postprocess::merge_same_line_boxes(vec![a, b], 0.5);
        assert_eq!(merged.len(), 2);
    }

    fn horizontal_box(x: i32, y: i32, w: i32, h: i32) -> TextBox {
        let rect = Rect::at(x, y).of_size(w as u32, h as u32);
        TextBox::with_points(
            rect,
            0.9,
            [
                Point::new(x as f32, y as f32),
                Point::new((x + w) as f32, y as f32),
                Point::new((x + w) as f32, (y + h) as f32),
                Point::new(x as f32, (y + h) as f32),
            ],
        )
    }

    fn vertical_box(x: i32, y: i32, w: i32, h: i32) -> TextBox {
        horizontal_box(x, y, w, h)
    }

    #[test]
    fn test_remap_text_box_removes_padding_and_scale() {
        let rect = imageproc::rect::Rect::at(10, 120).of_size(100, 20);
        let text_box = TextBox::with_points(
            rect,
            0.9,
            [
                Point::new(10.0, 120.0),
                Point::new(110.0, 120.0),
                Point::new(110.0, 140.0),
                Point::new(10.0, 140.0),
            ],
        );
        let mapped = remap_text_box(text_box, 1.0, 1.0, 100, 500, 300);
        let points = mapped.points.unwrap();
        assert_eq!(points[0], Point::new(10.0, 20.0));
        assert_eq!(points[2], Point::new(110.0, 40.0));
        assert_eq!(mapped.rect.top(), 20);
        assert_eq!(mapped.rect.height(), 20);
    }
}
