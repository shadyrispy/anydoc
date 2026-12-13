//! Stage-level ocr-rs/MNN profiler for the follow-up investigation.
//!
//! Uses ocr-rs public models and preprocessing functions so the breakdown is
//! (a) decode, (b) det resize/normalize/forward/post, (c) crop,
//! (d) rec preprocess/forward/decode, (e) full engine + merge overhead.
//! `det.detect()` and `det.detect_and_crop()` are the measured anchors; the
//! sub-stage values are measured directly and the post/merge values are derived
//! by subtraction, so they are approximate.
//!
//! Params mirror the bridge defaults and can be overridden for regression
//! experiments. CSV goes to `--out`; MNN diagnostics may print on stdout.
use std::io::Write;
use std::time::Instant;

use image::DynamicImage;
use ocr_rs::preprocess::{
    NormalizeParams, get_padded_size, preprocess_batch_for_rec, preprocess_for_det,
    resize_to_max_side,
};
use ocr_rs::{
    Backend, DetModel, DetOptions, InferenceConfig, OcrEngine, OcrEngineConfig, PrecisionMode,
    RecModel, RecOptions,
};

fn ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut models = String::new();
    let mut tier = String::from("small");
    let mut threads = 4i32;
    let mut iters = 3usize;
    let mut out = String::new();
    let mut dump_text = None;
    let mut max_side = 736u32;
    let mut box_thresh = 0.5f32;
    let mut score_thresh = 0.2f32;
    let mut unclip = 1.6f32;
    let mut box_border = 0u32;
    let mut merge_boxes = false;
    let mut merge_threshold = 10i32;
    let mut parallel = false;
    let mut rec_height = 48u32;
    let mut batch = true;
    let mut batch_size = 8usize;
    let mut precision = PrecisionMode::Normal;
    let mut images = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--models" => models = args.next().expect("models"),
            "--tier" => tier = args.next().expect("tier"),
            "--threads" => threads = args.next().expect("threads").parse().expect("number"),
            "--iters" => iters = args.next().expect("iters").parse().expect("number"),
            "--out" => out = args.next().expect("out"),
            "--dump-text" => dump_text = Some(args.next().expect("text file")),
            "--max-side" => max_side = args.next().expect("max side").parse().expect("number"),
            "--box-thresh" => {
                box_thresh = args.next().expect("box thresh").parse().expect("float")
            }
            "--score-thresh" => {
                score_thresh = args.next().expect("score thresh").parse().expect("float")
            }
            "--unclip" => unclip = args.next().expect("unclip").parse().expect("float"),
            "--box-border" => {
                box_border = args.next().expect("box border").parse().expect("number")
            }
            "--merge-boxes" => merge_boxes = true,
            "--merge-threshold" => {
                merge_threshold = args.next().expect("merge threshold").parse().expect("number")
            }
            "--parallel" => parallel = true,
            "--rec-height" => {
                rec_height = args.next().expect("rec height").parse().expect("number")
            }
            "--no-batch" => batch = false,
            "--batch-size" => {
                batch_size = args.next().expect("batch size").parse().expect("number")
            }
            "--precision-low" => precision = PrecisionMode::Low,
            other => images.push(other.to_string()),
        }
    }
    assert!(!models.is_empty() && !out.is_empty() && !images.is_empty());

    let (det_name, rec_name, dict_name) = match tier.as_str() {
        "tiny" => (
            "pp-ocrv6_tiny_det.mnn",
            "pp-ocrv6_tiny_rec.mnn",
            "ppocrv6_tiny_dict.txt",
        ),
        "small" => (
            "pp-ocrv6_small_det.mnn",
            "pp-ocrv6_small_rec.mnn",
            "ppocrv6_dict.txt",
        ),
        other => panic!("unknown tier {other}"),
    };
    let root = std::path::Path::new(&models);
    let det_bytes = std::fs::read(root.join(det_name)).expect("det");
    let rec_bytes = std::fs::read(root.join(rec_name)).expect("rec");
    let dict_bytes = std::fs::read(root.join(dict_name)).expect("dict");

    let base = InferenceConfig {
        thread_count: threads,
        precision_mode: precision,
        ..Default::default()
    };
    let det_opts = DetOptions {
        max_side_len: max_side,
        box_threshold: box_thresh,
        score_threshold: score_thresh,
        unclip_ratio: unclip,
        box_border,
        merge_boxes,
        merge_threshold,
        ..Default::default()
    };
    let rec_opts = RecOptions {
        target_height: rec_height,
        min_score: 0.0,
        punct_min_score: 0.0,
        enable_batch: batch,
        batch_size,
        ..Default::default()
    };
    let engine_config = OcrEngineConfig {
        backend: Backend::CPU,
        thread_count: threads,
        precision_mode: precision,
        det_options: det_opts.clone(),
        rec_options: rec_opts.clone(),
        enable_parallel: parallel,
        min_result_confidence: 0.0,
        ..Default::default()
    };

    let det = DetModel::from_bytes(&det_bytes, Some(base.clone()))
        .expect("det")
        .with_options(det_opts);
    let rec = RecModel::from_bytes_with_charset(&rec_bytes, &dict_bytes, Some(base))
        .expect("rec")
        .with_options(rec_opts);
    let engine =
        OcrEngine::from_bytes(&det_bytes, &rec_bytes, &dict_bytes, Some(engine_config)).expect("engine");

    let mut csv = std::fs::File::create(&out).expect("csv");
    writeln!(
        csv,
        "tier,page,iter,decode_ms,det_resize_ms,det_pre_ms,det_infer_ms,det_post_ms,det_total_ms,crop_ms,rec_pre_ms,rec_infer_ms,rec_post_ms,rec_total_ms,merge_ms,engine_total_ms,det_in_w,det_in_h,rec_in_w,rec_in_h,num_boxes,num_lines"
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
        let decode = || image::load_from_memory(&bytes).expect("decode");
        let _ = engine.recognize(&decode()).expect("warmup");
        let mut dumped = false;
        for iter in 0..iters {
            let t0 = Instant::now();
            let img = decode();
            let decode_ms = ms(t0);

            let t0 = Instant::now();
            let _boxes = det.detect(&img).expect("detect");
            let det_total_ms = ms(t0);

            let t0 = Instant::now();
            let scaled = resize_to_max_side(&img, max_side).expect("resize");
            let det_resize_ms = ms(t0);
            let (det_in_w, det_in_h) = (
                get_padded_size(scaled.width()),
                get_padded_size(scaled.height()),
            );

            let t0 = Instant::now();
            let input = preprocess_for_det(&scaled, &NormalizeParams::paddle_det()).expect("det pre");
            let det_pre_ms = ms(t0);
            let t0 = Instant::now();
            let _ = det.run_raw(input.view().into_dyn()).expect("det run");
            let det_infer_ms = ms(t0);
            let det_post_ms = det_total_ms - det_resize_ms - det_pre_ms - det_infer_ms;

            let t0 = Instant::now();
            let crops = det.detect_and_crop(&img).expect("crop");
            let crop_total_ms = ms(t0);
            let crop_ms = crop_total_ms - det_total_ms;
            let num_boxes = crops.len();

            let (mut rec_pre_ms, mut rec_infer_ms, mut rec_total_ms) = (0.0, 0.0, 0.0);
            let mut rec_w = 0u32;
            let mut rec_h = 0u32;
            let crops_imgs: Vec<DynamicImage> = crops.into_iter().map(|(img, _)| img).collect();
            for chunk in crops_imgs.chunks(batch_size.max(1)) {
                let t0 = Instant::now();
                let binput =
                    preprocess_batch_for_rec(chunk, rec_height, &NormalizeParams::paddle_rec())
                        .expect("rec pre");
                rec_pre_ms += ms(t0);
                rec_w = rec_w.max(binput.shape()[3] as u32);
                rec_h = binput.shape()[2] as u32;
                let t0 = Instant::now();
                let _ = rec.run_raw(binput.view().into_dyn()).expect("rec run");
                rec_infer_ms += ms(t0);
                let t0 = Instant::now();
                let _ = rec.recognize_batch(chunk).expect("rec total");
                rec_total_ms += ms(t0);
            }
            let rec_post_ms = rec_total_ms - rec_pre_ms - rec_infer_ms;

            let t0 = Instant::now();
            let result = engine.recognize(&img).expect("engine");
            let engine_total_ms = ms(t0);
            let merge_ms = engine_total_ms - det_total_ms - crop_ms - rec_total_ms;

            writeln!(
                csv,
                "{tier},{name},{iter},{decode_ms:.2},{det_resize_ms:.2},{det_pre_ms:.2},{det_infer_ms:.2},{det_post_ms:.2},{det_total_ms:.2},{crop_ms:.2},{rec_pre_ms:.2},{rec_infer_ms:.2},{rec_post_ms:.2},{rec_total_ms:.2},{merge_ms:.2},{engine_total_ms:.2},{det_in_w},{det_in_h},{rec_w},{rec_h},{num_boxes},{}",
                result.len()
            )
            .unwrap();
            if !dumped {
                if let Some(file) = text_out.as_mut() {
                    for line in &result {
                        writeln!(file, "{:.3}\t{}", line.confidence, line.text).unwrap();
                    }
                    dumped = true;
                }
            }
            eprintln!(
                "ocr-rs {tier} {name} iter={iter} engine={engine_total_ms:.1}ms det_in={det_in_w}x{det_in_h} rec_in={rec_w}x{rec_h} boxes={num_boxes} lines={}",
                result.len()
            );
        }
    }
}
