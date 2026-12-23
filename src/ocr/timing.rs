//! Optional per-page OCR stage timings.
//!
//! The numbers are purely observational: they wrap the existing engine calls
//! and never feed back into recognition, thresholds or layout. qppocr reports
//! its internal stage split; a backend that does not expose one (MNN today,
//! whose bridge returns only lines) reports the whole call as `ocr` and leaves
//! `preprocess`/`det`/`rec` as `null`.

use serde::Serialize;

/// Stage breakdown for one OCR call, in milliseconds.
///
/// `preprocess` covers decode/crop/scale/normalisation, `det` text detection
/// (inference plus box post-processing), `rec` orientation classification plus
/// recognition, and `post` the caller's own filtering/layout work. `ocr` is
/// the wall time of the whole engine call and `total` adds `post` on top.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct StageTimings {
    /// Decode, crop, resize and normalisation.
    #[serde(rename = "preprocess")]
    pub preprocess_ms: Option<f64>,
    /// Text detection.
    #[serde(rename = "det")]
    pub det_ms: Option<f64>,
    /// Orientation classification and text recognition.
    #[serde(rename = "rec")]
    pub rec_ms: Option<f64>,
    /// Caller-side filtering and layout, filled in after recognition.
    #[serde(rename = "post")]
    pub post_ms: f64,
    /// Wall time of the whole engine call.
    #[serde(rename = "ocr")]
    pub ocr_ms: f64,
    /// `ocr_ms + post_ms`.
    #[serde(rename = "total")]
    pub total_ms: f64,
}

impl StageTimings {
    /// Maps qppocr's counters onto the four public stages.
    ///
    /// qppocr's `total_ms` covers only the in-engine pipeline, so any wall
    /// time beyond it (image decoding in `run_image_bytes`) is attributed to
    /// preprocessing.
    pub fn from_qppocr(timings: &qppocr::Timings, ocr_ms: f64) -> Self {
        let decode_ms = (ocr_ms - timings.total_ms).max(0.0);
        let preprocess = timings.det_pre_ms + timings.crop_ms + timings.rec_pre_ms + decode_ms;
        let det = timings.det_infer_ms + timings.det_post_ms;
        let rec = timings.cls_ms + timings.rec_infer_ms + timings.rec_post_ms;
        Self {
            preprocess_ms: Some(round(preprocess)),
            det_ms: Some(round(det)),
            rec_ms: Some(round(rec)),
            post_ms: 0.0,
            ocr_ms: round(ocr_ms),
            total_ms: round(ocr_ms),
        }
    }

    /// Breakdown for a backend that only reports its whole-call wall time.
    pub fn from_engine_wall(ocr_ms: f64) -> Self {
        Self {
            preprocess_ms: None,
            det_ms: None,
            rec_ms: None,
            post_ms: 0.0,
            ocr_ms: round(ocr_ms),
            total_ms: round(ocr_ms),
        }
    }

    /// Breakdown for the MNN bridge, whose stage split is optional so that an
    /// older `libanydoc_mnn.so` without timings keeps working.
    pub fn from_mnn(
        preprocess_ms: Option<f64>,
        det_ms: Option<f64>,
        rec_ms: Option<f64>,
        ocr_ms: f64,
    ) -> Self {
        Self {
            preprocess_ms: preprocess_ms.map(round),
            det_ms: det_ms.map(round),
            rec_ms: rec_ms.map(round),
            post_ms: 0.0,
            ocr_ms: round(ocr_ms),
            total_ms: round(ocr_ms),
        }
    }

    /// Records caller-side `post` work and recomputes the total.
    pub fn with_post(mut self, post_ms: f64) -> Self {
        self.post_ms = round(post_ms.max(0.0));
        self.total_ms = round(self.ocr_ms + self.post_ms);
        self
    }

    /// Adds the two engine calls of an orientation retry into one entry.
    ///
    /// The upright path recognizes once in the source orientation and then
    /// again after turning the pixels; reporting only the second call would
    /// hide the first from `ocr`, so the stages and wall time are summed.
    pub fn merged(first: Self, second: Self) -> Self {
        fn add(a: Option<f64>, b: Option<f64>) -> Option<f64> {
            match (a, b) {
                (Some(a), Some(b)) => Some(round(a + b)),
                (Some(a), None) => Some(a),
                (None, b) => b,
            }
        }
        let ocr_ms = round(first.ocr_ms + second.ocr_ms);
        Self {
            preprocess_ms: add(first.preprocess_ms, second.preprocess_ms),
            det_ms: add(first.det_ms, second.det_ms),
            rec_ms: add(first.rec_ms, second.rec_ms),
            post_ms: 0.0,
            ocr_ms,
            total_ms: ocr_ms,
        }
    }

    /// One-line summary for `--timing` logs.
    pub fn describe(&self) -> String {
        format!(
            "preprocess={} det={} rec={} post={} ocr={} total={}",
            stage(self.preprocess_ms),
            stage(self.det_ms),
            stage(self.rec_ms),
            stage(Some(self.post_ms)),
            stage(Some(self.ocr_ms)),
            stage(Some(self.total_ms)),
        )
    }
}

/// Milliseconds as wall time, rounded to microsecond precision.
pub fn millis(duration: std::time::Duration) -> f64 {
    round(duration.as_secs_f64() * 1000.0)
}

fn round(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn stage(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.2}ms"),
        None => "n/a".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_timings_add_both_orientation_passes() {
        let first = StageTimings {
            preprocess_ms: Some(10.0),
            det_ms: Some(20.0),
            rec_ms: Some(30.0),
            post_ms: 0.0,
            ocr_ms: 60.0,
            total_ms: 60.0,
        };
        let second = StageTimings { ocr_ms: 70.0, det_ms: Some(25.0), ..first };
        let merged = StageTimings::merged(first, second);
        assert_eq!(merged.preprocess_ms, Some(20.0));
        assert_eq!(merged.det_ms, Some(45.0));
        assert_eq!(merged.rec_ms, Some(60.0));
        assert_eq!(merged.ocr_ms, 130.0);
        assert_eq!(merged.total_ms, 130.0);
    }

    fn qppocr_timings() -> qppocr::Timings {
        qppocr::Timings {
            det_pre_ms: 1.0,
            det_infer_ms: 10.0,
            det_post_ms: 2.0,
            crop_ms: 3.0,
            cls_ms: 4.0,
            rec_pre_ms: 5.0,
            rec_infer_ms: 100.0,
            rec_post_ms: 6.0,
            total_ms: 131.0,
        }
    }

    #[test]
    fn qppocr_stages_add_up_with_decode_in_preprocess() {
        // 140ms wall vs 131ms in-engine: the 9ms difference is decode.
        let timings = StageTimings::from_qppocr(&qppocr_timings(), 140.0);
        assert_eq!(timings.preprocess_ms, Some(18.0)); // 1 + 3 + 5 + 9
        assert_eq!(timings.det_ms, Some(12.0)); // 10 + 2
        assert_eq!(timings.rec_ms, Some(110.0)); // 4 + 100 + 6
        assert_eq!(timings.ocr_ms, 140.0);
        assert_eq!(timings.total_ms, 140.0);
    }

    #[test]
    fn post_work_extends_the_total() {
        let timings = StageTimings::from_qppocr(&qppocr_timings(), 131.0).with_post(2.5);
        assert_eq!(timings.post_ms, 2.5);
        assert_eq!(timings.total_ms, 133.5);
        assert_eq!(timings.preprocess_ms, Some(9.0));
    }

    #[test]
    fn mnn_stages_are_preserved_and_ocr_is_the_wall_time() {
        let timings = StageTimings::from_mnn(Some(12.3456), Some(78.9), Some(201.0), 300.4567);
        assert_eq!(timings.preprocess_ms, Some(12.346));
        assert_eq!(timings.det_ms, Some(78.9));
        assert_eq!(timings.rec_ms, Some(201.0));
        assert_eq!(timings.post_ms, 0.0);
        assert_eq!(timings.ocr_ms, 300.457);
        assert_eq!(timings.total_ms, 300.457);
    }

    #[test]
    fn mnn_without_stages_keeps_the_wall_time_only() {
        let timings = StageTimings::from_mnn(None, None, None, 42.0);
        assert_eq!(timings.preprocess_ms, None);
        assert_eq!(timings.det_ms, None);
        assert_eq!(timings.rec_ms, None);
        assert_eq!(timings.ocr_ms, 42.0);
    }

    #[test]
    fn wall_only_backend_leaves_internal_stages_unknown() {
        let timings = StageTimings::from_engine_wall(88.5).with_post(1.5);
        assert_eq!(timings.preprocess_ms, None);
        assert_eq!(timings.det_ms, None);
        assert_eq!(timings.rec_ms, None);
        assert_eq!(timings.ocr_ms, 88.5);
        assert_eq!(timings.total_ms, 90.0);
        assert_eq!(
            timings.describe(),
            "preprocess=n/a det=n/a rec=n/a post=1.50ms ocr=88.50ms total=90.00ms"
        );

        let json = serde_json::to_value(timings).unwrap();
        assert_eq!(json["preprocess"], serde_json::Value::Null);
        assert_eq!(json["det"], serde_json::Value::Null);
        assert_eq!(json["rec"], serde_json::Value::Null);
        assert_eq!(json["post"], 1.5);
        assert_eq!(json["total"], 90.0);
    }

    #[test]
    fn description_names_every_stage() {
        let text = StageTimings::from_qppocr(&qppocr_timings(), 140.0).describe();
        assert_eq!(
            text,
            "preprocess=18.00ms det=12.00ms rec=110.00ms post=0.00ms ocr=140.00ms total=140.00ms"
        );
    }
}
