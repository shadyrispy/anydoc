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

    /// Determinant: the area scale of the transform.
    fn det(&self) -> f64 {
        self.a * self.d - self.b * self.c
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
        let (dir, advance_scale) = code_direction(&dxs, &dys, t.read_direction.unwrap_or(0), &ctm);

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
                        run_width(run_start, run_end, text_scale, &run),
                        origin_x,
                        origin_y,
                        &ctm,
                        dir,
                        advance_scale,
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
                run_width(run_start, run_end, text_scale, &run),
                origin_x,
                origin_y,
                &ctm,
                dir,
                advance_scale,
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
///
/// A code without explicit deltas (one glyph, or the implicit per-glyph
/// advance) has no measured axis; its reading direction decides. This matters
/// for OFD producers that counter-rotate the glyph CTM but keep the text
/// horizontal through `ReadDirection="90"`: assuming the object x-axis would
/// turn every single-glyph run into a vertical strip.
fn code_direction(
    dxs: &[f64],
    dys: &[f64],
    read_direction: i32,
    ctm: &Affine,
) -> ((f64, f64), f64) {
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
    let no_steps = dxs.is_empty() && dys.is_empty();
    let (vx, vy) = if no_steps {
        // ReadDirection is the object-space writing direction (0 = LTR,
        // 90 = top-to-bottom, 180 = RTL, 270 = bottom-to-top).
        match read_direction.rem_euclid(360) {
            90 => (0.0, 1.0),
            180 => (-1.0, 0.0),
            270 => (0.0, -1.0),
            _ => (1.0, 0.0),
        }
    } else if mean(dxs) >= mean(dys) {
        (sign(dxs.iter().sum()), 0.0)
    } else {
        (0.0, sign(dys.iter().sum()))
    };
    let (px, py) = ctm.apply_vector(vx, vy);
    let len = px.hypot(py);
    let dir = if len > 1e-9 { (px / len, py / len) } else { (1.0, 0.0) };
    (dir, len.max(1e-9))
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
    advance_scale: f64,
    page_line_h: f64,
    frame: &Frame,
    boxes: &mut Vec<PosBox>,
) {
    let (rx, ry) = ctm.apply(run_start.0, run_start.1);
    let (x, y) = frame.project(origin_x + rx, origin_y + ry);
    let (dx, dy) = frame.ctm.apply_vector(dir.0, dir.1);
    let dir_len = dx.hypot(dy);
    let (dir_x, dir_y) = if dir_len > 1e-9 { (dx / dir_len, dy / dir_len) } else { (1.0, 0.0) };
    // `advance_scale` is how many page units one object-space unit of advance
    // covers (the object CTM may rotate and scale it, and `ReadDirection="90"`
    // makes the glyph stream run along object y). The frame adds its own
    // scale on top.
    let frame_scale = (frame.ctm.det().abs()).sqrt();
    let w = (width_obj * advance_scale * frame_scale).max(page_line_h * 0.3);
    boxes.push(PosBox { x, y, line_h: page_line_h, dir_x, dir_y, w, text: text.to_string() });
}

/// Estimated advance width of a run, in object space.
///
/// With deltas the distance between the first and last glyph origin is known;
/// add the last glyph's advance — one em for a CJK glyph, half an em for
/// Latin. Without deltas fall back to a per-character estimate. The width is
/// what tells the layout where one run ends and the next begins, so a CJK
/// glyph counted as half an em makes every run boundary look like a word gap.
fn run_width(start: (f64, f64), end: (f64, f64), size: f64, text: &str) -> f64 {
    let span = (end.0 - start.0).abs();
    let step = |c: char| {
        if matches!(
            c as u32,
            0x3000..=0x303F | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xFF00..=0xFFEF
        ) {
            size
        } else {
            size * 0.5
        }
    };
    if span > 0.0 {
        span + text.chars().next_back().map(step).unwrap_or(size * 0.5)
    } else {
        // No deltas: the producer relies on glyph advances, which we do not
        // have without a font. One em per CJK glyph, half an em per Latin, is
        // the closest usable bound.
        text.chars().map(step).sum::<f64>().max(size)
    }
}

/// Millimetres to points: page space into the layout pipeline's units.
pub(crate) const MM_TO_PT: f64 = 72.0 / 25.4;

/// Converts positioned OFD runs into page lines for the shared layout
/// pipeline. Page space is millimetres with a top-left origin; each line's
/// quad is top-left in points, with the baseline as its bottom edge and the
/// nominal line height as its height, so baseline clustering and the
/// font-size rules see OFD text exactly as they see PDF text.
pub(crate) fn page_lines(boxes: Vec<PosBox>) -> Vec<crate::ocr::OcrLine> {
    let mut out = Vec::with_capacity(boxes.len());
    for b in boxes {
        let text = crate::shared::text::collapse_ws(&crate::shared::text::clean_text(&b.text));
        if text.trim().is_empty() {
            continue;
        }
        let line_h = (b.line_h * MM_TO_PT).max(1.0);
        let quad = if b.dir_x.abs() >= b.dir_y.abs() {
            let (start, end) = (b.x, b.x + b.dir_x.signum() * b.w);
            let (x0, x1) = (start.min(end) * MM_TO_PT, start.max(end) * MM_TO_PT);
            let (y0, y1) = (b.y * MM_TO_PT - line_h, b.y * MM_TO_PT);
            [
                [x0 as f32, y0 as f32],
                [x1 as f32, y0 as f32],
                [x1 as f32, y1 as f32],
                [x0 as f32, y1 as f32],
            ]
        } else {
            // Vertical run: the first quad edge runs along the advance axis so
            // shared post-processing can tell vertical text from horizontal
            // boxes (a single CJK glyph is square, so the aspect ratio cannot).
            let (start, end) = (b.y * MM_TO_PT, (b.y + b.dir_y.signum() * b.w) * MM_TO_PT);
            let left = b.x * MM_TO_PT - line_h / 2.0;
            let right = left + line_h;
            [
                [left as f32, start as f32],
                [left as f32, end as f32],
                [right as f32, end as f32],
                [right as f32, start as f32],
            ]
        };
        out.push(crate::ocr::OcrLine {
            text,
            confidence: 1.0,
            quad,
            size: Some(line_h as f32),
            source: crate::layout::TextSource::TextLayer,
            fill_color: None,
            alpha: None,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Affine, code_direction};

    fn rotated() -> Affine {
        // 90° glyph CTM used by producers that keep the text horizontal
        // through ReadDirection="90" (e.g. multi-type-text.ofd).
        Affine::parse("0.000000 -3.725333 3.725333 0.000000 0.000000 0.000000").unwrap()
    }

    #[test]
    fn read_direction_decides_a_code_without_deltas() {
        let ctm = rotated();
        // Object-space y advances along page +x: the run is horizontal.
        let (dir, scale) = code_direction(&[], &[], 90, &ctm);
        assert_eq!(dir, (1.0, 0.0));
        assert!((scale - 3.725333).abs() < 1e-6, "scale {scale}");
        assert_eq!(code_direction(&[], &[], 270, &ctm).0, (-1.0, 0.0));
        // ReadDirection 0 / a code without one keeps the object x-axis, which
        // this CTM maps down the page.
        assert_eq!(code_direction(&[], &[], 0, &ctm).0, (0.0, -1.0));
    }

    #[test]
    fn deltas_win_over_read_direction() {
        let ctm = Affine::IDENTITY;
        assert_eq!(code_direction(&[1.0, 1.0], &[], 90, &ctm).0, (1.0, 0.0));
        assert_eq!(code_direction(&[], &[1.0, 1.0], 0, &ctm).0, (0.0, 1.0));
    }
}
