//! `anydoc` command line: file / directory (recursive) / stdin conversion.
//!
//! The batch contract is what `ocrscan` drives: a directory of page captures in,
//! one Markdown file per input with the same stem out. `--serve` turns the same
//! conversion path into a persistent worker.

mod serve;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{CommandFactory, Parser};

use anydoc::ConvertError;
use anydoc::ocr::{self, EngineChoice, Tier};

/// Convert documents and images to GitHub-Flavored Markdown.
#[derive(Debug, Parser)]
#[command(name = "anydoc", version, about)]
struct Args {
    /// Input file, directory (recursive), or `-` for stdin.
    input: Option<String>,

    /// Output file, or directory for a batch input.
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// OCR model tier (default tiny; `--ocr-tier small` for the larger pair).
    #[arg(long, default_value = "tiny", value_parser = parse_tier)]
    ocr_tier: Tier,

    /// DPI for rendering PDF pages that need OCR (default 150). Raise it to
    /// 300 for small CJK punctuation such as `、` in headings; the strict
    /// batch uses it as an explicit option rather than changing the default.
    #[arg(long = "ocr-dpi", value_name = "DPI", value_parser = parse_dpi)]
    ocr_dpi: Option<f32>,

    /// OCR engine: qppocr (default), mnn, or auto (MNN when available).
    #[arg(long = "engine", value_parser = parse_engine)]
    ocr_engine: Option<EngineChoice>,

    /// Worker threads; 0 uses every logical core.
    #[arg(long)]
    threads: Option<usize>,

    /// Independent MNN recognition engines; 0/default = one per core, capped
    /// at 8; an explicit N is capped at the logical core count.
    #[arg(long = "mnn-engines")]
    mnn_engines: Option<usize>,

    /// Output format (only `md` today).
    #[arg(long, default_value = "md", value_parser = parse_format)]
    format: String,

    /// Keep repeated running heads/footers and diagonal watermarks instead of
    /// stripping them. Applies to PDF, OFD and image inputs alike; page
    /// numbers are still removed unless `--no-strip-page-numbers` is given.
    #[arg(long)]
    keep_furniture: bool,

    /// Keep every page/column break as a paragraph boundary instead of
    /// merging a paragraph that continues on the next page. Merging is on by
    /// default; `ANYDOC_MERGE_CROSS_PAGE=off` is equivalent.
    #[arg(long)]
    no_merge_cross_page: bool,

    /// Strip standalone page-number lines (default). Position, format and a
    /// cross-page sequence must all agree, so body years/amounts/clause
    /// numbers are kept.
    #[arg(long = "strip-page-numbers", overrides_with = "no_strip_page_numbers")]
    strip_page_numbers: bool,

    /// Keep standalone page-number lines. Other running heads/footers are
    /// still stripped unless `--keep-furniture` is also given.
    #[arg(long = "no-strip-page-numbers", overrides_with = "strip_page_numbers")]
    no_strip_page_numbers: bool,

    /// Never run OCR; PDFs with image-only pages and image inputs then fail
    /// with exit code 3.
    #[arg(long)]
    text_only: bool,

    /// Log per-page OCR stage timings to stderr (`--serve` also accepts a
    /// per-request `"timings": true`).
    #[arg(long)]
    timing: bool,

    /// Model directory override.
    #[arg(long)]
    models_dir: Option<PathBuf>,

    /// Persistent worker: newline-delimited JSON requests on stdin, one JSON
    /// response per line on stdout, reusing the loaded OCR engines.
    #[arg(long)]
    serve: bool,
}

fn parse_tier(value: &str) -> Result<Tier, String> {
    Tier::parse(value).ok_or_else(|| format!("unknown tier `{value}` (tiny|small|medium)"))
}

fn parse_dpi(value: &str) -> Result<f32, String> {
    let dpi: f32 = value.parse().map_err(|_| format!("`{value}` is not a number"))?;
    if (50.0..=1200.0).contains(&dpi) {
        Ok(dpi)
    } else {
        Err(format!("DPI must be between 50 and 1200"))
    }
}

fn parse_engine(value: &str) -> Result<EngineChoice, String> {
    EngineChoice::parse(value).ok_or_else(|| format!("unknown engine `{value}` (auto|mnn|qppocr)"))
}

fn parse_format(value: &str) -> Result<String, String> {
    if value.eq_ignore_ascii_case("md") {
        Ok("md".to_string())
    } else {
        Err(format!("unsupported format `{value}` (only md)"))
    }
}

fn main() -> ExitCode {
    // 安装脚本用单行 `--version` 比较"机器上已有的 anydoc"与介质里的版本；
    // 构建号（ANYDOC_BUILD_ID）只由 `--serve` 的 hello.build 暴露。
    if std::env::args().skip(1).any(|a| a == "--version" || a == "-V") {
        println!("anydoc {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let args = Args::parse();
    // Info level so engine selection ("OCR engine: ...") is visible in logs.
    let _ = log::set_logger(&LOGGER).map(|()| log::set_max_level(log::LevelFilter::Info));
    if let Some(dir) = &args.models_dir {
        unsafe { std::env::set_var("ANYDOC_MODELS", dir) };
    }
    if std::env::var_os("PDFIUM_LIB_PATH").is_none() {
        for candidate in [
            // librapture deb 布局（私有 so 按 FHS 放包的 lib 目录）
            "/usr/lib/librapture/libpdfium.so",
            // ocrscan deb 旧布局，兼容
            "/usr/lib/ocrscan/lib/libpdfium.so",
            "./lib/libpdfium.so",
        ] {
            if Path::new(candidate).is_file() {
                unsafe { std::env::set_var("PDFIUM_LIB_PATH", candidate) };
                break;
            }
        }
    }

    // The flag wins; otherwise `ANYDOC_ENGINE`, whose default is `qppocr`.
    let engine = args.ocr_engine.unwrap_or_else(|| ocr::OcrOptions::from_env().engine);

    if args.timing {
        // SAFETY: single-threaded at this point, before any engine starts.
        // `OcrOptions::from_env` turns this into `options.timing`.
        unsafe { std::env::set_var("ANYDOC_TIMING", "1") };
    }

    if args.serve {
        return serve::run(args.models_dir.clone(), engine);
    }

    if args.text_only {
        // SAFETY: single-threaded at this point, before any engine starts.
        unsafe { std::env::set_var("ANYDOC_OCR", "off") };
    }

    let Some(input) = args.input.clone() else {
        let mut command = Args::command();
        let error = command.error(
            clap::error::ErrorKind::MissingRequiredArgument,
            "the following required argument was not provided: <INPUT>",
        );
        let _ = error.print();
        return ExitCode::from(2);
    };

    if input == "-" {
        return run_stdin(args.output.as_deref());
    }

    let input = PathBuf::from(input);
    let strip_page_numbers = if args.no_strip_page_numbers {
        false
    } else if args.strip_page_numbers {
        true
    } else {
        ocr::OcrOptions::from_env().strip_page_numbers
    };
    let request = serve::ServeRequest {
        input: input.clone(),
        output: args.output.clone().unwrap_or_else(|| PathBuf::from(".")),
        tier: args.ocr_tier,
        engine,
        // Preserve the existing env fallback when the flag is absent.
        threads: args.threads.unwrap_or_else(|| ocr::OcrOptions::from_env().threads),
        mnn_parallel: args.mnn_engines.or_else(|| ocr::OcrOptions::from_env().mnn_parallel),
        keep_furniture: args.keep_furniture,
        no_merge_cross_page: args.no_merge_cross_page,
        keep_page_numbers: !strip_page_numbers,
        text_only: args.text_only,
        timing: args.timing,
        models_dir: args.models_dir.clone(),
        // An explicit --ocr-dpi overrides ANYDOC_DPI; otherwise keep the
        // environment/default so existing batch scripts are unchanged.
        dpi: args.ocr_dpi,
        // 一次性 CLI 不导出附件：目录批处理语义下附件目录无从约定，
        // 保持现有 alt-only 行为。
        attachments: None,
    };

    if input.is_dir() {
        // Markdown goes to files; keep stdout for logs only so buffered MNN
        // diagnostics cannot land in a consumer's pipe.
        let _silenced = serve::response_writer();
        match serve::run_one(&request) {
            Ok(_) => ExitCode::SUCCESS,
            Err(error) => report_run(error),
        }
    } else if input.is_file() {
        if args.output.is_some() {
            let _silenced = serve::response_writer();
            match serve::run_one(&request) {
                Ok(_) => ExitCode::SUCCESS,
                Err(error) => report_run(error),
            }
        } else {
            // Redirect fd 1 before the engine loads, then write Markdown
            // through the saved duplicate; MNN's printf (and its libc buffer
            // flush) then reaches stderr only.
            let mut stdout = serve::response_writer();
            let options = serve::options_for(&request);
            match serve::convert_path(&input, &options, !args.text_only) {
                Ok(markdown) => {
                    if std::io::Write::write_all(&mut stdout, markdown.as_bytes()).is_err() {
                        return ExitCode::from(1);
                    }
                    ExitCode::SUCCESS
                }
                Err(error) => report(error),
            }
        }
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
    // Markdown goes to stdout unless -o was given. When it does, isolate fd 1
    // before conversion so OCR libraries that print diagnostics cannot corrupt
    // the Markdown stream.
    let mut stdout = (output.is_none()).then(serve::response_writer);
    let converted = anydoc::to_markdown_bytes(&bytes, None);
    match converted {
        Ok(markdown) => match output {
            Some(path) => match serve::write_file(path, &markdown) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => report(error),
            },
            None => {
                let mut writer = stdout.take().expect("stdout writer");
                if std::io::Write::write_all(&mut writer, markdown.as_bytes()).is_err() {
                    return ExitCode::from(1);
                }
                ExitCode::SUCCESS
            }
        },
        Err(error) => report(error),
    }
}

fn report(error: ConvertError) -> ExitCode {
    eprintln!("anydoc: {error}");
    ExitCode::from(serve::error_code(&error))
}

fn report_run(error: serve::RunError) -> ExitCode {
    eprintln!("anydoc: {error}");
    ExitCode::from(error.code())
}

/// Minimal stderr logger: warnings/errors only, no extra dependency.
struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("anydoc {}: {}", record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

static LOGGER: StderrLogger = StderrLogger;
