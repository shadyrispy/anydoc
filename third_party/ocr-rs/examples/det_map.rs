//! Dump the raw DB probability map for one image.
//!
//! usage: det_map <page.png> <det.mnn> <max_side> <out.f32>
//!
//! Writes the first batch/channel as little-endian f32 rows (output H×W) and
//! prints `MAP <w> <h> <scaled_w> <scaled_h> <orig_w> <orig_h>` on stdout.
//! Development probe only (det tuning); not part of the public API.

use image::GenericImageView;
use ocr_rs::mnn::{InferenceConfig, InferenceEngine};
use ocr_rs::preprocess::{preprocess_for_det, resize_to_max_side, NormalizeParams};
use std::io::Write;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 5 {
        eprintln!("usage: det_map <page.png> <det.mnn> <max_side> <out.f32>");
        std::process::exit(2);
    }
    let max_side: u32 = a[3].parse()?;

    let engine = InferenceEngine::from_file(
        &a[2],
        Some(InferenceConfig::new().with_threads(4)),
    )?;
    let image = image::open(&a[1])?;
    let (original_w, original_h) = image.dimensions();
    let scaled = resize_to_max_side(&image, max_side)?;
    let (scaled_w, scaled_h) = scaled.dimensions();
    let input = preprocess_for_det(&scaled, &NormalizeParams::paddle_det())?;
    let output = engine.run_dynamic(input.view().into_dyn())?;
    let shape = output.shape();
    let out_h = shape[2] as u32;
    let out_w = shape[3] as u32;

    let mut f = std::fs::File::create(&a[4])?;
    for &v in output.iter() {
        f.write_all(&v.to_le_bytes())?;
    }
    println!(
        "MAP\t{}\t{}\t{}\t{}\t{}\t{}",
        out_w, out_h, scaled_w, scaled_h, original_w, original_h
    );
    Ok(())
}
