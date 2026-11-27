//! `anydoc` command line: file / directory (recursive) / stdin conversion.
//!
//! The batch contract is what `ocrscan` drives: a directory of page captures in,
//! one Markdown file per input with the same stem out.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;

use anydoc::ocr::{self, Tier};
use anydoc::{ConvertError, Format};

/// Convert documents and images to GitHub-Flavored Markdown.
#[derive(Debug, Parser)]
#[command(name = "anydoc", version, about)]
struct Args {
    /// Input file, directory (recursive), or `-` for stdin.
    input: String,

    /// Output file, or directory for a batch input.
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// OCR model tier.
    #[arg(long, default_value = "small", value_parser = parse_tier)]
    ocr_tier: Tier,

    /// Worker threads; 0 uses every logical core.
    #[arg(long)]
    threads: Option<usize>,

    /// Output format (only `md` today).
    #[arg(long, default_value = "md", value_parser = parse_format)]
    format: String,

    /// Never run OCR; PDFs with image-only pages then fail with exit code 3.
    #[arg(long)]
    text_only: bool,

    /// Model directory override.
    #[arg(long)]
    models_dir: Option<PathBuf>,
}

fn parse_tier(value: &str) -> Result<Tier, String> {
    Tier::parse(value).ok_or_else(|| format!("unknown tier `{value}` (tiny|small|medium)"))
}

fn parse_format(value: &str) -> Result<String, String> {
    if value.eq_ignore_ascii_case("md") {
        Ok("md".to_string())
    } else {
        Err(format!("unsupported format `{value}` (only md)"))
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    let _ = log::set_logger(&LOGGER).map(|()| log::set_max_level(log::LevelFilter::Warn));
    if args.text_only {
        // SAFETY: single-threaded at this point, before any engine starts.
        unsafe { std::env::set_var("ANYDOC_OCR", "off") };
    }
    if let Some(dir) = &args.models_dir {
        unsafe { std::env::set_var("ANYDOC_MODELS", dir) };
    }
    if std::env::var_os("PDFIUM_LIB_PATH").is_none() {
        for candidate in [
            "/usr/lib/ocrscan/lib/libpdfium.so",
            "./lib/libpdfium.so",
        ] {
            if Path::new(candidate).is_file() {
                unsafe { std::env::set_var("PDFIUM_LIB_PATH", candidate) };
                break;
            }
        }
    }

    let mut options = ocr::OcrOptions::from_env();
    options.tier = args.ocr_tier;
    if let Some(threads) = args.threads {
        options.threads = threads;
    }

    if args.input == "-" {
        return run_stdin(args.output.as_deref());
    }

    let input = PathBuf::from(&args.input);
    if input.is_dir() {
        run_dir(&input, args.output.as_deref(), &options)
    } else if input.is_file() {
        run_file(&input, args.output.as_deref(), &options)
    } else {
        eprintln!("anydoc: {}: no such file or directory", input.display());
        ExitCode::from(2)
    }
}

fn run_stdin(output: Option<&Path>) -> ExitCode {
    let mut bytes = Vec::new();
    if let Err(error) = std::io::stdin().read_to_end(&mut bytes) {
        eprintln!("anydoc: reading stdin: {error}");
        return ExitCode::from(1);
    }
    match anydoc::to_markdown_bytes(&bytes, None) {
        Ok(markdown) => match output {
            Some(path) => write_file(path, &markdown),
            None => {
                print!("{markdown}");
                ExitCode::SUCCESS
            }
        },
        Err(error) => report(error),
    }
}

fn run_file(input: &Path, output: Option<&Path>, options: &ocr::OcrOptions) -> ExitCode {
    match convert(input, options) {
        Ok(markdown) => match output {
            Some(path) => write_file(path, &markdown),
            None => {
                print!("{markdown}");
                ExitCode::SUCCESS
            }
        },
        Err(error) => report(error),
    }
}

fn run_dir(input: &Path, output: Option<&Path>, options: &ocr::OcrOptions) -> ExitCode {
    let out_root = output.unwrap_or_else(|| Path::new("."));
    let mut files = Vec::new();
    collect_files(input, &mut files);
    if files.is_empty() {
        eprintln!("anydoc: {}: no supported files", input.display());
        return ExitCode::from(2);
    }
    // A batch of page captures is one document: assemble it as a whole so
    // running heads, folios and paragraphs across page breaks are handled.
    if files.len() > 1 && ocr::enabled() && files.iter().all(|file| is_image(file)) {
        return run_image_batch(&files, input, out_root, options);
    }
    let mut worst = 0u8;
    for file in files {
        let relative = file.strip_prefix(input).unwrap_or(&file);
        let mut target = out_root.join(relative);
        target.set_extension("md");
        if let Some(parent) = target.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                eprintln!("anydoc: {}: {error}", parent.display());
                worst = worst.max(1);
                continue;
            }
        }
        match convert(&file, options) {
            Ok(markdown) => {
                if let Err(error) = std::fs::write(&target, markdown) {
                    eprintln!("anydoc: {}: {error}", target.display());
                    worst = worst.max(1);
                }
            }
            Err(error) => {
                let code = error_code(&error);
                eprintln!("anydoc: {}: {error}", file.display());
                worst = worst.max(code);
            }
        }
    }
    ExitCode::from(worst)
}

/// OCRs every page capture and writes one Markdown file per input.
fn run_image_batch(
    files: &[PathBuf],
    input: &Path,
    out_root: &Path,
    options: &ocr::OcrOptions,
) -> ExitCode {
    let engine = match ocr::engine::engine_for(options) {
        Ok(engine) => engine,
        Err(error) => {
            eprintln!("anydoc: {error}");
            return ExitCode::from(1);
        }
    };
    let mut pages = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        match ocr::image::lines_for(engine.as_ref(), file, options) {
            Ok((width, height, lines)) => pages.push(ocr::assemble::PageLines {
                number: index as u32 + 1,
                width: width as f32,
                height: height as f32,
                lines,
            }),
            Err(error) => {
                eprintln!("anydoc: {}: {error}", file.display());
                return ExitCode::from(1);
            }
        }
    }
    let assembled = ocr::assemble::assemble(&pages);
    let mut worst = 0u8;
    for (number, markdown) in assembled {
        let Some(file) = files.get(number as usize - 1) else {
            continue;
        };
        let relative = file.strip_prefix(input).unwrap_or(file);
        let mut target = out_root.join(relative);
        target.set_extension("md");
        if let Some(parent) = target.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                eprintln!("anydoc: {}: {error}", parent.display());
                worst = worst.max(1);
                continue;
            }
        }
        if let Err(error) = std::fs::write(&target, markdown) {
            eprintln!("anydoc: {}: {error}", target.display());
            worst = worst.max(1);
        }
    }
    ExitCode::from(worst)
}

fn convert(path: &Path, options: &ocr::OcrOptions) -> Result<String, ConvertError> {
    if is_ofd(path) && ocr::enabled() {
        return ocr::ofd::to_markdown(path, options)
            .map_err(|error| ConvertError::Unsupported(error.to_string()));
    }
    if is_image(path) && ocr::enabled() {
        return ocr::image::to_markdown(path, options).map_err(|error| {
            ConvertError::Unsupported(error.to_string())
        });
    }
    anydoc::to_markdown(path)
}

fn write_file(path: &Path, markdown: &str) -> ExitCode {
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            eprintln!("anydoc: {}: {error}", parent.display());
            return ExitCode::from(1);
        }
    }
    match std::fs::write(path, markdown) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("anydoc: {}: {error}", path.display());
            ExitCode::from(1)
        }
    }
}

fn report(error: ConvertError) -> ExitCode {
    eprintln!("anydoc: {error}");
    ExitCode::from(error_code(&error))
}

/// Minimal stderr logger: warnings/errors only, no extra dependency.
struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("anydoc {}: {}", record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

static LOGGER: StderrLogger = StderrLogger;

fn error_code(error: &ConvertError) -> u8 {
    match error {
        ConvertError::NeedsOcr { .. } => 3,
        _ => 1,
    }
}

fn is_ofd(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("ofd"))
}

fn is_image(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|value| value.to_str())
            .map(|value| value.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "bmp" | "tif" | "tiff" | "webp")
    )
}

fn supported(path: &Path) -> bool {
    is_image(path) || Format::from_path(path).is_some()
}

fn collect_files(root: &Path, out: &mut Vec<PathBuf>) {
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