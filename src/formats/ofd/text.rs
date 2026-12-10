//! Text extraction and reading-order reconstruction for OFD pages.
//!
//! Coordinates follow GB/T 33190 §8.5 and §11.3: every `TextCode` X/Y is a
//! glyph origin in the *text object's* coordinate system, whose origin is the
//! `Boundary` corner selected by `CharDirection` (0° top-left, 90° top-right,
//! 180° bottom-right, 270° bottom-left). The object's optional `CTM` maps that
//! local space onto the page, and `DeltaX`/`DeltaY` (with the `g <count>
//! <value>` repeat syntax) advance glyphs inside one `TextCode`.
//!
//! This is what makes text-type OFDs line up with their rendered pages:
//! producers commonly emit `X="0" Y="…"` and rely on `Boundary`; treating the
//! codes as absolute page coordinates parks every object in the top-left
//! corner.

use ofdsdk::schemas::page::TextObject;

use crate::model::{Block, Inline, Style};

/// A 2D affine transform in OFD `CTM` order: `(a b c d e f)` maps
/// `(x, y)` to `(a*x + c*y + e, b*x + d*y + f)`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Affine {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
}

impl Affine {
    pub(crate) const IDENTITY: Affine = Affine { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: 0.0, f: 0.0 };

    /// Parses an `StArray` holding six numbers; anything else is rejected.
    fn parse(raw: &str) -> Option<Self> {
        let mut it = raw.split_ascii_whitespace().map(|v| v.parse::<f64>().ok());
        let mut v = [0.0f64; 6];
        for slot in &mut v {
            *slot = it.next().flatten()?;
        }
        Some(Affine { a: v[0], b: v[1], c: v[2], d: v[3], e: v[4], f: v[5] })
    }

    fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        (self.a * x + self.c * y + self.e, self.b * x + self.d * y + self.f)
    }

    /// Applies only the linear part: used for direction and size, not position.
    fn apply_vector(&self, x: f64, y: f64) -> (f64, f64) {
        (self.a * x + self.c * y, self.b * x + self.d * y)
    }

    /// Composition: the result applies `inner` first, then `self`.
    fn compose(&self, inner: &Affine) -> Affine {
        Affine {
            a: self.a * inner.a + self.c * inner.b,
            b: self.b * inner.a + self.d * inner.b,
            c: self.a * inner.c + self.c * inner.d,
            d: self.b * inner.c + self.d * inner.d,
            e: self.a * inner.e + self.c * inner.f + self.e,
            f: self.b * inner.e + self.d * inner.f + self.f,
        }
    }

    /// Average of the two axis scale factors, the same measure ofdrw uses for
    /// font size (`hypot(a,b)` and `hypot(c,d)`).
    fn scale(&self) -> f64 {
        let sx = self.a.hypot(self.b);
        let sy = self.c.hypot(self.d);
        ((sx + sy) / 2.0).max(1e-9)
    }
}

/// Parent coordinate frame: page space origin plus an optional composite
/// transform. A point `p` in the object's space lands at
/// `offset + anchor + ctm * p`.
pub(crate) struct Frame {
    offset: (f64, f64),
    anchor: (f64, f64),
    ctm: Affine,
}

impl Frame {
    /// The page's own frame: physical-box origin, identity transform.
    pub(crate) fn page(offset: (f64, f64)) -> Self {
        Frame { offset, anchor: (0.0, 0.0), ctm: Affine::IDENTITY }
    }

    /// Frame of a `CompositeObject`: its boundary corner is the anchor of the
    /// child content, and its CTM maps child coordinates into the parent.
    pub(crate) fn composite(&self, boundary: &str, ctm: Option<&str>) -> Option<Self> {
        let (bx, by, _, _) = parse_boundary(boundary)?;
        let inner = ctm.and_then(Affine::parse).unwrap_or(Affine::IDENTITY);
        let (ax, ay) = self.ctm.apply(bx, by);
        Some(Frame {
            offset: self.offset,
            anchor: (self.anchor.0 + ax, self.anchor.1 + ay),
            ctm: self.ctm.compose(&inner),
        })
    }

    /// Projects a `Boundary` box's four corners to page millimetres, in the
    /// TL/TR/BR/BL order OCR quads use.
    pub(crate) fn project_quad(&self, boundary: &str) -> Option<[[f64; 2]; 4]> {
        let (x, y, w, h) = parse_boundary(boundary)?;
        let point = |x: f64, y: f64| {
            let (px, py) = self.project(x, y);
            [px, py]
        };
        Some([point(x, y), point(x + w, y), point(x + w, y + h), point(x, y + h)])
    }

    fn project(&self, x: f64, y: f64) -> (f64, f64) {
        let (px, py) = self.ctm.apply(x, y);
        (self.offset.0 + self.anchor.0 + px, self.offset.1 + self.anchor.1 + py)
    }
}

/// A positioned text run on the page, in page millimetres, origin top-left.
#[derive(Clone)]
pub(crate) struct PosBox {
    /// Glyph origin (left end of the baseline).
    pub(crate) x: f64,
    pub(crate) y: f64,
    /// Nominal line height in page space.
    pub(crate) line_h: f64,
    /// Unit advance direction of the run in page space.
    pub(crate) dir_x: f64,
    pub(crate) dir_y: f64,
    /// Estimated advance width in page millimetres (used to keep unrelated
    /// columns on almost the same baseline from fusing into one line).
    pub(crate) w: f64,
    pub(crate) text: String,
}

/// Decode a `TextCode` payload per GB/T 33190 §7.4.9.
///
/// Two encodings are unescaped first: `\` + 4 hex digits (the OFD escape for
/// characters outside the XML range, e.g. `\000c` for the glyph/chars
/// separator) — XML entities like `&#x0C;` are illegal in XML 1.0 and never
/// appear. Then the payload is split on 0x0C: even segments are glyph
/// indices and odd segments are the real characters.
fn decode_text_code(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let hex: String = (0..4).filter_map(|_| chars.next()).collect();
            if hex.len() == 4
                && let Ok(cp) = u32::from_str_radix(&hex, 16)
                && let Some(ch) = char::from_u32(cp)
            {
                out.push(ch);
            } else {
                // Not a valid escape: keep it verbatim.
                out.push('\\');
                out.push_str(&hex);
            }
        } else {
            out.push(c);
        }
    }

    let segs: Vec<&str> = out.split('\u{0C}').collect();
    let text = if segs.len() == 1 {
        // No glyph/chars interleaving: the whole payload is the text.
        segs[0].to_string()
    } else {
        segs.into_iter()
            .enumerate()
            .filter_map(|(i, seg)| (i % 2 == 1).then_some(seg))
            .collect::<Vec<_>>()
            .concat()
    };

    text.replace('\u{3000}', " ").trim().to_string()
}

/// Expands a `DeltaX`/`DeltaY` queue, including the `g <count> <value>` form.
fn parse_deltas(raw: Option<&str>) -> Vec<f64> {
    let Some(raw) = raw else { return Vec::new() };
    let tokens: Vec<&str> = raw.split_ascii_whitespace().collect();
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i] == "g" {
            let Some(count) = tokens.get(i + 1).and_then(|t| t.parse::<usize>().ok()) else {
                break;
            };
            let Some(value) = tokens.get(i + 2).and_then(|t| t.parse::<f64>().ok()) else {
                break;
            };
            out.extend(std::iter::repeat_n(value, count));
            i += 3;
        } else {
            match tokens[i].parse::<f64>() {
                Ok(value) => out.push(value),
                Err(_) => return out,
            }
            i += 1;
        }
    }
    out
}

/// Offset of character `index` (0-based) from the previous character.
///
/// Table 46: the queue holds inter-character offsets; when it is shorter than
/// the text, the last value continues (`Δ` tail increment).
fn delta_at(values: &[f64], index: usize) -> f64 {
    if index == 0 || values.is_empty() {
        return 0.0;
    }
    let pos = index - 1;
    values[pos.min(values.len() - 1)]
}

/// Physical page box `(x, y, width, height)`; `None` when the page inherits
/// its area from a template.
pub(crate) fn page_box(page: &ofdsdk::schemas::page::Page) -> Option<(f64, f64, f64, f64)> {
    page.area.as_ref().and_then(|area| parse_boundary(&area.physical_box))
}

/// Parses a `Boundary`/`PhysicalBox` (`x y width height`) string.
pub(crate) fn parse_box(raw: &str) -> Option<(f64, f64, f64, f64)> {
    parse_boundary(raw)
}

/// Parses a `Boundary` (`x y width height`) string.
fn parse_boundary(raw: &str) -> Option<(f64, f64, f64, f64)> {
    let mut it = raw.split_ascii_whitespace().map(|v| v.parse::<f64>().ok());
    Some((it.next()??, it.next()??, it.next()??, it.next()??))
}

/// Collect the text of one `TextObject` into positioned runs.
///
/// `frame` maps the object's parent space to the page (page origin for page
/// objects, the composite transform inside a `CompositeObject`). Splitting a
/// `TextCode` into runs at large `DeltaY` jumps is what recovers the lines of
/// multi-line codes (common in invoices), which would otherwise collapse into
/// one long string.
pub(crate) fn collect_text_object(t: &TextObject, frame: &Frame, boxes: &mut Vec<PosBox>) {
    if t.visible == Some(false) {
        return;
    }
    let Some((bx, by, bw, bh)) = parse_boundary(&t.boundary) else {
        return;
    };
    let ctm = t.ctm.as_deref().and_then(Affine::parse).unwrap_or(Affine::IDENTITY);

    // CharDirection picks the boundary corner that (0, 0) of the text code
    // refers to; the glyph stream then extends from that corner.
    let (origin_x, origin_y) = match t.char_direction.unwrap_or(0).rem_euclid(360) {
        90 => (bx + bw, by),
        180 => (bx + bw, by + bh),
        270 => (bx, by + bh),
        _ => (bx, by),
    };

    let text_scale = t.size.max(0.0);
    let page_line_h = (text_scale * ctm.scale() * frame.ctm.scale()).max(0.5);

    let mut prev_x = 0.0;
    let mut prev_y = 0.0;
    for tc in &t.text_code {
        // Table 46: a missing X/Y inherits the previous TextCode's value.
        let code_x = tc.x.unwrap_or(prev_x);
        let code_y = tc.y.unwrap_or(prev_y);
        prev_x = code_x;
        prev_y = code_y;

        let text = decode_text_code(&tc.xml_value);
        if text.is_empty() {
            continue;
        }
        let dxs = parse_deltas(tc.delta_x.as_deref());
        let dys = parse_deltas(tc.delta_y.as_deref());
        let dir = code_direction(&dxs, &dys, &ctm);

        // Walk the glyph stream in object space, splitting at line jumps.
        let mut pos = (code_x, code_y);
        let mut run_start = pos;
        let mut run = String::new();
        let mut run_end = pos;
        for (i, ch) in text.chars().enumerate() {
            // U+00A4 is the OFD placeholder sign; it carries no Unicode.
            if ch == '\u{00A4}' {
                continue;
            }
            if i > 0 {
                let step_x = delta_at(&dxs, i);
                let step_y = delta_at(&dys, i);
                let next = (pos.0 + step_x, pos.1 + step_y);
                if text_scale > 0.0 && step_y.abs() > text_scale * 0.6 {
                    push_run(
                        run_start,
                        &run,
                        run_width(run_start, run_end, text_scale, run.chars().count()),
                        origin_x,
                        origin_y,
                        &ctm,
                        dir,
                        page_line_h,
                        frame,
                        boxes,
                    );
                    run.clear();
                    run_start = next;
                }
                pos = next;
                run_end = next;
            }
            run.push(ch);
        }
        if !run.is_empty() {
            push_run(
                run_start,
                &run,
                run_width(run_start, run_end, text_scale, run.chars().count()),
                origin_x,
                origin_y,
                &ctm,
                dir,
                page_line_h,
                frame,
                boxes,
            );
        }
    }
}

/// Direction of a text code's glyph advance, in page space.
///
/// Most codes advance horizontally, but `DeltaY`-only codes (vertical labels
/// like 购买方/密码区) advance down the page. Comparing the mean absolute step
/// per axis tells them apart without needing a font: a wrapped multi-line code
/// still has far larger Δx than Δy.
fn code_direction(dxs: &[f64], dys: &[f64], ctm: &Affine) -> (f64, f64) {
    let mean = |values: &[f64]| {
        if values.is_empty() {
            0.0
        } else {
            values.iter().map(|v| v.abs()).sum::<f64>() / values.len() as f64
        }
    };
    // `f64::sum()` of an empty iterator is -0.0, whose signum is -1 — never
    // let an absent queue flip the direction. Absent/symmetric steps mean the
    // ordinary left-to-right (or top-to-bottom) flow.
    let sign = |sum: f64| if sum.abs() < 1e-12 { 1.0 } else { sum.signum() };
    let (vx, vy) = if mean(dxs) >= mean(dys) {
        (sign(dxs.iter().sum()), 0.0)
    } else {
        (0.0, sign(dys.iter().sum()))
    };
    let (px, py) = ctm.apply_vector(vx, vy);
    let len = px.hypot(py);
    if len > 1e-9 { (px / len, py / len) } else { (1.0, 0.0) }
}

/// Emits one run, mapping the object-space origin through the object CTM.
///
/// The boundary corner is the anchor of the transform (ofdrw's model: the
/// object CTM only moves glyph offsets, the anchor stays on the boundary).
#[allow(clippy::too_many_arguments)]
fn push_run(
    run_start: (f64, f64),
    text: &str,
    width_obj: f64,
    origin_x: f64,
    origin_y: f64,
    ctm: &Affine,
    dir: (f64, f64),
    page_line_h: f64,
    frame: &Frame,
    boxes: &mut Vec<PosBox>,
) {
    let (rx, ry) = ctm.apply(run_start.0, run_start.1);
    let (x, y) = frame.project(origin_x + rx, origin_y + ry);
    let (dx, dy) = frame.ctm.apply_vector(dir.0, dir.1);
    let dir_len = dx.hypot(dy);
    let (dir_x, dir_y) = if dir_len > 1e-9 { (dx / dir_len, dy / dir_len) } else { (1.0, 0.0) };
    // A rotated object's advance may be mostly vertical; the horizontal
    // extent then comes from the other axis, which the caller already folded
    // into `width_obj` as an absolute length.
    let (wx, _) = frame.ctm.apply_vector(ctm.apply_vector(width_obj, 0.0).0, 0.0);
    let w = wx.abs().max(page_line_h * 0.3);
    boxes.push(PosBox { x, y, line_h: page_line_h, dir_x, dir_y, w, text: text.to_string() });
}

/// Estimated advance width of a run, in object space.
///
/// With deltas the distance between the first and last glyph origin is known;
/// add one glyph step (≈0.5 em) for the last glyph. Without deltas fall back to
/// a CJK-wide estimate (one em per character).
fn run_width(start: (f64, f64), end: (f64, f64), size: f64, chars: usize) -> f64 {
    let span = (end.0 - start.0).abs();
    if span > 0.0 {
        span + size * 0.5
    } else {
        // No deltas: the producer relies on glyph advances, which we do not
        // have without a font. A CJK-wide em per character is the closest
        // usable bound (and deliberately an over-estimate).
        size * chars.max(1) as f64
    }
}

/// A visual line: runs sharing a baseline, sorted along the reading direction.
struct Line {
    x0: f64,
    x1: f64,
    y: f64,
    h: f64,
    text: String,
}

/// Merge collected boxes into paragraphs in reading order.
///
/// Horizontal runs are grouped by baseline and sorted by X; vertical runs are
/// grouped by column and sorted along their advance direction. Runs whose
/// advance is vertical (most often whole-page rotation or margin labels) are
/// emitted after the horizontal flow, in column order.
pub(crate) fn finish_paragraphs(mut boxes: Vec<PosBox>, page_height: f64, blocks: &mut Vec<Block>) {
    if boxes.is_empty() {
        return;
    }
    boxes.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal));

    let mut horizontal = Vec::new();
    let mut vertical = Vec::new();
    for b in boxes {
        if b.dir_x.abs() >= b.dir_y.abs() {
            horizontal.push(b);
        } else {
            vertical.push(b);
        }
    }
    let drop_folios = std::env::var("ANYDOC_KEEP_FOLIOS").is_err();

    let mut paragraphs: Vec<String> = Vec::new();
    // Form-like pages (invoices, tables) carry many short lines; merging them
    // into paragraphs destroys the row structure. Prose pages have long lines
    // and benefit from the gap/indent rules in `merge_paragraphs`.
    let form_like = {
        let lines = group_lines(horizontal.clone());
        let mut lengths: Vec<usize> = lines.iter().map(|l| l.text.chars().count()).collect();
        lengths.sort_unstable();
        // 稀疏页（页尾只剩几行续文、落款、日期）行数少，中位数没有判别力，
        // 不能因此当表格页逐行输出。
        let enough_lines = lines.len() >= 8;
        let short = enough_lines
            && lengths.get(lengths.len() / 2).is_some_and(|&len| len < 12);
        // Forms label their fields ("名称：", "纳税人识别号："). Prose rarely
        // uses a full-width colon, so three of them mark a form page.
        let labelled = enough_lines && lines.iter().filter(|l| l.text.contains('：')).count() >= 3;
        short || labelled
    };
    if form_like {
        for line in filter_folio_lines(group_lines(horizontal), page_height, drop_folios) {
            paragraphs.push(line.text);
        }
    } else {
        // Prose pages can be multi-column (brochures, newspapers). Reading a
        // two-column page row by row interleaves the columns, so split at the
        // gutter first and read each column top-to-bottom.
        //
        // 假列沟防护：逐字排版的页面（真公文常见，一个 TextObject 只有
        // 一两个字）在 runs 上做 gutter 检测时，行内字距会被当成列沟，
        // 把一行拦腰切成两"列"，丢掉右半的文本。先把 runs 合并成行，
        // 只在行的左缘呈现双峰（两套左边距）时才信任列切分：真双栏
        // 每列的行有稳定的左缘，单栏逐字页的行左缘只有一个位置。
        let coarse_lines = group_lines(horizontal.clone());
        let left_edges: Vec<f64> = coarse_lines.iter().map(|l| l.x0).collect();
        let two_margin = has_two_margins(&left_edges);
        if two_margin {
            for column in split_columns(horizontal, 0, page_height) {
                merge_paragraphs(
                    filter_folio_lines(group_lines(column), page_height, drop_folios),
                    &mut paragraphs,
                );
            }
        } else {
            // 单栏页：行合并只在 runs 间做，不做列切分。group_lines 的
            // 行合并条件对逐字对象过于苛刻（dy>0.2mm 的同 baseline 字
            // 会被拆开），这里放宽为按行基线聚类：一行内 dy 与行距相比
            // 微小即可，水平间距不再限制（逐字对象的字距远大于阈值）。
            merge_paragraphs(
                filter_folio_lines(group_lines_loose(horizontal), page_height, drop_folios),
                &mut paragraphs,
            );
        }
    }
    let v_lines = group_columns(vertical);
    for line in v_lines {
        paragraphs.push(line);
    }
    for text in paragraphs {
        let text = text.trim();
        if !text.is_empty() {
            blocks.push(Block::Paragraph(vec![Inline::Text {
                text: text.to_string(),
                style: Style::PLAIN,
            }]));
        }
    }
}

/// 判断一组行的左缘是否呈"两个稳定边距"分布：排序后找最大间隙，
/// 间隙两侧各有足够多的行、且两侧各自聚集（间隙远大于两侧的内部间距）。
/// 真双栏（两套左边距）返回 true；单栏逐字页（左缘只有一个位置）
/// 返回 false。
fn has_two_margins(edges: &[f64]) -> bool {
    if edges.len() < 8 {
        return false;
    }
    let mut sorted = edges.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    // 最大间隙
    let (mut best_gap, mut best_i) = (0.0, 0usize);
    for i in 1..sorted.len() {
        let gap = sorted[i] - sorted[i - 1];
        if gap > best_gap {
            best_gap = gap;
            best_i = i;
        }
    }
    let left = &sorted[..best_i];
    let right = &sorted[best_i..];
    if left.len() < 4 || right.len() < 4 {
        return false;
    }
    // 两侧的内部散布都要远小于这个间隙
    let spread = |v: &[f64]| v.last().unwrap() - v.first().unwrap();
    let spread = spread(left).max(spread(right));
    best_gap > spread * 2.0
}

/// 宽松行合并：与 [`group_lines`] 相同的 baseline 聚类，但去掉水平
/// 相邻条件——逐字排版的对象之间字距可达数毫米，远超 `line_h*0.6`，
/// 严格的 gap 条件会把同一行的字拆成多"行"。仅用于已确认单栏的
/// prose 页（列切分已排除，跨栏风险不存在）。
fn group_lines_loose(runs: Vec<PosBox>) -> Vec<Line> {
    let mut sorted = runs;
    sorted.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal));
    let mut lines: Vec<(f64, f64, Vec<PosBox>)> = Vec::new();
    for run in sorted {
        let placed = lines.last().is_some_and(|(y, h, _)| {
            let dy = (run.y - *y).abs();
            let line_h = h.max(run.line_h).max(0.5);
            dy <= line_h * 0.45
        });
        if placed {
            lines.last_mut().unwrap().2.push(run);
        } else {
            lines.push((run.y, run.line_h, vec![run]));
        }
    }
    let mut out = Vec::with_capacity(lines.len());
    for (y, h, mut line_runs) in lines {
        line_runs.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
        let mut text = String::new();
        let mut x0 = f64::INFINITY;
        let mut x1 = f64::NEG_INFINITY;
        for r in line_runs {
            if needs_space(text.chars().last().unwrap_or('\0'), r.text.chars().next()) {
                text.push(' ');
            }
            text.push_str(&r.text);
            x0 = x0.min(r.x);
            x1 = x1.max(r.x + r.w);
        }
        out.push(Line { x0, x1, y, h, text });
    }
    out
}

/// Splits horizontal runs into columns at a vertical gutter.
///
/// The gutter is the widest gap between run edges whose midpoint lies in the
/// middle half of the page and that at most 10% of the runs cross (a title
/// spanning both columns is tolerated). Recurses for 3+ column layouts.
fn split_columns(mut runs: Vec<PosBox>, depth: usize, page_height: f64) -> Vec<Vec<PosBox>> {
    if depth >= 3 || runs.len() < 16 {
        return vec![runs];
    }
    let Some(split) = gutter(&runs) else { return vec![runs] };
    let mut left = Vec::new();
    let mut right = Vec::new();
    for run in runs.drain(..) {
        if run.x + run.w * 0.5 < split {
            left.push(run);
        } else {
            right.push(run);
        }
    }
    if left.len() < 8 || right.len() < 8 {
        return vec![left.into_iter().chain(right).collect()];
    }

    // Only prose columns are split. A form's "columns" are label/value pairs
    // on shared rows: splitting there would read every label before every
    // value. Prose columns carry full sentence lines (≥12 characters) and
    // four or more lines per side.
    let left_lines = group_lines(left.clone());
    let right_lines = group_lines(right.clone());
    if left_lines.len() < 4
        || right_lines.len() < 4
        || median_chars(&left_lines) < 12
        || median_chars(&right_lines) < 12
        || !tall_enough(&left, page_height)
        || !tall_enough(&right, page_height)
    {
        return vec![left.into_iter().chain(right).collect()];
    }

    let mut out = split_columns(left, depth + 1, page_height);
    out.extend(split_columns(right, depth + 1, page_height));
    out
}

/// True when a column's text spans at least a quarter of the page height.
/// A row of statistics or captions has almost no vertical extent and must not
/// be mistaken for a column.
fn tall_enough(runs: &[PosBox], page_height: f64) -> bool {
    if page_height <= 0.0 {
        return true;
    }
    let top = runs.iter().map(|r| r.y).fold(f64::INFINITY, f64::min);
    let bottom = runs.iter().map(|r| r.y + r.line_h).fold(f64::NEG_INFINITY, f64::max);
    bottom - top >= page_height * 0.25
}

/// Median line length in characters.
fn median_chars(lines: &[Line]) -> usize {
    let mut lengths: Vec<usize> = lines.iter().map(|l| l.text.chars().count()).collect();
    lengths.sort_unstable();
    lengths.get(lengths.len() / 2).copied().unwrap_or(0)
}

/// Finds the widest plausible column gutter, in page millimetres.
fn gutter(runs: &[PosBox]) -> Option<f64> {
    let page_width = runs.iter().map(|r| r.x + r.w).fold(0.0f64, f64::max);
    if page_width <= 0.0 {
        return None;
    }
    let mut edges: Vec<f64> = runs.iter().flat_map(|r| [r.x, r.x + r.w]).collect();
    edges.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    // Anything crossing the gutter (a title, a full-width paragraph) is
    // tolerated only as a small minority. This is measured on runs, not
    // merged lines: a two-column page can have both columns on one baseline
    // grid, and the row-wise line merge would then make every line "cross".
    let tolerated = (runs.len() as f64 * 0.10).floor().max(1.0);
    let mut best: Option<(f64, f64)> = None;
    for pair in edges.windows(2) {
        let (left, right) = (pair[0], pair[1]);
        let mid = 0.5 * (left + right);
        if mid < page_width * 0.25 || mid > page_width * 0.75 {
            continue;
        }
        let crossing = runs.iter().filter(|r| r.x < mid && mid < r.x + r.w).count();
        if crossing as f64 > tolerated {
            continue;
        }
        let gap = right - left;
        if best.is_none_or(|(best_gap, _)| gap > best_gap) {
            best = Some((gap, mid));
        }
    }
    best.map(|(_, mid)| mid)
}

/// Groups horizontal runs into baselines. A line is anchored on the first
/// (topmost) run's Y; the tolerance is a fraction of the line height so tight
/// leading does not merge neighbouring lines.
fn group_lines(mut runs: Vec<PosBox>) -> Vec<Line> {
    runs.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal));
    let mut lines: Vec<(f64, f64, Vec<PosBox>)> = Vec::new();
    for run in runs {
        let anchor = lines.last().map(|(y, h, r)| (*y, *h, r.as_slice()));
        // Two runs share a visual line when their baselines match almost
        // exactly (table cells across a row, tens of millimetres apart), or
        // when they are within a third of a line height *and* horizontally
        // adjacent (inline pieces at different sizes, e.g. a superscript
        // "亿+" next to "100"). The second clause is what keeps invoice
        // columns, which sit ~1 mm apart vertically but 9 mm apart
        // horizontally, from fusing.
        let placed = anchor.is_some_and(|(y, h, line)| {
            let dy = (y - run.y).abs();
            let line_h = h.max(run.line_h).max(0.5);
            if dy <= 0.2 {
                return true;
            }
            if dy > (line_h * 0.35).min(1.2) {
                return false;
            }
            let mut x0 = f64::INFINITY;
            let mut x1 = f64::NEG_INFINITY;
            for p in line {
                x0 = x0.min(p.x);
                x1 = x1.max(p.x + p.w);
            }
            let gap = if run.x > x1 {
                run.x - x1
            } else if run.x + run.w < x0 {
                x0 - (run.x + run.w)
            } else {
                0.0
            };
            gap <= line_h * 0.6
        });
        if placed {
            lines.last_mut().unwrap().2.push(run);
        } else {
            lines.push((run.y, run.line_h, vec![run]));
        }
    }

    let mut out = Vec::with_capacity(lines.len());
    for (y, h, mut runs) in lines {
        // Runs on one baseline keep their left-to-right geometry. OFD carries
        // no bidirectional text, so no RTL flip.
        runs.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
        let mut text = String::new();
        let mut x0 = f64::INFINITY;
        let mut x1 = f64::NEG_INFINITY;
        for run in runs {
            // Runs of one baseline are laid out by the producer; inserting
            // spaces between them would split digit columns ("1 2 1 2").
            text.push_str(&run.text);
            x0 = x0.min(run.x);
            x1 = x1.max(run.x + run.w);
        }
        out.push(Line { x0, x1, y, h, text });
    }
    out
}

/// Groups vertical runs into columns, ordered left to right; a column reads
/// along its advance direction (down for 90°, up for 270°).
fn group_columns(mut runs: Vec<PosBox>) -> Vec<String> {
    runs.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
    let mut columns: Vec<(f64, f64, Vec<PosBox>)> = Vec::new();
    for run in runs {
        let anchor = columns.last().map(|(x, h, _): &(f64, f64, Vec<PosBox>)| (*x, *h));
        let placed =
            anchor.is_some_and(|(x, h)| (x - run.x).abs() <= (h.max(run.line_h) * 0.6).max(0.4));
        if placed {
            columns.last_mut().unwrap().2.push(run);
        } else {
            columns.push((run.x, run.line_h, vec![run]));
        }
    }

    let mut out = Vec::with_capacity(columns.len());
    for (_, _, mut runs) in columns {
        // Majority vote: a column may mix runs whose own deltas are empty
        // (single characters), but the flow direction is one per column.
        let forward = runs.iter().filter(|r| r.dir_y >= 0.0).count() * 2 >= runs.len();
        runs.sort_by(|a, b| {
            let ord = a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal);
            if forward { ord } else { ord.reverse() }
        });
        let mut text = String::new();
        for run in runs {
            text.push_str(&run.text);
        }
        out.push(text);
    }
    out
}

/// 行级页码过滤：把页边带里的页码形态行（「—1—」「8」「第2页」等）
/// 丢弃。真公文的页脚页码常被拆成多个 TextObject（「—」「1」「—」），
/// 只有行合并后才能识别成整行；这也是过滤放在行级而非对象级的原因。
/// 与 OCR 路径的 `looks_like_folio` 共用形态判定。
fn filter_folio_lines(mut lines: Vec<Line>, page_height: f64, drop: bool) -> Vec<Line> {
    if !drop {
        return lines;
    }
    let band = page_height.max(1.0) * 0.12;
    lines.retain(|l| {
        let in_band = l.y < band || l.y + l.h > page_height.max(1.0) - band;
        !(in_band && crate::ocr::assemble::looks_like_folio(&l.text))
    });
    lines
}

/// Joins consecutive horizontal lines into paragraphs.
///
/// A line starts a new paragraph when the vertical gap exceeds 1.55 line
/// heights, when the line height changes sharply (title → body), or when it is
/// indented while a line of the same size was not.
/// 行首是否是 "YYYY年"（落款日期）。
fn starts_with_year(text: &str) -> bool {
    let t = text.trim_start();
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.len() == 4 && t.chars().nth(4) == Some('年')
}

/// 行首是否是块级标记：中文序号列表（一、/（一）/1.）或"第X章/节/条"。
fn starts_new_block(text: &str) -> bool {
    let t = text.trim_start();
    if t.starts_with('（') {
        let rest: String = t.chars().skip(1).take(6).collect();
        return rest.starts_with(|c: char| "一二三四五六七八九十".contains(c));
    }
    if let Some(rest) = t.strip_prefix('第') {
        let mut it = rest.chars();
        if it
            .next()
            .is_some_and(|c| "一二三四五六七八九十百千零〇0123456789".contains(c))
        {
            let tail: String = it.take(6).collect();
            if tail.contains('章') || tail.contains('节') || tail.contains('条') || tail.contains('款') {
                return true;
            }
        }
    }
    let mut cs = t.chars();
    if cs.next().is_some_and(|c| "一二三四五六七八九十".contains(c)) {
        let rest: String = cs.take(3).collect();
        if rest.contains('、') {
            return true;
        }
    }
    if t.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        let head: String = t.chars().take(4).collect();
        if head.contains('.') || head.contains('、') || head.contains('）') {
            return true;
        }
    }
    false
}

fn merge_paragraphs(lines: Vec<Line>, paragraphs: &mut Vec<String>) {
    // 中文公文常用 1.5–2.0 倍行距，固定用 1.55×字高 判段会把每行都切成
    // 独立段落。改为按本页行距自适应：以相邻行间隙的中位数作为"正常行距"，
    // 段间距通常 ≥1.4 倍正常行距；再叠加"上一行明显短且下一行贴左边距"
    // 的标题/短行规则（标题行不缩进、正文续行也不缩进）。
    let mut gaps: Vec<f64> = Vec::new();
    for pair in lines.windows(2) {
        let gap = (pair[1].y - pair[0].y).max(0.0);
        if gap > 0.1 {
            gaps.push(gap);
        }
    }
    gaps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median_gap = gaps.get(gaps.len() / 2).copied().unwrap_or(0.0);
    let col_left = lines.iter().map(|l| l.x0).fold(f64::INFINITY, f64::min);
    let col_right = lines.iter().map(|l| l.x1).fold(f64::NEG_INFINITY, f64::max);
    let col_width = (col_right - col_left).max(1.0);

    let mut prev: Option<&Line> = None;
    let mut current = String::new();
    for line in &lines {
        let new_paragraph = match prev {
            None => true,
            Some(p) => {
                let gap = (line.y - p.y).max(0.0);
                let h = p.h.max(line.h).max(0.5);
                let ratio = p.h.max(line.h) / p.h.min(line.h).max(0.1);
                let indent = line.x0 - p.x0;
                let overlap = p.x1.min(line.x1) - p.x0.max(line.x0);
                // 段落间隙阈值随本页行距自适应（行距 1.5–2.0 倍字高时
                // 固定 1.55 会误断）。
                let break_gap = (h * 1.55).max(median_gap * 1.4);
                // 居中标题的换行：两行中心对齐但 x0 不同，不能按"缩进"
                // 当新段。
                let centered = indent > line.h * 1.2
                    && ((p.x0 + p.x1) - (line.x0 + line.x1)).abs() * 0.5 <= line.h * 0.6;
                // 短行（标题、"第X章"）后面接大幅左移的新行 → 新块
                // （正文续行只左移 2 字 ≈ 2×字高，标题下行会左移更多）。
                let short_prev = (p.x1 - p.x0) < col_width * 0.5
                    && indent < -line.h * 3.0;
                // 中文首段缩进后，续行会左移回正文左缘；只有"向右缩进"
                // 才表示新段（行首缩进）。左移是续行，不是新段。
                // 列表项/条目标记开头（"一、"/"（一）"/"1."）总是新段。
                let list_start = starts_new_block(&line.text);
                // 落款：上一行是短行（机关名，≤12 字且不以标点结尾），
                // 本行以 "YYYY年" 开头（日期）。
                let prev_len = p.text.trim().chars().count();
                let prev_ends_punct = p.text.trim_end().chars().last()
                    .is_some_and(|c| matches!(c, '。' | '！' | '？' | '；' | '，' | '、' | '：' | ')' | '）'));
                let date_after_signature = prev_len <= 12
                    && !prev_ends_punct
                    && starts_with_year(&line.text);
                // 短标题行后接长正文行（无首行缩进的排版）：上一行明显短且
                // 不以软标点结尾，当前行明显长 → 标题与正文分段。
                let prev_soft = p.text.chars().rev().find(|c| !c.is_whitespace())
                    .is_some_and(|c| matches!(c, '，' | '、' | '；' | '：' | ',' | ';' | ':'));
                let title_then_body = !prev_soft
                    && (p.x1 - p.x0) < col_width * 0.45
                    && (line.x1 - line.x0) > col_width * 0.6;
                (gap > break_gap || ratio > 1.5 || overlap <= 0.0)
                    || (indent > line.h * 1.2 && !centered)
                    || short_prev
                    || list_start
                    || date_after_signature
                    || title_then_body
            }
        };
        if new_paragraph {
            if !current.trim().is_empty() {
                paragraphs.push(std::mem::take(&mut current));
            }
        } else if let Some(end) = current.chars().last()
            && needs_space(end, line.text.chars().next())
        {
            current.push(' ');
        }
        current.push_str(&line.text);
        prev = Some(line);
    }
    if !current.trim().is_empty() {
        paragraphs.push(current);
    }
}

/// Whether a space is needed between two joined pieces of text. CJK text is
/// joined directly; Latin words keep the space they had at the line break.
fn needs_space(left: char, right: Option<char>) -> bool {
    let Some(right) = right else { return false };
    left.is_ascii_alphanumeric() && right.is_ascii_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ofdsdk::schemas::page::LayerContentChoice;

    /// Parses a one-layer page and collects its text runs.
    fn runs(body: &str) -> Vec<PosBox> {
        let xml = format!(
            "<ofd:Page xmlns:ofd=\"http://www.ofdspec.org/2016\"><ofd:Area><ofd:PhysicalBox>0 0 210 297</ofd:PhysicalBox></ofd:Area><ofd:Content><ofd:Layer ID=\"2\">{body}</ofd:Layer></ofd:Content></ofd:Page>"
        );
        let page = ofdsdk::schemas::page::Page::from_reader(xml.as_bytes()).expect("page parses");
        let mut boxes = Vec::new();
        let content = page.content.as_ref().expect("content");
        for layer in &content.layer {
            for child in &layer.xml_children {
                if let LayerContentChoice::TextObject(t) = child {
                    collect_text_object(t, &Frame::page((0.0, 0.0)), &mut boxes);
                }
            }
        }
        boxes
    }

    #[test]
    fn text_code_xy_is_relative_to_the_boundary_corner() {
        // GB/T 33190 表 46: X/Y lie in the object's coordinate system, whose
        // origin is Boundary's top-left. Producers rely on this: X="0".
        let boxes = runs(
            "<ofd:TextObject Boundary=\"31.7 25.4 40.5 5\" Font=\"3\" Size=\"3.0\"><ofd:TextCode X=\"0\" Y=\"3\">你好呀</ofd:TextCode></ofd:TextObject>",
        );
        assert_eq!(boxes.len(), 1);
        assert!((boxes[0].x - 31.7).abs() < 1e-9);
        assert!((boxes[0].y - 28.4).abs() < 1e-9);
    }

    #[test]
    fn object_ctm_moves_glyph_offsets_around_the_boundary_anchor() {
        // A 数科-style 90° rotated object: CTM scale 0.0176, X is in object
        // units, the boundary corner stays the anchor.
        let boxes = runs(
            "<ofd:TextObject Boundary=\"35.84 32.57 2.93 1.36\" CTM=\"0 0.0176 -0.0176 0 0 0\" Font=\"4\" Size=\"209\"><ofd:TextCode X=\"-17.76\">1</ofd:TextCode></ofd:TextObject>",
        );
        assert_eq!(boxes.len(), 1);
        assert!((boxes[0].x - 35.84).abs() < 1e-9);
        assert!((boxes[0].y - (32.57 - 0.312576)).abs() < 1e-9);
        // Advance is vertical: the glyph flows down the page.
        assert!(boxes[0].dir_y > 0.99);
    }

    #[test]
    fn delta_y_only_codes_are_vertical_and_split_into_runs() {
        // A vertical label like 购买方: one TextCode, DeltaY per character.
        let boxes = runs(
            "<ofd:TextObject Boundary=\"20 30 3 20\" Font=\"3\" Size=\"3.0\"><ofd:TextCode X=\"0.25\" Y=\"3.15\" DeltaY=\"6.35 6.35\">购买方</ofd:TextCode></ofd:TextObject>",
        );
        assert_eq!(boxes.len(), 3);
        assert!(boxes.iter().all(|b| b.dir_y > 0.99 && b.dir_x.abs() < 1e-9));
        let ys: Vec<f64> = boxes.iter().map(|b| b.y).collect();
        assert!((ys[0] - 33.15).abs() < 1e-9);
        assert!((ys[1] - 39.5).abs() < 1e-9);
        assert!((ys[2] - 45.85).abs() < 1e-9);
    }

    #[test]
    fn delta_x_repeat_syntax_and_wrapped_lines() {
        // "g 2 10" is two 10-unit steps; the text wraps down 20 units.
        let boxes = runs(
            "<ofd:TextObject Boundary=\"10 10 100 20\" Font=\"3\" Size=\"4.0\"><ofd:TextCode X=\"0\" Y=\"4\" DeltaX=\"g 2 10 g 1 10\" DeltaY=\"0 0 20\">abcd</ofd:TextCode></ofd:TextObject>",
        );
        assert_eq!(boxes.len(), 2);
        assert!((boxes[0].y - 14.0).abs() < 1e-9);
        assert!((boxes[1].y - 34.0).abs() < 1e-9);
        assert_eq!(boxes[0].text, "abc");
        assert_eq!(boxes[1].text, "d");
    }

    #[test]
    fn decode_interleaved_glyphs_and_chars() {
        // \000c is the OFD escape for the 0x0C separator; even segments are
        // glyph indices and odd segments the characters.
        assert_eq!(decode_text_code("2 0 1\\000c发票\\000c0 1\\000c号"), "发票号");
        // A lone separator pair and the placeholder sign are dropped.
        assert_eq!(decode_text_code("\\000c正文"), "正文");
        // No interleaving at all: the payload is plain text.
        assert_eq!(decode_text_code("纯文本"), "纯文本");
        // Invalid escapes survive verbatim.
        assert_eq!(decode_text_code("a\\zzzzb"), "a\\zzzzb");
    }

    #[test]
    fn delta_queues_expand_g_forms_and_continue() {
        assert_eq!(parse_deltas(Some("3 4")), vec![3.0, 4.0]);
        assert_eq!(parse_deltas(Some("g 2 3 4")), vec![3.0, 3.0, 4.0]);
        assert_eq!(delta_at(&[5.0], 3), 5.0);
        assert_eq!(delta_at(&[], 1), 0.0);
        assert_eq!(delta_at(&[5.0], 0), 0.0);
    }

    #[test]
    fn affine_maps_points_and_direction() {
        let m = Affine { a: 0.0, b: 0.0176, c: -0.0176, d: 0.0, e: 0.0, f: 0.0 };
        let (x, y) = m.apply_vector(1.0, 0.0);
        assert!((x - 0.0).abs() < 1e-12 && (y - 0.0176).abs() < 1e-12);
        let (x, y) = m.apply(-17.76, 0.0);
        assert!((x - 0.0).abs() < 1e-9 && (y + 0.312576).abs() < 1e-9);
    }

    // ---- 段内行合并（中文公文 1.5–2.0 倍行距）----

    fn ln(text: &str, x0: f64, x1: f64, y: f64) -> Line {
        Line { x0, x1, y, h: 5.29, text: text.to_string() }
    }

    fn paragraphs_of(lines: Vec<Line>) -> Vec<String> {
        let mut out = Vec::new();
        merge_paragraphs(lines, &mut out);
        out
    }

    #[test]
    fn body_lines_join_at_nineteen_tenths_line_spacing() {
        // 行距 1.96×字高：旧阈值 1.55 会把每行切成独立段落。
        let out = paragraphs_of(vec![
            ln("第一条为加强和规范乡村振兴专项管理，保障项目顺利实施，", 10.0, 160.0, 10.0),
            ln("提高资金使用综合效益，根据《政府投资条例》等有关规定，", 10.0, 160.0, 20.37),
            ln("制定本办法。", 10.0, 60.0, 30.74),
        ]);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].contains("制定本办法。"));
    }

    #[test]
    fn centered_wrapped_title_joins() {
        // 居中标题两行：x0 不同（居中），但中心对齐，不能按缩进断段。
        let out = paragraphs_of(vec![
            ln("乡村振兴（和美乡村建设及农村产业融合发展方", 20.0, 180.0, 10.0),
            ln("向）中央预算内投资专项管理办法", 45.0, 155.0, 21.98),
        ]);
        assert_eq!(out.len(), 1, "{out:?}");
    }

    #[test]
    fn short_heading_then_indented_body_breaks() {
        let out = paragraphs_of(vec![
            ln("第一章总则", 60.0, 95.0, 10.0),
            ln("第一条为加强和规范乡村振兴专项管理，保障项目顺利实施。", 10.0, 160.0, 20.37),
        ]);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0], "第一章总则");
    }

    #[test]
    fn list_marker_starts_new_paragraph() {
        let out = paragraphs_of(vec![
            ln("现将有关事项公告如下。", 10.0, 160.0, 10.0),
            ln("一、电子证书包括渔业船网工具指标批准书、渔业船舶所有权登记证书。", 10.0, 160.0, 20.37),
        ]);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(out[1].starts_with("一、"));
    }

    #[test]
    fn signature_and_date_stay_apart() {
        let out = paragraphs_of(vec![
            ln("农业农村部", 120.0, 150.0, 10.0),
            ln("2025年2月9日", 110.0, 150.0, 20.37),
        ]);
        assert_eq!(out.len(), 2, "{out:?}");
    }

    #[test]
    fn short_title_then_long_body_without_indent_breaks() {
        let out = paragraphs_of(vec![
            ln("文档标题样例", 10.0, 60.0, 10.0),
            ln("这是第一段中文内容，用于验证文字型 OFD 提取，内容较长。", 10.0, 160.0, 20.37),
        ]);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0], "文档标题样例");
    }
}
