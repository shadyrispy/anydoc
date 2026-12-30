//! PDF frontend: text-layer pages and scanned pages in one line-level pass.
//!
//! Every page becomes lines — extracted from the text layer when it has one,
//! recognized locally when it does not — and the whole document is assembled
//! once, so running heads, folios and paragraphs cut by a page break are
//! handled by the same rules regardless of where the text came from.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc;

use firecrawl_pdfium::{PdfDocument, Pdfium, PixelFormat, RenderConfig};
use pdf_inspector::extract_pages_markdown_mem;

use crate::ocr::engine::{PagePixels, PageSource};
use crate::ocr::pdf_image::{DirectDocument, DirectPlan};
use crate::ocr::timing::millis;
use crate::ocr::{LocalOcr, OcrError, OcrOptions, PagePipelineConfig, assemble};

/// First-line indent of the body text on a page, measured before assembly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageStart {
    Flush,
    Indented,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
struct PageGeometry {
    start: PageStart,
    top_left: bool,
    tail_bottom: bool,
}

/// Converts a PDF file to Markdown.
pub fn to_markdown(path: &Path, options: &OcrOptions) -> Result<String, OcrError> {
    let bytes = std::fs::read(path).map_err(|error| OcrError::Image(error.to_string()))?;
    to_markdown_bytes(&bytes, options)
}

/// Converts PDF bytes to Markdown with the process-wide OCR engine.
pub fn to_markdown_bytes(bytes: &[u8], options: &OcrOptions) -> Result<String, OcrError> {
    to_markdown_bytes_with_engine(bytes, options, None)
}

/// Pages the OCR frontend renders.
///
/// The whole-document review in [`to_markdown_bytes_with_engine`] decides;
/// the text-only fallback in [`crate::formats::pdf`] must never feed this
/// list. Its partial-OCR downgrade (upstream #166) applies only where no OCR
/// runs, so a page that needs recognition here is still recognised, not
/// silently dropped.
fn pages_to_recognize(extraction: &pdf_inspector::PagesExtractionResult) -> Vec<u32> {
    extraction.pages_needing_ocr.clone()
}

/// Converts PDF bytes with a caller-provided OCR engine (the shared engine
/// cache of the server path).
pub fn to_markdown_bytes_with(
    engine: &dyn LocalOcr,
    bytes: &[u8],
    options: &OcrOptions,
) -> Result<String, OcrError> {
    to_markdown_bytes_with_engine(bytes, options, Some(engine))
}

fn to_markdown_bytes_with_engine(
    bytes: &[u8],
    options: &OcrOptions,
    engine: Option<&dyn LocalOcr>,
) -> Result<String, OcrError> {
    let extraction = extract_pages_markdown_mem(bytes, None)
        .map_err(|error| OcrError::Engine(format!("pdf-inspector: {error}")))?;
    let page_count = extraction.pages.len() as u32;
    // One lopdf parse feeds the page boxes, the text-fill alpha signal and the
    // direct image extractor; a malformed file simply disables all three.
    let lopdf_document = lopdf::Document::load_mem(bytes).ok();
    let boxes = lopdf_document
        .as_ref()
        .map(|document| page_boxes(document, page_count))
        .unwrap_or_default();
    let (items, page_rotations) =
        pdf_inspector::extract_text_with_positions_and_rotations_mem(bytes)
            .map_err(|error| OcrError::Engine(format!("pdf-inspector: {error}")))?;
    let flagged = pages_to_recognize(&extraction);
    // A page whose text is predominantly rotated comes back from the
    // extractor in a *turned* frame: its items read left-to-right, and the
    // frame's width/height are the page box's swapped. Using the raw MediaBox
    // there flips y against the wrong height, which tears the page into
    // vertical fragments (the 0.2.13 landscape-rotated page regression).
    let turned = |number: u32| {
        page_rotations.get(&number).is_some_and(|rot| *rot != pdf_inspector::PageRotation::Upright)
    };
    let frame_size = |number: u32| {
        let (width, height) = boxes.get(&number).copied().unwrap_or((595.0, 842.0));
        if turned(number) { (height, width) } else { (width, height) }
    };
    // pdf-inspector reports these pages' text as unreliable (GID-encoded
    // fonts, garbled encoding). Their "native" lines are mojibake, not a
    // helpful side channel: keeping them is what left rows of U+FFFD around
    // the recognized body. Only pages with a readable text layer contribute
    // native lines.
    let garbled: std::collections::BTreeSet<u32> = extraction
        .pages
        .iter()
        .filter(|page| page.ocr_reason.as_deref().is_some_and(|reason| reason.contains("garbled")))
        .map(|page| page.page + 1)
        .collect();
    // Pages pdf-inspector recognised as tables keep its table Markdown: the
    // flow pipeline models paragraphs only and would flatten a table into an
    // unreadable run of cells.
    // Only pages whose Markdown actually carries a table keep it: the
    // detected-table list also covers pages where prose and a table share the
    // page, and routing those away from the flow pipeline breaks a paragraph
    // that continues past the page.
    //
    // Why a bare `|` substring and not a `|---|` separator or pdf-inspector's
    // `pages_with_tables`: the pdf__text fixture's borderless table emits
    // pipe rows but neither a separator nor a complexity hit, and it must
    // keep pdf-inspector's markdown (the snapshot pins this). A prose page
    // with a stray `|` keeps its own markdown too — a known trade-off, not
    // worth silently restructuring real tables over (audited 2026-11-29).
    let table_pages: std::collections::BTreeSet<u32> = extraction
        .pages
        .iter()
        .filter(|page| page.markdown.contains('|'))
        .map(|page| page.page + 1)
        .collect();

    // text-fill alpha per page, used only as a watermark signal (page-level).
    let page_alphas = lopdf_document.as_ref().map(page_text_alpha).unwrap_or_default();
    // Diagonal text that is common to the whole document is the watermark
    // phrase. Table pages take pdf-inspector's Markdown (GFM rows), which
    // bypasses the line-level direction filter, so their Markdown is scrubbed
    // with these words before output.
    let watermark_tokens: Vec<String> = {
        let mut tokens: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for item in &items {
            // Rotation is stored as 0..360; a -30° watermark comes back as
            // 330°, whose rem_euclid(180) is 150°. Fold to the acute angle
            // first, otherwise negative-angle watermarks are never scrubbed.
            let acute = acute_degrees(item.rotation);
            let transparent = page_alphas.get(&item.page).is_some_and(|alpha| *alpha < 0.9);
            let colored = item.fill_color.is_some_and(|[r, g, b]| {
                let luminance = (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000;
                (96..235).contains(&luminance)
            });
            if !is_watermark_angle(acute) && !(transparent && colored) {
                continue;
            }
            for token in item.text.split_whitespace() {
                let token = token.trim_matches(['|', '*', '_']);
                if (2..=12).contains(&token.chars().count()) {
                    tokens.insert(token.to_string());
                }
            }
        }
        tokens.into_iter().collect()
    };

    // Pages with real text-layer items. Direct image extraction is only safe
    // where the embedded image *is* the whole page content; a text layer means
    // the render would draw something the image does not carry.
    let native_text_pages: std::collections::BTreeSet<u32> = items
        .iter()
        .filter(|item| {
            !item.text.trim().is_empty() && !item.text.trim_start().starts_with("[Image:")
        })
        .map(|item| item.page)
        .collect();

    // Text-layer lines, per page.
    let mut pages: BTreeMap<u32, assemble::PageLines> = BTreeMap::new();
    let mut by_page: BTreeMap<u32, Vec<pdf_inspector::TextItem>> = BTreeMap::new();
    for item in items {
        // pdf-inspector emits a page-sized placeholder for each embedded
        // image ("[Image: FormXob.…]"). It is not text: on a scanned page it
        // would otherwise join the native lines kept beside the recognition.
        if item.text.trim().is_empty() || item.text.trim_start().starts_with("[Image:") {
            continue;
        }
        by_page.entry(item.page).or_default().push(item);
    }
    for (number, items) in by_page {
        if table_pages.contains(&number) || garbled.contains(&number) {
            continue;
        }
        let (width, height) = frame_size(number);
        pages.insert(
            number,
            assemble::PageLines {
                number,
                width,
                height,
                lines: text_lines(items, height, page_alphas.get(&number).copied()),
            },
        );
    }

    // Scanned pages: render and recognize, keeping the native lines the
    // recognition did not read (see `merge_native_into_ocr`).
    if !flagged.is_empty() {
        let owned_engine;
        let engine: &dyn LocalOcr = match engine {
            Some(engine) => engine,
            None => {
                owned_engine = crate::ocr::engine::engine_for(options)?;
                owned_engine.as_ref()
            }
        };
        let pdfium =
            Pdfium::load().map_err(|error| OcrError::Engine(format!("pdfium: {error}")))?;
        let document = pdfium
            .load_document(bytes.to_vec(), None)
            .map_err(|error| OcrError::Engine(format!("pdfium: {error}")))?;
        // 192 MiB ≈ 3× 150dpi A4 的 BGRA 需求：默认上限是 1 GiB/页，而一页
        // 之外我们还要 RGB 拷贝 + 引擎内拷贝，三个大缓冲一起会把容器顶到
        // 分配失败（abort，catch_unwind 接不住）。
        let config = RenderConfig::new().dpi(options.dpi).max_output_bytes(192 << 20);
        let direct =
            if direct_images_enabled() { lopdf_document.map(DirectDocument::new) } else { None };
        recognize_scanned_pages(
            engine,
            &document,
            &config,
            &flagged,
            &boxes,
            direct.as_ref(),
            &native_text_pages,
            &mut pages,
            options,
        )?;
    }

    // Flow pages in order, empty ones included: the assembler needs the
    // document's true shape to spot repeated furniture and page breaks.
    let flow: Vec<assemble::PageLines> = (1..=page_count)
        .filter(|number| !table_pages.contains(number))
        .map(|number| {
            pages.remove(&number).unwrap_or_else(|| {
                let (width, height) = boxes.get(&number).copied().unwrap_or((595.0, 842.0));
                assemble::PageLines { number, width, height, lines: Vec::new() }
            })
        })
        .collect();
    let page_geometries = page_geometries(&flow, page_count);

    let mut markdown_by_page: std::collections::BTreeMap<u32, String> =
        std::collections::BTreeMap::new();
    for run in consecutive_runs(&flow) {
        for (number, markdown) in assemble::assemble_with_options(
            run,
            options.strip_furniture,
            options.merge_cross_page,
            options.strip_page_numbers,
        ) {
            markdown_by_page.insert(number, markdown);
        }
    }
    for &number in &table_pages {
        if let Some(page) = extraction.pages.get((number - 1) as usize) {
            markdown_by_page.insert(number, page.markdown.clone());
        }
    }

    // Every page gets the same furniture pass: the flow pipeline and
    // pdf-inspector's table Markdown leak the running head in different ways.
    // `--keep-furniture` switches the whole pass off, including this text-level
    // cleanup, so PDF matches the image and OFD frontends.
    if options.strip_furniture {
        let header = dominant_header(&markdown_by_page);
        for (number, markdown) in markdown_by_page.iter_mut() {
            *markdown = strip_edge_furniture(
                markdown,
                header.as_deref(),
                &watermark_tokens,
                table_pages.contains(number),
            );
        }
    }
    stitch_page_breaks(
        &mut markdown_by_page,
        page_count,
        options.merge_cross_page,
        &page_geometries,
    );

    let mut out = String::new();
    for number in 1..=page_count {
        let Some(markdown) = markdown_by_page.remove(&number) else {
            continue;
        };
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
    // Typographic ligatures arrive from the text layer (and from
    // pdf-inspector's table Markdown); expand them over the finished
    // document so both paths agree.
    Ok(crate::shared::text::expand_ligatures(&out))
}

/// Rejoins a paragraph cut by a page break in per-page Markdown.
///
/// Both halves are Markdown already (a text page may carry a table), so the
/// join works on lines: when a page's last content line does not end a
/// sentence and the next page opens with body text, the next page's first line
/// is appended to the previous page's last line. Tables, headings, list
/// items, captions, folios, bare fields and repeated (masked) lines stop the
/// join; `--no-merge-cross-page` skips this pass entirely.
fn stitch_page_breaks(
    pages: &mut std::collections::BTreeMap<u32, String>,
    page_count: u32,
    merge_cross_page: bool,
    page_geometries: &std::collections::BTreeMap<u32, PageGeometry>,
) {
    if !merge_cross_page {
        return;
    }
    let repeated = repeated_markdown_lines(pages, page_count);
    for number in 1..page_count {
        let Some(right_geometry) = page_geometries.get(&(number + 1)) else {
            continue;
        };
        if right_geometry.start != PageStart::Flush || !right_geometry.top_left {
            continue;
        }
        let (Some(left), Some(right)) =
            (pages.get(&number).cloned(), pages.get(&(number + 1)).cloned())
        else {
            continue;
        };
        let left_lines: Vec<&str> = left.lines().collect();
        let right_lines: Vec<&str> = right.lines().collect();
        let Some(left_index) = left_lines.iter().rposition(|line| !line.trim().is_empty()) else {
            continue;
        };
        let Some(right_index) = right_lines.iter().position(|line| !line.trim().is_empty()) else {
            continue;
        };
        let tail = left_lines[left_index].trim_end();
        let head = right_lines[right_index].trim_start();
        // Independent verifier B1: the layout layer already separates a
        // page-top plain title, but this text-only stitch pass used to rejoin
        // it. Mirror the short-line + followed-by-body evidence before the
        // generic stitchable check.
        let next_body = right_lines
            .iter()
            .skip(right_index + 1)
            .map(|line| line.trim())
            .find(|line| !line.is_empty());
        if head_is_plain_title(head, Some(tail), next_body) {
            continue;
        }
        let left_bottom = page_geometries.get(&number).is_some_and(|g| g.tail_bottom);
        if !left_bottom && !tail_ends_open(tail) && !tail_ends_hyphen(tail) {
            continue;
        }
        if repeated.contains(&crate::layout::furniture::mask(tail))
            || repeated.contains(&crate::layout::furniture::mask(head))
            || !stitchable(tail, head)
        {
            continue;
        }
        let joined = join_cjk(tail, head);
        let mut new_left: Vec<String> = left_lines.iter().map(|line| line.to_string()).collect();
        new_left[left_index] = joined;
        let mut new_right: Vec<String> = right_lines.iter().map(|line| line.to_string()).collect();
        new_right.remove(right_index);
        pages.insert(number, new_left.join("\n"));
        pages.insert(number + 1, new_right.join("\n"));
    }
}

/// Measure each flow page's first body line against its modal body margin.
/// Running heads/folios are skipped by the same repeated/folio evidence the
/// prose path uses, so the header stripped later does not hide the body line.
fn page_geometries(
    pages: &[assemble::PageLines],
    page_count: u32,
) -> std::collections::BTreeMap<u32, PageGeometry> {
    use std::collections::{BTreeMap, HashMap, HashSet};
    let min_repeat = if page_count <= 3 { 2 } else { 3 };
    let mut seen: HashMap<String, HashSet<u32>> = HashMap::new();
    for page in pages {
        for line in &page.lines {
            let masked = crate::layout::furniture::mask(line.text.trim());
            let width = masked.chars().filter(|c| !c.is_whitespace()).count();
            if (6..=40).contains(&width) {
                seen.entry(masked).or_default().insert(page.number);
            }
        }
    }
    let repeated: HashSet<String> = seen
        .into_iter()
        .filter(|(_, pages)| pages.len() >= min_repeat)
        .map(|(key, _)| key)
        .collect();

    let mut out = BTreeMap::new();
    for page in pages {
        let body: Vec<&crate::ocr::OcrLine> = page
            .lines
            .iter()
            .filter(|line| {
                let masked = crate::layout::furniture::mask(line.text.trim());
                !repeated.contains(&masked)
                    && !looks_like_folio(&line.text)
                    && !bare_field(&line.text)
            })
            .collect();
        let (Some(first), Some(last)) = (body.first(), body.last()) else {
            out.insert(
                page.number,
                PageGeometry { start: PageStart::Unknown, top_left: false, tail_bottom: false },
            );
            continue;
        };
        let total = body.len();
        let font = (first.quad[2][1] - first.quad[0][1]).abs().max(1.0);
        if total < 2 {
            out.insert(
                page.number,
                PageGeometry { start: PageStart::Unknown, top_left: false, tail_bottom: false },
            );
            continue;
        }
        let body_left = body.iter().map(|line| line_x0(line)).fold(f32::INFINITY, f32::min);
        let start = if line_x0(first) > body_left + crate::layout::indent_tol(font) {
            PageStart::Indented
        } else {
            PageStart::Flush
        };
        let first_top = first.quad.iter().map(|point| point[1]).fold(f32::INFINITY, f32::min);
        let last_bottom = last.quad.iter().map(|point| point[1]).fold(f32::NEG_INFINITY, f32::max);
        let top_left = page.width > 0.0
            && page.height > 0.0
            && line_x0(first) <= 0.5 * page.width
            && first_top <= 0.5 * page.height;
        let tail_bottom = page.height > 0.0 && last_bottom >= 0.85 * page.height;
        out.insert(page.number, PageGeometry { start, top_left, tail_bottom });
    }
    out
}

fn line_x0(line: &crate::ocr::OcrLine) -> f32 {
    line.quad.iter().map(|point| point[0]).fold(f32::INFINITY, f32::min)
}

/// Digit-masked lines repeated on enough pages to be furniture or a repeated
/// test line. The prose path has the same guard; this second pass needs it
/// because it sees only Markdown text.
fn repeated_markdown_lines(
    pages: &std::collections::BTreeMap<u32, String>,
    page_count: u32,
) -> std::collections::HashSet<String> {
    use std::collections::{HashMap, HashSet};
    let min_repeat = if page_count <= 3 { 2 } else { 3 };
    let mut seen: HashMap<String, HashSet<u32>> = HashMap::new();
    for (number, markdown) in pages {
        for line in markdown.lines() {
            let masked = crate::layout::furniture::mask(line.trim());
            let width = masked.chars().filter(|c| !c.is_whitespace()).count();
            if (6..=40).contains(&width) {
                seen.entry(masked).or_default().insert(*number);
            }
        }
    }
    seen.into_iter().filter(|(_, pages)| pages.len() >= min_repeat).map(|(text, _)| text).collect()
}

/// Whether a page-final line continues into a page-opening line.
fn stitchable(tail: &str, head: &str) -> bool {
    if tail.is_empty() || head.is_empty() {
        return false;
    }
    if tail_is_field(tail) {
        return false;
    }
    // Tables and their separators are block boundaries.
    if tail.starts_with('|')
        || head.starts_with('|')
        || tail.starts_with('#')
        || head.starts_with('#')
    {
        return false;
    }
    if head_starts_block(head) {
        return false;
    }
    // A run of Chinese text does not continue into a Latin one: this layer
    // sees text only (no font size or indent), and a script change at a page
    // break is the reliable sign of a new block rather than a cut sentence.
    let tail_cjk = tail
        .chars()
        .rev()
        .find(|c| {
            !c.is_whitespace()
                && !matches!(c, '-' | '\u{2010}' | '\u{2013}' | '\u{2014}' | '\u{AD}')
        })
        .is_some_and(is_cjk);
    let head_cjk = head.chars().find(|c| !c.is_whitespace()).is_some_and(is_cjk);
    if tail_cjk != head_cjk {
        return false;
    }
    !ends_sentence(tail)
}

/// Text-only mirror of layout's page-start `HeadingEvidence` (verifier B1).
/// A page opening is treated as a standalone plain title when it is short, has
/// no clause/sentence punctuation, is not already a recognized block start,
/// and the following line is a body line that is clearly longer. Without this,
/// `stitch_page_breaks` rejoins the title the layout layer just separated,
/// because its merge gate (`tail_bottom` / open punctuation) is the same shape
/// as the layout merge gate.
fn head_is_plain_title(head: &str, tail: Option<&str>, next: Option<&str>) -> bool {
    // A page opening that continues the previous page's sentence is not a
    // title, however short and unpunctuated it looks: the tail already said
    // the sentence runs on (item 331 / audit L4).
    if tail.is_some_and(tail_continues_sentence) {
        return false;
    }
    let t = head.trim();
    let len = t.chars().count();
    if !(2..=24).contains(&len) || !t.chars().any(is_cjk) {
        return false;
    }
    if t.chars().any(|c| {
        matches!(
            c,
            '。' | '．'
                | '.'
                | '！'
                | '!'
                | '？'
                | '?'
                | '；'
                | ';'
                | '：'
                | ':'
                | '，'
                | ','
                | '、'
                | '…'
                | '‥'
        )
    }) {
        return false;
    }
    if head_starts_block(t) || ends_sentence(t) || tail_ends_open(t) || tail_ends_hyphen(t) {
        return false;
    }
    let Some(next) = next.map(str::trim).filter(|n| !n.is_empty()) else {
        return false;
    };
    // A table-of-contents row is a short line with leader dots; the body line
    // under a real title never carries them.
    if next.contains(['…', '‥']) {
        return false;
    }
    let next_len = next.chars().count();
    next_len >= len + 6 && !head_starts_block(next)
}

/// Text-only block-start signals for the per-page Markdown second pass. This
/// is deliberately a subset of `layout::flow`'s geometry-aware rules; it
/// keeps headings, clauses, list items, captions and folios from being
/// absorbed into the previous page.
fn head_starts_block(head: &str) -> bool {
    let t = head.trim_start();
    let mut chars = t.chars();
    let Some(first) = chars.next() else {
        return true;
    };
    if let Some(rest) = t.strip_prefix('[') {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() && rest[digits.len()..].starts_with(']') {
            return true;
        }
    }
    if let Some(rest) = t.strip_prefix('注') {
        if rest.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    if first.is_ascii_digit() {
        while chars.clone().next().is_some_and(|c| c.is_ascii_digit()) {
            chars.next();
        }
        if matches!(chars.next(), Some('.' | ')' | '\u{FF0E}' | '\u{FF09}' | '\u{3001}' | ' ')) {
            return true;
        }
    }
    if first.is_ascii_alphabetic() {
        let mut rest = chars.clone();
        if matches!(rest.next(), Some(')' | '.' | '\u{FF0E}' | '\u{FF09}')) {
            return true;
        }
    }
    if matches!(first, '①'..='⑳') {
        return true;
    }
    if matches!(first, '（' | '(')
        && chars.next().is_some_and(|c| "一二三四五六七八九十".contains(c))
    {
        return true;
    }
    if matches!(first, '—' | '-' | '•' | '*') {
        return true;
    }
    if t.starts_with('第') {
        let rest = &t['第'.len_utf8()..];
        let mut saw = false;
        for c in rest.chars() {
            if "一二三四五六七八九十百零〇0123456789".contains(c) {
                saw = true;
                continue;
            }
            if saw && matches!(c, '条' | '款' | '项' | '章' | '节') {
                return true;
            }
            break;
        }
    }
    for prefix in ["图", "表", "公式", "注：", "注:", "备注：", "备注:"] {
        if let Some(rest) = t.strip_prefix(prefix) {
            let rest = rest.trim_start();
            if matches!(prefix, "注：" | "注:" | "备注：" | "备注:")
                || rest
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit() || ('\u{FF10}'..='\u{FF19}').contains(&c))
            {
                return true;
            }
        }
    }
    let lower = t.to_ascii_lowercase();
    if [
        "figure", "fig.", "fig", "table", "chapter", "section", "part", "article", "appendix",
        "annex",
    ]
    .iter()
    .any(|prefix| {
        lower.strip_prefix(prefix).is_some_and(|rest| {
            rest.chars().next().is_some_and(|c| c.is_ascii_digit() || c.is_whitespace() || c == '.')
        })
    }) {
        return true;
    }
    looks_like_folio(t) || bare_field(t)
}

fn tail_is_field(tail: &str) -> bool {
    let t = tail.trim_end();
    looks_like_folio(t) || bare_field(t)
}

fn looks_like_folio(t: &str) -> bool {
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

fn bare_field(t: &str) -> bool {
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

fn ends_sentence(text: &str) -> bool {
    text.trim_end().ends_with(['。', '！', '？', '.', '!', '?', '”', '’', '）', ')', '】'])
}

/// Soft continuation punctuation at a page tail, mirroring layout's
/// `ends_open || ends_semicolon || ends_colon`: `，、` and dashes, `；` and `：`.
fn tail_continues_sentence(text: &str) -> bool {
    let t = text.trim_end();
    tail_ends_open(t) || tail_ends_hyphen(t) || t.ends_with(['；', ';', '：', ':'])
}

fn tail_ends_open(text: &str) -> bool {
    text.trim_end().ends_with([',', '\u{FF0C}', '\u{3001}'])
}

fn tail_ends_hyphen(text: &str) -> bool {
    text.trim_end().ends_with(['-', '\u{2010}', '\u{2013}', '\u{2014}', '\u{AD}'])
}

/// Joins two text fragments: no space between CJK, one space otherwise.
fn join_cjk(tail: &str, head: &str) -> String {
    let previous = tail.chars().last().unwrap_or(' ');
    let next = head.chars().next().unwrap_or(' ');
    if matches!(previous, '-' | '\u{2010}' | '\u{2013}' | '\u{2014}' | '\u{AD}')
        && tail
            .trim_end_matches(['-', '\u{2010}', '\u{2013}', '\u{2014}', '\u{AD}'])
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && next.is_ascii_alphabetic()
    {
        let prefix = tail.trim_end_matches(['-', '\u{2010}', '\u{2013}', '\u{2014}', '\u{AD}']);
        let word = prefix
            .split(|c: char| !c.is_alphabetic())
            .next_back()
            .unwrap_or("")
            .to_ascii_lowercase();
        let keep =
            ["self", "non", "cross", "well", "quasi", "anti", "semi", "ex", "half", "all", "co"]
                .contains(&word.as_str());
        if keep {
            return format!("{prefix}-{head}");
        }
        return format!("{prefix}{head}");
    }
    if is_cjk(previous) || is_cjk(next) || previous == '-' {
        format!("{tail}{head}")
    } else {
        format!("{tail} {head}")
    }
}

fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{3000}'..='\u{303F}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'
        | '\u{FF00}'..='\u{FFEF}' | '\u{20000}'..='\u{2FA1F}')
}

/// The line that opens most pages (the running head), if any.
fn dominant_header(pages: &std::collections::BTreeMap<u32, String>) -> Option<String> {
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for markdown in pages.values() {
        let Some(first) = markdown.lines().find(|line| !line.trim().is_empty()) else {
            continue;
        };
        if let Some(key) = header_key(first) {
            *counts.entry(key).or_default() += 1;
        }
    }
    let threshold = (pages.len() / 5).max(2);
    counts
        .into_iter()
        .filter(|(_, count)| *count >= threshold)
        .max_by_key(|(_, count)| *count)
        .map(|(key, _)| key)
}

/// Drops bare folios, running heads and confirmed watermark words from a
/// page's Markdown edges.
///
/// Only the first and last three content lines are considered for furniture,
/// so a number or title inside the body is never touched. Watermark words are
/// removed wherever they occur (pdf-inspector joins them into table cells).
fn strip_edge_furniture(
    markdown: &str,
    header: Option<&str>,
    watermark_tokens: &[String],
    inspector_table_markdown: bool,
) -> String {
    let mut markdown = markdown.to_string();
    for token in watermark_tokens {
        if markdown.contains(token.as_str()) {
            markdown = markdown.replace(token.as_str(), "");
        }
    }
    let markdown = markdown
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n");
    let lines: Vec<&str> = markdown.lines().collect();
    let content: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, _)| index)
        .collect();
    let mut drop = vec![false; lines.len()];
    // A running head is a standalone line wherever it lands: a page that opens
    // with a table can push its head past the edge window.
    if let Some(head) = header {
        for (index, line) in lines.iter().enumerate() {
            if header_key(line).as_deref() == Some(head) {
                drop[index] = true;
            }
        }
    }
    // A table page's Markdown starts with the page head before the first
    // heading/table row. Heads vary per page, so the repetition-based
    // `header` match cannot see them; anything short and non-Markdown before
    // the first heading or pipe row is that page's head.
    //
    // Only pdf-inspector's table Markdown needs this: it bypasses the
    // assembler, which removes OCR pages' furniture by geometry. Applying it
    // to an OCR page deleted real short intro lines above the table
    // ("十八、横版表格" + the sentence introducing it).
    if inspector_table_markdown && markdown.contains('|') {
        for &index in &content {
            let text = lines[index].trim();
            if text.starts_with('#') || text.starts_with('|') {
                break;
            }
            if text.chars().count() <= 40 {
                drop[index] = true;
            } else {
                break;
            }
        }
    }
    let edges = content.iter().take(3).chain(content.iter().rev().take(3));
    for &index in edges {
        let text = lines[index].trim();
        // 代价说明：年份（"2023"）单独出现在页边缘时也会被当成 folio 删掉——
        // 实测 GJB/扫描件语料里页边缘的短数字几乎都是页码，取舍成立。
        let bare_folio = !text.is_empty()
            && (crate::ocr::assemble::looks_like_folio(text)
                || (text.chars().count() <= 6
                    && text.chars().all(|c| {
                        c.is_ascii_digit() || matches!(c, 'I' | 'V' | 'X' | 'i' | 'v' | 'x')
                    })));
        if bare_folio {
            drop[index] = true;
        }
    }
    lines
        .iter()
        .enumerate()
        .filter(|(index, _)| !drop[*index])
        .map(|(_, line)| *line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Canonical short-line key for a running head: heading/list markers and
/// emphasis stripped, dashes folded, whitespace removed. `None` for long lines
/// (body text that happens to open a page).
fn header_key(line: &str) -> Option<String> {
    let stripped = line.trim().trim_start_matches(['#', '*', '_', ' ']).trim();
    let key = normalized(stripped);
    (key.chars().count() <= 30 && !key.is_empty()).then_some(key)
}

/// Whitespace-free, dash-folded form used for furniture comparisons.
fn normalized(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '\u{2014}' | '\u{2013}' | '\u{2015}' | '\u{2212}' => '-',
            _ => c,
        })
        .collect()
}

/// Splits pages into maximal runs of consecutive page numbers.
fn consecutive_runs(pages: &[assemble::PageLines]) -> Vec<&[assemble::PageLines]> {
    let mut runs = Vec::new();
    let mut start = 0usize;
    for index in 1..pages.len() {
        if pages[index].number != pages[index - 1].number + 1 {
            runs.push(&pages[start..index]);
            start = index;
        }
    }
    if start < pages.len() {
        runs.push(&pages[start..]);
    }
    runs
}

/// Keeps the native (text-layer) lines of a recognized scanned page that the
/// recognition missed, alongside the recognized lines.
fn store_ocr_page(
    pages: &mut BTreeMap<u32, assemble::PageLines>,
    page_boxes: &BTreeMap<u32, (f32, f32)>,
    number: u32,
    width: u32,
    height: u32,
    mut lines: Vec<crate::ocr::OcrLine>,
    min_confidence: f32,
) {
    lines.retain(|line| line.confidence >= min_confidence);
    // A scanned page can still carry real native text (a summary block or
    // header note written by the scanning tool) besides the stray watermark
    // lines. Keep every native line the recognition did not already read,
    // mapped into the rendered pixel space, so a page is never "OCR *or* text
    // layer" (PR #61's richer-reading idea).
    let native = pages.get(&number).map(|page| page.lines.as_slice()).unwrap_or(&[]);
    let merged =
        merge_native_into_ocr(native, lines, (width, height), page_boxes.get(&number).copied());
    pages.insert(
        number,
        assemble::PageLines { number, width: width as f32, height: height as f32, lines: merged },
    );
}

/// `ANYDOC_PDF_DIRECT=off|0|false` disables direct page-image extraction, so
/// the render path can be compared or used as an escape hatch on a document
/// whose embedded image turns out not to match its rendering.
fn direct_images_enabled() -> bool {
    match std::env::var("ANYDOC_PDF_DIRECT") {
        Ok(value) => !matches!(value.trim(), "off" | "0" | "false" | "no"),
        Err(_) => true,
    }
}
/// Recognizes every scanned page, using the bounded cross-page det/rec
/// pipeline when configured and falling back to page-at-a-time otherwise.
///
/// The pipeline defaults to `auto` (`ANYDOC_CROSS_PAGE`); with it off — or for
/// short documents, engines without cross-page support, or a window that would
/// exceed the memory budget — this is exactly the previous serial path. A
/// streaming failure discards the partial result and re-runs serially, so a
/// fallback can never mix two runs.
fn recognize_scanned_pages(
    engine: &dyn LocalOcr,
    document: &PdfDocument,
    config: &RenderConfig,
    flagged: &[u32],
    boxes: &BTreeMap<u32, (f32, f32)>,
    direct: Option<&DirectDocument>,
    native_text_pages: &std::collections::BTreeSet<u32>,
    pages: &mut BTreeMap<u32, assemble::PageLines>,
    options: &OcrOptions,
) -> Result<(), OcrError> {
    // Classification is cheap: it inflates the page's content stream only.
    // Pages that fail (text layer, several images, rotation, low DPI, …) are
    // simply rendered, so a fallback is always correct.
    let mut plans: BTreeMap<u32, DirectPlan> = BTreeMap::new();
    if let Some(direct) = direct {
        for &number in flagged {
            if native_text_pages.contains(&number) {
                if options.timing {
                    log::info!("PDF page {number}: render (text layer)");
                }
                continue;
            }
            match direct.plan(number) {
                Ok(plan) => {
                    plans.insert(number, plan);
                }
                Err(reason) => {
                    if options.timing {
                        log::info!("PDF page {number}: render ({reason})");
                    }
                }
            }
        }
    }
    let pipeline = PagePipelineConfig::from_env();
    let window_bytes = pipeline_window_bytes(boxes, flagged, options.dpi, pipeline.window, &plans);
    // `--timing` is per-page and the streaming engine reports lines only, so
    // keep the page-at-a-time path when the stage breakdown was requested.
    let window = if options.timing {
        None
    } else {
        pipeline.plan(flagged.len(), engine.supports_page_pipeline(), window_bytes)
    };
    if let Some(window) = window {
        let mut source = PdfPageSource::new(document, config, flagged, direct, &plans);
        let recognized = engine.recognize_pages_streaming(flagged.len(), window, &mut source);
        let sizes = std::mem::take(&mut source.sizes);
        match recognized {
            Ok(recognized) if recognized.len() == flagged.len() => {
                for (index, (number, lines)) in flagged.iter().zip(recognized).enumerate() {
                    let (width, height) = sizes
                        .get(index)
                        .copied()
                        .flatten()
                        .unwrap_or_else(|| estimated_page_size(boxes, *number, options.dpi));
                    // Rotated pages are re-rendered and recognized upright:
                    // the streaming pass saw sideways glyphs.
                    let (width, height, lines) = if assemble::page_turn(&lines).is_some() {
                        let (w, h, rgb, _) = page_pixels(
                            document,
                            config,
                            *number,
                            direct,
                            plans.get(number),
                            false,
                        )?;
                        crate::ocr::recognize_page_upright(engine, w, h, &rgb)?
                    } else {
                        (width, height, lines)
                    };
                    store_ocr_page(
                        pages,
                        boxes,
                        *number,
                        width,
                        height,
                        lines,
                        options.min_confidence,
                    );
                }
                return Ok(());
            }
            Ok(recognized) => log::warn!(
                "cross-page OCR returned {} pages for {}; falling back to one page at a time",
                recognized.len(),
                flagged.len()
            ),
            Err(error) => {
                log::warn!("cross-page OCR failed ({error}); falling back to one page at a time")
            }
        }
    }
    let render_ahead = !options.timing
        && flagged.len() > 1
        && std::thread::available_parallelism().map(|cores| cores.get()).unwrap_or(1) > 1;
    if render_ahead {
        struct RenderJob {
            number: u32,
            width: u32,
            height: u32,
            rgb: Vec<u8>,
            embedded: bool,
        }
        struct PageDone {
            number: u32,
            width: u32,
            height: u32,
            lines: Vec<crate::ocr::OcrLine>,
        }

        let (job_tx, job_rx) = mpsc::sync_channel::<RenderJob>(1);
        let (done_tx, done_rx) = mpsc::channel::<(u32, Result<PageDone, OcrError>)>();
        let mut results = Vec::with_capacity(flagged.len());
        std::thread::scope(|scope| -> Result<(), OcrError> {
            scope.spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let outcome = if job.embedded {
                        crate::ocr::recognize_page_upright(engine, job.width, job.height, &job.rgb)
                    } else {
                        crate::ocr::recognize_page_upright_rendered(
                            engine, job.width, job.height, &job.rgb,
                        )
                    };
                    let outcome = outcome.map(|(width, height, lines)| PageDone {
                        number: job.number,
                        width,
                        height,
                        lines,
                    });
                    if done_tx.send((job.number, outcome)).is_err() {
                        break;
                    }
                }
            });

            for &number in flagged {
                let (width, height, rgb, embedded) =
                    page_pixels(document, config, number, direct, plans.get(&number), false)?;
                if job_tx.send(RenderJob { number, width, height, rgb, embedded }).is_err() {
                    return Err(OcrError::Engine("render-ahead OCR worker stopped early".into()));
                }
                while let Ok((_, outcome)) = done_rx.try_recv() {
                    results.push(outcome?);
                }
            }
            drop(job_tx);
            for _ in 0..flagged.len() {
                match done_rx.recv() {
                    Ok((_, outcome)) => results.push(outcome?),
                    Err(_) => break,
                }
            }
            Ok(())
        })?;
        if results.len() != flagged.len() {
            return Err(OcrError::Engine(format!(
                "render-ahead OCR returned {} pages for {}",
                results.len(),
                flagged.len()
            )));
        }
        results.sort_by_key(|page| page.number);
        for page in results {
            store_recognized_page(
                pages,
                boxes,
                page.number,
                page.width,
                page.height,
                page.lines,
                options.min_confidence,
            );
        }
        return Ok(());
    }
    for &number in flagged {
        let (width, height, rgb, embedded) =
            page_pixels(document, config, number, direct, plans.get(&number), options.timing)?;
        let page_started = std::time::Instant::now();
        let (width, height, lines, timings) = if options.timing {
            let (width, height, lines, timings) = if embedded {
                crate::ocr::recognize_page_upright_timed(engine, width, height, &rgb)?
            } else {
                crate::ocr::recognize_page_upright_rendered_timed(engine, width, height, &rgb)?
            };
            (width, height, lines, Some(timings))
        } else if embedded {
            let (width, height, lines) =
                crate::ocr::recognize_page_upright(engine, width, height, &rgb)?;
            (width, height, lines, None)
        } else {
            let (width, height, lines) =
                crate::ocr::recognize_page_upright_rendered(engine, width, height, &rgb)?;
            (width, height, lines, None)
        };
        if options.timing {
            let wall = millis(page_started.elapsed());
            match timings {
                Some(timings) => {
                    log::info!("OCR timing page {number}: {} wall={wall:.2}ms", timings.describe())
                }
                None => log::info!("OCR timing page {number}: {wall:.2}ms"),
            }
        }
        store_recognized_page(pages, boxes, number, width, height, lines, options.min_confidence);
    }
    Ok(())
}

/// Store one recognized page, retaining confident lines and merging the
/// extractor's native lines into the same reading frame.
fn store_recognized_page(
    pages: &mut BTreeMap<u32, assemble::PageLines>,
    boxes: &BTreeMap<u32, (f32, f32)>,
    number: u32,
    width: u32,
    height: u32,
    mut lines: Vec<crate::ocr::OcrLine>,
    min_confidence: f32,
) {
    lines.retain(|line| line.confidence >= min_confidence);
    let native = pages.get(&number).map(|page| page.lines.as_slice()).unwrap_or(&[]);
    let merged = merge_native_into_ocr(native, lines, (width, height), boxes.get(&number).copied());
    pages.insert(
        number,
        assemble::PageLines { number, width: width as f32, height: height as f32, lines: merged },
    );
}

/// Pixels for one page: the embedded image when it passed classification,
/// otherwise a pdfium render.
///
/// Both paths return the same full-page RGB frame, so nothing downstream has
/// to know which one ran. `timing` logs the path and its cost.
fn page_pixels(
    document: &PdfDocument,
    config: &RenderConfig,
    number: u32,
    direct: Option<&DirectDocument>,
    plan: Option<&DirectPlan>,
    timing: bool,
) -> Result<(u32, u32, Vec<u8>, bool), OcrError> {
    if let (Some(direct), Some(plan)) = (direct, plan) {
        // On failure `pixels` already logged the reason; the render below is
        // the correct fallback, not an error the caller should see.
        if let Ok(pixels) = direct.pixels(plan, number, timing) {
            return Ok((pixels.width, pixels.height, pixels.rgb, true));
        }
    }
    let started = std::time::Instant::now();
    let page = render_page(document, config, number)?;
    if timing {
        log::info!("PDF page {number}: render {} ms", millis(started.elapsed()));
    }
    Ok((page.0, page.1, page.2, false))
}

/// Renders one PDF page to tightly packed RGB.
fn render_page(
    document: &PdfDocument,
    config: &RenderConfig,
    number: u32,
) -> Result<(u32, u32, Vec<u8>), OcrError> {
    let index = (number as usize).saturating_sub(1);
    let page = document
        .page(index)
        .map_err(|error| OcrError::Engine(format!("pdfium page {number}: {error}")))?;
    let rendered = page
        .render(config)
        .map_err(|error| OcrError::Engine(format!("pdfium page {number}: {error}")))?;
    let (width, height) = (rendered.width(), rendered.height());
    let rgb = to_rgb(rendered.pixels(), rendered.stride(), width, height, rendered.format());
    Ok((width, height, rgb))
}

/// Renders scanned pages on demand, so the cross-page pipeline keeps only its
/// window of page buffers alive. Runs on the thread that drives recognition;
/// the PDF document is never touched concurrently.
struct PdfPageSource<'a> {
    document: &'a PdfDocument,
    config: &'a RenderConfig,
    numbers: &'a [u32],
    /// Direct-image extractor and the pages that passed classification.
    direct: Option<&'a DirectDocument>,
    plans: &'a BTreeMap<u32, DirectPlan>,
    /// Rendered size per requested page, filled as pages are handed out.
    sizes: Vec<Option<(u32, u32)>>,
}

impl<'a> PdfPageSource<'a> {
    fn new(
        document: &'a PdfDocument,
        config: &'a RenderConfig,
        numbers: &'a [u32],
        direct: Option<&'a DirectDocument>,
        plans: &'a BTreeMap<u32, DirectPlan>,
    ) -> Self {
        Self { document, config, numbers, direct, plans, sizes: vec![None; numbers.len()] }
    }
}

impl PageSource for PdfPageSource<'_> {
    fn page(&mut self, index: usize) -> Result<PagePixels, OcrError> {
        let number = *self.numbers.get(index).ok_or_else(|| {
            OcrError::Engine(format!("cross-page OCR asked for unknown page #{index}"))
        })?;
        let (width, height, rgb, embedded) = page_pixels(
            self.document,
            self.config,
            number,
            self.direct,
            self.plans.get(&number),
            false,
        )?;
        // The page-at-a-time path cleans the page before recognition
        // (`recognize_page_upright`). The cross-page pipeline hands pixels to
        // the engine directly, so clean here too: without it the streaming
        // pass recognizes the low-contrast watermark and merges/splits lines
        // differently from every other frontend.
        let cleaned = if embedded {
            crate::ocr::preprocess::clean_for_ocr_force(width, height, &rgb)
        } else {
            crate::ocr::preprocess::clean_for_ocr(width, height, &rgb)
        };
        let rgb = cleaned.unwrap_or(rgb);
        self.sizes[index] = Some((width, height));
        Ok(PagePixels { width, height, rgb })
    }
}

/// Estimated RGB bytes one in-flight window holds: the largest scanned page at
/// the configured DPI times the window.
fn pipeline_window_bytes(
    boxes: &BTreeMap<u32, (f32, f32)>,
    flagged: &[u32],
    dpi: f32,
    window: usize,
    plans: &BTreeMap<u32, DirectPlan>,
) -> usize {
    let largest = flagged
        .iter()
        .map(|number| {
            // Direct images keep their native resolution, which is usually
            // higher than the configured render DPI; budget for the larger.
            let (width, height) = plans
                .get(number)
                .map(|plan| (plan.width, plan.height))
                .unwrap_or_else(|| estimated_page_size(boxes, *number, dpi));
            (width as usize).saturating_mul(height as usize).saturating_mul(3)
        })
        .max()
        .unwrap_or(0);
    largest.saturating_mul(window)
}

/// Page size in pixels at `dpi`, falling back to A4 when the page box is
/// unknown.
fn estimated_page_size(boxes: &BTreeMap<u32, (f32, f32)>, number: u32, dpi: f32) -> (u32, u32) {
    let (width, height) = boxes.get(&number).copied().unwrap_or((595.0, 842.0));
    let scale = dpi.max(1.0) as f64 / 72.0;
    let pixels = |points: f32| {
        (f64::from(points.max(1.0)) * scale).ceil().clamp(1.0, f64::from(u32::MAX)) as u32
    };
    (pixels(width), pixels(height))
}

/// Keeps the native (text-layer) lines of a scanned page that the recognition
/// missed, alongside the recognized lines.
///
/// `native` is in PDF points measured from the page's top edge; `ocr` is in
/// rendered pixels. A native line that overlaps a recognized line was read by
/// the OCR already (a watermark usually is) and is dropped as a duplicate; the
/// rest is rescaled into the pixel space and appended, so a native block the
/// recognition skipped — small type, a region it misread — survives.
fn merge_native_into_ocr(
    native: &[crate::ocr::OcrLine],
    mut ocr: Vec<crate::ocr::OcrLine>,
    rendered: (u32, u32),
    page_points: Option<(f32, f32)>,
) -> Vec<crate::ocr::OcrLine> {
    if native.is_empty() {
        return ocr;
    }
    let Some((points_w, points_h)) = page_points.filter(|(w, h)| *w > 0.0 && *h > 0.0) else {
        return ocr;
    };
    let (scale_x, scale_y) = (rendered.0 as f32 / points_w, rendered.1 as f32 / points_h);
    let bounds = |line: &crate::ocr::OcrLine| {
        let xs = line.quad.iter().map(|p| p[0]);
        let ys = line.quad.iter().map(|p| p[1]);
        (
            xs.clone().fold(f32::INFINITY, f32::min),
            ys.clone().fold(f32::INFINITY, f32::min),
            xs.fold(f32::NEG_INFINITY, f32::max),
            ys.fold(f32::NEG_INFINITY, f32::max),
        )
    };
    for mut line in native.iter().cloned() {
        for point in line.quad.iter_mut() {
            point[0] *= scale_x;
            point[1] *= scale_y;
        }
        let (x0, y0, x1, y1) = bounds(&line);
        let area = (x1 - x0).max(1.0) * (y1 - y0).max(1.0);
        let duplicated = ocr.iter().any(|other| {
            let (ox0, oy0, ox1, oy1) = bounds(other);
            let overlap =
                (x1.min(ox1) - x0.max(ox0)).max(0.0) * (y1.min(oy1) - y0.max(oy0)).max(0.0);
            overlap >= 0.5 * area
        });
        if !duplicated {
            line.confidence = 1.0;
            ocr.push(line);
        }
    }
    ocr
}

/// The fill colour shared by every item of a line, if they agree.
///
/// pdf-inspector merges runs into one item and keeps the first run's colour;
/// a line is only treated as coloured when all its items still agree, so a
/// watermark merged into a black body line does not turn the body grey.
fn first_color(items: &[pdf_inspector::TextItem]) -> Option<[u8; 3]> {
    let mut colors = items.iter().filter_map(|item| item.fill_color);
    let first = colors.next()?;
    if colors.all(|color| color == first) { Some(first) } else { None }
}

/// Text-layer items of one page, grouped into lines with top-left pixel boxes.
fn text_lines(
    items: Vec<pdf_inspector::TextItem>,
    page_height: f32,
    alpha: Option<f32>,
) -> Vec<crate::ocr::OcrLine> {
    // Group by writing angle first. pdf-inspector's preserving grouper puts
    // same-baseline items on one line regardless of rotation, so a diagonal
    // watermark item and a horizontal body line can become one diagonally
    // spanning line — and the direction filter then deletes the body text
    // together with the watermark. Keeping angles in separate buckets keeps
    // the watermark a watermark and the body line horizontal.
    let mut buckets: BTreeMap<i32, Vec<pdf_inspector::TextItem>> = BTreeMap::new();
    for item in items {
        let bucket = ((item.rotation / 5.0).round() as i32).rem_euclid(72);
        buckets.entry(bucket).or_default().push(item);
    }
    let mut out = Vec::new();
    for (_, items) in buckets {
        for line in pdf_inspector::extractor::group_into_lines_preserving_all_text(items) {
            // The preserving grouper merges same-baseline items across a column
            // gutter into one run (two-column pages read as one line). Split a
            // line into runs wherever the horizontal gap is far wider than a
            // space, so the column/paragraph logic downstream sees the gutter.
            // The run→line rules live in one place for every frontend:
            // `assemble::group_runs` (also used by OFD and recognition output).
            let mut items = line.items.clone();
            items.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
            let runs: Vec<crate::ocr::OcrLine> = items
                .iter()
                .map(|item| crate::ocr::OcrLine {
                    text: item.text.clone(),
                    confidence: 1.0,
                    quad: text_item_quad(
                        item.x,
                        item.y,
                        item.width,
                        item.height,
                        item.rotation,
                        page_height,
                    ),
                    size: Some(item.height.max(1.0)),
                    source: crate::layout::TextSource::TextLayer,
                    fill_color: item.fill_color,
                    alpha,
                })
                .collect();
            for segment in crate::ocr::assemble::group_runs(&runs) {
                let segment: Vec<pdf_inspector::TextItem> =
                    segment.into_iter().map(|index| items[index].clone()).collect();
                push_text_line(&mut out, segment, &line, page_height, alpha);
            }
        }
    }
    out
}

/// Quad for one extracted text item or one grouped line.
///
/// `x0..x1, y0..y1` is the extractor's axis-aligned box in PDF points, which
/// already contains the rotated text. `rotation` is the baseline angle, so the
/// quad is a rectangle of the same box turned about its centre: the first edge
/// follows the baseline (the layout reads direction and skew from it) while
/// the box itself keeps the real position and size.
fn text_item_quad(
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    rotation: f32,
    page_height: f32,
) -> [[f32; 2]; 4] {
    text_layer_quad(x, y, x + width, y + height, rotation, page_height)
}

fn text_layer_quad(
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    rotation: f32,
    page_height: f32,
) -> [[f32; 2]; 4] {
    let width = (x1 - x0).abs().max(0.1);
    let height = (y1 - y0).abs().max(0.1);
    if rotation.abs() <= 0.5 {
        return [
            [x0, page_height - y1],
            [x1, page_height - y1],
            [x1, page_height - y0],
            [x0, page_height - y0],
        ];
    }
    let (sin, cos) = rotation.to_radians().sin_cos();
    let (a, b) = (cos.abs(), sin.abs());
    // w = length*a + thickness*b; h = length*b + thickness*a.
    let det = a * a - b * b;
    let (length, thickness) = if det.abs() > 0.2 {
        let length = (width * a - height * b) / det;
        let thickness = (height * a - width * b) / det;
        if length.is_finite() && thickness.is_finite() && length > 0.5 && thickness > 0.5 {
            (length, thickness)
        } else {
            (width.max(height), width.min(height))
        }
    } else {
        // Near 45° the box cannot separate a long thin line from a small
        // square; keep the box's size so the diagonal still reaches the
        // watermark filter.
        (width.max(height), width.min(height))
    };
    let (cx, cy) = (x0 + width / 2.0, y0 + height / 2.0);
    let ux = cos * length / 2.0;
    let uy = sin * length / 2.0;
    let vx = -sin * thickness / 2.0;
    let vy = cos * thickness / 2.0;
    [
        (cx - ux - vx, cy - uy - vy),
        (cx + ux - vx, cy + uy - vy),
        (cx + ux + vx, cy + uy + vy),
        (cx - ux + vx, cy - uy + vy),
    ]
    // PDF space grows up from the bottom-left; the assembler and the OCR
    // frontends work in pixels from the top-left.
    .map(|(x, y)| [x, page_height - y])
}

fn push_text_line(
    out: &mut Vec<crate::ocr::OcrLine>,
    items: Vec<pdf_inspector::TextItem>,
    source: &pdf_inspector::types::TextLine,
    page_height: f32,
    alpha: Option<f32>,
) {
    if items.is_empty() {
        return;
    }
    let line = pdf_inspector::types::TextLine {
        items,
        y: source.y,
        page: source.page,
        adaptive_threshold: source.adaptive_threshold,
    };
    // pdf-inspector infers inter-item spaces; a Chinese text layer needs the
    // same spacing repair as recognition before it enters the layout.
    let text = crate::ocr::assemble::normalize_line(&line.text());
    if text.trim().is_empty() {
        return;
    }
    let mut x0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y0 = f32::INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    let mut sizes: Vec<f32> = Vec::with_capacity(line.items.len());
    for item in &line.items {
        x0 = x0.min(item.x);
        x1 = x1.max(item.x + item.width);
        y0 = y0.min(item.y);
        y1 = y1.max(item.y + item.height);
        if item.font_size > 0.0 {
            sizes.push(item.font_size);
        }
    }
    // The line's effective font size: the median of its runs' sizes, so a
    // superscript does not decide it.
    sizes.sort_by(f32::total_cmp);
    let size = sizes.get(sizes.len() / 2).copied();
    // A run's `rotation` is the angle of its baseline. The extractor's
    // width/height are the axis-aligned box of the *rotated* text, so the
    // reading direction is encoded in a true rotated rectangle with the same
    // box: rotating the box a second time (as this used to) turned a vertical
    // 11×172 line into a horizontal 172×11 one and scrambled the page.
    let rotation = line
        .items
        .iter()
        .max_by(|a, b| a.text.chars().count().cmp(&b.text.chars().count()))
        .map(|item| item.rotation)
        .unwrap_or(0.0);
    let quad = text_layer_quad(x0, y0, x1, y1, rotation, page_height);
    out.push(crate::ocr::OcrLine {
        text,
        confidence: 1.0,
        quad,
        size,
        source: crate::layout::TextSource::TextLayer,
        fill_color: first_color(&line.items),
        alpha,
    });
}

/// Minimum text-fill alpha per 1-based page, from the page's ExtGState.
///
/// PDF text items in pdf-inspector carry fill colour but not the graphics
/// state alpha; a visible watermark is usually painted with `/ca < 1`, and
/// that is the only per-item signal left when its colour is close to black.
/// The value is page-level: the content stream is checked for a `gs` operator
/// so an unused transparent state does not mark an opaque page.
fn page_text_alpha(document: &lopdf::Document) -> BTreeMap<u32, f32> {
    let mut out = BTreeMap::new();
    for (number, id) in document.get_pages() {
        let Ok(dict) = document.get_dictionary(id) else {
            continue;
        };
        let content = document.get_page_content(id);
        if !content.windows(3).any(|w| w == b" gs") {
            continue;
        }
        let mut alpha = 1.0f32;
        let mut current = Some(dict);
        let mut depth = 0;
        while let Some(page) = current {
            depth += 1;
            if depth > 32 {
                break;
            }
            let Some(resources) =
                page.get(b"Resources").ok().and_then(|o| resolve_dict(&document, o))
            else {
                current = page.get(b"Parent").ok().and_then(|o| resolve_dict(&document, o));
                continue;
            };
            let Some(states) =
                resources.get(b"ExtGState").ok().and_then(|o| resolve_dict(&document, o))
            else {
                break;
            };
            for (_, value) in states.iter() {
                let Some(state) = resolve_dict(&document, value) else {
                    continue;
                };
                for key in [b"ca".as_slice(), b"CA".as_slice()] {
                    if let Ok(value) = state.get(key) {
                        let value =
                            value.as_float().ok().or_else(|| value.as_i64().ok().map(|v| v as f32));
                        if let Some(value) = value {
                            alpha = alpha.min(value.clamp(0.0, 1.0));
                        }
                    }
                }
            }
            break;
        }
        if alpha < 0.999 {
            out.insert(number, alpha);
        }
    }
    out
}

fn resolve_dict<'a>(
    document: &'a lopdf::Document,
    object: &'a lopdf::Object,
) -> Option<&'a lopdf::Dictionary> {
    match object {
        lopdf::Object::Dictionary(dict) => Some(dict),
        lopdf::Object::Reference(id) => document.get_dictionary(*id).ok(),
        _ => None,
    }
}

/// Folds a 0..360 text rotation to its acute angle to the horizontal axis.
fn acute_degrees(rotation: f32) -> f32 {
    let folded = rotation.rem_euclid(180.0);
    folded.min(180.0 - folded)
}

/// Diagonal band that marks a watermark, relative to the text axis.
/// 8° and 82° are inside; 0°, 90° and 180° are body directions.
fn is_watermark_angle(acute: f32) -> bool {
    (5.0..85.0).contains(&acute)
}

/// MediaBox size per 1-based page.
fn page_boxes(document: &lopdf::Document, page_count: u32) -> BTreeMap<u32, (f32, f32)> {
    let mut out = BTreeMap::new();
    let page_map = document.get_pages();
    for number in 1..=page_count {
        let Some(id) = page_map.get(&number).copied() else {
            continue;
        };
        let Ok(dict) = document.get_dictionary(id) else {
            continue;
        };
        let Ok(object) = dict.get(b"MediaBox") else {
            continue;
        };
        let Ok(array) = object.as_array() else {
            continue;
        };
        let numbers: Vec<f32> = array
            .iter()
            .filter_map(|value| {
                value.as_float().ok().or_else(|| value.as_i64().ok().map(|v| v as f32))
            })
            .collect();
        if numbers.len() == 4 {
            // 退化 MediaBox（宽/高 ≤ 0，负数是合法写法但渲染/布局都会错）：
            // 与缺 MediaBox 一致地退回 A4，让 clamp 逻辑只在一处生效。
            let (w, h) = (numbers[2] - numbers[0], numbers[3] - numbers[1]);
            let size = if w > 0.0 && h > 0.0 { (w, h) } else { (595.0, 842.0) };
            out.insert(number, size);
        }
    }
    out
}

/// Normalizes a pdfium pixel buffer to packed RGB8.
fn to_rgb(pixels: &[u8], stride: usize, width: u32, height: u32, format: PixelFormat) -> Vec<u8> {
    let width = width as usize;
    let height = height as usize;
    let mut out = Vec::with_capacity(width * height * 3);
    match format {
        PixelFormat::Bgra8 | PixelFormat::Rgba8 => {
            let bgra = matches!(format, PixelFormat::Bgra8);
            for row in 0..height {
                let line = &pixels[row * stride..row * stride + width * 4];
                for chunk in line.as_chunks::<4>().0 {
                    let (r, b) = if bgra { (chunk[2], chunk[0]) } else { (chunk[0], chunk[2]) };
                    out.extend_from_slice(&[r, chunk[1], b]);
                }
            }
        }
        PixelFormat::Bgr8 => {
            for row in 0..height {
                let line = &pixels[row * stride..row * stride + width * 3];
                for chunk in line.as_chunks::<3>().0 {
                    out.extend_from_slice(&[chunk[2], chunk[1], chunk[0]]);
                }
            }
        }
        PixelFormat::Gray8 => {
            for row in 0..height {
                let line = &pixels[row * stride..row * stride + width];
                for &value in line {
                    out.extend_from_slice(&[value, value, value]);
                }
            }
        }
        other => {
            log::warn!("pdfium pixel format {other:?} not handled; rendering blank");
            out.resize(width * height * 3, 0);
        }
    }
    out
}
#[cfg(test)]
mod tests {
    use super::*;

    fn all_flush(
        pages: &std::collections::BTreeMap<u32, String>,
    ) -> std::collections::BTreeMap<u32, PageGeometry> {
        pages
            .keys()
            .map(|number| {
                (
                    *number,
                    PageGeometry { start: PageStart::Flush, top_left: true, tail_bottom: true },
                )
            })
            .collect()
    }

    fn item(text: &str, x: f32, width: f32, y: f32) -> pdf_inspector::TextItem {
        pdf_inspector::TextItem {
            text: text.to_string(),
            x,
            y,
            width,
            height: 10.0,
            rotation: 0.0,
            advance_known: true,
            font: "F1".to_string(),
            font_tag: "F1".to_string(),
            legacy_symbol_rewrite: false,
            font_size: 10.0,
            page: 1,
            is_bold: false,
            is_italic: false,
            font_weight: None,
            bold_source: None,
            fixed_pitch: None,
            fill_color: None,
            stroke_color: None,
            render_mode: None,
            is_underline: false,
            is_strikeout: false,
            layout_strikeout: false,
            item_type: pdf_inspector::types::ItemType::Text,
            mcid: None,
            baseline_shift: 0.0,
        }
    }

    #[test]
    fn watermark_angles_cover_negative_and_near_axis_boundaries() {
        // -30° comes back as 330° from the content stream; the old
        // rem_euclid(180) check turned it into 150° and missed it.
        assert!(is_watermark_angle(acute_degrees(330.0)));
        assert!(is_watermark_angle(acute_degrees(-30.0)));
        assert!(is_watermark_angle(acute_degrees(8.0)));
        assert!(is_watermark_angle(acute_degrees(82.0)));
        assert!(!is_watermark_angle(acute_degrees(0.0)));
        assert!(!is_watermark_angle(acute_degrees(90.0)));
        assert!(!is_watermark_angle(acute_degrees(180.0)));
    }

    #[test]
    fn text_layer_items_on_one_baseline_form_a_line() {
        // The shared run→line grouper (also used by OFD text objects) must
        // keep PDF prose in one line, not item-sized fragments.
        let lines = text_lines(
            vec![item("正文第一行", 10.0, 60.0, 700.0), item("继续", 70.0, 20.0, 700.0)],
            800.0,
            None,
        );
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "正文第一行继续");
    }

    #[test]
    fn diagonal_and_horizontal_items_do_not_share_a_line() {
        // The preserving grouper used to put a 30° watermark item and a
        // same-baseline body line on one diagonal line, so the direction
        // filter deleted the body text with the watermark.
        let body = item("八、回归口径", 60.0, 120.0, 400.0);
        let mut watermark = item("祝贺光辉公司", 60.0, 400.0, 400.0);
        watermark.rotation = 30.0;
        watermark.height = 400.0;
        let lines = text_lines(vec![body, watermark], 800.0, None);
        use crate::ocr::assemble::skew_degrees;
        let body_line =
            lines.iter().find(|line| line.text.contains("回归口径")).expect("body line");
        assert!(
            skew_degrees(body_line) < 5.0,
            "body line kept its angle: {}",
            skew_degrees(body_line)
        );
        let watermark_line =
            lines.iter().find(|line| line.text.contains("祝贺")).expect("watermark line");
        assert!(
            skew_degrees(watermark_line) > 5.0,
            "watermark angle was flattened: {}",
            skew_degrees(watermark_line)
        );
    }

    #[test]
    fn text_layer_gutter_splits_runs() {
        // Two columns on one baseline: the shared grouper preserves the
        // gutter so the downstream column logic still sees two cells.
        let lines = text_lines(
            vec![item("左栏", 10.0, 40.0, 700.0), item("右栏", 300.0, 40.0, 700.0)],
            800.0,
            None,
        );
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "左栏");
        assert_eq!(lines[1].text, "右栏");
    }

    #[test]
    fn page_break_stitching_joins_body_but_not_tables() {
        let mut pages = std::collections::BTreeMap::new();
        pages.insert(1u32, "第一段正文到此为止的特定要".to_string());
        pages.insert(2u32, "求。继续正文。".to_string());
        pages.insert(3u32, "|a|b|\n|1|2|".to_string());
        pages.insert(4u32, "表后正文。".to_string());
        let starts = all_flush(&pages);
        stitch_page_breaks(&mut pages, 4, true, &starts);
        assert_eq!(pages[&1], "第一段正文到此为止的特定要求。继续正文。");
        assert_eq!(pages[&2], "");
        // A table at the page edge never absorbs the next page's prose.
        assert_eq!(pages[&4], "表后正文。");
    }

    #[test]
    fn page_break_stitching_stops_at_a_script_change_or_list_item() {
        // Chinese text ending mid-sentence at a page edge must not absorb a
        // Latin page opening: this layer has no font or indent to go by, and a
        // script change marks a new block.
        let mut pages = std::collections::BTreeMap::new();
        pages.insert(1u32, "第二页中文内容第5行用于测试无法解码的字体".to_string());
        pages.insert(2u32, "Page three readable body line 1 of the document.".to_string());
        let starts = all_flush(&pages);
        stitch_page_breaks(&mut pages, 2, true, &starts);
        assert_eq!(pages[&1], "第二页中文内容第5行用于测试无法解码的字体");
        assert_eq!(pages[&2], "Page three readable body line 1 of the document.");

        // A Chinese numbered item starts its own block even mid-sentence.
        let mut pages = std::collections::BTreeMap::new();
        pages.insert(1u32, "现将有关事项通知如下，请遵照执行".to_string());
        pages.insert(2u32, "（一）加强组织领导，落实工作责任。".to_string());
        let starts = all_flush(&pages);
        stitch_page_breaks(&mut pages, 2, true, &starts);
        assert_eq!(pages[&2], "（一）加强组织领导，落实工作责任。");

        // Same script, no terminal punctuation, no list marker: still joined.
        let mut pages = std::collections::BTreeMap::new();
        pages.insert(1u32, "Page one readable body line".to_string());
        pages.insert(2u32, "continues on the next page here.".to_string());
        let starts = all_flush(&pages);
        stitch_page_breaks(&mut pages, 2, true, &starts);
        assert_eq!(pages[&1], "Page one readable body line continues on the next page here.");
    }

    #[test]
    fn page_break_stitching_stops_at_caption_folio_and_repeated_line() {
        for head in [
            "图 1 系统架构示意",
            "表2-1 设备清单",
            "第 5 页 共 12 页",
            "¥156.00",
            "①乙方应当提交报告",
        ] {
            let mut pages = std::collections::BTreeMap::new();
            pages.insert(1u32, "上一页正文尚未结束".to_string());
            pages.insert(2u32, head.to_string());
            let starts = all_flush(&pages);
            stitch_page_breaks(&mut pages, 2, true, &starts);
            assert_eq!(pages[&1], "上一页正文尚未结束", "{head}");
            assert_eq!(pages[&2], head, "{head}");
        }

        let mut pages = std::collections::BTreeMap::new();
        pages.insert(1u32, "第1页第12行任意文档识别测试".to_string());
        pages.insert(2u32, "第2页第1行任意文档识别测试".to_string());
        pages.insert(3u32, "第3页第1行任意文档识别测试".to_string());
        let starts = all_flush(&pages);
        stitch_page_breaks(&mut pages, 3, true, &starts);
        assert_eq!(pages[&1], "第1页第12行任意文档识别测试");
        assert_eq!(pages[&2], "第2页第1行任意文档识别测试");
    }

    #[test]
    fn page_break_stitching_can_be_disabled() {
        let mut pages = std::collections::BTreeMap::new();
        pages.insert(1u32, "第一段正文到此为止的特定要".to_string());
        pages.insert(2u32, "求。继续正文。".to_string());
        let starts = all_flush(&pages);
        stitch_page_breaks(&mut pages, 2, false, &starts);
        assert_eq!(pages[&1], "第一段正文到此为止的特定要");
        assert_eq!(pages[&2], "求。继续正文。");
    }

    #[test]
    fn page_break_stitching_requires_a_flush_measured_start() {
        for start in [PageStart::Indented, PageStart::Unknown] {
            let mut pages = std::collections::BTreeMap::new();
            pages.insert(1u32, "第一段正文到此为止的特定要".to_string());
            pages.insert(2u32, "求。继续正文。".to_string());
            let mut starts = std::collections::BTreeMap::new();
            starts.insert(2u32, PageGeometry { start, top_left: true, tail_bottom: true });
            stitch_page_breaks(&mut pages, 2, true, &starts);
            assert_eq!(pages[&1], "第一段正文到此为止的特定要", "{start:?}");
            assert_eq!(pages[&2], "求。继续正文。", "{start:?}");
        }
    }

    #[test]
    fn page_break_stitching_requires_top_left_and_bottom_band() {
        let mut pages = std::collections::BTreeMap::new();
        pages.insert(1u32, "上一页正文尚未结束".to_string());
        pages.insert(2u32, "下一页正文开始。".to_string());

        let mut starts = all_flush(&pages);
        starts.get_mut(&2).unwrap().top_left = false;
        stitch_page_breaks(&mut pages, 2, true, &starts);
        assert_eq!(pages[&1], "上一页正文尚未结束");

        let mut starts = all_flush(&pages);
        starts.get_mut(&1).unwrap().tail_bottom = false;
        stitch_page_breaks(&mut pages, 2, true, &starts);
        assert_eq!(pages[&1], "上一页正文尚未结束");
    }

    #[test]
    fn page_geometry_50_and_85_percent_boundaries_are_inclusive() {
        fn geometries(
            width: f32,
            height: f32,
            start_x0: f32,
            first_top: f32,
            last_bottom: f32,
        ) -> std::collections::BTreeMap<u32, PageGeometry> {
            let pages = vec![
                assemble::PageLines {
                    number: 1,
                    width,
                    height,
                    lines: vec![
                        box_line("上一页开头正文内容", 20.0, 50.0, width - 20.0, 60.0),
                        box_line(
                            "上一页末行正文内容",
                            20.0,
                            last_bottom - 10.0,
                            width - 20.0,
                            last_bottom,
                        ),
                    ],
                },
                assemble::PageLines {
                    number: 2,
                    width,
                    height,
                    lines: vec![
                        box_line(
                            "下一页首行正文内容",
                            start_x0,
                            first_top,
                            start_x0 + 100.0,
                            first_top + 10.0,
                        ),
                        box_line("下一页第二行正文", start_x0, 200.0, start_x0 + 100.0, 210.0),
                    ],
                },
            ];
            page_geometries(&pages, 2)
        }

        let exact = geometries(612.0, 800.0, 306.0, 400.0, 680.0);
        assert!(exact[&2].top_left, "x0 == 50% width and top == 50% height");
        assert!(exact[&1].tail_bottom, "bottom == 85% height");

        let outside = geometries(612.0, 800.0, 306.1, 400.1, 679.9);
        assert!(!outside[&2].top_left, "just past the 50% quadrant boundary");
        assert!(!outside[&1].tail_bottom, "just above the 85% bottom band");

        // Narrow cross-column variant: half of the column page width, in
        // points that would be well inside the left half of a full page.
        let narrow = geometries(200.0, 800.0, 100.0, 400.0, 680.0);
        assert!(narrow[&2].top_left, "narrow column uses half of its own width");
        let narrow_outside = geometries(200.0, 800.0, 100.1, 400.0, 680.0);
        assert!(!narrow_outside[&2].top_left, "narrow column boundary is inclusive");
    }

    #[test]
    fn page_break_stitching_repairs_english_hyphen() {
        for (tail, head, expected) in [
            ("the provi-", "sion of services", "the provision of services"),
            ("a self-", "esteem boost", "a self-esteem boost"),
            ("中文-", "续页", "中文-续页"),
        ] {
            let mut pages = std::collections::BTreeMap::new();
            pages.insert(1u32, tail.to_string());
            pages.insert(2u32, head.to_string());
            let starts = all_flush(&pages);
            stitch_page_breaks(&mut pages, 2, true, &starts);
            assert_eq!(pages[&1], expected);
        }
    }

    #[test]
    fn edge_furniture_drops_head_and_folio_only() {
        let page = "## GJB 9001C―2017\n\n正文第一行。\n\nVII\n";
        let stripped = strip_edge_furniture(page, Some("GJB9001C-2017"), &[], false);
        assert!(!stripped.contains("GJB 9001C"));
        assert!(!stripped.lines().any(|line| line.trim() == "VII"));
        assert!(stripped.contains("正文第一行。"));
    }

    #[test]
    fn ocr_table_page_keeps_short_intro_above_the_grid() {
        // The OCR assembler already removed this page's head by geometry; the
        // short heading and sentence above the grid are body text.
        let page =
            "十八、横版表格\n\n下表为横版表格。\n\n| 序号 | 项目 |\n|---|---|\n| 1 | 文档扫描 |\n";
        let kept = strip_edge_furniture(page, None, &[], false);
        assert!(kept.contains("十八、横版表格"), "{kept}");
        assert!(kept.contains("下表为横版表格。"), "{kept}");
        assert!(kept.contains("| 序号 | 项目 |"), "{kept}");

        // pdf-inspector's table Markdown bypasses the assembler, so its
        // leading short head is still dropped.
        let inspector = "光辉公司 · 文档中心\n\n| 序号 | 项目 |\n|---|---|\n| 1 | 文档扫描 |\n";
        let stripped = strip_edge_furniture(inspector, None, &[], true);
        assert!(!stripped.contains("文档中心"), "{stripped}");
        assert!(stripped.contains("| 序号 | 项目 |"), "{stripped}");
    }

    fn box_line(text: &str, x0: f32, y0: f32, x1: f32, y1: f32) -> crate::ocr::OcrLine {
        crate::ocr::OcrLine {
            text: text.to_string(),
            confidence: 1.0,
            quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
            size: None,
            source: crate::layout::TextSource::Ocr,
            fill_color: None,
            alpha: None,
        }
    }

    #[test]
    fn native_block_the_ocr_missed_is_kept_on_a_scanned_page() {
        // Page is 100×200 points, rendered at 2 px per point (200×400).
        // The OCR read the image body; the tool-written summary block at the
        // top of the page is native text the recognition skipped.
        let ocr = vec![box_line("图像正文第一行", 20.0, 200.0, 180.0, 230.0)];
        let native = vec![box_line("summary paragraph line 1", 10.0, 20.0, 95.0, 30.0)];
        let merged = merge_native_into_ocr(&native, ocr, (200, 400), Some((100.0, 200.0)));
        assert_eq!(merged.len(), 2, "{merged:?}");
        let kept =
            merged.iter().find(|l| l.text.starts_with("summary")).expect("native block kept");
        // Rescaled into pixel space: x × 2, y × 2.
        assert!((kept.quad[0][0] - 20.0).abs() < 1e-3 && (kept.quad[0][1] - 40.0).abs() < 1e-3);
    }

    #[test]
    fn native_watermark_already_read_by_ocr_is_not_duplicated() {
        // The same line read twice — once from the text layer, once by the
        // OCR — must appear once.
        let ocr = vec![box_line("Scanned by Office Copier", 300.0, 760.0, 390.0, 775.0)];
        let native = vec![box_line("Scanned by Office Copier", 150.0, 380.0, 195.0, 387.0)];
        let merged = merge_native_into_ocr(&native, ocr, (400, 800), Some((200.0, 400.0)));
        assert_eq!(merged.len(), 1, "{merged:?}");
    }

    #[test]
    fn native_lines_are_dropped_without_a_usable_page_box() {
        // No MediaBox → no way to map points to pixels; never emit garbage.
        let ocr = vec![box_line("图像正文", 20.0, 200.0, 180.0, 230.0)];
        let merged =
            merge_native_into_ocr(&[box_line("native", 1.0, 1.0, 5.0, 5.0)], ocr, (200, 400), None);
        assert_eq!(merged.len(), 1);
    }

    #[test]
    fn partial_ocr_page_still_reaches_recognition() {
        // Upstream #166 lets the text-only path keep a document's readable
        // pages when one page needs OCR. The OCR frontend must not inherit
        // that downgrade: the same page still has to be recognised, or its
        // content would vanish silently whenever OCR is on.
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pdf/handmade-partial-ocr.pdf"
        ))
        .unwrap();
        let extraction = extract_pages_markdown_mem(&bytes, None).unwrap();
        let flagged = pages_to_recognize(&extraction);
        assert!(
            flagged.contains(&4),
            "the undecodable page must still be sent to OCR: {flagged:?}"
        );

        let text = crate::formats::pdf::to_markdown_text_only(&bytes).unwrap();
        let readable_blocks = text
            .split("\n\n")
            .filter(|block| block.contains("substantial born digital text"))
            .count();
        assert_eq!(readable_blocks, 7, "text-only keeps the readable pages: {text:?}");
    }

    #[test]
    fn plain_title_evidence_matches_short_line_followed_by_body() {
        assert!(head_is_plain_title(
            "质量管理体系要求",
            None,
            Some(
                "本标准为承担军队装备及配套产品论证、研制、生产、试验、维修和服务任务的组织规定了质量管理体系要求。"
            )
        ));
        // A terminal clause is sentence text, not a title.
        assert!(!head_is_plain_title(
            "本标准为承担军队装备及配套产品的组织规定了质量管理体系要求。",
            None,
            Some("后续正文。")
        ));
        // Already a block start (circled item) or Latin-only: not this signal.
        assert!(!head_is_plain_title(
            "①申请人应当提交材料",
            None,
            Some("后续正文内容较长的一行。")
        ));
        assert!(!head_is_plain_title(
            "Service Scope",
            None,
            Some("This body line is much longer than the title.")
        ));
        // No following body line: too little evidence.
        assert!(!head_is_plain_title("质量管理体系要求", None, None));
        // Item 331 / audit L4: the same shape is a continuation, not a title,
        // when the previous page ended on soft continuation punctuation.
        let body = Some("范围内的全部内容需要继续按照本条规定处理并做好相关记录与归档工作。");
        assert!(head_is_plain_title("三个方面", None, body));
        for tail in [
            "服务范围包括下列事项且应当由乙方逐项完成并在验收时提交记录：",
            "服务范围包括下列事项且应当由乙方逐项完成并在验收时提交记录；",
            "服务范围包括下列事项且应当由乙方逐项完成并在验收时提交记录，",
            "服务范围包括下列事项且应当由乙方逐项完成并在验收时提交记录——",
        ] {
            assert!(!head_is_plain_title("三个方面", Some(tail), body), "{tail}");
        }
        // A hard tail keeps the title evidence.
        assert!(head_is_plain_title(
            "三个方面",
            Some("服务范围包括下列事项且应当由乙方逐项完成并在验收时提交记录。"),
            body
        ));
    }

    #[test]
    fn page_break_stitching_keeps_a_plain_page_start_title() {
        let mut pages = std::collections::BTreeMap::new();
        pages.insert(1u32, "组织应确定所需的准则和方法，包括以下方面".to_string());
        pages.insert(
            2u32,
            "质量管理体系要求\n本标准为承担军队装备及配套产品论证、研制、生产、试验、维修和服务任务的组织规定了质量管理体系要求，并为实施质量管理体系评定提供了依据。\n组织应确定这些过程的顺序和相互作用。".to_string(),
        );
        let starts = all_flush(&pages);
        stitch_page_breaks(&mut pages, 2, true, &starts);
        assert_eq!(pages[&1], "组织应确定所需的准则和方法，包括以下方面");
        assert!(pages[&2].starts_with("质量管理体系要求\n"), "{}", pages[&2]);
    }

    #[test]
    fn page_break_stitching_joins_a_continuation_after_a_soft_tail() {
        // Item 331 / audit H1: a page that ends on `：` is mid-sentence, so the
        // short line opening the next page continues it and must be joined.
        let mut pages = std::collections::BTreeMap::new();
        pages.insert(
            1u32,
            "服务范围包括下列事项且应当由乙方逐项完成并在验收时提交记录：".to_string(),
        );
        pages.insert(
            2u32,
            "三个方面\n范围内的全部内容需要继续按照本条规定处理并做好相关记录与归档工作。"
                .to_string(),
        );
        let starts = all_flush(&pages);
        stitch_page_breaks(&mut pages, 2, true, &starts);
        assert_eq!(
            pages[&1],
            "服务范围包括下列事项且应当由乙方逐项完成并在验收时提交记录：三个方面"
        );
        assert!(pages[&2].starts_with("范围内的全部内容"), "{}", pages[&2]);
    }

    #[test]
    fn page_break_stitching_still_joins_a_long_continuation_line() {
        let mut pages = std::collections::BTreeMap::new();
        pages.insert(1u32, "组织应确定所需的准则和方法，包括以下方面".to_string());
        pages.insert(
            2u32,
            "本标准为承担军队装备及配套产品论证、研制、生产、试验、维修和服务任务的组织规定了质量管理体系要求。".to_string(),
        );
        let starts = all_flush(&pages);
        stitch_page_breaks(&mut pages, 2, true, &starts);
        assert_eq!(pages[&2], "");
        assert!(pages[&1].contains("包括以下方面本标准为承担"), "{}", pages[&1]);
    }
}
