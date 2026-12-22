//! Page-furniture detection: running headers, footers, page numbers.
//!
//! A line is furniture when it sits in the top or bottom position band of its
//! page and either (a) its digit-masked text repeats across enough pages
//! ("Page 12" ≈ "Page 13" ≈ "page #"), or (b) it is a standalone page number
//! (arabic or roman, with optional dashes). Repetition is required for
//! anything wordier than a page number, so body text that merely reaches the
//! band on a full page is never stripped.
//!
//! The unconditional edge band (the outer few percent of the page) is
//! additionally guarded by content shape: a wide line, a line with real body
//! text, or a line that is not a folio/URL/date/pure-number shape is kept even
//! when it touches the edge. Invoices put their title on the top edge, tables
//! put their caption there, and copier stamps sit at the bottom; dropping the
//! band wholesale lost those lines.
//!
//! Stripped lines are returned to the caller for accounting — Layer 3's
//! coverage invariant counts them as deliberately removed, never lost.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::input::PageRuns;

use super::Line;

/// True when a line's top/bottom edge falls in the unconditional header or
/// footer band. Fractions are measured from the page's top edge; shared with
/// the form frontend, which bypasses [`strip`] and removes rows by text.
///
/// `text`, `width` and `page_width` feed [`edge_band_protects`], so a content
/// line in the band is not reported as furniture.
pub(crate) fn in_edge_band(
    top: f32,
    bottom: f32,
    text: &str,
    width: f32,
    page_width: f32,
    line_size: f32,
    body_size: f32,
    isolated: bool,
) -> bool {
    if edge_band_protects(text, width, page_width, line_size, body_size, isolated) {
        return false;
    }
    top <= EDGE_BAND_TOP_PERCENT as f32 / 100.0
        || bottom >= 1.0 - EDGE_BAND_BOTTOM_PERCENT as f32 / 100.0
}

/// True when a line in the unconditional edge band is real content.
///
/// The band is a position heuristic; position alone cannot tell an invoice
/// title or a copier stamp from a running head. These three shapes are what
/// furniture looks like instead:
/// - a wide line (≥ 35% of the page width) — heads and folios are short;
/// - a line with ≥ 8 Han characters or ≥ 12 characters — body text;
/// - anything that is not a folio/URL/date/pure-number shape.
///
/// A line set in smaller type than the document body is a running head/footer
/// even when it is long ("光辉公司内部文件 · 机密"), so size is a veto over the
/// text-shape conditions. Titles and captions at the edge are set at body size
/// or larger and stay.
pub(crate) fn edge_band_protects(
    text: &str,
    width: f32,
    page_width: f32,
    line_size: f32,
    body_size: f32,
    isolated: bool,
) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    // A head/footer floats away from the body block; a title or caption sits
    // right next to the content it belongs to.
    if isolated {
        return false;
    }
    // Furniture shapes win over the length heuristics: a footer URL or date is
    // long by nature but still furniture.
    if looks_like_edge_furniture(text) {
        return false;
    }
    if line_size > 0.0 && body_size > 0.0 && line_size < body_size * 0.85 {
        return false;
    }
    if page_width > 0.0 && width >= page_width * 0.35 {
        return true;
    }
    let han = text.chars().filter(|c| is_han(*c)).count();
    let chars = text.chars().filter(|c| !c.is_whitespace() && *c != '\u{3000}').count();
    if han >= 8 || chars >= 12 {
        return true;
    }
    // Anything that is not one of those furniture shapes is content, however
    // short (invoice labels, table captions).
    true
}

/// True for a Han ideograph (not CJK punctuation).
fn is_han(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF)
}

/// Width estimate for a layout line whose run end-x is unreliable: CJK and
/// full-width glyphs are one em, ASCII roughly half an em.
fn estimated_width(line: &Line) -> f32 {
    let ems: f32 = line.text.chars().map(|c| if c.is_ascii() { 0.5 } else { 1.0 }).sum();
    ems * line.font_size.max(0.0)
}

/// Short furniture shapes the edge band may still drop: folios, URLs, dates
/// and bare numbering. `looks_like_folio` covers page numbers and roman
/// numerals; the rest are checked here.
fn looks_like_edge_furniture(text: &str) -> bool {
    let compact: String = text.chars().filter(|c| !c.is_whitespace() && *c != '\u{3000}').collect();
    if compact.is_empty() {
        return false;
    }
    if crate::ocr::assemble::looks_like_folio(text) {
        return true;
    }
    if has_page_count_token(&compact) {
        return true;
    }
    let lower = compact.to_ascii_lowercase();
    if lower.starts_with("http") || lower.starts_with("www.") || compact.contains("://") {
        return true;
    }
    // Date/time/serial: mostly digits and date separators ("2026-01-01",
    // "2026年1月", "10:30"). A date with a label ("开票日期：…") is longer and
    // already protected by the character-count rule above.
    let mut numeric = 0usize;
    for c in compact.chars() {
        if c.is_ascii_digit()
            || matches!(
                c,
                '年' | '月' | '日' | '-' | '—' | '–' | '/' | '.' | ':' | '：' | ',' | '，'
            )
        {
            numeric += 1;
        }
    }
    let digits = compact.chars().filter(|c| c.is_ascii_digit()).count();
    if compact.chars().next().is_some_and(|c| c.is_ascii_digit())
        && digits >= 2
        && numeric * 10 >= compact.chars().count() * 7
    {
        return true;
    }
    // Bare numbering with punctuation: "1.", "(2)", "- 3 -", "4/12".
    compact.chars().all(|c| {
        c.is_ascii_digit()
            || matches!(
                c,
                '-' | '—' | '–' | '.' | '/' | '(' | ')' | '（' | '）' | '[' | ']' | '【' | '】'
            )
    })
}

/// A page count token hidden inside a longer footer: `第 5 页`, `共 6 页`,
/// `5/6`. Right-aligned footers often carry a document id before it
/// ("GH-2026-1221 · 第 5 页"), so `looks_like_folio` alone misses them.
fn has_page_count_token(text: &str) -> bool {
    let chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.len() > 20 {
        return false;
    }
    for (index, c) in chars.iter().enumerate() {
        if !matches!(c, '第' | '共') {
            continue;
        }
        let mut cursor = index + 1;
        let start = cursor;
        while cursor < chars.len() && chars[cursor].is_ascii_digit() {
            cursor += 1;
        }
        if cursor > start && chars.get(cursor) == Some(&'页') {
            return true;
        }
    }
    let compact: String = chars.into_iter().collect();
    compact.split_once('/').is_some_and(|(left, right)| {
        !left.is_empty()
            && !right.is_empty()
            && left.chars().all(|c| c.is_ascii_digit())
            && right.chars().all(|c| c.is_ascii_digit())
    })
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

    let page_of =
        |line: &Line| -> Option<&PageRuns> { line.pages.first().and_then(|page| pages.get(*page)) };
    let body_size = {
        let mut sizes: Vec<f32> =
            lines.iter().map(|line| line.font_size).filter(|size| *size > 0.0).collect();
        sizes.sort_by(f32::total_cmp);
        sizes.get(sizes.len() / 2).copied().unwrap_or(0.0)
    };
    // A line hugging the bottom-right corner is a copier stamp or date seal,
    // not a running footer: its x0 starts far to the right while real footers
    // align with the body's left edge. Checked before the edge-band rule so it
    // survives the single-page early exit too.
    let corner_stamp = |line: &Line| -> bool {
        let Some(page) = page_of(line).filter(|page| page.width > 0.0 && page.height > 0.0) else {
            return false;
        };
        let text_chars = line.text.chars().filter(|c| !c.is_whitespace()).count();
        line.baseline / page.height <= BOTTOM_BAND
            && line.x0 / page.width >= 0.6
            && text_chars >= 8
            && !crate::ocr::assemble::looks_like_folio(&line.text)
            && !has_page_count_token(&line.text)
    };
    // A line with no neighbour within 6.5% of the page height is a running
    // head/footer: titles and captions sit directly above the body.
    let isolated = |line: &Line| -> bool {
        let Some(page) = page_of(line) else { return false };
        if page.height <= 0.0 {
            return false;
        }
        let mut nearest = f32::INFINITY;
        for other in lines.iter() {
            if std::ptr::eq(other, line) || other.pages.first() != line.pages.first() {
                continue;
            }
            nearest = nearest.min((other.baseline - line.baseline).abs());
        }
        nearest.is_finite() && nearest > page.height * 0.065
    };
    let isolated_flags: Vec<bool> = lines.iter().map(&isolated).collect();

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
    let mut line_index = 0usize;
    lines.retain(|line| {
        let is_isolated = isolated_flags[line_index];
        line_index += 1;
        // Edge rule: the header/footer band is removed as a band.
        // Repetition, folio shape and separator lines are not required —
        // per-page headers and the boilerplate that varies page to page must
        // go too. Real content at the edge (invoice titles, table captions,
        // copier stamps) is protected by shape, and a corner stamp is never
        // dropped here.
        if edge_of(line)
            && line.pages.len() == 1
            && !corner_stamp(line)
            && !edge_band_protects(
                &line.text,
                estimated_width(line),
                page_of(line).map(|page| page.width).unwrap_or(0.0),
                line.font_size,
                body_size,
                is_isolated,
            )
        {
            stripped.push(line.clone());
            return false;
        }
        let Some(band) = band_of(line) else {
            return true;
        };
        let masked = mask(&line.text);
        let repeats = seen.get(&(band, masked.clone())).map(|pages| pages.len()).unwrap_or(0);
        let body_key = keys_outside_bands.contains(&masked);
        // GT counts corner stamps as content (`watermark_scan.pdf`'s
        // "Scanned by Office Copier" lines measured 3.9% CER while dropped),
        // and pure folios are still caught by `is_page_number`.
        if (repeats >= min_repeat && !body_key && !corner_stamp(line)) || is_page_number(&masked) {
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
    if !stripped.is_empty() {
        let mut by_page: BTreeMap<usize, (usize, String)> = BTreeMap::new();
        for line in &stripped {
            let page = line.pages.first().copied().unwrap_or(0);
            let entry = by_page.entry(page).or_insert_with(|| (0, line.text.trim().to_string()));
            entry.0 += 1;
        }
        for (page, (count, first)) in by_page {
            log::debug!("furniture: page {} stripped {count} line(s), first: {first}", page + 1);
        }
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
    fn edge_band_guard_keeps_content_and_drops_furniture_shapes() {
        // Furniture shapes may still go.
        assert!(!edge_band_protects("12", 8.0, 612.0, 10.0, 10.0, false));
        assert!(!edge_band_protects("第 3 页", 40.0, 612.0, 10.0, 10.0, false));
        assert!(!edge_band_protects("2026-01-01", 60.0, 612.0, 10.0, 10.0, false));
        assert!(!edge_band_protects(
            "https://example.com/annual/report",
            220.0,
            612.0,
            10.0,
            10.0,
            false
        ));
        // Real content at the edge stays.
        assert!(edge_band_protects("电子发票（增值税专用发票）", 180.0, 612.0, 12.0, 10.0, false));
        assert!(edge_band_protects("月度销售统计表", 72.0, 612.0, 12.0, 10.0, false));
        assert!(edge_band_protects("Scanned by Office Copier", 120.0, 612.0, 9.0, 9.0, false));
        assert!(edge_band_protects("发票代码：033002000211", 160.0, 612.0, 5.0, 4.5, false));
        // A long running head set smaller than the body still strips.
        assert!(!edge_band_protects("光辉公司内部文件 · 机密", 120.0, 612.0, 7.8, 10.2, false));
        // So does a same-size head that is isolated from the body block.
        assert!(!edge_band_protects("月度销售统计表", 72.0, 612.0, 12.0, 10.0, true));
        // The form frontend reads the same guard through `in_edge_band`.
        assert!(!in_edge_band(0.01, 0.03, "月度销售统计表", 72.0, 612.0, 12.0, 10.0, false));
        assert!(in_edge_band(0.005, 0.01, "3", 6.0, 612.0, 10.0, 10.0, false));
        assert!(in_edge_band(
            0.01,
            0.03,
            "光辉公司内部文件 · 机密",
            120.0,
            612.0,
            7.8,
            10.2,
            false
        ));
    }

    #[test]
    fn edge_band_strip_keeps_invoice_title_and_corner_stamp() {
        let runs = vec![
            run("电子发票（增值税专用发票）", 72.0, 772.0, 12.0, 0),
            run("购买方名称：某某有限公司", 72.0, 750.0, 12.0, 0),
            run("Scanned by Office Copier", 430.0, 20.0, 9.0, 0),
            run("3", 300.0, 45.0, 9.0, 0),
        ];
        let layout = reconstruct(&[page(runs)]);
        let text = layout.text();
        assert!(text.contains("电子发票（增值税专用发票）"), "invoice title dropped: {text}");
        assert!(text.contains("购买方名称"), "body dropped: {text}");
        assert!(
            text.contains("Scanned by Office Copier"),
            "corner stamp dropped: {text}\nfurniture={:?}",
            layout.furniture
        );
        assert!(!text.lines().any(|line| line.trim() == "3"), "folio kept: {text}");
    }

    #[test]
    fn repeated_short_head_is_still_stripped() {
        let mut pages_vec = Vec::new();
        for page_no in 0..3 {
            let mut runs = vec![run("CONFIDENTIAL", 240.0, 772.0, 9.0, page_no)];
            runs.extend(body_lines(
                &["unique body sentence that continues along"],
                72.0,
                500.0,
                12.0,
                page_no,
            ));
            pages_vec.push(page(runs));
        }
        let layout = reconstruct(&pages_vec);
        assert!(!layout.text().contains("CONFIDENTIAL"), "repeated head kept: {}", layout.text());
        assert!(layout.text().contains("unique body sentence"));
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
            runs.push(run("该页正文内容继续说明有关事项如下", 72.0, 760.0, 10.0, p));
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
            runs.push(run("该页正文内容继续说明有关事项如下", 72.0, 70.0, 10.0, p));
            pages_vec.push(page(runs));
        }
        let layout = reconstruct(&pages_vec);
        let text = layout.text();
        // Content protection (2026-12-22): a body-shaped line in the edge
        // band is content, not furniture, even when digit masking makes it a
        // cross-page key. All three occurrences survive.
        assert!(text.contains("第1页第1行这是一份扫描件正文内容"), "edge content dropped:\n{text}");
        assert!(
            text.contains("第1页第2行这是一份扫描件正文内容"),
            "mid-page body line dropped:\n{text}"
        );
        assert!(
            text.contains("第1页第22行这是一份扫描件正文内容"),
            "footer content dropped:\n{text}"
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
