//! Paragraph flow: indent quantization, block assembly, de-hyphenation, and
//! paragraph merging across page/column breaks.
//!
//! # De-hyphenation heuristic (conservative, document-driven)
//!
//! A line ending in `-` is joined with the next line's first word only when
//! both fragments are purely alphabetic. Whether the hyphen itself survives
//! is decided by this cascade, in order:
//!
//! 1. the fused word occurs elsewhere in the document → drop the hyphen
//!    ("provi-" + "sion" → "provision"),
//! 2. the hyphenated form occurs intact elsewhere → keep it
//!    ("client-" + "lawyer" → "client-lawyer"),
//! 3. the second fragment is capitalized → keep it ("Anglo-American"),
//! 4. the first fragment is a common compound prefix (self-, non-, cross-,
//!    …) → keep it,
//! 5. otherwise drop it — end-of-line hyphens are overwhelmingly soft.
//!
//! Soft hyphens (U+00AD) are always dropped. When nothing plausible can be
//! joined, the line is left exactly as extracted (no invented words).
//!
//! # Cross-break paragraph merge
//!
//! A page or column break normally starts a new block. The interrupted
//! paragraph is merged back together only when punctuation and indentation
//! both say the sentence continues: the previous line does not end with
//! terminal punctuation (or ends hyphenated), and the next line is flush
//! (indent 0), not centered, and set in the same size.

use std::collections::HashSet;

use super::Line;

/// x0 values within this distance are the same indent level. The floor is
/// in PDF points; OCR line boxes are in pixels and jitter more, so the
/// effective tolerance also scales with the run's font size (see
/// [`indent_tol`]).
const INDENT_TOL: f32 = 3.5;

/// Indent tolerance for one line: the point floor, or 60% of a line height
/// so OCR box jitter at 150–300 dpi does not split a paragraph.
pub(crate) fn indent_tol(font_size: f32) -> f32 {
    INDENT_TOL.max(0.6 * font_size)
}
/// Vertical gap, as a multiple of the running leading, that separates blocks.
/// 1.8 leaves room for block-set Chinese pages whose normal line spacing is
/// slightly over 2 em (measured 2.12 em on the 883 公告) while still breaking
/// pages whose only gaps are paragraph spacing (30 pt for 12 pt text = 2.5 em).
const BLOCK_GAP_FACTOR: f32 = 1.8;
/// Font-size change (points) that separates blocks.
const SIZE_BREAK: f32 = 1.5;

/// Compound prefixes whose hyphen survives joining (cascade step 4).
const COMPOUND_PREFIXES: &[&str] =
    &["self", "non", "cross", "well", "quasi", "anti", "semi", "ex", "half", "all", "co"];

/// Quantize line-start x0 into per-page, per-column indent levels
/// (level 0 = the leftmost x0 cluster of that page/column).
pub fn quantize_indents(lines: &mut [Line]) {
    let mut keys: Vec<(usize, u8)> =
        lines.iter().map(|l| (l.pages[0], l.column)).collect::<HashSet<_>>().into_iter().collect();
    keys.sort_unstable();
    for key in keys {
        let mut xs: Vec<f32> =
            lines.iter().filter(|l| (l.pages[0], l.column) == key).map(|l| l.x0).collect();
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        // Tolerance scales with the line height: OCR boxes are in pixels and
        // jitter a few pixels, which the 3.5pt floor alone would split into
        // spurious indent levels.
        let font: Vec<f32> =
            lines.iter().filter(|l| (l.pages[0], l.column) == key).map(|l| l.font_size).collect();
        let mut sorted_font = font.clone();
        sorted_font.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median_font = sorted_font.get(sorted_font.len() / 2).copied().unwrap_or(0.0);
        let tol = indent_tol(median_font);
        // 1-D cluster: a new level starts when the gap exceeds the tolerance.
        let mut levels: Vec<f32> = Vec::new();
        for x in xs {
            match levels.last() {
                Some(&last) if x - last <= tol => {}
                _ => levels.push(x),
            }
        }
        for line in lines.iter_mut().filter(|l| (l.pages[0], l.column) == key) {
            let level = levels.iter().rposition(|&edge| line.x0 >= edge - 0.01).unwrap_or(0);
            line.indent = level.min(u8::MAX as usize) as u8;
        }
    }
}

/// Group reading-ordered lines into blocks, repairing hyphenation and
/// merging paragraphs across page/column breaks. Consumes the lines.
/// Modal line-start x per page/column: the body's left margin. A first-line
/// indent is measured against this, not against the quantized `indent` level
/// (a footer or header at a smaller x must not turn the whole body into
/// "indented" lines).
fn body_lefts(lines: &[Line]) -> std::collections::HashMap<(usize, u8), f32> {
    use std::collections::HashMap;
    let mut counts: HashMap<(usize, u8), HashMap<i32, usize>> = HashMap::new();
    for line in lines {
        let key = (line.pages[0], line.column);
        *counts.entry(key).or_default().entry(line.x0.round() as i32).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(key, buckets)| {
            // Ties in the modal x must resolve deterministically: HashMap
            // iteration order otherwise made the same page segment
            // differently across runs (independent verifier B2). Among equally
            // frequent buckets take the one nearest the page's median left:
            // OCR jitter spreads a single body margin over a few adjacent
            // buckets, and the centre of that cluster is the margin. The
            // final x0 tie-break keeps the choice total.
            let median = {
                let mut all: Vec<i32> =
                    buckets.iter().flat_map(|(x, count)| std::iter::repeat_n(*x, *count)).collect();
                all.sort_unstable();
                all[all.len() / 2]
            };
            let (x, _) = buckets
                .into_iter()
                .max_by(|(xa, ca), (xb, cb)| {
                    ca.cmp(cb)
                        .then_with(|| {
                            let da = (i64::from(*xa) - i64::from(median)).abs();
                            let db = (i64::from(*xb) - i64::from(median)).abs();
                            db.cmp(&da)
                        })
                        .then_with(|| xb.cmp(xa))
                })
                .expect("non-empty buckets");
            (key, x as f32)
        })
        .collect()
}

/// How well the modal body-left cluster is supported per page/column:
/// `(lines at the modal x, total lines)`. A page with one or two lines has no
/// reliable body margin, so the cross-break rule stays conservative there.
fn body_left_support(lines: &[Line]) -> std::collections::HashMap<(usize, u8), (usize, usize)> {
    use std::collections::HashMap;
    let mut counts: HashMap<(usize, u8), HashMap<i32, usize>> = HashMap::new();
    for line in lines {
        let key = (line.pages[0], line.column);
        *counts.entry(key).or_default().entry(line.x0.round() as i32).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(key, buckets)| {
            let total = buckets.values().sum();
            let modal = buckets.values().copied().max().unwrap_or(0);
            (key, (modal, total))
        })
        .collect()
}

/// Median baseline-to-baseline distance per page/column, ignoring the larger
/// paragraph gaps (a median is robust to them; a running estimate is not).
fn median_leadings(lines: &[Line]) -> std::collections::HashMap<(usize, u8), f32> {
    use std::collections::HashMap;
    let mut buckets: HashMap<(usize, u8), Vec<f32>> = HashMap::new();
    for pair in lines.windows(2) {
        let (prev, cur) = (&pair[0], &pair[1]);
        let key = (cur.pages[0], cur.column);
        if prev.pages.last() != Some(&cur.pages[0]) || prev.column != cur.column {
            continue;
        }
        let gap = prev.baseline - cur.baseline;
        if gap > 0.0 {
            buckets.entry(key).or_default().push(gap);
        }
    }
    buckets
        .into_iter()
        .filter_map(|(key, mut gaps)| {
            // Two consecutive gaps cannot tell paragraph gaps from leading.
            if gaps.len() < 3 {
                return None;
            }
            gaps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            Some((key, gaps[gaps.len() / 2]))
        })
        .collect()
}

/// Longest visual line per page/column, in characters: the body's line
/// capacity. A line well below this is a paragraph tail or an item, not a
/// full prose line, so the short-line break scales with the page's measure
/// instead of a fixed character count (a 28-character body would otherwise
/// treat every full line as short).
fn body_capacities(lines: &[Line]) -> std::collections::HashMap<(usize, u8), usize> {
    use std::collections::HashMap;
    let mut buckets: HashMap<(usize, u8), Vec<usize>> = HashMap::new();
    for line in lines {
        buckets
            .entry((line.pages[0], line.column))
            .or_default()
            .push(line.text.trim().chars().count());
    }
    buckets.into_iter().map(|(key, counts)| (key, robust_capacity(counts))).collect()
}

/// The body's line length: the 90th percentile of the line lengths. One
/// 127-character code sample cannot define the measure for 60-character prose,
/// while full prose lines stay above the short-line threshold and list items
/// stay below it.
fn robust_capacity(mut counts: Vec<usize>) -> usize {
    if counts.is_empty() {
        return 0;
    }
    counts.sort_unstable();
    counts[(counts.len() * 9 / 10).min(counts.len() - 1)]
}

/// Document body size: the median font size over all lines. Display labels
/// (20–29 pt section and achievement headings) sit far above the 8–10 pt
/// prose; a per-page median fails on a page that is mostly display text.
fn document_body_size(lines: &[Line]) -> f32 {
    let mut sizes: Vec<f32> = lines.iter().map(|line| line.font_size).collect();
    if sizes.is_empty() {
        return 0.0;
    }
    sizes.sort_by(f32::total_cmp);
    sizes[sizes.len() / 2]
}

/// Longest line per page, in characters: a page-wide measure for judging
/// "short" across columns (a column of headings has no full line itself).
fn page_capacities(lines: &[Line]) -> std::collections::HashMap<usize, usize> {
    use std::collections::HashMap;
    let mut buckets: HashMap<usize, Vec<usize>> = HashMap::new();
    for line in lines {
        if let Some(page) = line.pages.first() {
            buckets.entry(*page).or_default().push(line.text.trim().chars().count());
        }
    }
    buckets.into_iter().map(|(page, counts)| (page, robust_capacity(counts))).collect()
}

/// Digit-masked texts repeated on enough distinct pages to be running
/// furniture (headers/footers/watermarks) that the band-based pass left
/// inline. Merging across such a line would fuse a watermark or page number
/// into body text, so they are bars in the cross-break rule.
fn repeated_texts(lines: &[Line]) -> std::collections::HashSet<String> {
    use std::collections::{HashMap, HashSet};
    let n_pages =
        lines.iter().flat_map(|line| line.pages.iter().copied()).max().map_or(1, |page| page + 1);
    let min_repeat = if n_pages <= 3 { 2 } else { 3 };
    let mut seen: HashMap<String, HashSet<usize>> = HashMap::new();
    for line in lines {
        let masked = super::furniture::mask(line.text.trim());
        let width = masked.chars().filter(|c| !c.is_whitespace()).count();
        // Running furniture and watermarks are short. Long repeated body
        // paragraphs (a fixture that repeats the same paragraph on every page)
        // must still merge across the break.
        if !(6..=40).contains(&width) {
            continue;
        }
        let pages = seen.entry(masked).or_default();
        for page in &line.pages {
            pages.insert(*page);
        }
    }
    seen.into_iter()
        .filter(|(_, pages)| pages.len() >= min_repeat)
        .map(|(masked, _)| masked)
        .collect()
}

pub fn into_blocks(lines: Vec<Line>) -> Vec<super::Block> {
    into_blocks_with(lines, true, &[])
}

/// Like [`into_blocks`], with cross-page/column paragraph merging switchable.
pub fn into_blocks_with(
    lines: Vec<Line>,
    merge_cross_page: bool,
    page_sizes: &[(f32, f32)],
) -> Vec<super::Block> {
    if std::env::var_os("ANYDOC_DEBUG_LINES").is_some() {
        for l in &lines {
            eprintln!(
                "LINE x0={:.1} ind={} col={} b={:.1} size={:.1} {:?}",
                l.x0, l.indent, l.column, l.baseline, l.font_size, l.text
            );
        }
    }
    let vocab = Vocab::build(&lines);
    let mut blocks: Vec<super::Block> = Vec::new();
    let mut leading = LeadingEstimate::default();
    let lefts = body_lefts(&lines);
    let left_support = body_left_support(&lines);
    let leadings = median_leadings(&lines);
    let capacities = body_capacities(&lines);
    let body_size = document_body_size(&lines);
    let page_caps = page_capacities(&lines);
    let table_rows = table_row_lines(&lines, &page_caps);
    let repeated = repeated_texts(&lines);
    let heading_evidence = page_start_heading_evidence(&lines, body_size, &page_caps);

    let mut previous_index: Option<usize> = None;
    for (index, line) in lines.into_iter().enumerate() {
        let table_row = table_rows.contains(&index)
            || previous_index.is_some_and(|prev| table_rows.contains(&prev));
        previous_index = Some(index);
        let start_new = match blocks.last().and_then(|b| b.lines.last()) {
            None => true,
            Some(prev) => is_block_break(
                prev,
                &line,
                &mut leading,
                &lefts,
                &leadings,
                &capacities,
                body_size,
                &page_caps,
                table_row,
                &repeated,
                &left_support,
                index.checked_sub(1).and_then(|i| heading_evidence[i]),
                heading_evidence[index],
                page_sizes,
                merge_cross_page,
            ),
        };
        if start_new {
            blocks.push(super::Block { lines: vec![line] });
        } else {
            let block = blocks.last_mut().expect("non-empty on merge");
            block.lines.push(line);
            let n = block.lines.len();
            dehyphenate_pair(&mut block.lines, n - 2, &vocab);
        }
    }
    blocks.retain(|b| !b.lines.is_empty());
    blocks
}

/// Running estimate of the leading (baseline-to-baseline distance) within
/// the current page/column, so block-gap detection scales with the document.
#[derive(Default)]
struct LeadingEstimate {
    key: Option<(usize, u8)>,
    value: Option<f32>,
}

impl LeadingEstimate {
    /// Feed a consecutive line pair; returns the leading to judge `gap` by.
    /// The estimate stays unset until a plausible gap arrives: a page whose
    /// only gaps are paragraph spacing (e.g. four one-line paragraphs) must
    /// fall back to the 1.25-em leading instead of adopting that spacing as
    /// its line rhythm.
    fn observe(&mut self, prev: &Line, cur: &Line, seed: Option<f32>) -> f32 {
        let key = (cur.pages[0], cur.column);
        if self.key != Some(key) {
            self.key = Some(key);
            self.value = seed;
        }
        let gap = prev.baseline - cur.baseline;
        let fallback = 1.25 * cur.font_size.max(1.0);
        // No normal text sets its lines closer than the em square; a smaller
        // gap is a superscript, a rule line or a box edge and must not drag
        // the page's line rhythm down (it made every following line look like
        // a paragraph gap on some showcase pages).
        let floor = 0.85 * cur.font_size.max(1.0);
        let current = self.value.unwrap_or(fallback).max(floor);
        if gap >= floor && gap <= BLOCK_GAP_FACTOR * current {
            // A plausible in-paragraph gap updates the estimate (smoothed).
            let updated = if self.value.is_some() { 0.7 * current + 0.3 * gap } else { gap };
            self.value = Some(updated.max(floor));
        }
        self.value.unwrap_or(fallback).max(floor)
    }
}

/// Indices of lines that form a key/value table region, as table evidence
/// instead of a global paragraph rule.
///
/// A page region qualifies when at least three rows have a short key in the
/// left column and a much longer value on the same baseline in a right
/// column, and both columns repeat the same x positions. Two-column prose has
/// full-measure lines on both sides (long keys), so it is not marked; the
/// mark only affects lines inside the detected region.
fn table_row_lines(
    lines: &[Line],
    page_caps: &std::collections::HashMap<usize, usize>,
) -> std::collections::HashSet<usize> {
    use std::collections::{HashMap, HashSet};
    const X_TOLERANCE: f32 = 2.0;

    let mut by_page: HashMap<usize, Vec<usize>> = HashMap::new();
    for (index, line) in lines.iter().enumerate() {
        if let Some(page) = line.pages.first() {
            by_page.entry(*page).or_default().push(index);
        }
    }

    let mut marked = HashSet::new();
    for indices in by_page.values() {
        // (key line, value line, key x0, value x0)
        let mut rows: Vec<(usize, usize, f32, f32, f32)> = Vec::new();
        let page = lines[indices[0]].pages.first().copied().unwrap_or(0);
        // A table key is short for this page (the longest line supplies the
        // measure); prose columns wrap at close to the page measure, so their
        // fragments are not keys.
        let key_limit = page_caps.get(&page).copied().unwrap_or(28) * 3 / 5;
        for &key_index in indices {
            let key = &lines[key_index];
            let key_len = key.text.trim().chars().count();
            if key_len == 0 || key_len > key_limit.max(6) {
                continue;
            }
            let mut best: Option<(usize, f32)> = None;
            for &value_index in indices {
                if value_index == key_index {
                    continue;
                }
                let value = &lines[value_index];
                if value.x0 <= key.x0 || value.column <= key.column {
                    continue;
                }
                let tolerance = (0.3 * key.font_size.min(value.font_size)).max(2.0);
                if (value.baseline - key.baseline).abs() > tolerance {
                    continue;
                }
                let key_width = super::rows::advance_est(key.text.trim(), key.font_size);
                let value_width = super::rows::advance_est(value.text.trim(), value.font_size);
                if value_width * 2.0 < key_width * 3.0 {
                    continue;
                }
                let distance = value.x0 - key.x0;
                if best.is_none_or(|(_, best_distance)| distance < best_distance) {
                    best = Some((value_index, distance));
                }
            }
            if let Some((value_index, _)) = best {
                let value = &lines[value_index];
                let key_width = super::rows::advance_est(key.text.trim(), key.font_size);
                let value_width = super::rows::advance_est(value.text.trim(), value.font_size);
                rows.push((
                    key_index,
                    value_index,
                    key.x0,
                    value.x0,
                    value_width / key_width.max(1.0),
                ));
            }
        }
        // The same two x positions must repeat on >=3 rows: a single title and
        // subtitle pair is not enough evidence of a table.
        let mut used = vec![false; rows.len()];
        for start in 0..rows.len() {
            if used[start] {
                continue;
            }
            let (key_x, value_x) = (rows[start].2, rows[start].3);
            let mut cluster = Vec::new();
            for index in start..rows.len() {
                if used[index] {
                    continue;
                }
                if (rows[index].2 - key_x).abs() <= X_TOLERANCE
                    && (rows[index].3 - value_x).abs() <= X_TOLERANCE
                {
                    used[index] = true;
                    cluster.push(index);
                }
            }
            let widest = cluster.iter().map(|&index| rows[index].4).fold(0.0f32, f32::max);
            if cluster.len() >= 3 && widest >= 2.5 {
                for index in cluster {
                    marked.insert(rows[index].0);
                    marked.insert(rows[index].1);
                }
            }
        }
    }
    marked
}

#[allow(clippy::too_many_arguments)]
fn is_block_break(
    prev: &Line,
    cur: &Line,
    leading: &mut LeadingEstimate,
    lefts: &std::collections::HashMap<(usize, u8), f32>,
    leadings: &std::collections::HashMap<(usize, u8), f32>,
    capacities: &std::collections::HashMap<(usize, u8), usize>,
    body_size: f32,
    page_caps: &std::collections::HashMap<usize, usize>,
    table_row: bool,
    repeated: &std::collections::HashSet<String>,
    left_support: &std::collections::HashMap<(usize, u8), (usize, usize)>,
    prev_heading: Option<HeadingEvidence>,
    cur_heading: Option<HeadingEvidence>,
    page_sizes: &[(f32, f32)],
    merge_cross_page: bool,
) -> bool {
    // A merged line's last page is where the flow currently stands.
    let prev_page = prev.pages.last().copied().unwrap_or(0);
    let same_flow = prev_page == cur.pages[0] && prev.column == cur.column;
    let capacity = capacities.get(&(cur.pages[0], cur.column)).copied().unwrap_or(28);
    // A detected table row never merges with the next row: the right column
    // of a spec table has no punctuation to stop the paragraph rule.
    if table_row {
        return true;
    }
    // A wrapping clause line ("第十条 坚持…") also starts with a heading
    // number; only a short, self-contained heading line ends a paragraph.
    let heading_line = is_heading_like(&prev.text)
        && !is_clause_line(&prev.text)
        && prev.text.trim().chars().count() * 5 <= capacity * 4;
    if !same_flow {
        return !cross_page_continues(
            prev,
            cur,
            lefts,
            left_support,
            capacities,
            page_caps,
            repeated,
            heading_line,
            cur_heading,
            body_size,
            page_sizes,
            merge_cross_page,
        );
    }
    if (cur.font_size - prev.font_size).abs() > SIZE_BREAK {
        return true;
    }
    // Display-size headings: a page whose body is 8–10 pt but whose section
    // labels are 28 pt stacks each label in its own block, even when the
    // column contains nothing but those labels (the normal capacity-based
    // short-line rule needs a full line to compare against).
    let page_cap = page_caps.get(&cur.pages[0]).copied().unwrap_or(28);
    let display = body_size > 0.0
        && prev.font_size >= 1.6 * body_size
        && cur.font_size >= 1.6 * body_size
        && (cur.font_size - prev.font_size).abs() <= SIZE_BREAK
        && (cur.x0 - prev.x0).abs() <= indent_tol(cur.font_size)
        && prev.text.trim().chars().count() * 5 <= page_cap * 4
        && cur.text.trim().chars().count() * 5 <= page_cap * 4;
    if display {
        return true;
    }
    // Back-to-back year-led lines are list entries (awards, timeline items).
    // A prose line that happens to begin with a year inside a citation
    // ("…2020〕…" / "2016年第45号令）…") follows non-year text and continues.
    if starts_year(&cur.text) && starts_year(&prev.text) {
        return true;
    }
    // A title wraps onto its second line as one display line, not a heading
    // followed by body text. Two shapes reach here: the first line is wide
    // enough to miss `is_centered`'s 0.75 width guard while the short second
    // line is flagged (a 21-character line on a 26-character measure), or —
    // image OCR — every line's size is the page median, so the width estimate
    // is too small for the second line to be flagged centered at all. Both
    // lines then look like a signature/date pair to the x0-shift rule below.
    if !prev.centered && wraps_display_line(prev, cur, capacity) {
        return false;
    }
    if cur.centered != prev.centered {
        // The one-way "uncentered -> centered" pair is not by itself a
        // title/body break: keep two short lines of the same size together.
        // (The wide-first-line case is handled above by the midpoint test.)
        // The reverse (centered title -> flush body) is real.
        let short = |line: &Line| line.text.trim().chars().count() * 5 <= capacity * 4;
        let spurious = cur.centered
            && !prev.centered
            && short(prev)
            && short(cur)
            && (cur.font_size - prev.font_size).abs() <= SIZE_BREAK;
        if !spurious {
            return true;
        }
    }
    // A trailing hyphen means the previous line stopped mid-word: the
    // strongest possible continuation signal, overriding gap and indent
    // evidence (columns sometimes carry extra vertical space mid-paragraph).
    if trailing_hyphen(&prev.text).is_some() {
        return false;
    }
    // A short section label ends its block even when the next line is
    // first-line indented: the label sits at the body margin while the
    // paragraph under it starts with a 2-em indent, so the equal-x0 rules
    // below would keep them together and the heading would glue to the body.
    // ("十二、表格与段落边界表格页的…" on the image/OCR path.)
    if heading_line {
        return true;
    }
    // An unnumbered page/column-start title heads its own block: the rules
    // below only split when *both* lines are short, and a title followed by a
    // full body line is not. The text-only stitch pass mirrors this evidence
    // (`ocr::pdf::head_is_plain_title`); independent verifier B1.
    if prev_heading.is_some_and(|evidence| evidence.is_plain_title()) {
        return true;
    }
    // Indent jump to the right starts a new paragraph/subdivision — unless
    // the previous line is mid-sentence (hanging-indent continuations, e.g.
    // TOC entries, indent their wrapped lines to the right).
    if cur.x0 > prev.x0 + indent_tol(cur.font_size) && ends_terminal(&prev.text) {
        return true;
    }
    // 中文首行缩进：续行从不缩进，所以句末标点后的缩进行一定是新段落——
    // 相邻的"单行段落"首行 x0 相同，上面的缩进跳变规则抓不到它们。
    let cjk = is_cjk(&prev.text) || is_cjk(&cur.text);
    let body_left = lefts.get(&(cur.pages[0], cur.column)).copied().unwrap_or(cur.x0);
    if cjk && cur.x0 > body_left + indent_tol(cur.font_size) && ends_terminal(&prev.text) {
        return true;
    }
    // 标题行（"4.2 标题"、"第一章 …"、"附录 A …"）单独成段：否则标题会和
    // 紧随其后的正文首行粘在一起（标题不以句末标点结尾，任何标点规则都不触发）。
    // 只有**短**的标题行才在它之后断段：条款正文（"第一条 为规范…"）也以
    // 编号开头，但会排满整行并在下一行续写，不能按标题切开。
    if is_heading_like(&cur.text) || heading_line {
        return true;
    }
    // 列表项（a) / （1） / ① / -）各自成段。
    let cur_role = marker_role(Some(&prev.text), &cur.text, None, capacity, false);
    if cur_role == MarkerRole::Item {
        return true;
    }
    // 注释行（"注：" "注1：" "备注："）各自成段。
    if starts_note(&cur.text) {
        return true;
    }
    // 短行收尾：中文整行排版下，正文行几乎都排满，明显偏短的行只可能是
    // 段落末行/独立条目/标题——后面紧跟同缩进的行就该断开（标准清单、
    // 无标点结尾的条目都靠这条）。只对以句末标点/列表标记/标题收尾的行
    // 生效：断行遇到不可拆的长 token（"（发改投资规" 后的〔2020〕518号）
    // 时会出现行内短行，那不是段落结束。
    let prev_len = prev.text.trim().chars().count();
    let cur_len = cur.text.trim().chars().count();
    // Display-size labels ("人脸检测-对齐-识别-属性", product names) introduce
    // the description lines below them and carry no punctuation. They follow
    // the same rule the 0.2.10/1748 builds applied to every short line.
    let prev_display = body_size > 0.0 && prev.font_size >= 1.6 * body_size;
    let ends_a_block = ends_terminal(&prev.text)
        || marker_role(None, &prev.text, None, capacity, false) == MarkerRole::Item
        || is_heading_like(&prev.text)
        || prev_display
        // Form fields and other very short rows carry no punctuation.
        || (prev_len <= 24 && cur_len <= 24);
    // Capacity is the page's longest line. On a page made only of short form
    // labels (姓名 / 生日, OCR field boxes) that measure is tiny and would
    // reject every short line, gluing the fields into one paragraph; a floor
    // of one normal measure keeps the rule absolute for those pages.
    let capacity = capacity.max(16);
    if cjk
        && ends_a_block
        && !prev.centered
        && !cur.centered
        && prev_len * 5 <= capacity * 4
        && (cur.x0 - prev.x0).abs() <= indent_tol(cur.font_size)
    {
        return true;
    }
    // 落款/日期这类右对齐短行：两行都远短于版面容量且起点不同，各自成段。
    // 它们不以句末标点结尾，缩进跳变规则不触发，否则会被拼成
    // "农业农村部2025年2月9日" 一行。居中标题（两行标题的第二行）不适用：
    // 居中行起点随每行长度变化，看起来像"起点不同"。
    // "Short" here is absolute: signatures, dates and form labels are at most
    // a few words. Prose lines are full-measure and must not qualify.
    if cjk
        && !prev.centered
        && !cur.centered
        && prev.text.trim().chars().count() <= 24
        && cur.text.trim().chars().count() <= 24
        && (cur.x0 - prev.x0).abs() > indent_tol(cur.font_size)
    {
        return true;
    }
    let baseline_leading = leadings.get(&(cur.pages[0], cur.column)).copied();
    // Seed the running estimate from the median only when that median is a
    // plausible line rhythm (≤2.2 em). A page of one-line paragraphs has a
    // median equal to its paragraph spacing (30 pt for 12 pt text = 2.5 em),
    // which must not be adopted as leading.
    let seed = baseline_leading.filter(|median| *median <= 2.2 * cur.font_size.max(1.0));
    let expected = leading.observe(prev, cur, seed);
    let gap = prev.baseline - cur.baseline;
    // 中文块式排版：段间常常只多 0.3~0.6 行（1.25~1.7×行距），低于通用
    // 1.7 阈值；用中位行距（不含段间距）判定，句末标点 + 明显超过行距即断段。
    let baseline_leading = baseline_leading.unwrap_or(expected);
    if cjk && ends_terminal(&prev.text) && gap > 1.25 * baseline_leading {
        return true;
    }
    gap > BLOCK_GAP_FACTOR * expected
}

/// True when `cur` is the wrapped second line of a display/title line.
///
/// The first line of a centered title often sits between 55% and 90% of the
/// page measure: too wide for `is_centered` (0.75 guard) and for the "short
/// line" tests, but short of a full prose measure. The second line is shorter
/// and, being centered, starts at a very different x0 — which reads like a
/// signature/date pair to the right-aligned rule. What tells them apart is the
/// midpoint: both estimated midpoints sit on the same axis, while a signature
/// and a date do not. Prose lines are flush left, so their midpoints differ by
/// half the length difference and never qualify.
fn wraps_display_line(prev: &Line, cur: &Line, capacity: usize) -> bool {
    let capacity = capacity.max(16);
    let prev_len = prev.text.trim().chars().count();
    let cur_len = cur.text.trim().chars().count();
    // 55%–90% of the measure: a wrapped title line, not a one-word label and
    // not a full prose line. The lower bound is loose because image OCR takes
    // every size as the page median, which under-estimates a larger title's
    // character count on the same measure (21 characters here fill 96% of the
    // column while a body line holds 32).
    if prev_len * 20 < capacity * 11 || prev_len * 10 > capacity * 9 {
        return false;
    }
    if cur_len == 0 || cur_len >= prev_len {
        return false;
    }
    if (cur.font_size - prev.font_size).abs() > SIZE_BREAK {
        return false;
    }
    if ends_terminal(&prev.text)
        || is_heading_like(&prev.text)
        || is_heading_like(&cur.text)
        || marker_role(Some(&prev.text), &cur.text, None, capacity, false) == MarkerRole::Item
        || starts_note(&cur.text)
        || starts_year(&cur.text)
    {
        return false;
    }
    let mid = |line: &Line| {
        line.x0 + super::rows::advance_est(line.text.trim_end(), line.font_size) / 2.0
    };
    (mid(prev) - mid(cur)).abs() <= 0.05 * capacity as f32 * cur.font_size
}

/// Terminal punctuation test for the cross-break merge: closing quotes,
/// brackets and CJK closers are skipped, then `. ? ! : ;` or the CJK
/// sentence enders `。！？；：…` end a sentence.
///
/// CJK documents end sentences with full-width punctuation; without these
/// every Chinese paragraph ending in `。` read as "continues", so indented
/// paragraphs were merged into one block and paragraphs were joined across
/// page breaks.
fn ends_terminal(text: &str) -> bool {
    let trimmed = text.trim_end();
    let Some(last) = trimmed.chars().rev().find(|c| {
        !matches!(
            c,
            '"' | '\''
                | '\u{2019}'
                | '\u{201d}'
                | ')'
                | ']'
                | '}'
                | '\u{FF09}' // ）
                | '\u{3011}' // 】
                | '\u{300B}' // 》
                | '\u{300D}' // 」
                | '\u{300F}' // 』
                | '\u{3009}' // 〉
                | '\u{3015}' // 〕
                | '\u{FF3D}' // ］
        )
    }) else {
        return true; // empty or pure closers: do not merge
    };
    matches!(
        last,
        '.' | '?' | '!' | ':' | ';'
            | '\u{3002}' // 。
            | '\u{FF01}' // ！
            | '\u{FF1F}' // ？
            | '\u{FF1B}' // ；
            | '\u{FF1A}' // ：
            | '\u{2026}' // …
            | '\u{FF0E}' // ．
    )
}

/// An unfinished line: a comma/tick/dash before any closing quote or bracket.
/// A paragraph ending this way is continued on the next page/column even when
/// the line itself is short.
fn ends_open(text: &str) -> bool {
    let trimmed = text.trim_end();
    let Some(last) = trimmed.chars().rev().find(|c| !is_closer(*c)) else {
        return false;
    };
    matches!(
        last,
        ',' | '\u{FF0C}' | '\u{3001}' | '-' | '\u{2010}' | '\u{2013}' | '\u{2014}' | '\u{AD}'
    )
}

/// Soft continuation punctuation: the sentence runs on past this line end.
/// A line that follows such a tail cannot be a standalone title.
fn ends_soft_continuation(text: &str) -> bool {
    ends_open(text) || ends_semicolon(text) || ends_colon(text)
}

fn ends_semicolon(text: &str) -> bool {
    text.trim_end()
        .chars()
        .rev()
        .find(|c| !is_closer(*c))
        .is_some_and(|c| matches!(c, ';' | '\u{FF1B}'))
}

fn ends_colon(text: &str) -> bool {
    text.trim_end()
        .chars()
        .rev()
        .find(|c| !is_closer(*c))
        .is_some_and(|c| matches!(c, ':' | '\u{FF1A}'))
}

/// Footnote/endnote openers: `[1]`, `注1：`, `^1`, or a leading superscript
/// digit. Numbered list items are handled separately.
fn starts_footnote(text: &str) -> bool {
    let t = text.trim_start();
    if t.starts_with('^') {
        return t.chars().nth(1).is_some_and(|c| c.is_ascii_digit());
    }
    if let Some(rest) = t.strip_prefix('[') {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        return !digits.is_empty() && rest[digits.len()..].starts_with(']');
    }
    if let Some(rest) = t.strip_prefix('注') {
        return rest.chars().next().is_some_and(|c| c.is_ascii_digit() || c == '：' || c == ':');
    }
    t.chars().next().is_some_and(|c| matches!(c, '\u{00B9}' | '\u{00B2}' | '\u{00B3}'))
}

fn is_closer(c: char) -> bool {
    matches!(
        c,
        '"' | '\''
            | '\u{2019}'
            | '\u{201D}'
            | ')'
            | ']'
            | '}'
            | '\u{FF09}'
            | '\u{3011}'
            | '\u{300B}'
            | '\u{300D}'
            | '\u{300F}'
            | '\u{3009}'
            | '\u{3015}'
            | '\u{FF3D}'
    )
}

/// A line with no letters or CJK: page numbers, invoice amounts, bare counts,
/// dates. Such a line is a field or furniture, never a wrapped paragraph.
fn bare_numeric(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty()
        && t.chars().any(|c| c.is_ascii_digit())
        && t.chars().all(|c| {
            c.is_ascii_digit()
                || c.is_whitespace()
                || matches!(
                    c,
                    '.' | ','
                        | '/'
                        | '-'
                        | '\u{2013}'
                        | '\u{2014}'
                        | '·'
                        | ':'
                        | '%'
                        | '¥'
                        | '$'
                        | '€'
                        | '£'
                        | '('
                        | ')'
                        | '\u{FF08}'
                        | '\u{FF09}'
                        | '+'
                        | '#'
                        | '*'
                        | '\''
                )
        })
}

/// A page folio in any of the forms OCR leaves inline: `第 5 页`, `共 12 页`,
/// `Page 5`, `p. 5`, `- 5 -` (the last is already [`bare_numeric`]).
fn looks_like_page_folio(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t.chars().count() > 24 || !t.chars().any(|c| c.is_ascii_digit()) {
        return false;
    }
    if t.contains('页') {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    ["page", "pg.", "pg ", "p.", "p "].iter().any(|prefix| {
        lower.strip_prefix(prefix).is_some_and(|rest| {
            rest.chars().any(|c| c.is_ascii_digit())
                && rest.chars().all(|c| {
                    c.is_ascii_digit() || c.is_whitespace() || matches!(c, '/' | 'o' | 'f')
                })
        })
    })
}

fn line_short(text: &str, capacity: usize) -> bool {
    text.trim().chars().count() * 5 <= capacity * 4
}

/// Bullet markers (`-`, `*`, `•`) followed by whitespace.
fn starts_bullet(text: &str) -> bool {
    let t = text.trim_start();
    let mut chars = t.chars();
    matches!(chars.next(), Some('-' | '*' | '•' | '·'))
        && chars.next().is_some_and(char::is_whitespace)
}

/// Figure/table/formula captions ("图1 …", "表 2-1 …", "Figure 3 …",
/// "Table 4 …", "公式(2)"). A caption never continues the previous paragraph.
fn starts_caption(text: &str) -> bool {
    let t = text.trim_start();
    for prefix in ["图", "表", "公式"] {
        if let Some(rest) = t.strip_prefix(prefix) {
            let rest = rest.trim_start();
            if rest
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit() || ('\u{FF10}'..='\u{FF19}').contains(&c))
            {
                return true;
            }
        }
    }
    let lower = t.to_ascii_lowercase();
    for prefix in ["figure", "fig.", "fig", "table"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let rest = rest.trim_start_matches(|c: char| c == '.' || c.is_whitespace());
            if rest.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn starts_english_heading(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    ["chapter", "section", "part", "article", "appendix", "annex"].iter().any(|word| {
        lower.strip_prefix(word).is_some_and(|rest| {
            rest.chars().next().is_some_and(|c| c.is_whitespace() || c.is_ascii_digit())
        })
    })
}

fn starts_lowercase_ascii(text: &str) -> bool {
    text.chars().find(|c| c.is_alphabetic()).is_some_and(|c| c.is_ascii_lowercase())
}

/// True when the text contains CJK characters or full-width punctuation.
fn is_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x3000..=0x303F | 0x4E00..=0x9FFF | 0xFF00..=0xFFEF | 0x3400..=0x4DBF
        )
    })
}

/// A Chinese-numeral label with the ideographic comma: "一、…", "十一、…".
/// Only the numeral run and its separator are inspected; the caller decides
/// whether the whole line is a heading by its length.
fn cjk_numbered_label(text: &str) -> bool {
    let t = text.trim_start();
    let mut chars = t.chars();
    let mut numerals = 0usize;
    loop {
        match chars.next() {
            Some('一' | '二' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十' | '百') =>
            {
                numerals += 1;
                if numerals > 3 {
                    return false;
                }
            }
            Some('、' | '．' | '.') => return numerals > 0,
            _ => return false,
        }
    }
}

/// What the next page/column's left edge says about paragraph structure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IndentSignal {
    /// First line sits at the body margin: no first-line indent.
    Flush,
    /// First line sits to the right of the body margin.
    Indented,
    /// Too few lines or no stable margin: do not guess.
    Unknown,
}

/// Independent signals for a cross-page/column paragraph decision. Keeping
/// them in one struct makes it cheap to add evidence later (marker text,
/// vertical rhythm, model confidence) without growing another boolean chain.
#[derive(Clone, Copy, Debug)]
struct CrossBreakSignals {
    indent: IndentSignal,
    block_protected: bool,
    size_ok: bool,
    terminal: bool,
    semicolon: bool,
    colon: bool,
    prev_short: bool,
    continuation_evidence: bool,
    open_punct: bool,
    latin: bool,
    hyphen_break: bool,
    /// `Some(false)` means the next page's first body line is not in the
    /// top-left quadrant (left half + top half), so it is a mid-page start.
    next_top_left: Option<bool>,
    /// `Some(false)` means the previous page's last body line is well above
    /// the bottom band; the page ended early.
    tail_at_bottom: Option<bool>,
    /// `Some(true)` means a measured vertical gap separates the lines;
    /// `None` is "not measurable at this boundary" (page breaks).
    spacing_break: Option<bool>,
}

/// Outcome of a cross-page/column paragraph decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Continue,
    Break,
}

/// What kind of list marker a line starts with. `Circled` (①–⑳) is the only
/// kind whose structural role is ambiguous; every other kind is a plain item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MarkerKind {
    None,
    Circled,
    Alpha,
    Digit,
    CjkNumeral,
    Paren,
}

/// Structural role of a line-leading marker. Only `Item` protects a paragraph
/// boundary; `Inline` is a mid-paragraph enumeration, `None` is not a marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MarkerRole {
    None,
    Item,
    Inline,
}

/// Tunable weights for [`CrossBreakSignals::decide`]. The defaults reproduce
/// the pre-323 boolean chain exactly; `default_policy_matches_legacy` proves it
/// by brute-forcing the whole signal domain.
#[derive(Clone, Copy, Debug)]
struct MergeWeights {
    /// First line flush with the body margin. Only reached once the hard gates
    /// (`block_protected`, geometry, indent, terminal) have all passed.
    indent_flush: i32,
    /// Aggregate continuation cue: open punctuation, lowercase start, trailing
    /// hyphen, or both measures full. This is the `continuation_evidence`
    /// field, weighted as one term so a single cue always outweighs the two
    /// no-evidence penalties below.
    continuation: i32,
    /// Short previous line; votes only when there is no continuation cue.
    prev_short: i32,
    /// Fully-Latin boundary; votes only when there is no continuation cue.
    latin: i32,
    /// A page/column-start list-item marker.
    cur_list_item: i32,
}

impl Default for MergeWeights {
    fn default() -> Self {
        Self { indent_flush: 2, continuation: 3, prev_short: 2, latin: 2, cur_list_item: 4 }
    }
}

/// Decision thresholds. `title_veto_at` is in [`HeadingEvidence`] points.
#[derive(Clone, Copy, Debug)]
struct MergePolicy {
    weights: MergeWeights,
    continue_at: i32,
    title_veto_at: u8,
}

impl Default for MergePolicy {
    fn default() -> Self {
        Self { weights: MergeWeights::default(), continue_at: 2, title_veto_at: 5 }
    }
}

/// Pre-scanned title evidence for a line that starts a page or column (§5.5).
/// Only consulted at those boundaries; page-interior short lines are left to
/// the existing same-page rules.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HeadingEvidence {
    score: u8,
    /// Short, unnumbered, non-terminal page/column-start line followed by a
    /// longer body line: an independent plain title. Narrower than `score`,
    /// which also covers numbered and font-sized headings that the same-page
    /// rules already handle.
    plain_title: bool,
}

impl HeadingEvidence {
    fn vetoes(&self, policy: &MergePolicy) -> bool {
        self.score >= policy.title_veto_at
    }

    fn is_plain_title(&self) -> bool {
        self.plain_title
    }
}

impl CrossBreakSignals {
    /// Weighted decision. The hard barriers are the legacy early returns,
    /// kept verbatim so the default policy is byte-identical to the old chain.
    /// `heading` and `marker` are the two new signals; both are inert when
    /// absent (`None` / `MarkerRole::None`).
    fn decide(&self, heading: Option<HeadingEvidence>, role: MarkerRole) -> Decision {
        let policy = MergePolicy::default();
        if self.block_protected || !self.size_ok || self.spacing_break == Some(true) {
            return Decision::Break;
        }
        if self.next_top_left == Some(false) {
            return Decision::Break;
        }
        if self.tail_at_bottom == Some(false) && !self.hyphen_break && !self.open_punct {
            return Decision::Break;
        }
        // A hyphen is the strongest continuation signal: the word itself was
        // cut, so punctuation/measure heuristics must not stop the join.
        if self.hyphen_break {
            return if self.indent == IndentSignal::Indented {
                Decision::Break
            } else {
                Decision::Continue
            };
        }
        if self.indent != IndentSignal::Flush {
            return Decision::Break;
        }
        // Strong sentence ends still close a paragraph. The semicolon is the
        // deliberate exception: legal/technical Chinese uses it inside a
        // paragraph, so a page ending on `；` is continued.
        if self.terminal && !self.semicolon && !self.colon {
            return Decision::Break;
        }
        // A page/column-start line that scores as a title is a hard veto: the
        // previous page's body must not swallow it. The veto stops at a tail
        // that already declared the sentence continues (soft punctuation), or
        // a genuinely continued page would be cut in two; item 331 / audit H1.
        let prev_continues = self.open_punct || self.semicolon || self.colon;
        if !prev_continues && heading.is_some_and(|evidence| evidence.vetoes(&policy)) {
            return Decision::Break;
        }
        let weights = policy.weights;
        let mut score = weights.indent_flush;
        if self.continuation_evidence {
            score += weights.continuation;
        } else {
            if self.prev_short {
                score -= weights.prev_short;
            }
            if self.latin {
                score -= weights.latin;
            }
        }
        if role == MarkerRole::Item {
            score -= weights.cur_list_item;
        }
        if score >= policy.continue_at {
            Decision::Continue
        } else {
            Decision::Break
        }
    }

    /// Frozen copy of the pre-323 boolean chain, used only to prove the
    /// default policy is equivalent.
    #[cfg(test)]
    fn legacy_continues(&self) -> bool {
        if self.block_protected || !self.size_ok || self.spacing_break == Some(true) {
            return false;
        }
        if self.next_top_left == Some(false) {
            return false;
        }
        if self.tail_at_bottom == Some(false) && !self.hyphen_break && !self.open_punct {
            return false;
        }
        if self.hyphen_break {
            return self.indent != IndentSignal::Indented;
        }
        if self.indent != IndentSignal::Flush {
            return false;
        }
        if self.terminal && !self.semicolon && !self.colon {
            return false;
        }
        if self.prev_short && !self.continuation_evidence {
            return false;
        }
        if self.latin && !self.continuation_evidence {
            return false;
        }
        true
    }

    /// The 0.2.18 chain: [`Self::legacy_continues`] plus the unconditional
    /// title veto and the marker-role penalty, in the order `decide` applied
    /// them before item 331 gated the veto on the tail's punctuation.
    #[cfg(test)]
    fn continues_before_331(&self, veto: bool, item_role: bool) -> bool {
        let policy = MergePolicy::default();
        if self.block_protected || !self.size_ok || self.spacing_break == Some(true) {
            return false;
        }
        if self.next_top_left == Some(false) {
            return false;
        }
        if self.tail_at_bottom == Some(false) && !self.hyphen_break && !self.open_punct {
            return false;
        }
        if self.hyphen_break {
            return self.indent != IndentSignal::Indented;
        }
        if self.indent != IndentSignal::Flush {
            return false;
        }
        if self.terminal && !self.semicolon && !self.colon {
            return false;
        }
        if veto {
            return false;
        }
        let weights = policy.weights;
        let mut score = weights.indent_flush;
        if self.continuation_evidence {
            score += weights.continuation;
        } else {
            if self.prev_short {
                score -= weights.prev_short;
            }
            if self.latin {
                score -= weights.latin;
            }
        }
        if item_role {
            score -= weights.cur_list_item;
        }
        score >= policy.continue_at
    }
}

#[allow(clippy::too_many_arguments)]
fn cross_page_continues(
    prev: &Line,
    cur: &Line,
    lefts: &std::collections::HashMap<(usize, u8), f32>,
    left_support: &std::collections::HashMap<(usize, u8), (usize, usize)>,
    capacities: &std::collections::HashMap<(usize, u8), usize>,
    page_caps: &std::collections::HashMap<usize, usize>,
    repeated: &std::collections::HashSet<String>,
    heading_line: bool,
    heading: Option<HeadingEvidence>,
    body_size: f32,
    page_sizes: &[(f32, f32)],
    merge_cross_page: bool,
) -> bool {
    if !merge_cross_page {
        return false;
    }
    let key = (cur.pages[0], cur.column);
    let prev_page = prev.pages.last().copied().unwrap_or(0);
    let capacity = capacities.get(&key).copied().unwrap_or(28);
    let page_cap = page_caps.get(&prev_page).copied().unwrap_or(28);
    let body_left = lefts.get(&key).copied().unwrap_or(cur.x0);
    let support = left_support.get(&key).copied().unwrap_or((0, 0));
    let indent = if support.1 < 2 || support.0 * 2 < support.1 {
        IndentSignal::Unknown
    } else if cur.x0 > body_left + indent_tol(cur.font_size) {
        IndentSignal::Indented
    } else {
        IndentSignal::Flush
    };

    let cur_open = ends_open(&cur.text);
    let prev_open = ends_open(&prev.text);
    let hyphen_break = trailing_hyphen(&prev.text).is_some();
    let prev_short = is_cjk(&prev.text) && prev.text.trim().chars().count() * 5 <= page_cap * 4;
    let measure_continues = !line_short(&prev.text, page_cap) && !line_short(&cur.text, capacity);
    let continuation_evidence = prev_open
        || cur_open
        || trailing_hyphen(&prev.text).is_some()
        || starts_lowercase_ascii(&cur.text)
        || measure_continues;
    let marker = marker_role(Some(&prev.text), &cur.text, None, capacity, true);
    let cur_marker = marker == MarkerRole::Item
        || starts_numbered_item(&cur.text)
        || starts_alpha_item(&cur.text)
        || starts_bullet(&cur.text)
        || is_heading_like(&cur.text)
        || is_clause_line(&cur.text)
        || starts_note(&cur.text)
        || starts_caption(&cur.text)
        || starts_english_heading(&cur.text)
        || starts_footnote(&cur.text);
    let small_font =
        body_size > 0.0 && (prev.font_size < 0.8 * body_size || cur.font_size < 0.8 * body_size);
    let block_protected = heading_line
        || (starts_year(&cur.text) && starts_year(&prev.text))
        || cur.centered
        || cur_marker
        || starts_footnote(&prev.text)
        || small_font
        || bare_numeric(&prev.text)
        || bare_numeric(&cur.text)
        || looks_like_page_folio(&prev.text)
        || looks_like_page_folio(&cur.text)
        || repeated.contains(&super::furniture::mask(prev.text.trim()))
        || repeated.contains(&super::furniture::mask(cur.text.trim()));
    let page_break = prev_page != cur.pages[0];
    let next_top_left =
        page_sizes.get(cur.pages[0]).filter(|_| page_break).and_then(|(width, height)| {
            (*width > 0.0 && *height > 0.0)
                .then(|| starts_top_left_quadrant(cur.x0, cur.baseline, *width, *height))
        });
    let tail_at_bottom =
        page_sizes.get(prev_page).filter(|_| page_break).and_then(|(_, height)| {
            (*height > 0.0).then(|| ends_in_bottom_band(prev.baseline, *height))
        });
    let semicolon = ends_semicolon(&prev.text);
    let colon = ends_colon(&prev.text);

    let signals = CrossBreakSignals {
        indent,
        block_protected,
        size_ok: (cur.font_size - prev.font_size).abs() <= 0.7,
        terminal: ends_terminal(&prev.text) && !semicolon && !colon,
        semicolon,
        colon,
        prev_short,
        continuation_evidence,
        open_punct: prev_open,
        latin: !is_cjk(&prev.text) && !is_cjk(&cur.text),
        hyphen_break,
        next_top_left,
        tail_at_bottom,
        spacing_break: None,
    };
    signals.decide(heading, marker) == Decision::Continue
}

/// Pre-scan title evidence for every line that starts a page or column.
/// `None` elsewhere: page-interior lines keep the same-page rules untouched.
fn page_start_heading_evidence(
    lines: &[Line],
    body_size: f32,
    page_caps: &std::collections::HashMap<usize, usize>,
) -> Vec<Option<HeadingEvidence>> {
    let mut out = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        let starts_flow = index == 0 || {
            let prev = &lines[index - 1];
            prev.pages.last() != Some(&line.pages[0]) || prev.column != line.column
        };
        if starts_flow {
            let capacity = page_caps.get(&line.pages[0]).copied().unwrap_or(28);
            let mut evidence =
                heading_evidence_for(line, lines.get(index + 1), body_size, capacity);
            // A flow that opens right after soft continuation punctuation
            // continues that sentence, so its short opening line is not a
            // standalone title. This keeps both consumers of the evidence -
            // `decide`'s cross-page veto and the same-page break - agreeing
            // with the gate above (item 331 / audit H1).
            if index > 0 && ends_soft_continuation(&lines[index - 1].text) {
                evidence.plain_title = false;
            }
            out.push(Some(evidence));
        } else {
            out.push(None);
        }
    }
    out
}

/// §5.5 title score for a line that starts a page or column. Only the strong
/// (`>= title_veto_at`) case is acted on. TextLayer font size/bold/centred are
/// used when present; OCR lines fall back to text shape because a uniform
/// recognition size carries no heading signal.
fn heading_evidence_for(
    cur: &Line,
    next: Option<&Line>,
    body_size: f32,
    capacity: usize,
) -> HeadingEvidence {
    let text = cur.text.trim();
    let len = text.chars().count();
    let measure = capacity.max(16);
    let mut score: i32 = 0;
    if is_heading_like(text) || is_clause_line(text) || starts_english_heading(text) {
        score += 4;
    }
    if body_size > 0.0 && cur.font_size >= 1.15 * body_size {
        score += 3;
    }
    if cur.bold {
        score += 2;
    }
    if cur.centered {
        score += 2;
    }
    let terminal = ends_terminal(text);
    let short = len * 5 <= measure * 3;
    if short && !terminal {
        score += 1;
    }
    let next_len = next.map_or(0, |n| n.text.trim().chars().count());
    let next_body = next.is_some_and(|n| {
        next_len > len
            && !is_heading_like(&n.text)
            && !is_clause_line(&n.text)
            && !starts_note(&n.text)
            && !starts_caption(&n.text)
            && !starts_footnote(&n.text)
            && !looks_like_page_folio(&n.text)
            && !starts_list_item(&n.text)
    });
    // A short, non-terminal line at a page/column start that introduces a
    // longer body line reads as a one-line paragraph of its own.
    let standalone = short && !terminal && next_body;
    if standalone {
        score += 2;
    }
    if next_body {
        score += 2;
    }
    let upperish = !is_cjk(text)
        && text.chars().any(|c| c.is_uppercase())
        && !text.chars().any(|c| c.is_lowercase());
    if upperish {
        score += 1;
    }
    if ends_open(text) || ends_semicolon(text) || ends_colon(text) {
        score -= 2;
    }
    // The narrow "plain title" shape: a short CJK line at the top of the page
    // with no numbering and no terminal punctuation. It is kept separate from
    // `score` because the same-page break must not fire for numbered or
    // font-sized headings, which the existing rules already split. The line
    // under it must be a body line: clearly longer, filling most of the
    // measure, and without the leader dots of a table-of-contents row (§9 keeps
    // those pages unchanged).
    let body_under_title = next_body
        && next_len >= len + 6
        && next_len * 5 >= measure * 3
        && !next.is_some_and(|n| n.text.contains(['…', '‥']));
    let plain_title = standalone
        && body_under_title
        && is_cjk(text)
        && (2..=24).contains(&len)
        && !is_heading_like(text)
        && !is_clause_line(text)
        && !starts_english_heading(text);
    HeadingEvidence { score: score.clamp(0, 255) as u8, plain_title }
}

/// Page-start geometry: the line begins in the left half and at or below the
/// vertical midpoint. The 50% thresholds are empirical (see
/// `docs/cross-page-pipeline.md`) and inclusive; boundary tests pin them.
fn starts_top_left_quadrant(x0: f32, baseline: f32, width: f32, height: f32) -> bool {
    x0 <= 0.5 * width && baseline >= 0.5 * height
}

/// Page-end geometry: the previous line's baseline sits in the bottom 15% of
/// the page. The threshold is inclusive and pinned by boundary tests.
fn ends_in_bottom_band(baseline: f32, height: f32) -> bool {
    baseline <= 0.15 * height
}

/// Heading-like line: clause numbers ("4.2 …", "3 …"), chapter/annex forms.
/// A plain 4-digit year at line start ("2024 年 …") is not a heading, so
/// dot-less numbers are limited to two digits.
fn is_heading_like(text: &str) -> bool {
    let t = text.trim();
    if t.chars().count() > 40 {
        return false;
    }
    let has_cjk = is_cjk(t);
    if !has_cjk {
        return false;
    }
    let chars: Vec<char> = t.chars().collect();
    // "第一章" / "第二节" / "附录 A" / "附件1" / "第一条 为规范…"
    for prefix in ["第", "附录", "附件"] {
        if t.starts_with(prefix) && t.chars().count() >= 4 {
            return true;
        }
    }
    // Chinese-numbered section label ("九、段落与行合并示例",
    // "十五、旋转页的边界检查"). Same shape as the Arabic forms below; the
    // paragraph-break caller additionally requires the line to be short so a
    // full-measure clause line is not cut. Multi-character numerals ("十一")
    // are common in the middle of a document and were previously missed.
    // A sentence that merely starts with a numeral-plus-comma ("一、二线城市
    // 用户的投诉。") ends in sentence punctuation and stays body text.
    if cjk_numbered_label(t)
        && t.chars().count() <= 30
        && !t.ends_with(&['。', '！', '？', '；', '，'][..])
    {
        return true;
    }
    // "4.2 标题" / "4.2.1 标题" / "3 标题"（数字部分后必须有空白）
    let mut i = 0;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return false;
    }
    let digits = i;
    let mut dots = 0;
    while i < chars.len() && matches!(chars[i], '.' | '．') {
        dots += 1;
        i += 1;
        while i < chars.len() && chars[i] == ' ' {
            i += 1;
        }
        let start = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    if i >= chars.len() {
        return false;
    }
    // 标题文字可以紧跟编号（"4.1理解组织及其环境"），也可以是空白分隔。
    if !chars[i].is_whitespace() && !is_cjk(&chars[i].to_string()) {
        return false;
    }
    if dots == 0 {
        // 无点编号的标题必须与文字之间有空白（"3 组织环境"），而且空白的
        // 首字不能是日期/数量单位：正文换行常常以 "1 日起…" "3 月…" 开头，
        // 那不是标题（本样本的公告正文就被这条误判切断过）。
        if !chars[i].is_whitespace() {
            return false;
        }
        let unit = chars[i..].iter().find(|c| !c.is_whitespace());
        if let Some(unit) = unit
            && matches!(
                unit,
                '年' | '月'
                    | '日'
                    | '号'
                    | '时'
                    | '分'
                    | '秒'
                    | '页'
                    | '条'
                    | '款'
                    | '项'
                    | '章'
                    | '节'
                    | '%'
                    | '％'
            )
        {
            return false;
        }
    }
    dots > 0 || digits <= 2
}

/// Year-led line: four digits followed by 年, a date separator or a space.
/// Award lists and timelines in brochures start every entry this way.
fn starts_year(text: &str) -> bool {
    let t = text.trim_start();
    let mut chars = t.chars();
    let digits: String = chars.by_ref().take(4).collect();
    if digits.len() != 4 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    matches!(chars.next(), Some('年' | '.' | ' ' | '\u{3000}'))
}

/// Clause body line: 第X条 / 第X款 / 第X项. It starts a new block, but unlike
/// a chapter heading it wraps into following lines, so it must not end one.
fn is_clause_line(text: &str) -> bool {
    let t = text.trim_start();
    let mut chars = t.chars();
    if chars.next() != Some('第') {
        return false;
    }
    let mut saw_number = false;
    for ch in chars.by_ref() {
        if ch.is_ascii_digit()
            || matches!(
                ch,
                '一' | '二'
                    | '三'
                    | '四'
                    | '五'
                    | '六'
                    | '七'
                    | '八'
                    | '九'
                    | '十'
                    | '百'
                    | '千'
                    | '零'
            )
        {
            saw_number = true;
            continue;
        }
        return saw_number && matches!(ch, '条' | '款' | '项');
    }
    false
}

/// Note lines ("注：", "注1：", "备注：") start their own paragraph.
fn starts_note(text: &str) -> bool {
    let t = text.trim_start();
    let Some(rest) = t.strip_prefix('注').or_else(|| t.strip_prefix("备注")) else {
        return false;
    };
    let rest = rest
        .trim_start_matches(|c: char| c.is_ascii_digit() || ('\u{FF10}'..='\u{FF19}').contains(&c));
    rest.starts_with('：') || rest.starts_with(':')
}

/// List items that should each start their own paragraph.
/// Classify the list-marker format that a line starts with.
fn marker_kind(text: &str) -> MarkerKind {
    let t = text.trim_start();
    let mut chars = t.chars();
    let Some(first) = chars.next() else {
        return MarkerKind::None;
    };
    // a) A) 1) （1） (1) ①
    if first.is_ascii_alphabetic() {
        let rest: String = chars.take(2).collect();
        return if rest.starts_with(')') || rest.starts_with('．') || rest.starts_with('.') {
            MarkerKind::Alpha
        } else {
            MarkerKind::None
        };
    }
    if first.is_ascii_digit() {
        let rest: String = chars.take(2).collect();
        return if rest.starts_with(')') || rest.starts_with('.') {
            MarkerKind::Digit
        } else {
            MarkerKind::None
        };
    }
    // 一、 二、 十一、 (Chinese subdivision numbering). The numeral can be
    // more than one character ("十一"), so consume the whole run before
    // looking for the separator; peeking two characters missed "十二、",
    // "十五、" and glued those labels to the body line below them.
    if matches!(first, '一' | '二' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十' | '百')
    {
        let mut next = chars.next();
        while matches!(
            next,
            Some('一' | '二' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十' | '百')
        ) {
            next = chars.next();
        }
        return if matches!(next, Some('、' | '．' | '.')) {
            MarkerKind::CjkNumeral
        } else {
            MarkerKind::None
        };
    }
    if matches!(first, '（' | '(') {
        let rest: String = chars.take(4).collect();
        return if rest.contains('）') || rest.contains(')') {
            MarkerKind::Paren
        } else {
            MarkerKind::None
        };
    }
    if ('\u{2460}'..='\u{2473}').contains(&first) {
        return MarkerKind::Circled;
    }
    MarkerKind::None
}

/// Compatibility wrapper: does the line start with any list marker? The
/// boundary callers use [`marker_role`] instead of this bare predicate.
fn starts_list_item(text: &str) -> bool {
    marker_kind(text) != MarkerKind::None
}

/// Role of the marker at the start of `cur`. `at_flow_start` means a
/// page/column boundary; `capacity` is the page measure in characters.
fn marker_role(
    prev: Option<&str>,
    cur: &str,
    next: Option<&str>,
    capacity: usize,
    at_flow_start: bool,
) -> MarkerRole {
    match marker_kind(cur) {
        MarkerKind::None => MarkerRole::None,
        MarkerKind::Circled => circled_role(prev, cur, next, capacity, at_flow_start),
        _ => MarkerRole::Item,
    }
}

/// ①–⑳ role. A page/column start defaults to a real item; a same-page wrap
/// after `；，、：` is an inline enumeration. Between the two, shape decides:
/// a full line that runs into the body leans inline, while a short line with
/// a separator and a following circled item leans item.
fn circled_role(
    prev: Option<&str>,
    cur: &str,
    next: Option<&str>,
    capacity: usize,
    at_flow_start: bool,
) -> MarkerRole {
    let cur_text = cur.trim_start();
    let cur_len = cur_text.chars().count();
    let cap = capacity.max(16);
    let prev_text = prev.map(str::trim_end).unwrap_or("");
    let prev_soft = !prev_text.is_empty()
        && (ends_open(prev_text) || ends_semicolon(prev_text) || ends_colon(prev_text));
    let prev_hard = !prev_text.is_empty() && ends_terminal(prev_text);
    let cur_full = cur_len * 5 >= cap * 4;
    let cur_short = cur_len * 5 <= cap * 3;
    let sep_after = circled_followed_by_separator(cur_text);
    let next_circled = next.is_some_and(|n| marker_kind(n) == MarkerKind::Circled);
    let next_body = next.is_some_and(|n| {
        let nlen = n.trim().chars().count();
        nlen > cur_len && !starts_list_item(n)
    });

    if at_flow_start {
        // A circled line at the top of a page/column is a real entry unless
        // the previous flow ended on soft punctuation and this line clearly
        // fills the measure (then it is wrapped prose).
        if prev_soft && cur_full {
            return MarkerRole::Inline;
        }
        return MarkerRole::Item;
    }
    if prev_soft {
        return MarkerRole::Inline;
    }
    if prev_hard {
        return MarkerRole::Item;
    }
    let mut inline = 0i32;
    let mut item = 0i32;
    if cur_full {
        inline += 2;
    }
    if cur_short {
        item += 2;
    }
    if sep_after {
        item += 2;
    }
    if next_circled {
        item += 2;
    }
    if next_body {
        inline += 1;
    }
    if prev_text.is_empty() {
        item += 1;
    }
    if inline > item {
        MarkerRole::Inline
    } else {
        MarkerRole::Item
    }
}

/// Does a circled marker have a separating space/dot/paren right after it?
fn circled_followed_by_separator(text: &str) -> bool {
    let mut chars = text.trim_start().chars();
    let _ = chars.next();
    matches!(
        chars.next(),
        Some(' ' | '\t' | '\u{3000}' | '、' | '．' | '.' | '）' | ')' | '。' | '：' | ':')
    )
}

/// Numbered items with the ideographic comma (`67、`) or a multi-digit run
/// followed by a full stop (`12.`), which `starts_list_item`'s two-character
/// peek does not cover. Used only by the cross-page guard so same-page block
/// assembly keeps its existing treatment.
fn starts_numbered_item(text: &str) -> bool {
    let t = text.trim_start();
    let mut chars = t.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    while chars.clone().next().is_some_and(|c| c.is_ascii_digit()) {
        chars.next();
    }
    matches!(chars.next(), Some(')' | '.' | '\u{FF09}' | '\u{FF0E}' | '\u{3001}'))
}

/// Lettered items with a full-width or ASCII right parenthesis (`a）`,
/// `B）`). The shared `starts_list_item` only peeks two characters, so this
/// stays in the cross-page guard and does not change same-page block assembly.
fn starts_alpha_item(text: &str) -> bool {
    let t = text.trim_start();
    let mut chars = t.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && matches!(chars.next(), Some(')' | '\u{FF09}' | '.' | '\u{FF0E}' | '\u{3001}'))
}

/// Word sets harvested from the whole document, driving the hyphen cascade.
struct Vocab {
    words: HashSet<String>,
    hyphenated: HashSet<String>,
}

impl Vocab {
    fn build(lines: &[Line]) -> Self {
        let mut words = HashSet::new();
        let mut hyphenated = HashSet::new();
        for line in lines {
            for (i, token) in line.text.split_whitespace().enumerate() {
                let is_last = line.text.split_whitespace().count() == i + 1;
                let cleaned: String =
                    token.trim_matches(|c: char| !c.is_alphabetic() && c != '-').to_lowercase();
                if cleaned.is_empty() {
                    continue;
                }
                if let Some((a, b)) = cleaned.split_once('-') {
                    // A hyphenated compound seen intact mid-line (a trailing
                    // hyphen at line end is a break, not a compound).
                    if !is_last
                        && !a.is_empty()
                        && !b.is_empty()
                        && a.chars().all(char::is_alphabetic)
                        && b.chars().all(char::is_alphabetic)
                    {
                        hyphenated.insert(cleaned.clone());
                    }
                } else if cleaned.chars().all(char::is_alphabetic) && cleaned.len() >= 3 {
                    words.insert(cleaned);
                }
            }
        }
        Self { words, hyphenated }
    }
}

/// Hyphen characters that mark an end-of-line break.
fn trailing_hyphen(text: &str) -> Option<(usize, char)> {
    let trimmed = text.trim_end();
    let c = trimmed.chars().last()?;
    if matches!(c, '-' | '\u{2010}' | '\u{ad}') {
        Some((trimmed.len() - c.len_utf8(), c))
    } else {
        None
    }
}

/// If `lines[i]` ends hyphenated and `lines[i + 1]` starts with a plausible
/// completion, pull the completion up into `lines[i]` (dropping or keeping
/// the hyphen per the module-level cascade). Removes `lines[i + 1]` when it
/// empties, folding its page into the merged line.
fn dehyphenate_pair(lines: &mut Vec<Line>, i: usize, vocab: &Vocab) {
    let (head_line, tail_line) = (&lines[i], &lines[i + 1]);
    let Some((hyphen_at, hyphen_char)) = trailing_hyphen(&head_line.text) else {
        return;
    };
    let head: String = head_line.text[..hyphen_at]
        .chars()
        .rev()
        .take_while(|c| c.is_alphabetic())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let Some(first_token) = tail_line.text.split_whitespace().next().map(String::from) else {
        return;
    };
    let tail: String = first_token.chars().take_while(|c| c.is_alphabetic()).collect();
    let rest = tail_line
        .text
        .trim_start()
        .strip_prefix(&first_token)
        .unwrap_or("")
        .trim_start()
        .to_string();
    let tail_page = tail_line.pages[0];
    let soft = hyphen_char == '\u{ad}';
    // Plausibility gate: letters on both sides, real fragments.
    if !soft && (head.chars().count() < 2 || tail.chars().count() < 2) {
        return;
    }
    if head.is_empty() || tail.is_empty() {
        return;
    }

    let fused = format!("{}{}", head.to_lowercase(), tail.to_lowercase());
    let compound = format!("{}-{}", head.to_lowercase(), tail.to_lowercase());
    let keep_hyphen = if soft || vocab.words.contains(&fused) {
        false
    } else {
        vocab.hyphenated.contains(&compound)
            || tail.chars().next().is_some_and(char::is_uppercase)
            || COMPOUND_PREFIXES.contains(&head.to_lowercase().as_str())
    };

    // Rebuild the head line: text up to the hyphen (+ hyphen if kept) + the
    // next line's whole first token (with any trailing punctuation).
    let mut new_head = lines[i].text[..hyphen_at].to_string();
    if keep_hyphen {
        new_head.push('-');
    }
    new_head.push_str(&first_token);
    lines[i].text = new_head;

    if !lines[i].pages.contains(&tail_page) {
        lines[i].pages.push(tail_page);
    }
    if rest.is_empty() {
        lines.remove(i + 1);
    } else {
        lines[i + 1].text = rest;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::testutil::{body_lines, page, run};
    use crate::layout::{LayoutOptions, reconstruct, reconstruct_with};

    fn all_lines(layout: &crate::layout::Layout) -> Vec<&Line> {
        layout.blocks.iter().flat_map(|b| &b.lines).collect()
    }

    #[test]
    fn indents_quantize_per_column() {
        let runs = vec![
            run("flush line", 72.0, 700.0, 10.0, 0),
            run("flush again with wobble", 72.3, 688.0, 10.0, 0),
            run("one level in", 90.0, 676.0, 10.0, 0),
            run("two levels in", 108.0, 664.0, 10.0, 0),
        ];
        let layout = reconstruct(&[page(runs)]);
        let indents: Vec<u8> = all_lines(&layout).iter().map(|l| l.indent).collect();
        assert_eq!(indents, vec![0, 0, 1, 2]);
    }

    #[test]
    fn hyphen_breaks_follow_compound_and_range_evidence() {
        // Name each case so a failure says which rule and input broke.
        let cases: &[(&str, &[&str], &[&str])] = &[
            (
                "soft break is repaired",
                &["the office of the Governor, com-", "posed of the Governor and offices"],
                &["composed", "composed\nof the Governor"],
            ),
            (
                "compound seen intact elsewhere keeps its hyphen",
                &[
                    "continue the client-lawyer relationship after",
                    "retention and also the client-",
                    "lawyer privilege discussion here",
                ],
                &["the client-lawyer\nprivilege"],
            ),
            (
                "fused word seen elsewhere drops the hyphen",
                &["the commission met yesterday and the com-", "mission adjourned quickly"],
                &["the commission\nadjourned"],
            ),
            (
                "capitalized tail keeps its hyphen",
                &["a treaty between the Anglo-", "American parties was signed"],
                &["Anglo-American"],
            ),
            (
                "compound prefix keeps its hyphen",
                &["this was a non-", "party subpoena served on the firm"],
                &["non-party"],
            ),
            (
                "numeric range is never fused",
                &["see sections 12-", "14 of the code for details"],
                &["12-\n14"],
            ),
        ];
        for (case, lines, expected) in cases {
            let runs = body_lines(lines, 72.0, 700.0, 12.0, 0);
            let text = reconstruct(&[page(runs)]).text();
            for want in *expected {
                assert!(text.contains(want), "{case}: expected {want:?} in {text:?}");
            }
        }
    }

    #[test]
    fn paragraph_merges_across_pages_when_sentence_continues() {
        let p1 = page(body_lines(
            &["the powers of the office extend to", "matters concerning the"],
            72.0,
            120.0,
            12.0,
            0,
        ));
        let p2 = page(body_lines(
            &["administration of justice generally.", "A new paragraph starts."],
            72.0,
            700.0,
            12.0,
            1,
        ));
        let layout = reconstruct(&[p1, p2]);
        assert!(
            layout.blocks[0].lines.iter().any(|l| l.text.contains("administration of justice")),
            "continuation must merge into the same block"
        );
    }

    #[test]
    fn terminal_punctuation_blocks_the_cross_page_merge() {
        let p1 = page(body_lines(&["the previous provision ends here."], 72.0, 120.0, 12.0, 0));
        let p2 = page(body_lines(&["The next provision begins now"], 72.0, 700.0, 12.0, 1));
        let layout = reconstruct(&[p1, p2]);
        assert_eq!(layout.blocks.len(), 2, "terminal stop = separate blocks");
    }

    #[test]
    fn hyphen_pull_across_pages_records_both_pages() {
        let p1 = page(body_lines(&["this provision was under con-"], 72.0, 120.0, 12.0, 0));
        let p2 = page(body_lines(&["sideration by the committee today"], 72.0, 700.0, 12.0, 1));
        let layout = reconstruct(&[p1, p2]);
        let text = layout.text();
        assert!(text.contains("consideration"), "got: {text}");
        let first = &layout.blocks[0].lines[0];
        assert_eq!(first.pages, vec![0, 1], "merged line spans both pages");
    }

    fn crossed_pages(second: &[&str], second_x: f32) -> crate::layout::Layout {
        let p1 = page(body_lines(
            &["甲方应当按照合同约定提供保洁服务并", "保证服务人员按时到场完成约定工作"],
            72.0,
            120.0,
            12.0,
            0,
        ));
        let mut p2_runs = body_lines(second, second_x, 700.0, 12.0, 1);
        p2_runs.extend(body_lines(
            &["后续正文继续排版内容。", "再下一行正文内容。"],
            72.0,
            688.0,
            12.0,
            1,
        ));
        let p2 = page(p2_runs);
        reconstruct(&[p1, p2])
    }

    #[test]
    fn chinese_paragraph_merges_across_pages() {
        let layout = crossed_pages(&["范围内的全部内容。"], 72.0);
        assert!(boundary_merged(&layout, "约定工作", "范围内的全部内容"), "{}", layout.text());
        assert!(layout.text().contains("范围内的全部内容"), "{}", layout.text());
    }

    fn boundary_merged(layout: &crate::layout::Layout, prev: &str, cur: &str) -> bool {
        layout.blocks.iter().any(|block| {
            block.lines.iter().any(|line| line.text.contains(prev))
                && block.lines.iter().any(|line| line.text.contains(cur))
        })
    }

    fn crossed_pages_with(
        prev_last: &str,
        second: &[&str],
        second_x: f32,
    ) -> crate::layout::Layout {
        let p1 = page(body_lines(
            &["甲方应当按照合同约定提供保洁服务并", prev_last],
            72.0,
            120.0,
            12.0,
            0,
        ));
        let mut p2_runs = body_lines(second, second_x, 700.0, 12.0, 1);
        p2_runs.extend(body_lines(
            &["后续正文继续排版内容。", "再下一行正文内容。"],
            72.0,
            688.0,
            12.0,
            1,
        ));
        reconstruct(&[p1, page(p2_runs)])
    }

    #[test]
    fn semicolon_at_page_end_continues() {
        let layout =
            crossed_pages_with("保证服务人员按时到场完成约定工作；", &["范围内的全部内容。"], 72.0);
        assert!(boundary_merged(&layout, "约定工作；", "范围内的全部内容"), "{}", layout.text());
    }

    #[test]
    fn strong_sentence_end_at_page_end_stops() {
        let layout =
            crossed_pages_with("保证服务人员按时到场完成约定工作。", &["范围内的全部内容。"], 72.0);
        assert!(!boundary_merged(&layout, "约定工作。", "范围内的全部内容"), "{}", layout.text());
    }

    #[test]
    fn colon_continues_into_body_but_not_into_a_list() {
        let layout =
            crossed_pages_with("保证服务人员按时到场完成约定工作：", &["范围内的全部内容。"], 72.0);
        assert!(boundary_merged(&layout, "约定工作：", "范围内的全部内容"), "{}", layout.text());
        let layout = crossed_pages_with(
            "保证服务人员按时到场完成约定工作：",
            &["1. 乙方应当提交报告"],
            72.0,
        );
        assert!(!boundary_merged(&layout, "约定工作：", "乙方应当提交报告"), "{}", layout.text());
    }

    #[test]
    fn footnote_start_is_not_merged() {
        let layout =
            crossed_pages_with("保证服务人员按时到场完成约定工作", &["[1] 本条为脚注说明。"], 72.0);
        assert!(!boundary_merged(&layout, "约定工作", "本条为脚注说明"), "{}", layout.text());
    }

    #[test]
    fn sparse_next_page_is_not_guessed() {
        let p1 = page(body_lines(
            &["甲方应当按照合同约定提供保洁服务并", "保证服务人员按时到场完成约定工作"],
            72.0,
            120.0,
            12.0,
            0,
        ));
        let p2 = page(body_lines(&["范围内的全部内容。"], 72.0, 700.0, 12.0, 1));
        let layout = reconstruct(&[p1, p2]);
        assert!(!boundary_merged(&layout, "约定工作", "范围内的全部内容"), "{}", layout.text());
    }

    #[test]
    fn previous_page_must_reach_the_bottom_band() {
        let p1 = page(body_lines(
            &["这一页很早就结束并且没有写到页底", "于是下一页不是同一段的延续"],
            72.0,
            700.0,
            12.0,
            0,
        ));
        let p2 = page(body_lines(
            &["下一页从页顶开始。", "第二行正文内容。", "第三行正文内容。"],
            72.0,
            700.0,
            12.0,
            1,
        ));
        let layout = reconstruct(&[p1, p2]);
        assert!(!boundary_merged(&layout, "延续", "下一页从页顶开始"), "{}", layout.text());
    }

    #[test]
    fn next_page_must_start_in_the_top_left_quadrant() {
        let p1 = page(body_lines(
            &["这一页写到页底并且段落尚未结束", "最后一行仍然没有句末标点"],
            72.0,
            120.0,
            12.0,
            0,
        ));
        let p2 = page(body_lines(
            &["下一页从半页开始。", "第二行正文内容。", "第三行正文内容。"],
            72.0,
            300.0,
            12.0,
            1,
        ));
        let layout = reconstruct(&[p1, p2]);
        assert!(!boundary_merged(&layout, "标点", "下一页从半页开始"), "{}", layout.text());
    }

    #[test]
    fn cross_page_geometry_thresholds_are_inclusive() {
        let (width, height) = (612.0, 792.0);
        assert!(starts_top_left_quadrant(0.5 * width, 0.5 * height, width, height));
        assert!(!starts_top_left_quadrant(0.5 * width + 0.01, 0.5 * height, width, height));
        assert!(!starts_top_left_quadrant(0.5 * width, 0.5 * height - 0.01, width, height));
        assert!(ends_in_bottom_band(0.15 * height, height));
        assert!(!ends_in_bottom_band(0.15 * height + 0.01, height));

        // Narrow cross-column pages must take half of their own width, not a
        // full-page left-half boundary.
        assert!(starts_top_left_quadrant(100.0, 400.0, 200.0, 800.0));
        assert!(!starts_top_left_quadrant(100.01, 400.0, 200.0, 800.0));
    }

    #[test]
    fn cross_page_heading_is_not_merged() {
        let layout = crossed_pages(&["第十二条 知识产权归属"], 72.0);
        assert!(!boundary_merged(&layout, "约定工作", "知识产权归属"), "{}", layout.text());
    }

    #[test]
    fn cross_page_list_item_is_not_merged() {
        for item in [
            "（1）乙方应当提交报告",
            "1. 乙方应当提交报告",
            "67、乙方应当提交报告",
            "a）乙方应当提交报告",
            "①乙方应当提交报告",
        ] {
            let layout = crossed_pages(&[item], 72.0);
            assert!(!boundary_merged(&layout, "约定工作", item), "{item}: {}", layout.text());
        }
    }

    #[test]
    fn cross_page_caption_is_not_merged() {
        for caption in ["图 1 系统架构示意", "表2-1 设备清单", "Figure 3 shows the flow"]
        {
            let layout = crossed_pages(&[caption], 72.0);
            assert!(!boundary_merged(&layout, "约定工作", caption), "{caption}: {}", layout.text());
        }
    }

    #[test]
    fn cross_page_table_row_is_not_merged() {
        let line = |text: &str, page: usize| Line {
            text: text.into(),
            x0: 72.0,
            baseline: 700.0,
            indent: 0,
            font_size: 10.0,
            bold: false,
            centered: false,
            source: crate::layout::TextSource::TextLayer,
            column: 0,
            pages: vec![page],
        };
        let mut leading = LeadingEstimate::default();
        let mut page_caps = std::collections::HashMap::new();
        page_caps.insert(0, 20);
        assert!(is_block_break(
            &line("以下为本次采购的设备明细", 0),
            &line("设备名称", 1),
            &mut leading,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            10.0,
            &page_caps,
            true,
            &std::collections::HashSet::new(),
            &Default::default(),
            None,
            None,
            &[],
            true,
        ));
    }

    #[test]
    fn column_break_merges_a_continued_english_paragraph() {
        let mut runs = Vec::new();
        for (i, text) in [
            "this column ends with a sentence that",
            "keeps going because the paragraph is",
            "not finished at the bottom of this",
            "column and must continue in the next",
            "column without a paragraph break at",
            "all in the middle of the sentence and",
        ]
        .iter()
        .enumerate()
        {
            runs.push(run(text, 72.0, 700.0 - i as f32 * 12.0, 10.0, 0));
        }
        for (i, text) in [
            "the paragraph carries on right here.",
            "a second paragraph starts after this.",
            "its body is long enough to fill the",
            "column measure for the layout pass",
            "and keep the right column plausible",
            "for gutter detection in this test.",
        ]
        .iter()
        .enumerate()
        {
            runs.push(run(text, 330.0, 700.0 - i as f32 * 12.0, 10.0, 0));
        }
        let layout = reconstruct(&[page(runs)]);
        assert!(
            layout.blocks[0].lines.iter().any(|l| l.text.contains("carries on")),
            "column continuation must merge: {}",
            layout.text()
        );
    }

    #[test]
    fn cross_page_indented_paragraph_is_not_merged() {
        let p1 = page(body_lines(
            &["甲方应当按照合同约定提供保洁服务并", "保证服务人员按时到场完成约定工作"],
            72.0,
            120.0,
            12.0,
            0,
        ));
        let mut p2_runs = body_lines(&["这是另起一段的正文内容。"], 96.0, 700.0, 12.0, 1);
        p2_runs.extend(body_lines(&["下一行回到版心左缘继续排版。"], 72.0, 688.0, 12.0, 1));
        p2_runs.extend(body_lines(&["再下一行仍在版心左缘。"], 72.0, 676.0, 12.0, 1));
        let layout = reconstruct(&[p1, page(p2_runs)]);
        assert!(
            !layout.blocks.iter().any(|b| {
                b.lines.iter().any(|l| l.text.contains("约定工作"))
                    && b.lines.iter().any(|l| l.text.contains("另起一段"))
            }),
            "first-line indent = new paragraph: {}",
            layout.text()
        );
    }

    #[test]
    fn cross_page_footer_is_not_merged() {
        let p1 = page(body_lines(
            &["甲方应当按照合同约定提供保洁服务并", "第 5 页 共 12 页"],
            72.0,
            120.0,
            12.0,
            0,
        ));
        let p2 = page(body_lines(&["保证服务人员按时到场。"], 72.0, 700.0, 12.0, 1));
        let layout = reconstruct(&[p1, p2]);
        assert!(
            !layout.blocks.iter().any(|b| {
                b.lines.iter().any(|l| l.text.contains("共 12 页"))
                    && b.lines.iter().any(|l| l.text.contains("保证服务人员"))
            }),
            "folio is a barrier: {}",
            layout.text()
        );
    }

    #[test]
    fn cross_page_merge_can_be_disabled() {
        let p1 = page(body_lines(
            &["甲方应当按照合同约定提供保洁服务并", "保证服务人员按时到场完成约定工作"],
            72.0,
            120.0,
            12.0,
            0,
        ));
        let p2 = page(body_lines(
            &["范围内的全部内容。", "后续正文继续排版内容。", "再下一行正文内容。"],
            72.0,
            700.0,
            12.0,
            1,
        ));
        let layout = reconstruct_with(
            &[p1, p2],
            &LayoutOptions { merge_cross_page: false, ..LayoutOptions::default() },
        );
        assert!(!boundary_merged(&layout, "约定工作", "范围内的全部内容"), "{}", layout.text());
    }

    #[test]
    fn indent_jump_starts_a_new_block() {
        let runs = vec![
            run("Section 101. Something is stated here", 146.0, 700.0, 10.0, 0),
            run("and continues at the flush margin left.", 134.0, 688.0, 10.0, 0),
            run("Section 102. A new subdivision starts", 146.0, 676.0, 10.0, 0),
        ];
        let layout = reconstruct(&[page(runs)]);
        assert_eq!(layout.blocks.len(), 2, "indent jump right = new block");
    }

    #[test]
    fn hanging_indent_continuation_stays_in_its_block() {
        // TOC style: the wrapped part of an entry is indented right, and the
        // entry is mid-sentence (even mid-word) at the wrap.
        let runs = vec![
            run("Chapter 33 Hearings concerning Termina-", 80.0, 700.0, 10.0, 0),
            run("tion of Parental Rights . . . 356", 100.0, 688.0, 10.0, 0),
        ];
        let layout = reconstruct(&[page(runs)]);
        assert_eq!(layout.blocks.len(), 1, "hanging indent is a continuation");
        assert!(
            layout.text().contains("Termination"),
            "hyphen repaired across the hanging indent: {}",
            layout.text()
        );
    }

    #[test]
    fn vertical_gap_starts_a_new_block() {
        let runs = vec![
            run("first paragraph line one here", 72.0, 700.0, 10.0, 0),
            run("first paragraph line two here", 72.0, 688.0, 10.0, 0),
            run("second paragraph after a gap", 72.0, 652.0, 10.0, 0),
        ];
        let layout = reconstruct(&[page(runs)]);
        assert_eq!(layout.blocks.len(), 2);
    }

    /// Property-ish round trip: a word stream laid out with varying line
    /// widths, page breaks, and per-page furniture must come back in order
    /// with nothing lost or invented.
    #[test]
    fn word_stream_round_trips_through_layout() {
        let words: Vec<String> = (0..600).map(|i| format!("word{i}")).collect();
        let mut rng = 0x2545f4914f6cdd1du64;
        let mut next = |bound: usize| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng % bound as u64) as usize
        };
        for _trial in 0..5 {
            let mut pages_vec = Vec::new();
            let mut remaining = words.clone();
            let mut page_index = 0;
            while !remaining.is_empty() {
                let mut runs = vec![run("REPEATED HEADER", 220.0, 772.0, 9.0, page_index)];
                let mut y = 690.0; // below the top furniture band
                while !remaining.is_empty() && y > 100.0 {
                    let take = (3 + next(6)).min(remaining.len());
                    let line: Vec<String> = remaining.drain(..take).collect();
                    runs.push(run(&line.join(" "), 72.0, y, 10.0, page_index));
                    y -= 12.0;
                }
                runs.push(run(&format!("{}", page_index + 1), 300.0, 40.0, 10.0, page_index));
                pages_vec.push(page(runs));
                page_index += 1;
            }
            let layout = reconstruct(&pages_vec);
            let text = layout.text();
            let got: Vec<&str> = text.split_whitespace().collect();
            let want: Vec<&str> = words.iter().map(String::as_str).collect();
            assert_eq!(got, want, "word stream must survive the round trip");
            assert_eq!(
                layout.furniture.len(),
                2 * pages_vec.len(),
                "header + page number accounted per page"
            );
        }
    }
    #[test]
    fn heading_like_accepts_no_space_after_clause_number() {
        assert!(is_heading_like("4.1理解组织及其环境"));
        assert!(is_heading_like("4 组织环境"));
        assert!(is_heading_like("附录 A 资料性附录"));
        assert!(!is_heading_like("2024年5月18日发布"));
        assert!(!is_heading_like("本标准适用于各类组织。"));
    }

    #[test]
    fn chinese_numbered_label_is_a_heading() {
        // Single- and multi-character numerals both open a section; the
        // multi-character forms used to be missed because only the next two
        // characters were inspected.
        assert!(is_heading_like("九、段落与行合并示例"));
        assert!(is_heading_like("十一、表格前说明"));
        assert!(is_heading_like("十二、表格与段落边界"));
        assert!(is_heading_like("十五、旋转页的边界检查"));
        assert!(is_heading_like("十九、表格后的说明"));
        assert!(!is_heading_like("一二线城市用户的投诉。"));
        // A sentence that only happens to start with "一、" is body text.
        assert!(!is_heading_like("一、二线城市用户的投诉。"));
        assert!(!is_heading_like("十二表格"));
        assert!(starts_list_item("十一、表格前说明"));
        assert!(starts_list_item("十九、表格后的说明"));
        assert!(!starts_list_item("十一个人的队伍"));
    }

    #[test]
    fn heading_like_rejects_date_continuations() {
        // 正文换行常以 "1 日起…" "3 月…" 开头；那是日期的续行，不是标题。
        assert!(!is_heading_like("1日起，电子证书申领功能模块上线试运行"));
        assert!(!is_heading_like("1 日起，电子证书申领功能模块上线试运行"));
        assert!(!is_heading_like("3 月 1 日起施行"));
        assert!(!is_heading_like("12 号公告"));
        assert!(is_heading_like("3 组织环境"));
        assert!(is_heading_like("4.2 术语和定义"));
    }

    #[test]
    fn full_width_cjk_lines_are_not_short() {
        // 每行 28 字的中文正文：旧阈值（<=28 字即短行）会把整页拆成单行段。
        let runs = vec![
            run(&"中".repeat(27), 80.0, 700.0, 14.75, 0),
            run(&"文".repeat(28), 72.0, 668.8, 14.75, 0),
            run(&"段".repeat(28), 72.0, 637.6, 14.75, 0),
            run(&"落".repeat(27), 72.0, 606.4, 14.75, 0),
        ];
        let layout = reconstruct(&[page(runs)]);
        assert_eq!(layout.blocks.len(), 1, "one paragraph: {}", layout.text());
    }

    #[test]
    fn date_continuation_merges_with_its_paragraph() {
        let runs = vec![
            run("个人及其委托人可按规定程序申领和使用电子证书。2025年3月", 80.0, 700.0, 14.75, 0),
            run("1日起，电子证书申领功能模块上线试运行", 76.2, 668.8, 14.75, 0),
        ];
        let layout = reconstruct(&[page(runs)]);
        assert_eq!(layout.blocks.len(), 1, "date continuation is body text");
    }

    #[test]
    fn signature_and_date_stay_separate() {
        let runs = vec![
            run(
                "这是正文第一行，用来给版面定宽，后面还有内容需要继续排版。",
                80.0,
                700.0,
                14.75,
                0,
            ),
            run("特此公告。", 72.0, 660.0, 14.75, 0),
            run("农业农村部", 354.0, 475.6, 14.75, 0),
            run("2025年2月9日", 337.0, 444.1, 14.75, 0),
        ];
        let layout = reconstruct(&[page(runs)]);
        let blocks: Vec<String> = layout
            .blocks
            .iter()
            .map(|b| b.lines.iter().map(|l| l.text.as_str()).collect::<String>())
            .collect();
        assert!(
            blocks.iter().any(|b| b == "农业农村部") && blocks.iter().any(|b| b == "2025年2月9日"),
            "signature and date must not merge: {blocks:?}"
        );
    }

    fn make_line_col(
        text: &str,
        x0: f32,
        baseline: f32,
        size: f32,
        column: u8,
        indent: u8,
    ) -> Line {
        Line {
            text: text.to_string(),
            x0,
            baseline,
            indent,
            font_size: size,
            bold: false,
            centered: false,
            source: crate::layout::TextSource::TextLayer,
            column,
            pages: vec![0],
        }
    }

    fn block_texts(blocks: &[super::super::Block]) -> Vec<String> {
        blocks
            .iter()
            .map(|block| block.lines.iter().map(|line| line.text.as_str()).collect())
            .collect()
    }

    fn make_line(text: &str, x0: f32, baseline: f32, size: f32, centered: bool) -> Line {
        Line {
            text: text.to_string(),
            x0,
            baseline,
            indent: 0,
            font_size: size,
            bold: false,
            centered,
            source: crate::layout::TextSource::TextLayer,
            column: 0,
            pages: vec![0],
        }
    }

    #[test]
    fn single_line_paragraphs_with_large_leading_stay_apart() {
        // rich_text.pdf: four style samples, 30 pt apart for 12 pt text. The
        // only gaps on the page are paragraph gaps, so the leading estimate
        // must not adopt 30 pt as the line rhythm.
        let lines = vec![
            make_line("Regular body sentence for control.", 72.0, 711.9, 12.0, false),
            make_line("Bold lead-in text", 72.0, 681.9, 12.0, false),
            make_line("Italic styled text", 72.0, 651.9, 12.0, false),
            make_line("Plain tail line.", 72.0, 621.9, 12.0, false),
        ];
        let blocks = into_blocks(lines);
        assert_eq!(blocks.len(), 4, "each styled sample is its own paragraph");
    }

    #[test]
    fn centered_two_line_title_stays_one_block() {
        // gov-caijin: a centered two-line title. Its lines start at different
        // x (the second is shorter), which must not read as a signature/date
        // pair; the body after it still starts a new block.
        let lines = vec![
            make_line("服务业经营主体贷款贴息政策", 156.0, 675.8, 22.0, true),
            make_line("支持范围参考", 232.2, 645.8, 22.0, true),
            make_line(
                "为指导各地区各相关部门做好服务业经营主体贷款贴息工作现参照",
                105.6,
                585.7,
                15.9,
                false,
            ),
        ];
        let blocks = into_blocks(lines);
        assert_eq!(blocks.len(), 2, "title + body: {blocks:?}");
        let title: String = blocks[0].lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(title, "服务业经营主体贷款贴息政策支持范围参考");
    }

    #[test]
    fn wide_title_line_without_a_centered_flag_keeps_its_second_line() {
        // gov-ndrc-1761: the first title line is long enough that the width
        // guard does not flag it as centered, while the shorter second line
        // is flagged. That one-way mismatch must not split the title.
        let lines = vec![
            make_line("乡村振兴（和美乡村建设及农村产业融合发展方", 87.6, 655.1, 20.1, false),
            make_line("向）中央预算内投资专项管理办法", 147.6, 621.1, 20.1, true),
            make_line(
                "第一条 为加强和规范乡村振兴（和美乡村建设及农村产业融合",
                110.8,
                531.9,
                15.0,
                false,
            ),
        ];
        let blocks = into_blocks(lines);
        assert_eq!(blocks.len(), 2, "title + body: {blocks:?}");
        let title: String = blocks[0].lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            title,
            "乡村振兴（和美乡村建设及农村产业融合发展方向）中央预算内投资专项管理办法"
        );
    }

    #[test]
    fn wide_title_wrap_survives_a_short_page_capacity() {
        // item 88 F3 (real-ndrc1, image OCR): every line's size is the page
        // median, so the title cannot be told apart by size. The first title
        // line is 21 characters on a 26-character measure — one character over
        // the old short-line test — while the centered second line passes, so
        // the mismatch used to split the title in two.
        let lines = vec![
            make_line("乡村振兴（和美乡村建设及农村产业融合发展方", 184.8, 1359.7, 31.0, false),
            make_line("向）中央预算内投资专项管理办法", 303.8, 1288.2, 31.0, true),
            make_line(
                "第一条为加强和规范乡村振兴（和美乡村建设及农村产业融",
                226.4,
                1226.0,
                31.0,
                false,
            ),
            make_line(
                "保项目顺利实施提高资金使用综合效益根据政府投资条例",
                169.2,
                1163.8,
                31.0,
                false,
            ),
        ];
        let blocks = into_blocks(lines);
        assert_eq!(blocks.len(), 2, "title + body: {blocks:?}");
        let title: String = blocks[0].lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            title,
            "乡村振兴（和美乡村建设及农村产业融合发展方向）中央预算内投资专项管理办法"
        );
    }

    #[test]
    fn display_heading_stack_stays_apart() {
        // intro-数科's "核心优势" column: 28 pt labels in a page whose body is
        // 9 pt. Each label is its own block even though the column has no full
        // line for the capacity rule to compare against.
        let mut lines = Vec::new();
        for i in 0..5 {
            lines.push(make_line(
                "公司拥有全场景智能视图大脑核心能力，以基于深度学习技术",
                130.0,
                800.0 - i as f32 * 20.0,
                9.0,
                false,
            ));
        }
        for (i, text) in [
            "核心优势",
            "全自研、全栈计算机视觉技术",
            "全系列软硬件产品",
            "全场景解决方案",
            "全方位服务能力",
        ]
        .into_iter()
        .enumerate()
        {
            lines.push(make_line(text, 202.9, 503.2 - i as f32 * 40.0, 28.0, false));
        }
        let texts = block_texts(&into_blocks(lines));
        for label in [
            "核心优势",
            "全自研、全栈计算机视觉技术",
            "全系列软硬件产品",
            "全场景解决方案",
            "全方位服务能力",
        ] {
            assert!(texts.iter().any(|text| text == label), "{label} merged: {texts:?}");
        }
    }

    #[test]
    fn section_label_does_not_merge_into_the_next_column() {
        let mut lines = Vec::new();
        for i in 0..4 {
            lines.push(make_line(
                "公司拥有全场景智能视图大脑核心能力，以基于深度学习技术",
                130.0,
                800.0 - i as f32 * 20.0,
                9.0,
                false,
            ));
        }
        lines.push(make_line_col("核心优势", 202.9, 503.2, 28.0, 0, 0));
        lines.push(make_line_col("全自研、全栈计算机视觉技术", 202.9, 463.0, 28.0, 1, 0));
        let texts = block_texts(&into_blocks(lines));
        assert!(texts.iter().any(|text| text == "核心优势"));
        assert!(texts.iter().any(|text| text == "全自研、全栈计算机视觉技术"));
    }

    #[test]
    fn year_led_entries_stay_apart() {
        let lines = vec![
            make_line("屡次获得AI业界和安防行业的认可", 130.0, 506.0, 24.0, false),
            make_line("2013年巴塞罗那全球智慧城市博览会决赛奖", 130.9, 470.6, 24.0, false),
            make_line(
                "2016年公安行业第一个人脸识别全国科技成果推广项目",
                130.9,
                434.6,
                24.0,
                false,
            ),
            make_line("2018年中国“雪亮工程”、智慧城市建设推荐品牌", 130.9, 398.6, 24.0, false),
        ];
        let texts = block_texts(&into_blocks(lines));
        assert_eq!(texts.len(), 4, "each award entry is its own block: {texts:?}");
    }

    #[test]
    fn year_inside_a_citation_does_not_split_its_paragraph() {
        // gov-ndrc-1761: a cited regulation begins a wrapped line with a
        // year; it continues the sentence and must not open a block.
        let lines = vec![
            make_line(
                "央预算内投资资金安排方式及项目管理的通知》（发改投资规",
                80.8,
                384.8,
                15.0,
                false,
            ),
            make_line("〔2020〕518号）等有关规定，制定本办法。", 80.8, 355.4, 15.0, false),
        ];
        let texts = block_texts(&into_blocks(lines));
        assert_eq!(texts.len(), 1, "citation continues the sentence: {texts:?}");
    }

    #[test]
    fn mixed_density_page_keeps_prose_together() {
        // A page with 127-char code/dense lines must not make 63-char prose
        // lines look "short" and start a block at every visual line.
        let mut lines = Vec::new();
        for i in 0..6 {
            lines.push(make_line(
                &"代".repeat(127),
                40.0 + i as f32 * 10.0,
                780.0 - i as f32 * 8.0,
                8.0,
                false,
            ));
        }
        lines.push(make_line(&"版".repeat(63), 42.5, 600.0, 8.0, false));
        lines.push(make_line(&"新".repeat(63), 42.5, 589.8, 8.0, false));
        lines.push(make_line(&"格".repeat(36), 42.5, 579.6, 8.0, false));
        let texts = block_texts(&into_blocks(lines));
        let paragraph: String =
            texts.iter().find(|text| text.starts_with("版版")).cloned().unwrap_or_default();
        assert_eq!(paragraph.chars().count(), 63 + 63 + 36, "prose split: {paragraph}");
    }

    #[test]
    fn display_label_then_long_description_starts_a_block() {
        // intro-数科's achievement pages: a 28 pt label ("人脸检测-…") and
        // the 29 pt description under it. The description is long, so the
        // both-short display rule does not apply; the label still ends a block.
        let mut lines = Vec::new();
        for i in 0..6 {
            lines.push(make_line(
                "公司拥有全场景智能视图大脑核心能力，以基于深度学习技术",
                130.0,
                800.0 - i as f32 * 20.0,
                9.0,
                false,
            ));
        }
        lines.push(make_line("人脸检测-对齐-识别-属性", 56.7, 597.3, 28.0, false));
        lines.push(make_line(
            "2017年、2018年美国国家技术标准局（NIST）非受限条件下人脸识别竞赛IJB-A人脸验证（Verification）、人脸辨认（Identification）双项冠军。",
            56.7,
            557.3,
            29.1,
            false,
        ));
        let texts = block_texts(&into_blocks(lines));
        assert!(
            texts.iter().any(|text| text == "人脸检测-对齐-识别-属性"),
            "label merged with its description: {texts:?}"
        );
    }

    #[test]
    fn product_label_then_same_size_description_starts_a_block() {
        // Product catalogue: 20 pt product names over 20 pt description
        // columns; the label is short for the column but not for the both-
        // short rule.
        let mut lines = Vec::new();
        for i in 0..5 {
            lines.push(make_line(
                "澎思科技依托自身强大的AI技术储备，深度结合各行业特性，满足各行业",
                269.3,
                800.0 - i as f32 * 20.0,
                9.0,
                false,
            ));
        }
        lines.push(make_line("智能人脸抓拍识别盒 智能全结构化分析盒", 81.8, 573.9, 20.0, false));
        for (i, text) in [
            "内嵌自研人脸识别算法，实现实时高效人脸抓拍识别，支持人证核验",
            "搭载超大算力AI智能运算平台，实现机非人全结构化智能分析小巧",
            "便携，可灵活适配多种应用场景。",
        ]
        .into_iter()
        .enumerate()
        {
            lines.push(make_line(text, 81.8, 541.3 - i as f32 * 24.0, 20.0, false));
        }
        let texts = block_texts(&into_blocks(lines));
        assert!(
            texts.iter().any(|text| text == "智能人脸抓拍识别盒 智能全结构化分析盒"),
            "product label merged: {texts:?}"
        );
    }

    #[test]
    fn short_form_rows_stay_apart() {
        // Two short, non-terminal rows of a form (645's 抽样单) are separate
        // fields even though neither carries sentence punctuation.
        let lines = vec![
            make_line("生产批号包装规格", 66.2, 600.0, 12.0, false),
            make_line("生产日期 年月日 有效期至 年月日", 66.2, 581.1, 12.0, false),
        ];
        let texts = block_texts(&into_blocks(lines));
        assert_eq!(texts.len(), 2, "form rows merged: {texts:?}");
    }

    #[test]
    fn spec_table_rows_stay_separate() {
        // z.ofd: left column is a ragged key column (short identifiers), right
        // column holds long descriptions on the same baselines, and one row
        // is strongly asymmetric (width ratio >2.5).
        let rows = [
            ("CodePosition xs:int", "TextCode中字符编码的起始位置，从0开始 必选"),
            ("CodeCount xs:int", "变换关系中字符的数量，该数值应大于或等于1，否则 可选"),
            ("GlyphCount xs:int", "变换关系中字型索引的个数，该数值应大于或等于1， 可选"),
            ("Glyphs ST_Array", "变换关系中字型索引列表 可选"),
        ];
        let mut lines = vec![make_line_col(
            "这一行是页面里最长的正文行，用来确定页面的行容量，长度明显超过四十个字符。",
            40.0,
            800.0,
            10.6,
            0,
            0,
        )];
        for (row, (key, value)) in rows.iter().enumerate() {
            let baseline = 700.0 - row as f32 * 19.0;
            lines.push(make_line_col(key, 74.2, baseline, 10.6, 0, 0));
            lines.push(make_line_col(value, 213.4, baseline, 10.6, 1, 0));
        }
        let caps = page_capacities(&lines);
        let marked = table_row_lines(&lines, &caps);
        for index in 1..lines.len() {
            assert!(marked.contains(&index), "row line {index} not marked: {marked:?}");
        }
        assert!(!marked.contains(&0), "prose line marked as a table row");
    }

    #[test]
    fn two_column_prose_is_not_a_table() {
        // intro-数科.ofd: both columns wrap at close to the page measure and
        // no row is strongly asymmetric, so the key/value evidence must not
        // mark the right column as table rows.
        let rows = [
            ("以澎思北京研究院和新加坡研究院为核", "澎思科技成熟的工业级团队具备丰富的"),
            ("心的研发团队拥有全自研、全栈的计算", "行业积累和落地服务经验，推出了全系"),
            ("机视觉、大数据和云计算等核心技术，", "列软件和硬件产品，推出了覆盖公共安"),
        ];
        let mut lines = vec![make_line_col(
            "以澎思北京研究院和新加坡研究院为核心的研发团队拥有全自研全栈技术",
            40.0,
            800.0,
            10.6,
            0,
            0,
        )];
        for (row, (left, right)) in rows.iter().enumerate() {
            let baseline = 700.0 - row as f32 * 19.0;
            lines.push(make_line_col(left, 205.3, baseline, 10.6, 0, 0));
            lines.push(make_line_col(right, 376.8, baseline, 10.6, 1, 0));
        }
        let caps = page_capacities(&lines);
        let marked = table_row_lines(&lines, &caps);
        assert!(marked.is_empty(), "two-column prose marked as a table: {marked:?}");
    }

    #[test]
    fn page_of_short_labels_keeps_each_field() {
        // areaholder_fields.ofd: the page contains only two 17 pt labels, so
        // the longest-line capacity is 2 and the short-line rule could never
        // fire; the absolute floor keeps 姓名 / 生日 apart.
        let lines = vec![
            make_line("生日", 102.2, 721.1, 17.0, false),
            make_line("姓名", 102.2, 749.5, 17.0, false),
        ];
        let texts = block_texts(&into_blocks(lines));
        assert_eq!(texts.len(), 2, "short labels merged: {texts:?}");
    }

    fn two_page_lines(p1: &[&str], p2: &[&str]) -> crate::layout::Layout {
        let page1 = page(body_lines(p1, 72.0, 120.0, 12.0, 0));
        let page2 = page(body_lines(p2, 72.0, 700.0, 12.0, 1));
        reconstruct(&[page1, page2])
    }

    #[test]
    fn default_policy_reproduces_legacy_cross_page_decisions() {
        // Brute-force the whole finite signal domain (3 indents, 3^3 options,
        // 2^10 booleans) and demand the weighted policy match the frozen
        // legacy chain exactly. This is what "default weights reproduce the
        // old decisions" is pinned to.
        let option = |n: u8| match n {
            0 => None,
            1 => Some(false),
            _ => Some(true),
        };
        let mut checked: u64 = 0;
        for indent in [IndentSignal::Flush, IndentSignal::Indented, IndentSignal::Unknown] {
            for bits in 0u32..(1 << 10) {
                for spacing in 0..3u8 {
                    for next_tl in 0..3u8 {
                        for tail in 0..3u8 {
                            let signals = CrossBreakSignals {
                                indent,
                                block_protected: bits & 1 != 0,
                                size_ok: bits & 2 != 0,
                                terminal: bits & 4 != 0,
                                semicolon: bits & 8 != 0,
                                colon: bits & 16 != 0,
                                prev_short: bits & 32 != 0,
                                continuation_evidence: bits & 64 != 0,
                                open_punct: bits & 128 != 0,
                                latin: bits & 256 != 0,
                                hyphen_break: bits & 512 != 0,
                                next_top_left: option(next_tl),
                                tail_at_bottom: option(tail),
                                spacing_break: option(spacing),
                            };
                            let expected = signals.legacy_continues();
                            let got = signals.decide(None, MarkerRole::None) == Decision::Continue;
                            assert_eq!(got, expected, "signals={signals:?}");
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert!(checked > 80_000, "only enumerated {checked}");
    }

    #[test]
    fn title_veto_is_gated_by_continuation_punctuation() {
        // Item 331 / audit H1: the 0.2.18 veto fired even when the previous
        // page had already declared that the sentence continues. This
        // enumerates the same finite signal domain as the equivalence test
        // above, adds the heading and marker states that test leaves at
        // `None`, and pins the exact old/new map:
        //   * with soft continuation punctuation the veto is inert, so the
        //     decision must equal the veto-free decision;
        //   * everywhere the veto can be reached it is the unconditional Break
        //     of 0.2.18.
        let option = |n: u8| match n {
            0 => None,
            1 => Some(false),
            _ => Some(true),
        };
        let veto_at = MergePolicy::default().title_veto_at;
        let veto = HeadingEvidence { score: veto_at, plain_title: true };
        let below = HeadingEvidence { score: veto_at - 1, plain_title: true };
        let mut checked: u64 = 0;
        let mut changed: u64 = 0;
        let mut released: u64 = 0;
        for indent in [IndentSignal::Flush, IndentSignal::Indented, IndentSignal::Unknown] {
            for bits in 0u32..(1 << 10) {
                for spacing in 0..3u8 {
                    for next_tl in 0..3u8 {
                        for tail in 0..3u8 {
                            let signals = CrossBreakSignals {
                                indent,
                                block_protected: bits & 1 != 0,
                                size_ok: bits & 2 != 0,
                                terminal: bits & 4 != 0,
                                semicolon: bits & 8 != 0,
                                colon: bits & 16 != 0,
                                prev_short: bits & 32 != 0,
                                continuation_evidence: bits & 64 != 0,
                                open_punct: bits & 128 != 0,
                                latin: bits & 256 != 0,
                                hyphen_break: bits & 512 != 0,
                                next_top_left: option(next_tl),
                                tail_at_bottom: option(tail),
                                spacing_break: option(spacing),
                            };
                            let soft = signals.open_punct || signals.semicolon || signals.colon;
                            for role in [MarkerRole::None, MarkerRole::Item, MarkerRole::Inline] {
                                let item = role == MarkerRole::Item;
                                // The reference mirror must agree with the
                                // frozen legacy chain when there is no veto and
                                // no marker.
                                if !item {
                                    assert_eq!(
                                        signals.continues_before_331(false, false),
                                        signals.legacy_continues(),
                                        "reference drifted: {signals:?}"
                                    );
                                }
                                let before = signals.continues_before_331(true, item);
                                let now = signals.decide(Some(veto), role);
                                let expected = if soft {
                                    signals.continues_before_331(false, item)
                                } else {
                                    before
                                };
                                assert_eq!(
                                    now == Decision::Continue,
                                    expected,
                                    "signals={signals:?} role={role:?} soft={soft}"
                                );
                                // Sub-threshold evidence is inert either way.
                                assert_eq!(
                                    signals.decide(Some(below), role) == Decision::Continue,
                                    signals.continues_before_331(false, item),
                                    "signals={signals:?} role={role:?}"
                                );
                                if expected != before {
                                    // The gate may only ever turn the old
                                    // Break into a merge, never the reverse.
                                    assert!(!before && expected, "gate broke a merge: {signals:?}");
                                    changed += 1;
                                    released += 1;
                                }
                                checked += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 240_000, "only enumerated {checked}");
        assert_eq!(changed, released, "the gate only ever releases a merge");
        assert!(released > 0, "no soft-tail continuation was released");
    }

    #[test]
    fn plain_title_at_page_top_not_merged() {
        let layout = two_page_lines(
            &["本项目的建设目标是提升治理能力水平并", "完善制度体系与运行机制的若干关键环节"],
            &["项目概况", "本项目围绕数字治理展开覆盖多个业务领域和关键环节"],
        );
        assert!(
            !boundary_merged(&layout, "完善制度体系与运行机制的若干关键环节", "项目概况"),
            "{}",
            layout.text()
        );
        // The title is a block of its own, neither trailing the previous page
        // nor glued to the body below it.
        let title_block = layout
            .blocks
            .iter()
            .find(|block| block.lines.iter().any(|line| line.text.contains("项目概况")))
            .expect("title block");
        assert_eq!(title_block.lines.len(), 1, "{}", layout.text());
    }

    #[test]
    fn soft_punctuation_tail_keeps_the_short_head_in_its_paragraph() {
        // Item 331 / audit H1: the previous page ends on continuation
        // punctuation, so the short line opening the next page continues the
        // sentence. The page-start title evidence would otherwise veto the
        // merge and cut one paragraph in two (0.2.17 merged it).
        for tail in ["记录：", "记录；", "记录，"] {
            let last = format!("服务范围包括下列事项且应当由乙方逐项完成并在验收时提交{tail}");
            let layout = two_page_lines(
                &["甲方应当按照合同约定提供保洁服务并保证服务人员按时到场完成全部约定工作", &last],
                &[
                    "三个方面",
                    "范围内的全部内容需要继续按照本条规定处理并做好相关记录与归档工作确保全过程可追溯",
                ],
            );
            let block = layout
                .blocks
                .iter()
                .find(|block| block.lines.iter().any(|line| line.text.contains("提交记录")))
                .unwrap_or_else(|| panic!("no block: {}", layout.text()));
            let texts: Vec<&str> = block.lines.iter().map(|line| line.text.as_str()).collect();
            assert!(
                texts.iter().any(|text| text.contains("三个方面")),
                "head split off for tail {tail}: {}",
                layout.text()
            );
            assert!(
                texts.iter().any(|text| text.contains("范围内的全部内容")),
                "body split off for tail {tail}: {}",
                layout.text()
            );
        }
    }

    #[test]
    fn body_continuation_still_merges() {
        let layout = two_page_lines(
            &["本项目的建设目标是提升治理能力水平并", "完善制度体系与运行机制的若干关键环节"],
            &[
                "范围内的全部内容需要继续按照本条规定处理",
                "并做好相关记录与归档工作确保全过程可追溯",
            ],
        );
        assert!(
            boundary_merged(
                &layout,
                "完善制度体系与运行机制的若干关键环节",
                "范围内的全部内容需要继续按照本条规定处理"
            ),
            "{}",
            layout.text()
        );
    }

    #[test]
    fn plain_title_uniform_ocr_font_not_merged() {
        // §8.2 #2: with a uniform OCR font size the size/bold/centred signals
        // are silent; the text shape alone (short + standalone + next body)
        // must still reach title_veto_at.
        let title = Line {
            text: "项目概况".into(),
            x0: 72.0,
            baseline: 700.0,
            indent: 0,
            font_size: 10.0,
            bold: false,
            centered: false,
            source: crate::layout::TextSource::Ocr,
            column: 0,
            pages: vec![1],
        };
        let next = Line {
            text: "本项目围绕数字治理展开覆盖多个业务领域和关键环节".into(),
            x0: 72.0,
            baseline: 688.0,
            indent: 0,
            font_size: 10.0,
            bold: false,
            centered: false,
            source: crate::layout::TextSource::Ocr,
            column: 0,
            pages: vec![1],
        };
        let evidence = heading_evidence_for(&title, Some(&next), 10.0, 24);
        assert!(evidence.vetoes(&MergePolicy::default()), "score={}", evidence.score);
    }

    #[test]
    fn merge_cross_page_false_keeps_page_boundaries() {
        let p1 = page(body_lines(
            &["本项目的建设目标是提升治理能力水平并", "完善制度体系与运行机制的若干关键环节"],
            72.0,
            120.0,
            12.0,
            0,
        ));
        let p2 = page(body_lines(
            &["项目概况", "本项目围绕数字治理展开覆盖多个业务领域和关键环节"],
            72.0,
            700.0,
            12.0,
            1,
        ));
        let disabled = crate::layout::LayoutOptions {
            merge_cross_page: false,
            ..crate::layout::LayoutOptions::default()
        };
        let merged = reconstruct_with(&[p1.clone(), p2.clone()], &disabled);
        // Every block stays within one page: no page boundary is crossed.
        for block in &merged.blocks {
            let pages: std::collections::BTreeSet<usize> =
                block.lines.iter().flat_map(|line| line.pages.iter().copied()).collect();
            assert_eq!(pages.len(), 1, "block crosses pages: {:?}", block.lines);
        }
        // Byte-exact golden: the disabled path never joins across the page
        // break (title and body stay in separate blocks).
        assert_eq!(
            merged.text(),
            "本项目的建设目标是提升治理能力水平并\n完善制度体系与运行机制的若干关键环节\n\n项目概况\n\n本项目围绕数字治理展开覆盖多个业务领域和关键环节\n"
        );
    }

    #[test]
    fn inline_circled_enumeration_does_not_split() {
        // §8.2 #3: `；①…；②…` folded to a new line stays one paragraph.
        let runs = body_lines(
            &[
                "本条规定：①申请人应当提交完整材料；②受理机关应当当场审查；",
                "③审查通过的予以登记并向社会公开。",
            ],
            72.0,
            700.0,
            12.0,
            0,
        );
        let layout = reconstruct(&[page(runs)]);
        assert_eq!(layout.blocks.len(), 1, "{}", layout.text());
        assert!(layout.text().contains("；\n③审查通过"), "{}", layout.text());
    }

    #[test]
    fn page_start_circled_list_item_still_splits() {
        // §8.2 #4: a real ① item at the top of page 2 keeps its own block.
        assert_eq!(
            marker_role(Some("完善制度体系与运行机制的若干关键环节"), "①申请人应当提交材料", Some("②受理机关应当当场审查"), 18, true),
            MarkerRole::Item
        );
        let layout = two_page_lines(
            &["本项目的建设目标是提升治理能力水平并", "完善制度体系与运行机制的若干关键环节。"],
            &["①申请人应当提交材料", "②受理机关应当当场审查并作出决定"],
        );
        assert!(
            !boundary_merged(&layout, "完善制度体系与运行机制的若干关键环节。", "①申请人应当提交材料"),
            "{}",
            layout.text()
        );
    }

    #[test]
    fn circled_mid_line_does_not_split() {
        assert_eq!(marker_kind("本条规定①申请人应当提交材料"), MarkerKind::None);
        assert_eq!(
            marker_role(Some("本条规定的具体内容；"), "本条规定①申请人应当提交材料", None, 28, false),
            MarkerRole::None
        );
        let runs = body_lines(
            &["本条规定①应当提交材料并接受审查", "相关材料由受理机关统一归档保存"],
            72.0,
            700.0,
            12.0,
            0,
        );
        let layout = reconstruct(&[page(runs)]);
        assert_eq!(layout.blocks.len(), 1, "{}", layout.text());
    }

    #[test]
    fn page_top_plain_title_heads_its_own_block() {
        // Verifier B1: an unnumbered title at the top of a page must not be
        // swallowed by the body line that follows it on the same page. The
        // body line is longer than 24 chars, so the old short-line rule could
        // not split them.
        let runs = vec![
            run("质量管理体系要求", 72.0, 720.0, 10.0, 0),
            run(
                "本标准为承担军队装备及配套产品论证、研制、生产、试验、维修和服务任务的组织规定了质量管理体系要求。",
                72.0,
                706.0,
                10.0,
                0,
            ),
        ];
        let layout = reconstruct(&[page(runs)]);
        let texts = block_texts(&layout.blocks);
        assert_eq!(texts.len(), 2, "title + body: {texts:?}");
        assert_eq!(texts[0], "质量管理体系要求");
    }

    #[test]
    fn page_top_long_opening_line_still_merges_with_its_body() {
        // The plain-title break is narrow: a page that opens mid-paragraph on a
        // long line keeps merging with the following body line.
        let runs = vec![
            run(
                "本标准为承担军队装备及配套产品论证、研制、生产、试验、维修和服务的组织规定了要求",
                72.0,
                720.0,
                10.0,
                0,
            ),
            run("并为其稳定运行提供了依据和评价准则，适用于本组织及其相关方", 72.0, 706.0, 10.0, 0),
        ];
        let layout = reconstruct(&[page(runs)]);
        assert_eq!(layout.blocks.len(), 1, "{}", layout.text());
    }

    #[test]
    fn modal_body_left_ties_resolve_deterministically() {
        // Verifier B2: equal modal buckets used to resolve in HashMap order, so
        // one binary produced different Markdown for one input. Six body lines
        // split evenly between two buckets, plus a low-x folio.
        let mut lines = Vec::new();
        for (index, x) in [193.0, 203.0, 193.0, 203.0, 193.0, 203.0].iter().enumerate() {
            lines.push(make_line("正文内容", *x, 700.0 - index as f32 * 12.0, 10.0, false));
        }
        lines.push(make_line("第 3 页", 50.0, 40.0, 8.0, false));
        let first = body_lefts(&lines);
        for _ in 0..100 {
            assert_eq!(body_lefts(&lines), first, "body_lefts must be deterministic");
        }
        assert_eq!(first[&(0usize, 0u8)], 193.0, "the tie follows the clause median");
    }

    #[test]
    fn modal_body_left_tie_follows_the_ocr_jitter_cluster() {
        // A scanned page spreads one bullet margin over four adjacent buckets
        // and puts the section heading far left. The smallest x0 is the
        // heading - choosing it turns every body line into an "indented"
        // continuation - so the clause median decides instead.
        let mut lines = Vec::new();
        for (index, x) in [259.0, 261.0, 263.0, 265.0, 182.0].iter().enumerate() {
            lines.push(make_line(
                "一识别从组织获得价值的直接顾客和间接顾客",
                *x,
                700.0 - index as f32 * 12.0,
                10.0,
                false,
            ));
        }
        let lefts = body_lefts(&lines);
        assert_eq!(lefts[&(0usize, 0u8)], 261.0);
    }

    #[test]
    fn modal_body_left_keeps_a_clear_majority() {
        // No tie: the median clause must not override the most frequent x.
        let mut lines = Vec::new();
        for (index, x) in [193.0, 203.0, 193.0, 193.0].iter().enumerate() {
            lines.push(make_line("正文内容", *x, 700.0 - index as f32 * 12.0, 10.0, false));
        }
        assert_eq!(body_lefts(&lines)[&(0usize, 0u8)], 193.0);
    }
}
