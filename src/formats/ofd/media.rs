//! Image extraction for OFD pages.
//!
//! V1: an `ImageObject`'s bytes are resolved through the page resource
//! (`MultiMedias`), added to `Document::assets`, and the image is emitted as
//! its own paragraph appended at the end of the page's text. Precise
//! in-line placement by position is future work.

use std::collections::HashMap;
use std::sync::Arc;

use ofdsdk::parts::page::Page;
use ofdsdk::schemas::page::ImageObject;
use ofdsdk::schemas::res::ResContentChoice;

use crate::model::{Asset, AssetId, Block, ImageSource, Inline};

/// Media table row: shared bytes (a seal/background image referenced on many
/// pages or layers must not be deep-copied per reference), MIME, origin part.
pub(crate) type MediaTable = HashMap<u32, (Arc<Vec<u8>>, String, String)>;

/// Format attribute -> MIME type (best effort; falls back to the bytes).
fn mime_of(format: &Option<String>) -> String {
    let f = format.as_deref().unwrap_or("").to_ascii_lowercase();
    match f.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Resolve one page's media table: resource id -> (bytes, mime, origin).
pub(crate) fn page_media_table(page: &Page) -> MediaTable {
    let mut table = HashMap::new();
    for res in &page.page_res {
        for choice in &res.root_element.xml_children {
            let ResContentChoice::MultiMedias(m) = choice else { continue };
            for (media, file) in m.multi_media.iter().zip(res.page_res_media_files.iter()) {
                table.insert(
                    media.id,
                    (
                        Arc::new(file.part_content.clone()),
                        mime_of(&media.format),
                        file.inner_path.clone(),
                    ),
                );
            }
        }
    }
    table
}

/// Resolve a document's own resource tables (`DocumentRes` + `PublicRes`),
/// same shape as [`page_media_table`]. Page-level resources win; these are
/// the fallback, as GB/T 33190 §7.5 resolves them.
pub(crate) fn doc_media_table(doc: &ofdsdk::parts::document::Document) -> MediaTable {
    let mut table = HashMap::new();
    for res in &doc.public_res {
        collect_media(
            res.inner_path.as_str(),
            &res.root_element,
            &res.public_res_media_files,
            &mut table,
        );
    }
    for res in &doc.document_res {
        collect_media(
            res.inner_path.as_str(),
            &res.root_element,
            &res.document_res_media_files,
            &mut table,
        );
    }
    table
}

/// MIME by magic bytes when the package does not declare a usable format.
fn mime_of_or_sniff(format: &Option<String>, bytes: &[u8]) -> String {
    let declared = mime_of(format);
    if declared != "application/octet-stream" {
        return declared;
    }
    match bytes {
        [0xFF, 0xD8, 0xFF, ..] => "image/jpeg".to_string(),
        [0x89, b'P', b'N', b'G', ..] => "image/png".to_string(),
        [b'G', b'I', b'F', b'8', ..] => "image/gif".to_string(),
        [b'B', b'M', ..] => "image/bmp".to_string(),
        [b'I', b'I', 0x2A, 0x00, ..] | [b'M', b'M', 0x00, 0x2A, ..] => "image/tiff".to_string(),
        [0xFF, 0x4F, 0xFF, 0x51, ..] => "image/jp2".to_string(),
        _ => "application/octet-stream".to_string(),
    }
}

/// One `Res` of media entries → table rows.
fn collect_media<F: MediaFilePart>(
    _res_path: &str,
    res: &ofdsdk::schemas::res::Res,
    files: &[F],
    table: &mut MediaTable,
) {
    for choice in &res.xml_children {
        let ResContentChoice::MultiMedias(m) = choice else { continue };
        for (media, file) in m.multi_media.iter().zip(files) {
            table.insert(
                media.id,
                (
                    Arc::new(file.part_content().to_vec()),
                    mime_of_or_sniff(&media.format, file.part_content()),
                    file.inner_path().to_string(),
                ),
            );
        }
    }
}

/// ofdsdk types the page/document/public media file parts separately; unify.
trait MediaFilePart {
    fn part_content(&self) -> &[u8];
    fn inner_path(&self) -> &str;
}
impl MediaFilePart for ofdsdk::parts::page_res_media_file::PageResMediaFile {
    fn part_content(&self) -> &[u8] {
        &self.part_content
    }
    fn inner_path(&self) -> &str {
        &self.inner_path
    }
}
impl MediaFilePart for ofdsdk::parts::document_res_media_file::DocumentResMediaFile {
    fn part_content(&self) -> &[u8] {
        &self.part_content
    }
    fn inner_path(&self) -> &str {
        &self.inner_path
    }
}
impl MediaFilePart for ofdsdk::parts::public_res_media_file::PublicResMediaFile {
    fn part_content(&self) -> &[u8] {
        &self.part_content
    }
    fn inner_path(&self) -> &str {
        &self.inner_path
    }
}

/// Add the image referenced by `im` to `assets` and append an image
/// paragraph to `blocks`. Missing/unknown resources are skipped (logged at
/// debug): a broken reference must not fail the whole document.
///
/// `page_table` is built once per page by the caller — rebuilding it per
/// `ImageObject` would re-clone every page resource per image.
pub(crate) fn collect_page_image(
    im: &ImageObject,
    page_table: &MediaTable,
    doc_table: &MediaTable,
    assets: &mut Vec<Asset>,
    blocks: &mut Vec<Block>,
) -> Option<usize> {
    let found = page_table
        .get(&im.resource_id)
        .cloned()
        .or_else(|| doc_table.get(&im.resource_id).cloned());
    let Some((bytes, mime, origin)) = found else {
        log::debug!("ofd: image resource {} not found; skipping", im.resource_id);
        return None;
    };
    let bytes = (*bytes).clone();

    // Deduplicate: the same resource may be referenced on several layers.
    if let Some(existing) = assets.iter().position(|a| a.origin_part == origin) {
        blocks.push(Block::Paragraph(vec![Inline::Image {
            alt: String::new(),
            source: ImageSource::Asset(AssetId(existing)),
        }]));
        return Some(existing);
    }

    let id = AssetId(assets.len());
    assets.push(Asset { id, media_type: mime, origin_part: origin, bytes });
    blocks.push(Block::Paragraph(vec![Inline::Image {
        alt: String::new(),
        source: ImageSource::Asset(id),
    }]));
    Some(id.0)
}
