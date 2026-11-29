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

use std::collections::BTreeMap;

use pdf_untangle::extract::{PageRuns, TextRun};
use pdf_untangle::layout;

use crate::ocr::{text_layout, OcrLine};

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
    let normalized: Vec<Vec<OcrLine>> = pages
        .iter()
        .map(|page| {
            page.lines
                .iter()
                .filter(|line| !line.text.trim().is_empty())
                .map(|line| OcrLine {
                    text: normalize_dashes(line.text.trim()),
                    confidence: line.confidence,
                    quad: line.quad,
                })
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
            .map(|(page, lines)| {
                (page.number, text_layout::to_markdown(lines, page.width, page.height))
            })
            .collect();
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
                    font_size: median_height,
                    bold: false,
                    italic: false,
                    font: None,
                    page: index,
                })
                .collect(),
        })
        .collect();

    let layout = layout::reconstruct(&runs);
    let gutters = pages
        .iter()
        .zip(&normalized)
        .filter(|(page, lines)| text_layout::column_split(lines, page.width).is_some())
        .count();
    let form_mode = gutters * 2 >= pages.len();

    if form_mode {
        assemble_form(&pages, &normalized, &layout)
    } else {
        assemble_prose(&pages, &layout)
    }
}

/// Form path: keep each page's columns, drop the layout's furniture.
fn assemble_form(
    pages: &[PageLines],
    normalized: &[Vec<OcrLine>],
    layout: &layout::Layout,
) -> Vec<(u32, String)> {
    let mut furniture: BTreeMap<usize, std::collections::HashSet<String>> = BTreeMap::new();
    for line in &layout.furniture {
        if let Some(page) = line.pages.first() {
            furniture.entry(*page).or_default().insert(line.text.trim().to_string());
        }
    }
    pages
        .iter()
        .zip(normalized)
        .enumerate()
        .map(|(index, (page, lines))| {
            let kept: Vec<OcrLine> = match furniture.get(&index) {
                Some(drop) => lines.iter().filter(|line| !drop.contains(&line.text)).cloned().collect(),
                None => lines.clone(),
            };
            (
                page.number,
                text_layout::to_markdown(&kept, page.width, page.height),
            )
        })
        .collect()
}

/// Prose path: blocks from the layout pipeline, attached to their first page.
fn assemble_prose(pages: &[PageLines], layout: &layout::Layout) -> Vec<(u32, String)> {
    let mut by_page: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for block in &layout.blocks {
        let Some(first) = block.lines.iter().flat_map(|line| line.pages.iter()).min().copied() else {
            continue;
        };
        let text = join_lines(
            &block
                .lines
                .iter()
                .map(|line| line.text.trim())
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>(),
        );
        if text.is_empty() {
            continue;
        }
        by_page.entry(first).or_default().push(text);
    }
    pages
        .iter()
        .enumerate()
        .map(|(index, page)| {
            let markdown = by_page
                .remove(&index)
                .map(|blocks| blocks.join("\n\n"))
                .unwrap_or_default();
            (page.number, markdown)
        })
        .collect()
}

/// Joins the lines of one paragraph: no space between CJK characters, one
/// space where Latin words were separated by a line break, and nothing after a
/// hyphen already at the break (the layout pipeline dehyphenates first).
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
    out
}

fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{3000}'..='\u{303F}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'
        | '\u{FF00}'..='\u{FFEF}' | '\u{20000}'..='\u{2FA1F}')
}

/// Bounding box in the layout crate's convention: points, origin bottom-left.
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
    text.replace(['\u{2014}', '\u{2013}', '\u{2015}'], "-")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, x0: f32, y0: f32, x1: f32, y1: f32) -> OcrLine {
        OcrLine {
            text: text.to_string(),
            confidence: 0.99,
            quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
        }
    }

    fn page(number: u32, lines: Vec<OcrLine>) -> PageLines {
        PageLines { number, width: 600.0, height: 800.0, lines }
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
        assert!(
            all.contains("特定要求。"),
            "cross-page paragraph not rejoined: {all}"
        );
        assert_eq!(out.len(), 3);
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
        let left = text.find("存 根").unwrap();
        let right = text.find("核准证书").unwrap();
        assert!(left < right, "columns not separated: {text}");
    }
}