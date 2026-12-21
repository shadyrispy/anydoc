//! Self-check for the `lw-ppocr` feature: OCR one PPM page through the same
//! engine path the CLI/serve use.
//!
//! ANYDOC_LW_PPOCR_LIB=/path/to/liblw_anydoc.so \
//! ANYDOC_LW_PPOCR_MODELS=/path/to/models \
//! cargo run --features lw-ppocr --example lw_smoke -- <tier> <page.ppm>
//!
//! `ANYDOC_LW_PPOCR_MODELS` must contain (per tier or at its root) `det.onnx`,
//! `rec.onnx`, an optional `cls.onnx`, and `ppocr_keys.txt`/`dict.txt`.

use std::path::PathBuf;
use std::time::Instant;

use anydoc::ocr::engine;
use anydoc::ocr::{EngineChoice, LocalOcr, OcrOptions, Tier};

fn main() {
    let mut args = std::env::args().skip(1);
    let tier = Tier::parse(&args.next().expect("tier")).expect("tier");
    let page = PathBuf::from(args.next().expect("page.ppm"));
    let (width, height, rgb) = read_ppm(&page);
    let options = OcrOptions {
        tier,
        engine: EngineChoice::LwPpocr,
        threads: 4,
        models_dir: std::env::var_os("ANYDOC_LW_PPOCR_MODELS").map(PathBuf::from),
        ..OcrOptions::default()
    };
    let ocr: std::sync::Arc<dyn LocalOcr> = engine::engine_for(&options).expect("lw engine");
    let started = Instant::now();
    let lines = ocr.recognize_rgb(width, height, &rgb).expect("ocr");
    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
    println!("{} {}x{} lines={} {:.0}ms", ocr.model(), width, height, lines.len(), elapsed);
    for line in lines.iter().take(3) {
        println!("  [{:.3}] {}", line.confidence, line.text);
    }
}

fn read_ppm(path: &std::path::Path) -> (u32, u32, Vec<u8>) {
    let bytes = std::fs::read(path).expect("read PPM");
    let mut fields = Vec::new();
    let mut cursor = 0;
    while fields.len() < 4 {
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if bytes[cursor] == b'#' {
            while bytes[cursor] != b'\n' {
                cursor += 1;
            }
            continue;
        }
        let start = cursor;
        while !bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        fields.push(&bytes[start..cursor]);
    }
    assert_eq!(fields[0], b"P6");
    let width: u32 = std::str::from_utf8(fields[1]).unwrap().parse().unwrap();
    let height: u32 = std::str::from_utf8(fields[2]).unwrap().parse().unwrap();
    (width, height, bytes[cursor + 1..].to_vec())
}
