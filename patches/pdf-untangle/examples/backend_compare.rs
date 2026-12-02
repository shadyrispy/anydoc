//! Decision-gate harness: run both extraction backends over the corpus PDFs
//! in `tests/corpus-cache/` and print a comparison table (run counts, text
//! volume, style-flag availability, timing, spot-check phrases).
//!
//! Requires both backend features and the corpus cache:
//!
//! ```sh
//! scripts/fetch-pdfium.sh   # once, for the pdfium library
//! cargo run --example backend_compare --features backend-pdfium,backend-pure
//! ```

use std::time::Instant;

use pdf_untangle::extract::{PageRuns, TextSource};

/// (file, phrases that must appear in the extracted text).
const CORPUS: &[(&str, &[&str])] = &[
    ("tests/corpus-cache/cnmi-t1-2051.pdf", &["Commonwealth"]),
    ("tests/corpus-cache/guam-1gc001.pdf", &["Guam"]),
    (
        "tests/corpus-cache/ct-practice-book.pdf",
        &["Superior Court", "Practice Book"],
    ),
];

struct Report {
    pages: usize,
    runs: usize,
    chars: usize,
    bold_runs: usize,
    italic_runs: usize,
    fonts: usize,
    ms: u128,
    phrase_hits: Vec<(String, bool)>,
}

fn survey(pages: &[PageRuns], phrases: &[&str], ms: u128) -> Report {
    let all: String = pages
        .iter()
        .flat_map(|p| p.runs.iter())
        .map(|r| format!("{} ", r.text))
        .collect();
    let mut fonts: Vec<&str> = pages
        .iter()
        .flat_map(|p| p.runs.iter())
        .filter_map(|r| r.font.as_deref())
        .collect();
    fonts.sort_unstable();
    fonts.dedup();
    Report {
        pages: pages.len(),
        runs: pages.iter().map(|p| p.runs.len()).sum(),
        chars: all.chars().count(),
        bold_runs: pages
            .iter()
            .flat_map(|p| p.runs.iter())
            .filter(|r| r.bold)
            .count(),
        italic_runs: pages
            .iter()
            .flat_map(|p| p.runs.iter())
            .filter(|r| r.italic)
            .count(),
        fonts: fonts.len(),
        ms,
        phrase_hits: phrases
            .iter()
            .map(|ph| (ph.to_string(), all.contains(ph)))
            .collect(),
    }
}

fn print_report(label: &str, r: &Report) {
    let phrases: Vec<String> = r
        .phrase_hits
        .iter()
        .map(|(p, hit)| format!("{p:?}={}", if *hit { "hit" } else { "MISS" }))
        .collect();
    println!(
        "  {label:7} pages={:<4} runs={:<6} chars={:<8} bold={:<5} italic={:<4} fonts={:<3} {:>6} ms  {}",
        r.pages,
        r.runs,
        r.chars,
        r.bold_runs,
        r.italic_runs,
        r.fonts,
        r.ms,
        phrases.join(" ")
    );
}

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let pdfium = pdf_untangle::extract::pdfium::PdfiumSource::new();
    for (file, phrases) in CORPUS {
        let bytes = match std::fs::read(file) {
            Ok(b) => b,
            Err(e) => {
                println!("{file}: SKIP ({e})");
                continue;
            }
        };
        println!("{file} ({} KiB)", bytes.len() / 1024);
        match &pdfium {
            Ok(source) => {
                let t = Instant::now();
                let pages = source.pages(&bytes)?;
                print_report("pdfium", &survey(&pages, phrases, t.elapsed().as_millis()));
            }
            Err(e) => println!("  pdfium  UNAVAILABLE: {e:#}"),
        }
        let t = Instant::now();
        match pdf_untangle::extract::pure::PureSource.pages(&bytes) {
            Ok(pages) => {
                print_report("pure", &survey(&pages, phrases, t.elapsed().as_millis()));
            }
            Err(e) => println!("  pure    FAILED: {e:#}"),
        }
    }
    Ok(())
}
