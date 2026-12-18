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

use libloading::Library;
use serde::Deserialize;

use crate::ocr::models::{MnnModelPaths, Tier};
use crate::ocr::{OcrError, OcrLine};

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
type RecognizeRgbBatchFn = unsafe extern "C" fn(
    engine: *mut c_void,
    count: usize,
    widths: *const u32,
    heights: *const u32,
    rgb: *const *const u8,
    lens: *const usize,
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
    /// Optional bench-only multi-page entry point; older bridges lack it.
    recognize_rgb_batch: Option<RecognizeRgbBatchFn>,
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
        let (create, recognize_encoded, recognize_rgb, recognize_rgb_batch, destroy, free_string) =
            unsafe {
                let create: CreateFn = *library
                    .get(b"anydoc_mnn_create\0")
                    .map_err(|error| bridge_symbol("anydoc_mnn_create", error))?;
                let recognize_encoded: RecognizeEncodedFn = *library
                    .get(b"anydoc_mnn_recognize_encoded\0")
                    .map_err(|error| bridge_symbol("anydoc_mnn_recognize_encoded", error))?;
                let recognize_rgb: RecognizeRgbFn = *library
                    .get(b"anydoc_mnn_recognize_rgb\0")
                    .map_err(|error| bridge_symbol("anydoc_mnn_recognize_rgb", error))?;
                // Bench-only optional symbol: an older bridge still works,
                // `recognize_rgb_pages` then falls back to one page at a time.
                let recognize_rgb_batch = library
                    .get::<RecognizeRgbBatchFn>(b"anydoc_mnn_recognize_rgb_batch\0")
                    .ok()
                    .map(|symbol| *symbol);
                let destroy: DestroyFn = *library
                    .get(b"anydoc_mnn_destroy\0")
                    .map_err(|error| bridge_symbol("anydoc_mnn_destroy", error))?;
                let free_string: FreeStringFn = *library
                    .get(b"anydoc_mnn_free_string\0")
                    .map_err(|error| bridge_symbol("anydoc_mnn_free_string", error))?;
                (
                    create,
                    recognize_encoded,
                    recognize_rgb,
                    recognize_rgb_batch,
                    destroy,
                    free_string,
                )
            };

        let det = path_cstring(&paths.det)?;
        let rec = path_cstring(&paths.rec)?;
        let dict = path_cstring(&paths.dict)?;
        let threads = i32::try_from(threads).unwrap_or(i32::MAX);
        let parallel_engines = i32::try_from(parallel_engines).unwrap_or(i32::MAX);
        let mut error: *mut c_char = std::ptr::null_mut();
        let engine = unsafe {
            create(
                det.as_ptr(),
                rec.as_ptr(),
                dict.as_ptr(),
                threads,
                parallel_engines,
                &mut error,
            )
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
            recognize_rgb_batch,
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

    /// Runs one bridge call and returns its JSON string.
    fn call_json(
        &self,
        call: impl FnOnce(*mut c_void) -> *mut c_char,
    ) -> Result<String, OcrError> {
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

    fn recognize_rgb_pages(
        &self,
        pages: &[crate::ocr::RgbPage<'_>],
    ) -> Result<Vec<Vec<OcrLine>>, OcrError> {
        let Some(batch) = self.recognize_rgb_batch else {
            return pages
                .iter()
                .map(|page| self.recognize_rgb(page.width, page.height, page.rgb))
                .collect();
        };
        if pages.is_empty() {
            return Ok(Vec::new());
        }
        let widths: Vec<u32> = pages.iter().map(|page| page.width).collect();
        let heights: Vec<u32> = pages.iter().map(|page| page.height).collect();
        let lens: Vec<usize> = pages.iter().map(|page| page.rgb.len()).collect();
        let pointers: Vec<*const u8> = pages.iter().map(|page| page.rgb.as_ptr()).collect();
        let json = self.call_json(|engine| unsafe {
            batch(
                engine,
                pages.len(),
                widths.as_ptr(),
                heights.as_ptr(),
                pointers.as_ptr(),
                lens.as_ptr(),
            )
        })?;
        parse_batch_envelope(&json, pages.len())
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
}

#[derive(Deserialize)]
struct BridgeLine {
    text: String,
    confidence: f32,
    quad: [[f32; 2]; 4],
}

/// Parses one bridge response into the crate's line type.
fn parse_envelope(json: &str) -> Result<Vec<OcrLine>, OcrError> {
    let envelope: Envelope = serde_json::from_str(json)
        .map_err(|error| OcrError::Engine(format!("decoding MNN bridge response: {error}")))?;
    if !envelope.ok {
        return Err(OcrError::Engine(
            envelope.error.unwrap_or_else(|| "MNN inference failed".to_string()),
        ));
    }
    Ok(bridge_lines(envelope.lines))
}

/// Bench-only batch envelope: one line list per page, in request order.
#[derive(Deserialize)]
struct BatchEnvelope {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    pages: Vec<Vec<BridgeLine>>,
}

fn parse_batch_envelope(json: &str, expected: usize) -> Result<Vec<Vec<OcrLine>>, OcrError> {
    let envelope: BatchEnvelope = serde_json::from_str(json)
        .map_err(|error| OcrError::Engine(format!("decoding MNN bridge response: {error}")))?;
    if !envelope.ok {
        return Err(OcrError::Engine(
            envelope.error.unwrap_or_else(|| "MNN batch inference failed".to_string()),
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
}
