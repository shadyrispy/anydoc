//! C ABI bridge between anydoc and [`ocr_rs`].
//!
//! anydoc `dlopen`s this cdylib so that a missing `libMNN.so` degrades to the
//! qppocr backend instead of preventing the process from starting. The crate
//! contains no OCR logic of its own: it only loads model bytes, calls
//! `ocr_rs::OcrEngine`, and serializes the result.
//!
//! The MNN interpreter is not thread-safe and the known crash is creating it
//! from a file in a worker thread. Models are therefore loaded with
//! `OcrEngine::from_bytes` (buffer path, no `createFromFile`) and every call is
//! serialized behind a mutex.

use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Mutex;

use image::{DynamicImage, RgbImage};
use ocr_rs::{
    Backend, DetOptions, OcrEngine, OcrEngineConfig, OcrResult_, PrecisionMode, RecOptions,
};
use serde::Serialize;

/// Bridge-side engine handle.
struct Handle {
    engine: Mutex<OcrEngine>,
}

// MNN handles are raw pointers owned by `OcrEngine`; the mutex serializes all
// use, and a handle is never accessed from two Ffi calls at once.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

/// One recognized line in the JSON envelope.
#[derive(Serialize)]
struct LineOut {
    text: String,
    confidence: f32,
    /// Top-left, top-right, bottom-right, bottom-left in source pixels.
    quad: [[f32; 2]; 4],
}

/// Stage split for one page, in milliseconds. Fields are additive to the
/// existing envelope: older anydoc versions ignore the key and newer anydoc
/// versions treat its absence as "bridge does not time".
#[derive(Serialize, Clone, Copy)]
struct TimingOut {
    preprocess: f64,
    det: f64,
    rec: f64,
    ocr: f64,
}

impl From<ocr_rs::Timings> for TimingOut {
    fn from(timings: ocr_rs::Timings) -> Self {
        let ms = |value: f64| (value * 1000.0).round() / 1000.0;
        Self {
            preprocess: ms(timings.preprocess_ms),
            det: ms(timings.det_ms),
            rec: ms(timings.rec_ms),
            ocr: ms(timings.ocr_ms),
        }
    }
}

/// Success/failure envelope. Keeping both shapes in one string avoids a second
/// FFI call and an extra allocation protocol.
#[derive(Serialize)]
struct Envelope {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    lines: Vec<LineOut>,
    /// Multi-page response: one line list per requested page. Empty for the
    /// single-page entry points.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pages: Vec<Vec<LineOut>>,
    /// Single-page stage split. Absent on failures and on empty pages.
    #[serde(skip_serializing_if = "Option::is_none")]
    timings: Option<TimingOut>,
    /// Per-page stage split for the streaming entry point, in page order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    page_timings: Vec<TimingOut>,
}

impl Envelope {
    fn failure(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            lines: Vec::new(),
            pages: Vec::new(),
            timings: None,
            page_timings: Vec::new(),
        }
    }
}

/// Creates an engine from three model files.
///
/// # Safety
/// All three pointers must be valid NUL-terminated strings. `error_out` must be
/// null or point to writable storage for one pointer.
#[no_mangle]
pub unsafe extern "C" fn anydoc_mnn_create(
    det: *const c_char,
    rec: *const c_char,
    dict: *const c_char,
    threads: i32,
    parallel_engines: i32,
    error_out: *mut *mut c_char,
) -> *mut std::ffi::c_void {
    let result =
        catch_unwind(AssertUnwindSafe(|| create_engine(det, rec, dict, threads, parallel_engines)));
    match result {
        Ok(Ok(handle)) => Box::into_raw(Box::new(handle)) as *mut std::ffi::c_void,
        Ok(Err(message)) => {
            store_error(error_out, &message);
            std::ptr::null_mut()
        }
        Err(payload) => {
            store_error(error_out, &panic_message(&*payload));
            std::ptr::null_mut()
        }
    }
}

/// Recognizes an encoded image (PNG/JPEG/BMP/...). Returns JSON to free with
/// [`anydoc_mnn_free_string`], or null if allocation failed.
///
/// # Safety
/// `engine` must come from [`anydoc_mnn_create`]; `bytes` must be readable for
/// `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn anydoc_mnn_recognize_encoded(
    engine: *mut std::ffi::c_void,
    bytes: *const u8,
    len: usize,
) -> *mut c_char {
    let Some(handle) = (engine as *const Handle).as_ref() else {
        return into_c_string(Envelope::failure("null MNN engine handle"));
    };
    let slice = std::slice::from_raw_parts(bytes, len);
    into_c_string(run(|| {
        let image =
            image::load_from_memory(slice).map_err(|error| format!("decode image: {error}"))?;
        recognize(&handle.engine, &image)
    }))
}

/// Recognizes raw tightly-packed RGB pixels. Same ownership as
/// [`anydoc_mnn_recognize_encoded`].
///
/// # Safety
/// `engine` must come from [`anydoc_mnn_create`]; `rgb` must hold
/// `width * height * 3` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn anydoc_mnn_recognize_rgb(
    engine: *mut std::ffi::c_void,
    width: u32,
    height: u32,
    rgb: *const u8,
    len: usize,
) -> *mut c_char {
    let Some(handle) = (engine as *const Handle).as_ref() else {
        return into_c_string(Envelope::failure("null MNN engine handle"));
    };
    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(3);
    if len < expected {
        return into_c_string(Envelope::failure(format!(
            "RGB buffer too short: got {len}, need {expected}"
        )));
    }
    let slice = std::slice::from_raw_parts(rgb, expected);
    into_c_string(run(|| {
        let image = RgbImage::from_raw(width, height, slice.to_vec())
            .ok_or_else(|| "invalid RGB dimensions".to_string())?;
        recognize(&handle.engine, &DynamicImage::ImageRgb8(image))
    }))
}

/// Fetches one page as tightly packed RGB.
///
/// Called on the thread that entered
/// [`anydoc_mnn_recognize_pages_stream`], at most once per page index and never
/// concurrently. On success it writes the dimensions and byte length and
/// returns an allocation owned by the embedder; the bridge copies the bytes and
/// then releases the buffer through [`PageReleaseFn`]. On failure it returns a
/// null pointer and writes a UTF-8 message into `error`.
pub type PageFetchFn = unsafe extern "C" fn(
    ctx: *mut std::ffi::c_void,
    index: usize,
    width: *mut u32,
    height: *mut u32,
    len: *mut usize,
    error: *mut c_char,
    error_len: usize,
) -> *mut u8;

/// Releases a page buffer returned by [`PageFetchFn`].
pub type PageReleaseFn =
    unsafe extern "C" fn(ctx: *mut std::ffi::c_void, data: *mut u8, len: usize);

/// Recognizes `page_count` raw RGB pages with a bounded cross-page det/rec
/// window (page N recognizes while page N+1 is fetched and detected).
///
/// Only `window` pages are in flight at once: the bridge calls `fetch` for page
/// N+1 only after a whole page has finished recognition, so the embedder's
/// rendered pixel buffers stay bounded. Pages are returned in request order in
/// `pages`, and each page's output is identical to the single-page call.
///
/// # Safety
/// `engine` must come from [`anydoc_mnn_create`]; `fetch` and `release` must
/// follow the ownership rules documented on their types; `ctx` is passed
/// through untouched.
#[no_mangle]
pub unsafe extern "C" fn anydoc_mnn_recognize_pages_stream(
    engine: *mut std::ffi::c_void,
    page_count: usize,
    window: usize,
    fetch: Option<PageFetchFn>,
    release: Option<PageReleaseFn>,
    ctx: *mut std::ffi::c_void,
) -> *mut c_char {
    let Some(handle) = (engine as *const Handle).as_ref() else {
        return into_c_string(Envelope::failure("null MNN engine handle"));
    };
    let (Some(fetch), Some(release)) = (fetch, release) else {
        return into_c_string(Envelope::failure("null page loader in stream request"));
    };
    if page_count == 0 {
        return into_c_string(Envelope {
            ok: true,
            error: None,
            lines: Vec::new(),
            pages: Vec::new(),
            timings: None,
            page_timings: Vec::new(),
        });
    }
    let mut fetch_page = |index: usize| -> ocr_rs::OcrResult<DynamicImage> {
        let mut width = 0u32;
        let mut height = 0u32;
        let mut len = 0usize;
        let mut error = [0 as c_char; 512];
        let data =
            fetch(ctx, index, &mut width, &mut height, &mut len, error.as_mut_ptr(), error.len());
        if data.is_null() {
            let message = CStr::from_ptr(error.as_ptr()).to_string_lossy().into_owned();
            return Err(ocr_rs::OcrError::InvalidParameter(if message.is_empty() {
                format!("page {index}: loader returned no image")
            } else {
                message
            }));
        }
        let expected = (width as usize).saturating_mul(height as usize).saturating_mul(3);
        let valid = expected > 0 && len >= expected;
        let rgb =
            if valid { Some(std::slice::from_raw_parts(data, expected).to_vec()) } else { None };
        release(ctx, data, len);
        let Some(rgb) = rgb else {
            return Err(ocr_rs::OcrError::InvalidParameter(format!(
                "page {index}: loader returned {len} bytes, need {expected}"
            )));
        };
        RgbImage::from_raw(width, height, rgb).map(DynamicImage::ImageRgb8).ok_or_else(|| {
            ocr_rs::OcrError::InvalidParameter(format!("page {index} has invalid RGB dimensions"))
        })
    };
    into_c_string(run(|| recognize_stream(&handle.engine, page_count, window, &mut fetch_page)))
}

fn recognize_stream(
    engine: &Mutex<OcrEngine>,
    page_count: usize,
    window: usize,
    fetch: &mut dyn FnMut(usize) -> ocr_rs::OcrResult<DynamicImage>,
) -> Result<Envelope, String> {
    let guard = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // MNN prints CPU feature groups to stdout on first use; keep NDJSON clean.
    let _stdout = StdoutToStderr::new();
    let (pages, timings) = guard
        .recognize_pages_streaming_timed(page_count, window, fetch)
        .map_err(|error| format!("MNN stream inference: {error}"))?;
    Ok(Envelope {
        ok: true,
        error: None,
        lines: Vec::new(),
        pages: pages.into_iter().map(|page| page.into_iter().map(line_out).collect()).collect(),
        timings: None,
        page_timings: timings.into_iter().map(TimingOut::from).collect(),
    })
}

/// Destroys an engine created by [`anydoc_mnn_create`].
///
/// # Safety
/// `engine` must be null or a handle that has not been destroyed yet.
#[no_mangle]
pub unsafe extern "C" fn anydoc_mnn_destroy(engine: *mut std::ffi::c_void) {
    if !engine.is_null() {
        drop(Box::from_raw(engine as *mut Handle));
    }
}

/// Frees a string returned by this library.
///
/// # Safety
/// `text` must be null or a pointer returned by this library and not freed yet.
#[no_mangle]
pub unsafe extern "C" fn anydoc_mnn_free_string(text: *mut c_char) {
    if !text.is_null() {
        drop(CString::from_raw(text));
    }
}

fn create_engine(
    det: *const c_char,
    rec: *const c_char,
    dict: *const c_char,
    threads: i32,
    parallel_engines: i32,
) -> Result<Handle, String> {
    let det = read_path(det)?;
    let rec = read_path(rec)?;
    let dict = read_path(dict)?;
    let det_bytes = std::fs::read(&det).map_err(|error| format!("read {det}: {error}"))?;
    let rec_bytes = std::fs::read(&rec).map_err(|error| format!("read {rec}: {error}"))?;
    let dict_bytes = std::fs::read(&dict).map_err(|error| format!("read {dict}: {error}"))?;

    // Tuning knobs for benchmarking on constrained CPUs; defaults are the
    // values validated by the regression run.
    let max_side_len = env_u32("ANYDOC_MNN_MAX_SIDE", 736);
    let box_border = env_u32("ANYDOC_MNN_BOX_BORDER", 0);
    let parallel_engines = parallel_engines.max(0) as usize;
    let batch = env_flag("ANYDOC_MNN_BATCH", true);
    // Row-parallel recognition keeps the serial recognizer's batching, and the
    // engine pads each row to the width its serial batch would have used. That
    // keeps the decoded row identical to a single-engine run; forcing one row
    // per forward here used to change short rows such as a table's `—` cell.
    let enable_batch = batch;
    let enable_parallel = env_flag("ANYDOC_MNN_PARALLEL", false);
    let precision_mode = match std::env::var("ANYDOC_MNN_PRECISION").as_deref() {
        Ok("low") => PrecisionMode::Low,
        Ok("high") => PrecisionMode::High,
        _ => PrecisionMode::Normal,
    };
    let config = OcrEngineConfig {
        backend: Backend::CPU,
        thread_count: threads.max(0),
        precision_mode,
        // Follow qppocr 0.5.0's detector behaviour: 0.2 pixel threshold, 0.5
        // box score (mean DB probability inside the pre-unclip box, as qppocr
        // `box_score_fast`), 1.6 unclip, same-line fragment merge (gap ≤ 0.5
        // line height). `box_border: 0` keeps output quads comparable
        // (qppocr's unclip already expands them). `split_tall_boxes` cuts
        // table columns that came out as one tall box into rows.
        //
        // `max_side_len` stays 736 (long side). qppocr's 736 is a *short-side*
        // floor capped at 960 on the long side; the 960 variant was measured
        // on the 15-page set and lost on clean pages (single-character
        // regressions) and hard-page concatenation, so 736 is kept.
        det_options: DetOptions {
            max_side_len,
            box_threshold: 0.5,
            score_threshold: 0.2,
            unclip_ratio: 1.6,
            box_border,
            merge_boxes: env_flag("ANYDOC_MNN_MERGE", true),
            split_tall_boxes: env_flag("ANYDOC_MNN_SPLIT", true),
            ..Default::default()
        },
        // qppocr applies no per-character confidence filter; keep every CTC
        // character and let anydoc's line-level `min_confidence` decide.
        rec_options: RecOptions {
            min_score: 0.0,
            punct_min_score: 0.0,
            enable_batch,
            batch_size: if batch { 8 } else { 1 },
            ..Default::default()
        },
        // Independent per-row engines (vendored ocr-rs patch). Each owns its
        // interpreter/session and runs with one thread; 0/1 keeps the serial
        // single-engine path.
        parallel_engines,
        // Parallel recognition calls one MNN interpreter from rayon workers;
        // MNN is not thread-safe, so keep the pipeline serial by default (MNN
        // itself still uses `thread_count` CPU threads inside each forward).
        enable_parallel,
        // qppocr does not drop low-confidence lines; anydoc applies its own
        // `min_confidence` afterwards. Filtering here would lose lines only in
        // the MNN path.
        min_result_confidence: 0.0,
        ..Default::default()
    };
    // Buffer loading avoids `Interpreter::createFromFile`, the call known to
    // SIGSEGV when it runs outside the main thread.
    let _stdout = StdoutToStderr::new();
    let engine = OcrEngine::from_bytes(&det_bytes, &rec_bytes, &dict_bytes, Some(config))
        .map_err(|error| format!("create MNN engine: {error}"))?;
    Ok(Handle { engine: Mutex::new(engine) })
}

/// Temporarily points file descriptor 1 at stderr while MNN runs.
struct StdoutToStderr {
    saved: libc::c_int,
}

impl StdoutToStderr {
    fn new() -> Self {
        unsafe {
            let saved = libc::dup(libc::STDOUT_FILENO);
            if saved >= 0 {
                libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO);
            }
            Self { saved }
        }
    }
}

impl Drop for StdoutToStderr {
    fn drop(&mut self) {
        if self.saved >= 0 {
            unsafe {
                // MNN's `printf` reaches libc's stdout buffer, not fd 1
                // directly. Flush while fd 1 still points at stderr, otherwise
                // a later exit-time flush would print into the caller's
                // Markdown / NDJSON stream.
                libc::fflush(std::ptr::null_mut());
                libc::dup2(self.saved, libc::STDOUT_FILENO);
                libc::close(self.saved);
            }
        }
    }
}

fn env_flag(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(value) => !matches!(value.as_str(), "0" | "false" | "off"),
        Err(_) => default,
    }
}

fn env_u32(name: &str, default: u32) -> u32 {
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
}

fn recognize(engine: &Mutex<OcrEngine>, image: &DynamicImage) -> Result<Envelope, String> {
    let guard = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // MNN prints CPU feature groups to stdout on first use. In `--serve` mode
    // stdout is the NDJSON protocol channel, so keep those diagnostics on
    // stderr for the duration of the native calls.
    let _stdout = StdoutToStderr::new();
    let (results, timings) = guard
        .recognize_timed(image)
        .map_err(|error| format!("MNN inference: {error}"))?;
    Ok(Envelope {
        ok: true,
        error: None,
        lines: results.into_iter().map(line_out).collect(),
        pages: Vec::new(),
        timings: Some(TimingOut::from(timings)),
        page_timings: Vec::new(),
    })
}

fn line_out(result: OcrResult_) -> LineOut {
    let quad = match result.bbox.points {
        Some(points) => points.map(|point| [point.x, point.y]),
        None => {
            let rect = result.bbox.rect;
            let (x, y, w, h) =
                (rect.left() as f32, rect.top() as f32, rect.width() as f32, rect.height() as f32);
            [[x, y], [x + w, y], [x + w, y + h], [x, y + h]]
        }
    };
    LineOut { text: result.text, confidence: result.confidence, quad }
}

fn run(call: impl FnOnce() -> Result<Envelope, String>) -> Envelope {
    match catch_unwind(AssertUnwindSafe(call)) {
        Ok(Ok(envelope)) => envelope,
        Ok(Err(message)) => Envelope::failure(message),
        Err(payload) => Envelope::failure(panic_message(&*payload)),
    }
}

fn into_c_string(envelope: Envelope) -> *mut c_char {
    let json = serde_json::to_string(&envelope)
        .unwrap_or_else(|_| r#"{"ok":false,"error":"encode response"}"#.to_string());
    match CString::new(json) {
        Ok(text) => text.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

fn read_path(pointer: *const c_char) -> Result<String, String> {
    if pointer.is_null() {
        return Err("null model path".to_string());
    }
    unsafe { CStr::from_ptr(pointer) }
        .to_str()
        .map(str::to_owned)
        .map_err(|error| format!("model path is not UTF-8: {error}"))
}

fn store_error(error_out: *mut *mut c_char, message: &str) {
    if error_out.is_null() {
        return;
    }
    let text = CString::new(message.replace('\0', " "))
        .unwrap_or_else(|_| CString::new("MNN bridge error").unwrap());
    unsafe { *error_out = text.into_raw() };
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        format!("panic: {message}")
    } else if let Some(message) = payload.downcast_ref::<String>() {
        format!("panic: {message}")
    } else {
        "panic in MNN bridge".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timings_keep_the_existing_envelope_fields() {
        let envelope = Envelope {
            ok: true,
            error: None,
            lines: vec![LineOut {
                text: "hi".into(),
                confidence: 0.9,
                quad: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            }],
            pages: Vec::new(),
            timings: Some(TimingOut { preprocess: 1.25, det: 20.0, rec: 300.5, ocr: 330.0 }),
            page_timings: Vec::new(),
        };
        let json = serde_json::to_string(&envelope).unwrap();
        assert!(json.contains(r#""ok":true"#));
        assert!(json.contains(r#""lines":[{"text":"hi""#));
        assert!(json.contains(r#""timings":{"preprocess":1.25,"det":20.0,"rec":300.5,"ocr":330.0}"#));
        assert!(!json.contains("page_timings"));
    }

    #[test]
    fn stream_timings_are_per_page() {
        let envelope = Envelope {
            ok: true,
            error: None,
            lines: Vec::new(),
            pages: vec![Vec::new(), Vec::new()],
            timings: None,
            page_timings: vec![
                TimingOut { preprocess: 1.0, det: 2.0, rec: 3.0, ocr: 6.0 },
                TimingOut { preprocess: 4.0, det: 5.0, rec: 6.0, ocr: 15.0 },
            ],
        };
        let json = serde_json::to_string(&envelope).unwrap();
        assert!(json.contains(r#""pages":[[],[]]"#));
        assert!(json.contains(r#""page_timings":[{"preprocess":1.0"#));
        assert!(!json.contains("timings\":{"));
    }
}
