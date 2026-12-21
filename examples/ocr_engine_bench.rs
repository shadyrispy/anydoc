//! Engine-level OCR benchmark on PPM pages: same input format lw.PPOCR.C's
//! own benchmark uses, so both engines can be timed without container
//! rendering in the measurement.
//!
//! Usage: ocr_engine_bench <engine> <models-dir> <tier> <threads> <iterations> <pages.ppm...>
//!
//! `engine` is `qppocr`, `mnn`, or `lw`. `ANYDOC_MNN_ENGINES` sets the MNN
//! row-parallel engine count. Prints one JSON line: per-page median
//! milliseconds, mean, line count, user+sys CPU and the process high-water RSS.

use std::path::PathBuf;
use std::time::Instant;

use anydoc::ocr::engine;
use anydoc::ocr::{EngineChoice, LocalOcr, OcrOptions, Tier};

fn main() {
    let mut args = std::env::args().skip(1);
    let engine_name = args.next().expect("engine");
    let engine_choice = match engine_name.as_str() {
        "qppocr" => EngineChoice::Qppocr,
        "mnn" => EngineChoice::Mnn,
        "lw" => EngineChoice::LwPpocr,
        other => panic!("unknown engine {other}"),
    };
    let models_dir = PathBuf::from(args.next().expect("models-dir"));
    let tier = Tier::parse(&args.next().expect("tier")).expect("tier");
    let threads: usize = args.next().expect("threads").parse().expect("threads");
    let iterations: usize = args.next().expect("iterations").parse().expect("iterations");
    let pages: Vec<PathBuf> = args.map(PathBuf::from).collect();
    assert!(!pages.is_empty(), "no pages");

    let options = OcrOptions {
        tier,
        engine: engine_choice,
        threads,
        models_dir: Some(models_dir),
        mnn_parallel: std::env::var("ANYDOC_MNN_ENGINES").ok().and_then(|value| value.parse().ok()),
        ..OcrOptions::default()
    };
    let ocr: std::sync::Arc<dyn LocalOcr> = engine::engine_for(&options).expect("engine");
    let decoded: Vec<(u32, u32, Vec<u8>)> = pages.iter().map(|path| read_ppm(path)).collect();

    let cpu_ticks = |what: &str| -> u64 {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        let tail = stat.rsplit(')').next().unwrap_or("").trim();
        let fields: Vec<&str> = tail.split_whitespace().collect();
        match what {
            "user" => fields.get(11).and_then(|v| v.parse().ok()).unwrap_or(0),
            _ => fields.get(12).and_then(|v| v.parse().ok()).unwrap_or(0),
        }
    };

    // One warmup pass over every page, then timed rounds.
    for (width, height, rgb) in &decoded {
        ocr.recognize_rgb(*width, *height, rgb).expect("warmup");
    }
    let (cpu_user_start, cpu_sys_start) = (cpu_ticks("user"), cpu_ticks("sys"));
    let mut timings: Vec<Vec<f64>> = vec![Vec::with_capacity(iterations); decoded.len()];
    let mut lines = 0;
    for _ in 0..iterations {
        for (index, (width, height, rgb)) in decoded.iter().enumerate() {
            let started = Instant::now();
            let recognized = ocr.recognize_rgb(*width, *height, rgb).expect("ocr");
            timings[index].push(started.elapsed().as_secs_f64() * 1000.0);
            lines = recognized.len();
        }
    }

    let medians: Vec<f64> = timings
        .iter_mut()
        .map(|values| {
            values.sort_by(f64::total_cmp);
            values[values.len() / 2]
        })
        .collect();
    let mean = medians.iter().sum::<f64>() / medians.len() as f64;
    let (cpu_user, cpu_sys) = (cpu_ticks("user") - cpu_user_start, cpu_ticks("sys") - cpu_sys_start);
    let peak_kb = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .and_then(|line| line.split_whitespace().nth(1).map(str::to_string))
        })
        .unwrap_or_else(|| "0".to_string());
    println!(
        "{{\"engine\":\"{}\",\"tier\":\"{}\",\"pages\":{},\"threads\":{},\"iterations\":{},\"median_ms\":[{}],\"mean_ms\":{:.3},\"lines_last_page\":{},\"cpu_user_ticks\":{},\"cpu_sys_ticks\":{},\"clock_ticks_per_s\":100,\"peak_rss_kb\":{}}}",
        ocr.model(),
        tier.as_str(),
        decoded.len(),
        threads,
        iterations,
        medians.iter().map(|value| format!("{value:.3}")).collect::<Vec<_>>().join(","),
        mean,
        lines,
        cpu_user,
        cpu_sys,
        peak_kb
    );
}

/// Minimal binary PPM (P6, maxval 255) reader.
fn read_ppm(path: &std::path::Path) -> (u32, u32, Vec<u8>) {
    let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let mut fields = Vec::new();
    let mut cursor = 0;
    while fields.len() < 4 {
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor < bytes.len() && bytes[cursor] == b'#' {
            while cursor < bytes.len() && bytes[cursor] != b'\n' {
                cursor += 1;
            }
            continue;
        }
        let start = cursor;
        while cursor < bytes.len() && !bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        fields.push(&bytes[start..cursor]);
    }
    assert_eq!(fields[0], b"P6", "only binary PPM is supported");
    let width: u32 = std::str::from_utf8(fields[1]).unwrap().parse().unwrap();
    let height: u32 = std::str::from_utf8(fields[2]).unwrap().parse().unwrap();
    assert_eq!(fields[3], b"255", "only 8-bit PPM is supported");
    cursor += 1;
    let expected = width as usize * height as usize * 3;
    let pixels = bytes[cursor..].to_vec();
    assert!(pixels.len() >= expected, "{}: short PPM payload", path.display());
    (width, height, pixels)
}
