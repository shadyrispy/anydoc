//! `--serve` mode: a persistent worker that keeps the OCR engines loaded.
//!
//! The protocol is one JSON request per stdin line and one JSON response per
//! stdout line (flushed immediately):
//!
//! ```text
//! {"id":"j1","input":"/abs/path","output":"/abs/path","tier":"small","threads":4,"text_only":false}
//! {"id":"j1","ok":true,"code":0,"out":"/abs/path.md","message":null,"elapsed_ms":1234,"load_ms":3100}
//! ```
//!
//! `elapsed_ms` is the conversion wall time; `load_ms` is present only when
//! this request also built the cached engine (the first request for a
//! tier/models-dir/threads combination), so a warm request's `elapsed_ms`
//! excludes model loading.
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
    /// Directory for embedded images extracted from the document. `None`
    /// keeps the alt-only rendering (no files are written).
    pub attachments: Option<PathBuf>,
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
    #[serde(default)]
    attachments: Option<String>,
}

/// One response line.
#[derive(Debug, Serialize)]
struct Response {
    id: Option<String>,
    ok: bool,
    code: u8,
    out: Option<String>,
    message: Option<String>,
    /// Conversion wall time in milliseconds.
    elapsed_ms: u64,
    /// Model load paid by this request; omitted when the engine was already warm.
    #[serde(skip_serializing_if = "Option::is_none")]
    load_ms: Option<u64>,
}

impl Response {
    fn success(id: Option<String>, out: PathBuf, elapsed_ms: u64, load_ms: Option<u64>) -> Self {
        Self {
            id,
            ok: true,
            code: 0,
            out: Some(out.display().to_string()),
            message: None,
            elapsed_ms,
            load_ms,
        }
    }

    fn failure(id: Option<String>, code: u8, message: String) -> Self {
        Self {
            id,
            ok: false,
            code,
            out: None,
            message: Some(message),
            elapsed_ms: 0,
            load_ms: None,
        }
    }

    fn failure_timed(
        id: Option<String>,
        code: u8,
        message: String,
        elapsed_ms: u64,
        load_ms: Option<u64>,
    ) -> Self {
        Self { elapsed_ms, load_ms, ..Self::failure(id, code, message) }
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
    let attachments = raw.attachments.and_then(|value| {
        let value = value.trim().to_string();
        (!value.is_empty()).then(|| PathBuf::from(value))
    });
    let request = ServeRequest {
        input: PathBuf::from(input),
        output: PathBuf::from(output),
        tier,
        threads: raw.threads.unwrap_or(0),
        text_only: raw.text_only.unwrap_or(false),
        models_dir: models_dir.map(Path::to_path_buf),
        attachments,
    };
    // Build (or hit) the engine before timing the conversion, so a warm
    // request reports inference only and the first request reports its load.
    // Office/CSV inputs never OCR, so they must not pay a model load.
    let mut load_ms = None;
    if !request.text_only && may_use_ocr(&request.input) {
        let load_started = std::time::Instant::now();
        if let Ok(built) = ocr::engine::preload(&options_for(&request))
            && built {
                load_ms = Some(load_started.elapsed().as_millis() as u64);
            }
    }
    let started = std::time::Instant::now();
    let converted = std::panic::catch_unwind(AssertUnwindSafe(|| run_one(&request)));
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match converted {
        Ok(Ok(out)) => Response::success(id, out, elapsed_ms, load_ms),
        Ok(Err(error)) => {
            Response::failure_timed(id, error.code(), error.to_string(), elapsed_ms, load_ms)
        }
        Err(payload) => Response::failure_timed(
            id,
            1,
            format!("panic: {}", panic_message(&*payload)),
            elapsed_ms,
            load_ms,
        ),
    }
}

/// Whether this input can reach the OCR engine: page directories, PDFs, OFDs
/// and images. Office/CSV/text inputs never do, so preloading for them would
/// waste a model load.
fn may_use_ocr(input: &Path) -> bool {
    if input.is_dir() {
        return true;
    }
    let extension = input
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        extension.as_str(),
        "pdf" | "ofd" | "png" | "jpg" | "jpeg" | "bmp" | "gif" | "tif" | "tiff" | "webp"
    ) {
        return true;
    }
    // 无扩展名/罕见扩展名靠内容嗅探兜底：PDF 与 zip（OFD 可能改名 .zip）
    // 都会走到 OCR 管线，别让模型加载被记进 elapsed_ms 而不是 load_ms。
    match std::fs::File::open(input) {
        Ok(mut file) => {
            let mut magic = [0u8; 4];
            use std::io::Read as _;
            match file.read(&mut magic) {
                Ok(n) if n >= 4 => magic == *b"%PDF" || magic == *b"PK\x03\x04",
                _ => false,
            }
        }
        Err(_) => false,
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
        let target = target_for(request, &request.output);
        convert_one(&request.input, &target, &options, ocr_on, request.attachments.as_deref())?;
        Ok(target)
    }
}

/// Converts one file to `target`. With an attachments directory, embedded
/// images are written next to the output and referenced relatively.
fn convert_one(
    input: &Path,
    target: &Path,
    options: &OcrOptions,
    ocr_on: bool,
    attachments: Option<&Path>,
) -> Result<(), ConvertError> {
    if is_ofd(input) && ocr_on {
        let markdown =
            ocr::ofd::to_markdown(input, options).map_err(|error| {
                ConvertError::Unsupported(format!("{}: {}", input.display(), error))
            })?;
        return write_file(target, &markdown);
    }
    if is_image(input) {
        if ocr_on {
            let markdown = ocr::image::to_markdown(input, options)
                .map_err(|error| ConvertError::Unsupported(error.to_string()))?;
            return write_file(target, &markdown);
        }
        return Err(ConvertError::Unsupported(format!(
            "{}: image input needs OCR (text-only mode)",
            input.display()
        )));
    }

    let bytes = std::fs::read(input)?;
    let format = Format::from_bytes(&bytes).or_else(|| Format::from_path(input));
    let Some(format) = format else {
        return Err(ConvertError::Unsupported(format!(
            "unrecognized file content and extension: {}",
            input.display()
        )));
    };
    match format {
        Format::Pdf if ocr_on => match ocr::pdf::to_markdown_bytes(&bytes, options) {
            Ok(markdown) => return write_file(target, &markdown),
            Err(error) => {
                log::warn!("local OCR pipeline failed ({error}); using text-only extraction");
            }
        },
        Format::Pdf => return write_file(target, &formats_pdf_text_only(&bytes)?),
        // 内容嗅探出的 OFD（改名为 .zip 等）与按扩展名进来的 OFD 同路：
        // ocr_on 时图片页也要走 qppocr，不能落到纯库解析（图片只出 alt）。
        Format::Ofd if ocr_on => {
            let markdown =
                ocr::ofd::to_markdown(input, options).map_err(|error| {
                    ConvertError::Unsupported(format!("{}: {}", input.display(), error))
                })?;
            return write_file(target, &markdown);
        }
        // OFD without OCR still goes through the shared line layout; only its
        // image pages are dropped, as a PDF's are in text-only mode.
        Format::Ofd => {
            return write_file(target, &anydoc::to_markdown_bytes(&bytes, Some(Format::Ofd))?);
        }
        _ => {}
    }
    // Document-model formats: assets are only available here.
    let document = anydoc::to_document(&bytes, format)?;
    let markdown = match attachments {
        Some(dir) => {
            // Assets live beside the note, so `./附件/` resolves in Obsidian.
            let rel = target
                .parent()
                .and_then(|parent| dir.strip_prefix(parent).ok())
                .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|| dir.to_string_lossy().replace('\\', "/"));
            let (markdown, _) = anydoc::document_to_markdown_with_assets(&document, dir);
            link_assets(&markdown, &rel)
        }
        None => anydoc::document_to_markdown(&document),
    };
    write_file(target, &markdown)
}

/// Rewrites the written attachment file names into relative links under
/// `base` (the attachments directory relative to the note).
fn link_assets(markdown: &str, base: &str) -> String {
    markdown.replace("](image-", &format!("]({}/image-", base.trim_end_matches('/')))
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
        return ocr::ofd::to_markdown(path, options).map_err(|error| {
            ConvertError::Unsupported(format!("{}: {}", path.display(), error))
        });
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
                    Err(ocr_error) => {
                        log::warn!(
                            "local OCR pipeline failed ({ocr_error}); using text-only extraction"
                        );
                        // 双失败时保留 OCR 的原始错误（根因），不让纯文字
                        // 层的次生错误盖住它。
                        return formats_pdf_text_only(&bytes).map_err(|_| {
                            ConvertError::Unsupported(format!("{}: {}", path.display(), ocr_error))
                        });
                    }
                }
            }
            formats_pdf_text_only(&bytes)
        }
        // 内容嗅探出的 OFD（改名为 .zip 等）与按扩展名进来的 OFD 同路：
        // ocr_on 时图片页也要走 qppocr，不能落到纯库解析（图片只出 alt）。
        Some(Format::Ofd) if ocr_on => ocr::ofd::to_markdown(path, options).map_err(|error| {
            ConvertError::Unsupported(format!("{}: {}", path.display(), error))
        }),
        Some(format) => anydoc::to_markdown_bytes(&bytes, Some(format)),
        None => Err(ConvertError::Unsupported(format!(
            "unrecognized file content and extension: {}",
            path.display()
        ))),
    }
}

/// Text-layer-only PDF extraction, shared with the library path.
fn formats_pdf_text_only(bytes: &[u8]) -> Result<String, ConvertError> {
    anydoc::formats::pdf::to_markdown_text_only(bytes)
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
    let mut first_error: Option<(PathBuf, ConvertError)> = None;
    for (number, markdown) in assembled {
        let Some(file) = files.get(number as usize - 1) else {
            continue;
        };
        let relative = file.strip_prefix(input).unwrap_or(file);
        let mut target = out_root.join(relative);
        target.set_extension("md");
        // 与 run_dir 一致：一页写失败不吞掉后面的页，最后统一报第一处错误。
        if let Err(error) = write_file(&target, &markdown)
            && first_error.is_none() {
                first_error = Some((target, error));
            }
    }
    if let Some((path, error)) = first_error {
        return Err(RunError::Convert(ConvertError::Unsupported(format!(
            "{}: {error}",
            path.display()
        ))));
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
        Some("png" | "jpg" | "jpeg" | "bmp" | "gif" | "tif" | "tiff" | "webp")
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
    // 自然排序：按"数字段当数字"比较，10.jpg 排在 2.jpg 后面。纯字典序会把
    // 非零填充的页图（第三方直接扔进来的 1..10.png）拼成 1,10,2… 的顺序，
    // 跨页拼接/家具检测全错。ocrscan 自己零填充命名，不受影响。
    entries.sort_by(|a, b| natural_cmp(&a.file_name().to_string_lossy(), &b.file_name().to_string_lossy()));
    for entry in entries {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // macOS/Windows 的元数据（._*、.DS_Store、Thumbs.db）不是页面；
        // 隐藏目录（.git 等）也不该被递归扫描。否则一个 ._page.png 会让
        // 整个页面目录的批处理失败。
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name.eq_ignore_ascii_case("Thumbs.db") {
            continue;
        }
        if file_type.is_dir() {
            collect_files(&path, out);
        } else if file_type.is_file() && supported(&path) {
            out.push(path);
        }
    }
}

/// 数字段按数值比较的自然排序；其余字节逐位比较。
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    while !a.is_empty() && !b.is_empty() {
        let (a_digit, b_digit) = (a[0].is_ascii_digit(), b[0].is_ascii_digit());
        if a_digit && b_digit {
            let (na, rest_a) = split_digits(a);
            let (nb, rest_b) = split_digits(b);
            // 先按数值、再按长度（0012 vs 12）：两者都等值时退回字符串序，
            // 保证排序全序稳定。
            let ord = na.cmp(&nb).then(na.to_string().len().cmp(&nb.to_string().len())).then(rest_a.cmp(rest_b));
            if ord != Ordering::Equal {
                return ord;
            }
            a = rest_a;
            b = rest_b;
        } else {
            let ord = a[0].cmp(&b[0]);
            if ord != Ordering::Equal {
                return ord;
            }
            a = &a[1..];
            b = &b[1..];
        }
    }
    a.len().cmp(&b.len())
}

/// 拆出前导数字段，返回（数值, 余下字节）。
fn split_digits(bytes: &[u8]) -> (u64, &[u8]) {
    let end = bytes
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(bytes.len());
    let value = std::str::from_utf8(&bytes[..end])
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(u64::MAX);
    (value, &bytes[end..])
}
#[cfg(test)]
mod natural_order_tests {
    use super::natural_cmp;

    #[test]
    fn numeric_segments_sort_numerically() {
        let mut names = ["10.jpg", "2.jpg", "1.jpg"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["1.jpg", "2.jpg", "10.jpg"]);
    }

    #[test]
    fn mixed_digits_and_text_stay_ordered() {
        let mut names = ["page_10.png", "page_2.png", "page_back.png"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["page_2.png", "page_10.png", "page_back.png"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_files_skips_hidden_and_metadata_entries() {
        let dir = std::env::temp_dir().join(format!(
            "anydoc-collect-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for name in ["page-1.png", "._page-1.png", ".DS_Store", "Thumbs.db", "notes.txt"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::write(dir.join("sub/page-2.png"), b"x").unwrap();
        std::fs::write(dir.join("sub/.hidden.png"), b"x").unwrap();
        let mut out = Vec::new();
        collect_files(&dir, &mut out);
        let mut names: Vec<String> = out
            .iter()
            .map(|p| p.strip_prefix(&dir).unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["page-1.png", "sub/page-2.png"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
