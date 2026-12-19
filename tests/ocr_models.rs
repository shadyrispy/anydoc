//! Model tier resolution: file names, missing-file reporting, tier parsing.

mod common;

use std::path::Path;

use anydoc::ocr::models::{ModelError, Tier, missing, paths_for};
use common::TempDir;

fn file_name(path: &Path) -> &str {
    path.file_name().unwrap().to_str().unwrap()
}

#[test]
fn tiny_tier_resolves_tiny_file_names() {
    let home = TempDir::new("ocr-models", "tiny");
    for name in ["pp-ocrv6_tiny_det.onnx", "pp-ocrv6_tiny_rec.onnx", "ppocrv6_tiny_dict.txt"] {
        home.touch(name);
    }

    let paths = paths_for(Tier::Tiny, home.path()).unwrap();
    assert_eq!(file_name(&paths.det), "pp-ocrv6_tiny_det.onnx");
    assert_eq!(file_name(&paths.rec), "pp-ocrv6_tiny_rec.onnx");
    assert_eq!(file_name(&paths.dict), "ppocrv6_tiny_dict.txt");
    assert!(paths.cls.is_none(), "tiny has no classifier in this layout");
}

#[test]
fn small_tier_uses_the_shared_dictionary() {
    let home = TempDir::new("ocr-models", "small");
    for name in ["pp-ocrv6_small_det.onnx", "pp-ocrv6_small_rec.onnx", "ppocrv6_dict.txt"] {
        home.touch(name);
    }

    let paths = paths_for(Tier::Small, home.path()).unwrap();
    assert_eq!(file_name(&paths.det), "pp-ocrv6_small_det.onnx");
    assert_eq!(file_name(&paths.rec), "pp-ocrv6_small_rec.onnx");
    assert_eq!(file_name(&paths.dict), "ppocrv6_dict.txt");
}

#[test]
fn missing_lists_every_absent_file() {
    let home = TempDir::new("ocr-models", "missing");
    home.touch("pp-ocrv6_tiny_det.onnx");

    let gaps = missing(Tier::Tiny, home.path());
    assert_eq!(
        gaps,
        vec!["pp-ocrv6_tiny_rec.onnx".to_string(), "ppocrv6_tiny_dict.txt".to_string(),]
    );

    let error = paths_for(Tier::Tiny, home.path()).unwrap_err();
    match error {
        ModelError::Missing { home: dir, files } => {
            assert_eq!(dir.as_path(), home.path());
            assert_eq!(files.len(), 2);
        }
        other => panic!("expected Missing, got {other:?}"),
    }
}

#[test]
fn missing_reports_the_whole_small_set_on_an_empty_directory() {
    let home = TempDir::new("ocr-models", "empty");
    assert_eq!(
        missing(Tier::Small, home.path()),
        vec![
            "pp-ocrv6_small_det.onnx".to_string(),
            "pp-ocrv6_small_rec.onnx".to_string(),
            "ppocrv6_dict.txt".to_string(),
        ]
    );
}

#[test]
fn parse_accepts_known_tiers_and_rejects_mineru_basic() {
    assert_eq!(Tier::parse("tiny"), Some(Tier::Tiny));
    assert_eq!(Tier::parse(" SMALL "), Some(Tier::Small));
    assert_eq!(Tier::parse("medium"), Some(Tier::Medium));
    assert_eq!(Tier::parse("mineru-basic"), None);
}
