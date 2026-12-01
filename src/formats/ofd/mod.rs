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
use ofdsdk::schemas::page::LayerContentChoice;

use crate::error::ConvertError;
use crate::model::{Asset, Block, Document};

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
    VIEW_PREFERENCE_ERROR_NEEDLES
        .iter()
        .any(|needle| message.contains(needle))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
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
        if !prefix
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
        {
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
            let Some(close_gt_rel) = xml[close_name + 12..].iter().position(|&b| b == b'>')
            else {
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
        if !prefix
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
        {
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
        let start = inner_start
            + span
                .iter()
                .take_while(|b| b.is_ascii_whitespace())
                .count();
        let end = lt_close + inner_start
            - span
                .iter()
                .rev()
                .take_while(|b| b.is_ascii_whitespace())
                .count();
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
    if out == xml {
        None
    } else {
        Some(out)
    }
}

/// Canonical values pass through; anything else becomes "Default".
fn zoom_mode_replacement(value: &[u8]) -> Option<&'static str> {
    let text = std::str::from_utf8(value).ok()?;
    if ZOOM_MODE_VALUES.contains(&text.trim()) {
        None
    } else {
        Some("Default")
    }
}

/// Rebuilds the package with viewing preferences made parseable: the
/// `<ofd:VPreferences>` block is dropped (falling back to ZoomMode
/// normalization when no block exists). Returns `Ok(None)` when no entry
/// needed a change, so the common case keeps the original bytes untouched.
fn sanitize_view_preferences(bytes: &[u8]) -> Result<Option<Vec<u8>>, ConvertError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| ConvertError::malformed(format!("OFD preferences sanitize: {e}")))?;
    let mut out: Vec<u8> = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(Cursor::new(&mut out));
        let mut changed = false;
        for i in 0..archive.len() {
            let mut entry = archive
                .by_index(i)
                .map_err(|e| ConvertError::malformed(format!("OFD preferences sanitize: {e}")))?;
            let name = entry
                .name()
                .map_err(|e| ConvertError::malformed(format!("OFD preferences sanitize: {e}")))?
                .into_owned();
            let mut raw = Vec::new();
            entry
                .read_to_end(&mut raw)
                .map_err(|e| ConvertError::malformed(format!("OFD preferences sanitize: {e}")))?;
            let is_xml = name.to_ascii_lowercase().ends_with(".xml");
            let mut rewritten_here = false;
            if is_xml {
                let fixed = strip_view_preferences(&raw).or_else(|| rewrite_zoom_modes(&raw));
                if let Some(fixed) = fixed {
                    raw = fixed;
                    rewritten_here = true;
                    changed = true;
                }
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
                .map_err(|e| ConvertError::malformed(format!("OFD preferences sanitize: {e}")))?;
            writer
                .write_all(&raw)
                .map_err(|e| ConvertError::malformed(format!("OFD preferences sanitize: {e}")))?;
        }
        writer
            .finish()
            .map_err(|e| ConvertError::malformed(format!("OFD preferences sanitize: {e}")))?;
        Ok(if changed { Some(out) } else { None })
    }
}

/// Opens an OFD package, tolerating non-standard viewing preferences: a
/// parse failure that names one of their fields triggers one sanitize pass
/// (preferences do not affect extraction). The original error is reported
/// unchanged when the retry fails too.
fn load_package(bytes: &[u8]) -> Result<OfdPackage, ConvertError> {
    match OfdPackage::new(Cursor::new(bytes)) {
        Ok(pkg) => Ok(pkg),
        Err(error) => {
            let original = ConvertError::malformed(format!("not a readable OFD package: {error}"));
            if !error_names_view_preferences(&original.to_string()) {
                return Err(original);
            }
            let Ok(Some(fixed)) = sanitize_view_preferences(bytes) else {
                return Err(original);
            };
            match OfdPackage::new(Cursor::new(&fixed)) {
                Ok(pkg) => {
                    log::warn!(
                        "OFD viewing preferences were not standard; dropped the block and read the content"
                    );
                    Ok(pkg)
                }
                Err(_) => Err(original),
            }
        }
    }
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
        for page in &doc.pages {
            let mut blocks = Vec::new();
            let mut assets = Vec::new();
            collect_page(page, &doc_table, &mut blocks, &mut assets);
            pages.push(PageAssets { index, blocks, assets });
            index = index.wrapping_add(1);
        }
    }

    Ok(pages)
}

/// Parses an OFD package into the document model.
pub fn parse(bytes: &[u8]) -> Result<Document, ConvertError> {
    check_zip_budget(bytes)?;
    let pkg = load_package(bytes)?;

    let mut blocks: Vec<Block> = Vec::new();
    let mut assets: Vec<Asset> = Vec::new();

    for doc in pkg.documents.iter().take(MAX_DOCS) {
        let doc_table = media::doc_media_table(doc);
        for page in &doc.pages {
            collect_page(page, &doc_table, &mut blocks, &mut assets);
        }
    }

    Ok(Document { blocks, notes: vec![], assets })
}

/// Appends one page's blocks and image assets.
///
/// `assets` is also the dedup scope, exactly as before this helper existed:
/// [`parse`] passes the document-wide sink (a resource shared by several pages
/// is one asset), [`parse_pages`] passes the page's own vector (a resource
/// shared by several layers of one page is one asset with a page-local id).
fn collect_page(
    page: &Page,
    doc_table: &MediaTable,
    blocks: &mut Vec<Block>,
    assets: &mut Vec<Asset>,
) {
    // 忽略模板页：parts 层把 template_pages 单独列出，这里不遍历；
    // 页面正文在 page.root_element.content（Layer -> 对象）。
    let Some(content) = &page.root_element.content else { return };

    // 页面级 res 表每页只建一次：放在 ImageObject 循环里会每图重克隆全部资源。
    let page_table = media::page_media_table(page);
    // 页面级收集：同一行的多个 TextObject 必须一起排序。
    let mut boxes = Vec::new();
    for layer in &content.layer {
        for child in &layer.xml_children {
            match child {
                LayerContentChoice::TextObject(t) => {
                    text::collect_text_object(t, &mut boxes);
                }
                LayerContentChoice::ImageObject(im) => {
                    // 图片：V1 追加到页尾（印章/二维码多在角落），
                    // 其 asset 字节由页级 res 表按 resource_id 解析。
                    media::collect_page_image(im, &page_table, doc_table, assets, blocks);
                }
                _ => {} // Path/Composite/PageBlock: V1 跳过
            }
        }
    }
    text::finish_paragraphs(boxes, blocks);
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
        assert!(error_names_view_preferences(
            "invalid enum value while parsing PageMode: \"0\""
        ));
        assert!(error_names_view_preferences(
            "invalid field `hide_toolbar` while parsing CtVPreferences: \"0.00000\""
        ));
        assert!(!error_names_view_preferences(
            "missing field `Pages` while parsing Document"
        ));
        assert!(!error_names_view_preferences(
            "not a readable OFD package: invalid zip header"
        ));
    }

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut writer = zip::ZipWriter::new(Cursor::new(&mut out));
        for (name, data) in entries {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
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
}
