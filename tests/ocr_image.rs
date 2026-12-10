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
