//! OFD (Open Fixed-layout Document, GB/T 33190-2016) frontend.
//!
//! Parses via the `ofdsdk` package layer (which already resolves the OFD
//! container, document, page tree and resources) and extracts text + image
//! content into the document model. Reading order is reconstructed from the
//! glyph-origin coordinates each `TextCode` carries.

mod media;
mod text;

use std::io::Cursor;

use ofdsdk::parts::ofd_package::OfdPackage;

use crate::error::ConvertError;
use crate::model::{Block, Document};

/// A document body in one OFD package: `doc_bodies[0]` is the main one.
const MAX_DOCS: usize = 1;

/// Parses an OFD package into the document model.
pub fn parse(bytes: &[u8]) -> Result<Document, ConvertError> {
    let pkg = OfdPackage::new(Cursor::new(bytes))
        .map_err(|e| ConvertError::malformed(format!("not a readable OFD package: {e}")))?;

    let mut blocks: Vec<Block> = Vec::new();
    let mut assets: Vec<crate::model::Asset> = Vec::new();

    for doc in pkg.documents.iter().take(MAX_DOCS) {
        let doc_table = media::doc_media_table(doc);
        for page in &doc.pages {
            // 忽略模板页：parts 层把 template_pages 单独列出，这里不遍历；
            // 页面正文在 page.root_element.content（Layer -> 对象）。
            let Some(content) = &page.root_element.content else { continue };

            // 页面级收集：同一行的多个 TextObject 必须一起排序。
            let mut boxes = Vec::new();
            for layer in &content.layer {
                for child in &layer.xml_children {
                    match child {
                        ofdsdk::schemas::page::LayerContentChoice::TextObject(t) => {
                            text::collect_text_object(t, &mut boxes);
                        }
                        ofdsdk::schemas::page::LayerContentChoice::ImageObject(im) => {
                            // 图片：V1 追加到页尾（印章/二维码多在角落），
                            // 其 asset 字节由页级 res 表按 resource_id 解析。
                            media::collect_page_image(im, page, &doc_table, &mut assets, &mut blocks);
                        }
                        _ => {} // Path/Composite/PageBlock: V1 跳过
                    }
                }
            }
            text::finish_paragraphs(boxes, &mut blocks);
        }
    }

    Ok(Document { blocks, notes: vec![], assets })
}

