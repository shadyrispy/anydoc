//! Parity probe: crop the same box from the same image with this crate and
//! with qppocr-core's reference `crop_text_box`, then compare dimensions and
//! pixels.
//!
//! Usage:
//!   cargo run --example crop_compare -- <image.png> [x0,y0 x1,y1 x2,y2 x3,y3 ...]
//!
//! Points are space-separated `x,y` pairs (TL TR BR BL). With no points the
//! probe derives a horizontal strip, a vertical strip and a rotated quad from
//! the image dimensions.
//!
//! Exit status is non-zero when the two implementations disagree, so this can
//! gate a release check.

use image::RgbImage;
use qppocr_core::pipeline::crop::crop_text_box as qppocr_crop;
use qppocr_core::pipeline::image::Image as QpImage;

fn qp_image(rgb: &RgbImage) -> QpImage {
    QpImage {
        w: rgb.width() as i32,
        h: rgb.height() as i32,
        c: 3,
        orig_w: rgb.width() as i32,
        orig_h: rgb.height() as i32,
        data: rgb.as_raw().clone(),
    }
}

fn compare(case: &str, src: &RgbImage, qp: &QpImage, pts: [[f32; 2]; 4]) -> bool {
    let ours = ocr_rs::crop::crop_text_box(src, &pts);
    let theirs = qppocr_crop(qp, &pts);
    let dims_match = ours.width() == theirs.w as u32 && ours.height() == theirs.h as u32;
    let mut diffs = 0usize;
    let mut max_delta = 0i32;
    if dims_match {
        for (a, b) in ours.as_raw().iter().zip(theirs.data.iter()) {
            let d = (*a as i32 - *b as i32).abs();
            if d != 0 {
                diffs += 1;
                max_delta = max_delta.max(d);
            }
        }
    }
    let ok = dims_match && diffs == 0;
    println!(
        "{case}: ours={}x{} qppocr={}x{} rotated={} pixel_diffs={} max_delta={} => {}",
        ours.width(),
        ours.height(),
        theirs.w,
        theirs.h,
        ours.width() != ours.height() && ours.width() > ours.height() * 3 / 2,
        diffs,
        max_delta,
        if ok { "MATCH" } else { "MISMATCH" }
    );
    ok
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: crop_compare <image> [x0,y0 x1,y1 x2,y2 x3,y3 ...]");
        std::process::exit(2);
    }
    let src = image::open(&args[0])
        .unwrap_or_else(|error| panic!("cannot open {}: {error}", args[0]))
        .to_rgb8();
    let qp = qp_image(&src);
    let (w, h) = (src.width() as f32, src.height() as f32);

    let mut cases: Vec<(String, [[f32; 2]; 4])> = Vec::new();
    if args.len() == 5 {
        let mut pts = [[0f32; 2]; 4];
        for (i, spec) in args[1..5].iter().enumerate() {
            let (x, y) =
                spec.split_once(',').unwrap_or_else(|| panic!("bad point {spec}, expected x,y"));
            pts[i] = [x.parse().unwrap(), y.parse().unwrap()];
        }
        cases.push(("given".to_string(), pts));
    } else if args.len() == 1 {
        let qw = (w / 4.0).max(8.0);
        let qh = (h / 4.0).max(8.0);
        cases.push((
            "horizontal".to_string(),
            [
                [w * 0.1, h * 0.1],
                [w * 0.1 + qw, h * 0.1],
                [w * 0.1 + qw, h * 0.1 + qh * 0.3],
                [w * 0.1, h * 0.1 + qh * 0.3],
            ],
        ));
        cases.push((
            "vertical".to_string(),
            [
                [w * 0.2, h * 0.2],
                [w * 0.2 + qw * 0.3, h * 0.2],
                [w * 0.2 + qw * 0.3, h * 0.2 + qh * 2.0],
                [w * 0.2, h * 0.2 + qh * 2.0],
            ],
        ));
        cases.push((
            "perspective".to_string(),
            [
                [w * 0.3, h * 0.3],
                [w * 0.3 + qw * 1.2, h * 0.3 + qh * 0.2],
                [w * 0.3 + qw * 1.1, h * 0.3 + qh * 0.7],
                [w * 0.3 - qw * 0.1, h * 0.3 + qh * 0.5],
            ],
        ));
    } else {
        eprintln!("give either no points or exactly four x,y pairs");
        std::process::exit(2);
    }

    let mut all_ok = true;
    for (name, pts) in cases {
        all_ok &= compare(&name, &src, &qp, pts);
    }
    if !all_ok {
        std::process::exit(1);
    }
}
