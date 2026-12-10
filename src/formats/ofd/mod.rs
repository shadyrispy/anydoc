//! OFD (Open Fixed-layout Document, GB/T 33190-2016) frontend.
//!
//! Parses via the `ofdsdk` package layer (which already resolves the OFD
//! container, document, page tree and resources) and extracts text + image
//! content into the document model. Reading order is reconstructed from the
//! glyph-origin coordinates each `TextCode` carries.

mod media;
mod text;

use std::collections::HashMap;
use std::io::{Cursor, Read, Write};
use std::sync::Arc;

use ofdsdk::parts::ofd_package::OfdPackage;
use ofdsdk::parts::page::Page;
use ofdsdk::parts::template_page::TemplatePage;
use ofdsdk::schemas::page::{
    CompositeObject, CtPageBlockContentChoice, ImageObject, LayerContentChoice,
    PageBlockContentChoice,
};
use ofdsdk::schemas::res::{CompositeGraphicUnit, ResContentChoice};

use crate::error::ConvertError;
use crate::model::{Asset, Block, Document, Inline};

/// A document body in one OFD package: `doc_bodies[0]` is the main one.
const MAX_DOCS: usize = 1;

/// One page's media resources: resource id -> (bytes, MIME, origin part).
///
/// Bytes are `Arc`-shared: the same resource is cloned per page table and per
/// asset reference, and a shared background/seal image must not be copied
/// once per reference.
type MediaTable = HashMap<u32, (Arc<Vec<u8>>, String, String)>;

/// ofdsdk decompresses every package entry into memory, pre-allocating from
/// the attacker-controlled central-directory size and enforcing no cap at all
/// (`read_zip_data` / `read_other_zip_parts` do `Vec::with_capacity(size)`).
/// A failed allocation aborts the process — `catch_unwind` cannot catch it —
/// so vet the zip central directory ourselves before handing bytes over.
const MAX_OFD_UNCOMPRESSED_BYTES: u64 = 512 << 20;
const MAX_OFD_ENTRY_BYTES: u64 = 128 << 20;

/// Rejects OFD packages whose declared uncompressed size is implausible.
fn check_zip_budget(bytes: &[u8]) -> Result<(), ConvertError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| ConvertError::malformed(format!("not a readable OFD package: {e}")))?;
    let mut total: u64 = 0;
    for i in 0..archive.len() {
        // by_index_raw only walks the central directory; no decompression here.
        let file = archive
            .by_index_raw(i)
            .map_err(|e| ConvertError::malformed(format!("bad OFD zip entry: {e}")))?;
        total += file.size();
        if file.size() > MAX_OFD_ENTRY_BYTES {
            return Err(ConvertError::malformed(format!(
                "OFD entry decompresses to {} bytes, over the {}-byte limit",
                file.size(),
                MAX_OFD_ENTRY_BYTES
            )));
        }
    }
    if total > MAX_OFD_UNCOMPRESSED_BYTES {
        return Err(ConvertError::malformed(format!(
            "OFD package decompresses to {} bytes total, over the {}-byte limit",
            total, MAX_OFD_UNCOMPRESSED_BYTES
        )));
    }
    Ok(())
}

/// GB/T 33190-2016 declares `ZoomMode` as an `xs:string` enum with exactly
/// these four values, and defines no numeric mapping. Some producers write
/// it as a number (`<ofd:ZoomMode>0.00000</ofd:ZoomMode>`), which ofdsdk
/// rejects as an invalid enum value and which would abort the whole package.
/// ofd-core modelled the same field as `Option<String>` and never validated
/// it, which is why such files parsed there.
const ZOOM_MODE_VALUES: [&str; 4] = ["Default", "FitHeight", "FitWidth", "FitRect"];

/// Parse failures caused by the document's viewing preferences
/// (`<ofd:VPreferences>`): its enum fields are strict enums in ofdsdk, but
/// nothing in that block affects the text or images we extract.
const VIEW_PREFERENCE_ERROR_NEEDLES: [&str; 5] =
    ["VPreferences", "ZoomMode", "PageMode", "PageLayout", "TabDisplay"];

fn error_names_view_preferences(message: &str) -> bool {
    VIEW_PREFERENCE_ERROR_NEEDLES.iter().any(|needle| message.contains(needle))
}

/// GB/T 33190-2016 lets `DocType` be `"OFD-A"` (the archival subset), but
/// ofdsdk's generated `OfdDocType` only knows `"OFD"` and rejects the rest.
/// The content model is identical, so an OFD-A file reads as OFD.
fn error_names_doc_type(message: &str) -> bool {
    message.contains("OfdDocType") || message.contains("OFD-A")
}

/// ofdsdk requires CtDocInfo's DocID, but producers in the wild often omit it
/// (the value is a UUID nobody reads). A missing one aborts the package.
fn error_names_doc_info(message: &str) -> bool {
    message.contains("CtDocInfo")
}

/// Optional package parts that carry no page text or images. The names are
/// exact local names, so `Version` (a child of `Versions`) never matches.
const NON_CONTENT_ELEMENTS: [&[u8]; 6] =
    [b"Annotations", b"Attachments", b"CustomTags", b"Extensions", b"Signatures", b"Versions"];

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// Removes the `<ofd:VPreferences>` element (any namespace prefix) from an
/// XML part. The block only holds viewing preferences, the schema marks it
/// optional, and dropping it is the closest match to ofd-core's tolerance.
fn strip_view_preferences(xml: &[u8]) -> Option<Vec<u8>> {
    let mut scan = 0usize;
    while let Some(at) = find(&xml[scan..], b"VPreferences") {
        let name_at = scan + at;
        scan = name_at + 12;
        let Some(lt) = (0..name_at).rev().find(|&i| xml[i] == b'<') else {
            continue;
        };
        let prefix = &xml[lt + 1..name_at];
        if !prefix.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':')) {
            continue;
        }
        let Some(gt_rel) = xml[name_at + 12..].iter().position(|&b| b == b'>') else {
            continue;
        };
        let gt = name_at + 12 + gt_rel;
        // A self-closing `<ofd:VPreferences/>` carries nothing to validate.
        if gt > lt && xml[gt - 1] == b'/' {
            let mut out = Vec::with_capacity(xml.len());
            out.extend_from_slice(&xml[..lt]);
            out.extend_from_slice(&xml[gt + 1..]);
            return Some(out);
        }
        // The element never nests itself in the GB/T schema, so the first
        // matching close tag ends it.
        let mut tail = gt + 1;
        while let Some(rel) = find(&xml[tail..], b"VPreferences") {
            let close_name = tail + rel;
            tail = close_name + 12;
            let Some(close_lt) = (0..close_name).rev().find(|&i| xml[i] == b'<') else {
                continue;
            };
            if close_lt + 1 >= xml.len() || xml[close_lt + 1] != b'/' {
                continue;
            }
            let close_prefix = &xml[close_lt + 2..close_name];
            if !close_prefix
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
            {
                continue;
            }
            let Some(close_gt_rel) = xml[close_name + 12..].iter().position(|&b| b == b'>') else {
                continue;
            };
            let close_end = close_name + 12 + close_gt_rel + 1;
            let mut out = Vec::with_capacity(xml.len());
            out.extend_from_slice(&xml[..lt]);
            out.extend_from_slice(&xml[close_end..]);
            return Some(out);
        }
    }
    None
}

/// Fallback for an XML part that carries `ZoomMode` outside a VPreferences
/// block: rewrites any non-canonical literal (numeric or otherwise) to
/// "Default", leaving canonical values untouched.
fn rewrite_zoom_modes(xml: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(xml.len());
    let mut pos = 0usize;
    while let Some(at) = find(&xml[pos..], b"ZoomMode") {
        let tag = pos + at;
        // The tag open must be the nearest `<` + optional prefix + "ZoomMode" + `>`.
        let lt = (0..tag).rev().find(|&i| xml[i] == b'<');
        let Some(lt) = lt else {
            out.extend_from_slice(&xml[pos..tag + 8]);
            pos = tag + 8;
            continue;
        };
        let prefix = &xml[lt + 1..tag];
        if !prefix.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':')) {
            out.extend_from_slice(&xml[pos..tag + 8]);
            pos = tag + 8;
            continue;
        }
        let gt = tag + 8;
        if gt >= xml.len() || xml[gt] != b'>' {
            out.extend_from_slice(&xml[pos..tag + 8]);
            pos = tag + 8;
            continue;
        }
        let inner_start = gt + 1;
        let Some(lt_close) = find(&xml[inner_start..], b"<") else {
            out.extend_from_slice(&xml[pos..gt + 1]);
            pos = gt + 1;
            continue;
        };
        let close = lt_close + inner_start;
        // The close tag must be `</` + prefix + "ZoomMode" + `>`.
        let close_ok = xml[close..].starts_with(b"</")
            && find(&xml[close + 2..], b"ZoomMode")
                .is_some_and(|p| xml[close + 2 + p + 8..].contains(&b'>'));
        if !close_ok {
            out.extend_from_slice(&xml[pos..close]);
            pos = close;
            continue;
        }
        // Trim ASCII whitespace around the literal before checking it.
        let span = &xml[inner_start..lt_close + inner_start];
        let start = inner_start + span.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let end = lt_close + inner_start
            - span.iter().rev().take_while(|b| b.is_ascii_whitespace()).count();
        let replacement = zoom_mode_replacement(&xml[start..end]);
        if let Some(value) = replacement {
            out.extend_from_slice(&xml[pos..inner_start]);
            out.extend_from_slice(value.as_bytes());
            out.extend_from_slice(&xml[lt_close + inner_start..]);
            pos = lt_close + inner_start;
        } else {
            out.extend_from_slice(&xml[pos..lt_close + inner_start]);
            pos = lt_close + inner_start;
        }
    }
    out.extend_from_slice(&xml[pos..]);
    if out == xml { None } else { Some(out) }
}

/// Canonical values pass through; anything else becomes "Default".
fn zoom_mode_replacement(value: &[u8]) -> Option<&'static str> {
    let text = std::str::from_utf8(value).ok()?;
    if ZOOM_MODE_VALUES.contains(&text.trim()) { None } else { Some("Default") }
}

/// End of the open tag starting at `<` index `lt`: (index of its `>`, self_closing).
/// Attribute values are skipped so a `>` inside one cannot end the tag early.
fn open_tag_end(xml: &[u8], lt: usize) -> Option<(usize, bool)> {
    let mut quote: Option<u8> = None;
    let mut i = lt + 1;
    while i < xml.len() {
        let b = xml[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Some((i, i > lt && xml[i - 1] == b'/')),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

/// If the name at `name_at` is the local name of a tag open, returns the
/// index of its `<`. The nearest `<` before it must be followed by only a
/// valid prefix (empty or `ofd:`), and the name must end at `>`/`/`/whitespace.
fn tag_open_at(xml: &[u8], name_at: usize, name: &[u8]) -> Option<usize> {
    let lt = (0..name_at).rev().find(|&i| xml[i] == b'<')?;
    let prefix = &xml[lt + 1..name_at];
    let prefix_ok = prefix.is_empty()
        || (prefix.ends_with(b":") && prefix[..prefix.len() - 1].iter().all(|&b| is_name_byte(b)));
    if !prefix_ok {
        return None;
    }
    let after = name_at + name.len();
    match xml.get(after) {
        Some(&b) if b == b'>' || b == b'/' || b.is_ascii_whitespace() => {}
        _ => return None,
    }
    Some(lt)
}

/// Finds the `</prefix?name>` close tag at or after `from`, returning the
/// index just past its `>`. Exact local-name match: `</ofd:Version>` does
/// not close a `Versions` element.
fn find_close_tag(xml: &[u8], from: usize, name: &[u8]) -> Option<usize> {
    let mut i = from;
    while let Some(rel) = find(&xml[i..], b"</") {
        let lt = i + rel;
        let after = lt + 2;
        let gt = xml[after..].iter().position(|&b| b == b'>').map(|p| after + p)?;
        let mut inner = &xml[after..gt];
        while inner.last().is_some_and(u8::is_ascii_whitespace) {
            inner = &inner[..inner.len() - 1];
        }
        let ends_with_name = inner.ends_with(name);
        let prefix = &inner[..inner.len().saturating_sub(name.len())];
        let prefix_ok = prefix.is_empty()
            || (prefix.ends_with(b":")
                && prefix[..prefix.len() - 1].iter().all(|&b| is_name_byte(b)));
        if ends_with_name && prefix_ok {
            return Some(gt + 1);
        }
        i = gt + 1;
    }
    None
}

/// Removes every element whose exact local name is one of
/// [`NON_CONTENT_ELEMENTS`], self-closing or not. These parts never hold page
/// content, so dropping them cannot change what we extract.
fn strip_non_content_elements(xml: &[u8]) -> Option<Vec<u8>> {
    let mut out = xml.to_vec();
    let mut changed = false;
    for name in NON_CONTENT_ELEMENTS {
        let mut search = 0usize;
        while let Some(rel) = find(&out[search..], name) {
            let name_at = search + rel;
            search = name_at + name.len();
            let Some(lt) = tag_open_at(&out, name_at, name) else {
                continue;
            };
            let Some((gt, self_closing)) = open_tag_end(&out, lt) else {
                continue;
            };
            let end = if self_closing {
                gt + 1
            } else {
                let Some(end) = find_close_tag(&out, gt + 1, name) else {
                    continue;
                };
                end
            };
            out.drain(lt..end);
            changed = true;
            search = lt;
        }
    }
    if changed { Some(out) } else { None }
}

/// Rewrites a `DocType="OFD-A"` attribute (either quote style, any case) to
/// `DocType="OFD"`. Returns `None` when the value is already `OFD`.
fn rewrite_ofd_doc_type(xml: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(xml.len());
    let mut pos = 0usize;
    let mut changed = false;
    while let Some(at) = find(&xml[pos..], b"DocType") {
        let name_at = pos + at;
        // It must be an attribute: whitespace before the name.
        if name_at == 0 || !xml[name_at - 1].is_ascii_whitespace() {
            pos = name_at + 7;
            continue;
        }
        let mut i = name_at + 7;
        while i < xml.len() && xml[i].is_ascii_whitespace() {
            i += 1;
        }
        if xml.get(i) != Some(&b'=') {
            pos = name_at + 7;
            continue;
        }
        i += 1;
        while i < xml.len() && xml[i].is_ascii_whitespace() {
            i += 1;
        }
        let Some(&quote) = xml.get(i) else {
            pos = name_at + 7;
            continue;
        };
        if quote != b'"' && quote != b'\'' {
            pos = name_at + 7;
            continue;
        }
        let value_start = i + 1;
        let Some(rel_end) = xml[value_start..].iter().position(|&b| b == quote) else {
            pos = name_at + 7;
            continue;
        };
        let value_end = value_start + rel_end;
        let value = &xml[value_start..value_end];
        let trimmed = {
            let start = value.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(value.len());
            let end = value.iter().rposition(|b| !b.is_ascii_whitespace()).map_or(start, |v| v + 1);
            &value[start..end]
        };
        if trimmed.eq_ignore_ascii_case(b"OFD-A") {
            out.extend_from_slice(&xml[pos..value_start]);
            out.extend_from_slice(b"OFD");
            out.extend_from_slice(&xml[value_end..]);
            pos = value_end;
            changed = true;
        } else {
            out.extend_from_slice(&xml[pos..value_end]);
            pos = value_end;
        }
    }
    out.extend_from_slice(&xml[pos..]);
    if changed && out != xml { Some(out) } else { None }
}

/// Rebuilds the package with `transform` applied to every XML entry. Comes
/// back as `Ok(None)` when no entry changed, so callers can skip the retry.
fn rewrite_xml_entries(
    bytes: &[u8],
    transform: fn(&[u8]) -> Option<Vec<u8>>,
) -> Result<Option<Vec<u8>>, ConvertError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| ConvertError::malformed(format!("OFD sanitize: {e}")))?;
    let mut out: Vec<u8> = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(Cursor::new(&mut out));
        let mut changed = false;
        for i in 0..archive.len() {
            let mut entry = archive
                .by_index(i)
                .map_err(|e| ConvertError::malformed(format!("OFD sanitize: {e}")))?;
            let name = entry
                .name()
                .map_err(|e| ConvertError::malformed(format!("OFD sanitize: {e}")))?
                .into_owned();
            let mut raw = Vec::new();
            entry
                .read_to_end(&mut raw)
                .map_err(|e| ConvertError::malformed(format!("OFD sanitize: {e}")))?;
            let is_xml = name.to_ascii_lowercase().ends_with(".xml");
            let mut rewritten_here = false;
            if is_xml && let Some(fixed) = transform(&raw) {
                raw = fixed;
                rewritten_here = true;
                changed = true;
            }
            // Unmodified entries stay byte-identical (stored, same order);
            // only changed XML is re-compressed.
            let options = if rewritten_here {
                zip::write::SimpleFileOptions::default()
            } else {
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored)
            };
            writer
                .start_file(name, options)
                .map_err(|e| ConvertError::malformed(format!("OFD sanitize: {e}")))?;
            writer
                .write_all(&raw)
                .map_err(|e| ConvertError::malformed(format!("OFD sanitize: {e}")))?;
        }
        writer.finish().map_err(|e| ConvertError::malformed(format!("OFD sanitize: {e}")))?;
        Ok(if changed { Some(out) } else { None })
    }
}

/// Drops the `<ofd:VPreferences>` block (falling back to ZoomMode
/// normalization when no block exists).
fn sanitize_view_preferences(bytes: &[u8]) -> Result<Option<Vec<u8>>, ConvertError> {
    rewrite_xml_entries(bytes, |xml| {
        strip_view_preferences(xml).or_else(|| rewrite_zoom_modes(xml))
    })
}

/// Inserts an empty `<ofd:DocID>` into every `DocInfo` element that lacks one.
/// The value is never used, only the element's presence is validated.
fn ensure_doc_id(xml: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(xml.len());
    let mut pos = 0usize;
    let mut changed = false;
    while let Some(rel) = find(&xml[pos..], b"DocInfo") {
        let name_at = pos + rel;
        let Some(lt) = tag_open_at(xml, name_at, b"DocInfo") else {
            out.extend_from_slice(&xml[pos..name_at + 7]);
            pos = name_at + 7;
            continue;
        };
        let Some((gt, self_closing)) = open_tag_end(xml, lt) else {
            out.extend_from_slice(&xml[pos..name_at + 7]);
            pos = name_at + 7;
            continue;
        };
        let prefix = xml[lt + 1..name_at].to_vec();
        if self_closing {
            // `<ofd:DocInfo/>` → `<ofd:DocInfo><ofd:DocID></ofd:DocID></ofd:DocInfo>`
            let mut open = xml[lt..=gt].to_vec();
            open.pop(); // '>'
            while open.last().is_some_and(u8::is_ascii_whitespace) {
                open.pop();
            }
            if open.last() != Some(&b'/') {
                out.extend_from_slice(&xml[pos..name_at + 7]);
                pos = name_at + 7;
                continue;
            }
            open.pop();
            out.extend_from_slice(&xml[pos..lt]);
            out.extend_from_slice(&open);
            out.extend_from_slice(b">");
            out.extend_from_slice(b"<");
            out.extend_from_slice(&prefix);
            out.extend_from_slice(b"DocID></");
            out.extend_from_slice(&prefix);
            out.extend_from_slice(b"DocID>");
            out.extend_from_slice(b"</");
            out.extend_from_slice(&prefix);
            out.extend_from_slice(b"DocInfo>");
            pos = gt + 1;
            changed = true;
        } else {
            let Some(end) = find_close_tag(xml, gt + 1, b"DocInfo") else {
                out.extend_from_slice(&xml[pos..name_at + 7]);
                pos = name_at + 7;
                continue;
            };
            // Already has a DocID child?
            let mut has = false;
            let mut scan = gt + 1;
            while let Some(r) = find(&xml[scan..end], b"DocID") {
                let at = scan + r;
                if tag_open_at(xml, at, b"DocID").is_some() {
                    has = true;
                    break;
                }
                scan = at + 5;
            }
            if has {
                out.extend_from_slice(&xml[pos..name_at + 7]);
                pos = name_at + 7;
                continue;
            }
            out.extend_from_slice(&xml[pos..=gt]);
            out.extend_from_slice(b"<");
            out.extend_from_slice(&prefix);
            out.extend_from_slice(b"DocID></");
            out.extend_from_slice(&prefix);
            out.extend_from_slice(b"DocID>");
            pos = gt + 1;
            changed = true;
        }
    }
    out.extend_from_slice(&xml[pos..]);
    if changed {
        Some(out)
    } else {
        None
    }
}

/// Reads `DocType="OFD-A"` with the OFD content model it shares.
fn sanitize_doc_type(bytes: &[u8]) -> Result<Option<Vec<u8>>, ConvertError> {
    rewrite_xml_entries(bytes, rewrite_ofd_doc_type)
}

/// Inserts missing CtDocInfo/DocID elements.
fn sanitize_doc_info(bytes: &[u8]) -> Result<Option<Vec<u8>>, ConvertError> {
    rewrite_xml_entries(bytes, ensure_doc_id)
}

/// Drops pointers to optional parts we never read (signatures, versions,
/// annotations, attachments, custom tags, extensions).
fn sanitize_non_content_parts(bytes: &[u8]) -> Result<Option<Vec<u8>>, ConvertError> {
    rewrite_xml_entries(bytes, strip_non_content_elements)
}

/// One tolerance pass over the package bytes.
type PackageFix = fn(&[u8]) -> Result<Option<Vec<u8>>, ConvertError>;

/// Opens an OFD package, recovering from producer quirks that cannot affect
/// extraction: non-standard viewing preferences, the `OFD-A` doc type, and
/// broken optional non-content parts. Each fix applies to the bytes from the
/// previous attempt; the last parse error is reported when none works.
fn load_package(bytes: &[u8]) -> Result<OfdPackage, ConvertError> {
    let mut current: Option<Vec<u8>> = None;
    let mut fixes: Vec<&'static str> = Vec::new();
    let mut last_error: Option<ConvertError> = None;
    for _ in 0..4 {
        let source: &[u8] = current.as_deref().unwrap_or(bytes);
        match OfdPackage::new(Cursor::new(source)) {
            Ok(pkg) => {
                if !fixes.is_empty() {
                    log::warn!("OFD package is not standard; recovered by {}", fixes.join(" + "));
                }
                return Ok(pkg);
            }
            Err(error) => {
                last_error =
                    Some(ConvertError::malformed(format!("not a readable OFD package: {error}")));
                let message = error.to_string();
                let (apply, label): (PackageFix, &'static str) =
                    if error_names_view_preferences(&message) {
                        (sanitize_view_preferences, "dropping non-standard viewing preferences")
                    } else if error_names_doc_type(&message) {
                        (sanitize_doc_type, "reading an OFD-A document as OFD")
                    } else if error_names_doc_info(&message) {
                        (sanitize_doc_info, "adding a missing DocInfo DocID")
                    } else {
                        // The part parsers do not name themselves in every
                        // error (a broken Signatures.xml only says "unexpected
                        // EOF"), so try the non-content strip on any failure.
                        // It returns None when there is nothing to drop.
                        (sanitize_non_content_parts, "dropping optional non-content parts")
                    };
                let Ok(Some(fixed)) = apply(source) else {
                    break;
                };
                current = Some(fixed);
                fixes.push(label);
            }
        }
    }
    Err(last_error
        .unwrap_or_else(|| ConvertError::malformed("not a readable OFD package".to_string())))
}

/// One image placement on a page, in page millimetres.
///
/// Corners are top-left, top-right, bottom-right, bottom-left, matching the
/// quad order used by OCR lines. `asset` indexes into [`PageAssets::assets`].
#[derive(Debug, Clone, Copy)]
pub struct PageImage {
    /// Index into [`PageAssets::assets`].
    pub asset: usize,
    /// Page-space corners (TL, TR, BR, BL) in millimetres.
    pub quad: [[f64; 2]; 4],
}

/// One page of an OFD package: its blocks and the images it references.
#[derive(Debug, Clone)]
pub struct PageAssets {
    /// 0-based page index.
    pub index: u32,
    /// Blocks produced by this page.
    pub blocks: Vec<Block>,
    /// Image assets referenced by this page.
    pub assets: Vec<Asset>,
    /// Where each image sits on the page (for OCR line placement).
    pub images: Vec<PageImage>,
    /// Physical page width in millimetres (0 when the page declares none).
    pub width_mm: f64,
    /// Physical page height in millimetres.
    pub height_mm: f64,
}

/// Parses an OFD package into per-page blocks and assets.
///
/// Every page of the first document body yields one entry, in page order,
/// including blank pages (empty `blocks` and `assets`). Asset ids are local
/// to their page: an image referenced several times on one page is one asset,
/// but the same resource on two pages yields two entries.
pub fn parse_pages(bytes: &[u8]) -> Result<Vec<PageAssets>, ConvertError> {
    check_zip_budget(bytes)?;
    let pkg = load_package(bytes)?;

    let mut pages = Vec::new();
    let mut index: u32 = 0;
    for doc in pkg.documents.iter().take(MAX_DOCS) {
        let doc_table = media::doc_media_table(doc);
        let templates = template_map(doc);
        let composites = composite_map(doc);
        let doc_box = doc
            .root_element
            .common_data
            .page_area
            .as_ref()
            .and_then(|area| text::parse_box(&area.physical_box));
        for page in &doc.pages {
            let mut blocks = Vec::new();
            let mut assets = Vec::new();
            let mut images = Vec::new();
            let (width_mm, height_mm) = collect_page(
                page,
                doc_box,
                &doc_table,
                &templates,
                &composites,
                &mut images,
                &mut blocks,
                &mut assets,
            );
            pages.push(PageAssets { index, blocks, assets, images, width_mm, height_mm });
            index = index.wrapping_add(1);
        }
    }
    merge_page_continuations(&mut pages);
    Ok(pages)
}

/// 跨页续段：上一页最后一段没有句末标点、下一段不是标题/列表开头时，
/// 把两段接起来。OFD 文字层逐页装配，没有 PDF 那条 pdf-untangle 的
/// 跨页合并，段落会在页边界被硬切开（例如"…平等对 / 待各类投资主体。"）。
fn merge_page_continuations(pages: &mut [PageAssets]) {
    fn para_text(block: &Block) -> Option<String> {
        match block {
            Block::Paragraph(inlines) => {
                let mut out = String::new();
                for i in inlines {
                    if let Inline::Text { text, .. } = i {
                        out.push_str(text);
                    }
                }
                Some(out)
            }
            _ => None,
        }
    }

    fn terminal_punct(text: &str) -> bool {
        // 句末标点沿用 pdf2docx common/constants.py 的 SENTENCE_END_PUNC
        // ('.．。?？!！')，另加中文引号/书名号收尾与省略号。
        matches!(
            text.chars().rev().find(|c| !c.is_whitespace()),
            Some('。' | '．' | '.' | '？' | '?' | '！' | '!' | '…' | '”' | '’' | '」' | '』' | '》' | '〉' | '）' | ')')
        )
    }

    fn heading_like(text: &str) -> bool {
        let t = text.trim_start();
        if t.starts_with('（') {
            // （一）（二）… 列表项
            let rest: String = t.chars().skip(1).take(6).collect();
            return rest.starts_with(|c: char| "一二三四五六七八九十".contains(c));
        }
        // 第X章/节/条/款/编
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
        // 一、二、…、 或 1. 1、 (数字列表)
        let first: String = t.chars().take(3).collect();
        if first.starts_with(|c: char| "一二三四五六七八九十".contains(c)) && first.contains('、') {
            return true;
        }
        if t.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            let head: String = t.chars().take(4).collect();
            if head.contains('.') || head.contains('、') || head.contains(')') || head.contains('）') {
                return true;
            }
        }
        false
    }

    for i in 0..pages.len().saturating_sub(1) {
        // 上一页最后一段
        let last_text = pages[i].blocks.last().and_then(para_text);
        let next_text = pages[i + 1].blocks.first().and_then(para_text);
        let (Some(prev), Some(next)) = (last_text, next_text) else {
            continue;
        };
        let continuation_punct = matches!(
            prev.chars().rev().find(|c| !c.is_whitespace()),
            Some('，' | '、' | '；' | '：' | ',' | ';' | ':')
        );
        if prev.chars().count() < 16 || terminal_punct(&prev) {
            continue;
        }
        // 延续标点优先于标题判断（jiamh17/ocr-paragraph-merger 的合并优先级）。
        if !continuation_punct && heading_like(&next) {
            continue;
        }
        // 合并：把下一段的内联追加到上一页最后一段
        let next_inlines = match pages[i + 1].blocks.first() {
            Some(Block::Paragraph(v)) => v.clone(),
            _ => continue,
        };
        if let Some(Block::Paragraph(v)) = pages[i].blocks.last_mut() {
            if let (Some(Inline::Text { text, .. }), Some(Inline::Text { text: nt, .. })) =
                (v.last_mut(), next_inlines.first())
            {
                // 只在纯文本段上拼接（首元素是 Text 且下一段也以 Text 开头）
                text.push_str(nt);
                v.extend(next_inlines.into_iter().skip(1));
            }
        }
        pages[i + 1].blocks.remove(0);
    }
}

/// Parses an OFD package into the document model.
pub fn parse(bytes: &[u8]) -> Result<Document, ConvertError> {
    check_zip_budget(bytes)?;
    let pkg = load_package(bytes)?;

    let mut blocks: Vec<Block> = Vec::new();
    let mut assets: Vec<Asset> = Vec::new();

    for doc in pkg.documents.iter().take(MAX_DOCS) {
        let doc_table = media::doc_media_table(doc);
        let templates = template_map(doc);
        let composites = composite_map(doc);
        let doc_box = doc
            .root_element
            .common_data
            .page_area
            .as_ref()
            .and_then(|area| text::parse_box(&area.physical_box));
        for page in &doc.pages {
            let mut images = Vec::new();
            let _ = collect_page(
                page,
                doc_box,
                &doc_table,
                &templates,
                &composites,
                &mut images,
                &mut blocks,
                &mut assets,
            );
        }
    }

    Ok(Document { blocks, notes: vec![], assets })
}

/// Template pages by id. `CommonData/TemplatePage` and the loaded parts share
/// one order, so the index is the join key (`ofdsdk` does not carry the id on
/// the part).
fn template_map(doc: &ofdsdk::parts::document::Document) -> HashMap<u32, &TemplatePage> {
    let defs = &doc.root_element.common_data.template_page;
    let mut map = HashMap::new();
    for (index, part) in doc.template_pages.iter().enumerate() {
        if let Some(def) = defs.get(index) {
            map.insert(def.id, part);
        }
    }
    map
}

/// Appends one page's blocks and image assets.
///
/// `assets` is also the dedup scope, exactly as before this helper existed:
/// [`parse`] passes the document-wide sink (a resource shared by several pages
/// is one asset), [`parse_pages`] passes the page's own vector (a resource
/// shared by several layers of one page is one asset with a page-local id).
#[allow(clippy::too_many_arguments)]
fn collect_page(
    page: &Page,
    doc_box: Option<(f64, f64, f64, f64)>,
    doc_table: &MediaTable,
    templates: &HashMap<u32, &TemplatePage>,
    composites: &HashMap<u32, &CompositeGraphicUnit>,
    images: &mut Vec<PageImage>,
    blocks: &mut Vec<Block>,
    assets: &mut Vec<Asset>,
) -> (f64, f64) {
    // A page without its own Area inherits CommonData/PageArea (GB/T 33190).
    let page_box = text::page_box(&page.root_element).or(doc_box);
    let (page_width, page_height) =
        page_box.map(|(_, _, width, height)| (width, height)).unwrap_or((0.0, 0.0));
    // 忽略模板页：parts 层把 template_pages 单独列出，这里不遍历；
    // 页面正文在 page.root_element.content（Layer -> 对象）。
    let Some(content) = &page.root_element.content else {
        return (page_width, page_height);
    };

    // 页面级 res 表每页只建一次：放在 ImageObject 循环里会每图重克隆全部资源。
    let page_table = media::page_media_table(page);
    // 页面物理区域的左上角是页面坐标系原点；框不在 (0,0) 时要整体平移。
    let offset = page_box.map(|(x, y, _, _)| (x, y)).unwrap_or((0.0, 0.0));
    // 页面级收集：同一行的多个 TextObject 必须一起排序。
    let mut boxes = Vec::new();

    // 模板页承载抬头、表格框线和固定标签（发票几乎全部如此）。模板内容与
    // 正文共用页面坐标系，一并参与排序；模板里的图片是装饰/印章，跳过。
    for template_ref in &page.root_element.template {
        let Some(template) = templates.get(&template_ref.template_id) else {
            continue;
        };
        let Some(template_content) = &template.root_element.content else {
            continue;
        };
        let template_offset =
            text::page_box(&template.root_element).map(|(x, y, _, _)| (x, y)).unwrap_or(offset);
        let frame = text::Frame::page(template_offset);
        for layer in &template_content.layer {
            collect_template_text(&layer.xml_children, &frame, composites, &mut boxes);
        }
    }

    let frame = text::Frame::page(offset);
    for layer in &content.layer {
        collect_layer_children(
            &layer.xml_children,
            &frame,
            composites,
            &page_table,
            doc_table,
            assets,
            blocks,
            images,
            &mut boxes,
        );
    }
    text::finish_paragraphs(boxes, page_height, blocks);
    (page_width, page_height)
}

/// Composite vector graphics by resource id, from every `Res` of the document.
fn composite_map(doc: &ofdsdk::parts::document::Document) -> HashMap<u32, &CompositeGraphicUnit> {
    fn add<'a>(
        res: &'a ofdsdk::schemas::res::Res,
        map: &mut HashMap<u32, &'a CompositeGraphicUnit>,
    ) {
        for choice in &res.xml_children {
            if let ResContentChoice::CompositeGraphicUnits(units) = choice {
                for unit in &units.composite_graphic_unit {
                    map.insert(unit.id, unit);
                }
            }
        }
    }

    let mut map = HashMap::new();
    for res in &doc.public_res {
        add(&res.root_element, &mut map);
    }
    for res in &doc.document_res {
        add(&res.root_element, &mut map);
    }
    for page in &doc.pages {
        for res in &page.page_res {
            add(&res.root_element, &mut map);
        }
    }
    map
}

/// Walks one layer's objects. PageBlock is a pure grouping node (no transform
/// of its own), so its text still belongs to the same page-level flow; skipping
/// it was what made `helloworld_with_pageblock`-style documents come out empty.
/// CompositeObject content lives in a `CompositeGraphicUnit` resource and keeps
/// that resource's own coordinate frame.
#[allow(clippy::too_many_arguments)]
fn collect_layer_children(
    children: &[LayerContentChoice],
    frame: &text::Frame,
    composites: &HashMap<u32, &CompositeGraphicUnit>,
    page_table: &MediaTable,
    doc_table: &MediaTable,
    assets: &mut Vec<Asset>,
    blocks: &mut Vec<Block>,
    images: &mut Vec<PageImage>,
    boxes: &mut Vec<text::PosBox>,
) {
    for child in children {
        match child {
            LayerContentChoice::TextObject(t) => {
                text::collect_text_object(t, frame, boxes);
            }
            LayerContentChoice::ImageObject(im) => {
                collect_image(im, frame, page_table, doc_table, assets, blocks, images);
            }
            LayerContentChoice::PageBlock(block) => collect_block_children(
                &block.xml_children,
                frame,
                composites,
                page_table,
                doc_table,
                assets,
                blocks,
                images,
                boxes,
            ),
            LayerContentChoice::CompositeObject(co) => collect_composite(
                co, frame, composites, page_table, doc_table, assets, blocks, images, boxes, 0,
            ),
            _ => {}
        }
    }
}

/// Text-only walk over a template page's objects.
fn collect_template_text(
    children: &[LayerContentChoice],
    frame: &text::Frame,
    composites: &HashMap<u32, &CompositeGraphicUnit>,
    boxes: &mut Vec<text::PosBox>,
) {
    for child in children {
        match child {
            LayerContentChoice::TextObject(t) => text::collect_text_object(t, frame, boxes),
            LayerContentChoice::PageBlock(block) => {
                collect_template_block_text(&block.xml_children, frame, composites, boxes);
            }
            LayerContentChoice::CompositeObject(co) => {
                collect_composite_text(co, frame, composites, boxes, 0);
            }
            _ => {}
        }
    }
}

fn collect_template_block_text(
    children: &[PageBlockContentChoice],
    frame: &text::Frame,
    composites: &HashMap<u32, &CompositeGraphicUnit>,
    boxes: &mut Vec<text::PosBox>,
) {
    for child in children {
        match child {
            PageBlockContentChoice::TextObject(t) => text::collect_text_object(t, frame, boxes),
            PageBlockContentChoice::PageBlock(block) => {
                collect_template_block_text(&block.xml_children, frame, composites, boxes);
            }
            PageBlockContentChoice::CompositeObject(co) => {
                collect_composite_text(co, frame, composites, boxes, 0);
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_block_children(
    children: &[PageBlockContentChoice],
    frame: &text::Frame,
    composites: &HashMap<u32, &CompositeGraphicUnit>,
    page_table: &MediaTable,
    doc_table: &MediaTable,
    assets: &mut Vec<Asset>,
    blocks: &mut Vec<Block>,
    images: &mut Vec<PageImage>,
    boxes: &mut Vec<text::PosBox>,
) {
    for child in children {
        match child {
            PageBlockContentChoice::TextObject(t) => text::collect_text_object(t, frame, boxes),
            PageBlockContentChoice::ImageObject(im) => {
                collect_image(im, frame, page_table, doc_table, assets, blocks, images);
            }
            PageBlockContentChoice::PageBlock(block) => collect_block_children(
                &block.xml_children,
                frame,
                composites,
                page_table,
                doc_table,
                assets,
                blocks,
                images,
                boxes,
            ),
            PageBlockContentChoice::CompositeObject(co) => collect_composite(
                co, frame, composites, page_table, doc_table, assets, blocks, images, boxes, 0,
            ),
            _ => {}
        }
    }
}

/// Collects one `ImageObject`: asset bytes for Markdown and a page-space quad
/// for OCR placement.
#[allow(clippy::too_many_arguments)]
fn collect_image(
    im: &ImageObject,
    frame: &text::Frame,
    page_table: &MediaTable,
    doc_table: &MediaTable,
    assets: &mut Vec<Asset>,
    blocks: &mut Vec<Block>,
    images: &mut Vec<PageImage>,
) {
    let Some(asset) = media::collect_page_image(im, page_table, doc_table, assets, blocks) else {
        return;
    };
    match frame.project_quad(&im.boundary) {
        Some(quad) => images.push(PageImage { asset, quad }),
        None => log::debug!("ofd: image has no usable boundary; OCR placement skipped"),
    }
}

/// Page-path composite walk: text plus images (for OCR placement).
#[allow(clippy::too_many_arguments)]
fn collect_composite(
    co: &CompositeObject,
    frame: &text::Frame,
    composites: &HashMap<u32, &CompositeGraphicUnit>,
    page_table: &MediaTable,
    doc_table: &MediaTable,
    assets: &mut Vec<Asset>,
    blocks: &mut Vec<Block>,
    images: &mut Vec<PageImage>,
    boxes: &mut Vec<text::PosBox>,
    depth: usize,
) {
    if depth >= 8 || co.visible == Some(false) {
        return;
    }
    let Some(unit) = composites.get(&co.resource_id) else {
        return;
    };
    let Some(child_frame) = frame.composite(&co.boundary, co.ctm.as_deref()) else {
        return;
    };
    collect_ct_block(
        &unit.content.xml_children,
        &child_frame,
        composites,
        page_table,
        doc_table,
        assets,
        blocks,
        images,
        boxes,
        depth + 1,
    );
}

#[allow(clippy::too_many_arguments)]
fn collect_ct_block(
    children: &[CtPageBlockContentChoice],
    frame: &text::Frame,
    composites: &HashMap<u32, &CompositeGraphicUnit>,
    page_table: &MediaTable,
    doc_table: &MediaTable,
    assets: &mut Vec<Asset>,
    blocks: &mut Vec<Block>,
    images: &mut Vec<PageImage>,
    boxes: &mut Vec<text::PosBox>,
    depth: usize,
) {
    for child in children {
        match child {
            CtPageBlockContentChoice::TextObject(t) => {
                text::collect_text_object(t, frame, boxes);
            }
            CtPageBlockContentChoice::ImageObject(im) => {
                collect_image(im, frame, page_table, doc_table, assets, blocks, images);
            }
            CtPageBlockContentChoice::PageBlock(block) => {
                collect_block_children(
                    &block.xml_children,
                    frame,
                    composites,
                    page_table,
                    doc_table,
                    assets,
                    blocks,
                    images,
                    boxes,
                );
            }
            CtPageBlockContentChoice::CompositeObject(co) => {
                collect_composite(
                    co, frame, composites, page_table, doc_table, assets, blocks, images, boxes,
                    depth,
                );
            }
            _ => {}
        }
    }
}

/// Collects a `CompositeObject`'s text through its `CompositeGraphicUnit`.
/// Nested composites recurse, bounded to keep a malformed package finite.
fn collect_composite_text(
    co: &CompositeObject,
    frame: &text::Frame,
    composites: &HashMap<u32, &CompositeGraphicUnit>,
    boxes: &mut Vec<text::PosBox>,
    depth: usize,
) {
    if depth >= 8 || co.visible == Some(false) {
        return;
    }
    let Some(unit) = composites.get(&co.resource_id) else {
        return;
    };
    let Some(child_frame) = frame.composite(&co.boundary, co.ctm.as_deref()) else {
        return;
    };
    collect_ct_block_text(&unit.content.xml_children, &child_frame, composites, boxes, depth + 1);
}

fn collect_ct_block_text(
    children: &[CtPageBlockContentChoice],
    frame: &text::Frame,
    composites: &HashMap<u32, &CompositeGraphicUnit>,
    boxes: &mut Vec<text::PosBox>,
    depth: usize,
) {
    for child in children {
        match child {
            CtPageBlockContentChoice::TextObject(t) => {
                text::collect_text_object(t, frame, boxes);
            }
            CtPageBlockContentChoice::PageBlock(block) => {
                collect_template_block_text(&block.xml_children, frame, composites, boxes);
            }
            CtPageBlockContentChoice::CompositeObject(co) => {
                collect_composite_text(co, frame, composites, boxes, depth);
            }
            _ => {}
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn document_xml(body: &str) -> Vec<u8> {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ofd:Document xmlns:ofd=\"http://www.ofdspec.org/2016\"><ofd:CommonData/>{body}<ofd:Pages/></ofd:Document>"
        )
        .into_bytes()
    }

    #[test]
    fn strip_drops_view_preferences_and_keeps_the_rest() {
        let body = document_xml(
            "<ofd:VPreferences><ofd:PageMode>0</ofd:PageMode><ofd:ZoomMode>0.00000</ofd:ZoomMode></ofd:VPreferences>",
        );
        let out = strip_view_preferences(&body).expect("VPreferences should be removed");
        let out_text = text(&out);
        assert!(!out_text.contains("VPreferences"));
        assert!(!out_text.contains("ZoomMode"));
        assert!(out_text.contains("<ofd:CommonData/>"));
        assert!(out_text.contains("<ofd:Pages/>"));
    }

    #[test]
    fn strip_handles_self_closing_and_absent_blocks() {
        let self_closing = document_xml("<ofd:VPreferences/>");
        let out = strip_view_preferences(&self_closing).expect("self-closing block removed");
        assert!(!text(&out).contains("VPreferences"));
        assert!(strip_view_preferences(&document_xml("")).is_none());
    }

    #[test]
    fn rewrite_normalizes_any_non_canonical_zoom_mode() {
        for value in ["0.00000", "1", "2.0", "9", "abc"] {
            let body = document_xml(&format!("<ofd:ZoomMode>{value}</ofd:ZoomMode>"));
            let out = rewrite_zoom_modes(&body).expect("should rewrite");
            assert!(
                text(&out).contains("<ofd:ZoomMode>Default</ofd:ZoomMode>"),
                "value={value} out={}",
                text(&out)
            );
        }
    }

    #[test]
    fn rewrite_leaves_canonical_values_alone() {
        let body = document_xml(
            "<ofd:ZoomMode>Default</ofd:ZoomMode><ofd:ZoomMode>FitHeight</ofd:ZoomMode>\
             <ofd:ZoomMode>FitWidth</ofd:ZoomMode><ofd:ZoomMode>FitRect</ofd:ZoomMode>",
        );
        assert!(rewrite_zoom_modes(&body).is_none());
    }

    #[test]
    fn rewrite_ignores_zoom_mode_mentions_outside_tags() {
        let body = document_xml("<!-- ZoomMode 2 --><ofd:Note>ZoomMode: 1</ofd:Note>");
        assert!(rewrite_zoom_modes(&body).is_none());
    }

    #[test]
    fn error_names_view_preferences_only_for_preference_fields() {
        assert!(error_names_view_preferences(
            "invalid enum value while parsing ZoomMode: \"0.00000\""
        ));
        assert!(error_names_view_preferences("invalid enum value while parsing PageMode: \"0\""));
        assert!(error_names_view_preferences(
            "invalid field `hide_toolbar` while parsing CtVPreferences: \"0.00000\""
        ));
        assert!(!error_names_view_preferences("missing field `Pages` while parsing Document"));
        assert!(!error_names_view_preferences("not a readable OFD package: invalid zip header"));
    }

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut writer = zip::ZipWriter::new(Cursor::new(&mut out));
        for (name, data) in entries {
            writer.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
        out
    }

    fn zip_entries(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut out = Vec::new();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).unwrap();
            let name = entry.name().unwrap().into_owned();
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            out.push((name, data));
        }
        out
    }

    #[test]
    fn sanitize_strips_preferences_and_keeps_other_entries_identical() {
        let doc = document_xml(
            "<ofd:VPreferences><ofd:ZoomMode>0.00000</ofd:ZoomMode></ofd:VPreferences>",
        );
        let blob: Vec<u8> = (0..64).map(|b| b as u8).collect();
        let original = build_zip(&[("Doc_0/Document.xml", &doc), ("Doc_0/Image.png", &blob)]);

        let fixed = sanitize_view_preferences(&original)
            .unwrap()
            .expect("non-standard preferences should trigger a rewrite");
        let entries = zip_entries(&fixed);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "Doc_0/Document.xml");
        assert_eq!(entries[1].0, "Doc_0/Image.png");
        assert!(!text(&entries[0].1).contains("VPreferences"));
        assert_eq!(entries[1].1, blob, "binary entry must stay byte-identical");
    }

    #[test]
    fn sanitize_returns_none_without_preference_problems() {
        let clean = document_xml("<ofd:ZoomMode>FitHeight</ofd:ZoomMode>");
        let original = build_zip(&[("Doc_0/Document.xml", &clean)]);
        assert!(sanitize_view_preferences(&original).unwrap().is_none());
    }

    fn ofd_xml(doc_body: &str) -> Vec<u8> {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ofd:OFD xmlns:ofd=\"http://www.ofdspec.org/2016\" DocType=\"OFD\" Version=\"1.0\"><ofd:DocBody>{doc_body}</ofd:DocBody></ofd:OFD>"
        )
        .into_bytes()
    }

    #[test]
    fn doc_type_rewrites_the_archival_subset_to_ofd() {
        let double = b"<ofd:OFD xmlns:ofd=\"x\" DocType=\"OFD-A\" Version=\"1.0\"/>";
        let out = rewrite_ofd_doc_type(double).expect("OFD-A should be rewritten");
        assert!(text(&out).contains("DocType=\"OFD\""));
        assert!(!text(&out).contains("OFD-A"));

        let single = b"<ofd:OFD DocType='ofd-a' Version=\"1.0\"/>";
        let out = rewrite_ofd_doc_type(single).expect("case-insensitive single quotes");
        assert!(text(&out).contains("DocType='OFD'"));

        assert!(rewrite_ofd_doc_type(b"<ofd:OFD DocType=\"OFD\" Version=\"1.0\"/>").is_none());
    }

    #[test]
    fn strip_drops_every_non_content_pointer() {
        let doc = document_xml(
            "<ofd:Annotations>Annots/Annotations.xml</ofd:Annotations>\
             <ofd:Attachments>Attachments.xml</ofd:Attachments>\
             <ofd:CustomTags>Tags.xml</ofd:CustomTags>\
             <ofd:Extensions>Ext.xml</ofd:Extensions>",
        );
        let out = strip_non_content_elements(&doc).expect("pointers should be removed");
        let out_text = text(&out);
        for gone in ["Annotations", "Attachments", "CustomTags", "Extensions"] {
            assert!(!out_text.contains(gone), "{gone} still present: {out_text}");
        }
        assert!(out_text.contains("<ofd:CommonData/>"));
        assert!(out_text.contains("<ofd:Pages/>"));

        let ofd = ofd_xml(
            "<ofd:DocInfo/><ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>\
             <ofd:Versions><ofd:Version ID=\"1\"/></ofd:Versions>\
             <ofd:Signatures>Signatures/Signatures.xml</ofd:Signatures>",
        );
        let out = strip_non_content_elements(&ofd).expect("Versions and Signatures removed");
        let out_text = text(&out);
        assert!(!out_text.contains("Versions"));
        assert!(!out_text.contains("Signatures"));
        assert!(out_text.contains("Doc_0/Document.xml"));
    }

    #[test]
    fn strip_leaves_similar_names_alone() {
        let xml = b"<ofd:Document><ofd:Version ID=\"1\"/><ofd:Signature ID=\"2\"/></ofd:Document>";
        assert!(strip_non_content_elements(xml).is_none());
    }

    #[test]
    fn doc_type_error_needle_matches_only_the_doc_type() {
        assert!(error_names_doc_type("invalid enum value while parsing OfdDocType: \"OFD-A\""));
        assert!(!error_names_doc_type("missing field `boundary` while parsing TextObject"));
        assert!(!error_names_doc_type("not a readable OFD package: invalid zip header"));
    }

    #[test]
    fn ensure_doc_id_inserts_when_missing() {
        let xml = b"<ofd:OFD><ofd:DocBody><ofd:DocInfo><ofd:Creator>x</ofd:Creator></ofd:DocInfo></ofd:DocBody></ofd:OFD>";
        let out = ensure_doc_id(xml).expect("should insert DocID");
        let text = text(&out);
        assert!(text.contains("<ofd:DocInfo><ofd:DocID></ofd:DocID><ofd:Creator>"), "{text}");
    }

    #[test]
    fn ensure_doc_id_expands_self_closing_doc_info() {
        let xml = b"<ofd:OFD><ofd:DocBody><ofd:DocInfo/></ofd:DocBody></ofd:OFD>";
        let out = ensure_doc_id(xml).expect("should expand DocInfo");
        let text = text(&out);
        assert!(
            text.contains("<ofd:DocInfo><ofd:DocID></ofd:DocID></ofd:DocInfo>"),
            "{text}"
        );
    }

    #[test]
    fn ensure_doc_id_leaves_existing_alone() {
        let xml = b"<ofd:DocInfo><ofd:DocID>abc</ofd:DocID></ofd:DocInfo>";
        assert!(ensure_doc_id(xml).is_none());
        let empty = b"<ofd:DocInfo><ofd:DocID/></ofd:DocInfo>";
        assert!(ensure_doc_id(empty).is_none());
    }

    #[test]
    fn sanitize_doc_info_rewrites_ofd_xml_only() {
        let ofd = b"<ofd:OFD><ofd:DocBody><ofd:DocInfo><ofd:Creator>x</ofd:Creator></ofd:DocInfo></ofd:DocBody></ofd:OFD>";
        let blob: Vec<u8> = (0..64).map(|b| b as u8).collect();
        let original = build_zip(&[("OFD.xml", ofd), ("Doc_0/Image.png", &blob)]);
        let fixed = sanitize_doc_info(&original).unwrap().expect("DocID repair");
        let entries = zip_entries(&fixed);
        assert!(text(&entries[0].1).contains("<ofd:DocID>"));
        assert_eq!(entries[1].1, blob);
    }

    #[test]
    fn sanitize_doc_type_rewrites_only_xml_and_keeps_other_entries() {
        let ofd = b"<ofd:OFD DocType=\"OFD-A\" Version=\"1.0\"/>";
        let blob: Vec<u8> = (0..64).map(|b| b as u8).collect();
        let original = build_zip(&[("OFD.xml", ofd), ("Doc_0/Image.png", &blob)]);

        let fixed = sanitize_doc_type(&original).unwrap().expect("OFD-A should trigger a rewrite");
        let entries = zip_entries(&fixed);
        assert_eq!(entries.len(), 2);
        assert!(text(&entries[0].1).contains("DocType=\"OFD\""));
        assert_eq!(entries[1].1, blob, "binary entry must stay byte-identical");
    }

    #[test]
    fn sanitize_non_content_parts_strips_and_keeps_other_entries() {
        let doc = document_xml("<ofd:Annotations>Annots/Annotations.xml</ofd:Annotations>");
        let blob: Vec<u8> = (0..64).map(|b| b as u8).collect();
        let original = build_zip(&[("Doc_0/Document.xml", &doc), ("Doc_0/Image.png", &blob)]);

        let fixed = sanitize_non_content_parts(&original)
            .unwrap()
            .expect("annotations pointer should trigger a rewrite");
        let entries = zip_entries(&fixed);
        assert_eq!(entries.len(), 2);
        assert!(!text(&entries[0].1).contains("Annotations"));
        assert_eq!(entries[1].1, blob, "binary entry must stay byte-identical");
    }

    #[test]
    fn cross_page_paragraph_continuation_joins() {
        fn page(index: u32, paras: &[&str]) -> PageAssets {
            PageAssets {
                index,
                blocks: paras
                    .iter()
                    .map(|t| Block::Paragraph(vec![Inline::Text { text: t.to_string(), style: crate::model::Style::PLAIN }]))
                    .collect(),
                assets: Vec::new(),
                images: Vec::new(),
                width_mm: 210.0,
                height_mm: 297.0,
            }
        }
        let mut pages = vec![
            page(0, &["第一章总则", "第三条坚持公平公正、程序完备、综合监管的原则，平等"]),
            page(1, &["对待各类投资主体。", "第四条本专项投资应用于计划新开工项目。"]),
        ];
        merge_page_continuations(&mut pages);
        // 页 1 的首段被并到页 0 末段
        assert_eq!(pages[1].blocks.len(), 1);
        let last = match pages[0].blocks.last().unwrap() {
            Block::Paragraph(v) => v.iter().find_map(|i| if let Inline::Text { text, .. } = i { Some(text.clone()) } else { None }).unwrap(),
            _ => panic!("expected paragraph"),
        };
        assert!(last.ends_with("对待各类投资主体。"), "{last}");
    }

    #[test]
    fn cross_page_merge_does_not_join_heading_or_terminal() {
        fn page(index: u32, paras: &[&str]) -> PageAssets {
            PageAssets {
                index,
                blocks: paras
                    .iter()
                    .map(|t| Block::Paragraph(vec![Inline::Text { text: t.to_string(), style: crate::model::Style::PLAIN }]))
                    .collect(),
                assets: Vec::new(),
                images: Vec::new(),
                width_mm: 210.0,
                height_mm: 297.0,
            }
        }
        // 前页已句末标点：不并
        let mut pages = vec![
            page(0, &["本条已结束。"]),
            page(1, &["下一段新内容。"]),
        ];
        merge_page_continuations(&mut pages);
        assert_eq!(pages[1].blocks.len(), 1);

        // 下一页以标题开头：不并
        let mut pages = vec![
            page(0, &["上一页末尾没有标点的半句"]),
            page(1, &["第二章支持范围"]),
        ];
        merge_page_continuations(&mut pages);
        assert_eq!(pages[1].blocks.len(), 1);
    }
}
