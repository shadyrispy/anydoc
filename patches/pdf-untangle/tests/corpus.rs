//! Live-corpus integration tests for the Layer-1 extraction backends.
//!
//! These run against real jurisdiction PDFs cached in `tests/corpus-cache/`
//! (git-ignored; see the README dev section for the fetch commands) and are
//! opt-in so that offline/CI runs stay green:
//!
//! ```sh
//! PDF_UNTANGLE_CORPUS_TESTS=1 cargo test --all-features -- --nocapture
//! ```
//!
//! Each test skips with an explanatory message when the env var, the cached
//! PDF, or (for the PDFium backend) the native library is unavailable.

#![allow(dead_code)] // helpers are unused when no backend feature is enabled

use pdf_untangle::extract::PageRuns;

struct Corpus {
    file: &'static str,
    /// Phrase that must appear in the extracted text.
    phrase: &'static str,
    /// Minimum total run count across the document.
    min_runs: usize,
}

const CNMI: Corpus = Corpus {
    file: "tests/corpus-cache/cnmi-t1-2051.pdf",
    phrase: "Office of the Governor",
    min_runs: 200,
};

const GUAM: Corpus = Corpus {
    file: "tests/corpus-cache/guam-1gc001.pdf",
    phrase: "Guam Code Annotated",
    min_runs: 200,
};

const CT: Corpus = Corpus {
    file: "tests/corpus-cache/ct-practice-book.pdf",
    phrase: "Practice Book",
    min_runs: 50_000,
};

/// Load a corpus PDF, or return `None` (after printing why) if this test
/// should be skipped.
fn load(corpus: &Corpus) -> Option<Vec<u8>> {
    if std::env::var("PDF_UNTANGLE_CORPUS_TESTS").as_deref() != Ok("1") {
        println!("skipped: set PDF_UNTANGLE_CORPUS_TESTS=1 to run live-corpus tests");
        return None;
    }
    match std::fs::read(corpus.file) {
        Ok(bytes) => Some(bytes),
        Err(e) => {
            println!(
                "skipped: corpus PDF {} unavailable ({e}); see README dev section for fetching",
                corpus.file
            );
            None
        }
    }
}

fn assert_extraction(corpus: &Corpus, pages: &[PageRuns]) {
    let total_runs: usize = pages.iter().map(|p| p.runs.len()).sum();
    assert!(
        total_runs > corpus.min_runs,
        "{}: expected > {} runs, got {total_runs}",
        corpus.file,
        corpus.min_runs
    );
    let text: String = pages
        .iter()
        .flat_map(|p| p.runs.iter())
        .map(|r| format!("{} ", r.text))
        .collect();
    assert!(
        text.contains(corpus.phrase),
        "{}: extracted text does not contain {:?}",
        corpus.file,
        corpus.phrase
    );
    // Position sanity: every run's bbox must be ordered and on its page.
    for page in pages {
        for run in &page.runs {
            let (x0, y0, x1, y1) = run.bbox;
            assert!(x0 <= x1 && y0 <= y1, "malformed bbox {:?}", run.bbox);
            assert!(
                x0 >= -5.0 && y0 >= -5.0 && y1 <= page.height + 5.0,
                "run outside page: {:?} on {}x{} page",
                run.bbox,
                page.width,
                page.height
            );
        }
    }
}

#[cfg(feature = "backend-pdfium")]
mod pdfium_backend {
    use super::*;
    use pdf_untangle::extract::pdfium::PdfiumSource;
    use pdf_untangle::extract::TextSource;

    fn source() -> Option<PdfiumSource> {
        match PdfiumSource::new() {
            Ok(s) => Some(s),
            Err(e) => {
                println!(
                    "skipped: pdfium library unavailable ({e:#}); run scripts/fetch-pdfium.sh"
                );
                None
            }
        }
    }

    fn run(corpus: &Corpus) {
        let (Some(bytes), Some(source)) = (load(corpus), source()) else {
            return;
        };
        let pages = source.pages(&bytes).expect("pdfium extraction failed");
        assert_extraction(corpus, &pages);
        // PDFium sees fonts, so style flags must be live on real documents.
        let bold = pages
            .iter()
            .flat_map(|p| p.runs.iter())
            .filter(|r| r.bold)
            .count();
        assert!(bold > 0, "{}: expected some bold runs", corpus.file);
    }

    #[test]
    fn cnmi_section() {
        run(&CNMI);
    }

    #[test]
    fn guam_chapter() {
        run(&GUAM);
    }

    #[test]
    fn ct_practice_book() {
        run(&CT);
    }
}

#[cfg(feature = "backend-pure")]
mod pure_backend {
    use super::*;
    use pdf_untangle::extract::pure::PureSource;
    use pdf_untangle::extract::TextSource;

    fn run(corpus: &Corpus) {
        let Some(bytes) = load(corpus) else { return };
        let pages = PureSource.pages(&bytes).expect("pure extraction failed");
        assert_extraction(corpus, &pages);
    }

    #[test]
    fn cnmi_section() {
        run(&CNMI);
    }

    #[test]
    fn guam_chapter() {
        run(&GUAM);
    }

    #[test]
    fn ct_practice_book() {
        run(&CT);
    }
}

/// The default dispatch path (`runs_with_backend`) must produce pages and
/// report which backend ran, whichever features are enabled.
#[cfg(any(feature = "backend-pdfium", feature = "backend-pure"))]
#[test]
fn dispatch_extracts_cnmi() {
    let Some(bytes) = load(&CNMI) else { return };
    let (pages, backend) =
        pdf_untangle::extract::runs_with_backend(&bytes).expect("dispatch failed");
    println!("dispatched to the {backend} backend");
    assert_extraction(&CNMI, &pages);
}
