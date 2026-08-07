//! Image extraction for OFD pages.
//!
//! V1: an `ImageObject`'s bytes are resolved through the page resource
//! (`MultiMedias`), added to `Document::assets`, and the image is emitted as
//! its own paragraph appended at the end of the page's text. Precise
//! in-line placement by position is future work.

use std::collections::HashMap;

use ofdsdk::parts::page::Page;
use ofdsdk::schemas::page::ImageObject;
use ofdsdk::schemas::res::ResContentChoice;

use crate::model::{Asset, AssetId, Block, ImageSource, Inline};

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
fn page_media_table(page: &Page) -> HashMap<u32, (Vec<u8>, String, String)> {
    let mut table = HashMap::new();
    for res in &page.page_res {
        for choice in &res.root_element.xml_children {
            let ResContentChoice::MultiMedias(m) = choice else { continue };
            for (media, file) in m.multi_media.iter().zip(res.page_res_media_files.iter()) {
                table.insert(media.id, (file.part_content.clone(), mime_of(&media.format), file.inner_path.clone()));
            }
        }
    }
    table
}

/// Add the image referenced by `im` to `assets` and append an image
/// paragraph to `blocks`. Missing/unknown resources are skipped (logged at
/// debug): a broken reference must not fail the whole document.
pub(crate) fn collect_page_image(
    im: &ImageObject,
    page: &Page,
    assets: &mut Vec<Asset>,
    blocks: &mut Vec<Block>,
) {
    let table = page_media_table(page);
    let Some((bytes, mime, origin)) = table.get(&im.resource_id).cloned() else {
        log::debug!("ofd: image resource {} not found; skipping", im.resource_id);
        return;
    };

    // Deduplicate: the same resource may be referenced on several layers.
    if let Some(existing) = assets.iter().position(|a| a.origin_part == origin) {
        blocks.push(Block::Paragraph(vec![Inline::Image {
            alt: String::new(),
            source: ImageSource::Asset(AssetId(existing)),
        }]));
        return;
    }

    let id = AssetId(assets.len());
    assets.push(Asset {
        id,
        media_type: mime,
        origin_part: origin,
        bytes,
    });
    blocks.push(Block::Paragraph(vec![Inline::Image {
        alt: String::new(),
        source: ImageSource::Asset(id),
    }]));
}
