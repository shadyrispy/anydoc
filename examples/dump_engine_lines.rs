//! Line-level OCR probe for engine comparison (qppocr vs MNN).
//!
//! Renders one PDF page through pdfium, runs the configured engine, and prints
//! every recognized line with its quad and confidence. Used to compare the two
//! backends page by page; no conversion logic lives here.
//!
//! ```sh
//! ANYDOC_MODELS=/path/models ANYDOC_MNN_LIB=/path/lib/libanydoc_mnn.so \
//! PDFIUM_LIB_PATH=/path/lib/libpdfium.so \
//! cargo run --release --features mnn --example dump_engine_lines -- \
//!   --engine mnn --tier small doc.pdf 3
//! ```
use anydoc::ocr::{self, EngineChoice, OcrOptions, Tier};
use firecrawl_pdfium::{Pdfium, RenderConfig};

fn main() {
    let mut args = std::env::args().skip(1);
    let mut engine = EngineChoice::Qppocr;
    let mut tier = Tier::Tiny;
    let mut threads = 0usize;
    let mut page_no = 1u32;
    let mut dpi = 150u32;
    let mut mnn_engines = None;
    let mut line_dump = false;
    let mut bench = 0usize;
    let mut path = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--engine" => {
                let value = args.next().expect("--engine needs a value");
                engine = EngineChoice::parse(&value).expect("engine auto|mnn|qppocr");
            }
            "--tier" => {
                let value = args.next().expect("--tier needs a value");
                tier = Tier::parse(&value).expect("tier tiny|small|medium");
            }
            "--threads" => {
                threads =
                    args.next().expect("--threads needs a value").parse().expect("threads number");
            }
            "--dpi" => {
                dpi = args.next().expect("--dpi needs a value").parse().expect("dpi number");
            }
            "--mnn-engines" => {
                mnn_engines = Some(
                    args.next()
                        .expect("--mnn-engines needs a value")
                        .parse()
                        .expect("engine count"),
                );
            }
            // Emit `LINE<TAB>index<TAB>text` for tools/eval.py instead of the
            // human-readable quad table.
            "--line-dump" => line_dump = true,
            "--bench" => {
                bench = args.next().expect("--bench needs a value").parse().expect("iterations");
            }
            other if path.is_none() => path = Some(other.to_string()),
            other => {
                page_no = other.parse().expect("page number");
            }
        }
    }
    let path = path.expect("usage: dump_engine_lines [options] <pdf> [page]");

    let mut options = OcrOptions::from_env();
    options.engine = engine;
    options.tier = tier;
    options.threads = threads;
    options.mnn_parallel = mnn_engines;
    let load_started = std::time::Instant::now();
    let engine = ocr::engine::engine_for(&options).expect("engine");
    let load_ms = load_started.elapsed().as_secs_f64() * 1000.0;
    eprintln!("engine={} tier={} threads={}", engine.model(), tier, threads);

    // Raster page captures skip pdfium entirely.
    if !path.to_ascii_lowercase().ends_with(".pdf") {
        let bytes = std::fs::read(&path).expect("read image");
        if bench > 0 {
            let mut times = Vec::with_capacity(bench);
            for _ in 0..bench {
                let started = std::time::Instant::now();
                let lines = engine.recognize(&bytes).expect("ocr");
                assert!(!lines.is_empty(), "page produced no lines");
                times.push(started.elapsed().as_secs_f64() * 1000.0);
            }
            times.sort_by(f64::total_cmp);
            println!(
                "BENCH engine={} tier={} iters={} load_ms={:.1} median_ms={:.1} min_ms={:.1} rss_kb={}",
                engine.model(),
                tier,
                bench,
                load_ms,
                times[times.len() / 2],
                times[0],
                peak_rss_kb(),
            );
            return;
        }
        let (width, height, lines) =
            ocr::image::lines_for(engine.as_ref(), std::path::Path::new(&path), &options)
                .expect("ocr");
        if line_dump {
            for (index, line) in lines.iter().enumerate() {
                println!("LINE\t{index}\t{}", line.text);
            }
        } else {
            println!(
                "// {} {width}x{height} engine={} lines={}",
                path,
                engine.model(),
                lines.len()
            );
            for line in &lines {
                let [tl, tr, br, _bl] = line.quad;
                println!("  y={:6.1} | {}", tl[1], line.text);
                let _ = (tr, br);
            }
        }
        return;
    }
    let pdfium = Pdfium::load().expect("pdfium");
    let document =
        pdfium.load_document(std::fs::read(&path).expect("read pdf"), None).expect("document");
    let page = document.page((page_no - 1) as usize).expect("page in range");
    let config = RenderConfig::new().dpi(dpi as f32).max_output_bytes(192 << 20);
    let rendered = page.render(&config).expect("render");
    let (width, height) = (rendered.width(), rendered.height());
    let rgb = to_rgb(rendered.pixels(), rendered.stride(), width, height, rendered.format());
    let lines = engine.recognize_rgb(width, height, &rgb).expect("ocr");
    println!(
        "// page {page_no} {width}x{height} dpi={dpi} engine={} lines={}",
        engine.model(),
        lines.len()
    );
    if line_dump {
        for (index, line) in lines.iter().enumerate() {
            println!("LINE\t{index}\t{}", line.text);
        }
        return;
    }
    for line in &lines {
        let [tl, tr, br, _bl] = line.quad;
        println!(
            "  y={:6.1} x={:6.1}..{:6.1} h={:5.1} conf={:.3} | {}",
            tl[1],
            tl[0],
            tr[0],
            br[1] - tl[1],
            line.confidence,
            line.text
        );
    }
}

/// Peak resident set size in KiB on Linux (`VmHWM`); 0 elsewhere.
fn peak_rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .and_then(|line| line.split_whitespace().nth(1).map(str::to_owned))
        })
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

/// BGRA/BGR/Gray → RGB（与 src/ocr/pdf.rs 的 to_rgb 同逻辑，探针独立副本）。
fn to_rgb(
    pixels: &[u8],
    stride: usize,
    width: u32,
    height: u32,
    format: firecrawl_pdfium::PixelFormat,
) -> Vec<u8> {
    let width = width as usize;
    let height = height as usize;
    let mut out = Vec::with_capacity(width * height * 3);
    match format {
        firecrawl_pdfium::PixelFormat::Bgra8 | firecrawl_pdfium::PixelFormat::Rgba8 => {
            let bgra = matches!(format, firecrawl_pdfium::PixelFormat::Bgra8);
            for row in 0..height {
                let line = &pixels[row * stride..row * stride + width * 4];
                for chunk in line.as_chunks::<4>().0 {
                    let (r, b) = if bgra { (chunk[2], chunk[0]) } else { (chunk[0], chunk[2]) };
                    out.extend_from_slice(&[r, chunk[1], b]);
                }
            }
        }
        firecrawl_pdfium::PixelFormat::Bgr8 => {
            for row in 0..height {
                let line = &pixels[row * stride..row * stride + width * 3];
                for chunk in line.as_chunks::<3>().0 {
                    out.extend_from_slice(&[chunk[2], chunk[1], chunk[0]]);
                }
            }
        }
        firecrawl_pdfium::PixelFormat::Gray8 => {
            for row in 0..height {
                for &value in &pixels[row * stride..row * stride + width] {
                    out.extend_from_slice(&[value, value, value]);
                }
            }
        }
        _ => out.resize(width * height * 3, 0),
    }
    out
}
