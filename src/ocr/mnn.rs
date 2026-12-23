//! MNN OCR backend.
//!
//! The actual PaddleOCR pipeline (ocr-rs) lives in `libanydoc_mnn.so`, a small
//! Rust cdylib linked against a self-built `libMNN.so`. Keeping it behind a
//! runtime `dlopen` is what makes `--engine auto` fall back to qppocr when the
//! deployment lacks `libMNN.so` or the tier's `.mnn` models: if the bridge
//! cannot be loaded, the process still starts and only this backend fails.
//!
//! Two MNN constraints are handled here:
//! - `MNN::Interpreter` is not thread-safe, so calls are serialized by a mutex.
//! - `Interpreter::createFromFile` can SIGSEGV outside the main thread; the
//!   bridge creates models from memory (`createFromBuffer`) and only ever from
//!   [`MnnOcrEngine::new`], which runs during engine resolution on the caller's
//!   main thread.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use libloading::Library;
use serde::Deserialize;

use crate::ocr::engine::{PagePixels, PageSource};
use crate::ocr::models::{MnnModelPaths, Tier};
use crate::ocr::timing::{StageTimings, millis};
use crate::ocr::{LocalOcr, OcrError, OcrLine};

type CreateFn = unsafe extern "C" fn(
    det: *const c_char,
    rec: *const c_char,
    dict: *const c_char,
    threads: i32,
    parallel_engines: i32,
    error_out: *mut *mut c_char,
) -> *mut c_void;
type RecognizeEncodedFn =
    unsafe extern "C" fn(engine: *mut c_void, bytes: *const u8, len: usize) -> *mut c_char;
type RecognizeRgbFn = unsafe extern "C" fn(
    engine: *mut c_void,
    width: u32,
    height: u32,
    rgb: *const u8,
    len: usize,
) -> *mut c_char;
type DestroyFn = unsafe extern "C" fn(engine: *mut c_void);
type FreeStringFn = unsafe extern "C" fn(text: *mut c_char);
/// Renders one page for the bridge: writes dimensions/length and returns an
/// RGB buffer the bridge releases through [`PageReleaseFn`], or null with a
/// UTF-8 message in `error`.
type PageFetchFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    index: usize,
    width: *mut u32,
    height: *mut u32,
    len: *mut usize,
    error: *mut c_char,
    error_len: usize,
) -> *mut u8;
type PageReleaseFn = unsafe extern "C" fn(ctx: *mut c_void, data: *mut u8, len: usize);
type RecognizeStreamFn = unsafe extern "C" fn(
    engine: *mut c_void,
    page_count: usize,
    window: usize,
    fetch: Option<PageFetchFn>,
    release: Option<PageReleaseFn>,
    ctx: *mut c_void,
) -> *mut c_char;

/// MNN engine front-end: loads the bridge once and serializes inference.
pub struct MnnOcrEngine {
    /// The bridge library stays loaded for the engine's lifetime; its function
    /// pointers below are valid only while this field is alive.
    _library: Library,
    free_string: FreeStringFn,
    destroy: DestroyFn,
    recognize_encoded: RecognizeEncodedFn,
    recognize_rgb: RecognizeRgbFn,
    /// Optional bounded cross-page entry point; older bridges lack it and the
    /// page-at-a-time path stays in use.
    recognize_pages_stream: Option<RecognizeStreamFn>,
    /// Recognition engines the bridge built; cross-page overlap needs at
    /// least two so one can run while another page is detected.
    parallel_engines: usize,
    /// Raw bridge handle. `Mutex` serializes access: MNN interpreters are not
    /// thread-safe, and `LocalOcr` requires `Send + Sync`.
    engine: Mutex<*mut c_void>,
    identity: String,
}

// The raw MNN handle is only touched while the mutex is held, and every call
// into the bridge is serialized, so moving the wrapper between threads is safe.
unsafe impl Send for MnnOcrEngine {}
unsafe impl Sync for MnnOcrEngine {}

impl MnnOcrEngine {
    /// Loads the bridge and builds det/rec models for `tier`.
    ///
    /// `parallel_engines` above 1 asks the vendored ocr-rs for that many
    /// independent single-threaded recognition engines; `threads` stays the
    /// detection thread count.
    pub fn new(
        tier: Tier,
        paths: &MnnModelPaths,
        threads: usize,
        parallel_engines: usize,
    ) -> Result<Self, OcrError> {
        let library_path = bridge_path().ok_or_else(|| {
            OcrError::Engine(
                "MNN bridge library libanydoc_mnn.so was not found (set ANYDOC_MNN_LIB)"
                    .to_string(),
            )
        })?;
        let library = unsafe { Library::new(&library_path) }.map_err(|error| {
            OcrError::Engine(format!("loading MNN bridge {}: {error}", library_path.display()))
        })?;
        // Function pointers outlive the symbol values; `_library` keeps the
        // mapping alive for the whole engine lifetime.
        let (
            create,
            recognize_encoded,
            recognize_rgb,
            recognize_pages_stream,
            destroy,
            free_string,
        ) = unsafe {
            let create: CreateFn = *library
                .get(b"anydoc_mnn_create\0")
                .map_err(|error| bridge_symbol("anydoc_mnn_create", error))?;
            let recognize_encoded: RecognizeEncodedFn = *library
                .get(b"anydoc_mnn_recognize_encoded\0")
                .map_err(|error| bridge_symbol("anydoc_mnn_recognize_encoded", error))?;
            let recognize_rgb: RecognizeRgbFn = *library
                .get(b"anydoc_mnn_recognize_rgb\0")
                .map_err(|error| bridge_symbol("anydoc_mnn_recognize_rgb", error))?;
            // Optional symbol: an older bridge still works, the streaming
            // trait method then falls back to one page at a time.
            let recognize_pages_stream = library
                .get::<RecognizeStreamFn>(b"anydoc_mnn_recognize_pages_stream\0")
                .ok()
                .map(|symbol| *symbol);
            let destroy: DestroyFn = *library
                .get(b"anydoc_mnn_destroy\0")
                .map_err(|error| bridge_symbol("anydoc_mnn_destroy", error))?;
            let free_string: FreeStringFn = *library
                .get(b"anydoc_mnn_free_string\0")
                .map_err(|error| bridge_symbol("anydoc_mnn_free_string", error))?;
            (create, recognize_encoded, recognize_rgb, recognize_pages_stream, destroy, free_string)
        };

        let det = path_cstring(&paths.det)?;
        let rec = path_cstring(&paths.rec)?;
        let dict = path_cstring(&paths.dict)?;
        let threads = i32::try_from(threads).unwrap_or(i32::MAX);
        let parallel_engine_count = parallel_engines;
        let parallel_engines = i32::try_from(parallel_engines).unwrap_or(i32::MAX);
        let mut error: *mut c_char = std::ptr::null_mut();
        let engine = unsafe {
            create(det.as_ptr(), rec.as_ptr(), dict.as_ptr(), threads, parallel_engines, &mut error)
        };
        if engine.is_null() {
            let message = take_error(error, free_string)
                .unwrap_or_else(|| "MNN engine construction failed".to_string());
            return Err(OcrError::Engine(message));
        }
        Ok(Self {
            _library: library,
            free_string,
            destroy,
            recognize_encoded,
            recognize_rgb,
            recognize_pages_stream,
            parallel_engines: parallel_engine_count,
            engine: Mutex::new(engine),
            identity: if parallel_engines > 1 {
                format!("mnn ocr-rs 2.4.1/{tier}/{parallel_engines}eng")
            } else {
                format!("mnn ocr-rs 2.4.1/{tier}")
            },
        })
    }

    /// Runs one bridge call and parses its JSON envelope.
    fn run(&self, call: impl FnOnce(*mut c_void) -> *mut c_char) -> Result<Vec<OcrLine>, OcrError> {
        parse_envelope(&self.call_json(call)?)
    }

    /// Runs one bridge call and returns its lines plus the optional stage
    /// split. Bridges built before the `timings` field return `None`.
    fn run_timed(
        &self,
        call: impl FnOnce(*mut c_void) -> *mut c_char,
    ) -> Result<(Vec<OcrLine>, Option<BridgeTimings>), OcrError> {
        parse_envelope_timed(&self.call_json(call)?)
    }

    /// Runs one bridge call and returns its JSON string.
    fn call_json(&self, call: impl FnOnce(*mut c_void) -> *mut c_char) -> Result<String, OcrError> {
        let guard = self.engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let raw = call(*guard);
        if raw.is_null() {
            return Err(OcrError::Engine(
                "MNN bridge returned no result (out of memory?)".to_string(),
            ));
        }
        let json = unsafe { CStr::from_ptr(raw) }.to_str().map(str::to_owned).map_err(|error| {
            OcrError::Engine(format!("MNN bridge returned invalid UTF-8: {error}"))
        });
        unsafe { (self.free_string)(raw) };
        json
    }
}

impl Drop for MnnOcrEngine {
    fn drop(&mut self) {
        let engine = self.engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !engine.is_null() {
            unsafe { (self.destroy)(*engine) };
        }
    }
}

impl crate::ocr::LocalOcr for MnnOcrEngine {
    fn model(&self) -> &str {
        &self.identity
    }

    fn recognize(&self, image_bytes: &[u8]) -> Result<Vec<OcrLine>, OcrError> {
        self.run(|engine| unsafe {
            (self.recognize_encoded)(engine, image_bytes.as_ptr(), image_bytes.len())
        })
    }

    fn recognize_rgb(&self, width: u32, height: u32, rgb: &[u8]) -> Result<Vec<OcrLine>, OcrError> {
        self.run(|engine| unsafe {
            (self.recognize_rgb)(engine, width, height, rgb.as_ptr(), rgb.len())
        })
    }

    fn recognize_timed(
        &self,
        image_bytes: &[u8],
    ) -> Result<(Vec<OcrLine>, StageTimings), OcrError> {
        let started = Instant::now();
        let (lines, timings) = self.run_timed(|engine| unsafe {
            (self.recognize_encoded)(engine, image_bytes.as_ptr(), image_bytes.len())
        })?;
        Ok((lines, mnn_stage_timings(timings, millis(started.elapsed()))))
    }

    fn recognize_rgb_timed(
        &self,
        width: u32,
        height: u32,
        rgb: &[u8],
    ) -> Result<(Vec<OcrLine>, StageTimings), OcrError> {
        let started = Instant::now();
        let (lines, timings) = self.run_timed(|engine| unsafe {
            (self.recognize_rgb)(engine, width, height, rgb.as_ptr(), rgb.len())
        })?;
        Ok((lines, mnn_stage_timings(timings, millis(started.elapsed()))))
    }

    fn supports_page_pipeline(&self) -> bool {
        // The MNN bridge exposes a streaming entry point, but it is not a
        // drop-in replacement for the page-at-a-time path: the stream runs
        // detection + recognition inside the engine, so it never sees the
        // page cleaning (`preprocess::clean_for_ocr`) or the per-page line /
        // table recovery anydoc applies around a normal `recognize_rgb`.
        // Worse, the vendored ocr-rs falls back to a *serial* per-page loop
        // for this backend (its orientation model is always built), so there
        // is no cross-page overlap to gain. Using it only lost the cleaning
        // and recovery stages — the low-contrast watermark then survived,
        // lines merged, and a whole PDF variant came back structurally
        // different from the PNG of the same page. Keep the page-at-a-time
        // path; row-parallel engines still fan a page's rows out.
        false
    }

    fn recognize_pages_streaming(
        &self,
        page_count: usize,
        window: usize,
        source: &mut dyn PageSource,
    ) -> Result<Vec<Vec<OcrLine>>, OcrError> {
        let Some(stream) = self.recognize_pages_stream else {
            return serial_pages(self, page_count, source);
        };
        if page_count == 0 {
            return Ok(Vec::new());
        }
        let mut context = StreamContext { source };
        let json = self.call_json(|engine| unsafe {
            stream(
                engine,
                page_count,
                window,
                Some(fetch_page),
                Some(release_page),
                std::ptr::from_mut(&mut context).cast::<c_void>(),
            )
        })?;
        parse_pages_envelope(&json, page_count)
    }
}

/// Sequential fallback shared by the streaming override and older bridges.
fn serial_pages(
    engine: &MnnOcrEngine,
    page_count: usize,
    source: &mut dyn PageSource,
) -> Result<Vec<Vec<OcrLine>>, OcrError> {
    let mut pages = Vec::with_capacity(page_count);
    for index in 0..page_count {
        let page: PagePixels = source.page(index)?;
        pages.push(engine.recognize_rgb(page.width, page.height, &page.rgb)?);
    }
    Ok(pages)
}

/// State handed to the bridge; the callback runs on this thread.
struct StreamContext<'a> {
    source: &'a mut dyn PageSource,
}

/// Bridge callback: renders page `index` and hands ownership of the bytes to
/// the bridge, which releases them through [`release_page`].
unsafe extern "C" fn fetch_page(
    ctx: *mut c_void,
    index: usize,
    width: *mut u32,
    height: *mut u32,
    len: *mut usize,
    error: *mut c_char,
    error_len: usize,
) -> *mut u8 {
    let Some(context) = (unsafe { (ctx as *mut StreamContext<'_>).as_mut() }) else {
        write_c_error(error, error_len, "page loader lost its context");
        return std::ptr::null_mut();
    };
    match context.source.page(index) {
        Ok(page) => {
            let expected = (page.width as usize) * (page.height as usize) * 3;
            if expected == 0 || page.rgb.len() < expected {
                write_c_error(
                    error,
                    error_len,
                    &format!("page {index}: rendered {} bytes, need {expected}", page.rgb.len()),
                );
                return std::ptr::null_mut();
            }
            if width.is_null() || height.is_null() || len.is_null() {
                write_c_error(error, error_len, "page loader received null out-parameters");
                return std::ptr::null_mut();
            }
            unsafe {
                *width = page.width;
                *height = page.height;
                *len = page.rgb.len();
            }
            let mut boxed = page.rgb.into_boxed_slice();
            let pointer = boxed.as_mut_ptr();
            std::mem::forget(boxed);
            pointer
        }
        Err(failure) => {
            write_c_error(error, error_len, &failure.to_string());
            std::ptr::null_mut()
        }
    }
}

/// Bridge callback: reclaims a buffer allocated by [`fetch_page`].
unsafe extern "C" fn release_page(_ctx: *mut c_void, data: *mut u8, len: usize) {
    if !data.is_null() && len > 0 {
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(data, len)) });
    }
}

/// Copies a UTF-8 message into a fixed bridge error buffer.
fn write_c_error(buffer: *mut c_char, capacity: usize, message: &str) {
    if buffer.is_null() || capacity == 0 {
        return;
    }
    let bytes = message.as_bytes();
    let len = bytes.len().min(capacity - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), buffer, len);
        *buffer.add(len) = 0;
    }
}

/// Locates `libanydoc_mnn.so`: explicit override, then the delivered layout
/// (`bin/anydoc` with `../lib/`), then the installed product layout.
fn bridge_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("ANYDOC_MNN_LIB") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [
        dir.join("libanydoc_mnn.so"),
        dir.join("../lib/libanydoc_mnn.so"),
        dir.join("../engine/lib/libanydoc_mnn.so"),
    ]
    .into_iter()
    .map(|candidate| candidate.canonicalize().unwrap_or(candidate))
    .find(|candidate| candidate.is_file())
    .or_else(|| {
        let installed = Path::new("/usr/lib/anydoc/libanydoc_mnn.so");
        installed.is_file().then(|| installed.to_path_buf())
    })
}

/// Converts a model path into a C string for the bridge.
fn path_cstring(path: &Path) -> Result<CString, OcrError> {
    let text = path.to_str().ok_or_else(|| {
        OcrError::Engine(format!("MNN model path is not UTF-8: {}", path.display()))
    })?;
    CString::new(text)
        .map_err(|_| OcrError::Engine(format!("MNN model path has a NUL byte: {}", path.display())))
}

/// Reads and frees an error string returned through an out-parameter.
fn take_error(error: *mut c_char, free_string: FreeStringFn) -> Option<String> {
    if error.is_null() {
        return None;
    }
    let message = unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned();
    unsafe { free_string(error) };
    Some(message)
}

/// Wraps a dynamic-symbol lookup failure with the symbol name.
fn bridge_symbol(name: &str, error: libloading::Error) -> OcrError {
    OcrError::Engine(format!("MNN bridge is missing {name}: {error}"))
}

/// The JSON envelope returned by the bridge.
#[derive(Deserialize)]
struct Envelope {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    lines: Vec<BridgeLine>,
    #[serde(default)]
    timings: Option<BridgeTimings>,
}

/// Stage split reported by the bridge, in milliseconds.
#[derive(Deserialize)]
struct BridgeTimings {
    preprocess: f64,
    det: f64,
    rec: f64,
    #[allow(dead_code)]
    ocr: f64,
}

#[derive(Deserialize)]
struct BridgeLine {
    text: String,
    confidence: f32,
    quad: [[f32; 2]; 4],
}

/// Parses one bridge response into the crate's line type.
fn parse_envelope(json: &str) -> Result<Vec<OcrLine>, OcrError> {
    Ok(parse_envelope_timed(json)?.0)
}

fn parse_envelope_timed(json: &str) -> Result<(Vec<OcrLine>, Option<BridgeTimings>), OcrError> {
    let envelope: Envelope = serde_json::from_str(json)
        .map_err(|error| OcrError::Engine(format!("decoding MNN bridge response: {error}")))?;
    if !envelope.ok {
        return Err(OcrError::Engine(
            envelope.error.unwrap_or_else(|| "MNN inference failed".to_string()),
        ));
    }
    Ok((bridge_lines(envelope.lines), envelope.timings))
}

/// Keeps an older bridge (no `timings`) on the wall-time-only path.
fn mnn_stage_timings(timings: Option<BridgeTimings>, ocr_ms: f64) -> StageTimings {
    match timings {
        Some(timings) => StageTimings::from_mnn(
            Some(timings.preprocess),
            Some(timings.det),
            Some(timings.rec),
            ocr_ms,
        ),
        None => StageTimings::from_engine_wall(ocr_ms),
    }
}

/// Multi-page envelope: one line list per page, in request order.
#[derive(Deserialize)]
struct PagesEnvelope {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    pages: Vec<Vec<BridgeLine>>,
}

fn parse_pages_envelope(json: &str, expected: usize) -> Result<Vec<Vec<OcrLine>>, OcrError> {
    let envelope: PagesEnvelope = serde_json::from_str(json)
        .map_err(|error| OcrError::Engine(format!("decoding MNN bridge response: {error}")))?;
    if !envelope.ok {
        return Err(OcrError::Engine(
            envelope.error.unwrap_or_else(|| "MNN stream inference failed".to_string()),
        ));
    }
    if envelope.pages.len() != expected {
        return Err(OcrError::Engine(format!(
            "MNN bridge returned {} pages for {expected} requests",
            envelope.pages.len()
        )));
    }
    Ok(envelope.pages.into_iter().map(bridge_lines).collect())
}

fn bridge_lines(lines: Vec<BridgeLine>) -> Vec<OcrLine> {
    lines
        .into_iter()
        .filter(|line| !line.text.trim().is_empty())
        .map(|line| OcrLine {
            text: line.text,
            confidence: line.confidence,
            quad: line.quad,
            size: None,
            source: crate::layout::TextSource::Ocr,
            // MNN recognition reports no fill colour or alpha; those signals
            // only exist for text-layer frontends.
            fill_color: None,
            alpha: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_success_envelope_and_drops_blank_lines() {
        let json = r#"{"ok":true,"lines":[
            {"text":"第一行","confidence":0.9,"quad":[[0,0],[10,0],[10,5],[0,5]]},
            {"text":"   ","confidence":0.1,"quad":[[0,5],[10,5],[10,9],[0,9]]}
        ]}"#;
        let lines = parse_envelope(json).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "第一行");
        assert_eq!(lines[0].quad[2], [10.0, 5.0]);
    }

    #[test]
    fn surfaces_error_envelope() {
        let error = parse_envelope(r#"{"ok":false,"error":"boom"}"#).unwrap_err();
        assert!(error.to_string().contains("boom"));
    }

    #[test]
    fn parses_bridge_stage_timings() {
        let json = r#"{"ok":true,"lines":[],"timings":
            {"preprocess":1.5,"det":20.25,"rec":300.0,"ocr":330.5}}"#;
        let (lines, timings) = parse_envelope_timed(json).unwrap();
        assert!(lines.is_empty());
        let timings = timings.expect("timings");
        assert_eq!(timings.preprocess, 1.5);
        assert_eq!(timings.det, 20.25);
        assert_eq!(timings.rec, 300.0);
        assert_eq!(timings.ocr, 330.5);
    }

    #[test]
    fn old_bridge_without_timings_degrades_to_wall_time() {
        let json = r#"{"ok":true,"lines":[]}"#;
        let (_, timings) = parse_envelope_timed(json).unwrap();
        assert!(timings.is_none());
        let stage = mnn_stage_timings(timings, 88.5);
        assert_eq!(stage.preprocess_ms, None);
        assert_eq!(stage.det_ms, None);
        assert_eq!(stage.rec_ms, None);
        assert_eq!(stage.ocr_ms, 88.5);
    }
}
