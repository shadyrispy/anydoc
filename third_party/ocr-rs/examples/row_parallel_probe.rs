// Compare rec scheduling: serial single model vs row-parallel with one MNN
// session per thread, batch_size=1 (qppocr-style row fan-out).
use ocr_rs::{
    DetModel, DetOptions, InferenceConfig, PrecisionMode, RecModel, RecOptions, TextBox,
};
use std::time::Instant;

type Crop = (image::DynamicImage, TextBox);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 8 {
        eprintln!("usage: row_parallel_probe <page> <det.mnn> <rec.mnn> <dict> <row_threads> <session_threads> <iters>");
        std::process::exit(2);
    }
    let det_bytes = std::fs::read(&a[2])?;
    let rec_bytes = std::fs::read(&a[3])?;
    let dict = std::fs::read(&a[4])?;
    let k: usize = a[5].parse()?;
    let session_threads: i32 = a[6].parse()?;
    let iters: usize = a[7].parse()?;

    let image = image::open(&a[1])?;
    let det_cfg = InferenceConfig::new().with_threads(4).with_precision(PrecisionMode::Normal);
    let det_model = DetModel::from_bytes(&det_bytes, Some(det_cfg))?.with_options(DetOptions {
        max_side_len: 736,
        box_threshold: 0.5,
        score_threshold: 0.2,
        unclip_ratio: 1.6,
        box_border: 0,
        merge_boxes: false,
        ..Default::default()
    });
    let rec_cfg = InferenceConfig::new()
        .with_threads(session_threads)
        .with_precision(PrecisionMode::Normal);
    let rec_opts = RecOptions {
        min_score: 0.0,
        punct_min_score: 0.0,
        batch_size: 1,
        ..Default::default()
    };
    let models: Vec<RecModel> = (0..k)
        .map(|_| {
            RecModel::from_bytes_with_charset(&rec_bytes, &dict, Some(rec_cfg.clone()))
                .expect("rec model")
                .with_options(rec_opts.clone())
        })
        .collect();

    let run = |models: &[RecModel]| -> Result<(f64, f64, usize), String> {
        let t0 = Instant::now();
        let dets = det_model.detect_and_crop(&image).map_err(|e| e.to_string())?;
        let det_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let n = dets.len();
        let t1 = Instant::now();
        let mut chunks: Vec<Vec<Crop>> = (0..k).map(|_| Vec::new()).collect();
        for (i, d) in dets.into_iter().enumerate() {
            chunks[i % k].push(d);
        }
        let lines = std::thread::scope(|s| {
            let mut handles = Vec::new();
            for (mi, chunk) in chunks.into_iter().enumerate() {
                let model = &models[mi];
                handles.push(s.spawn(move || {
                    let imgs: Vec<image::DynamicImage> = chunk.into_iter().map(|(im, _)| im).collect();
                    model.recognize_batch(&imgs)
                }));
            }
            let mut total = 0usize;
            for h in handles {
                total += h.join().unwrap().map_err(|e| e.to_string())?.len();
            }
            Ok::<usize, String>(total)
        })?;
        let rec_ms = t1.elapsed().as_secs_f64() * 1000.0;
        Ok((det_ms, rec_ms, lines.max(n.min(lines))))
    };

    run(&models)?; // warmup
    let mut totals = Vec::new();
    for _ in 0..iters {
        let (d, r, n) = run(&models)?;
        println!("det {:.1} ms | rec {:.1} ms | total {:.1} ms | lines {}", d, r, d + r, n);
        totals.push(d + r);
    }
    totals.sort_by(|x, y| x.partial_cmp(y).unwrap());
    println!(
        "median total {:.1} ms (row_threads={} session_threads={} batch=1)",
        totals[totals.len() / 2],
        k,
        session_threads
    );
    Ok(())
}
