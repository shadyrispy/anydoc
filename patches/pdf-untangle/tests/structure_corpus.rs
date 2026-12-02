//! Live-corpus integration tests for Layer-3 structure detection, plus the
//! golden Layer-3 JSONL outputs.
//!
//! Like the Layer-1/2 corpus tests, these run against real jurisdiction PDFs
//! cached in `tests/corpus-cache/` (git-ignored; see the README dev section
//! for the fetch commands) and are opt-in so offline/CI runs stay green:
//!
//! ```sh
//! PDF_UNTANGLE_CORPUS_TESTS=1 cargo test --all-features -- --nocapture
//! ```
//!
//! The golden outputs under `tests/golden/layer3/` are pinned to the pure
//! backend (see `tests/golden/layer3/MANIFEST.toml`). After a deliberate
//! behavior change, regenerate them and review the diff:
//!
//! ```sh
//! PDF_UNTANGLE_CORPUS_TESTS=1 UPDATE_GOLDEN=1 cargo test --test structure_corpus
//! ```
#![cfg(feature = "backend-pure")]

use pdf_untangle::extract::pure::PureSource;
use pdf_untangle::extract::TextSource;
use pdf_untangle::output::write_jsonl;
use pdf_untangle::{layout, structure, Document, Profile};

const CNMI_RULES: &str = "tests/corpus-cache/cnmi-rules-r05.pdf";
const CNMI_STATUTE: &str = "tests/corpus-cache/cnmi-t1-2051.pdf";
const GUAM_GCA_T1C1: &str = "tests/corpus-cache/guam-1gc001.pdf";
const GUAM_GCA_T7C2: &str = "tests/corpus-cache/guam-7gc002.pdf";
const GUAM_GRCP: &str = "tests/corpus-cache/guam-grcp-2024-04-01.pdf";
const MAINE_RULE_11: &str = "tests/corpus-cache/maine-civ-rule11-2023-11-15.pdf";
const MAINE_RULE_12: &str = "tests/corpus-cache/maine-civ-rule12-2023-11-15.pdf";
const MAINE_RULE_14: &str = "tests/corpus-cache/maine-civ-rule14-2018-07-11.pdf";
const MAINE_CONSOLIDATED: &str = "tests/corpus-cache/maine-civ-consolidated-2026-06-01.pdf";
const CT_PRACTICE_BOOK: &str = "tests/corpus-cache/ct-practice-book.pdf";
const KY_362_150: &str = "tests/corpus-cache/ky-krs-362-150.pdf";
const KY_362_155: &str = "tests/corpus-cache/ky-krs-362-155.pdf";
const KY_362_160: &str = "tests/corpus-cache/ky-krs-362-160.pdf";
const PR_CIVIL: &str = "tests/corpus-cache/pr-reglas-proc-civil.pdf";
const ND_T28C01: &str = "tests/corpus-cache/nd-cencode-t28c01.pdf";
const ND_T02C01_STUB: &str = "tests/corpus-cache/nd-cencode-t02c01.pdf";
const WY_TITLE1: &str = "tests/corpus-cache/wy-statutes-title01.pdf";

/// The coverage floor `pdf-untangle check` enforces; asserted here on every
/// corpus document (docs/DESIGN.md §4).
const COVERAGE_FLOOR: f32 = 0.98;

/// Extract a corpus PDF with the pure backend (the golden pin), or `None`
/// (after printing why) if this test should be skipped.
fn extract(path: &str, profile: &str) -> Option<Document> {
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
    let profile = Profile::builtin(profile).expect("built-in profile");
    let pages = PureSource.pages(&bytes).expect("pure extraction failed");
    let layout = layout::reconstruct(&pages);
    let source_file = std::path::Path::new(path)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    Some(structure::detect(&layout, &profile, &source_file).expect("structure detection failed"))
}

/// The invariants `pdf-untangle check` enforces, asserted on every document.
fn assert_check_passes(doc: &Document, path: &str) {
    assert!(
        doc.line_coverage >= COVERAGE_FLOOR,
        "{path}: coverage {:.2}% below {:.0}% floor; unconsumed: {:#?}",
        doc.line_coverage * 100.0,
        COVERAGE_FLOOR * 100.0,
        doc.unconsumed_lines
    );
    assert!(!doc.provisions.is_empty(), "{path}: no provisions");
    assert!(
        doc.sequence_duplicates.is_empty(),
        "{path}: duplicate numbers {:?}",
        doc.sequence_duplicates
    );
    // Accounting must be complete: every line lands in exactly one class.
    assert_eq!(
        doc.lines_total,
        doc.lines_consumed + doc.lines_skipped + doc.lines_furniture + doc.unconsumed_lines.len(),
        "{path}: line accounting does not add up"
    );
}

/// Compare (or with `UPDATE_GOLDEN=1`, rewrite) a golden Layer-3 JSONL file.
/// `truncate` keeps committed goldens small for the 151-page rules set.
fn check_golden(doc: &Document, golden: &str, truncate: Option<usize>) {
    let take = truncate.unwrap_or(doc.provisions.len());
    let mut buf = Vec::new();
    write_jsonl(&mut buf, &doc.provisions[..take.min(doc.provisions.len())])
        .expect("serializing provisions");
    let text = String::from_utf8(buf).expect("JSONL is UTF-8");
    let path = format!("tests/golden/layer3/{golden}");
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
fn cnmi_rules_full_set() {
    let Some(doc) = extract(CNMI_RULES, "cnmi-rules") else {
        return;
    };
    assert_check_passes(&doc, CNMI_RULES);

    // The 2019 NMI Rules of Civil Procedure: Rules 1–86 plus eleven dotted
    // insertions (7.1, 23.1, 23.2, 44.1, 45.1, 62.1, 65.1, 71.1, 71.2,
    // 82.1, 82.2) = 97 provisions, no gaps, no duplicates.
    assert_eq!(doc.provisions.len(), 97);
    assert!(
        doc.sequence_gaps.is_empty(),
        "gaps: {:?}",
        doc.sequence_gaps
    );
    assert_eq!(doc.provisions[0].citation, "NMI R. Civ. P. 1");
    assert_eq!(doc.provisions.last().unwrap().citation, "NMI R. Civ. P. 86");

    // Wrapped in-text cross-references ("Rule 30. By order or local rule…")
    // must not have split provisions: Rule 26 runs to Rule 27's start.
    let r26 = doc.provisions.iter().find(|p| p.number == "26").unwrap();
    assert!(r26
        .text
        .contains("By order or local rule, the court may also limit"));

    // Every rule inherits the document adoption date (no per-rule history).
    assert!(doc
        .provisions
        .iter()
        .all(|p| p.effective_date == "2019-01-09"));
    let r12 = doc.provisions.iter().find(|p| p.number == "12").unwrap();
    assert!(r12
        .heading
        .as_deref()
        .unwrap()
        .starts_with("Defenses and Objections"));
    assert!(r12.confidence_basis.contains("date from document adoption"));

    // Committee "Notes" blocks are skipped (recorded), not merged into text.
    assert!(
        !r26.text.contains("[1]"),
        "committee notes leaked into text"
    );
    assert!(doc.lines_skipped > 400, "skipped: {}", doc.lines_skipped);

    check_golden(&doc, "cnmi-rules-r05.head.jsonl", Some(10));
}

#[test]
fn guam_gca_chapter_title1() {
    let Some(doc) = extract(GUAM_GCA_T1C1, "guam-gca") else {
        return;
    };
    assert_check_passes(&doc, GUAM_GCA_T1C1);

    // Title 1, Chapter 1: §§ 100-106. The chapter's section list mirrors the
    // real headings exactly; toc_restart must discard that first pass.
    assert_eq!(doc.provisions.len(), 7);
    assert!(doc
        .warnings
        .iter()
        .any(|w| w.contains("table-of-contents pass discarded")));
    assert!(doc.sequence_gaps.is_empty());

    let p = &doc.provisions[0];
    assert_eq!(p.citation, "1 GCA § 100"); // {title} from the running head
    assert_eq!(p.heading.as_deref(), Some("Laws Applicable to Guam."));
    assert!(p.text.starts_with("The Laws in force in Guam"));
    // "Amended by P.L. 27-077:2 (Apr. 26, 2004)": last SOURCE date wins.
    assert_eq!(p.effective_date, "2004-04-26");
    assert!(p.history.as_deref().unwrap().starts_with("SOURCE:"));
    // COMPILER'S COMMENT annotations are skipped, not merged into text.
    assert!(!p.text.contains("COMPILER"));

    check_golden(&doc, "guam-1gc001.jsonl", None);
}

#[test]
fn guam_gca_chapter_title7() {
    let Some(doc) = extract(GUAM_GCA_T7C2, "guam-gca") else {
        return;
    };
    assert_check_passes(&doc, GUAM_GCA_T7C2);

    // Title 7, Chapter 2 (Courts of Justice): §§ 2101-2104, behind a
    // title-level INTRODUCTORY NOTE and the chapter section list.
    assert_eq!(doc.provisions.len(), 4);
    assert_eq!(doc.provisions[0].citation, "7 GCA § 2101");
    assert_eq!(doc.provisions.last().unwrap().citation, "7 GCA § 2104");
    assert!(doc.provisions[0]
        .text
        .starts_with("(a) The Courts of justice of Guam"));

    check_golden(&doc, "guam-7gc002.jsonl", None);
}

#[test]
fn guam_rules_civil_procedure() {
    let Some(doc) = extract(GUAM_GRCP, "guam-rules") else {
        return;
    };
    assert_check_passes(&doc, GUAM_GRCP);

    // GRCP as amended through 2024-04-01: Rules 1-93 plus five dotted
    // insertions (4.1, 23.1, 23.2, 44.1, 65.1) = 98 rules, no gaps. The
    // TABLE OF RULES entries carry no "Rule" prefix, so no restart needed.
    assert_eq!(doc.provisions.len(), 98);
    assert!(
        doc.sequence_gaps.is_empty(),
        "gaps: {:?}",
        doc.sequence_gaps
    );
    assert_eq!(doc.provisions[0].citation, "Guam R. Civ. P. 1");
    assert_eq!(
        doc.provisions.last().unwrap().citation,
        "Guam R. Civ. P. 93"
    );

    // Per-rule SOURCE credits: Rule 1 has a parsed amendment date.
    let r1 = &doc.provisions[0];
    assert!(r1.history.as_deref().unwrap().starts_with("SOURCE:"));
    assert_eq!(r1.effective_date, "2008-02-12");
    // Rules whose SOURCE has no full date fall back to the cover's
    // "(Amended pursuant to PRM 06-006-24, effective October 19, 2023)".
    let r2 = &doc.provisions[1];
    assert_eq!(r2.effective_date, "2023-10-19");
    assert!(r2.confidence_basis.contains("date from document adoption"));

    check_golden(&doc, "guam-grcp-2024-04-01.head.jsonl", Some(10));
}

#[test]
fn maine_per_rule_files() {
    // Rules 11 and 12 (2023 files) carry the "Includes amendments effective
    // <date>" header; the older Rule 14 file (2018) predates that header, so
    // its date is honestly the sentinel.
    for (path, num, date, basis) in [
        (
            MAINE_RULE_11,
            "11",
            "2023-11-15",
            "date from document adoption",
        ),
        (
            MAINE_RULE_12,
            "12",
            "2023-11-15",
            "date from document adoption",
        ),
        (MAINE_RULE_14, "14", "1800-01-01", "date sentinel"),
    ] {
        let Some(doc) = extract(path, "maine-rules") else {
            return;
        };
        assert_check_passes(&doc, path);
        assert_eq!(doc.provisions.len(), 1, "{path}");
        let p = &doc.provisions[0];
        assert_eq!(p.citation, format!("M.R. Civ. P. {num}"));
        assert_eq!(p.effective_date, date, "{path}");
        assert!(p.confidence_basis.contains(basis), "{path}");
        // Advisory Notes / Reporter's Notes commentary is skipped.
        assert!(!p.text.contains("Advisory"), "{path}: notes leaked");
        assert!(doc.lines_skipped > 50, "{path}: notes should be skipped");
    }

    let doc = extract(MAINE_RULE_11, "maine-rules").unwrap();
    check_golden(&doc, "maine-civ-rule11-2023-11-15.jsonl", None);
}

#[test]
fn maine_consolidated_set() {
    let Some(doc) = extract(MAINE_CONSOLIDATED, "maine-rules") else {
        return;
    };
    assert_check_passes(&doc, MAINE_CONSOLIDATED);

    // The 2026-06-01 consolidated M.R. Civ. P.: 163 rules (1-93 with
    // lettered insertions, then the Family Division rules 100-140).
    // Rules 72-76B were abrogated and 94-99 never existed — declared as
    // expected_gaps, so the sequence check stays clean.
    assert_eq!(doc.provisions.len(), 163);
    assert!(
        doc.sequence_gaps.is_empty(),
        "gaps: {:?}",
        doc.sequence_gaps
    );
    assert!(doc
        .warnings
        .iter()
        .any(|w| w.contains("table-of-contents pass discarded")));
    assert_eq!(doc.provisions[0].citation, "M.R. Civ. P. 1");
    assert_eq!(doc.provisions.last().unwrap().citation, "M.R. Civ. P. 140");
    assert!(doc.provisions[0].text.starts_with("These rules govern"));
    assert!(doc
        .provisions
        .iter()
        .all(|p| p.effective_date == "2026-06-01"));
    let r4a = doc.provisions.iter().find(|p| p.number == "4A").unwrap();
    assert!(r4a.heading.as_deref().unwrap().contains("ATTACHMENT"));

    check_golden(
        &doc,
        "maine-civ-consolidated-2026-06-01.head.jsonl",
        Some(10),
    );
}

#[test]
fn connecticut_practice_book_stress_test() {
    let Some(doc) = extract(CT_PRACTICE_BOOK, "connecticut-practice-book") else {
        return;
    };
    assert_check_passes(&doc, CT_PRACTICE_BOOK);

    // The 2026 revision: 1530 numbered sections, Superior Court rules
    // (chapters 1-44) through the Rules of Appellate Procedure (60-86);
    // chapters 45-59 do not exist (expected_gaps).
    assert_eq!(doc.provisions.len(), 1530);
    assert!(
        doc.sequence_gaps.is_empty(),
        "gaps: {:?}",
        doc.sequence_gaps
    );
    assert_eq!(doc.provisions[0].citation, "Conn. Practice Book § 1-1");
    assert_eq!(
        doc.provisions.last().unwrap().citation,
        "Conn. Practice Book § 86-2"
    );

    // Lettered chapter/section numbering orders correctly (juvenile 32a).
    assert!(doc.provisions.iter().any(|p| p.number == "32a-1"));

    // Credits before AND after the body both land in history, never text;
    // the last take-effect date wins.
    let p = doc.provisions.iter().find(|p| p.number == "1-1").unwrap();
    let history = p.history.as_deref().unwrap();
    assert!(history.contains("(P.B. 1978-1997, Sec. 1.)"));
    assert!(!p.text.contains("(P.B."));
    assert_eq!(p.effective_date, "2012-01-01");

    // The stop marker keeps the trailing forms appendix (whose credit lines
    // look exactly like section credits) out of the final section's dates.
    let last = doc.provisions.last().unwrap();
    assert_eq!(last.effective_date, "2016-01-01");

    // Sections whose only credit is date-less ("(P.B. 1998.)") fall to the
    // sentinel and a lower confidence — honest, not masqueraded.
    let s12 = doc.provisions.iter().find(|p| p.number == "1-2").unwrap();
    assert_eq!(s12.effective_date, "1800-01-01");
    assert!(s12.confidence < 0.95);

    check_golden(&doc, "ct-practice-book.head.jsonl", Some(10));
}

#[test]
fn kentucky_per_section_files() {
    for (path, num, date, heading) in [
        (KY_362_150, "362.150", "2007-06-26", "Short title."),
        (
            KY_362_155,
            "362.155",
            "2011-01-01",
            "Definitions for KRS 362.150 to 362.360.",
        ),
        (
            KY_362_160,
            "362.160",
            "2007-06-26",
            "Interpretation of knowledge and notice.",
        ),
    ] {
        let Some(doc) = extract(path, "kentucky-krs") else {
            return;
        };
        assert_check_passes(&doc, path);
        assert_eq!(doc.provisions.len(), 1, "{path}");
        let p = &doc.provisions[0];
        assert_eq!(p.citation, format!("KRS {num}"));
        assert_eq!(p.heading.as_deref(), Some(heading), "{path}");
        // The per-section "Effective:" line is the authoritative date; the
        // newest-first "History:" block is skipped so its reverse-ordered
        // act dates stay out of the last-date-wins chain.
        assert_eq!(p.effective_date, date, "{path}");
        assert!(p.confidence_basis.contains("date parsed from history"));
        assert!(!p.text.contains("History:"), "{path}: credits leaked");
    }

    let doc = extract(KY_362_150, "kentucky-krs").unwrap();
    check_golden(&doc, "ky-krs-362-150.jsonl", None);
}

#[test]
fn puerto_rico_rules_spanish() {
    let Some(doc) = extract(PR_CIVIL, "pr-rules") else {
        return;
    };
    assert_check_passes(&doc, PR_CIVIL);

    // Reglas de Procedimiento Civil de 2009 (según enmendadas, hasta 2023):
    // Reglas 1-74 with dotted sub-rules = 334 provisions. The dot-leader
    // TABLA DE CONTENIDO matches the heading pattern, so toc_restart
    // discards the first pass.
    assert_eq!(doc.provisions.len(), 334);
    assert!(
        doc.sequence_gaps.is_empty(),
        "gaps: {:?}",
        doc.sequence_gaps
    );
    assert!(doc
        .warnings
        .iter()
        .any(|w| w.contains("table-of-contents pass discarded")));
    assert_eq!(doc.provisions[0].citation, "32 L.P.R.A. Ap. V, R. 1");
    assert_eq!(
        doc.provisions.last().unwrap().citation,
        "32 L.P.R.A. Ap. V, R. 74"
    );

    // Spanish text extracted as published, tagged es.
    let p = &doc.provisions[0];
    assert_eq!(p.language, "es");
    assert_eq!(p.heading.as_deref(), Some("Alcance de estas reglas"));
    assert!(p.text.starts_with("Estas reglas regirán"));

    // Spanish date parsing proven end-to-end: the document-level adoption
    // date comes from "… aprobada el 29 de diciembre de 2009" in the
    // front-matter footnote, through the Spanish month-name table.
    assert!(doc
        .provisions
        .iter()
        .all(|p| p.effective_date == "2009-12-29"));
    assert!(p.confidence_basis.contains("date from document adoption"));

    check_golden(&doc, "pr-reglas-proc-civil.head.jsonl", Some(10));
}

#[test]
fn cnmi_statute_per_section_file() {
    let Some(doc) = extract(CNMI_STATUTE, "cnmi-statutes") else {
        return;
    };
    assert_check_passes(&doc, CNMI_STATUTE);

    // One section per file — the degenerate-but-common shape.
    assert_eq!(doc.provisions.len(), 1);
    let p = &doc.provisions[0];
    assert_eq!(p.citation, "1 CMC § 2051"); // {title} from the running head
    assert_eq!(p.number, "2051");
    assert_eq!(p.heading.as_deref(), Some("Office of the Governor."));
    assert!(p
        .text
        .starts_with("There is in the Commonwealth government"));
    assert!(
        !p.text.contains("Commission Comment"),
        "commentary leaked into text"
    );
    assert!(p.history.as_deref().unwrap().starts_with("Source: PL 1-8"));
    // "PL 13-1 took effect February 13, 2002" sits inside the skipped
    // commentary but still feeds the date chain.
    assert_eq!(p.effective_date, "2002-02-13");
    assert!(p.confidence_basis.contains("date parsed from history"));
    assert_eq!(p.pages, [1, 6]);

    check_golden(&doc, "cnmi-t1-2051.jsonl", None);
}

#[test]
fn north_dakota_century_code_chapter() {
    let Some(doc) = extract(ND_T28C01, "north-dakota-century-code") else {
        return;
    };
    assert_check_passes(&doc, ND_T28C01);

    // Title 28, Chapter 28-01 (limitations of actions): 53 sections, full
    // title-chapter-section numbers riding in {num}, dotted insertions
    // (28-01-16.1) and repealed sections kept in sequence.
    assert_eq!(doc.provisions.len(), 53);
    assert_eq!(doc.provisions[0].citation, "N.D. Cent. Code § 28-01-01");
    assert_eq!(
        doc.provisions.last().unwrap().citation,
        "N.D. Cent. Code § 28-01-48"
    );
    assert!(doc.empty_doc_marker.is_none());
    // The free Century Code PDFs carry no per-section history; every date
    // resolves through the sentinel, visibly.
    for p in &doc.provisions {
        assert_eq!(p.effective_date, "1800-01-01", "{}", p.citation);
        assert!(p.confidence_basis.contains("sentinel"), "{}", p.citation);
    }

    check_golden(&doc, "nd-cencode-t28c01.head.jsonl", Some(10));
}

#[test]
fn north_dakota_repealed_chapter_stub_is_a_recognized_empty_document() {
    // 602 of the 1529 Century Code chapter PDFs are whole-chapter
    // disposition stubs ("[Repealed by S.L. 1947, ch. 1, § 18]") with no
    // sections at all. They must extract as VALID empty documents — zero
    // provisions, marker set, full coverage — or a full-code crawl fails on
    // every one (the 2026-07-12 ND crawl looped for two days on exactly
    // this).
    let Some(doc) = extract(ND_T02C01_STUB, "north-dakota-century-code") else {
        return;
    };
    assert!(doc.provisions.is_empty(), "{ND_T02C01_STUB}");
    assert_eq!(
        doc.empty_doc_marker.as_deref(),
        Some("[Repealed by S.L. 1947, ch. 1, § 18]")
    );
    assert!(
        doc.line_coverage >= COVERAGE_FLOOR,
        "coverage {:.2}%",
        doc.line_coverage * 100.0
    );
    assert!(doc
        .warnings
        .iter()
        .any(|w| w.contains("recognized empty document")));

    // The golden is the empty file: this stub must extract to nothing.
    check_golden(&doc, "nd-cencode-t02c01.jsonl", None);
}

#[test]
fn wyoming_statutes_title_file() {
    let Some(doc) = extract(WY_TITLE1, "wyoming-statutes") else {
        return;
    };
    assert_check_passes(&doc, WY_TITLE1);

    // Title 1 (Code of Civil Procedure): one compressed PDF, 43 chapters,
    // 1034 sections.
    assert_eq!(doc.provisions.len(), 1034);
    assert_eq!(doc.provisions[0].citation, "Wyo. Stat. § 1-1-101");
    assert_eq!(
        doc.provisions.last().unwrap().citation,
        "Wyo. Stat. § 1-43-104"
    );

    check_golden(&doc, "wy-statutes-title01.head.jsonl", Some(10));
}
