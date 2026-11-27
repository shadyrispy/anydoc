//! OFD (Open Fixed-layout Document, GB/T 33190-2016) frontend.
//!
//! Parses via the `ofdsdk` package layer (which already resolves the OFD
//! container, document, page tree and resources) and extracts text + image
//! content into the document model. Reading order is reconstructed from the
//! glyph-origin coordinates each `TextCode` carries.

mod media;
mod text;

use std::collections::HashMap;
use std::io::Cursor;

use ofdsdk::parts::ofd_package::OfdPackage;
use ofdsdk::parts::page::Page;
use ofdsdk::schemas::page::LayerContentChoice;

use crate::error::ConvertError;
use crate::model::{Asset, Block, Document};

/// A document body in one OFD package: `doc_bodies[0]` is the main one.
const MAX_DOCS: usize = 1;

/// One page's media resources: resource id -> (bytes, MIME, origin part).
type MediaTable = HashMap<u32, (Vec<u8>, String, String)>;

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
    let pkg = OfdPackage::new(Cursor::new(bytes))
        .map_err(|e| ConvertError::malformed(format!("not a readable OFD package: {e}")))?;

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
    let pkg = OfdPackage::new(Cursor::new(bytes))
        .map_err(|e| ConvertError::malformed(format!("not a readable OFD package: {e}")))?;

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
                    media::collect_page_image(im, page, doc_table, assets, blocks);
                }
                _ => {} // Path/Composite/PageBlock: V1 跳过
            }
        }
    }
    text::finish_paragraphs(boxes, blocks);
}