//! `--serve` protocol v2: capability handshake and raw-pixel page framing.
//!
//! Version 1 of the protocol is one JSON request line and one JSON response
//! line, both carrying file paths (`input`/`output`). Version 2 keeps those
//! requests untouched and adds two things on the same NDJSON stream:
//!
//! * `hello` — a capability handshake (`protocol`, `capabilities`,
//!   `max_inflight`, `threads`);
//! * `ocr_page` — a request line followed by exactly `width * height * 3`
//!   raw RGB bytes, with the response carrying the recognized text inline and,
//!   when the request sets `"timings": true`, a `timings_ms` stage breakdown.
//!
//! This module only owns the wire types and the arithmetic/validation that can
//! be tested without spawning a process. The serve loop lives in
//! `src/bin/serve.rs`; the full protocol is documented in
//! `docs/SERVE_PROTOCOL_V2.md`.

use std::path::PathBuf;

use serde::Deserialize;

use crate::ocr::Tier;

/// Protocol version returned by `hello` and expected by v2 clients.
pub const PROTOCOL_VERSION: u32 = 2;

/// Largest single raw frame accepted, in bytes (128 MiB).
///
/// This is a per-frame ceiling, not the total in-flight budget: a 6000x8000
/// RGB page is 144 MB, already above it, and a 4000x6000 page is 72 MB.
pub const MAX_FRAME_BYTES: u64 = 128 * 1024 * 1024;

/// Largest frame the server will discard to resynchronize the stream.
///
/// A frame above [`MAX_FRAME_BYTES`] but at or below this ceiling is reported
/// as an error and skipped, so the next request still parses. Past it the
/// stream cannot be trusted to resynchronize in bounded time and the server
/// stops instead.
pub const RESYNC_LIMIT_BYTES: u64 = 1024 * 1024 * 1024;

/// Capability names advertised by `hello`.
pub const CAPABILITIES: &[&str] = &["raw_rgb", "concurrent", "ocr_page", "markdown", "timings"];

/// Accepted `pixfmt` spellings, all meaning packed row-major RGB, no padding.
pub const PIXFMTS: &[&str] = &["rgb8", "rgb24"];

/// How an `ocr_page` response should render the recognized lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// Plain text: one recognized line per output line.
    Text,
    /// Markdown laid out by [`crate::ocr::text_layout`].
    Markdown,
}

/// One `ocr_page` request line, before the frame bytes are read.
#[derive(Debug, Clone, Deserialize)]
pub struct PageRequest {
    /// Correlation id echoed in the response; responses may arrive out of order.
    #[serde(default)]
    pub id: Option<String>,
    /// Frame width in pixels; must be non-zero.
    pub width: u32,
    /// Frame height in pixels; must be non-zero.
    pub height: u32,
    /// Pixel format; `rgb8`/`rgb24` (case-insensitive), default `rgb8`.
    #[serde(default)]
    pub pixfmt: Option<String>,
    /// Row stride in bytes; must equal `width * 3` when present.
    #[serde(default)]
    pub stride: Option<u64>,
    /// Model tier; default `tiny`.
    #[serde(default)]
    pub tier: Option<String>,
    /// Advisory per-request thread count; the server may lower it.
    #[serde(default)]
    pub threads: Option<usize>,
    /// `text` (default) or `md`.
    #[serde(default)]
    pub want: Option<String>,
    /// Optional file path; when set the response carries `out` instead of `text`.
    #[serde(default)]
    pub output: Option<String>,
    /// Drop recognized lines below this CTC confidence (default 0.0).
    #[serde(default)]
    pub min_confidence: Option<f32>,
    /// Include a per-stage `timings_ms` object in the response.
    #[serde(default)]
    pub timings: Option<bool>,
}

/// A validated `ocr_page` request, ready to run.
#[derive(Debug, Clone)]
pub struct PageParams {
    /// Resolved tier.
    pub tier: Tier,
    /// Resolved response rendering.
    pub want: Want,
    /// Optional output file.
    pub output: Option<PathBuf>,
    /// Confidence floor applied after recognition.
    pub min_confidence: f32,
    /// Record and return `timings_ms` for this page.
    pub timings: bool,
}

impl PageRequest {
    /// Bytes that follow this request line (`width * height * 3`).
    ///
    /// `None` when a dimension is zero or the product overflows.
    pub fn frame_bytes(&self) -> Option<u64> {
        frame_bytes(self.width, self.height)
    }

    /// Validates the fields that do not depend on the frame payload.
    ///
    /// The caller reads (or discards) the declared frame **before** reporting
    /// these errors, so an invalid `pixfmt`/`tier`/`want` still leaves the
    /// stream positioned on the next NDJSON line.
    pub fn params(&self) -> Result<PageParams, String> {
        if self.width == 0 || self.height == 0 {
            return Err(format!(
                "invalid frame size {}x{} (both dimensions must be non-zero)",
                self.width, self.height
            ));
        }
        if let Some(pixfmt) = &self.pixfmt {
            let normalized = pixfmt.trim().to_ascii_lowercase();
            if !PIXFMTS.contains(&normalized.as_str()) {
                return Err(format!("unsupported pixfmt `{pixfmt}` (expected rgb8 or rgb24)"));
            }
        }
        let row = u64::from(self.width) * 3;
        if let Some(stride) = self.stride
            && stride != row
        {
            return Err(format!(
                "stride {stride} does not match width {} * 3 = {row}; padded frames are not supported",
                self.width
            ));
        }
        let tier = match self.tier.as_deref() {
            None => Tier::Tiny,
            Some(value) => Tier::parse(value)
                .ok_or_else(|| format!("unknown tier `{value}` (tiny|small|medium)"))?,
        };
        let want = match self.want.as_deref() {
            None | Some("text") => Want::Text,
            Some("md") | Some("markdown") => Want::Markdown,
            Some(value) => {
                return Err(format!("unknown want `{value}` (text|md)"));
            }
        };
        let min_confidence = self.min_confidence.unwrap_or(0.0);
        if !min_confidence.is_finite() || !(0.0..=1.0).contains(&min_confidence) {
            return Err(format!("min_confidence {min_confidence} is outside 0.0..=1.0"));
        }
        let output = self
            .output
            .as_ref()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        Ok(PageParams {
            tier,
            want,
            output,
            min_confidence,
            timings: self.timings.unwrap_or(false),
        })
    }
}

/// Bytes in a `width * height * 3` frame, or `None` on zero/overflow.
pub fn frame_bytes(width: u32, height: u32) -> Option<u64> {
    if width == 0 || height == 0 {
        return None;
    }
    u64::from(width).checked_mul(u64::from(height))?.checked_mul(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(width: u32, height: u32) -> PageRequest {
        serde_json::from_value(serde_json::json!({
            "id": "p1",
            "op": "ocr_page",
            "width": width,
            "height": height,
        }))
        .unwrap()
    }

    #[test]
    fn frame_bytes_is_width_times_height_times_three() {
        assert_eq!(frame_bytes(1, 1), Some(3));
        assert_eq!(frame_bytes(1654, 2339), Some(1654 * 2339 * 3));
        assert_eq!(frame_bytes(0, 10), None);
        assert_eq!(frame_bytes(10, 0), None);
    }

    #[test]
    fn frame_bytes_overflow_is_rejected() {
        assert_eq!(frame_bytes(u32::MAX, u32::MAX), None);
    }

    #[test]
    fn defaults_are_tiny_text() {
        let params = request(4, 4).params().unwrap();
        assert_eq!(params.tier, Tier::Tiny);
        assert_eq!(params.want, Want::Text);
        assert_eq!(params.min_confidence, 0.0);
        assert!(params.output.is_none());
        assert!(!params.timings);
    }

    #[test]
    fn timings_are_opt_in_per_request() {
        let mut req = request(4, 4);
        req.timings = Some(true);
        assert!(req.params().unwrap().timings);
        req.timings = Some(false);
        assert!(!req.params().unwrap().timings);
        req.timings = None;
        assert!(!req.params().unwrap().timings);
    }

    #[test]
    fn rgb8_and_rgb24_are_aliases() {
        let mut req = request(4, 4);
        req.pixfmt = Some("RGB8".to_string());
        assert!(req.params().is_ok());
        req.pixfmt = Some("rgb24".to_string());
        assert!(req.params().is_ok());
        req.pixfmt = Some("bgr8".to_string());
        assert!(req.params().unwrap_err().contains("unsupported pixfmt"));
    }

    #[test]
    fn padded_stride_is_rejected() {
        let mut req = request(4, 4);
        req.stride = Some(16);
        assert!(req.params().unwrap_err().contains("stride"));
        req.stride = Some(12);
        assert!(req.params().is_ok());
    }

    #[test]
    fn unknown_tier_and_want_are_rejected() {
        let mut req = request(4, 4);
        req.tier = Some("huge".to_string());
        assert!(req.params().unwrap_err().contains("unknown tier"));
        req.tier = None;
        req.want = Some("html".to_string());
        assert!(req.params().unwrap_err().contains("unknown want"));
    }

    #[test]
    fn min_confidence_must_be_a_fraction() {
        let mut req = request(4, 4);
        req.min_confidence = Some(1.5);
        assert!(req.params().is_err());
        req.min_confidence = Some(f32::NAN);
        assert!(req.params().is_err());
        req.min_confidence = Some(0.5);
        assert_eq!(req.params().unwrap().min_confidence, 0.5);
    }

    #[test]
    fn output_is_trimmed_and_empty_means_inline() {
        let mut req = request(4, 4);
        req.output = Some("   ".to_string());
        assert!(req.params().unwrap().output.is_none());
        req.output = Some(" /tmp/x.md ".to_string());
        assert_eq!(req.params().unwrap().output.unwrap(), PathBuf::from("/tmp/x.md"));
    }
}
