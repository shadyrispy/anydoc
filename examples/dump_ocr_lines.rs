//! 行级 OCR 探针：渲染一页 PDF → qppocr（tiny/small）→ 打印每行文本/置信度/quad。
//! 用于定位 det 碎片化等检测层问题，不改引擎转换逻辑。
//! 用法: cargo run --release --example dump_ocr_lines -- <pdf> [page=1] [dpi=150]
use firecrawl_pdfium::{Pdfium, RenderConfig};
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let pdf = args.get(1).expect("usage: dump_ocr_lines <pdf> [page=1] [dpi=150]");
    let page_no: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1);
    let dpi: u32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(150);
    let models = std::env::var("ANYDOC_MODELS").unwrap_or_else(|_| "models".into());
    let tier = std::env::var("ANYDOC_TIER").unwrap_or_else(|_| "tiny".into());
    let threads: usize =
        std::env::var("ANYDOC_THREADS").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
    let t = match tier.as_str() {
        "small" => qppocr::Tier::Small,
        _ => qppocr::Tier::Tiny,
    };
    // 扁平布局（与 src/ocr/models.rs 一致）：pp-ocrv6_{tier}_det/rec.onnx + 字典
    let (det, rec, dict) = match t {
        qppocr::Tier::Small => {
            ("pp-ocrv6_small_det.onnx", "pp-ocrv6_small_rec.onnx", "ppocrv6_dict.txt")
        }
        _ => ("pp-ocrv6_tiny_det.onnx", "pp-ocrv6_tiny_rec.onnx", "ppocrv6_tiny_dict.txt"),
    };
    let md = Path::new(&models);
    let engine = qppocr::Engine::builder()
        .tier(t)
        .threads(threads)
        .build_with(qppocr::ModelSource::Bytes {
            det: std::fs::read(md.join(det)).expect(det),
            rec: std::fs::read(md.join(rec)).expect(rec),
            cls: None,
            dict: Some(std::fs::read_to_string(md.join(dict)).expect(dict)),
        })
        .expect("engine");
    let pdfium = Pdfium::load().expect("pdfium");
    let document = pdfium.load_document(std::fs::read(pdf).expect("read"), None).expect("doc");
    let page = document.page((page_no - 1) as usize).expect("page");
    let config = RenderConfig::new().dpi(dpi as f32).max_output_bytes(192 << 20);
    let rendered = page.render(&config).expect("render");
    let (width, height) = (rendered.width(), rendered.height());
    let rgb = to_rgb(rendered.pixels(), rendered.stride(), width, height, rendered.format());
    let result =
        engine.run(&qppocr::rgb_from_bytes(width, height, rgb).expect("image")).expect("run");
    println!(
        "// page {page_no} {width}x{height} dpi={dpi} tier={tier} lines={}",
        result.lines.len()
    );
    for l in &result.lines {
        println!(
            "  y={:6.1} x={:6.1}..{:6.1} conf={:.2} | {}",
            l.pts[0][1], l.pts[0][0], l.pts[2][0], l.confidence, l.text
        );
    }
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
