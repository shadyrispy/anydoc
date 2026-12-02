//! Live-corpus integration tests for Layer-2 layout reconstruction, plus the
//! golden Layer-2 text outputs.
//!
//! Like the Layer-1 corpus tests, these run against real jurisdiction PDFs
//! cached in `tests/corpus-cache/` (git-ignored; see the README dev section
//! for the fetch commands) and are opt-in so offline/CI runs stay green:
//!
//! ```sh
//! PDF_UNTANGLE_CORPUS_TESTS=1 cargo test --all-features -- --nocapture
//! ```
//!
//! The golden outputs under `tests/golden/layer2/` are pinned to the pure
//! backend (see `tests/golden/layer2/MANIFEST.toml` for the exact pins).
//! After a deliberate behavior change, regenerate them and review the diff:
//!
//! ```sh
//! PDF_UNTANGLE_CORPUS_TESTS=1 UPDATE_GOLDEN=1 cargo test --test layout_corpus
//! ```
#![cfg(feature = "backend-pure")]

use pdf_untangle::extract::pure::PureSource;
use pdf_untangle::extract::TextSource;
use pdf_untangle::layout::{self, Layout};

const CNMI: &str = "tests/corpus-cache/cnmi-t1-2051.pdf";
const GUAM: &str = "tests/corpus-cache/guam-1gc001.pdf";
const CT: &str = "tests/corpus-cache/ct-practice-book.pdf";

/// Reconstruct a corpus PDF's layout with the pure backend (the golden pin),
/// or `None` (after printing why) if this test should be skipped.
fn reconstruct(path: &str) -> Option<Layout> {
    if std::env::var("PDF_UNTANGLE_CORPUS_TESTS").as_deref() != Ok("1") {
        println!("skipped: set PDF_UNTANGLE_CORPUS_TESTS=1 to run live-corpus tests");
        return None;
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            println!("skipped: corpus PDF {path} unavailable ({e}); see README for fetching");
            return None;
        }
    };
    let pages = PureSource.pages(&bytes).expect("pure extraction failed");
    Some(layout::reconstruct(&pages))
}

#[test]
fn cnmi_first_line_heading_flow_and_hyphens() {
    let Some(layout) = reconstruct(CNMI) else {
        return;
    };
    let text = layout.text();

    // Known first content line (the running head above it is furniture).
    let first = text.lines().next().expect("output must not be empty");
    assert_eq!(first, "§ 2051.  Office of the Governor.");

    // The heading is immediately followed by its body text, with the
    // end-of-line hyphenation in "com-posed" repaired.
    assert!(
        text.starts_with(
            "§ 2051.  Office of the Governor.\n\
             There is in the Commonwealth government the office of the Governor, composed\n"
        ),
        "heading/body adjacency broken:\n{}",
        &text[..300.min(text.len())]
    );

    // The two-line running head was stripped on every page — and accounted.
    assert!(!text.contains("GOVERNMENT"), "running head left in body");
    let heads = layout
        .furniture
        .iter()
        .filter(|l| l.text.contains("TITLE 1: GOVERNMENT"))
        .count();
    assert_eq!(heads, 6, "one stripped running head per page");
}

#[test]
fn guam_reads_in_order_with_page_numbers_stripped() {
    let Some(layout) = reconstruct(GUAM) else {
        return;
    };
    let text = layout.text();

    // The chapter TOC comes first, then § 100's heading with its body
    // adjacent, then § 101 — reading order, not emission order.
    let toc = text
        .find("§ 100. Laws Applicable to Guam.")
        .expect("TOC entry");
    let heading = text
        .find("§ 100. Laws Applicable to Guam.\n\nThe Laws in force in Guam constitute")
        .expect("heading must sit directly above its body text");
    let next = text
        .find("§ 101. Scope and Citation of Code.\n\n(a) The laws embraced")
        .expect("next section follows");
    assert!(toc < heading && heading < next);

    // Bare page numbers were stripped into the furniture accounting.
    assert!(
        layout
            .furniture
            .iter()
            .any(|l| l.text.trim().parse::<u32>().is_ok()),
        "expected standalone page numbers in the furniture record"
    );
    assert!(
        layout
            .furniture
            .iter()
            .any(|l| l.text.contains("GENERAL PROVISIONS")),
        "expected the running head in the furniture record"
    );
}

#[test]
fn ct_running_heads_and_footers_stripped() {
    let Some(layout) = reconstruct(CT) else {
        return;
    };
    let text = layout.text();

    // The per-page copyright footer and rule-number running heads are gone
    // from the body...
    assert!(!text.contains("Copyrighted by the Secretary of the State"));
    // ...but recorded: two-ish furniture lines per page across 699 pages.
    assert!(
        layout.furniture.len() > 1000,
        "expected >1000 furniture lines, got {}",
        layout.furniture.len()
    );
    assert!(layout
        .furniture
        .iter()
        .any(|l| l.text.contains("RULES OF PROFESSIONAL CONDUCT")));
    assert!(layout
        .furniture
        .iter()
        .any(|l| l.text.contains("Copyrighted by the Secretary")));

    // Two-column body pages must not interleave: this left-column sentence
    // from Rule 1.8 survives intact with its hyphen break repaired.
    assert!(
        text.contains("whether such services are covered"),
        "two-column reading order or de-hyphenation broke Rule 1.8"
    );
}

/// Compare (or with `UPDATE_GOLDEN=1`, rewrite) a golden Layer-2 text file.
/// `truncate_lines` keeps committed goldens small for the 699-page book.
fn check_golden(pdf: &str, golden: &str, truncate_lines: Option<usize>) {
    let Some(layout) = reconstruct(pdf) else {
        return;
    };
    let mut text = layout.text();
    if let Some(n) = truncate_lines {
        text = text.lines().take(n).collect::<Vec<_>>().join("\n");
        text.push('\n');
    }
    let path = format!("tests/golden/layer2/{golden}");
    if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
        std::fs::write(&path, &text).expect("writing golden");
        println!("regenerated {path}");
        return;
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing golden {path} ({e}); run with UPDATE_GOLDEN=1"));
    assert_eq!(
        text, want,
        "{golden} drifted from the golden output; if the change is deliberate, \
         regenerate with UPDATE_GOLDEN=1 and review the diff"
    );
}

#[test]
fn golden_cnmi_section() {
    check_golden(CNMI, "cnmi-t1-2051.txt", None);
}

#[test]
fn golden_guam_chapter() {
    check_golden(GUAM, "guam-1gc001.txt", None);
}

#[test]
fn golden_ct_practice_book_head() {
    check_golden(CT, "ct-practice-book.head.txt", Some(400));
}
