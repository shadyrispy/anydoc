//! Cleanup must not destroy clean low-resolution captures.
//!
//! Binarizing a page only helps when enough of its ink is already dark. The
//! committed 594×1252 calibration page is thin anti-aliased type on white, so
//! almost all of its ink is mid-tone; a 140 threshold keeps only stroke cores
//! and the recognizer reads garbage (0.2.14 regression). The page has to come
//! back untouched.

use anydoc::ocr::preprocess::clean_for_ocr;

/// Committed 594×1252 synthetic calibration page.
const PAGE_PNG: &[u8] = include_bytes!("serve-data/page-text.png");

#[test]
fn clean_low_resolution_page_is_not_binarized() {
    let image = qppocr::decode_bytes(PAGE_PNG).expect("decode calibration page");
    let cleaned = clean_for_ocr(image.w as u32, image.h as u32, &image.data);
    assert!(cleaned.is_none(), "a clean mid-tone-dominated page must keep its original pixels");
}
