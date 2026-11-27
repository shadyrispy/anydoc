//! `--serve` mode: a persistent worker that keeps the OCR engines loaded.
//!
//! The protocol is one JSON request per stdin line and one JSON response per
//! stdout line (flushed immediately):
//!
//! ```text
//! {"id":"j1","input":"/abs/path","output":"/abs/path","tier":"small","threads":4,"text_only":false}
//! {"id":"j1","ok":true,"code":0,"out":"/abs/path.md","message":null}
//! ```
//!
//! Requests are handled independently: a failed conversion becomes an
//! `ok=false` response and never ends the loop, and a panic is caught and
//! reported as a conversion failure. EOF on stdin ends the loop normally.

use std::any::Any;
use std::io::{BufRead, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};

use anydoc::ocr::{self, OcrOptions, Tier};
use anydoc::{ConvertError, Format};

/// One resolved serve request: protocol fields plus the process-wide model
/// directory override taken from the command line.
pub(crate) struct ServeRequest {
    /// Input file or directory.
    pub input: PathBuf,
    /// Output file, or root directory for a directory input.
    pub output: PathBuf,
    /// OCR model tier.
    pub tier: Tier,
    /// Worker threads; `0` means every logical core.
    pub threads: usize,
    /// Never run OCR for this request.
    pub text_only: bool,
    /// Model directory override; `None` uses the default lookup.
    pub models_dir: Option<PathBuf>,
}

/// A request line as it arrives on stdin, before validation.
#[derive(Debug, Deserialize)]
struct RawRequest {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    threads: Option<usize>,
    #[serde(default)]
    text_only: Option<bool>,
}

/// One response line.
#[derive(Debug, Serialize)]
struct Response {
    id: Option<String>,
    ok: bool,
    code: u8,
    out: Option<String>,
    message: Option<String>,
}

impl Response {
    fn success(id: Option<String>, out: PathBuf) -> Self {
        Self { id, ok: true, code: 0, out: Some(out.display().to_string()), message: None }
    }

    fn failure(id: Option<String>, code: u8, message: String) -> Self {
        Self { id, ok: false, code, out: None, message: Some(message) }
    }
}

/// Why a serve request could not be completed.
pub(crate) enum RunError {
    /// The request was usable but the input could not be converted.
    Convert(ConvertError),
    /// The request itself was unusable (missing input, empty directory, ...).
    Usage(String),
}

impl RunError {
    /// Exit/response code: 2 for usage, 1/3 for conversion failures.
    pub(crate) fn code(&self) -> u8 {
        match self {
            RunError::Usage(_) => 2,
            RunError::Convert(error) => error_code(error),
        }
    }
}

impl From<ConvertError> for RunError {
    fn from(error: ConvertError) -> Self {
        RunError::Convert(error)
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Usage(message) => f.write_str(message),
            RunError::Convert(error) => write!(f, "{error}"),
        }
    }
}

/// Runs the serve loop until stdin reaches EOF.
pub(crate) fn run(models_dir: Option<PathBuf>) -> ExitCode {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(error) => {
                eprintln!("anydoc: reading stdin: {error}");
                return ExitCode::from(1);
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let response = handle_line(&line, models_dir.as_deref());
        let encoded = match serde_json::to_string(&response) {
            Ok(encoded) => encoded,
            Err(error) => {
                eprintln!("anydoc: encoding response: {error}");
                return ExitCode::from(1);
            }
        };
        if writeln!(stdout, "{encoded}").and_then(|()| stdout.flush()).is_err() {
            return ExitCode::from(1);
        }
    }
    ExitCode::SUCCESS
}

/// Validates one request line and converts it, isolating panics.
fn handle_line(line: &str, models_dir: Option<&Path>) -> Response {
    let raw: RawRequest = match serde_json::from_str(line) {
        Ok(raw) => raw,
        Err(error) => return Response::failure(None, 2, format!("invalid request JSON: {error}")),
    };
    let id = raw.id;
    let Some(input) = non_empty(raw.input) else {
        return Response::failure(id, 2, "missing required field `input`".to_string());
    };
    let Some(output) = non_empty(raw.output) else {
        return Response::failure(id, 2, "missing required field `output`".to_string());
    };
    let tier = match raw.tier.as_deref() {
        None => Tier::Small,
        Some(value) => match Tier::parse(value) {
            Some(tier) => tier,
            None => {
                return Response::failure(
                    id,
                    2,
                    format!("unknown tier `{value}` (tiny|small|medium)"),
                );
            }
        },
    };
    let request = ServeRequest {
        input: PathBuf::from(input),
        output: PathBuf::from(output),
        tier,
        threads: raw.threads.unwrap_or(0),
        text_only: raw.text_only.unwrap_or(false),
        models_dir: models_dir.map(Path::to_path_buf),
    };
    match std::panic::catch_unwind(AssertUnwindSafe(|| run_one(&request))) {
        Ok(Ok(out)) => Response::success(id, out),
        Ok(Err(error)) => Response::failure(id, error.code(), error.to_string()),
        Err(payload) => Response::failure(id, 1, format!("panic: {}", panic_message(&*payload))),
    }
}

/// Converts one request and returns the path that was written.
pub(crate) fn run_one(request: &ServeRequest) -> Result<PathBuf, RunError> {
    let options = options_for(request);
    let ocr_on = !request.text_only;
    let metadata = std::fs::metadata(&request.input).map_err(ConvertError::from)?;
    if metadata.is_dir() {
        run_dir(&request.input, &request.output, &options, ocr_on)?;
        Ok(request.output.clone())
    } else {
        let target = target_for(&request, &request.output);
        let markdown = convert_path(&request.input, &options, ocr_on)?;
        write_file(&target, &markdown)?;
        Ok(target)
    }
}

/// Resolution order for the output of a single-file request: an existing
/// directory gets the input stem with a `.md` extension, anything else is the
/// target file itself.
fn target_for(request: &ServeRequest, output: &Path) -> PathBuf {
    if output.is_dir() {
        let name = request.input.file_name().unwrap_or_default();
        let mut target = output.join(name);
        target.set_extension("md");
        target
    } else {
        output.to_path_buf()
    }
}

/// Builds per-request OCR options; the engine cache keys on tier, directory
/// and thread count.
pub(crate) fn options_for(request: &ServeRequest) -> OcrOptions {
    let mut options = OcrOptions::from_env();
    options.tier = request.tier;
    options.threads = request.threads;
    if let Some(dir) = &request.models_dir {
        options.models_dir = Some(dir.clone());
    }
    options
}

/// Converts one file, with `ocr_on` deciding per request rather than through
/// the process-wide `ANYDOC_OCR` switch.
pub(crate) fn convert_path(
    path: &Path,
    options: &OcrOptions,
    ocr_on: bool,
) -> Result<String, ConvertError> {
    if is_ofd(path) && ocr_on {
        return ocr::ofd::to_markdown(path, options)
            .map_err(|error| ConvertError::Unsupported(error.to_string()));
    }
    if is_image(path) {
        if ocr_on {
            return ocr::image::to_markdown(path, options)
                .map_err(|error| ConvertError::Unsupported(error.to_string()));
        }
        return Err(ConvertError::Unsupported(format!(
            "{}: image input needs OCR (text-only mode)",
            path.display()
        )));
    }

    let bytes = std::fs::read(path)?;
    match Format::from_bytes(&bytes).or_else(|| Format::from_path(path)) {
        Some(Format::Pdf) => {
            if ocr_on {
                match ocr::pdf::to_markdown_bytes(&bytes, options) {
                    Ok(markdown) => return Ok(markdown),
                    Err(error) => {
                        log::warn!(
                            "local OCR pipeline failed ({error}); using text-only extraction"
                        );
                    }
                }
            }
            pdf_text_only(&bytes)
        }
        Some(format) => anydoc::to_markdown_bytes(&bytes, Some(format)),
        None => Err(ConvertError::Unsupported(format!(
            "unrecognized file content and extension: {}",
            path.display()
        ))),
    }
}

/// Text-layer-only PDF extraction. Mirrors `formats::pdf`'s fallback so the
/// serve path can honour `text_only` without consulting process globals.
fn pdf_text_only(bytes: &[u8]) -> Result<String, ConvertError> {
    let result = pdf_inspector::process_pdf_mem(bytes).map_err(map_pdf_error)?;
    if !result.pages_needing_ocr.is_empty() {
        // Detection samples content streams and over-reports short or
        // image-heavy text pages; extraction knows which of them yielded none.
        let flagged: Vec<u32> = result.pages_needing_ocr.iter().map(|page| page - 1).collect();
        let pages = pdf_inspector::extract_pages_markdown_mem(bytes, Some(&flagged))
            .map_err(map_pdf_error)?
            .pages_needing_ocr;
        if !pages.is_empty() {
            return Err(ConvertError::NeedsOcr { pages, page_count: result.page_count });
        }
    }
    if result.has_encoding_issues {
        log::warn!("broken font encodings detected; extracted text may be garbled");
    }
    match result.markdown {
        Some(mut markdown) if !markdown.trim().is_empty() => {
            if !markdown.ends_with('\n') {
                markdown.push('\n');
            }
            Ok(markdown)
        }
        _ => Err(ConvertError::Unsupported(format!(
            "PDF has no extractable text ({:?}, {} pages)",
            result.pdf_type, result.page_count
        ))),
    }
}

fn map_pdf_error(error: pdf_inspector::PdfError) -> ConvertError {
    use pdf_inspector::PdfError;
    match error {
        PdfError::Encrypted => ConvertError::Encrypted,
        PdfError::Io(error) => ConvertError::Io(error),
        PdfError::NotAPdf(detail) => {
            ConvertError::Malformed { part: None, detail: format!("not a PDF: {detail}") }
        }
        PdfError::InvalidStructure => {
            ConvertError::Malformed { part: None, detail: "invalid PDF structure".to_string() }
        }
        PdfError::Parse(detail) => ConvertError::Malformed { part: None, detail },
    }
}

/// Converts a directory recursively, writing one Markdown file per input.
fn run_dir(
    input: &Path,
    out_root: &Path,
    options: &OcrOptions,
    ocr_on: bool,
) -> Result<(), RunError> {
    let mut files = Vec::new();
    collect_files(input, &mut files);
    if files.is_empty() {
        return Err(RunError::Usage(format!("{}: no supported files", input.display())));
    }
    // A batch of page captures is one document: assemble it as a whole so
    // running heads, folios and paragraphs across page breaks are handled.
    if files.len() > 1 && ocr_on && files.iter().all(|file| is_image(file)) {
        return run_image_batch(&files, input, out_root, options);
    }
    let mut first_error = None;
    for file in files {
        let relative = file.strip_prefix(input).unwrap_or(&file);
        let mut target = out_root.join(relative);
        target.set_extension("md");
        match convert_path(&file, options, ocr_on).and_then(|markdown| write_file(&target, &markdown))
        {
            Ok(()) => {}
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(RunError::Convert(contextual(&file, error)));
                }
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Keeps a directory batch running past a failing file but names it in the
/// final error.
fn contextual(path: &Path, error: ConvertError) -> ConvertError {
    match error {
        ConvertError::NeedsOcr { .. } => error,
        other => ConvertError::Unsupported(format!("{}: {other}", path.display())),
    }
}

/// OCRs every page capture and writes one Markdown file per input.
fn run_image_batch(
    files: &[PathBuf],
    input: &Path,
    out_root: &Path,
    options: &OcrOptions,
) -> Result<(), RunError> {
    let engine = ocr::engine::engine_for(options)
        .map_err(|error| RunError::Convert(ConvertError::Unsupported(error.to_string())))?;
    let mut pages = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        let (width, height, lines) = ocr::image::lines_for(engine.as_ref(), file, options)
            .map_err(|error| {
                RunError::Convert(ConvertError::Unsupported(format!(
                    "{}: {error}",
                    file.display()
                )))
            })?;
        pages.push(ocr::assemble::PageLines {
            number: index as u32 + 1,
            width: width as f32,
            height: height as f32,
            lines,
        });
    }
    let assembled = ocr::assemble::assemble(&pages);
    for (number, markdown) in assembled {
        let Some(file) = files.get(number as usize - 1) else {
            continue;
        };
        let relative = file.strip_prefix(input).unwrap_or(file);
        let mut target = out_root.join(relative);
        target.set_extension("md");
        write_file(&target, &markdown)?;
    }
    Ok(())
}

pub(crate) fn write_file(path: &Path, markdown: &str) -> Result<(), ConvertError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, markdown)?;
    Ok(())
}

/// Exit code/cli code for a conversion failure.
pub(crate) fn error_code(error: &ConvertError) -> u8 {
    match error {
        ConvertError::NeedsOcr { .. } => 3,
        _ => 1,
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    }
}

pub(crate) fn is_ofd(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("ofd"))
}

pub(crate) fn is_image(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|value| value.to_str())
            .map(|value| value.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "bmp" | "tif" | "tiff" | "webp")
    )
}

pub(crate) fn supported(path: &Path) -> bool {
    is_image(path) || Format::from_path(path).is_some()
}

pub(crate) fn collect_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_files(&path, out);
        } else if file_type.is_file() && supported(&path) {
            out.push(path);
        }
    }
}