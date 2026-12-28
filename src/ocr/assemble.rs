//! Document-level assembly: furniture removal and paragraph flow.
//!
//! Recognition gives lines; this module turns a document's pages into
//! per-page Markdown. Two paths, chosen by the page shape:
//!
//! - **Prose** (no column gutter): `pdf-untangle`'s layout pipeline removes
//!   running heads, footers and folios and rejoins paragraphs cut by a page
//!   break. Its block model is what makes a Chinese sentence split across
//!   pages come back whole (measured on a 38-page standard and a scan).
//! - **Form** (a column gutter is present): columns must survive, so each page
//!   keeps [`crate::ocr::text_layout`]'s column-first rendering. Furniture is
//!   still taken from the same layout pass, matched back by page and text.
//!
//! Input normalization matters for both paths and is done here:
//! the layout pipeline treats a line's height as its font size, so OCR box
//! noise (ascenders, descenders) would break paragraphs — the median line
//! height is used instead. Dash variants are folded to `-` so the furniture key
//! matches across pages.

use std::collections::{BTreeMap, BTreeSet};

use crate::layout::{self, PageRuns, TextRun};

use crate::ocr::{OcrLine, text_layout};

/// One page of recognized lines, with the page's pixel size.
#[derive(Debug, Clone)]
pub struct PageLines {
    /// 1-based page number in the source document.
    pub number: u32,
    /// Page width in pixels.
    pub width: f32,
    /// Page height in pixels.
    pub height: f32,
    /// Recognized lines.
    pub lines: Vec<OcrLine>,
}

/// Layout input above this many total lines skips the whole-document
/// assembly (pdf-untangle's row pass is O(n²) over runs, and our gutter is
/// O(n²) per page). Real documents stay in the hundreds-to-thousands; an
/// adversarial input must degrade to per-page rendering, never wedge the
/// serve worker — there is no panic for catch_unwind to catch, just work.
const MAX_LAYOUT_RUNS: usize = 20_000;

/// Assembles pages into per-page Markdown, in the input order.
///
/// Empty pages come back as empty strings; furniture is removed and paragraphs
/// crossing a page break are attached to the page they start on, so per-page
/// output never duplicates a joined paragraph.
pub fn assemble(pages: &[PageLines]) -> Vec<(u32, String)> {
    assemble_with(pages, true)
}

/// Assembles one standalone page — a single image, or a raw `--serve` frame —
/// through the same normalization, furniture removal and paragraph flow as a
/// multi-page document.
///
/// This is the shared post-processing entry every OCR input uses; callers must
/// not render recognition lines with [`crate::ocr::text_layout`] directly.
pub fn assemble_page(
    lines: Vec<OcrLine>,
    width: f32,
    height: f32,
    strip_furniture: bool,
) -> String {
    assemble_page_with_options(lines, width, height, strip_furniture, true, true)
}

/// Like [`assemble_page`], with cross-page paragraph merging switchable.
pub fn assemble_page_with(
    lines: Vec<OcrLine>,
    width: f32,
    height: f32,
    strip_furniture: bool,
    merge_cross_page: bool,
) -> String {
    assemble_page_with_options(lines, width, height, strip_furniture, merge_cross_page, true)
}

/// [`assemble_page`] with explicit cross-page and page-number switches.
pub fn assemble_page_with_options(
    lines: Vec<OcrLine>,
    width: f32,
    height: f32,
    strip_furniture: bool,
    merge_cross_page: bool,
    strip_page_numbers: bool,
) -> String {
    let pages = [PageLines { number: 1, width, height, lines }];
    join_pages(assemble_with_options(&pages, strip_furniture, merge_cross_page, strip_page_numbers))
}

/// Like [`assemble`], with page-furniture stripping switchable. When
/// `strip_furniture` is false, repeated heads/footers stay inline; the CLI
/// exposes this as `--keep-furniture` for consumers that prefer duplicates
/// over any risk of dropped body lines.
pub fn assemble_with(pages: &[PageLines], strip_furniture: bool) -> Vec<(u32, String)> {
    assemble_with_options(pages, strip_furniture, true, true)
}

/// Like [`assemble_with`], with cross-page paragraph merging switchable.
pub fn assemble_with_merge(
    pages: &[PageLines],
    strip_furniture: bool,
    merge_cross_page: bool,
) -> Vec<(u32, String)> {
    assemble_with_options(pages, strip_furniture, merge_cross_page, true)
}

/// [`assemble_with`] with independent cross-page and page-number switches.
///
/// `strip_page_numbers = false` keeps page-number lines even when
/// `strip_furniture` is true; other running headers and footers still follow
/// `strip_furniture`.
pub fn assemble_with_options(
    pages: &[PageLines],
    strip_furniture: bool,
    merge_cross_page: bool,
    strip_page_numbers: bool,
) -> Vec<(u32, String)> {
    if pages.is_empty() {
        return Vec::new();
    }
    // 退化页尺寸钳到 ≥1：MediaBox 高度为 0 时 bbox()/band_of 的比例全错，
    // 会把每页正文都当"页脚家具"删掉。
    let pages: Vec<PageLines> = pages
        .iter()
        .map(|page| PageLines {
            number: page.number,
            width: page.width.max(1.0),
            height: page.height.max(1.0),
            lines: page.lines.clone(),
        })
        .collect();
    let pages: Vec<PageLines> = restore_page_directions(&pages, strip_furniture);
    let pages: Vec<PageLines> = drop_stray_vertical_glyphs(&pages);
    let watermarks = watermark_plan(&pages, strip_furniture);
    // 水印行不输出，但保留下来参与版面判定：它们跨过双栏表单的栏缝，
    // 删掉后再分类会把“行带表单”误判成“双栏按列”（item 88 F1）。
    let mut hidden: Vec<Vec<OcrLine>> = vec![Vec::new(); pages.len()];
    let mut normalized: Vec<Vec<OcrLine>> = pages
        .iter()
        .enumerate()
        .map(|(index, page)| {
            let mut kept: Vec<OcrLine> = Vec::new();
            for (slot, line) in page.lines.iter().enumerate() {
                if line.text.trim().is_empty() {
                    continue;
                }
                if line.source == crate::layout::TextSource::Ocr
                    && strip_page_numbers
                    && is_folio_in_margin(line, page.height)
                {
                    continue;
                }
                if watermarks.get(index).is_some_and(|page| page[slot]) {
                    hidden[index].push(line.clone());
                    continue;
                }
                kept.push(line.clone());
            }
            merge_runs(kept)
                .into_iter()
                .map(|line| OcrLine { text: normalize_for(line.source, &line.text), ..line })
                .collect()
        })
        .collect();

    let total_runs: usize = normalized.iter().map(|page| page.len()).sum();
    if total_runs > MAX_LAYOUT_RUNS {
        log::warn!(
            "document has {total_runs} text lines, over the {MAX_LAYOUT_RUNS}-line layout cap; \
             assembling per page without cross-page joins or furniture removal"
        );
        return pages
            .iter()
            .zip(&normalized)
            .zip(&hidden)
            .map(|((page, lines), hidden)| {
                (
                    page.number,
                    text_layout::to_markdown_ignoring(lines, hidden, page.width, page.height),
                )
            })
            .collect();
    }

    // 版式分类要看到被隐藏的水印行，否则删水印会改变“表单/双栏”判定。
    let shapes: Vec<Vec<OcrLine>> = normalized
        .iter()
        .zip(&hidden)
        .map(|(lines, hidden)| lines.iter().chain(hidden).cloned().collect())
        .collect();
    let gutters = pages
        .iter()
        .zip(&shapes)
        .filter(|(page, lines)| text_layout::column_split(lines, page.width, page.height).is_some())
        .count();
    let form_mode = gutters * 2 >= pages.len();

    // Prose pages get recognition table rows rebuilt before layout. The form
    // frontend lays cells out itself and must keep them separate, but the
    // prose frontend has no row band model: a recognition table would
    // otherwise emit one paragraph per cell.
    if !form_mode {
        for lines in &mut normalized {
            if table_like_page(lines) {
                *lines = merge_ocr_rows(std::mem::take(lines));
            }
        }
    }

    let median_height = median_line_height(&normalized);
    let runs: Vec<PageRuns> = pages
        .iter()
        .zip(&normalized)
        .enumerate()
        .map(|(index, (page, lines))| PageRuns {
            width: page.width,
            height: page.height,
            runs: lines
                .iter()
                .map(|line| TextRun {
                    text: line.text.clone(),
                    bbox: bbox(line, page.height),
                    font_size: line.size.unwrap_or(median_height),
                    bold: false,
                    italic: false,
                    font: None,
                    page: index,
                    source: line.source,
                    fill_color: line.fill_color,
                    alpha: line.alpha,
                })
                .collect(),
        })
        .collect();

    let layout = layout::reconstruct_with(
        &runs,
        &layout::LayoutOptions { strip_furniture, merge_cross_page, strip_page_numbers },
    );
    if !layout.furniture.is_empty() {
        log::info!(
            "furniture: stripped {} line(s) across {} page(s)",
            layout.furniture.len(),
            pages.len()
        );
    }

    if form_mode {
        assemble_form(&pages, &normalized, &hidden, &layout, strip_furniture, strip_page_numbers)
    } else {
        assemble_prose(&pages, &layout)
    }
}

/// Form path: keep each page's columns, drop the layout's furniture.
fn assemble_form(
    pages: &[PageLines],
    normalized: &[Vec<OcrLine>],
    hidden: &[Vec<OcrLine>],
    layout: &layout::Layout,
    strip_furniture: bool,
    strip_page_numbers: bool,
) -> Vec<(u32, String)> {
    let min_repeat = if pages.len() <= 3 { 2 } else { 3 };
    let mut seen: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    for page in pages {
        for line in &page.lines {
            let text = line.text.trim();
            if !text.is_empty() {
                seen.entry(crate::layout::furniture::mask(text)).or_default().insert(page.number);
            }
        }
    }
    let repeated: BTreeSet<String> = seen
        .into_iter()
        .filter(|(_, pages)| pages.len() >= min_repeat)
        .map(|(key, _)| key)
        .collect();
    let mut furniture: BTreeMap<usize, std::collections::HashSet<String>> = BTreeMap::new();
    for line in &layout.furniture {
        if let Some(page) = line.pages.first() {
            furniture.entry(*page).or_default().insert(line.text.trim().to_string());
        }
    }
    pages
        .iter()
        .zip(normalized)
        .zip(hidden)
        .enumerate()
        .map(|(index, ((page, lines), hidden))| {
            let kept: Vec<OcrLine> = match furniture.get(&index) {
                Some(drop) => {
                    lines.iter().filter(|line| !drop.contains(&line.text)).cloned().collect()
                }
                None => lines.clone(),
            };
            // The form frontend lays out the raw rows itself, so the layout's
            // furniture list is matched by exact text and misses a head that
            // OCR merged with a watermark fragment. Drop the edge band here
            // too, with exactly the same content guard as `furniture::strip`
            // so a title, caption or stamp keeps its place.
            let kept: Vec<OcrLine> = if strip_furniture {
                let mut heights: Vec<f32> = lines
                    .iter()
                    .map(|line| {
                        let (_, top, _, bottom) = bbox(line, page.height);
                        (bottom - top).max(0.0)
                    })
                    .filter(|height| *height > 0.0)
                    .collect();
                heights.sort_by(f32::total_cmp);
                let body_size = heights.get(heights.len() / 2).copied().unwrap_or(0.0);
                let isolated: Vec<bool> =
                    kept.iter().map(|line| isolated_ocr_line(line, &kept, page.height)).collect();
                kept.into_iter()
                    .zip(isolated)
                    .filter(|(line, isolated)| {
                        if !strip_page_numbers
                            && (looks_like_folio(&line.text)
                                || crate::layout::furniture::parse_page_number(&line.text)
                                    .is_some())
                        {
                            return true;
                        }
                        let (x0, top, x1, bottom) = bbox(line, page.height);
                        let height = page.height.max(1.0);
                        !crate::layout::furniture::in_edge_band_with_evidence(
                            top / height,
                            bottom / height,
                            &line.text,
                            (x1 - x0).max(0.0),
                            page.width,
                            (bottom - top).max(0.0),
                            body_size,
                            *isolated,
                            repeated.contains(&crate::layout::furniture::mask(line.text.trim())),
                        )
                    })
                    .map(|(line, _)| line)
                    .collect()
            } else {
                kept
            };
            (
                page.number,
                // 被删的水印仍参与版面判定：有它时该页是“行带表单”，
                // 没有它会退化成按列排版（item 88 F1）。
                text_layout::to_markdown_ignoring(&kept, hidden, page.width, page.height),
            )
        })
        .collect()
}

/// One rendered unit of a prose page: a paragraph or one table row.
///
/// `lost_stop` marks an OCR paragraph whose last line fills the measure but
/// ends on a Han character: the sentence stop was pushed off the line (the
/// fixture's `段落。` renders the `。` alone at the left edge of the next
/// line) and the recognizer dropped the lone glyph.
enum ProseUnit {
    Paragraph(String, bool),
    TableRow(Vec<String>),
}

/// Prose path: blocks from the layout pipeline, attached to their first page.
fn assemble_prose(pages: &[PageLines], layout: &layout::Layout) -> Vec<(u32, String)> {
    let mut by_page: BTreeMap<usize, Vec<ProseUnit>> = BTreeMap::new();
    for block in &layout.blocks {
        let Some(first) = block.lines.iter().flat_map(|line| line.pages.iter()).min().copied()
        else {
            continue;
        };
        let ocr = block.lines.iter().any(|line| line.source == crate::layout::TextSource::Ocr);
        let page_width = pages.get(first).map(|page| page.width).unwrap_or(0.0);
        let mut paragraph: Vec<&str> = Vec::new();
        let mut last_width = 0.0f32;
        for line in &block.lines {
            let text = line.text.trim();
            if text.is_empty() {
                continue;
            }
            if let Some(cells) = table_cells(text) {
                // A rebuilt grid row is its own unit; a paragraph that ended
                // just before it must not absorb the row.
                push_paragraph(
                    &mut by_page,
                    first,
                    &mut paragraph,
                    ocr,
                    lost_measure_stop(last_width, page_width),
                );
                last_width = 0.0;
                by_page.entry(first).or_default().push(ProseUnit::TableRow(cells));
            } else {
                paragraph.push(text);
                // CJK glyphs advance about one em; the layout keeps only the
                // line start, so this is the available measure estimate.
                last_width = text.chars().count() as f32 * line.font_size.max(1.0);
            }
        }
        push_paragraph(
            &mut by_page,
            first,
            &mut paragraph,
            ocr,
            lost_measure_stop(last_width, page_width),
        );
    }
    pages
        .iter()
        .enumerate()
        .map(|(index, page)| {
            let units = by_page.remove(&index).unwrap_or_default();
            (page.number, render_prose_units(&units))
        })
        .collect()
}

/// Whether a paragraph's last line fills the measure.
fn lost_measure_stop(last_width: f32, page_width: f32) -> bool {
    last_width > 0.0 && page_width > 0.0 && last_width >= page_width * 0.7
}

fn push_paragraph(
    by_page: &mut BTreeMap<usize, Vec<ProseUnit>>,
    first: usize,
    paragraph: &mut Vec<&str>,
    ocr: bool,
    full_width: bool,
) {
    if paragraph.is_empty() {
        return;
    }
    let mut text = join_lines(paragraph);
    paragraph.clear();
    if ocr {
        text = correct_ocr_bigrams(&text);
    }
    if !text.is_empty() {
        by_page.entry(first).or_default().push(ProseUnit::Paragraph(text, ocr && full_width));
    }
}

/// Renders a page's units: paragraphs separated by a blank line, consecutive
/// table rows as one GFM table.
fn render_prose_units(units: &[ProseUnit]) -> String {
    let mut out = String::new();
    let mut index = 0;
    while index < units.len() {
        match &units[index] {
            ProseUnit::Paragraph(text, lost_stop) => {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                let has_next = index + 1 < units.len();
                let repaired =
                    if *lost_stop && has_next && text.chars().next_back().is_some_and(is_han) {
                        Some(format!("{text}。"))
                    } else {
                        None
                    };
                out.push_str(repaired.as_deref().unwrap_or(text));
                index += 1;
            }
            ProseUnit::TableRow(_) => {
                let start = index;
                while index < units.len() && matches!(units[index], ProseUnit::TableRow(_)) {
                    index += 1;
                }
                let rows: Vec<Vec<String>> = units[start..index]
                    .iter()
                    .filter_map(|unit| match unit {
                        ProseUnit::TableRow(cells) => Some(cells.clone()),
                        ProseUnit::Paragraph(..) => None,
                    })
                    .collect();
                let table = render_gfm_table(&rows);
                if table.is_empty() {
                    continue;
                }
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(&table);
            }
        }
    }
    out
}

/// Splits a row line rebuilt by [`crate::ocr::table::recover_table_rows`] back
/// into its cells. `None` for ordinary paragraph lines.
fn table_cells(text: &str) -> Option<Vec<String>> {
    if !text.contains(crate::ocr::TABLE_CELL_SEP) {
        return None;
    }
    Some(
        text.split(crate::ocr::TABLE_CELL_SEP)
            .map(|cell| correct_ocr_bigrams(&restore_cjk_punct(cell.trim())))
            .collect(),
    )
}

/// A numeric column whose one odd cell is a digit read as a lookalike letter.
///
/// The left-rotated 300 dpi table read its first data row `1` as `L`; every
/// other cell in that column is a number, so the column context is the
/// evidence. Applied only when all but one non-empty cell are numeric and at
/// least two are, which leaves text columns (models, codes) untouched.
fn repair_numeric_column(rows: &mut [Vec<String>], column: usize) {
    let values: Vec<&str> = rows
        .iter()
        .skip(1)
        .filter_map(|row| row.get(column))
        .map(|cell| cell.trim())
        .filter(|cell| !cell.is_empty())
        .collect();
    let numeric = values
        .iter()
        .filter(|cell| cell.chars().all(|ch| ch.is_ascii_digit() || matches!(ch, '.' | ',')))
        .count();
    if numeric < 2 || numeric + 1 < values.len() {
        return;
    }
    for row in rows.iter_mut() {
        let Some(cell) = row.get_mut(column) else {
            continue;
        };
        let fixed = match cell.trim() {
            "I" | "l" | "L" | "|" | "]" => "1",
            "O" | "o" => "0",
            _ => continue,
        };
        *cell = fixed.to_string();
    }
}

/// GFM table from recognized rows. The first row is the header; rows are
/// padded to the widest one so a missed cell does not shift the columns.
fn render_gfm_table(rows: &[Vec<String>]) -> String {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    if rows.is_empty() {
        return String::new();
    }
    if columns < 2 {
        // A one-column "row" is not a table: keep its text as paragraphs
        // rather than dropping it.
        return rows.iter().map(|row| row.join("")).collect::<Vec<_>>().join("\n\n");
    }
    let mut repaired = rows.to_vec();
    for column in 0..columns {
        repair_numeric_column(&mut repaired, column);
    }
    let rows = &repaired;
    let mut out = String::new();
    for (row_index, row) in rows.iter().enumerate() {
        out.push('|');
        for column in 0..columns {
            let cell = row
                .get(column)
                .map(|cell| normalize_table_cell(cell, row, column))
                .unwrap_or_default();
            out.push(' ');
            out.push_str(&cell.replace('|', "\\|"));
            out.push_str(" |");
        }
        out.push('\n');
        if row_index == 0 {
            out.push('|');
            for _ in 0..columns {
                out.push_str("---|");
            }
            out.push('\n');
        }
    }
    out.trim_end().to_string()
}

/// Cell-level repair that only makes sense inside a table row.
///
/// A lone `一` in a numeric table is the em dash read as the Chinese numeral
/// ("5 | 合计 | 263 | 一 | 含税"): the neighbours are numbers or an empty cell,
/// which never happens to a real numeral in prose. The dash is not restored
/// outside the table because there the same glyph is usually genuine text.
fn normalize_table_cell(cell: &str, row: &[String], column: usize) -> String {
    let text = cell.trim();
    if text == "一" {
        let numeric_or_empty = |candidate: Option<&String>| {
            candidate.is_some_and(|value| {
                let value = value.trim();
                value.is_empty()
                    || value.chars().all(|ch| ch.is_ascii_digit() || matches!(ch, '.' | ','))
            })
        };
        let left = column.checked_sub(1).and_then(|index| row.get(index));
        let right = row.get(column + 1);
        if numeric_or_empty(left) || numeric_or_empty(right) {
            return "—".to_string();
        }
    }
    text.to_string()
}

/// Joins the lines of one paragraph: no space between CJK characters, one
/// space where Latin words were separated by a line break, and nothing after a
/// hyphen already at the break (the layout pipeline dehyphenates first).
/// 合并完成后跑一遍 `restore_cjk_punct`：括号和它的文字常分属两个 OCR
/// 行对象（“( ”行尾 + “一）…”行首），行内还原时配对信息不足。
fn join_lines(lines: &[&str]) -> String {
    let mut out = String::new();
    for line in lines {
        if out.is_empty() {
            out.push_str(line);
            continue;
        }
        let previous = out.chars().last().unwrap_or(' ');
        let next = line.chars().next().unwrap_or(' ');
        if !(is_cjk(previous) || is_cjk(next) || previous == '-') {
            out.push(' ');
        }
        out.push_str(line);
    }
    // Full-width punctuation restoration is a CJK typography pass, not only
    // an OCR repair: PDF text layers map full-width brackets to ASCII while
    // the printed page shows full-width. Both origins go through it.
    restore_cjk_punct(&out)
}

fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{3000}'..='\u{303F}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'
        | '\u{FF00}'..='\u{FFEF}' | '\u{20000}'..='\u{2FA1F}')
}

/// Bounding box in the layout crate's convention: points, origin bottom-left.
/// 页边带的页码行：正文区之外的纯数字/罗马数字/“第N页”等。
///
/// 运行头/页脚靠跨页重复检测，页码常常因为 OCR 变体（Ⅲ 与 ⅢI）匹配不上，
/// 这里按位置 + 形态兜一层；页码不会出现在正文带里。
///
/// 边带宽度按形态分：普通数字/罗马数字/“第N页”用 6%；带破折号的
/// “—1—”“一1一”“-3一”用 10%（与版面管线的 `BOTTOM_BAND` 一致）。
/// 扫描件底部留白大时这类页码会落到 8%–10%（item 88 F2 的 “一1一” 在
/// 8.8%），但纯数字格子（表格的“7”“6”列）也常常落在底边 6%–10%，放宽
/// 会误删正文/表格内容。
///
/// 版面管线在识别后另有 `furniture::line_in_folio_band`（底 12%、顶 7%）；
/// 那里已经校验过 folio 形态，所以 10%–12% 底带的页码由版面层删除，这里的
/// 预过滤保持更窄，避免误删同高度的表格数字。两处行为由 furniture 测试
/// `folio_10_to_12_percent_bottom_band_splits_across_pipelines` 钉住。
const FOLIO_MARGIN: f32 = 0.06;
const FOLIO_DASH_MARGIN: f32 = 0.10;

pub(crate) fn is_folio_in_margin(line: &OcrLine, page_height: f32) -> bool {
    let (_, y0, _, y1) = bbox(line, page_height);
    let height = page_height.max(1.0);
    let margin =
        height * if dashed_folio_variant(&line.text) { FOLIO_DASH_MARGIN } else { FOLIO_MARGIN };
    let in_band = y0 < margin || y1 > height - margin;
    in_band && looks_like_folio(&line.text)
}

/// True for “—1—”“一1一”“-3一”: dash-wrapped folios whose dashes OCR sees as
/// 一/ー or mixes with ASCII hyphens. Checked before the generic dash trim so a
/// clean “—1—” still widens the band.
fn dashed_folio_variant(text: &str) -> bool {
    let squeezed: String =
        text.chars().filter(|c| !c.is_whitespace() && *c != '\u{3000}').collect();
    dashed_folio(&squeezed)
}

/// 水平/垂直的容差：文字推进轴偏离 0°/90°（模 180°）在此范围内都算正文
/// 方向，其余一律是水印候选（owner 2026-12-21 规则）。5° 覆盖扫描/OCR 的
/// 轻微倾斜，又远小于典型 30° 水印。
const AXIS_TOLERANCE_DEGREES: f32 = 5.0;
/// 一页里斜行占到这么高的比例就按“整页拍歪/扫歪”处理，不删任何行；否则
/// 斜行就是水印。水印页的正文永远是水平/垂直的多数，所以阈值取高。
const SKEWED_SCAN_DIAGONAL_RATIO_PERCENT: usize = 70;
/// 水印被检测器拆出的残片：置信度极低、只有几个字。它们的 quad 可能被估成
/// 近水平（实测 45° 水印的末字残片只有 6°），所以只在本页已确认有水印时按
/// 这一条兜掉。
const WATERMARK_FRAGMENT_MAX_CONFIDENCE: f32 = 0.6;
const WATERMARK_FRAGMENT_MAX_CHARS: usize = 6;

/// One line's advance axis angle from horizontal, in `0..=90` degrees.
///
/// Uses the longer of the top and bottom quad edges so a reversed quad still
/// reports the same skew; vertical text reports 90, not 0.
pub(crate) fn skew_degrees(line: &OcrLine) -> f32 {
    let [p0, p1, _, p3] = line.quad;
    let top = (p1[0] - p0[0], p1[1] - p0[1]);
    let bottom = (p0[0] - p3[0], p0[1] - p3[1]);
    let (dx, dy) = if top.0.hypot(top.1) >= bottom.0.hypot(bottom.1) { top } else { bottom };
    let angle = dy.atan2(dx).to_degrees().rem_euclid(180.0);
    angle.min(180.0 - angle)
}

/// The line's direction as a signed screen-space angle in `0..360`
/// (0 = right, 90 = down), used to recover the reading direction of a page.
///
/// Text-layer quads are built from the PDF baseline, so their first edge is
/// the reading direction; choosing the longest edge there breaks on a
/// vertical line, whose thickness edge can be longer than the short baseline
/// edge of a 90°-rotated box (page 4 was voted 180° flipped instead of 90°
/// on the 75°/82° variants). Recognition boxes are axis-aligned, so their
/// reading direction is the long edge, as before.
fn signed_degrees(line: &OcrLine) -> f32 {
    let [p0, p1, _, p3] = line.quad;
    let top = (p1[0] - p0[0], p1[1] - p0[1]);
    let bottom = (p0[0] - p3[0], p0[1] - p3[1]);
    let (dx, dy) = if line.source == crate::layout::TextSource::TextLayer {
        // PDF text items are rotated into a baseline quad by the frontend, so
        // the first edge is authoritative even when the box is taller than it
        // is wide (page 4's 90°-rotated text).
        top
    } else if top.0.hypot(top.1) >= bottom.0.hypot(bottom.1) {
        // Recognition boxes are axis-aligned; a vertical line's reading
        // direction is its long edge.
        top
    } else {
        bottom
    };
    dy.atan2(dx).to_degrees().rem_euclid(360.0)
}

fn is_diagonal_skew(degrees: f32) -> bool {
    degrees > AXIS_TOLERANCE_DEGREES && degrees < 90.0 - AXIS_TOLERANCE_DEGREES
}

/// The quad's perpendicular text height (the short edge), which is the only
/// size measure recognition output has. A rotated line's axis-aligned bounding
/// box would be far taller than its font.
fn quad_thickness(quad: &[[f32; 2]; 4]) -> f32 {
    let left = (quad[0][0] - quad[3][0]).hypot(quad[0][1] - quad[3][1]);
    let right = (quad[1][0] - quad[2][0]).hypot(quad[1][1] - quad[2][1]);
    ((left + right) * 0.5).max(1.0)
}

/// Whole-page rotation needed to put the text back into reading orientation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageTurn {
    /// Rotate the page 90° counter-clockwise: reading direction is downward.
    Ccw,
    /// Rotate the page 90° clockwise: reading direction is upward.
    Cw,
    /// Rotate 180°: upright characters, reversed reading direction.
    Half,
}

/// Restores the reading orientation of every page from the text direction.
///
/// A page must be judged by where its *text* points, not by width/height: a
/// portrait page rotated into a landscape box is landscape but reads
/// vertically, whereas a genuine landscape page reads horizontally (owner
/// sample, page 4 vs page 5). Only axis-aligned lines vote — diagonal
/// watermark lines do not decide orientation — and a page needs a clear
/// majority (60%) before it is turned.
fn restore_page_directions(pages: &[PageLines], strip_furniture: bool) -> Vec<PageLines> {
    pages
        .iter()
        .map(|page| {
            let Some(turn) = page_turn(&page.lines) else {
                return page.clone();
            };
            let (width, height) = (page.width, page.height);
            let rotate = |point: [f32; 2]| -> [f32; 2] {
                let [x, y] = point;
                match turn {
                    PageTurn::Ccw => [y, width - x],
                    PageTurn::Cw => [height - y, x],
                    PageTurn::Half => [width - x, height - y],
                }
            };
            let lines: Vec<OcrLine> = page
                .lines
                .iter()
                .map(|line| OcrLine { quad: line.quad.map(rotate), ..line.clone() })
                .collect();
            let (width, height) = match turn {
                PageTurn::Ccw | PageTurn::Cw => (height, width),
                PageTurn::Half => (width, height),
            };
            if strip_furniture && page_is_all_edge_band(&lines, height) {
                log::info!(
                    "orientation: page {} turn {turn:?} would move every line into an edge band; \
                     keeping the original direction",
                    page.number
                );
                return page.clone();
            }
            log::info!("orientation: page {} restored ({} lines)", page.number, lines.len());
            PageLines { number: page.number, width, height, lines }
        })
        .collect()
}

/// True when every non-empty line falls in the header or footer strip.
///
/// A page-turn vote can be won by a table of short vertical cells while the
/// real body stays horizontal. Turning such a page puts the body against the
/// left edge, where furniture stripping then removes all of it. If the turn
/// would leave nothing outside the bands, the vote was wrong: keep the page
/// as recognized.
fn page_is_all_edge_band(lines: &[OcrLine], page_height: f32) -> bool {
    let height = page_height.max(1.0);
    let mut non_empty = 0usize;
    for line in lines {
        if line.text.trim().is_empty() {
            continue;
        }
        non_empty += 1;
        let (_, top, _, bottom) = bbox(line, height);
        // Purely geometric: would the turn leave every line inside a band?
        // Whether a banded line is content is decided later by
        // `furniture::strip`, which applies the same protection as the form
        // frontend. Keeping this check geometric stops a long banded line
        // from masking a turn that still empties the page.
        if !(top / height <= crate::layout::furniture::EDGE_BAND_TOP_PERCENT as f32 / 100.0
            || bottom / height
                >= 1.0 - crate::layout::furniture::EDGE_BAND_BOTTOM_PERCENT as f32 / 100.0)
        {
            return false;
        }
    }
    non_empty > 0
}

/// Drops single-character vertical glyphs on a horizontally-set page.
///
/// OCR of a diagonal watermark sometimes returns one stray upright glyph with
/// a 90° box ("言", "只") inside an otherwise horizontal page. The fragment is
/// clearly elongated; a near-square OCR box is not enough evidence. Text-layer
/// glyphs are never dropped: OFD emits every character as its own TextObject,
/// and a horizontal 第/一 commonly has a height edge a hair longer than its
/// width, which `skew_degrees` reads as 90°. Only applied when horizontal
/// lines dominate.
fn drop_stray_vertical_glyphs(pages: &[PageLines]) -> Vec<PageLines> {
    pages
        .iter()
        .map(|page| {
            let mut horizontal = 0usize;
            let mut vertical = 0usize;
            for line in &page.lines {
                if line.text.trim().is_empty() {
                    continue;
                }
                let skew = skew_degrees(line);
                if skew <= AXIS_TOLERANCE_DEGREES {
                    horizontal += 1;
                } else if skew >= 90.0 - AXIS_TOLERANCE_DEGREES {
                    vertical += 1;
                }
            }
            if horizontal < 3 || horizontal * 10 < (horizontal + vertical) * 7 {
                return page.clone();
            }
            let lines = page
                .lines
                .iter()
                .filter(|line| {
                    let chars = line.text.chars().filter(|c| !c.is_whitespace()).count();
                    let single_cjk = chars == 1
                        && line.text.chars().any(
                            |c| matches!(c, '\u{3400}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'),
                        );
                    !(single_cjk
                        && line.source == crate::layout::TextSource::Ocr
                        && skew_degrees(line) >= 90.0 - AXIS_TOLERANCE_DEGREES
                        && is_obviously_vertical(line))
                })
                .cloned()
                .collect();
            PageLines { number: page.number, width: page.width, height: page.height, lines }
        })
        .collect()
}

/// Long and short sides of a quad, in the same units as its coordinates.
fn quad_sides(line: &OcrLine) -> (f32, f32) {
    let side = |a: [f32; 2], b: [f32; 2]| (b[0] - a[0]).hypot(b[1] - a[1]);
    let sides = [
        side(line.quad[0], line.quad[1]),
        side(line.quad[1], line.quad[2]),
        side(line.quad[2], line.quad[3]),
        side(line.quad[3], line.quad[0]),
    ];
    let long = sides.iter().copied().fold(0.0f32, f32::max);
    let short = sides.iter().copied().fold(f32::INFINITY, f32::min);
    (long, short)
}

/// A vertical line must be more than a near-square glyph box whose slightly
/// longer side happens to be the height. Text-layer single glyphs (第, 一)
/// arrive as ~1:1 boxes; a rotated OCR fragment is clearly elongated.
fn is_obviously_vertical(line: &OcrLine) -> bool {
    let (long, short) = quad_sides(line);
    short > 0.0 && long > short * 1.2
}

/// Votes the page's reading direction from its axis-aligned lines.
pub(crate) fn page_turn(lines: &[OcrLine]) -> Option<PageTurn> {
    let mut horizontal = 0usize;
    let mut vertical = 0usize;
    let mut down = 0usize;
    let mut up = 0usize;
    let mut flipped = 0usize;
    let mut horizontal_advance = 0.0f32;
    let mut vertical_advance = 0.0f32;
    for line in lines {
        if line.text.trim().is_empty() || is_diagonal_skew(skew_degrees(line)) {
            continue;
        }
        let advance = line_advance(line);
        let degrees = signed_degrees(line);
        if degrees <= AXIS_TOLERANCE_DEGREES || degrees >= 360.0 - AXIS_TOLERANCE_DEGREES {
            horizontal += 1;
            horizontal_advance += advance;
        } else if (degrees - 180.0).abs() <= AXIS_TOLERANCE_DEGREES {
            horizontal += 1;
            flipped += 1;
            horizontal_advance += advance;
        } else if (degrees - 90.0).abs() <= AXIS_TOLERANCE_DEGREES {
            vertical += 1;
            down += 1;
            vertical_advance += advance;
        } else {
            vertical += 1;
            up += 1;
            vertical_advance += advance;
        }
    }
    let axis = horizontal + vertical;
    if axis < 3 {
        return None;
    }
    // Vote by the length of text each direction would carry, not by line
    // count: a table of short vertical cells can outnumber a page's body
    // lines while holding a small fraction of the page's text. `rotated_table`
    // has 15 vertical cells against 6 long horizontal body lines.
    if vertical_advance * 10.0 >= (horizontal_advance + vertical_advance) * 6.0 {
        // Quad order differs by source. Text-layer quads are built from the
        // PDF baseline, so a downward baseline needs a counter-clockwise
        // turn; recognition boxes put the reading direction on the long edge,
        // which inverts the up/down vote.
        let text_layer = lines
            .iter()
            .filter(|line| !line.text.trim().is_empty())
            .filter(|line| {
                !is_diagonal_skew(skew_degrees(line))
                    && (line.source == crate::layout::TextSource::TextLayer)
            })
            .count();
        let total = lines.iter().filter(|line| !line.text.trim().is_empty()).count();
        let quarter = if up >= down { PageTurn::Ccw } else { PageTurn::Cw };
        return Some(if text_layer * 2 >= total {
            match quarter {
                PageTurn::Ccw => PageTurn::Cw,
                PageTurn::Cw => PageTurn::Ccw,
                PageTurn::Half => PageTurn::Half,
            }
        } else {
            quarter
        });
    }
    if horizontal * 10 >= axis * 6 && flipped * 10 >= horizontal * 6 {
        return Some(PageTurn::Half);
    }
    None
}

/// Estimated length of the line along its reading axis: characters times the
/// font size (falling back to the quad's short side when recognition gives no
/// size). Used only to weigh orientation votes.
fn line_advance(line: &OcrLine) -> f32 {
    let chars =
        line.text.chars().filter(|c| !c.is_whitespace() && *c != '\u{3000}').count().max(1) as f32;
    let (_, short) = quad_sides(line);
    let size = line.size.unwrap_or(short).max(1.0);
    chars * size
}

/// Marks lines whose reading direction is neither horizontal nor vertical.
///
/// Owner rule (2026-12-21): direction alone decides. A line tilted off
/// 0°/90°/180°/270° (with a small tolerance) is page decoration — a diagonal
/// watermark — whatever its colour, size, confidence, font or repetition, and
/// whichever frontend produced it (text layer, OCR, OFD). Colour and size are
/// not available in [`OcrLine`] anyway, and requiring repetition is what let
/// per-page watermarks and single-page inputs through.
///
/// A page whose lines are *mostly* diagonal is a skewed scan, not a watermark:
/// deleting every line would lose the page, so such pages keep their content.
/// The threshold is deliberately high (70%) because watermarked pages always
/// still have a majority of axis-aligned body lines.
fn watermark_plan(pages: &[PageLines], enabled: bool) -> Vec<Vec<bool>> {
    let mut plan: Vec<Vec<bool>> = pages.iter().map(|page| vec![false; page.lines.len()]).collect();
    if !enabled {
        return plan;
    }
    let mut stripped = 0usize;
    for (index, page) in pages.iter().enumerate() {
        let lines = page.lines.iter().filter(|line| !line.text.trim().is_empty()).count();
        let diagonal = page
            .lines
            .iter()
            .filter(|line| !line.text.trim().is_empty() && is_diagonal_skew(skew_degrees(line)))
            .count();
        if diagonal == 0 || diagonal * 100 >= lines * SKEWED_SCAN_DIAGONAL_RATIO_PERCENT {
            continue;
        }
        let mut stripped_on_page = 0usize;
        // Colour/transparency evidence. A visible watermark is painted with a
        // non-black fill and/or reduced alpha; when the same text repeats on
        // two pages it is decoration even if a merged box flattened its angle
        // (near-horizontal 8° or a watermark glyph fused into a body line).
        let mut transparent_repeats: BTreeMap<String, usize> = BTreeMap::new();
        for page in pages {
            let mut seen: BTreeSet<String> = BTreeSet::new();
            for line in &page.lines {
                let Some(alpha) = line.alpha else { continue };
                if alpha >= 0.9 {
                    continue;
                }
                let Some([r, g, b]) = line.fill_color else { continue };
                let luminance = (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000;
                if !(96..235).contains(&luminance) {
                    continue;
                }
                let text: String =
                    normalize_line(&line.text).chars().filter(|c| !c.is_whitespace()).collect();
                if text.chars().count() >= 2 {
                    seen.insert(text);
                }
            }
            for text in seen {
                *transparent_repeats.entry(text).or_default() += 1;
            }
        }
        let mut watermark_quads: Vec<([[f32; 2]; 4], f32)> = Vec::new();
        // Characters that make up this page's confirmed diagonal watermark.
        // The detector sometimes returns a lone glyph of a rotated watermark
        // as an axis-aligned box and with high confidence ("祝", "司"); those
        // no longer look diagonal, so only a fragment whose characters all
        // come from the watermark and that sits on a removed watermark line
        // is cleaned up. A real table cell or folio is not made of watermark
        // characters, so it survives.
        let mut watermark_chars: BTreeMap<char, usize> = BTreeMap::new();
        for (slot, line) in page.lines.iter().enumerate() {
            if line.text.trim().is_empty() {
                continue;
            }
            let key: String =
                normalize_line(&line.text).chars().filter(|c| !c.is_whitespace()).collect();
            let transparent_repeat = transparent_repeats.get(&key).is_some_and(|count| *count >= 2)
                && line.alpha.is_some_and(|alpha| alpha < 0.9)
                && line.fill_color.is_some_and(|[r, g, b]| {
                    let luminance = (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000;
                    (96..235).contains(&luminance)
                });
            if !is_diagonal_skew(skew_degrees(line)) && !transparent_repeat {
                continue;
            }
            plan[index][slot] = true;
            stripped_on_page += 1;
            watermark_quads.push((line.quad, quad_thickness(&line.quad)));
            for c in line.text.chars().filter(|c| !c.is_whitespace()) {
                *watermark_chars.entry(c).or_default() += 1;
            }
        }
        // The watermark phrase repeats across its lines; body characters that
        // one detection box swallowed ("祝天版面还原") occur once and must not
        // become part of the corpus, or the recovered body cell is deleted as
        // a watermark fragment.
        watermark_chars.retain(|_, count| *count >= 2);
        // 同一水印被 det 拆出来的低置信度短残片：它的 quad 角度可能已经失真
        // （实测 45° 水印的末字只剩 6°），但位置仍贴着已确认的水印字形。
        // 这是对已删除水印的清理，不是新的水印判据。
        if !watermark_quads.is_empty() {
            for (slot, line) in page.lines.iter().enumerate() {
                if plan[index][slot] || line.source != crate::layout::TextSource::Ocr {
                    continue;
                }
                let chars =
                    line.text.chars().filter(|c| !c.is_whitespace() && *c != '\u{3000}').count();
                let faint = line.confidence < WATERMARK_FRAGMENT_MAX_CONFIDENCE
                    && chars <= WATERMARK_FRAGMENT_MAX_CHARS;
                let from_watermark = chars > 0
                    && chars <= WATERMARK_FRAGMENT_MAX_CHARS
                    && line
                        .text
                        .chars()
                        .filter(|c| !c.is_whitespace() && *c != '\u{3000}')
                        .all(|c| watermark_chars.contains_key(&c));
                // One or two glyphs, at least one from the watermark phrase:
                // the detector split "祝今" off the watermark and read it as a
                // near-horizontal box. Near a removed watermark line only.
                let mostly_watermark = (1..=2).contains(&chars)
                    && line.confidence < 0.98
                    && line
                        .text
                        .chars()
                        .filter(|c| !c.is_whitespace() && *c != '\u{3000}')
                        .any(|c| watermark_chars.contains_key(&c));
                if !faint && !from_watermark && !mostly_watermark {
                    continue;
                }
                let on_watermark = from_watermark || {
                    let center = quad_center(&line.quad);
                    let reach = if mostly_watermark { 5.0 } else { 1.5 };
                    watermark_quads.iter().any(|(quad, thickness)| {
                        distance_to_quad(center, quad) <= reach * thickness
                    })
                };
                if on_watermark {
                    plan[index][slot] = true;
                    stripped_on_page += 1;
                }
            }
        }
        stripped += stripped_on_page;
    }
    if stripped > 0 {
        log::info!("watermark: stripped {stripped} line(s)");
    }
    plan
}

fn lower_starts_http(t: &str) -> bool {
    let lower = t.to_ascii_lowercase();
    lower.starts_with("http") || lower.starts_with("www.")
}

/// 页码形态：纯数字、罗马数字（含 Unicode 罗马数字）、第N页/共N页、N/M、
/// “- N -”、“Page N”。宽容 OCR 变体（空格、短横、点）。
pub(crate) fn looks_like_folio(text: &str) -> bool {
    let t: String = text.chars().filter(|c| !c.is_whitespace() && *c != '\u{3000}').collect();
    let t = t.trim_matches(|c: char| {
        matches!(c, '-' | '—' | '–' | '－' | '·' | '.' | '*' | '_' | '|' | '…')
    });
    if t.is_empty() {
        return false;
    }
    if dashed_folio(t) {
        return true;
    }
    if t.chars().all(|c| c.is_ascii_digit()) && t.chars().count() <= 4 {
        return true;
    }
    if t.chars().all(|c| {
        matches!(c, 'I' | 'V' | 'X' | 'L' | 'C' | 'i' | 'v' | 'x' | 'l' | 'c')
            || matches!(c as u32, 0x2160..=0x217F)
    }) {
        return true;
    }
    // “第3页”“第3页共20页”“第3页/共20页”。必须紧凑：正文行也会以
    // “第1页第22行图像里的正文内容…”开头（native_text_scan.pdf 的页脚带
    // 样本），只要求含“页”和数字会把整行正文当页码删掉。
    if let Some(rest) = t.strip_prefix('第')
        && let Some((number, tail)) = rest.split_once('页')
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
        && page_count_tail(tail)
    {
        return true;
    }
    if let Some(mid) = t.strip_prefix('共').and_then(|rest| rest.strip_suffix('页'))
        && !mid.is_empty()
        && mid.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    if let Some((a, b)) = t.split_once('/')
        && a.chars().all(|c| c.is_ascii_digit())
        && b.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    // 打印页眉/页脚：URL 或日期时间（浏览器与很多 PDF 打印器都会生成）
    if t.contains("://") || t.starts_with("file:") || lower_starts_http(t) {
        return true;
    }
    let digits = t.chars().filter(|c| c.is_ascii_digit()).count();
    if digits >= 2
        && t.chars().count() <= 28
        && (t.contains('/') || t.contains('-'))
        && (t.contains(':') || t.contains('/'))
    {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    for pre in ["page", "p."] {
        if let Some(rest) = lower.strip_prefix(pre)
            && rest.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    // Parenthesised, `Page 12 of 30`, full-width-digit and one-glyph-noise
    // variants ("筑10页共40页") are all page-number-shaped too. Position still
    // decides where this is allowed.
    if crate::layout::furniture::parse_page_number(&t)
        .is_some_and(|label| label.marker || label.noisy_marker || label.total.is_some())
    {
        return true;
    }
    false
}

/// 页码后面允许出现的尾巴：空，“共20页”，“/20页”，“(20页)”等。去掉
/// 分隔符、数字与“共”之后必须只剩一个“页”，否则就是正文（“第1页第22行
/// 图像里的正文内容…”）。
fn page_count_tail(tail: &str) -> bool {
    fn separator(c: char) -> bool {
        c.is_whitespace()
            || matches!(
                c,
                '/' | '·' | '-' | '—' | '–' | ',' | '，' | '。' | '.' | '(' | ')' | '（' | '）'
            )
    }
    let trimmed = tail.trim_matches(separator);
    if trimmed.is_empty() {
        return true;
    }
    // OCR scatters separators into the count ("共.40页", "共 40 页", "共/40页"),
    // so separators are allowed anywhere between "共" and the trailing "页".
    let rest = trimmed.trim_start_matches(|c: char| {
        c.is_whitespace() || c == '共' || c.is_ascii_digit() || separator(c)
    });
    rest == "页"
}

/// 破折号页码的 OCR 变体：“—1—”“-3-”“一1一”“-3一”。
///
/// 横线常被识别成汉字“一”或片假名长音“ー”，两种混用（“-3一”）也有。要求
/// 去掉两端横线后还剩 1–4 位数字，且真的去掉过横线——这样正文里的
/// “一共20页”“第一章”“一、总则”不会因为以“一”开头被当成页码。
fn dashed_folio(text: &str) -> bool {
    const DASHES: [char; 8] = ['-', '—', '–', '－', 'ー', '一', '~', '～'];
    let core = text.trim_matches(|c: char| DASHES.contains(&c));
    if core.len() == text.len() || core.is_empty() {
        return false;
    }
    let core: String = core.chars().filter(|c| !c.is_whitespace()).collect();
    !core.is_empty() && core.chars().count() <= 4 && core.chars().all(|c| c.is_ascii_digit())
}

/// 文本归一化：折叠空白、去掉 CJK 字符间/中文标点旁的空格、修 "4. 1"。/// 文本归一化：折叠空白、去掉 CJK 字符间/中文标点旁的空格、修 "4. 1"。
///
/// OCR 常在字距较宽处插入空格（"存 根"、"4. 1"、"附录 A （资料性附录）"）。
/// 规则只动中文一侧，保留拉丁/数字之间的空格（"GJB 5000"、"2024 NO 75"）。
fn normalize_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = false;
    for ch in text.chars() {
        let ch = match ch {
            '\u{3000}' | '\u{00A0}' | '\t' => ' ',
            other => other,
        };
        if ch == ' ' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
            }
            prev_space = true;
        } else {
            prev_space = false;
            out.push(ch);
        }
    }
    let trimmed = out.trim().to_string();
    let chars: Vec<char> = trimmed.chars().collect();
    let mut result = String::with_capacity(trimmed.len());
    let mut i = 0;
    while i < chars.len() {
        // 数字 . 空格 数字 → 数字.数字（"4. 1"）
        if chars[i] == ' '
            && i >= 2
            && chars[i - 1] == '.'
            && chars[i - 2].is_ascii_digit()
            && chars.get(i + 1).is_some_and(|c| c.is_ascii_digit())
        {
            i += 1;
            continue;
        }
        // 两侧都属 CJK（含全角标点）时去掉中间的空格
        if chars[i] == ' ' {
            let left = i.checked_sub(1).and_then(|j| chars.get(j)).copied();
            let right = chars.get(i + 1).copied();
            if let (Some(l), Some(r)) = (left, right) {
                if is_cjk_char(l) && is_cjk_char(r) {
                    i += 1;
                    continue;
                }
                // 中文标点另一侧是拉丁/数字时也去掉空格（"编号：（2024"）
                if is_cjk_punct(l) || is_cjk_punct(r) {
                    i += 1;
                    continue;
                }
                // 汉字与数字之间的空格：中文文档的识别器常在"原则上为 5年"
                // 这类边界插空格，文字层没有；中文语境下数字紧贴汉字。
                if (is_cjk_char(l) && r.is_ascii_digit()) || (l.is_ascii_digit() && is_cjk_char(r))
                {
                    i += 1;
                    continue;
                }
            }
        }
        result.push(chars[i]);
        i += 1;
    }
    // OCR 常把中文全角标点识成半角；还原规则见 `restore_cjk_punct`。
    let fixed = restore_cjk_punct(&result);
    fixed.trim().to_string()
}

/// 把 OCR 识成半角的中文标点还原成全角。两个触发条件：
/// - 紧邻字符是中文；
/// - “( 一）”式列表项：半角左括号后跟一个空格再接中文，且文本里
///   存在配对的全角右括号——左括号还原成全角并去掉那个空格。
///
/// 抽成独立函数供行拼接（`render_band`/`join_lines`）合并多行后
/// 再次调用：括号和它的文字常分属两个 OCR 行对象。
pub(crate) fn restore_cjk_punct(text: &str) -> String {
    let mut fixed = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let has_full_close = chars.contains(&'）') || chars.contains(&')');
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        let replacement = match ch {
            ';' => Some('；'),
            ':' => Some('：'),
            ',' => Some('，'),
            '!' => Some('！'),
            '?' => Some('？'),
            '(' => Some('（'),
            ')' => Some('）'),
            _ => None,
        };
        // A wide OCR gap can sit between the ASCII punctuation and the Han
        // text ("图片型PDF: 逐页"); look through it so the colon still counts
        // as adjacent to Chinese. The space itself is dropped below.
        let cjk_neighbor = i.checked_sub(1).is_some_and(|j| is_cjk_char(chars[j]))
            || chars.get(i + 1).is_some_and(|c| is_cjk_char(*c))
            || (chars.get(i + 1) == Some(&' ')
                && chars.get(i + 2).is_some_and(|c| is_cjk_char(*c)));
        if ch == '（' && chars.get(i + 1) == Some(&' ') {
            // 全角左括号后的空格同样是识别噪声（“（二） 办理”）。
            fixed.push('（');
            i += 1;
        } else if ch == '0' && looks_like_sentence_stop(&chars, i) {
            // 句末的 。 被识别成 0（“旋转还原0旋转页”）。数字、编号和单位
            // 里的 0 不在此列，见 `looks_like_sentence_stop`。
            fixed.push('。');
        } else if let (Some(full), true) = (replacement, cjk_neighbor) {
            fixed.push(full);
        } else if ch == '(' && has_full_close {
            fixed.push('（');
            if chars.get(i + 1) == Some(&' ') {
                i += 1;
                // “（四 ）”式：数字与右括号之间的空格一并去掉。
                if matches!(chars.get(i + 1), Some(&'）') | Some(&')'))
                    && chars.get(i).is_some_and(|c| c.is_ascii_digit() || is_cjk_char(*c))
                {
                    i += 1;
                }
            }
        } else if ch == '（' && chars.get(i + 1) == Some(&' ') {
            // 全角左括号后的空格同样是识别噪声（“（二） 办理”）。
            fixed.push('（');
            i += 1;
        } else {
            fixed.push(ch);
        }
        i += 1;
    }
    // 括号内外的贴身空格都是识别噪声：
    // “（二） 办理” → “（二）办理”；“（四 ）” → “（四）”；
    // “1. 兽药”列表编号后的空格在中文语境同样紧凑化（文字层无空格）。
    let mut out = String::with_capacity(fixed.len());
    let seq: Vec<char> = fixed.chars().collect();
    for (i, ch) in seq.iter().copied().enumerate() {
        if ch == ' ' && i > 0 {
            let left = seq[i - 1];
            let right = seq.get(i + 1).copied();
            // 右括号（全/半角）之后、下一个汉字之前
            if matches!(left, '）' | ')') && right.is_some_and(is_cjk_char) {
                continue;
            }
            // 汉字与右括号之间（“（四 ）”）
            if is_cjk_char(left) && matches!(right, Some('）') | Some(')')) {
                continue;
            }
            // 中文标点两侧不留空格：识别器常把标点后的字距当成空格
            // （“图片型PDF： 逐页”），文字层没有这个空格。
            if is_cjk_punct(left) && right.is_some_and(is_cjk_char) {
                continue;
            }
            if is_cjk_char(left) && right.is_some_and(is_cjk_punct) {
                continue;
            }
            // 列表编号 “1. 兽药”：数字点之后、汉字之前的空格
            if left == '.'
                && i >= 2
                && seq[i - 2].is_ascii_digit()
                && right.is_some_and(is_cjk_char)
            {
                continue;
            }
        }
        out.push(ch);
    }
    restore_latin_circles(&out)
}

/// A Latin acronym's `O` read as a circle glyph.
///
/// The recognizer writes `OCR` as `〇CR`/`○CR` at some resolutions. The ring
/// is a numeral only in Chinese numbers (`二〇二六`), where it is followed by
/// another Han character, so a circle at the start of an uppercase Latin token
/// is the letter `O`.
fn restore_latin_circles(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (index, ch) in chars.iter().copied().enumerate() {
        let is_circle = matches!(ch, '〇' | '○' | '◯');
        let previous_is_letter = index
            .checked_sub(1)
            .and_then(|slot| chars.get(slot))
            .is_some_and(|c| c.is_ascii_alphabetic());
        let next_is_upper = chars.get(index + 1).is_some_and(|c| c.is_ascii_uppercase());
        if is_circle && !previous_is_letter && next_is_upper {
            out.push('O');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Common modern-Chinese two-character words used only to repair a bigram the
/// recognizer produced with a visually confusable character.
///
/// Source: hand-curated standard vocabulary (2026-12-21), limited to words
/// built from [`CONFUSABLE_CHARS`]. A correction is applied only when the
/// recognized bigram is *not* in this list and exactly one one-character
/// substitution yields a listed word, so valid text is left alone. This is
/// deliberately not a general language model: no counts, no generated text.
///
/// Only the two confusions seen in the 2026-12-21 batch are listed
/// (`全/至` and `含/合`). A wider map (`人/入`, `日/目`, ...) changed real
/// `入口` to `人口` in regression, so those pairs are not guessed.
const COMMON_BIGRAMS: &[&str] = &[
    "全部", "安全", "完全", "全国", "全面", "全体", "全球", "全新", "全年", "全天", "全程", "全身",
    "全力", "全校", "全权", "全家", "全文", "全书", "全场", "全线", "全员", "全速", "全厂", "全村",
    "全称", "全数", "全貌", "全景", "全员", "含义", "含有", "含量", "含税", "含蓄", "含糊", "含金",
    "含泪", "含笑", "合作", "合同", "合并", "合计", "合理", "合适", "合格", "合成", "合伙", "合唱",
    "合算", "合资", "合法", "合力", "合办", "合照", "合身", "合意", "合流", "合称", "至少", "甚至",
    "至于", "至今", "直至", "冬至", "夏至", "至极", "至多", "至高",
];

/// Character pairs the OCR models confuse, in either direction.
const CONFUSABLE_CHARS: &[(char, char)] = &[('至', '全'), ('合', '含')];

/// Repairs one confusable character inside a two-character word.
///
/// The recognized pair must be absent from the lexicon and the substituted
/// pair present, so `至少`, `全部` and other valid words stay untouched. The
/// 2026-12-21 heiti sample read `全部` as `至部` with confidence 0.96, so a
/// confidence gate cannot catch it; the vocabulary can.
fn correct_ocr_bigrams(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        if index + 1 < chars.len() && is_han(chars[index]) && is_han(chars[index + 1]) {
            let pair: String = [chars[index], chars[index + 1]].iter().collect();
            if !COMMON_BIGRAMS.contains(&pair.as_str())
                && let Some(fixed) = fix_confusable_pair(chars[index], chars[index + 1])
            {
                out.push_str(&fixed);
                index += 2;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn fix_confusable_pair(first: char, second: char) -> Option<String> {
    let mut found: Option<String> = None;
    for &(a, b) in CONFUSABLE_CHARS {
        for (from, to) in [(a, b), (b, a)] {
            let candidate = if first == from {
                [to, second].iter().collect::<String>()
            } else if second == from {
                [first, to].iter().collect::<String>()
            } else {
                continue;
            };
            if COMMON_BIGRAMS.contains(&candidate.as_str()) {
                if found.is_some() {
                    // Two plausible repairs: leave the text alone.
                    return None;
                }
                found = Some(candidate);
            }
        }
    }
    found
}

fn is_cjk_char(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0x3000..=0x303F)
        || matches!(c, '：' | '；' | '，' | '。' | '！' | '？')
}

/// True for a Han ideograph (not CJK punctuation).
fn is_han(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF)
}

/// Sentence-final `。` misread as ASCII `0`.
///
/// The recognizer drops a small ring to `0` ("先决定是否旋转还原0旋转页") when
/// the two neighbours are Han text. A real zero in Chinese prose sits next to
/// digits or a numbering/unit word instead — `第0章`, `共0页`, `A-04`, `1.0`,
/// `0.50` — so those contexts keep the zero. Dates are the other trap:
/// `2023年7月12日` and `耕地0公顷` are numbers, not sentence ends.
fn looks_like_sentence_stop(chars: &[char], index: usize) -> bool {
    /// Measure words, units and numbering words a numeric `0` can precede.
    const NUMBER_FOLLOWERS: &[char] = &[
        '页', '章', '条', '节', '款', '项', '个', '位', '名', '人', '次', '年', '月', '日', '号',
        '点', '分', '秒', '元', '角', '米', '克', '吨', '度', '倍', '岁', '层', '楼', '期', '级',
        '公', '亩', '斤', '升', '户', '台', '套', '张', '只', '头', '辆', '艘', '件', '所', '间',
        '门', '支', '把', '份', '批', '种', '类', '笔', '宗', '万', '千', '百', '十', '余', '平',
        '立',
    ];
    /// Verbs a numeric `0` can precede in prose ("从 0 开始", "0 到 1").
    const NUMBER_VERBS: &[char] = &[
        '开', '始', '起', '到', '至', '为', '变', '增', '减', '上', '下', '左', '右', '前', '后',
        '多', '少',
    ];
    // A table/date row is all numbers: its zero is never a sentence stop.
    if looks_like_numeric_line(chars) {
        return false;
    }
    // A line that ends inside an unclosed bracket is a wrapped fragment
    // ("…（耕地0" + next line "公顷…"), not a sentence end. OCR often splits
    // a measurement line exactly at the zero, so this must not become `。`.
    if has_unclosed_bracket(chars) {
        return false;
    }
    let Some(previous) = index.checked_sub(1).and_then(|slot| chars.get(slot)).copied() else {
        return false;
    };
    // A zero after a digit or `-`/`/`/`.` is already excluded by `is_han`.
    // `年/月/日` are Han but still date context: "…12日0" is not a stop.
    if !is_han(previous) || matches!(previous, '第' | '共' | '年' | '月' | '日') {
        return false;
    }
    match chars.get(index + 1).copied() {
        None => true,
        Some(next) => {
            is_han(next) && !NUMBER_FOLLOWERS.contains(&next) && !NUMBER_VERBS.contains(&next)
        }
    }
}

/// True when the text opens a bracket it never closes.
fn has_unclosed_bracket(chars: &[char]) -> bool {
    let mut depth = 0usize;
    for c in chars {
        match c {
            '（' | '(' | '【' | '[' => depth += 1,
            '）' | ')' | '】' | ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    depth > 0
}

/// True when the line is mostly digits and date/table separators, e.g.
/// `2023年7月12日`, `0.50`, `1,234.00`.
fn looks_like_numeric_line(chars: &[char]) -> bool {
    let mut significant = 0usize;
    let mut numeric = 0usize;
    for &c in chars {
        if c.is_whitespace() || c == '\u{3000}' {
            continue;
        }
        significant += 1;
        if c.is_ascii_digit()
            || matches!(
                c,
                '年' | '月'
                    | '日'
                    | '-'
                    | '—'
                    | '–'
                    | '/'
                    | '.'
                    | ':'
                    | '：'
                    | ','
                    | '，'
                    | '%'
                    | '％'
            )
        {
            numeric += 1;
        }
    }
    significant > 0 && numeric * 10 >= significant * 7
}

fn is_cjk_punct(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '、'
            | '；'
            | '：'
            | '！'
            | '？'
            | '（'
            | '）'
            | '【'
            | '】'
            | '《'
            | '》'
            | '「'
            | '」'
            | '『'
            | '』'
            | '“'
            | '”'
            | '‘'
            | '’'
    )
}

fn bbox(line: &OcrLine, page_height: f32) -> (f32, f32, f32, f32) {
    let mut x0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y0 = f32::INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    for point in line.quad {
        x0 = x0.min(point[0]);
        x1 = x1.max(point[0]);
        y0 = y0.min(point[1]);
        y1 = y1.max(point[1]);
    }
    // OCR coordinates are top-left origin, growing down; flip to bottom-left.
    (x0, page_height - y1, x1, page_height - y0)
}

/// True when a line has no other line within 6.5% of the page height: a running
/// head/footer floats away from the body block, while a title or caption sits
/// next to the content it belongs to.
fn isolated_ocr_line(line: &OcrLine, lines: &[OcrLine], page_height: f32) -> bool {
    if page_height <= 0.0 {
        return false;
    }
    let (_, top, _, bottom) = bbox(line, page_height);
    let middle = (top + bottom) / 2.0;
    let mut nearest = f32::INFINITY;
    for other in lines {
        if std::ptr::eq(other, line) {
            continue;
        }
        let (_, other_top, _, other_bottom) = bbox(other, page_height);
        nearest = nearest.min(((other_top + other_bottom) / 2.0 - middle).abs());
    }
    nearest.is_finite() && nearest > page_height * 0.065
}

fn median_line_height(pages: &[Vec<OcrLine>]) -> f32 {
    let mut heights: Vec<f32> = pages
        .iter()
        .flat_map(|lines| lines.iter())
        .map(|line| {
            let ys: Vec<f32> = line.quad.iter().map(|point| point[1]).collect();
            let top = ys.iter().cloned().fold(f32::INFINITY, f32::min);
            let bottom = ys.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
            (bottom - top).max(1.0)
        })
        .collect();
    if heights.is_empty() {
        return 1.0;
    }
    heights.sort_by(f32::total_cmp);
    heights[heights.len() / 2].max(1.0)
}

fn normalize_dashes(text: &str) -> String {
    // A doubled em dash or horizontal bar is Chinese punctuation ("——") and
    // is kept, normalized to the standard pair; a single en dash or
    // horizontal bar stands in for a hyphen in some CJK font encodings.
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if matches!(c, '\u{2014}' | '\u{2015}') {
            let mut run = 1;
            while chars.peek().is_some_and(|n| matches!(n, '\u{2014}' | '\u{2015}')) {
                chars.next();
                run += 1;
            }
            if run >= 2 {
                out.push_str("——");
            } else if c == '\u{2015}' {
                out.push('-');
            } else {
                out.push(c);
            }
        } else if c == '\u{2013}' {
            out.push('-');
        } else {
            out.push(c);
        }
    }
    out
}

/// Joins per-page Markdown into one document: pages in order, separated by a
/// blank line, one trailing newline.
pub(crate) fn join_pages(pages: Vec<(u32, String)>) -> String {
    let mut out = String::new();
    for (_, markdown) in pages {
        let trimmed = markdown.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(trimmed);
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

/// Full text normalization used by both assembly paths.
pub(crate) fn normalize_line(text: &str) -> String {
    normalize_dashes(&normalize_spaces(text))
}

/// Per-line preparation before layout. A text layer keeps its authored
/// spacing (OFD records explicit spaces) and only runs of whitespace are
/// collapsed; recognition output takes the full repair, because its spaces
/// are positional noise. PDF text layers arrive pre-normalized by their
/// frontend, which sees pdf-inspector's inferred inter-item spaces.
pub(crate) fn normalize_for(source: crate::layout::TextSource, text: &str) -> String {
    match source {
        crate::layout::TextSource::Ocr => normalize_line(text),
        crate::layout::TextSource::TextLayer => crate::shared::text::collapse_ws(text),
    }
}

/// Gap, as a multiple of the line height, that separates visual lines on one
/// baseline. Word and letter spacing stays below it; table cells, two-column
/// gutters and form fields sit farther apart.
const RUN_GAP_FACTOR: f32 = 1.5;

/// Baseline tolerance for grouping runs into one visual line.
const BASELINE_TOL_FACTOR: f32 = 0.45;

/// Height/width ratio above which a run is treated as vertical text.
const VERTICAL_RATIO: f32 = 2.5;

/// Width of a run below which gaps are not word spaces.
const WORD_GAP_FACTOR: f32 = 0.25;

/// CJK word spacing is rare, but clause headings ("第一章 总则"), form labels
/// and letter-spaced single-character labels ("一 二 三 四") use a wide
/// positional gap. Gaps narrower than this stay glued, so justified CJK text
/// and digit runs ("第883号") do not grow spaces.
const CJK_GAP_FACTOR: f32 = 0.5;

fn quad_rect(quad: &[[f32; 2]; 4]) -> (f32, f32, f32, f32) {
    let mut x0 = f32::INFINITY;
    let mut y0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    for [x, y] in quad {
        x0 = x0.min(*x);
        y0 = y0.min(*y);
        x1 = x1.max(*x);
        y1 = y1.max(*y);
    }
    (x0, y0, x1, y1)
}

fn quad_center(quad: &[[f32; 2]; 4]) -> [f32; 2] {
    let (mut x, mut y) = (0.0, 0.0);
    for [qx, qy] in quad {
        x += qx;
        y += qy;
    }
    [x / 4.0, y / 4.0]
}

/// Distance from `point` to a convex quad, 0 when inside.
///
/// A rotated watermark's axis-aligned bounding box covers a big diagonal area
/// and would swallow unrelated text; measuring against the quad itself keeps
/// the fragment rule next to the watermark's actual glyphs.
fn distance_to_quad(point: [f32; 2], quad: &[[f32; 2]; 4]) -> f32 {
    let cross = |a: [f32; 2], b: [f32; 2]| {
        (b[0] - a[0]) * (point[1] - a[1]) - (b[1] - a[1]) * (point[0] - a[0])
    };
    let signs: Vec<f32> = (0..4).map(|index| cross(quad[index], quad[(index + 1) % 4])).collect();
    if signs.iter().all(|value| *value >= 0.0) || signs.iter().all(|value| *value <= 0.0) {
        return 0.0;
    }
    (0..4)
        .map(|index| point_segment_distance(point, quad[index], quad[(index + 1) % 4]))
        .fold(f32::INFINITY, f32::min)
}

fn point_segment_distance(point: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let length_sq = dx * dx + dy * dy;
    let t = if length_sq <= f32::EPSILON {
        0.0
    } else {
        (((point[0] - a[0]) * dx + (point[1] - a[1]) * dy) / length_sq).clamp(0.0, 1.0)
    };
    let (px, py) = (a[0] + t * dx, a[1] + t * dy);
    (point[0] - px).hypot(point[1] - py)
}

/// One run's geometry while grouping.
struct RunBox {
    rect: (f32, f32, f32, f32),
    height: f32,
    vertical: bool,
    /// Whether the run's advance axis is vertical (rotated text).
    vertical_advance: bool,
    /// Advance direction from the first quad edge; only its sign is used.
    dir: (f32, f32),
    /// Recognition output is already line-level and must not be fused again:
    /// OCR table cells sharing a baseline are separate fields, and the form
    /// path relies on them staying separate.
    groupable: bool,
}

impl RunBox {
    fn new(line: &OcrLine) -> Self {
        let rect = quad_rect(&line.quad);
        let height = (rect.3 - rect.1).max(1.0);
        let width = (rect.2 - rect.0).max(1.0);
        // The first quad edge follows the advance direction for OFD text
        // layers (see `ofd::text::page_lines`). It tells a rotated run from a
        // horizontal one even when a single square CJK glyph makes the aspect
        // ratio inconclusive.
        let dir = (line.quad[1][0] - line.quad[0][0], line.quad[1][1] - line.quad[0][1]);
        Self {
            rect,
            height,
            vertical: height > VERTICAL_RATIO * width,
            vertical_advance: dir.1.abs() > dir.0.abs(),
            dir,
            groupable: line.source == crate::layout::TextSource::TextLayer,
        }
    }

    /// Grouping key: the baseline (horizontal) or the vertical baseline's x.
    fn baseline(&self) -> f32 {
        if self.vertical { (self.rect.0 + self.rect.2) / 2.0 } else { self.rect.3 }
    }

    /// Advance-axis start.
    fn start(&self) -> f32 {
        if self.vertical { self.rect.1 } else { self.rect.0 }
    }

    /// Advance-axis end.
    fn end(&self) -> f32 {
        if self.vertical { self.rect.3 } else { self.rect.2 }
    }

    fn tolerance(&self) -> f32 {
        BASELINE_TOL_FACTOR
            * if self.vertical { (self.rect.2 - self.rect.0).max(1.0) } else { self.height }
    }

    /// Gap from `previous` to `self` along the grouping axis.
    fn advance_gap(&self, previous: &RunBox) -> f32 {
        if self.vertical {
            if self.dir.1 >= 0.0 {
                self.rect.1 - previous.rect.3
            } else {
                previous.rect.1 - self.rect.3
            }
        } else if self.dir.0 >= 0.0 {
            self.rect.0 - previous.rect.2
        } else {
            previous.rect.0 - self.rect.2
        }
    }

    /// Whether this run and `previous` advance vertically, when they are
    /// grouped along a horizontal axis (one-char vertical labels in a row).
    fn rotated_pair(&self, previous: &RunBox) -> bool {
        self.vertical_advance && previous.vertical_advance && !self.vertical
    }
}

/// True when at least two bands other than `slot` have a run start/end in
/// `[lo, hi]`: a column boundary supported by other rows.
fn edge_between(edges: &[(f32, usize)], lo: f32, hi: f32, slot: usize) -> bool {
    let start = edges.partition_point(|edge| edge.0 < lo);
    let mut bands = 0usize;
    let mut first = usize::MAX;
    for &(x, band) in &edges[start..] {
        if x > hi {
            break;
        }
        if band == slot {
            continue;
        }
        if first == usize::MAX {
            first = band;
            bands = 1;
        } else if band != first {
            bands += 1;
        }
        if bands >= 2 {
            return true;
        }
    }
    false
}

/// Groups runs into visual lines. Returns input indices per line, sorted in
/// reading order along the advance axis.
///
/// This is the shared frontend post-processing step: OFD text objects, PDF
/// text items and recognition boxes all enter the layout pipeline as runs and
/// leave it as lines. PDF's extractor groups text items per page; both paths
/// use this function for the run stage so the rules stay in one place.
pub(crate) fn group_runs(lines: &[OcrLine]) -> Vec<Vec<usize>> {
    let boxes: Vec<RunBox> = lines.iter().map(RunBox::new).collect();
    let mut slots: Vec<(bool, f32, f32, Vec<usize>)> = Vec::new();
    for (index, run) in boxes.iter().enumerate() {
        if !run.groupable {
            slots.push((run.vertical, f32::NAN, 0.0, vec![index]));
            continue;
        }
        let slot = slots.iter().position(|(vertical, baseline, tolerance, members)| {
            boxes[members[0]].groupable
                && *vertical == run.vertical
                // The tighter of the two boxes: a tall display run's tolerance
                // would otherwise pull in the next text rows (a 42 pt title
                // reaches ±19 pt and swallows the two lines under it), and
                // every run that joins a slot keeps comparing against the
                // slot's first run.
                && (run.baseline() - baseline).abs() <= tolerance.min(run.tolerance()).max(1.0)
        });
        match slot {
            Some(slot) => slots[slot].3.push(index),
            None => slots.push((run.vertical, run.baseline(), run.tolerance(), vec![index])),
        }
    }
    // Column edges: run start/end positions shared by at least two other
    // bands. Table headers often use a gap narrower than a gutter between
    // cells ("金额" / "税率/征收率" 4 mm apart with 3.2 mm text), which the
    // gap threshold alone would fuse; data rows starting/ending at the same
    // x are the evidence that a column boundary sits inside that gap.
    let mut edges: Vec<(f32, usize)> = Vec::new();
    for (slot_index, (_, _, _, members)) in slots.iter().enumerate() {
        for &index in members {
            let run = &boxes[index];
            if !run.groupable {
                continue;
            }
            let (start, end) =
                if run.vertical { (run.rect.1, run.rect.3) } else { (run.rect.0, run.rect.2) };
            edges.push((start, slot_index));
            edges.push((end, slot_index));
        }
    }
    edges.sort_by(|a, b| a.0.total_cmp(&b.0));
    // Column evidence is for table/form pages, where most visual rows hold
    // several cells. A prose page has one run per line (plus a heading split
    // into "第X条" + text), so its repeated x positions are indents, not
    // column boundaries; applying the rule there splits paragraphs.
    // Recognition lines are singleton slots (`groupable` is text-layer only),
    // so this never splits OCR table cells.
    let multi_run_rows = slots.iter().filter(|slot| slot.3.len() >= 2).count();
    let use_edges = multi_run_rows * 2 >= slots.len().max(1);
    let mut out = Vec::with_capacity(boxes.len());
    for (slot_index, slot) in slots.iter_mut().enumerate() {
        let mut indices = std::mem::take(&mut slot.3);
        let axis_vertical = boxes[indices[0]].vertical;
        let dir = boxes[indices[0]].dir;
        let forward = if axis_vertical { dir.1 >= 0.0 } else { dir.0 >= 0.0 };
        indices.sort_by(|a, b| {
            let order = boxes[*a]
                .start()
                .partial_cmp(&boxes[*b].start())
                .unwrap_or(std::cmp::Ordering::Equal);
            if forward { order } else { order.reverse() }
        });
        let mut heights: Vec<f32> = indices.iter().map(|i| boxes[*i].height).collect();
        heights.sort_by(f32::total_cmp);
        let line_height = heights[heights.len() / 2];
        let threshold = (RUN_GAP_FACTOR * line_height).max(10.0);
        let mut segment: Vec<usize> = Vec::new();
        for index in indices {
            if let Some(previous) = segment.last() {
                let gap = boxes[index].advance_gap(&boxes[*previous]);
                let column_edge = use_edges
                    && gap > 0.5 * line_height
                    && edge_between(
                        &edges,
                        boxes[*previous].end() - 0.25 * line_height,
                        boxes[index].start() + 0.25 * line_height,
                        slot_index,
                    );
                if gap > threshold || column_edge {
                    out.push(std::mem::take(&mut segment));
                }
            }
            segment.push(index);
        }
        if !segment.is_empty() {
            out.push(segment);
        }
    }
    out
}

/// True when a page's recognition lines look like a table: several baselines
/// each holding two or more separate cells, and cell lines making up at least
/// half of the page's recognition lines. A prose page has one run per line
/// and is left alone.
pub(crate) fn table_like_page(lines: &[OcrLine]) -> bool {
    let ocr: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| {
            line.source == crate::layout::TextSource::Ocr && !line.text.trim().is_empty()
        })
        .map(|(index, _)| index)
        .collect();
    if ocr.len() < 4 {
        return false;
    }
    let boxes: Vec<RunBox> = lines.iter().map(RunBox::new).collect();
    let mut groups: Vec<(f32, f32, usize)> = Vec::new();
    for &index in &ocr {
        let run = &boxes[index];
        match groups.iter_mut().find(|(baseline, tolerance, _)| {
            (run.baseline() - *baseline).abs() <= tolerance.min(run.tolerance()).max(1.0)
        }) {
            Some((_, _, count)) => *count += 1,
            None => groups.push((run.baseline(), run.tolerance(), 1)),
        }
    }
    let multi = groups.iter().filter(|(_, _, count)| *count >= 2).count();
    let cells: usize = groups.iter().filter(|(_, _, count)| *count >= 2).map(|g| g.2).sum();
    // Table rows dominate the recognition lines even when the page also has a
    // heading, a note and a closing paragraph: count cell lines, not groups.
    multi >= 3 && cells * 2 >= ocr.len()
}

/// Prose path: rebuild one visual row line from recognition cells that share
/// a baseline. Recognition returns a table cell per line, and unlike a text
/// layer those lines are singleton layout runs, so without this every cell
/// becomes a paragraph of its own. Cells join with the same spacing rules as
/// any other visual line; text-layer lines pass through untouched.
fn merge_ocr_rows(lines: Vec<OcrLine>) -> Vec<OcrLine> {
    let boxes: Vec<RunBox> = lines.iter().map(RunBox::new).collect();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut passthrough: Vec<usize> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.source != crate::layout::TextSource::Ocr {
            passthrough.push(index);
            continue;
        }
        let run = &boxes[index];
        match groups.iter_mut().find(|group| {
            let first = &boxes[group[0]];
            (run.baseline() - first.baseline()).abs()
                <= first.tolerance().min(run.tolerance()).max(1.0)
        }) {
            Some(group) => group.push(index),
            None => groups.push(vec![index]),
        }
    }
    let mut out = Vec::with_capacity(lines.len());
    for mut group in groups {
        group.sort_by(|a, b| {
            boxes[*a].start().partial_cmp(&boxes[*b].start()).unwrap_or(std::cmp::Ordering::Equal)
        });
        if group.len() == 1 {
            out.push(lines[group[0]].clone());
        } else {
            out.push(merge_segment(&lines, &group));
        }
    }
    for index in passthrough {
        out.push(lines[index].clone());
    }
    out
}

/// Merges runs into visual lines, joining their text.
pub(crate) fn merge_runs(lines: Vec<OcrLine>) -> Vec<OcrLine> {
    let groups = group_runs(&lines);
    groups.into_iter().map(|segment| merge_segment(&lines, &segment)).collect()
}

/// Joins one visual line's runs: no space for CJK boundaries, one space for a
/// Latin word gap.
fn merge_segment(lines: &[OcrLine], segment: &[usize]) -> OcrLine {
    let boxes: Vec<RunBox> = segment.iter().map(|&i| RunBox::new(&lines[i])).collect();
    let first = &lines[segment[0]];
    let mut text = String::new();
    let mut confidence = f32::INFINITY;
    let mut sizes: Vec<f32> = Vec::new();
    let (mut x0, mut y0, mut x1, mut y1) =
        (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (position, &index) in segment.iter().enumerate() {
        let line = &lines[index];
        let box_ = &boxes[position];
        confidence = confidence.min(line.confidence);
        if let Some(size) = line.size {
            sizes.push(size);
        }
        x0 = x0.min(box_.rect.0);
        y0 = y0.min(box_.rect.1);
        x1 = x1.max(box_.rect.2);
        y1 = y1.max(box_.rect.3);
        // Authored spacing inside a text layer is kept (a whole run from an
        // OFD TextCode may contain intentional spaces); spacing *between*
        // runs is judged by the gap below.
        let part = line.text.trim();
        if part.is_empty() {
            continue;
        }
        if !text.is_empty() {
            let previous = &boxes[position - 1];
            let gap = box_.advance_gap(previous);
            let height = box_.height.max(previous.height);
            let last = text.chars().next_back().unwrap_or(' ');
            let next = part.chars().next().unwrap_or(' ');
            // Text-layer runs carry authored spaces; only a word gap gets one
            // invented here. CJK line setting has no word spaces, but a wide
            // gap (a clause heading's number, a form label) is real.
            let threshold =
                if is_cjk(last) || is_cjk(next) { CJK_GAP_FACTOR } else { WORD_GAP_FACTOR };
            if box_.rotated_pair(previous) {
                // One-character vertical labels side by side are separate
                // fields, not a word: keep the visual gap.
                if !last.is_whitespace() && !next.is_whitespace() {
                    text.push(' ');
                }
            } else if !box_.vertical
                && gap > threshold * height
                && !last.is_whitespace()
                && !next.is_whitespace()
            {
                text.push(' ');
            }
        }
        text.push_str(part);
    }
    if text.is_empty() {
        text = first.text.clone();
    }
    sizes.sort_by(f32::total_cmp);
    OcrLine {
        text,
        confidence: if confidence.is_finite() { confidence } else { first.confidence },
        quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
        size: sizes.get(sizes.len() / 2).copied().or(first.size),
        source: first.source,
        fill_color: None,
        alpha: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, x0: f32, y0: f32, x1: f32, y1: f32) -> OcrLine {
        OcrLine {
            text: text.to_string(),
            confidence: 0.99,
            quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
            size: None,
            source: crate::layout::TextSource::Ocr,
            fill_color: None,
            alpha: None,
        }
    }

    fn page(number: u32, lines: Vec<OcrLine>) -> PageLines {
        PageLines { number, width: 600.0, height: 800.0, lines }
    }

    #[test]
    fn zero_in_a_wrapped_area_survey_line_stays_numeric() {
        let lines = vec![
            line("总规模0.7871公顷，其中农用地0公顷（", 60.0, 100.0, 540.0, 116.0),
            line(
                "耕地0公顷，基本农田0公顷），建设用地0.7871公顷，未利用地0公顷，围",
                60.0,
                120.0,
                540.0,
                136.0,
            ),
            line("填海0公顷", 60.0, 140.0, 540.0, 156.0),
        ];
        let out = assemble(&[page(1, lines)]);
        let text = &out[0].1;
        assert!(text.contains("耕地0公顷"), "area zero changed: {text}");
        assert!(text.contains("未利用地0公顷"), "area zero changed: {text}");
    }

    #[test]
    fn keep_furniture_option_leaves_the_running_head_inline() {
        let pages: Vec<PageLines> = (1..=3)
            .map(|number| {
                page(
                    number,
                    vec![
                        line("GJB 9001C-2017", 100.0, 20.0, 300.0, 34.0),
                        line("正文段落，用于填充页面内容。", 60.0, 100.0, 540.0, 116.0),
                        line(&format!("{number}"), 280.0, 760.0, 300.0, 774.0),
                    ],
                )
            })
            .collect();
        let all: String = assemble_with(&pages, false)
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("GJB 9001C-2017"), "--keep-furniture must keep the head: {all}");
    }

    #[test]
    fn prose_removes_running_head_and_folio_and_rejoins_pages() {
        let pages: Vec<PageLines> = (1..=3)
            .map(|number| {
                page(
                    number,
                    vec![
                        line("GJB 9001C-2017", 100.0, 20.0, 300.0, 34.0),
                        line(
                            if number == 1 {
                                "本标准（A 部分）不包括针对环境管理、职业健康和安全管理或财务管理等其他管理体系的特定要"
                            } else {
                                "正文段落第一行，用于填充页面内容。"
                            },
                            60.0,
                            100.0,
                            540.0,
                            116.0,
                        ),
                        line(
                            if number == 1 { "求。" } else { "正文段落第二行。" },
                            60.0,
                            120.0,
                            540.0,
                            136.0,
                        ),
                        line(&format!("{number}"), 280.0, 760.0, 300.0, 774.0),
                    ],
                )
            })
            .collect();
        let out = assemble(&pages);
        let all: String = out.iter().map(|(_, text)| text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(!all.contains("GJB 9001C-2017"), "running head kept: {all}");
        assert!(!all.lines().any(|l| l.trim() == "1" || l.trim() == "2"), "folio kept: {all}");
        assert!(all.contains("特定要求。"), "cross-page paragraph not rejoined: {all}");
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn directory_batch_page_matches_single_page() {
        // The directory branch (`assemble_with`) and the single-file branch
        // (`assemble_page`) must produce the same Markdown for the same page:
        // same furniture/folio removal, same paragraph flow, same punctuation
        // normalization. A one-page document is the common case for a batch
        // directory that holds a single capture.
        let lines = vec![
            line("GJB 9001C-2017", 100.0, 20.0, 300.0, 34.0),
            line("第一段正文，用来检查目录和单页输出一致。", 60.0, 100.0, 540.0, 116.0),
            line("第二段正文，标点 和 空格 都应归一化。", 60.0, 120.0, 540.0, 136.0),
            line("1", 280.0, 760.0, 300.0, 774.0),
        ];
        let single = assemble_page(lines.clone(), 600.0, 800.0, true);
        let batch = assemble_with(&[page(1, lines)], true);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].0, 1);
        assert_eq!(batch[0].1.trim(), single.trim());
        // Even a single page has one signal: the code floats away from the
        // body block, so it is still a running head.
        assert!(!single.contains("GJB 9001C-2017"), "single-page head kept: {single}");
    }

    #[test]
    fn punctuation_and_spacing_normalization_is_shared() {
        let lines = vec![
            line("第一行;这里有  重复空格", 60.0, 100.0, 540.0, 116.0),
            line("第二行,半角逗号;半角分号", 60.0, 120.0, 540.0, 136.0),
        ];
        let single = assemble_page(lines.clone(), 600.0, 800.0, true);
        let batch = assemble_with(&[page(1, lines)], true);
        assert_eq!(single.trim(), batch[0].1.trim());
        assert!(!single.contains("  "), "spaces must collapse: {single:?}");
        assert!(!single.contains(';'), "half-width ; beside CJK becomes ；: {single:?}");
        assert!(!single.contains(','), "half-width , beside CJK becomes ，: {single:?}");
    }

    #[test]
    fn directory_assembly_keeps_every_page_in_order() {
        let pages = vec![
            page(1, vec![line("第一页正文。", 60.0, 100.0, 540.0, 116.0)]),
            page(2, Vec::new()),
            page(3, vec![line("第三页正文。", 60.0, 100.0, 540.0, 116.0)]),
        ];
        let out = assemble_with(&pages, true);
        let numbers: Vec<u32> = out.iter().map(|(number, _)| *number).collect();
        assert_eq!(numbers, vec![1, 2, 3], "one entry per page, in input order");
        assert_eq!(out[1].1, "", "an empty page stays present and empty");
        let joined = join_pages(out);
        assert_eq!(joined.matches("正文。").count(), 2, "no page duplicated: {joined}");
    }

    #[test]
    fn text_layer_font_size_reaches_the_layout() {
        // A 18-pt title above 9-pt body text at the same x: the size break
        // must separate the blocks. Recognition lines carry no size and fall
        // back to the page median, so this only holds for a text layer.
        let mut title = line("标题", 60.0, 100.0, 200.0, 118.0);
        title.size = Some(18.0);
        title.source = crate::layout::TextSource::TextLayer;
        let mut body = line("正文内容，紧随标题。", 60.0, 120.0, 300.0, 130.0);
        body.size = Some(9.0);
        body.source = crate::layout::TextSource::TextLayer;
        let out = assemble(&[page(1, vec![title, body])]);
        let md = &out[0].1;
        assert!(md.contains("标题\n\n正文内容"), "size break missing: {md:?}");
    }

    #[test]
    fn form_pages_keep_columns_and_drop_furniture() {
        let pages = vec![page(
            1,
            vec![
                line("存 根", 120.0, 120.0, 220.0, 140.0),
                line("编号 2024 字 75 号", 120.0, 160.0, 300.0, 180.0),
                line("北京市海淀区挖掘城市道路核准证书", 300.0, 60.0, 560.0, 80.0),
                line("项目名称 北太平庄中压线改造", 320.0, 160.0, 560.0, 180.0),
                line("占掘路位置 花园路 工 期 90 天", 320.0, 200.0, 560.0, 220.0),
                line("1", 280.0, 760.0, 300.0, 774.0),
            ],
        )];
        let out = assemble(&pages);
        let text = &out[0].1;
        assert!(!text.lines().any(|l| l.trim() == "1"), "folio kept: {text}");
        // 字间空格（OCR 噪声）被去掉；数字与中文之间的空格也去掉
        // （中文文档文字层数字紧贴汉字，OCR 侧对齐）。
        assert!(text.contains("存根"), "intra-CJK space not removed: {text}");
        assert!(text.contains("编号2024字75号"), "digit spacing not removed: {text}");
        assert!(text.contains("工期90天"), "digit spacing not removed: {text}");
        let left = text.find("存根").unwrap();
        let right = text.find("核准证书").unwrap();
        assert!(left < right, "columns not separated: {text}");
    }

    fn text_line(text: &str, x0: f32, y0: f32, x1: f32, y1: f32) -> OcrLine {
        OcrLine {
            text: text.to_string(),
            confidence: 0.99,
            quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
            size: Some((y1 - y0).max(1.0)),
            source: crate::layout::TextSource::TextLayer,
            fill_color: None,
            alpha: None,
        }
    }

    #[test]
    fn aligned_columns_split_a_narrow_header_gap() {
        // 2024 数电专票: the header "金额" and "税率/征收率" are only 4 mm
        // apart (line height 3.2), narrower than a gutter, but the amount
        // cells in two other rows end at the same x. That repeated column
        // edge is what keeps the two header cells apart.
        let merged = merge_runs(vec![
            text_line("金 额", 143.0, 53.0, 153.5, 56.2),
            text_line("税率/征收率", 157.0, 53.0, 180.0, 56.2),
            text_line("4197.17", 127.5, 56.0, 153.5, 59.2),
            text_line("6%", 154.0, 56.0, 158.0, 59.2),
            text_line("¥", 127.5, 90.0, 153.5, 93.2),
            text_line("251.83", 179.5, 90.0, 205.5, 93.2),
        ]);
        assert!(merged.iter().any(|line| line.text == "金 额"), "{merged:?}");
        assert!(merged.iter().any(|line| line.text == "税率/征收率"), "{merged:?}");
    }

    #[test]
    fn tall_display_run_does_not_swallow_the_next_rows() {
        // testImageNotFound.ofd: the 42 pt banner shares the y-band with the
        // two body lines below it; the banner's own tolerance (±19 pt) used to
        // pull both into one visual line.
        let merged = merge_runs(vec![
            text_line("矿产资源勘查许可证", 588.8, 185.4, 966.8, 227.4),
            text_line("应遵守下列规定：", 43.8, 199.3, 155.8, 213.3),
            text_line("一、探矿权人应在批准的勘查范围内进行勘查活动。", 71.8, 221.3, 463.8, 235.3),
        ]);
        assert_eq!(merged.len(), 3, "rows fused by the banner tolerance: {merged:?}");
        assert_eq!(merged[0].text, "矿产资源勘查许可证");
    }

    #[test]
    fn rotated_single_char_labels_keep_their_gaps() {
        // 文字横向-数科: four one-character labels rotated 90°, side by side.
        // They are separate cells, so the visual gap survives as a space.
        let label = |text: &str, x: f32| OcrLine {
            text: text.to_string(),
            confidence: 0.99,
            quad: [[x, 103.6], [x, 106.8], [x + 10.4, 106.8], [x + 10.4, 103.6]],
            size: Some(10.4),
            source: crate::layout::TextSource::TextLayer,
            fill_color: None,
            alpha: None,
        };
        let merged = merge_runs(vec![
            label("一", 345.0),
            label("二", 355.5),
            label("三", 366.0),
            label("四", 376.5),
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].text, "一 二 三 四");
    }

    #[test]
    fn text_layer_runs_on_one_baseline_merge_into_a_line() {
        let mut runs: Vec<OcrLine> = "为便利渔民使用渔船证书"
            .chars()
            .enumerate()
            .map(|(i, ch)| {
                let x = 20.0 + i as f32 * 5.0;
                let mut run = line(&ch.to_string(), x, 100.0, x + 5.0, 105.0);
                run.size = Some(5.0);
                run.source = crate::layout::TextSource::TextLayer;
                run
            })
            .collect();
        let merged = merge_runs(std::mem::take(&mut runs));
        assert_eq!(merged.len(), 1, "glyph runs must fuse into one line");
        assert_eq!(merged[0].text, "为便利渔民使用渔船证书");
        assert!(!merged[0].text.contains(' '), "CJK glyphs take no word spaces");
    }

    #[test]
    fn text_layer_columns_and_cells_stay_separate() {
        let mut left = line("左栏文字", 20.0, 100.0, 60.0, 105.0);
        left.size = Some(5.0);
        left.source = crate::layout::TextSource::TextLayer;
        let mut right = line("右栏文字", 120.0, 100.0, 160.0, 105.0);
        right.size = Some(5.0);
        right.source = crate::layout::TextSource::TextLayer;
        let merged = merge_runs(vec![left, right]);
        assert_eq!(merged.len(), 2, "a 60 pt gutter is not word spacing");
    }

    #[test]
    fn recognition_boxes_stay_line_level() {
        // OCR table cells share a baseline; fusing them would destroy the
        // form layout that `text_layout` renders.
        let left = line("项目名称", 20.0, 100.0, 60.0, 110.0);
        let right = line("北太平庄", 80.0, 100.0, 120.0, 110.0);
        let merged = merge_runs(vec![left, right]);
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn normalize_dashes_keeps_chinese_em_dashes() {
        // En dashes and horizontal bars stand in for hyphens in some CJK
        // font encodings.
        assert_eq!(normalize_line("2017\u{2015}05\u{2013}18"), "2017-05-18");
        assert_eq!(normalize_line("GJB 9001C\u{2015}2017"), "GJB 9001C-2017");
        // A doubled dash is Chinese punctuation, normalized to "——"; a
        // single U+2014 in running text is kept.
        assert_eq!(normalize_line("——统一要求"), "——统一要求");
        assert_eq!(normalize_line("\u{2015}\u{2015}《凤求凰》"), "——《凤求凰》");
        assert_eq!(normalize_line("策划\u{2014}实施\u{2014}检查"), "策划\u{2014}实施\u{2014}检查");
    }

    #[test]
    fn normalize_spaces_removes_cjk_gaps_only() {
        assert_eq!(normalize_spaces("存 根"), "存根");
        assert_eq!(normalize_spaces("占掘路位置 花园路 工 期 90 天"), "占掘路位置花园路工期90天");
        // "4. 1" 先修成 "4.1"；随后数字与汉字间的空格按数字侧空格规则删除。
        assert_eq!(normalize_spaces("4. 1 理解组织"), "4.1理解组织");
        // 字母↔数字间的空格保留，数字↔汉字间的空格删除。
        assert_eq!(normalize_spaces("GJB 5000 军用软件"), "GJB 5000军用软件");
        assert_eq!(normalize_spaces("编号：（2024）"), "编号：（2024）");
        assert_eq!(normalize_spaces("a   b		c"), "a b c");
    }

    #[test]
    fn folio_patterns_cover_roman_and_page_forms() {
        assert!(looks_like_folio("12"));
        assert!(looks_like_folio("- 3 -"));
        assert!(looks_like_folio("Ⅲ"));
        assert!(looks_like_folio("ⅢI"));
        assert!(looks_like_folio("第 3 页 共 20 页"));
        assert!(looks_like_folio("3/20"));
        assert!(looks_like_folio("Page 7"));
        assert!(!looks_like_folio("第 3 章 总则"));
        assert!(!looks_like_folio("2024 年"));
        assert!(!looks_like_folio("合计 20"));
        // Body text can start with a page-number phrase; the page form must be
        // compact (native_text_scan.pdf has this line inside the footer band).
        assert!(!looks_like_folio("第1页第22行图像里的正文内容甲乙丙丁戊己庚辛壬癸"));
        assert!(!looks_like_folio("第1页的图像展示了版面结构"));
        assert!(looks_like_folio("第3页共20页"));
        assert!(looks_like_folio("第 3 页 / 共 20 页"));
        // OCR scatters dots/separators into the total (zcy-contract footers).
        assert!(looks_like_folio("第17页共.40页"));
    }

    #[test]
    fn folio_patterns_cover_dash_ocr_variants() {
        // item 88 F2: the dashes around a folio come back as 一 (U+4E00) or ー
        // and mix with ASCII hyphens; they reached the paragraph tail because
        // the trim set only knew punctuation dashes.
        assert!(looks_like_folio("—1—"));
        assert!(looks_like_folio("-3-"));
        assert!(looks_like_folio("一1一"));
        assert!(looks_like_folio("-3一"));
        assert!(looks_like_folio("一 1 一"));
        // Not folios: "一" must not turn any line that merely starts with it
        // into a page number.
        assert!(!looks_like_folio("一共20页"));
        assert!(!looks_like_folio("第一章总则"));
        assert!(!looks_like_folio("一、总则"));
        assert!(!looks_like_folio("一"));
    }

    #[test]
    fn folio_band_covers_a_low_bottom_margin() {
        // item 88 F2: real-caijin1's "一1一" sits at 8.8% of the page height
        // (larger bottom whitespace than the old 6% band allowed).
        let folio = OcrLine {
            text: "一1一".into(),
            confidence: 0.92,
            quad: [[410.0, 1571.0], [500.0, 1571.0], [500.0, 1600.0], [410.0, 1600.0]],
            size: None,
            source: crate::layout::TextSource::Ocr,
            fill_color: None,
            alpha: None,
        };
        assert!(is_folio_in_margin(&folio, 1754.0));
        // A bare digit at the same height is a table cell, not a folio: only
        // dash-wrapped pages get the wider band.
        let cell = OcrLine { text: "7".into(), ..folio.clone() };
        assert!(!is_folio_in_margin(&cell, 1754.0));
        // …but a bare digit in the ordinary 6% band is still a page number.
        let low = OcrLine {
            text: "7".into(),
            confidence: 0.92,
            quad: [[410.0, 1660.0], [440.0, 1660.0], [440.0, 1690.0], [410.0, 1690.0]],
            size: None,
            source: crate::layout::TextSource::Ocr,
            fill_color: None,
            alpha: None,
        };
        assert!(is_folio_in_margin(&low, 1754.0));
        // A body line in the same band stays.
        let body = OcrLine {
            text: "以及项目日常监管责任单位的投资项目建设实施日常监管责任。".into(),
            ..folio.clone()
        };
        assert!(!is_folio_in_margin(&body, 1754.0));
    }

    /// A recognition box rotated `degrees` around its centre, the shape a
    /// diagonal watermark arrives in.
    fn rotated_line(
        text: &str,
        cx: f32,
        cy: f32,
        width: f32,
        height: f32,
        degrees: f32,
    ) -> OcrLine {
        let (sin, cos) = degrees.to_radians().sin_cos();
        let corner = |dx: f32, dy: f32| [cx + dx * cos - dy * sin, cy + dx * sin + dy * cos];
        OcrLine {
            text: text.to_string(),
            confidence: 0.99,
            quad: [
                corner(-width / 2.0, -height / 2.0),
                corner(width / 2.0, -height / 2.0),
                corner(width / 2.0, height / 2.0),
                corner(-width / 2.0, height / 2.0),
            ],
            size: None,
            source: crate::layout::TextSource::Ocr,
            fill_color: None,
            alpha: None,
        }
    }

    fn body_lines(count: usize) -> Vec<OcrLine> {
        (0..count)
            .map(|index| {
                let top = 100.0 + index as f32 * 24.0;
                line(
                    &format!("正文第{}行，用于填充页面。", index + 1),
                    60.0,
                    top,
                    540.0,
                    top + 16.0,
                )
            })
            .collect()
    }

    #[test]
    fn diagonal_watermark_is_stripped_from_a_single_page() {
        let mut lines = body_lines(4);
        lines.push(rotated_line("内部资料 仅供参考", 300.0, 400.0, 220.0, 48.0, 45.0));
        let markdown = assemble_page(lines, 600.0, 800.0, true);
        assert!(!markdown.contains("内部资料"), "watermark kept: {markdown}");
        assert!(markdown.contains("正文第1行"), "body lost: {markdown}");
    }

    #[test]
    fn vertical_text_and_rotated_table_headers_survive() {
        let mut lines = body_lines(4);
        // 90° vertical body text, even set larger than body text: never a
        // watermark candidate because the advance axis stays vertical.
        lines.push(rotated_line("竖排标题", 520.0, 400.0, 160.0, 48.0, 90.0));
        lines.push(rotated_line("序号", 40.0, 300.0, 60.0, 48.0, 90.0));
        let markdown = assemble_page(lines, 600.0, 800.0, true);
        assert!(markdown.contains("竖排标题"), "vertical body text dropped: {markdown}");
        assert!(markdown.contains("序号"), "rotated header dropped: {markdown}");
    }

    #[test]
    fn a_skewed_page_is_not_mistaken_for_a_watermark() {
        // Every line is rotated 20°: the page was scanned crooked, so all of
        // it must survive.
        let lines: Vec<OcrLine> = (0..6)
            .map(|index| {
                let top = 100.0 + index as f32 * 24.0;
                rotated_line(
                    &format!("倾斜页面的正文第{}行。", index + 1),
                    300.0,
                    top + 8.0,
                    480.0,
                    16.0,
                    20.0,
                )
            })
            .collect();
        let markdown = assemble_page(lines, 600.0, 800.0, true);
        for index in 1..=6 {
            assert!(
                markdown.contains(&format!("倾斜页面的正文第{index}行")),
                "skewed body line {index} dropped: {markdown}"
            );
        }
    }

    #[test]
    fn repeated_diagonal_mark_is_stripped_across_pages() {
        // Normal-sized text, so size cannot be the clue; appearing on more
        // than one page is.
        let pages: Vec<PageLines> = (1..=2)
            .map(|number| {
                let mut lines = body_lines(4);
                lines.push(rotated_line("内部资料", 300.0, 400.0, 120.0, 16.0, 45.0));
                page(number, lines)
            })
            .collect();
        let all: String =
            assemble(&pages).iter().map(|(_, text)| text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(!all.contains("内部资料"), "repeated diagonal mark kept: {all}");
        assert!(all.contains("正文第1行"));
    }

    #[test]
    fn diagonal_line_is_stripped_regardless_of_confidence() {
        // Owner rule (2026-12-21): direction alone decides. A 45° line is a
        // watermark candidate even when it is short, narrow and low-confidence
        // (the old rule kept this OCR misread of "h)" as "①").
        let mut lines = body_lines(4);
        let mut marker = rotated_line("①", 232.0, 560.0, 20.0, 20.0, 45.0);
        marker.confidence = 0.11;
        lines.push(marker);
        let markdown = assemble_page(lines, 600.0, 800.0, true);
        assert!(!markdown.contains('①'), "diagonal line kept: {markdown}");
        assert!(markdown.contains("正文第1行"));
    }

    #[test]
    fn axis_aligned_text_survives_the_direction_filter() {
        // 0°/90° (mod 180°) are body directions; only the diagonal line goes.
        let mut lines = body_lines(4);
        lines.push(rotated_line("竖排正文", 40.0, 400.0, 80.0, 16.0, 90.0));
        lines.push(rotated_line("轻微倾斜", 300.0, 300.0, 120.0, 16.0, 4.0));
        lines.push(rotated_line("斜向水印", 300.0, 200.0, 120.0, 16.0, 30.0));
        let markdown = assemble_page(lines, 600.0, 800.0, true);
        assert!(markdown.contains("正文第1行"));
        assert!(markdown.contains("竖排正文"));
        assert!(markdown.contains("轻微倾斜"));
        assert!(!markdown.contains("斜向水印"), "diagonal line kept: {markdown}");
    }

    #[test]
    fn stray_vertical_glyph_dropped_on_a_horizontal_page() {
        let mut lines = body_lines(4);
        lines.push(rotated_line("言", 500.0, 200.0, 40.0, 16.0, 90.0));
        let markdown = assemble_page(lines, 600.0, 800.0, true);
        assert!(markdown.contains("正文第1行"));
        assert!(!markdown.contains('言'), "stray vertical glyph kept: {markdown}");
    }

    #[test]
    fn near_square_text_layer_glyphs_survive_on_a_horizontal_page() {
        // OFD text layers emit each glyph as its own TextObject. A 14.70×14.75
        // pt box is a horizontal glyph whose height edge is a hair longer, so
        // skew_degrees reads 90°; a text layer must never be dropped on the
        // vertical-glyph rule. This is 第一条 on 01-gov-moa-645-gonggao.ofd.
        let mut lines: Vec<OcrLine> = (0..12)
            .map(|index| {
                line(
                    "横排正文，用于填充页面。",
                    60.0,
                    100.0 + index as f32 * 24.0,
                    540.0,
                    116.0 + index as f32 * 24.0,
                )
            })
            .collect();
        for (index, text) in ["第", "一", "条", "第", "三", "条"].into_iter().enumerate() {
            let left = 120.0 + index as f32 * 18.0;
            let mut glyph = line(text, left, 400.0, left + 14.70, 414.75);
            glyph.size = Some(14.75);
            glyph.source = crate::layout::TextSource::TextLayer;
            lines.push(glyph);
        }
        let markdown = assemble_page(lines, 600.0, 800.0, true);
        let squeezed: String = markdown.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(squeezed.contains("第一条第三条"), "ordinals lost: {markdown:?}");
    }

    #[test]
    fn table_of_short_vertical_cells_does_not_turn_the_page() {
        // rotated_table shape: six long horizontal body lines and a grid of
        // short vertical cells. The cells outnumber the body lines, but their
        // total advance is far smaller, so they must not win the vote.
        let mut lines: Vec<OcrLine> = (0..6)
            .map(|index| {
                let mut body = line(
                    "Body line keeps the page frame upright for the vote.",
                    60.0,
                    100.0 + index as f32 * 24.0,
                    540.0,
                    111.0 + index as f32 * 24.0,
                );
                body.size = Some(11.0);
                body.source = crate::layout::TextSource::TextLayer;
                body
            })
            .collect();
        let mut cells: Vec<(String, f32)> =
            vec![("No".into(), 22.0), ("Item".into(), 44.0), ("Qty".into(), 33.0)];
        for row in 1..=7 {
            cells.push((row.to_string(), 10.0));
            cells.push((format!("part-0{row} description"), 190.0));
            cells.push(((row * 3).to_string(), 10.0));
        }
        for (index, (text, advance)) in cells.iter().enumerate() {
            let column = index % 3;
            let row = index / 3;
            let mut cell = rotated_line(
                text,
                320.0 + column as f32 * 70.0,
                620.0 - row as f32 * 20.0,
                *advance,
                10.0,
                90.0,
            );
            cell.size = Some(10.0);
            cell.source = crate::layout::TextSource::TextLayer;
            lines.push(cell);
        }
        assert!(page_turn(&lines).is_none(), "table cells voted the page sideways");
    }

    #[test]
    fn a_page_of_long_vertical_lines_still_turns() {
        // The mirror image: long vertical body lines plus a handful of short
        // horizontal labels. The body owns the page, so the turn survives.
        let mut lines: Vec<OcrLine> = (0..6)
            .map(|index| {
                rotated_line(
                    "竖排正文保持整页阅读方向，不能因为表格单元格而放弃旋转。",
                    100.0 + index as f32 * 30.0,
                    400.0,
                    26.0 * 18.0,
                    18.0,
                    90.0,
                )
            })
            .collect();
        for index in 0..12 {
            lines.push(line(
                "1",
                300.0,
                150.0 + index as f32 * 16.0,
                310.0,
                160.0 + index as f32 * 16.0,
            ));
        }
        assert_eq!(page_turn(&lines), Some(PageTurn::Cw));
    }

    #[test]
    fn a_page_turn_that_would_empty_the_page_is_undone() {
        // Vertical lines hugging the right edge rotate into the bottom band;
        // stripping furniture would then throw the whole page away. The turn
        // must be undone and the text kept in its original direction.
        let original: Vec<OcrLine> = (0..4)
            .map(|index| {
                rotated_line(
                    "靠近右边缘的竖排正文，旋转后会落到页边带。",
                    590.0,
                    150.0 + index as f32 * 130.0,
                    240.0,
                    14.0,
                    90.0,
                )
            })
            .collect();
        assert!(page_turn(&original).is_some());
        let pages = [PageLines { number: 1, width: 600.0, height: 800.0, lines: original.clone() }];
        let restored = restore_page_directions(&pages, true);
        assert_eq!((restored[0].width, restored[0].height), (600.0, 800.0));
        assert_eq!(restored[0].lines[0].quad, original[0].quad);
        let markdown = assemble_page(original, 600.0, 800.0, true);
        assert!(markdown.contains("竖排正文"), "page emptied after the turn: {markdown:?}");
    }

    #[test]
    fn text_layer_downward_baseline_takes_a_counter_clockwise_turn() {
        // Text-layer quads carry the baseline in the first edge. On the 75°/82°
        // samples page 4 comes back as 270° text-layer items; it needs Ccw,
        // not the Cw that the recognition-box convention would choose.
        let lines: Vec<OcrLine> = (0..4)
            .map(|index| {
                let x = 100.0 + index as f32 * 30.0;
                OcrLine {
                    text: format!("竖排第{}行", index + 1),
                    confidence: 1.0,
                    quad: [[x, 100.0], [x, 400.0], [x + 12.0, 400.0], [x + 12.0, 100.0]],
                    size: Some(12.0),
                    source: crate::layout::TextSource::TextLayer,
                    fill_color: Some([0, 0, 0]),
                    alpha: None,
                }
            })
            .collect();
        assert_eq!(page_turn(&lines), Some(PageTurn::Ccw));
    }

    #[test]
    fn downward_text_marks_the_page_for_a_quarter_turn() {
        // Page 4: the detector's tall quads report the sideways page as 270°
        // (the same convention qppocr produced on the real fixture), and the
        // page must be turned before row assembly.
        let lines: Vec<OcrLine> = (0..4)
            .map(|index| {
                let x = 200.0 + index as f32 * 24.0;
                OcrLine {
                    text: format!("旋转页正文第{}行。", index + 1),
                    confidence: 0.99,
                    quad: [[x, 80.0], [x + 16.0, 80.0], [x + 16.0, 380.0], [x, 380.0]],
                    size: None,
                    source: crate::layout::TextSource::Ocr,
                    fill_color: None,
                    alpha: None,
                }
            })
            .collect();
        assert_eq!(page_turn(&lines), Some(PageTurn::Ccw));
    }

    #[test]
    fn low_confidence_fragment_touching_a_watermark_is_stripped() {
        // det sometimes splits the last glyph off a diagonal watermark and
        // reports it as a near-horizontal, very low-confidence box.
        let mut lines = body_lines(4);
        lines.push(rotated_line("内部资料仅供参", 300.0, 400.0, 200.0, 48.0, 45.0));
        let mut fragment = line("老", 380.0, 480.0, 400.0, 500.0);
        fragment.confidence = 0.37;
        lines.push(fragment);
        let markdown = assemble_page(lines, 600.0, 800.0, true);
        assert!(!markdown.contains('老'), "watermark fragment kept: {markdown}");
        assert!(markdown.contains("正文第1行"));
    }

    #[test]
    fn low_confidence_short_text_far_from_the_watermark_survives() {
        let mut lines = body_lines(4);
        lines.push(rotated_line("内部资料仅供参", 300.0, 400.0, 200.0, 48.0, 45.0));
        let mut other = line("又", 40.0, 700.0, 60.0, 720.0);
        other.confidence = 0.50;
        lines.push(other);
        let markdown = assemble_page(lines, 600.0, 800.0, true);
        assert!(markdown.contains('又'), "unrelated short line dropped: {markdown}");
    }

    #[test]
    fn keep_furniture_option_keeps_watermarks() {
        let mut lines = body_lines(4);
        lines.push(rotated_line("内部资料", 300.0, 400.0, 220.0, 48.0, 45.0));
        let markdown = assemble_page(lines, 600.0, 800.0, false);
        assert!(markdown.contains("内部资料"), "--keep-furniture must keep it: {markdown}");
    }

    #[test]
    fn recognition_table_cells_do_not_become_one_paragraph_each() {
        // qppocr returns one line per cell. Without rebuilding the visual row
        // the prose layout emits each cell as its own paragraph, so the table
        // loses its rows even though every cell was recognized.
        let mut lines = vec![
            line("十八、横版表格", 60.0, 80.0, 240.0, 100.0),
            line("下表为横版表格，包含5列6行数据。", 60.0, 120.0, 540.0, 136.0),
        ];
        let x = [(60.0, 90.0), (160.0, 210.0), (300.0, 340.0), (420.0, 480.0), (520.0, 560.0)];
        let rows = [
            ["序号", "项目", "数量", "单价（元）", "备注"],
            ["1", "文档扫描", "120", "0.50", "文字型"],
            ["2", "图片识别", "86", "1.20", "OCR"],
        ];
        for (row_index, row) in rows.iter().enumerate() {
            let top = 200.0 + row_index as f32 * 40.0;
            for (cell, (x0, x1)) in row.iter().zip(x) {
                lines.push(line(cell, x0, top, x1, top + 16.0));
            }
        }
        let markdown = assemble_page(lines.clone(), 600.0, 800.0, true);
        assert!(table_like_page(&lines), "table detection missed the cell rows");
        let merged = merge_ocr_rows(lines);
        assert!(
            merged.iter().any(|line| line
                .text
                .replace(crate::ocr::TABLE_CELL_SEP, " ")
                .starts_with("序号 项目 数量")),
            "row merge did not rebuild the header line: {merged:?}"
        );
        let rows: Vec<String> = markdown
            .lines()
            .map(|row| row.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        assert!(
            rows.iter().any(|row| row.contains("序号 项目 数量 单价（元） 备注")),
            "header row was split into cell paragraphs: {markdown}"
        );
        assert!(
            rows.iter().any(|row| row.contains("1 文档扫描 120 0.50 文字型")),
            "data row was split into cell paragraphs: {markdown}"
        );
    }
}

#[cfg(test)]
mod strict_table_tests {
    use super::*;

    fn rows(values: &[&[&str]]) -> Vec<Vec<String>> {
        values.iter().map(|row| row.iter().map(|cell| cell.to_string()).collect()).collect()
    }

    #[test]
    fn rendered_grid_is_a_gfm_table_with_every_cell() {
        let table = render_gfm_table(&rows(&[
            &["序号", "项目", "数量", "单价（元）", "备注"],
            &["1", "文档扫描", "120", "0.50", "文字型"],
            &["5", "合计", "263", "一", "含税"],
        ]));
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines[0], "| 序号 | 项目 | 数量 | 单价（元） | 备注 |");
        assert_eq!(lines[1], "|---|---|---|---|---|");
        assert_eq!(lines[2], "| 1 | 文档扫描 | 120 | 0.50 | 文字型 |");
        // A lone 一 between numbers is the em dash, not the numeral.
        assert_eq!(lines[3], "| 5 | 合计 | 263 | — | 含税 |");
    }

    #[test]
    fn isolated_numeric_dash_rule_does_not_touch_prose_numbers() {
        let table = render_gfm_table(&rows(&[
            &["名称", "数量"],
            &["一", "一"],   // neither neighbour is numeric
            &["合计", "一"], // left neighbour is prose, right is absent
        ]));
        assert!(table.contains("| 一 | 一 |"), "prose 一 must stay a numeral: {table}");
        assert!(
            table.contains("| 合计 | 一 |"),
            "trailing cell with no numeric neighbour stays: {table}"
        );
    }

    #[test]
    fn sentence_final_zero_becomes_a_stop_only_between_han_text() {
        assert_eq!(
            restore_cjk_punct("先决定是否旋转还原0旋转页还原后"),
            "先决定是否旋转还原。旋转页还原后"
        );
        assert_eq!(restore_cjk_punct("第一段结束0"), "第一段结束。");
        // Numbering, counts, dates and units keep their zero.
        for text in [
            "共0页",
            "第0章",
            "编号 A-04",
            "价格 0.50 元",
            "2026 年",
            "从0开始",
            "0到1",
            "2023年7月12日",
            "0公顷",
            "耕地0公顷",
            "2023-07-12",
            "12日0",
            "总规模0.7871公顷，其中农用地0公顷（耕地0公顷，基本农田0公顷）",
            "总规模0.7871公顷（耕地0",
        ] {
            assert_eq!(restore_cjk_punct(text), text, "changed a real zero in {text}");
        }
    }

    #[test]
    fn halfwidth_colon_before_han_restores_even_across_an_ocr_gap() {
        assert_eq!(
            restore_cjk_punct("图片型PDF: 逐页OCR后进入统一后处理管线。"),
            "图片型PDF：逐页OCR后进入统一后处理管线。"
        );
        // A real time/ratio colon keeps its halfwidth form.
        assert_eq!(restore_cjk_punct("会议 10:30 开始"), "会议 10:30 开始");
    }

    #[test]
    fn circle_before_uppercase_latin_is_the_letter_o() {
        assert_eq!(restore_cjk_punct("五、文字层与〇CR的差异"), "五、文字层与OCR的差异");
        assert_eq!(restore_latin_circles("○CR 与 OCR"), "OCR 与 OCR");
        // The Chinese numeral zero stays a numeral.
        assert_eq!(restore_latin_circles("二〇二六年"), "二〇二六年");
    }

    #[test]
    fn confusable_bigrams_are_repaired_by_vocabulary() {
        assert_eq!(correct_ocr_bigrams("必须至部消失"), "必须全部消失");
        assert_eq!(correct_ocr_bigrams("合税"), "含税");
        // The wider 人/入 confusion must not turn 入口 into 人口.
        assert_eq!(correct_ocr_bigrams("入口"), "入口");
        // Valid words and unlisted bigrams stay untouched.
        assert_eq!(correct_ocr_bigrams("至少全部安全"), "至少全部安全");
        assert_eq!(correct_ocr_bigrams("志部"), "志部");
    }

    #[test]
    fn numeric_column_repairs_lookalike_letters() {
        let repaired =
            render_gfm_table(&rows(&[&["序号", "项目"], &["1", "甲"], &["L", "乙"], &["3", "丙"]]));
        assert!(repaired.contains("| 1 | 乙 |"), "{repaired}");
        let untouched =
            render_gfm_table(&rows(&[&["代码", "值"], &["A", "1"], &["L", "2"], &["C", "3"]]));
        assert!(untouched.contains("| L | 2 |"), "{untouched}");
    }

    #[test]
    fn measure_filling_ocr_paragraph_gets_its_lost_stop_back() {
        let units = vec![
            ProseUnit::Paragraph("这一行写满整行但没有句号".to_string(), true),
            ProseUnit::Paragraph("下一段。".to_string(), false),
        ];
        assert_eq!(render_prose_units(&units), "这一行写满整行但没有句号。\n\n下一段。");
        // A page-final paragraph may continue on the next page; leave it.
        let units = vec![ProseUnit::Paragraph("跨页续写".to_string(), true)];
        assert_eq!(render_prose_units(&units), "跨页续写");
    }

    #[test]
    fn table_cells_survive_line_normalization_and_render_between_paragraphs() {
        let separator = crate::ocr::TABLE_CELL_SEP;
        let mut row = String::from("序号");
        row.push(separator);
        row.push_str("项目");
        row.push(separator);
        row.push_str("备注");
        let normalized = normalize_line(&row);
        assert!(normalized.contains(separator), "normalization dropped the cell separator");
        let units = vec![
            ProseUnit::Paragraph("表格上方说明。".to_string(), false),
            ProseUnit::TableRow(vec!["序号".to_string(), "项目".to_string()]),
            ProseUnit::TableRow(vec!["1".to_string(), "文档扫描".to_string()]),
            ProseUnit::Paragraph("表格下方注释。".to_string(), false),
        ];
        assert_eq!(
            render_prose_units(&units),
            "表格上方说明。\n\n| 序号 | 项目 |\n|---|---|\n| 1 | 文档扫描 |\n\n表格下方注释。"
        );
    }
}

#[cfg(test)]
mod paren_tests {
    use super::*;
    #[test]
    fn paren_list_items_restore() {
        println!("A={:?}", normalize_spaces("( 一）接受渔业执法检查时出示；"));
        println!("B={:?}", normalize_spaces("(二）样品封签不完整"));
        println!("C={:?}", normalize_spaces("（附件1) 和兽药样品封签"));
        println!("D={:?}", normalize_spaces("〔2023〕3号) 有关规定"));
    }
}

#[cfg(test)]
mod em_dash_tests {
    use super::*;

    /// The strict corpus' page 6 has a one-column table row holding "—"; the
    /// rebuilt row must reach the GFM writer with that cell intact.
    #[test]
    fn single_column_em_dash_row_survives_cell_split() {
        assert!(table_cells("\u{2014}").is_none(), "a bare dash is body text");
        let row = format!("{}\u{2014}", crate::ocr::TABLE_CELL_SEP);
        let cells = table_cells(&row).expect("row is a table row");
        assert_eq!(cells, vec![String::new(), "\u{2014}".to_string()]);
        let table = vec![vec![String::new(), "\u{2014}".to_string()]];
        let rendered = render_gfm_table(&table);
        assert!(rendered.contains("| — |") || rendered.contains("\u{2014}"), "{rendered}");
    }
}
