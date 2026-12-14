//! Dump detection boxes (points + score) for one image.
//!
//! usage: det_probe <page.png> <det.mnn> [max_side] [score_thresh] [box_thresh]
//!                  [unclip] [min_area] [border]
//!
//! Prints one `BOX` line per detected box in original-image coordinates
//! (TL TR BR BL), so the MNN det output can be compared with qppocr's
//! `run_det_only`. Set OCR_RS_PROFILE=1 to also see the det input shape.

use ocr_rs::{DetModel, DetOptions, InferenceConfig, PrecisionMode};
use std::env;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = env::args().collect();
    if a.len() < 3 {
        eprintln!(
            "usage: det_probe <page.png> <det.mnn> [max_side] [score_thresh] [box_thresh] [unclip] [min_area] [border]"
        );
        std::process::exit(2);
    }
    let max_side = a.get(3).map(|s| s.parse().unwrap()).unwrap_or(736u32);
    let score_thresh = a
        .get(4)
        .map(|s| s.parse().unwrap())
        .unwrap_or(0.2f32);
    let box_thresh = a.get(5).map(|s| s.parse().unwrap()).unwrap_or(0.5f32);
    let unclip = a.get(6).map(|s| s.parse().unwrap()).unwrap_or(1.6f32);
    let min_area = a.get(7).map(|s| s.parse().unwrap()).unwrap_or(16u32);
    let border = a.get(8).map(|s| s.parse().unwrap()).unwrap_or(0u32);

    let image = image::open(&a[1])?;
    let model = DetModel::from_file(
        &a[2],
        Some(InferenceConfig::new().with_threads(4).with_precision(PrecisionMode::Normal)),
    )?
    .with_options(DetOptions {
        max_side_len: max_side,
        box_threshold: box_thresh,
        score_threshold: score_thresh,
        unclip_ratio: unclip,
        min_area,
        box_border: border,
        merge_boxes: std::env::var("ANYDOC_MNN_MERGE").map(|v| v != "0").unwrap_or(false),
        split_tall_boxes: std::env::var("ANYDOC_MNN_SPLIT").map(|v| v != "0").unwrap_or(false),
        ..Default::default()
    });

    let boxes = model.detect(&image)?;
    println!("DET\t{}", boxes.len());
    for (i, b) in boxes.iter().enumerate() {
        let pts = b
            .points
            .map(|points| {
                points
                    .iter()
                    .map(|p| format!("{:.2},{:.2}", p.x, p.y))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        println!(
            "BOX\t{}\t{:.4}\t{}\t{}\t{}\t{}\t{}",
            i,
            b.score,
            b.rect.left(),
            b.rect.top(),
            b.rect.width(),
            b.rect.height(),
            pts
        );
    }
    Ok(())
}
