//! Line-first text layout: one detection box is one output line.
//!
//! Rules (validated on four real image-only OFD certificates):
//! 1. find a vertical gutter in the x projection (mid-page, crossed by few lines);
//! 2. assign lines to columns by center x, sort by y inside a column;
//! 3. group y-overlapping lines into row bands, sort by x inside a band;
//! 4. emit one line per band, `\t` between far-apart items;
//! 5. one blank line between columns.
//!
//! No paragraph merging and no heading inference: without a layout model both
//! were measured to hurt on form-like pages.

use std::cmp::Ordering;

use crate::ocr::OcrLine;

/// Renders recognized lines as Markdown.
///
/// `page_width` bounds where a column gutter may sit; `page_height` is part of
/// the frontend seam but the rules above need only widths.
pub fn to_markdown(lines: &[OcrLine], page_width: f32, page_height: f32) -> String {
    to_markdown_ignoring(lines, &[], page_width, page_height)
}

/// Like [`to_markdown`], but `ignored` lines take part in the page-shape
/// classification without being rendered.
///
/// The assembler passes the watermark lines it removed: a diagonal watermark
/// crosses the column gutter of a borderless two-column form, and deleting it
/// before classification turned those pages into column splits. Its geometry
/// must still count when deciding "table/form by row bands" vs "two columns",
/// exactly as if it had never been filtered.
pub fn to_markdown_ignoring(
    lines: &[OcrLine],
    ignored: &[OcrLine],
    page_width: f32,
    page_height: f32,
) -> String {
    let page_height = page_height.max(1.0);
    // 单图 OCR 直接走这里（不经过 assemble），页眉/页脚/页码要在这里滤掉，
    // 否则它们会污染列的左右边界，折行段落永远合不上。
    let usable = |line: &&OcrLine| {
        !line.text.trim().is_empty() && !crate::ocr::assemble::is_folio_in_margin(line, page_height)
    };
    let lines: Vec<&OcrLine> = lines.iter().filter(usable).collect();
    let ignored: Vec<&OcrLine> = ignored.iter().filter(usable).collect();
    if lines.is_empty() {
        return String::new();
    }
    let height = median_height(&lines);
    let mut shape: Vec<&OcrLine> = lines.clone();
    shape.extend(ignored);
    let shape_height = median_height(&shape);
    // 有线表格页：大量行带内有多条远隔格（每个 y 左右都有格）。表格的列缝
    // 与双栏栏缝同形（窄、居中、无行跨越），逐条缝隙判别会按下葫芦浮起瓢——
    // 拒掉合计列的缝，产品 B/C 之间的缝又冒出来。页面级判定：多格带 ≥ 3 条
    // 即整页按表格处理——不做栏拆分，行带内以 	 连接、行间不并段。
    // 真双栏正文页的多格带至多一两条（标题+副题、跨栏元素）。
    // 表格页不做栏拆分，直接整页单栏（行带渲染）。
    let gutter_split = gutter(&shape, page_width, page_height);
    let table_mode = table_page(&shape, shape_height)
        || (gutter_split.is_none() && gutterless_form_page(&shape, shape_height, page_width));
    let split = if table_mode { None } else { gutter_split };
    let mut blocks: Vec<String> = Vec::new();
    match split {
        Some(split) => {
            let mut left: Vec<&OcrLine> = Vec::new();
            let mut right: Vec<&OcrLine> = Vec::new();
            for line in &lines {
                if center_x(line) < split {
                    left.push(line);
                } else {
                    right.push(line);
                }
            }
            for mut column in [left, right] {
                if !column.is_empty() {
                    blocks.push(column_rows(&mut column, height, table_mode));
                }
            }
        }
        None => {
            let mut column = lines.clone();
            blocks.push(column_rows(&mut column, height, table_mode));
        }
    }
    if blocks.is_empty() {
        return String::new();
    }
    let mut markdown = blocks.join("\n\n");
    markdown.push('\n');
    markdown
}

/// Finds the column gutter: the widest gap between adjacent quad x values
/// whose midpoint lies in the middle half of the page and that few lines cross.
/// Column gutter of a page, when one exists.
///
/// The assembler uses this to tell form pages (columns must be preserved) from
/// prose pages (which go through the paragraph-flow pipeline).
pub fn column_split(lines: &[OcrLine], page_width: f32, page_height: f32) -> Option<f32> {
    let lines: Vec<&OcrLine> = lines.iter().filter(|line| !line.text.trim().is_empty()).collect();
    if lines.is_empty() {
        return None;
    }
    // 表格页按行带渲染（见 to_markdown 的 table_mode），仍要走 assemble 的
    // form 路径——prose 路径的段落合并会把行带重新并段。没有栏缝的表单页
    // 也归入这条路径，否则字段会被并成段落。返回占位中点或真实栏缝。
    let height = median_height(&lines);
    let split = gutter(&lines, page_width, page_height.max(1.0));
    let table = table_page(&lines, height)
        || (split.is_none() && gutterless_form_page(&lines, height, page_width));
    match split {
        Some(mid) => Some(mid),
        None if table => Some(0.5 * page_width),
        None => None,
    }
}

/// 没有栏缝的表单页：≥3 条行带由多个窄格组成（标签+值），且格宽都不超过
/// 页宽三成——双栏正文的行带单格就占四成页宽，不会满足。
fn gutterless_form_page(lines: &[&OcrLine], height: f32, page_width: f32) -> bool {
    let mut rows = 0;
    for band in row_bands(lines, height) {
        if band.len() < 2 || !band_has_far_cells(&band, height) {
            continue;
        }
        let limit = 0.3 * page_width.max(1.0);
        if band.iter().all(|cell| {
            let (x0, x1) = x_range(cell);
            x1 - x0 <= limit
        }) {
            rows += 1;
        }
    }
    rows >= 3
}

/// 上限保护：gutter 对每条候选缝隙重扫全部行（O(n²)）。真实页面的文本行
/// 只有几十到几百条；超过上限的对抗输入直接按单栏处理，别让它把 serve
/// worker 拖住（catch_unwind 接不住"没有 panic 只是慢"的工作量）。
const MAX_GUTTER_LINES: usize = 2_000;

fn gutter(lines: &[&OcrLine], page_width: f32, page_height: f32) -> Option<f32> {
    if lines.len() > MAX_GUTTER_LINES {
        return None;
    }
    let height = median_height(lines);
    // 有线表格页：大量行带内有多条远隔格（每个 y 左右都有格）。表格的列缝
    // 与双栏栏缝同形（窄、居中、无行跨越），逐条缝隙判别会按下葫芦浮起瓢——
    // 拒掉合计列的缝，产品 B/C 之间的缝又冒出来。页面级判定：多格带 ≥ 3 条
    // （表头 + 数据行）即整页按表格处理，不做栏拆分；行带本身会以 \t 连接
    // 保留列结构。真双栏正文页的多格带至多一两条（标题+副题、跨栏元素）。
    if table_page(lines, height) {
        return None;
    }
    // 页眉/页脚/页码在上下边带里，常常横跨整页；它们既不该制造候选缝隙，
    // 也不该计入"跨越中缝"的行数（否则双栏页会被它们否决）。
    let margin = 0.08 * page_height;
    let lines: Vec<&OcrLine> = lines
        .iter()
        .copied()
        .filter(|line| {
            let (y0, y1) = y_range(line);
            y0 >= margin && y1 <= page_height - margin
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    let mut xs: Vec<f32> =
        lines.iter().flat_map(|line| line.quad.iter().map(|point| point[0])).collect();
    xs.sort_by(|a, b| cmp(*a, *b));

    let low = 0.25 * page_width;
    let high = 0.75 * page_width;
    let tolerated = 0.10 * lines.len() as f32;
    let mut best: Option<(f32, f32)> = None;
    for pair in xs.windows(2) {
        let (left, right) = (pair[0], pair[1]);
        let mid = 0.5 * (left + right);
        if mid < low || mid > high {
            continue;
        }
        let crossing = lines
            .iter()
            .filter(|line| {
                let (x0, x1) = x_range(line);
                x0 < mid && mid < x1
            })
            .count();
        if crossing as f32 > tolerated {
            continue;
        }
        let gap = right - left;
        // 表格单元格之间只有 padding 缝（约 0.5-0.9 倍行高），栏缝才会
        // 达到 1 倍行高以上。窄缝当栏缝会让表格右列被整列搬到最后
        // （14pt real_table 样本实测：det 把"名称+内容"并成一条长行，
        // table_page 的窄格均值判据失效，右列被 gutter 拆走）。
        if gap < height {
            continue;
        }
        if best.is_none_or(|(best_gap, _)| gap > best_gap) {
            best = Some((gap, mid));
        }
    }
    best.map(|(_, mid)| mid)
}

/// 页面上"多格行带"（表格数据行）够多时返回 true。
///
/// 两条证据，任一成立即是表格页：
/// 1. ≥3 条行带含远隔格，且格宽相对行带够窄（原有判据）；
/// 2. ≥3 条行带在同一 x 处有窄格（宽 ≤ 2 倍行高）——序号/数量/金额列。
///    det 常把"标签+内容"并成一条长行，此时带内平均格宽被长格拉高，
///    判据 1 失效；竖向对齐的窄格列则是更硬的表格证据（双栏正文的栏行
///    远宽于 2 倍行高，不会形成窄格列）。
fn table_page(lines: &[&OcrLine], height: f32) -> bool {
    if lines.len() < 3 {
        return false;
    }
    let bands = row_bands(lines, height);

    let mut multi_cell_bands = 0;
    let mut narrow_cells: Vec<(f32, usize)> = Vec::new();
    for (index, band) in bands.iter().enumerate() {
        if band.len() >= 2 && band_has_far_cells(band, height) {
            // 格必须窄：双栏正文的栏行占页宽的 1/3 以上，表格格远小于此。
            // （two_columns 形态的 fixture 左栏行宽 0.35 页宽，据此排除。）
            let avg_cell_width = band
                .iter()
                .map(|cell| {
                    let (x0, x1) = x_range(cell);
                    x1 - x0
                })
                .sum::<f32>()
                / band.len() as f32;
            if avg_cell_width <= 0.25 * band_width(band) {
                multi_cell_bands += 1;
            }
        }
        for cell in band {
            let (x0, x1) = x_range(cell);
            if x1 - x0 <= 2.0 * height {
                narrow_cells.push((x0, index));
            }
        }
    }
    if multi_cell_bands >= 3 {
        return true;
    }
    // 窄格列：同一 x 附近（±0.5 行高）在 ≥3 条不同行带出现。
    narrow_cells.sort_by(|a, b| cmp(a.0, b.0));
    let mut group: Vec<usize> = Vec::new();
    let mut group_x = f32::NAN;
    for (x0, band) in narrow_cells {
        if group.is_empty() || x0 - group_x <= 0.5 * height {
            if group.is_empty() {
                group_x = x0;
            }
            if group.last() != Some(&band) {
                group.push(band);
            }
        } else {
            if group.len() >= 3 {
                return true;
            }
            group.clear();
            group.push(band);
            group_x = x0;
        }
    }
    group.len() >= 3
}

/// 按 y 把行聚成行带（同一水平线上的格/标题与副题）。
fn row_bands<'a>(lines: &[&'a OcrLine], height: f32) -> Vec<Vec<&'a OcrLine>> {
    band_lines(lines, height)
}

/// 把行聚成行带，按顶边排序、按纵向重叠聚带。
///
/// 文字层/检测给出的一行可能是多个 run 合并出来的，字号、标点与上下留白
/// 都会让框边抖动，所以同字号用"与行带当前范围纵向重叠过半"判定：同一
/// 表单行左侧的竖向标签（销/售/方）与右侧字段才能同行。
///
/// 两个约束防止一串带把无关行串起来：
/// 1. 行框先按自身字号裁到基线以上（合并出的长值与标签共用基线，包围盒
///    被高值框拉高，否则会跨进上一行）；
/// 2. 字号相差很大时改比顶边算重叠：大字号标题的框会盖住旁边正文行的
///    中部，只有顶边对齐才是同一视觉行的证据。
fn band_lines<'a>(lines: &[&'a OcrLine], height: f32) -> Vec<Vec<&'a OcrLine>> {
    let mut rows: Vec<&OcrLine> = lines.to_vec();
    rows.sort_by(|a, b| cmp(y_range(a).0, y_range(b).0).then_with(|| cmp(x0(a), x0(b))));
    let tolerance = 0.5 * height.max(1.0);
    let mut bands: Vec<Vec<&OcrLine>> = Vec::new();
    let mut band: Vec<&OcrLine> = Vec::new();
    let mut extent = (0.0f32, 0.0f32);
    let mut x_extent = (0.0f32, 0.0f32);
    let mut anchor_height = 0.0f32;
    for line in rows {
        let (top, bottom) = y_range(line);
        let line_height = (bottom - top).max(1.0);
        let size = line.size.unwrap_or(line_height).max(1.0);
        let (x0, x1) = x_range(line);
        let vertical = line_height > 2.5 * (x1 - x0).max(1.0);
        // A merged line's box is the union of its runs; the baseline is still
        // the bottom edge, so cap the box at one font height for banding.
        let range = if vertical { (top, bottom) } else { ((bottom - size).max(top), bottom) };
        let starts_new = if band.is_empty() {
            false
        } else {
            let (small, large) = (anchor_height.min(line_height), anchor_height.max(line_height));
            let overlap = range.1.min(extent.1) - range.0.max(extent.0);
            if is_single_cjk(line) {
                // A vertical label is one glyph per box (销/售/方, 购/买/方,
                // 封/签); its box ends a little above the row baseline, so
                // allow a smaller overlap and ignore the size-ratio branch.
                overlap < 0.4 * small
            } else if large > 1.4 * small {
                // Big-size pairs: compare tops, not the tall box's body. A
                // large horizontal gap means a separate column (a display
                // title beside a right-hand field), while a header and its
                // number sit within a few line heights of each other.
                let gap = if x0 > x_extent.1 {
                    x0 - x_extent.1
                } else if x1 < x_extent.0 {
                    x_extent.0 - x1
                } else {
                    0.0
                };
                // Invoice headers: "发票号码：…" sits on the title's baseline
                // even though the 20 pt title and the 9 pt field have very
                // different box heights. Only this label pattern uses the
                // looser horizontal-gap test; a generic size-ratio join would
                // also glue ordinary field rows together.
                let invoice_field = {
                    let text = line.text.trim_start();
                    text.starts_with("发票号码") || text.starts_with("发票代码")
                };
                let top_distance = (range.0 - extent.0).abs();
                let same_row = top_distance <= tolerance
                    || (invoice_field && top_distance <= 1.2 * small && gap <= 4.0 * small);
                !same_row
            } else {
                // Also require the baselines (box bottoms) to line up: a tall
                // merged value box centred on the previous row must not slip
                // in just because its upper half overlaps.
                overlap < 0.5 * small || (range.1 - extent.1).abs() > 0.5 * line_height
            }
        };
        if starts_new {
            bands.push(std::mem::take(&mut band));
            extent = range;
            x_extent = (x0, x1);
            anchor_height = line_height;
        } else if band.is_empty() {
            extent = range;
            x_extent = (x0, x1);
            anchor_height = line_height;
        } else {
            extent = (extent.0.min(range.0), extent.1.max(range.1));
            x_extent = (x_extent.0.min(x0), x_extent.1.max(x1));
        }
        band.push(line);
    }
    if !band.is_empty() {
        bands.push(band);
    }
    bands
}

/// A single CJK glyph, the shape of one cell of a vertical label.
fn is_single_cjk(line: &OcrLine) -> bool {
    let mut chars = line.text.trim().chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) => matches!(
            ch as u32,
            0x3000..=0x303F | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xFF00..=0xFFEF
        ),
        _ => false,
    }
}

/// 行带的整体宽度（min x0 到 max x1）。
fn band_width(band: &[&OcrLine]) -> f32 {
    let x0 = band.iter().map(|line| x_range(line).0).fold(f32::INFINITY, f32::min);
    let x1 = band.iter().map(|line| x_range(line).1).fold(f32::NEG_INFINITY, f32::max);
    (x1 - x0).max(1.0)
}

/// 行带内是否存在远隔格（同 render_band 的 \t 阈值）。
fn band_has_far_cells(band: &[&OcrLine], height: f32) -> bool {
    let mut cells: Vec<&OcrLine> = band.to_vec();
    cells.sort_by(|a, b| cmp(x_range(a).0, x_range(b).0));
    cells.windows(2).any(|pair| x_range(pair[1]).0 - x_range(pair[0]).1 > 1.2 * height)
}

/// One rendered row band with its extent, used for paragraph joining.
struct Row {
    text: String,
    x0: f32,
    x1: f32,
    y0: f32,
    y1: f32,
    /// Cells far apart in the band (a table row / multi-column form row).
    has_tab: bool,
}

/// Renders one column: rows sorted by y, split into row bands, one line per
/// band; wrapped lines of the same paragraph are joined into one line.
fn column_rows(column: &mut [&OcrLine], height: f32, table_mode: bool) -> String {
    let rows: Vec<Row> = band_lines(column, height)
        .into_iter()
        .map(|mut band| render_band(&mut band, height, table_mode))
        .collect();
    if table_mode {
        // 表格页每个行带就是一行数据：竖向重复的窄列（数量/序号）绝不能
        // 按折行续行合并，否则整列会被黏成一行。
        return rows
            .into_iter()
            .map(|row| crate::ocr::assemble::restore_cjk_punct(&row.text))
            .collect::<Vec<_>>()
            .join("\n");
    }
    join_wrapped_rows(rows, height)
}

/// Joins rows that are wrapped continuations of one paragraph.
///
/// A continuation row is flush with the column's left margin and the previous
/// row is a full-width line (justified text only wraps when it reaches the
/// right margin). Short rows (headings, paragraph-final lines, table cells)
/// and bands with far-apart cells are never joined, so forms and tables keep
/// their row structure.
fn join_wrapped_rows(rows: Vec<Row>, height: f32) -> String {
    if rows.is_empty() {
        return String::new();
    }
    // 表单页：多行"标签：值"（标签冒号）或含 	 的表格行。这类页面
    // 每行都是独立字段/条目，**不做段落合并**，否则字段会黏成一行。
    let colon_rows =
        rows.iter().filter(|row| row.text.contains('：') || row.text.contains(':')).count();
    // 表单页：表格式 	 行，或 40% 以上的行是"标签：值"字段
    // （GJB 这类正文页虽有注/列表冒号，但占比只有 ~20%，不会误判）。
    let form_like = rows.iter().any(|row| row.has_tab) || colon_rows * 5 >= rows.len() * 2;
    if form_like {
        return rows
            .into_iter()
            .map(|row| crate::ocr::assemble::restore_cjk_punct(&row.text))
            .collect::<Vec<_>>()
            .join("\n");
    }

    let col_left = rows.iter().map(|row| row.x0).fold(f32::INFINITY, f32::min);
    let col_right = rows.iter().map(|row| row.x1).fold(f32::NEG_INFINITY, f32::max);
    let mut lines: Vec<String> = Vec::new();
    let mut pending: Option<Row> = None;
    for row in rows {
        let Some(mut acc) = pending.take() else {
            pending = Some(row);
            continue;
        };
        let gap = row.y0 - acc.y1;
        let flush = (row.x0 - col_left).abs() <= 0.6 * height;
        // 悬挂缩进：首行带标签（"注2：…"），续行对齐到标签之后。
        let hanging = acc.x0 > col_left + 0.6 * height
            && row.x0 > acc.x0 + 0.6 * height
            && row.x0 - acc.x0 <= 3.0 * height;
        let aligned = flush || hanging;
        let full = acc.x1 >= col_right - 2.0 * height;
        // 续行判据：满行，或行尾是软标点（逗号/顿号）——句子没结束。
        // 句末标点（。；：！？）或没有标点的表单行都不合并。
        // 满行（两端对齐/排到栏宽）一定是续行，哪怕刚好在句号/分号处换行；
        // 行尾软标点（逗号/顿号）同样说明句子没完。
        let continuation = full || ends_soft_punct(&acc.text);
        let joinable = !row.has_tab
            && !acc.has_tab
            && aligned
            && continuation
            && gap <= 1.2 * height
            && marker_role(&acc.text, &row.text) != MarkerRole::Item;
        if joinable {
            join_text(&mut acc.text, &row.text);
            // 判据看"上一行"本身的右缘/底缘，而不是整段的最大值：否则
            // 段末短行会被前面满行抬成"满行"，把下一段并进来。
            acc.x1 = row.x1;
            acc.y1 = row.y1;
            pending = Some(acc);
        } else {
            lines.push(acc.text);
            pending = Some(row);
        }
    }
    if let Some(acc) = pending {
        lines.push(acc.text);
    }
    // 行拼接（含跨列合并）后统一再还原一次：右括号与下一字段分属
    // 不同 OCR 行时（“）： 经手人”），行内还原看不到配对。
    lines
        .into_iter()
        .map(|l| crate::ocr::assemble::restore_cjk_punct(&l))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 行尾是否为"句子还没完"的软标点（逗号、顿号）。
fn ends_soft_punct(text: &str) -> bool {
    let Some(last) = text.trim_end().chars().last() else {
        return false;
    };
    matches!(last, '，' | '、' | ',')
}

/// Format of a line-leading list marker (`a)` / `（1）` / `①`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkerKind {
    None,
    Circled,
    Other,
}

/// Same-page structural role of a marker. Only `Item` blocks a join; `Inline`
/// is a mid-paragraph enumeration and `None` is not a marker at all.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkerRole {
    None,
    Item,
    Inline,
}

/// Format of the list marker at the start of `text`.
fn marker_kind(text: &str) -> MarkerKind {
    let t = text.trim_start();
    let mut chars = t.chars();
    let Some(first) = chars.next() else {
        return MarkerKind::None;
    };
    if first.is_ascii_alphabetic() || first.is_ascii_digit() {
        let rest: String = chars.take(2).collect();
        return if rest.starts_with(')') || rest.starts_with('.') || rest.starts_with('）') {
            MarkerKind::Other
        } else {
            MarkerKind::None
        };
    }
    if matches!(first, '（' | '(') {
        let rest: String = chars.take(4).collect();
        return if rest.contains('）') || rest.contains(')') {
            MarkerKind::Other
        } else {
            MarkerKind::None
        };
    }
    if ('\u{2460}'..='\u{2473}').contains(&first) {
        return MarkerKind::Circled;
    }
    MarkerKind::None
}

/// Role of the marker at the start of `cur`, given the line it would join to.
/// `；①②③` folded to a new line is inline; a real page list item keeps its
/// own line. Without a soft separator before it a circled marker is treated
/// conservatively as an item, preserving the pre-323 behavior.
fn marker_role(prev: &str, cur: &str) -> MarkerRole {
    match marker_kind(cur) {
        MarkerKind::None => MarkerRole::None,
        MarkerKind::Other => MarkerRole::Item,
        MarkerKind::Circled => {
            if ends_soft_boundary(prev) {
                MarkerRole::Inline
            } else {
                MarkerRole::Item
            }
        }
    }
}

/// Line ends on soft punctuation that an enumeration can continue past.
fn ends_soft_boundary(text: &str) -> bool {
    let Some(last) = text.trim_end().chars().last() else {
        return false;
    };
    matches!(
        last,
        '，' | '、' | ',' | '；' | ';' | '：' | ':' | '-' | '\u{2014}' | '\u{2013}'
    )
}

/// Joins two wrapped halves: CJK joins without a space, Latin keeps one.
fn join_text(acc: &mut String, next: &str) {
    let cjk = |c: Option<char>| {
        c.is_some_and(|c| {
            matches!(
                c as u32,
                0x3000..=0x303F | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xFF00..=0xFFEF
            )
        })
    };
    if !cjk(acc.chars().last()) && !cjk(next.chars().next()) {
        acc.push(' ');
    }
    acc.push_str(next);
}

/// Renders one row band left to right, `\t` between far-apart cells.
fn render_band(band: &mut [&OcrLine], height: f32, table_mode: bool) -> Row {
    band.sort_by(|a, b| cmp(x0(a), x0(b)));

    let mut row = String::new();
    let mut has_tab = false;
    let mut previous_x1: Option<f32> = None;
    for line in band.iter() {
        if let Some(previous) = previous_x1 {
            let (x0, _) = x_range(line);
            // 表格模式下列间隙按 1.2 倍行高切（有线表格的列间隙只有
            // 1.5-2 倍行高，4 倍是给多栏表单的）；正文模式维持 4 倍。
            let tab_gap = if table_mode { 1.2 } else { 4.0 } * height;
            let separator = if x0 - previous > tab_gap {
                has_tab = true;
                '\t'
            } else {
                ' '
            };
            row.push(separator);
        }
        row.push_str(&crate::ocr::assemble::normalize_for(line.source, &line.text));
        previous_x1 = Some(x_range(line).1);
    }
    // 括号与文字常分属两个 OCR 行对象，行内还原时配对信息不足；带拼接
    // 完整行后再还原一次（“( 一）” → “（一）”并去空格）。
    let row = crate::ocr::assemble::restore_cjk_punct(&row);
    let (x0, x1) = min_max(band.iter().flat_map(|line| [x_range(line).0, x_range(line).1]));
    let (y0, y1) = min_max(band.iter().flat_map(|line| [y_range(line).0, y_range(line).1]));
    Row { text: row, x0, x1, y0, y1, has_tab }
}

/// Median line height, floored at 1.0 so a page of degenerate quads still
/// produces finite thresholds.
fn median_height(lines: &[&OcrLine]) -> f32 {
    let mut heights: Vec<f32> = lines
        .iter()
        .map(|line| {
            let (y0, y1) = y_range(line);
            y1 - y0
        })
        .collect();
    heights.sort_by(|a, b| cmp(*a, *b));
    let count = heights.len();
    let median = if count % 2 == 1 {
        heights[count / 2]
    } else {
        0.5 * (heights[count / 2 - 1] + heights[count / 2])
    };
    median.max(1.0)
}

/// Horizontal extent of a quad.
fn x_range(line: &OcrLine) -> (f32, f32) {
    min_max(line.quad.iter().map(|point| point[0]))
}

/// Vertical extent of a quad.
fn y_range(line: &OcrLine) -> (f32, f32) {
    min_max(line.quad.iter().map(|point| point[1]))
}

/// Left edge of a quad.
fn x0(line: &OcrLine) -> f32 {
    x_range(line).0
}

/// Horizontal center of a quad.
fn center_x(line: &OcrLine) -> f32 {
    let sum: f32 = line.quad.iter().map(|point| point[0]).sum();
    sum / line.quad.len() as f32
}

/// Minimum and maximum of an iterator of coordinates.
fn min_max(values: impl Iterator<Item = f32>) -> (f32, f32) {
    let mut min = f32::INFINITY;
    let mut max = f32::NEG_INFINITY;
    for value in values {
        min = min.min(value);
        max = max.max(value);
    }
    (min, max)
}

/// Total order for pixel coordinates; NaN sorts as equal.
fn cmp(a: f32, b: f32) -> Ordering {
    a.partial_cmp(&b).unwrap_or(Ordering::Equal)
}

#[cfg(test)]
mod tests {
    #[test]
    fn paren_list_line_passes_through_normalize() {
        let line = crate::ocr::OcrLine {
            text: "( 一）接受渔业执法检查时出示；".into(),
            confidence: 0.99,
            quad: [[20.0, 100.0], [200.0, 100.0], [200.0, 112.0], [20.0, 112.0]],
            size: None,
            source: crate::layout::TextSource::Ocr,
            fill_color: None,
            alpha: None,
        };
        let md = to_markdown(&[line], 210.0, 297.0);
        println!(" paren-out={md:?}");
        assert!(md.contains("（一）"), "paren not restored: {md}");
    }

    use super::*;
    use crate::ocr::OcrLine;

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

    #[test]
    fn vertical_label_stays_on_its_field_row() {
        // Invoice form: 销/售/方 are one glyph each, box tops wobble, but the
        // baselines line up with the fields on their right. Banding by top
        // edge used to emit 售 and 方 on rows of their own.
        let lines = vec![
            line("销", 15.0, 84.0, 24.0, 93.0),
            line("纳税人识别号：91320115MA202UKD7X", 38.0, 80.0, 150.0, 89.0),
            line("售", 15.0, 99.0, 24.0, 108.0),
            line("地址、电话：兰溪市丹溪大道1055号", 38.0, 95.0, 180.0, 104.0),
            line("方", 15.0, 114.0, 24.0, 123.0),
            line("开户行及账号：中国邮政储蓄银行兰溪分行", 38.0, 110.0, 180.0, 119.0),
        ];
        let md = to_markdown(&lines, 210.0, 297.0);
        for (label, field) in [("销", "纳税人识别号"), ("售", "地址、电话"), ("方", "开户行及账号")]
        {
            assert!(
                md.lines().any(|row| row.contains(label) && row.contains(field)),
                "{label} not on the {field} row: {md:?}"
            );
        }
    }

    fn layout(lines: Vec<OcrLine>) -> String {
        to_markdown(&lines, 100.0, 200.0)
    }

    #[test]
    fn wrapped_lines_of_one_paragraph_join() {
        let md = layout(vec![
            line(
                "组织应确定与其宗旨和战略方向相关并影响其实现质量管理体系预期结果的能力的各种外部和",
                10.0,
                10.0,
                90.0,
                14.0,
            ),
            line("内部因素。", 10.0, 15.0, 40.0, 19.0),
        ]);
        assert_eq!(
            md,
            "组织应确定与其宗旨和战略方向相关并影响其实现质量管理体系预期结果的能力的各种外部和内部因素。\n"
        );
    }

    #[test]
    fn sentence_end_breaks_paragraph() {
        let md = layout(vec![
            line("第一段结束。", 10.0, 10.0, 30.0, 14.0),
            // 块式排版的段间距（明显大于行距）由 gap 判据断开。
            line("第二段开始。", 10.0, 20.0, 30.0, 24.0),
        ]);
        assert!(md.contains("第一段结束。\n第二段开始。"), "{md:?}");
    }

    #[test]
    fn hanging_indent_continuation_joins() {
        let md = layout(vec![
            line("前一段正文。", 10.0, 5.0, 30.0, 9.0),
            line(
                "注2：考虑来自于国际、国内、地区和当地的各种法律法规、技术、竞争、市场、文化、社会和经济环境的因素，",
                20.0,
                10.0,
                90.0,
                14.0,
            ),
            line("有助于理解外部环境。", 30.0, 15.0, 60.0, 19.0),
        ]);
        assert!(!md.contains("因素，\n"), "hanging continuation not joined: {md:?}");
    }

    #[test]
    fn table_rows_with_tabs_never_join() {
        let md = layout(vec![
            line("名称", 10.0, 10.0, 20.0, 14.0),
            line("北太平庄中压线改造", 50.0, 10.0, 90.0, 14.0),
            line("位置", 10.0, 15.0, 20.0, 19.0),
            line("花园路", 50.0, 15.0, 70.0, 19.0),
        ]);
        let rows: Vec<&str> = md.lines().collect();
        assert_eq!(rows.len(), 2, "table rows must stay separate: {md}");
        assert!(rows[0].contains('\t') && rows[1].contains('\t'), "{md}");
    }

    // 14pt real_table 实测：det 把"标签+内容"并成一条长行后，table_page 的
    // 窄格均值判据失效；单元格 padding 缝（10.5pt < 行高 19.6pt）曾被当作
    // 栏缝，右列"数量 1 3 90 1"被整列搬到页尾并黏成一行。
    #[test]
    fn table_cell_seam_is_not_a_column_gutter() {
        let lines = vec![
            line("项目内容", 69.0, 198.4, 135.5, 252.8),
            line("数量", 299.9, 198.4, 327.9, 252.8),
            line("名称北太平庄中压线改造", 69.0, 298.4, 233.5, 352.8),
            line("1", 299.9, 298.4, 306.5, 352.8),
            line("位置花园路、马甸东路", 69.0, 396.3, 219.5, 450.7),
            line("3", 299.9, 396.3, 306.5, 450.7),
            line("期限90天", 69.0, 496.3, 138.1, 550.7),
            line("90", 299.9, 496.3, 313.1, 550.7),
            line("单位北京市燃气集团有限责任公司", 69.0, 594.2, 289.4, 648.6),
            line("1", 299.9, 594.2, 306.5, 648.6),
        ];
        let md = to_markdown(&lines, 1653.0, 2339.0);
        let rows: Vec<&str> = md.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(rows.len(), 5, "table rows must not split/merge:\n{md}");
        assert!(rows[0].contains("项目内容") && rows[0].contains("数量"), "{md}");
        for (row, cell) in [("名称", "1"), ("位置", "3"), ("期限", "90"), ("单位", "1")] {
            let l = rows
                .iter()
                .find(|l| l.contains(row))
                .unwrap_or_else(|| panic!("{row} missing:\n{md}"));
            assert!(l.trim_end().ends_with(cell), "{row} 行缺尾格 {cell}: {l}\n{md}");
        }
    }

    // real_table.pdf（anydoc-ocr golden 样本）实测 det 输出：全页有线表格被
    // text_layout 当流式文本处理，右列（合计）被拆丢。守修复行为。
    #[test]
    fn real_table_rows_keep_all_columns() {
        let lines = vec![
            line("月度销售统计表", 78.0, 68.0, 364.0, 117.0),
            line("月份", 85.0, 159.0, 190.0, 230.0),
            line("产品A", 305.0, 161.0, 438.0, 228.0),
            line("产品B", 526.0, 159.0, 659.0, 230.0),
            line("产品C", 746.0, 161.0, 877.0, 228.0),
            line("合计", 970.0, 159.0, 1071.0, 232.0),
            line("一月", 90.0, 278.0, 179.0, 342.0),
            line("120", 308.0, 281.0, 386.0, 338.0),
            line("340", 528.0, 281.0, 608.0, 340.0),
            line("210", 750.0, 281.0, 827.0, 340.0),
            line("670", 971.0, 285.0, 1045.0, 340.0),
            line("二月", 90.0, 482.0, 175.0, 539.0),
            line("150", 308.0, 482.0, 386.0, 539.0),
            line("300", 530.0, 482.0, 608.0, 539.0),
            line("240", 748.0, 482.0, 827.0, 541.0),
            line("690", 970.0, 482.0, 1049.0, 539.0),
            line("三月", 89.0, 682.0, 175.0, 738.0),
            line("180", 310.0, 685.0, 384.0, 734.0),
            line("280", 530.0, 685.0, 606.0, 736.0),
            line("260", 750.0, 685.0, 825.0, 736.0),
            line("720", 970.0, 682.0, 1049.0, 738.0),
            line("四月", 92.0, 882.0, 177.0, 941.0),
            line("160", 312.0, 886.0, 384.0, 937.0),
            line("330", 532.0, 886.0, 606.0, 937.0),
            line("230", 752.0, 886.0, 825.0, 937.0),
            line("720", 973.0, 886.0, 1047.0, 935.0),
            line("五月", 90.0, 1083.0, 175.0, 1140.0),
            line("200", 308.0, 1083.0, 386.0, 1140.0),
            line("310", 532.0, 1085.0, 604.0, 1136.0),
            line("250", 750.0, 1083.0, 827.0, 1140.0),
            line("760", 970.0, 1083.0, 1049.0, 1140.0),
            line("六月", 85.0, 1279.0, 177.0, 1341.0),
            line("220", 308.0, 1283.0, 386.0, 1339.0),
            line("290", 528.0, 1283.0, 606.0, 1339.0),
            line("270", 752.0, 1283.0, 825.0, 1341.0),
            line("780", 968.0, 1283.0, 1049.0, 1339.0),
        ];
        // det 实际输出顺序是 NMS 序不是阅读序；打乱后必须仍按行带渲染。
        let mut shuffled = lines.clone();
        shuffled.reverse();
        for md in [to_markdown(&lines, 1240.0, 1754.0), to_markdown(&shuffled, 1240.0, 1754.0)] {
            assert_table_rows(&md);
        }
    }

    fn assert_table_rows(md: &str) {
        // 每个月份行必须带上自己的合计值；表头带"合计"。
        for (row, total) in [
            ("一月", "670"),
            ("二月", "690"),
            ("三月", "720"),
            ("四月", "720"),
            ("五月", "760"),
            ("六月", "780"),
        ] {
            let row_line = md
                .lines()
                .find(|l| l.contains(row))
                .unwrap_or_else(|| panic!("{row} missing in:\n{md}"));
            assert!(row_line.contains(total), "{row} 行缺合计 {total}: {row_line}");
        }
        assert!(md.contains("合计"), "表头缺合计列:\n{md}");
        // 表头行带必须完整收齐 5 格，行带不得拦腰截断。
        let header = md.lines().find(|l| l.contains("合计")).unwrap_or_default();
        assert!(
            header.contains("产品A")
                && header.contains("产品B")
                && header.contains("产品C")
                && header.contains("月份"),
            "表头行带不完整: {header}"
        );
        // 拆行 remnants 不允许：单独成行的纯数字
        for l in md.lines() {
            let t = l.trim();
            assert!(
                !(t.len() <= 4 && t.chars().all(|c| c.is_ascii_digit())),
                "纯数字独行: {t}\nmd:\n{md}"
            );
        }
    }

    #[test]
    fn gutterless_form_page_keeps_label_value_rows() {
        // testPathClip.ofd: a wide title crosses the middle, so no gutter is
        // found; the page is still a form and must not fall into the prose
        // pipeline, which would glue the label/value rows into paragraphs.
        let lines = vec![
            line("中华人民共和国采矿许可证", 10.0, 45.0, 240.0, 60.0),
            line("名称", 10.0, 70.0, 60.0, 80.0),
            line("某某矿业有限公司", 150.0, 70.0, 220.0, 80.0),
            line("地址", 10.0, 95.0, 60.0, 105.0),
            line("某某省某某市", 150.0, 95.0, 220.0, 105.0),
            line("期限", 10.0, 120.0, 60.0, 130.0),
            line("2022 至 2025", 150.0, 120.0, 220.0, 130.0),
        ];
        let md = to_markdown(&lines, 250.0, 200.0);
        assert!(md.contains("名称\t某某矿业有限公司"), "row not kept: {md:?}");
        assert!(md.lines().count() <= 5, "form split into paragraphs: {md:?}");
    }

    #[test]
    fn same_baseline_title_and_tall_value_band_by_size() {
        // SignScaleError.ofd: the 6.8 mm invoice title shares its baseline
        // with the 3 mm date field; top edges line up, so they are one row.
        // zsbk.ofd: the display title's top sits a line above the right-hand
        // field that happens to end on the same baseline, so it is not.
        let title = line("浙江增值税电子普通发票", 67.0, 53.8, 141.8, 73.1);
        let date = line("开票日期：2022年09月01日", 147.0, 56.6, 190.0, 65.2);
        let mut all = vec![&title, &date];
        let bands = band_lines(&all, 8.5);
        assert!(bands.iter().any(|band| band.len() == 2), "title/date split: {bands:?}");

        let display = line("建筑工程施工许可证", 110.0, 434.8, 317.0, 460.7);
        let field = line("建设规模", 450.6, 450.7, 500.0, 460.7);
        all = vec![&display, &field];
        let bands = band_lines(&all, 10.0);
        assert!(
            bands.iter().all(|band| band.len() == 1),
            "display title joined the field row: {bands:?}"
        );
    }

    #[test]
    fn invoice_number_joins_the_title_row() {
        // F3 2024数电专票-福昕.ofd: the 20 pt title and the 9 pt 发票号码
        // field share a baseline but their box heights differ by >2x.
        let title = line("电子发票（增值税专用发票）", 158.0, 19.9, 414.0, 39.9);
        let number = line("发票号码：24112000000048542163", 436.0, 30.4, 589.0, 39.7);
        let bands = band_lines(&[&title, &number], 9.0);
        assert_eq!(bands.len(), 1, "invoice number split from title: {bands:?}");

        // The looser gap test is limited to the invoice-number field; another
        // field on the same baseline keeps its own row.
        let date = line("开票日期：2024年05月28日", 436.0, 47.4, 589.0, 56.8);
        assert_eq!(band_lines(&[&title, &date], 9.0).len(), 2);
        let field = line("项目名称", 436.0, 30.4, 520.0, 39.7);
        assert_eq!(band_lines(&[&title, &field], 9.0).len(), 2);
    }

    #[test]
    fn hidden_watermark_keeps_a_borderless_form_on_its_row_bands() {
        // item 88 F1 (img3-form-watermark): a borderless two-column form whose
        // 45-degree watermark crosses the gutter. The assembler removes the
        // watermark as furniture; if it is also removed from the page geometry,
        // the gutter is found and the form is emitted as two columns instead of
        // row bands. Coordinates are the P20 recognition of that fixture.
        let visible = vec![
            line("费用报销单", 382.2, 83.7, 615.9, 135.0),
            line("报销人：张三", 104.8, 245.7, 290.6, 283.1),
            line("部门：财务部", 536.4, 245.7, 722.1, 283.1),
            line("日期：2026年12月17日", 109.6, 331.5, 424.7, 368.2),
            line("单据号：BX-2026-1217", 536.2, 327.4, 851.7, 368.2),
            line("金额：￥1,280.00", 105.9, 412.1, 352.2, 453.7),
            line("用途：差旅费", 534.5, 412.3, 716.4, 451.6),
            line("审批：李四", 104.8, 500.3, 259.4, 538.0),
            line("状态", 534.5, 500.3, 608.1, 537.9),
        ];
        let watermark = line("财务专用严禁复制", 298.8, 556.0, 942.4, 1199.2);

        // Control: with the watermark deleted before classification the page
        // splits into columns, left column first.
        let split = to_markdown(&visible, 1000.0, 1400.0);
        assert!(split.starts_with("报销人：张三\n日期"), "{split:?}");

        // Hiding it must not change the page shape: row bands with tabs, and no
        // watermark text in the output.
        let md = to_markdown_ignoring(&visible, std::slice::from_ref(&watermark), 1000.0, 1400.0);
        assert!(!md.contains("财务专用"), "{md:?}");
        assert!(md.contains("报销人：张三\t部门：财务部"), "{md:?}");
        assert!(md.contains("金额：￥1,280.00\t用途：差旅费"), "{md:?}");
        assert!(md.contains("审批：李四\t状态"), "{md:?}");
        assert_eq!(md.lines().filter(|row| !row.trim().is_empty()).count(), 5, "{md:?}");
    }

    #[test]
    fn tall_value_box_does_not_bridge_the_rows_above() {
        // draw_param_ref.ofd: the 12 pt 纳税人识别号 value box overlaps the
        // row above once a 9 pt note label widens the band extent; the anchor
        // box keeps the two rows apart.
        let name = line("称：ukey测试", 38.3, 296.6, 150.0, 306.5);
        let note = line("备", 120.3, 304.7, 129.3, 313.7);
        let tax = line("纳税人识别号：91110101202001201", 38.3, 306.8, 224.2, 320.4);
        let all = vec![&name, &note, &tax];
        let bands = band_lines(&all, 9.0);
        assert!(
            bands.iter().all(|band| !(band.contains(&&name) && band.contains(&&tax))),
            "value box bridged rows: {bands:?}"
        );
    }
}
