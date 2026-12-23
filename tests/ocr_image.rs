//! Image frontend driven by a fake engine: header probing, recognition, and
//! confidence filtering.

mod common;

use common::{PNG_4X4, TempDir};

use std::path::Path;
use std::sync::Mutex;

use anydoc::ocr::engine::FakeOcr;
use anydoc::ocr::engine::LocalOcr;
use anydoc::ocr::image::to_markdown_with;
use anydoc::ocr::pdf::to_markdown_bytes_with;
use anydoc::ocr::{OcrError, OcrLine, OcrOptions};

/// A quad from its bounding box, corners TL/TR/BR/BL.
fn line(text: &str, confidence: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> OcrLine {
    OcrLine {
        text: text.to_string(),
        confidence,
        quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
        size: None,
        source: anydoc::layout::TextSource::Ocr,
        fill_color: None,
        alpha: None,
    }
}

/// Records the pixel frame the PDF frontend hands to recognition. A direct
/// page keeps the embedded stream's pixel size; a rendered page is
/// `ceil(points * dpi / 72)`, so the two are distinguishable.
struct ProbeOcr {
    frames: Mutex<Vec<(u32, u32)>>,
}

impl ProbeOcr {
    fn new() -> Self {
        Self { frames: Mutex::new(Vec::new()) }
    }

    fn first_frame(&self) -> Option<(u32, u32)> {
        self.frames.lock().unwrap().first().copied()
    }

    fn body(width: u32, height: u32) -> OcrLine {
        let (width, height) = (width as f32, height as f32);
        line("direct fixture body", 0.99, width * 0.1, height * 0.40, width * 0.9, height * 0.45)
    }
}

impl LocalOcr for ProbeOcr {
    fn model(&self) -> &str {
        "probe"
    }

    fn recognize(&self, _image_bytes: &[u8]) -> Result<Vec<OcrLine>, OcrError> {
        Ok(vec![Self::body(1000, 1000)])
    }

    fn recognize_rgb(
        &self,
        width: u32,
        height: u32,
        _rgb: &[u8],
    ) -> Result<Vec<OcrLine>, OcrError> {
        self.frames.lock().unwrap().push((width, height));
        Ok(vec![Self::body(width, height)])
    }
}

fn direct_fixture(name: &str) -> Vec<u8> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("direct-fixtures");
    std::fs::read(root.join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

#[derive(Debug, Clone, Copy)]
enum ExpectedPath {
    /// The embedded stream's native pixel size.
    Direct(u32, u32),
    /// Rendered page size in points; pdfium rounds to whole pixels.
    Render(f32, f32),
}

/// The direct frontend must either take an embedded stream at its native
/// resolution or fall back to a pdfium render at 150 dpi. Every fixture also
/// has to produce text without panicking.
#[test]
fn direct_fixtures_take_the_expected_path() {
    let cases = [
        ("jpeg-exif6.pdf", ExpectedPath::Direct(220, 264)),
        ("jpx.pdf", ExpectedPath::Render(72.0, 72.0)),
        ("jpx-corrupt.pdf", ExpectedPath::Render(72.0, 72.0)),
        ("gray-flate.pdf", ExpectedPath::Direct(220, 264)),
        ("gray-decode.pdf", ExpectedPath::Render(72.0, 72.0)),
        ("icc-gray.pdf", ExpectedPath::Render(72.0, 72.0)),
        ("half-page-text.pdf", ExpectedPath::Render(200.0, 200.0)),
        ("multi-image.pdf", ExpectedPath::Render(200.0, 200.0)),
        ("low-dpi.pdf", ExpectedPath::Render(595.0, 842.0)),
    ];

    for (name, expected) in cases {
        let engine = ProbeOcr::new();
        let markdown =
            to_markdown_bytes_with(&engine, &direct_fixture(name), &OcrOptions::default())
                .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(!markdown.trim().is_empty(), "{name} produced no markdown");
        let frame = engine.first_frame().unwrap_or_else(|| panic!("{name}: OCR never ran"));
        match expected {
            ExpectedPath::Direct(width, height) => {
                assert_eq!(frame, (width, height), "{name} did not take the direct stream");
            }
            ExpectedPath::Render(width, height) => {
                let (width, height) = (width * 150.0 / 72.0, height * 150.0 / 72.0);
                assert!(
                    (frame.0 as f32 - width).abs() <= 1.0 && (frame.1 as f32 - height).abs() <= 1.0,
                    "{name} did not render: frame {frame:?}, expected about ({width}, {height})"
                );
            }
        }
    }
}

#[test]
fn fake_engine_output_is_laid_out_from_its_own_lines() {
    let dir = TempDir::new("ocr-image", "render");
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
    let dir = TempDir::new("ocr-image", "confidence");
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
        fill_color: None,
        alpha: None,
    }
}

fn recognize(name: &str, lines: Vec<OcrLine>) -> String {
    let dir = TempDir::new("ocr-image", name);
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
