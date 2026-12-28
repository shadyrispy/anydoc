//! 装配探针：裸 OCR 行 → layout::reconstruct → 打印每行（含 furniture 标记）与块切分。
//! 用法: cargo run --release --example dump_assemble -- <pdf> [dpi=150] [page]
use firecrawl_pdfium::{Pdfium, RenderConfig};
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let pdf = args.get(1).expect("usage: dump_assemble <pdf> [dpi=150]");
    let dpi: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(150);
    let _only_page: u32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1);
    let models = std::env::var("ANYDOC_MODELS").unwrap_or_else(|_| "models".into());
    let options = anydoc::ocr::OcrOptions {
        models_dir: Some(Path::new(&models).to_path_buf()),
        dpi: dpi as f32,
        ..Default::default()
    };
    let engine = anydoc::ocr::engine::engine_for(&options).expect("engine");
    let bytes = std::fs::read(pdf).expect("read");
    // 直接借 to_markdown_bytes_with 拿不到行明细 → 手动复刻 pdf.rs 的渲染+合并（简版：只用 OCR 行）。
    let pdfium = Pdfium::load().expect("pdfium");
    let document = pdfium.load_document(bytes.clone(), None).expect("doc");
    let page_count = document.page_count();
    let mut pages: Vec<anydoc::layout::PageRuns> = Vec::new();
    for i in 0..page_count {
        let page = document.page(i).expect("page");
        let rendered = page
            .render(&RenderConfig::new().dpi(dpi as f32).max_output_bytes(192 << 20))
            .expect("render");
        let (w, h) = (rendered.width(), rendered.height());
        let rgb = to_rgb(rendered.pixels(), rendered.stride(), w, h, rendered.format());
        let lines =
            anydoc::ocr::engine::LocalOcr::recognize_rgb(engine.as_ref(), w, h, &rgb).expect("run");
        let runs = lines
            .iter()
            .map(|l| anydoc::layout::TextRun {
                text: l.text.clone(),
                bbox: {
                    let (x0, y0, x1, y1) = quad_bbox(l);
                    (x0, (h as f32) - y1, x1, (h as f32) - y0)
                },
                font_size: l.size.unwrap_or_else(|| {
                    let dy = (l.quad[0][1] - l.quad[3][1])
                        .abs()
                        .max((l.quad[1][1] - l.quad[2][1]).abs());
                    (dy.max(6.0)) * 0.72 // 行高≈字号的 1.2~1.4 倍，取 0.72 系数估字号
                }),
                bold: false,
                italic: false,
                font: None,
                page: i,
                source: anydoc::layout::TextSource::Ocr,
                fill_color: l.fill_color,
                alpha: l.alpha,
            })
            .collect();
        pages.push(anydoc::layout::PageRuns { width: w as f32, height: h as f32, runs });
    }
    let layout = anydoc::layout::reconstruct(&pages);
    let input_lines: usize = pages.iter().map(|p| p.runs.len()).sum();
    let block_lines: usize = layout.blocks.iter().map(|b| b.lines.len()).sum();
    println!(
        "// input runs={} blocks={} block_lines={} furniture={}",
        input_lines,
        layout.blocks.len(),
        block_lines,
        layout.furniture.len()
    );
    for f in &layout.furniture {
        println!("  [stripped p{}] {}", f.pages.first().copied().unwrap_or(0) + 1, f.text);
    }
    for (bi, block) in layout.blocks.iter().enumerate() {
        println!("== block {bi}");
        for l in &block.lines {
            println!(
                "  p{} y={:.0} sz={:.1} | {}",
                l.pages.first().copied().unwrap_or(0) + 1,
                l.baseline,
                l.font_size,
                l.text
            );
        }
    }
}

fn quad_bbox(l: &anydoc::ocr::OcrLine) -> (f32, f32, f32, f32) {
    let mut x0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y0 = f32::INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    for p in l.quad {
        x0 = x0.min(p[0]);
        x1 = x1.max(p[0]);
        y0 = y0.min(p[1]);
        y1 = y1.max(p[1]);
    }
    (x0, y0, x1, y1)
}

fn to_rgb(
    pixels: &[u8],
    stride: usize,
    width: u32,
    height: u32,
    format: firecrawl_pdfium::PixelFormat,
) -> Vec<u8> {
    let (width, height) = (width as usize, height as usize);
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
                for chunk in pixels[row * stride..row * stride + width * 3].as_chunks::<3>().0 {
                    out.extend_from_slice(&[chunk[2], chunk[1], chunk[0]]);
                }
            }
        }
        firecrawl_pdfium::PixelFormat::Gray8 => {
            for row in 0..height {
                for &v in &pixels[row * stride..row * stride + width] {
                    out.extend_from_slice(&[v, v, v]);
                }
            }
        }
        _ => out.resize(width * height * 3, 0),
    }
    out
}
