//! Text extraction and reading-order reconstruction for OFD pages.

use ofdsdk::schemas::page::TextObject;

use crate::model::{Block, Inline, Style};

/// A positioned content box on the page, in the page's own coordinate space.
pub(crate) struct PosBox {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) line_h: f64,
    pub(crate) inline: Inline,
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

/// Collect the text of one `TextObject` into positioned boxes.
///
/// `x`/`y` fall back to the previous `TextCode`'s values within the same
/// object when absent (the spec mandates inheritance).
pub(crate) fn collect_text_object(t: &TextObject, boxes: &mut Vec<PosBox>) {
    let mut last_x = None;
    let mut last_y = None;
    for tc in &t.text_code {
        let x = tc.x.or(last_x).unwrap_or(0.0);
        let y = tc.y.or(last_y).unwrap_or(0.0);
        last_x = Some(x);
        last_y = Some(y);

        let text = decode_text_code(&tc.xml_value);
        if text.is_empty() {
            continue;
        }
        boxes.push(PosBox {
            x,
            y,
            line_h: t.size,
            inline: Inline::Text { text, style: Style::PLAIN },
        });
    }
}

/// Merge collected boxes into paragraphs in reading order.
///
/// Lines are grouped by `y` (tolerance scales with the line's font size),
/// then sorted by `x` within a line; a vertical gap over 2x the line height
/// starts a new paragraph.
pub(crate) fn finish_paragraphs(mut boxes: Vec<PosBox>, blocks: &mut Vec<Block>) {
    if boxes.is_empty() {
        return;
    }
    // Page coordinates run downward: a smaller y sits higher on the page and
    // is read first, so sort ascending by y.
    boxes.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal));

    let mut lines: Vec<Vec<PosBox>> = Vec::new();
    for b in boxes {
        let placed = lines.last_mut().is_some_and(|line: &mut Vec<PosBox>| {
            let anchor_y = line.first().map(|p| p.y).unwrap_or(0.0);
            let line_h = line.first().map(|p| p.line_h).unwrap_or(14.0).max(1.0);
            (anchor_y - b.y).abs() <= line_h * 1.5
        });
        if placed {
            lines.last_mut().unwrap().push(b);
        } else {
            lines.push(vec![b]);
        }
    }

    let mut last_y: Option<f64> = None;
    for line in lines {
        let anchor_y = line.first().map(|p| p.y).unwrap_or(0.0);
        let line_h = line.first().map(|p| p.line_h).unwrap_or(14.0).max(1.0);

        // Vertical gap beyond two line heights -> paragraph break.
        if let Some(prev) = last_y {
            if (prev - anchor_y) > line_h * 2.0 {
                blocks.push(Block::Paragraph(vec![])); // blank-line separator
            }
        }
        last_y = Some(anchor_y);

        let mut line = line;
        line.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
        let inlines: Vec<Inline> = line.into_iter().map(|b| b.inline).collect();
        blocks.push(Block::Paragraph(inlines));
    }
}

/// Public entry used by `mod.rs`: collect one page's text into `blocks`.

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(decode_text_code("a\\12b"), "a\\12b");
    }

    #[test]
    fn reading_order_sorts_rows_and_columns() {
        // Two rows 25 apart (inside [row-tolerance, paragraph-gap]): "乙甲"
        // on top (y=100), "丁丙" below (y=125); each row's glyphs are stored
        // right-to-left so x-sorting must fix them.
        let mut boxes = vec![
            PosBox { x: 10.0, y: 100.0, line_h: 14.0, inline: Inline::Text { text: "甲".into(), style: Style::PLAIN } },
            PosBox { x: 30.0, y: 100.0, line_h: 14.0, inline: Inline::Text { text: "乙".into(), style: Style::PLAIN } },
            PosBox { x: 10.0, y: 125.0, line_h: 14.0, inline: Inline::Text { text: "丙".into(), style: Style::PLAIN } },
            PosBox { x: 30.0, y: 125.0, line_h: 14.0, inline: Inline::Text { text: "丁".into(), style: Style::PLAIN } },
        ];
        // Shuffle deliberately.
        boxes.swap(0, 2);
        boxes.swap(1, 3);
        let mut blocks = Vec::new();
        finish_paragraphs(boxes, &mut blocks);
        let lines: Vec<String> = blocks
            .iter()
            .map(|b| {
                let Block::Paragraph(inlines) = b else { return String::new() };
                inlines.iter().map(|i| match i {
                    Inline::Text { text, .. } => text.clone(),
                    _ => String::new(),
                }).collect()
            })
            .collect();
        assert_eq!(lines, vec!["甲乙".to_string(), "丙丁".to_string()]);
    }
}
