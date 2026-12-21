//! Page-furniture detection: running headers, footers, page numbers.
//!
//! A line is furniture when it sits in the top or bottom position band of its
//! page and either (a) its digit-masked text repeats across enough pages
//! ("Page 12" ≈ "Page 13" ≈ "page #"), or (b) it is a standalone page number
//! (arabic or roman, with optional dashes). Repetition is required for
//! anything wordier than a page number, so body text that merely reaches the
//! band on a full page is never stripped.
//!
//! Stripped lines are returned to the caller for accounting — Layer 3's
//! coverage invariant counts them as deliberately removed, never lost.

use std::collections::{HashMap, HashSet};

use super::input::PageRuns;

use super::Line;

/// True when a line's top/bottom edge falls in the unconditional header or
/// footer band. Fractions are measured from the page's top edge; shared with
/// the form frontend, which bypasses [`strip`] and removes rows by text.
pub(crate) fn in_edge_band(top: f32, bottom: f32) -> bool {
    top <= EDGE_BAND_TOP_PERCENT as f32 / 100.0
        || bottom >= 1.0 - EDGE_BAND_BOTTOM_PERCENT as f32 / 100.0
}

/// Top band: baselines above this fraction of the page height. Raised from
/// 0.88 to 0.93 after the directory-mode lost-line regression: OCR rows whose
/// baselines sat at ~0.88–0.92 were body lines (a "… page N of five." line
/// above a token line) that repeated across pages and were dropped as heads.
/// Real running heads sit at 0.95+ on the corpus pages (CNMI's two-line head,
/// CT at 90% before the batch median line height shifts). Keeping a head is a
/// duplicate line; dropping body text is silent content loss, so the band is
/// deliberately conservative.
const TOP_BAND: f32 = 0.93;
/// Bottom band: baselines below this fraction of the page height. Kept
/// tighter than the top band because dense body pages run text down to ~11%.
const BOTTOM_BAND: f32 = 0.10;
/// Unconditional header/footer band (owner rule, 2026-12-21): every line whose
/// baseline lies this close to the true page edge is page furniture, whether
/// or not it repeats, carries a folio, or has a separator line. The sample's
/// heads sit at 0.96 and footers at 0.04; body text stops at 0.16 on the
/// densest page, so this band never reaches content. It is deliberately
/// narrower than the repetition bands above, which still catch running heads
/// that sit slightly lower and repeat across pages.
pub(crate) const EDGE_BAND_TOP_PERCENT: usize = 7;
pub(crate) const EDGE_BAND_BOTTOM_PERCENT: usize = 6;
/// Minimum distinct pages a masked text must appear on to count as repeated
/// furniture (relaxed to 2 for documents of at most 3 pages).
const MIN_REPEAT_PAGES: usize = 3;

/// Uppercase document identifiers such as `GH-2026-1221` in a line.
///
/// At least two ASCII letters, at least two hyphen-separated digit groups and
/// four digits total; this is deliberately narrower than a generic word so
/// body prose is not touched.
fn document_ids(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')) {
        if !(8..=24).contains(&token.len()) || !token.contains('-') {
            continue;
        }
        let letters = token.chars().filter(|c| c.is_ascii_uppercase()).count();
        let digits = token.chars().filter(|c| c.is_ascii_digit()).count();
        let groups =
            token.split('-').filter(|part| part.chars().all(|c| c.is_ascii_digit())).count();
        if letters >= 2 && digits >= 4 && groups >= 2 {
            out.push(token.trim_matches('-').to_string());
        }
    }
    out
}

/// Removes `id` only when it is embedded between non-space characters, which
/// is the fused form; a standalone identifier line is handled by the edge band.
fn remove_embedded(text: &mut String, id: &str) {
    let mut search = 0;
    while let Some(offset) = text[search..].find(id) {
        let start = search + offset;
        let end = start + id.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        let embedded = before.is_some_and(|c| !c.is_whitespace() && c != '(' && c != '（')
            && after.is_some_and(|c| !c.is_whitespace() && c != ')' && c != '）');
        if embedded {
            text.replace_range(start..end, "");
            search = start;
        } else {
            search = end;
        }
    }
}

#[derive(PartialEq, Eq, Hash, Clone, Copy)]
enum Band {
    Top,
    Bottom,
}

/// Remove furniture lines from `lines`, returning them (in reading order).
pub fn strip(lines: &mut Vec<Line>, pages: &[PageRuns]) -> Vec<Line> {
    let n_pages = pages.len();
    let min_repeat = if n_pages <= 3 { 2 } else { MIN_REPEAT_PAGES };

    let band_of = |line: &Line| -> Option<Band> {
        let page = line.pages.first().copied()?;
        let height = pages.get(page)?.height;
        if height <= 0.0 {
            return None;
        }
        let frac = line.baseline / height;
        if frac >= TOP_BAND {
            Some(Band::Top)
        } else if frac <= BOTTOM_BAND {
            Some(Band::Bottom)
        } else {
            None
        }
    };

    let edge_of = |line: &Line| -> bool {
        let Some(page) = line.pages.first().copied() else {
            return false;
        };
        let Some(height) = pages.get(page).map(|page| page.height).filter(|h| *h > 0.0) else {
            return false;
        };
        let frac = line.baseline / height;
        frac >= 1.0 - EDGE_BAND_TOP_PERCENT as f32 / 100.0
            || frac <= EDGE_BAND_BOTTOM_PERCENT as f32 / 100.0
    };

    // Pass 1: how many distinct pages does each banded masked text occur on?
    let mut seen: HashMap<(Band, String), Vec<usize>> = HashMap::new();
    for line in lines.iter() {
        if let Some(band) = band_of(line) {
            let key = (band, mask(&line.text));
            let page = line.pages[0];
            let entry = seen.entry(key).or_default();
            if entry.last() != Some(&page) {
                entry.push(page);
            }
        }
    }

    // A masked key that also occurs **outside** the bands on some page is
    // body text that repeats across pages (synthetic scan fixtures do this;
    // `watermark_scan.pdf` measured 12.63% CER from its top and bottom body
    // lines being dropped), not a running head — a real head never reappears
    // mid-page. Body-first is the safe direction: the cost of keeping a
    // repeated head is one duplicate line, the cost of dropping a body line
    // is real content loss.
    // "Outside the bands" means clear of both band edges. The margin stays
    // small (2% of page height) so the 0.89–0.91 grey zone just under the top
    // band counts as body: a body line that repeats there must protect its
    // banded copies too. The earlier 5% margin existed only while the top band
    // reached down to 0.88; with 0.93 that much clearance would let a
    // misclassified body key stay dropped. Cost of over-exempting is a kept
    // running head (duplicate line), never lost body text.
    const BAND_CLEARANCE: f32 = 0.02;
    let mut keys_outside_bands: HashSet<String> = HashSet::new();
    for line in lines.iter() {
        if band_of(line).is_some() {
            continue;
        }
        let page = line.pages.first().copied();
        let height = page.and_then(|p| pages.get(p)).map(|pg| pg.height);
        if let Some(height) = height.filter(|h| *h > 0.0) {
            let frac = line.baseline / height;
            let deep = frac < TOP_BAND - BAND_CLEARANCE && frac > BOTTOM_BAND + BAND_CLEARANCE;
            if deep {
                keys_outside_bands.insert(mask(&line.text));
            }
        }
    }

    // Document identifiers seen in an edge band (a header like "GH-2026-1221")
    // are furniture even when they occur once and get fused into a body line
    // by pdf-inspector's line grouper on a rotated page. Collect the tokens
    // first, then drop them from prose lines only; the document's own metadata
    // line ("文档编号：…") is left alone.
    let document_ids: HashSet<String> = lines
        .iter()
        .filter(|line| edge_of(line))
        .flat_map(|line| document_ids(&line.text))
        .collect();

    // Pass 2: strip repeated banded lines and standalone page numbers.
    let mut stripped = Vec::new();
    lines.retain(|line| {
        // Owner rule: the header/footer band is removed as a band. Repetition,
        // folio shape and separator lines are not required — per-page headers
        // and the boilerplate that varies page to page must go too.
        if edge_of(line) && line.pages.len() == 1 {
            stripped.push(line.clone());
            return false;
        }
        let Some(band) = band_of(line) else {
            return true;
        };
        let masked = mask(&line.text);
        let repeats = seen.get(&(band, masked.clone())).map(|pages| pages.len()).unwrap_or(0);
        let body_key = keys_outside_bands.contains(&masked);
        // A repeated line hugging the bottom-right corner is a copier stamp
        // or date seal, not a running footer: its x0 starts far to the right
        // while real footers align with the body's left edge. Keep it — GT
        // counts these as content (`watermark_scan.pdf`'s "Scanned by Office
        // Copier" lines measured 3.9% CER while dropped), and pure folios
        // are still caught by `is_page_number`.
        let corner_stamp = band == Band::Bottom
            && line.pages.first().copied().is_some_and(|p| {
                pages.get(p).is_some_and(|pg| pg.width > 0.0 && line.x0 / pg.width >= 0.6)
            });
        if (repeats >= min_repeat && !body_key && !corner_stamp) || is_page_number(&masked) {
            stripped.push(line.clone());
            false
        } else {
            true
        }
    });
    // Pass 2b: remove a document identifier that leaked into a prose line.
    if !document_ids.is_empty() {
        for line in lines.iter_mut() {
            if edge_of(line) || line.text.contains("编号") {
                continue;
            }
            for id in &document_ids {
                remove_embedded(&mut line.text, id);
            }
        }
    }
    // Pass 3: banded lines whose masked text is a stripped furniture key plus
    // a glued-on fragment. A side-band element sharing a baseline with a
    // running head (a vertical stamp on the right edge) gets clustered into
    // the same row, so the row's masked text is the head's key with extra
    // text inside — without this pass the corrupted key survives as body
    // text (measured on `native_text_scan.pdf`: a right-edge "申酉" glued
    // onto every header line kept them from matching the repeated key).
    // Substring containment, not prefix/suffix: the glue can also land in the
    // middle (row re-sorting). Guarded by (a) the key itself already
    // repeating across ≥ min_repeat pages in the same band, and (b) the key
    // covering most of the line, so body text that merely shares a few words
    // with a head is never dropped.
    let mut keys: Vec<(Band, String)> = stripped
        .iter()
        .filter_map(|l| band_of(l).map(|b| (b, mask(&l.text))))
        .filter(|(_, k)| k.len() >= 8)
        .collect();
    keys.sort_by_key(|(_, k)| std::cmp::Reverse(k.len()));
    keys.dedup();
    if !keys.is_empty() {
        lines.retain(|line| {
            let Some(band) = band_of(line) else {
                return true;
            };
            let masked = mask(&line.text);
            let variant = keys.iter().any(|(kb, key)| {
                *kb == band
                    && masked.contains(key)
                    && masked.len() < key.len() + key.len() / 2
                    && seen.get(&(band, key.clone())).map(|p| p.len()).unwrap_or(0) >= min_repeat
            });
            if variant {
                stripped.push(line.clone());
                false
            } else {
                true
            }
        });
    }
    stripped
}

/// Normalize text for cross-page comparison: lowercase, every digit run —
/// including an attached letter suffix ("4A", "12b") — masked to `#`,
/// whitespace collapsed.
pub fn mask(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_digits = false;
    let mut in_space = false;
    for c in text.trim().chars() {
        if c.is_ascii_digit() || (in_digits && c.is_ascii_alphabetic()) {
            if !in_digits {
                out.push('#');
            }
            in_digits = true;
            in_space = false;
        } else if c.is_whitespace() {
            if !in_space && !out.is_empty() {
                out.push(' ');
            }
            in_space = true;
            in_digits = false;
        } else {
            out.extend(c.to_lowercase());
            in_digits = false;
            in_space = false;
        }
    }
    out.trim_end().to_string()
}

/// A standalone page number: masked digits or a well-formed roman numeral,
/// optionally decorated ("#", "- # -", "page #", "xiv").
fn is_page_number(masked: &str) -> bool {
    let core = masked.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '-' | '\u{2013}' | '\u{2014}' | '.')
    });
    let core = core.strip_prefix("page ").map(str::trim_start).unwrap_or(core);
    core == "#" || is_roman_numeral(core)
}

/// Whether `text` is a canonical lowercase roman numeral (i … mmmcmxcix).
fn is_roman_numeral(text: &str) -> bool {
    let Some(value) = roman_value(text) else { return false };
    value > 0 && to_roman(value) == text
}

fn roman_value(text: &str) -> Option<u32> {
    let mut total = 0u32;
    let mut previous = 0u32;
    for c in text.chars().rev() {
        let value = match c {
            'i' => 1,
            'v' => 5,
            'x' => 10,
            'l' => 50,
            'c' => 100,
            'd' => 500,
            'm' => 1000,
            _ => return None,
        };
        if value < previous {
            total = total.checked_sub(value)?;
        } else {
            total = total.checked_add(value)?;
            previous = value;
        }
    }
    Some(total)
}

fn to_roman(mut value: u32) -> String {
    const STEPS: [(u32, &str); 13] = [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    let mut out = String::new();
    for (amount, sign) in STEPS {
        while value >= amount {
            out.push_str(sign);
            value -= amount;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::reconstruct;
    use crate::layout::testutil::{body_lines, page, run};

    #[test]
    fn fused_document_id_is_removed_from_prose_only() {
        // The identifier sits in the top edge band once; pdf-inspector fuses
        // it into a body line on a rotated page. It must be removed there but
        // kept in the document's own metadata line.
        let runs = vec![
            run("GH-2026-1221", 60.0, 784.0, 10.0, 0),
            run("先过滤再旋转，页GH-2026-1221旋转页的页眉", 60.0, 700.0, 10.0, 0),
            run("文档编号：GH-2026-1221版本：1.0", 60.0, 650.0, 10.0, 0),
        ];
        let layout = reconstruct(&[page(runs)]);
        let text = layout.text();
        assert!(!text.contains("页GH-2026-1221旋转"), "fused id removed: {text}");
        assert!(text.contains("文档编号：GH-2026-1221版本"), "metadata kept: {text}");
    }

    #[test]
    fn masking_equates_page_numbers() {
        assert_eq!(mask("Page 12"), mask("Page 13"));
        assert_eq!(mask("TITLE 1:  GOVERNMENT"), "title #: government");
        assert_ne!(mask("Rule 1.8"), mask("Rule 12"));
        assert_eq!(mask("Rule 1.8"), mask("Rule 2.3"));
    }

    #[test]
    fn standalone_page_numbers_detected() {
        assert!(is_page_number(&mask("12")));
        assert!(is_page_number(&mask("- 12 -")));
        assert!(is_page_number(&mask("Page 7")));
        assert!(is_page_number(&mask("xiv")));
        assert!(!is_page_number(&mask("Rule 12 continued")));
        assert!(!is_page_number(&mask("mild"))); // roman-lookalike chars, not a numeral
        assert!(!is_page_number(&mask(""))); // the roman branch must not match empty
    }

    #[test]
    fn repeated_headers_and_page_numbers_stripped_with_accounting() {
        let mut pages_vec = Vec::new();
        for p in 0..4 {
            let mut runs = vec![
                run("MY RUNNING HEAD", 240.0, 772.0, 9.0, p),
                run(&format!("{}", p + 1), 300.0, 40.0, 10.0, p),
            ];
            let second = format!("and differs on page {p} entirely");
            runs.extend(body_lines(
                &["unique body sentence that continues along", &second],
                72.0,
                620.0,
                12.0,
                p,
            ));
            pages_vec.push(page(runs));
        }
        let layout = reconstruct(&pages_vec);
        let text = layout.text();
        assert!(!text.contains("MY RUNNING HEAD"), "header must be stripped");
        assert_eq!(layout.furniture.len(), 8, "4 headers + 4 page numbers recorded");
        assert!(text.contains("unique body sentence"));
    }

    #[test]
    fn body_text_in_band_is_kept_without_repetition() {
        // A dense page whose last body line dips into the bottom band.
        let mut runs = body_lines(&["body body body"], 72.0, 700.0, 12.0, 0);
        runs.push(run("reinstated in its entirety.", 72.0, 60.0, 10.0, 0));
        let layout = reconstruct(&[page(runs)]);
        assert!(layout.text().contains("reinstated in its entirety."));
        assert!(layout.furniture.is_empty());
    }
}
#[cfg(test)]
mod glue_tests {
    use crate::layout::reconstruct;
    use crate::layout::testutil::{body_lines, page, run};

    #[test]
    fn side_band_glue_on_running_head_is_stripped() {
        // Every page's head has a right-edge vertical stamp glued onto the
        // same row by baseline clustering ("申酉"); the corrupted key must
        // still be recognized as the repeated running head.
        let mut pages_vec = Vec::new();
        for p in 0..3 {
            let mut runs = vec![
                run(
                    &format!(
                        "Page {} summary paragraph line {}: this native text block is a header note.",
                        p + 1,
                        6
                    ),
                    96.0,
                    772.0,
                    9.0,
                    p,
                ),
                run(
                    &format!(
                        "Page {} summary paragraph line {}: this native text block is a header note. 申酉",
                        p + 1,
                        2
                    ),
                    97.8,
                    758.0,
                    9.0,
                    p,
                ),
                run("申酉", 575.0, 745.0, 18.0, p),
            ];
            runs.extend(body_lines(
                &["unique body sentence that continues along"],
                72.0,
                620.0,
                12.0,
                p,
            ));
            pages_vec.push(page(runs));
        }
        let layout = reconstruct(&pages_vec);
        let text = layout.text();
        assert!(!text.contains("header note. 申酉"), "glued head must be stripped:\n{text}");
        assert!(!text.contains("Page 1 summary"), "clean head must be stripped:\n{text}");
        assert!(text.contains("unique body sentence"));
    }
}
#[cfg(test)]
mod body_repeat_tests {
    use crate::layout::reconstruct;
    use crate::layout::testutil::{body_lines, page, run};

    #[test]
    fn body_line_repeated_on_every_page_survives() {
        // watermark_scan.pdf's fixture: every page starts and ends with the
        // same long body line. Digit masking makes it a cross-page key, but
        // the same key occurs outside the bands, so it is body text.
        let mut pages_vec = Vec::new();
        for p in 0..3 {
            let mut runs = body_lines(
                &["第1页第1行这是一份扫描件正文内容用于验证水印场景下的识别完整性测试"],
                72.0,
                780.0,
                12.0,
                p,
            );
            // Same body text mid-page (only the row number differs, which
            // masking folds) — the off-band occurrence is what keeps the
            // banded copies alive.
            runs.extend(body_lines(
                &["第1页第2行这是一份扫描件正文内容用于验证水印场景下的识别完整性测试"],
                72.0,
                400.0,
                12.0,
                p,
            ));
            runs.extend(body_lines(
                &["第1页第22行这是一份扫描件正文内容用于验证水印场景下的识别完整性测试"],
                72.0,
                48.0,
                12.0,
                p,
            ));
            pages_vec.push(page(runs));
        }
        let layout = reconstruct(&pages_vec);
        let text = layout.text();
        // Owner rule (2026-12-21): the header/footer band is removed as a
        // band, so a body-shaped line sitting in it goes too. The off-band
        // occurrence of the same key survives, and so does the body itself.
        assert!(
            !text.contains("第1页第1行这是一份扫描件正文内容"),
            "edge-band line must be stripped:\n{text}"
        );
        assert!(
            text.contains("第1页第2行这是一份扫描件正文内容"),
            "mid-page body line dropped:\n{text}"
        );
    }

    #[test]
    fn repeated_body_line_below_top_band_survives() {
        // Directory-mode regression fixture shape: a body line at ~0.91 of
        // the page height repeats verbatim (digits masked) on every page.
        // At the old 0.88 band it was dropped as a running head; at 0.93 it
        // stays body text even though it never occurs deeper in the page.
        let mut pages_vec = Vec::new();
        for p in 0..3 {
            let mut runs = vec![run(
                &format!("SightRead sample page {} of five. token SIGHR-P{}-1797", p + 1, p + 1),
                72.0,
                721.0,
                10.0,
                p,
            )];
            runs.extend(body_lines(
                &["unique body sentence that continues along"],
                72.0,
                620.0,
                12.0,
                p,
            ));
            pages_vec.push(page(runs));
        }
        let layout = reconstruct(&pages_vec);
        let text = layout.text();
        assert!(
            text.contains("token SIGHR-P1-1797"),
            "body line at 0.91 must not be treated as a running head:\n{text}"
        );
        assert!(layout.furniture.is_empty(), "nothing may be recorded as furniture");
    }

    #[test]
    fn running_head_without_off_band_occurrence_is_stripped() {
        let mut pages_vec = Vec::new();
        for p in 0..3 {
            let mut runs =
                vec![run(&format!("Page {} of the report header", p + 1), 96.0, 772.0, 9.0, p)];
            runs.extend(body_lines(
                &["unique body sentence that continues along"],
                72.0,
                620.0,
                12.0,
                p,
            ));
            pages_vec.push(page(runs));
        }
        let layout = reconstruct(&pages_vec);
        assert!(!layout.text().contains("report header"), "head kept: {}", layout.text());
    }
}
