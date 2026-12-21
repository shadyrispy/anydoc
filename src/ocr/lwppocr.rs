//! lw.PPOCR.C backend (feature `lw-ppocr`).
//!
//! lw.PPOCR.C is a dependency-free C implementation of the PP-OCRv6
//! DET/CLS/REC pipeline. anydoc loads it through a flat C shim
//! (`lw-bridge/lw_anydoc_shim.c`, built into `liblw_anydoc.so`) so the Rust
//! side never mirrors upstream's nested option structs.
//!
//! The library is dlopen'd on first use, so a build with this feature still
//! starts on deployments that do not ship it; only `--engine lw` fails there.
//!
//! Environment:
//! - `ANYDOC_LW_PPOCR_LIB`: path/name of the shim library (default
//!   `liblw_anydoc.so`, resolved by the dynamic loader).
//! - `ANYDOC_LW_PPOCR_MODELS`: directory holding the ONNX models and
//!   dictionary. Lookup order for each file is `<dir>/<tier>/<name>` then
//!   `<dir>/<name>`; names are `det.onnx`, `rec.onnx`, optional `cls.onnx`,
//!   and `ppocr_keys.txt`/`dict.txt` for the dictionary. Falls back to
//!   `--models-dir` when unset.

use std::ffi::{CString, c_char, c_int, c_uint, c_ulonglong};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use libloading::Library;

use crate::ocr::engine::LocalOcr;
use crate::ocr::models::Tier;
use crate::ocr::{OcrError, OcrLine, OcrOptions};

type InitFn = unsafe extern "C" fn(
    det: *const c_char,
    cls: *const c_char,
    rec: *const c_char,
    dict: *const c_char,
    workers: c_uint,
    target_width: c_uint,
    err: *mut c_char,
    err_cap: c_int,
) -> c_int;
type RunFn = unsafe extern "C" fn(
    rgb: *const u8,
    width: c_uint,
    height: c_uint,
    quads: *mut f32,
    quad_capacity: c_uint,
    scores: *mut f32,
    text_out: *mut c_char,
    text_capacity: c_ulonglong,
    line_count: *mut c_uint,
    text_length: *mut c_ulonglong,
    text_truncated: *mut c_int,
    err: *mut c_char,
    err_cap: c_int,
) -> c_int;

/// Serializes calls into the shared C OCR handle (it owns one workspace).
static CALL_LOCK: Mutex<()> = Mutex::new(());

/// lw.PPOCR.C through the shim library.
pub struct LwPpocrEngine {
    _library: Library,
    run: RunFn,
    identity: String,
}

impl LwPpocrEngine {
    /// Loads the library and models for `options.tier`.
    pub fn new(options: &OcrOptions) -> Result<Self, OcrError> {
        let lib_path = std::env::var("ANYDOC_LW_PPOCR_LIB")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "liblw_anydoc.so".to_string());
        // SAFETY: loading an arbitrary shared library is inherently unsafe; the
        // caller points ANYDOC_LW_PPOCR_LIB at the shim built from lw-bridge/.
        let library = unsafe { Library::new(&lib_path) }
            .map_err(|error| OcrError::Engine(format!("load {lib_path}: {error}")))?;
        // SAFETY: symbol types are the shim's fixed C ABI (see lw_anydoc_shim.c).
        let init: InitFn = unsafe {
            *library
                .get(b"lw_anydoc_init\0")
                .map_err(|error| OcrError::Engine(format!("{lib_path}: lw_anydoc_init: {error}")))?
        };
        let run: RunFn = unsafe {
            *library
                .get(b"lw_anydoc_run\0")
                .map_err(|error| OcrError::Engine(format!("{lib_path}: lw_anydoc_run: {error}")))?
        };
        let models = LwModels::resolve(options.tier, options.models_dir.as_deref())?;
        let det = c_path(&models.det)?;
        let rec = c_path(&models.rec)?;
        let dict = c_path(&models.dict)?;
        let cls = models.cls.as_deref().map(c_path).transpose()?;
        let mut error = [0 as c_char; 512];
        let status = unsafe {
            init(
                det.as_ptr(),
                cls.as_ref().map_or(std::ptr::null(), |path| path.as_ptr()),
                rec.as_ptr(),
                dict.as_ptr(),
                options.threads as c_uint,
                0,
                error.as_mut_ptr(),
                error.len() as c_int,
            )
        };
        if status != 0 {
            return Err(OcrError::Engine(format!(
                "lw.PPOCR.C init failed ({status}): {}",
                c_message(&error)
            )));
        }
        Ok(Self { _library: library, run, identity: format!("lw.PPOCR.C 1.4.0/{}", options.tier) })
    }

    /// Recognizes one RGB page.
    fn recognize_page(
        &self,
        width: u32,
        height: u32,
        rgb: &[u8],
    ) -> Result<Vec<OcrLine>, OcrError> {
        let expected = (width as usize) * (height as usize) * 3;
        if expected == 0 || rgb.len() < expected {
            return Err(OcrError::Image(format!(
                "expected {expected} RGB bytes for {width}x{height}, got {}",
                rgb.len()
            )));
        }
        // Upstream returns at most this many lines (max_candidates = 1000 by
        // default); 4096 keeps headroom without a second C call.
        const MAX_LINES: usize = 4096;
        let mut quads = vec![0.0f32; MAX_LINES * 8];
        let mut scores = vec![0.0f32; MAX_LINES];
        let mut text = vec![0 as c_char; 8 * 1024 * 1024];
        let mut line_count: c_uint = 0;
        let mut text_len: c_ulonglong = 0;
        let mut truncated: c_int = 0;
        let mut error = [0 as c_char; 512];
        let _guard = CALL_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let status = unsafe {
            (self.run)(
                rgb.as_ptr(),
                width,
                height,
                quads.as_mut_ptr(),
                MAX_LINES as c_uint,
                scores.as_mut_ptr(),
                text.as_mut_ptr(),
                text.len() as c_ulonglong,
                &mut line_count,
                &mut text_len,
                &mut truncated,
                error.as_mut_ptr(),
                error.len() as c_int,
            )
        };
        if status != 0 {
            return Err(OcrError::Engine(format!(
                "lw.PPOCR.C run failed ({status}): {}",
                c_message(&error)
            )));
        }
        if truncated != 0 {
            log::warn!("lw.PPOCR.C output truncated at {line_count} lines or {} bytes", text_len);
        }
        // SAFETY: the shim NUL-terminates the buffer and reported its length.
        let packed =
            unsafe { std::slice::from_raw_parts(text.as_ptr() as *const u8, text_len as usize) };
        let mut lines = Vec::with_capacity(line_count as usize);
        let mut pieces = packed.split(|byte| *byte == b'\n');
        for index in 0..line_count as usize {
            let Some(piece) = pieces.next() else { break };
            let text = String::from_utf8_lossy(piece).trim().to_string();
            if text.is_empty() {
                continue;
            }
            let quad = &quads[index * 8..index * 8 + 8];
            lines.push(OcrLine {
                text,
                confidence: scores[index],
                quad: [
                    [quad[0], quad[1]],
                    [quad[2], quad[3]],
                    [quad[4], quad[5]],
                    [quad[6], quad[7]],
                ],
                size: None,
                source: crate::layout::TextSource::Ocr,
            });
        }
        Ok(lines)
    }
}

impl LocalOcr for LwPpocrEngine {
    fn model(&self) -> &str {
        &self.identity
    }

    fn recognize(&self, image_bytes: &[u8]) -> Result<Vec<OcrLine>, OcrError> {
        let image = qppocr::decode_bytes(image_bytes)
            .map_err(|error| OcrError::Image(error.to_string()))?;
        self.recognize_page(image.w as u32, image.h as u32, &image.data)
    }

    fn recognize_rgb(&self, width: u32, height: u32, rgb: &[u8]) -> Result<Vec<OcrLine>, OcrError> {
        self.recognize_page(width, height, rgb)
    }
}

/// Resolved lw.PPOCR.C assets for one tier.
struct LwModels {
    det: PathBuf,
    cls: Option<PathBuf>,
    rec: PathBuf,
    dict: PathBuf,
}

impl LwModels {
    fn resolve(tier: Tier, models_dir: Option<&Path>) -> Result<Self, OcrError> {
        let base = std::env::var_os("ANYDOC_LW_PPOCR_MODELS")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| models_dir.map(Path::to_path_buf))
            .ok_or_else(|| {
                OcrError::Engine(
                    "lw.PPOCR.C needs ANYDOC_LW_PPOCR_MODELS (or --models-dir)".to_string(),
                )
            })?;
        let dirs = [
            base.join(tier.as_str()),
            base.join(format!("ppocrv6-{}", tier.as_str())),
            base.clone(),
        ];
        let find = |names: &[&str]| -> Option<PathBuf> {
            dirs.iter()
                .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
                .find(|path| path.is_file())
        };
        let det = find(&["det.onnx"]).ok_or_else(|| missing(&base, tier, "det.onnx"))?;
        let rec = find(&["rec.onnx"]).ok_or_else(|| missing(&base, tier, "rec.onnx"))?;
        let dict = find(&["ppocr_keys.txt", "dict.txt"])
            .or_else(|| {
                // The small/medium packs keep their dictionary one level up.
                Some(base.join("ppocrv6-shared/PP-OCRv6_small_rec_dict.txt"))
                    .filter(|path| path.is_file())
            })
            .ok_or_else(|| missing(&base, tier, "ppocr_keys.txt"))?;
        let cls = find(&["cls.onnx"])
            .or_else(|| Some(base.join("ppocrv6-tiny/cls.onnx")).filter(|path| path.is_file()));
        Ok(Self { det, cls, rec, dict })
    }
}

fn missing(base: &Path, tier: Tier, name: &str) -> OcrError {
    OcrError::Engine(format!(
        "lw.PPOCR.C models for tier {tier} missing: {name} under {} (or {})",
        base.join(tier.as_str()).display(),
        base.display()
    ))
}

fn c_path(path: &Path) -> Result<CString, OcrError> {
    CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| OcrError::Engine(format!("path has a NUL byte: {}", path.display())))
}

fn c_message(buffer: &[c_char]) -> String {
    let bytes: Vec<u8> =
        buffer.iter().map(|byte| *byte as u8).take_while(|byte| *byte != 0).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}
