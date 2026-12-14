// Mirrors anydoc's mnn-bridge create_engine config: det max_side 736,
// box 0.5 / score 0.2 / unclip 1.6 / border 0 / same-line merge / tall-box
// split, rec min_score 0, batch on, parallel off, precision Normal, threads
// from argv. Env overrides: ANYDOC_MNN_MAX_SIDE, _BOX, _SCORE, _UNCLIP,
// _MIN_AREA, _MERGE, _SPLIT.
use ocr_rs::{Backend, DetOptions, OcrEngine, OcrEngineConfig, PrecisionMode, RecOptions};
use std::time::Instant;

fn hash_lines(lines: &[ocr_rs::OcrResult_]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for line in lines {
        for b in line.text.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= 0x1f;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 5 {
        eprintln!("usage: bridge_probe <page.png> <det.mnn> <rec.mnn> <dict.txt> [threads] [batch01] [iters]");
        std::process::exit(2);
    }
    let page = &a[1];
    let det = std::fs::read(&a[2])?;
    let rec = std::fs::read(&a[3])?;
    let dict = std::fs::read(&a[4])?;
    let threads: i32 = a.get(5).map(|s| s.parse().unwrap()).unwrap_or(4);
    let batch: bool = a.get(6).map(|s| s != "0").unwrap_or(true);
    let parallel: bool = a.get(7).map(|s| s != "0").unwrap_or(false);
    let iters: usize = a.get(8).map(|s| s.parse().unwrap()).unwrap_or(3);
    let parallel_engines: usize = a.get(9).map(|s| s.parse().unwrap()).unwrap_or(0);

    let env = |name: &str| std::env::var(name).ok();
    let env_f = |name: &str, default: f32| {
        env(name)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let env_b = |name: &str, default: bool| {
        env(name)
            .map(|v| v != "0")
            .unwrap_or(default)
    };
    let config = OcrEngineConfig {
        backend: Backend::CPU,
        thread_count: threads.max(0),
        precision_mode: PrecisionMode::Normal,
        det_options: DetOptions {
            max_side_len: env_f("ANYDOC_MNN_MAX_SIDE", 736.0) as u32,
            box_threshold: env_f("ANYDOC_MNN_BOX", 0.5),
            score_threshold: env_f("ANYDOC_MNN_SCORE", 0.2),
            unclip_ratio: env_f("ANYDOC_MNN_UNCLIP", 1.6),
            min_area: env_f("ANYDOC_MNN_MIN_AREA", 16.0) as u32,
            box_border: 0,
            merge_boxes: env_b("ANYDOC_MNN_MERGE", false),
            split_tall_boxes: env_b("ANYDOC_MNN_SPLIT", false),
            ..Default::default()
        },
        rec_options: RecOptions {
            min_score: 0.0,
            punct_min_score: 0.0,
            enable_batch: batch,
            batch_size: if batch { 8 } else { 1 },
            ..Default::default()
        },
        enable_parallel: parallel,
        parallel_engines,
        min_result_confidence: 0.0,
        ..Default::default()
    };
    let engine = OcrEngine::from_bytes(&det, &rec, &dict, Some(config))?;
    let image = image::open(page)?;
    let _ = engine.recognize(&image)?; // warmup
    let mut times = Vec::new();
    for _ in 0..iters {
        let t0 = Instant::now();
        let lines = engine.recognize(&image)?;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        times.push(ms);
        println!(
            "total {:.1} ms, lines {}, threads {} batch {} parallel {} engines {} hash {:016x}",
            ms, lines.len(), threads, batch, parallel, parallel_engines, hash_lines(&lines)
        );
        if std::env::var("BRIDGE_PROBE_DUMP").is_ok() {
            println!("LINES\t{}", lines.len());
            for (i, line) in lines.iter().enumerate() {
                println!("LINE\t{}\t{}", i, line.text.replace('\n', "\\n"));
            }
        }
        if std::env::var("BRIDGE_PROBE_POINTS").is_ok() {
            for (i, line) in lines.iter().enumerate() {
                if let Some(points) = line.bbox.points {
                    let spec = points
                        .iter()
                        .map(|p| format!("{:.3},{:.3}", p.x, p.y))
                        .collect::<Vec<_>>()
                        .join(" ");
                    println!("BOX\t{}\t{}", i, spec);
                }
            }
        }
    }
    times.sort_by(|x, y| x.partial_cmp(y).unwrap());
    println!("median {:.1} ms", times[times.len() / 2]);
    Ok(())
}
