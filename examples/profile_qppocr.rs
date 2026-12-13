//! Stage-level qppocr profiler for the MNN follow-up.
//!
//! Uses qppocr's own `Timings` and input-size fields so the qppocr side needs
//! no guesswork. One CSV row per iteration; `--dump-text` writes the first
//! run's lines for output comparisons.
//!
//! ```sh
//! cargo run --release --example profile_qppocr -- \
//!   --models /tmp/engine/models --tier tiny --threads 4 --iters 3 \
//!   --out /tmp/qppocr.csv --dump-text /tmp/qppocr.txt /tmp/pages/native-1.png
//! ```
use std::io::Write;
use std::time::Instant;

use qppocr::{Engine, ModelSource, Tier};

fn main() {
    let mut args = std::env::args().skip(1);
    let mut models = String::new();
    let mut tier = Tier::Small;
    let mut threads = 4usize;
    let mut iters = 3usize;
    let mut out = String::new();
    let mut dump_text = None;
    let mut images = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--models" => models = args.next().expect("models dir"),
            "--tier" => {
                tier = match args.next().expect("tier").as_str() {
                    "tiny" => Tier::Tiny,
                    "small" => Tier::Small,
                    "medium" => Tier::Medium,
                    other => panic!("unknown tier {other}"),
                }
            }
            "--threads" => threads = args.next().expect("threads").parse().expect("number"),
            "--iters" => iters = args.next().expect("iters").parse().expect("number"),
            "--out" => out = args.next().expect("out file"),
            "--dump-text" => dump_text = Some(args.next().expect("text file")),
            other => images.push(other.to_string()),
        }
    }
    assert!(!models.is_empty() && !out.is_empty() && !images.is_empty());

    let (det_name, rec_name, dict_name) = match tier {
        Tier::Tiny => (
            "pp-ocrv6_tiny_det.onnx",
            "pp-ocrv6_tiny_rec.onnx",
            "ppocrv6_tiny_dict.txt",
        ),
        Tier::Small | Tier::Medium => (
            "pp-ocrv6_small_det.onnx",
            "pp-ocrv6_small_rec.onnx",
            "ppocrv6_dict.txt",
        ),
    };
    let root = std::path::Path::new(&models);
    let det = std::fs::read(root.join(det_name)).expect("det");
    let rec = std::fs::read(root.join(rec_name)).expect("rec");
    let dict = std::fs::read_to_string(root.join(dict_name)).expect("dict");
    let engine = Engine::builder()
        .tier(tier)
        .threads(threads)
        .verify_sha256(false)
        .build_with(ModelSource::Bytes {
            det,
            rec,
            cls: None,
            dict: Some(dict),
        })
        .expect("engine");

    let mut csv = std::fs::File::create(&out).expect("csv");
    writeln!(
        csv,
        "tier,page,iter,decode_ms,total_ms,det_pre_ms,det_infer_ms,det_post_ms,crop_ms,cls_ms,rec_pre_ms,rec_infer_ms,rec_post_ms,det_input_w,det_input_h,work_w,work_h,num_boxes,num_merged,num_lines,rec_in_w_max,rec_in_w_median"
    )
    .unwrap();
    let mut text_out = dump_text.map(|path| std::fs::File::create(path).expect("text"));

    for path in &images {
        let name = std::path::Path::new(path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let bytes = std::fs::read(path).expect("image");
        // Warm up model kernels, then measure decode + run per iteration.
        for _ in 0..1 {
            let img = qppocr::decode_bytes(&bytes).expect("decode");
            let _ = engine.run(&img).expect("warmup");
        }
        let mut dumped = false;
        for iter in 0..iters {
            let t0 = Instant::now();
            let img = qppocr::decode_bytes(&bytes).expect("decode");
            let decode_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let t0 = Instant::now();
            let result = engine.run(&img).expect("run");
            let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let t = &result.timings;
            let mut widths: Vec<i32> = result
                .lines
                .iter()
                .map(|line| line.rec_in_w)
                .filter(|w| *w > 0)
                .collect();
            widths.sort_unstable();
            let (wmax, wmed) = if widths.is_empty() {
                (0, 0)
            } else {
                (widths[widths.len() - 1], widths[widths.len() / 2])
            };
            writeln!(
                csv,
                "{tier:?},{name},{iter},{decode_ms:.2},{total_ms:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{},{},{},{},{},{},{},{wmax},{wmed}",
                t.det_pre_ms,
                t.det_infer_ms,
                t.det_post_ms,
                t.crop_ms,
                t.cls_ms,
                t.rec_pre_ms,
                t.rec_infer_ms,
                t.rec_post_ms,
                result.det_input_w,
                result.det_input_h,
                result.work_w,
                result.work_h,
                result.num_boxes,
                result.num_merged,
                result.lines.len(),
            )
            .unwrap();
            if let Some(file) = text_out.as_mut()
                && !dumped
            {
                for line in &result.lines {
                    writeln!(file, "{:.3}\t{}", line.confidence, line.text).unwrap();
                }
                dumped = true;
            }
            eprintln!(
                "qppocr {tier:?} {name} iter={iter} total={total_ms:.1}ms det_in={}x{} rec_w={}x{} boxes={} lines={}",
                result.det_input_w,
                result.det_input_h,
                wmax,
                48,
                result.num_boxes,
                result.lines.len()
            );
        }
    }
}
