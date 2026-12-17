//! Image frontend driven by a fake engine: header probing, recognition, and
//! confidence filtering.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anydoc::ocr::engine::FakeOcr;
use anydoc::ocr::image::to_markdown_with;
use anydoc::ocr::{OcrLine, OcrOptions};

/// A valid 4x4 RGB PNG (solid `rgb(200, 40, 60)`), 73 bytes.
const PNG_4X4: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x08, 0x02, 0x00, 0x00, 0x00, 0x26, 0x93, 0x09,
    0x29, 0x00, 0x00, 0x00, 0x10, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x38, 0xa1, 0x61, 0x03,
    0x47, 0x0c, 0xc4, 0x71, 0x00, 0xf0, 0x83, 0x12, 0xc1, 0xd1, 0x5f, 0xde, 0x61, 0x00, 0x00, 0x00,
    0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// Minimal unique directory under the system temp dir; removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("anydoc-ocr-image-{}-{name}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A quad from its bounding box, corners TL/TR/BR/BL.
fn line(text: &str, confidence: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> OcrLine {
    OcrLine {
        text: text.to_string(),
        confidence,
        quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
        size: None,
        source: anydoc::layout::TextSource::Ocr,
    }
}

#[test]
fn fake_engine_output_is_laid_out_from_its_own_lines() {
    let dir = TempDir::new("render");
    let path = dir.path().join("page.png");
    std::fs::write(&path, PNG_4X4).unwrap();

    let engine = FakeOcr::new(vec![
        line("top-left", 0.95, 0.0, 0.0, 1.5, 1.0),
        line("top-right", 0.95, 2.5, 0.0, 4.0, 1.0),
        line("bottom", 0.95, 0.0, 2.0, 4.0, 3.0),
    ]);

    let markdown = to_markdown_with(&engine, &path, &OcrOptions::default()).unwrap();

    assert!(!markdown.is_empty());
    // 两行同属一段（上行满宽、下行齐左、无句末标点）→ 合并为一行。
    assert_eq!(markdown, "top-left top-right bottom\n");
}

#[test]
fn lines_below_min_confidence_are_dropped() {
    let dir = TempDir::new("confidence");
    let path = dir.path().join("page.png");
    std::fs::write(&path, PNG_4X4).unwrap();

    let engine = FakeOcr::new(vec![
        line("kept", 0.95, 0.0, 0.0, 4.0, 1.0),
        line("faint", 0.10, 0.0, 2.0, 4.0, 3.0),
    ]);
    let options = OcrOptions { min_confidence: 0.5, ..OcrOptions::default() };

    let markdown = to_markdown_with(&engine, &path, &options).unwrap();

    assert_eq!(markdown, "kept\n");
    assert!(!markdown.contains("faint"));
}

/// A committed 594×1252 page capture; only its dimensions matter here, the
/// fake engine supplies the lines.
const PAGE_PNG: &[u8] = include_bytes!("serve-data/page-text.png");

/// A recognition box rotated `degrees` around its centre.
fn rotated_line(text: &str, cx: f32, cy: f32, width: f32, height: f32, degrees: f32) -> OcrLine {
    let (sin, cos) = degrees.to_radians().sin_cos();
    let corner = |dx: f32, dy: f32| [cx + dx * cos - dy * sin, cy + dx * sin + dy * cos];
    OcrLine {
        text: text.to_string(),
        confidence: 0.99,
        quad: [
            corner(-width / 2.0, -height / 2.0),
            corner(width / 2.0, -height / 2.0),
            corner(width / 2.0, height / 2.0),
            corner(-width / 2.0, height / 2.0),
        ],
        size: None,
        source: anydoc::layout::TextSource::Ocr,
    }
}

fn recognize(name: &str, lines: Vec<OcrLine>) -> String {
    let dir = TempDir::new(name);
    let path = dir.path().join("page.png");
    std::fs::write(&path, PAGE_PNG).unwrap();
    let engine = FakeOcr::new(lines);
    to_markdown_with(&engine, &path, &OcrOptions::default()).unwrap()
}

fn body(width: f32) -> Vec<OcrLine> {
    (0..4)
        .map(|index| {
            let top = 200.0 + index as f32 * 24.0;
            line(
                &format!("这是正文第{}行，用于填充页面内容。", index + 1),
                0.99,
                60.0,
                top,
                width,
                top + 16.0,
            )
        })
        .collect()
}

#[test]
fn prose_lines_merge_into_one_paragraph() {
    // The single-image path now runs the assembler, so consecutive prose
    // lines become a paragraph instead of one output line each.
    let markdown = recognize("prose-merge", body(540.0));
    assert_eq!(
        markdown.trim(),
        "这是正文第1行，用于填充页面内容。这是正文第2行，用于填充页面内容。\
         这是正文第3行，用于填充页面内容。这是正文第4行，用于填充页面内容。"
    );
}

#[test]
fn page_number_in_the_bottom_margin_is_dropped() {
    let mut lines = body(540.0);
    lines.push(line("第 1 页 共 4 页", 0.99, 240.0, 1210.0, 360.0, 1226.0));
    let markdown = recognize("folio", lines);
    assert!(!markdown.contains("第 1 页"), "folio kept: {markdown}");
    assert!(markdown.contains("这是正文第1行"));
}

#[test]
fn diagonal_watermark_is_dropped_from_a_single_image() {
    let mut lines = body(540.0);
    lines.push(rotated_line("内部资料 仅供参考", 300.0, 600.0, 240.0, 48.0, 45.0));
    let markdown = recognize("watermark", lines);
    assert!(!markdown.contains("内部资料"), "watermark kept: {markdown}");
    assert!(markdown.contains("这是正文第1行"));
}

#[test]
fn table_image_keeps_its_row_bands() {
    // Two-column table: four row bands, far-apart narrow cells. The form
    // path must keep one line per band with a tab between cells.
    let rows = [("项目", "金额"), ("合计", "100"), ("税额", "20"), ("价税", "120")];
    let mut lines = Vec::new();
    for (index, (left, right)) in rows.iter().enumerate() {
        let top = 200.0 + index as f32 * 40.0;
        lines.push(line(left, 0.99, 60.0, top, 160.0, top + 16.0));
        lines.push(line(right, 0.99, 400.0, top, 500.0, top + 16.0));
    }
    let markdown = recognize("table", lines);
    let out: Vec<&str> = markdown.lines().filter(|line| !line.trim().is_empty()).collect();
    assert_eq!(out.len(), 4, "table rows were merged: {markdown:?}");
    for (index, (left, right)) in rows.iter().enumerate() {
        assert!(
            out[index].contains(left) && out[index].contains(right),
            "row {index} lost its cells: {markdown:?}"
        );
        assert!(out[index].contains('\t'), "row {index} lost its row band: {markdown:?}");
    }
}
