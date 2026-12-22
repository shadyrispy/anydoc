//! End-to-end OFD conversion: a synthetic minimal OFD package is built with
//! the `zip` crate and pushed through the public API.

use anydoc::{Format, to_markdown_bytes};
use std::io::{Cursor, Write};

const OFD_NS: &str = "http://www.ofdspec.org/2016";

fn zip_of(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in parts {
        w.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
        w.write_all(bytes).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// A two-line OFD: "标题" over "正文内容", plus a small single-layer page.
fn minimal_ofd() -> Vec<u8> {
    let ofd_xml = format!(
        r#"<ofd:OFD xmlns:ofd="{OFD_NS}" DocType="OFD" Version="1.0">
           <ofd:DocBody>
             <ofd:DocInfo><ofd:DocID>doc-1</ofd:DocID></ofd:DocInfo>
             <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
           </ofd:DocBody>
         </ofd:OFD>"#
    );
    let document_xml = format!(
        r#"<ofd:Document xmlns:ofd="{OFD_NS}" Version="1.0">
             <ofd:CommonData>
               <ofd:MaxUnitID>1</ofd:MaxUnitID>
               <ofd:PageArea><ofd:PhysicalBox>0 0 210 297</ofd:PhysicalBox></ofd:PageArea>
             </ofd:CommonData>
             <ofd:Pages>
               <ofd:Page ID="1" BaseLoc="Pages/Page_0.xml"/>
             </ofd:Pages>
           </ofd:Document>"#
    );
    // TextCode: glyph indices and characters interleaved; \000c is the OFD
    // escape for the 0x0C separator and the odd segments are the characters.
    let page_xml = format!(
        r#"<ofd:Page xmlns:ofd="{OFD_NS}">
             <ofd:Content>
               <ofd:Layer ID="1">
                 <ofd:TextObject ID="1" Boundary="20 40 40 10" CTM="1 0 0 1 0 0"
                                 Font="1" Size="5">
                   <ofd:TextCode X="20" Y="50">0 1\000c标题</ofd:TextCode>
                 </ofd:TextObject>
                 <ofd:TextObject ID="2" Boundary="20 60 60 10" CTM="1 0 0 1 0 0"
                                 Font="1" Size="5">
                   <ofd:TextCode X="20" Y="70">0 1 2\000c正文内容</ofd:TextCode>
                 </ofd:TextObject>
                 <ofd:TextObject ID="3" Boundary="20 2 60 10" CTM="1 0 0 1 0 0"
                                 Font="1" Size="5">
                   <ofd:TextCode X="20" Y="12">0 1 2 3 4 5 6 7 8 9\000c2026-01-01</ofd:TextCode>
                 </ofd:TextObject>
               </ofd:Layer>
             </ofd:Content>
           </ofd:Page>"#
    );
    zip_of(&[
        ("OFD.xml", ofd_xml.as_bytes()),
        ("Doc_0/Document.xml", document_xml.as_bytes()),
        ("Doc_0/Pages/Page_0.xml", page_xml.as_bytes()),
    ])
}

#[test]
fn detects_ofd_from_zip_with_ofd_xml_entry() {
    let bytes = minimal_ofd();
    assert_eq!(Format::from_bytes(&bytes), Some(Format::Ofd));
    assert_eq!(Format::from_extension("ofd"), Some(Format::Ofd));
    assert_eq!(Format::from_extension("OFD"), Some(Format::Ofd));
}

#[test]
fn converts_minimal_ofd_to_markdown() {
    let md = to_markdown_bytes(&minimal_ofd(), Some(Format::Ofd)).expect("conversion");
    assert!(md.contains("标题"), "markdown: {md}");
    assert!(md.contains("正文内容"), "markdown: {md}");
    // The date in the top edge band is furniture and is stripped by default.
    assert!(!md.contains("2026-01-01"), "edge date kept: {md}");
    // Reading order: the first line (smaller y) comes first.
    let head = md.find("标题").expect("标题 present");
    let tail = md.find("正文内容").expect("正文内容 present");
    assert!(head < tail, "reading order violated: {md}");
}

#[test]
fn keep_furniture_option_reaches_the_ofd_frontend() {
    use anydoc::ocr::OcrOptions;
    use anydoc::ocr::engine::FakeOcr;

    let bytes = minimal_ofd();
    let engine = FakeOcr::new(Vec::new());
    let keep = OcrOptions { strip_furniture: false, ..OcrOptions::default() };
    let markdown = anydoc::ocr::ofd::to_markdown_with(&engine, &bytes, &keep).expect("conversion");
    assert!(markdown.contains("2026-01-01"), "--keep-furniture lost the edge line: {markdown}");
    assert!(markdown.contains("标题"), "text page lost: {markdown}");
}

const DOT_PNG: &[u8] = include_bytes!("fixture-src/dot.png");

/// A text-type OFD shaped like a real government announcement: every glyph is
/// its own `TextObject` (as the 883 公告 producer emits), three full-width
/// lines form one paragraph, and a second paragraph follows after a blank
/// line. Synthetic and generated in-code, so no binary fixture is committed.
fn glyph_per_object_ofd() -> Vec<u8> {
    let ofd_xml = format!(
        r#"<ofd:OFD xmlns:ofd="{OFD_NS}" DocType="OFD" Version="1.0">
           <ofd:DocBody>
             <ofd:DocInfo><ofd:DocID>doc-glyphs</ofd:DocID></ofd:DocInfo>
             <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
           </ofd:DocBody>
         </ofd:OFD>"#
    );
    let document_xml = format!(
        r#"<ofd:Document xmlns:ofd="{OFD_NS}" Version="1.0">
             <ofd:CommonData>
               <ofd:MaxUnitID>999</ofd:MaxUnitID>
               <ofd:PageArea><ofd:PhysicalBox>0 0 210 297</ofd:PhysicalBox></ofd:PageArea>
             </ofd:CommonData>
             <ofd:Pages>
               <ofd:Page ID="1" BaseLoc="Pages/Page_0.xml"/>
             </ofd:Pages>
           </ofd:Document>"#
    );
    let lines = [
        (25.0, 50.0, "这是第一段的第一行正文内容需要写满整行才能触发段落合并逻辑"),
        (20.0, 58.0, "这是第一段的第二行正文内容同样写满整行继续说明有关事项如下"),
        (20.0, 66.0, "段落到此结束。"),
        (25.0, 86.0, "这是第二段的文字。"),
    ];
    let mut objects = String::new();
    let mut id = 0;
    for (x0, y, text) in lines {
        for (i, ch) in text.chars().enumerate() {
            id += 1;
            objects.push_str(&format!(
                r#"<ofd:TextObject ID="{id}" Boundary="{x} {y} 5 5" CTM="1 0 0 1 0 0"
                                   Font="1" Size="5">
                     <ofd:TextCode X="0" Y="0">0\000c{ch}</ofd:TextCode>
                   </ofd:TextObject>"#,
                x = x0 + i as f64 * 5.0
            ));
        }
    }
    let page_xml = format!(
        r#"<ofd:Page xmlns:ofd="{OFD_NS}">
             <ofd:Content><ofd:Layer ID="1">{objects}</ofd:Layer></ofd:Content>
           </ofd:Page>"#
    );
    zip_of(&[
        ("OFD.xml", ofd_xml.as_bytes()),
        ("Doc_0/Document.xml", document_xml.as_bytes()),
        ("Doc_0/Pages/Page_0.xml", page_xml.as_bytes()),
    ])
}

#[test]
fn glyph_runs_merge_into_paragraphs() {
    let md = to_markdown_bytes(&glyph_per_object_ofd(), Some(Format::Ofd)).expect("conversion");
    // No spaces were authored: glyph-sized runs must fuse without inventing
    // word spaces, and the three wrapped lines must form one paragraph.
    let paragraph = "这是第一段的第一行正文内容需要写满整行才能触发段落合并逻辑\
                     这是第一段的第二行正文内容同样写满整行继续说明有关事项如下\
                     段落到此结束。";
    assert!(md.contains(paragraph), "paragraph not rejoined: {md}");
    assert!(
        md.contains("段落到此结束。\n\n这是第二段的文字。"),
        "paragraphs must be separated by one blank line: {md}"
    );
    assert!(!md.contains("说明有关事项如下\n"), "wrapped line became its own paragraph: {md}");
}

/// A two-page OFD: page 0 is text, page 1 is one image resolved through that
/// page's own resource file (`<PageRes>` -> `Res` -> `MultiMedias`).
fn text_and_image_ofd() -> Vec<u8> {
    let ofd_xml = format!(
        r#"<ofd:OFD xmlns:ofd="{OFD_NS}" DocType="OFD" Version="1.0">
           <ofd:DocBody>
             <ofd:DocInfo><ofd:DocID>doc-1</ofd:DocID></ofd:DocInfo>
             <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
           </ofd:DocBody>
         </ofd:OFD>"#
    );
    let document_xml = format!(
        r#"<ofd:Document xmlns:ofd="{OFD_NS}" Version="1.0">
             <ofd:CommonData>
               <ofd:MaxUnitID>3</ofd:MaxUnitID>
               <ofd:PageArea><ofd:PhysicalBox>0 0 210 297</ofd:PhysicalBox></ofd:PageArea>
             </ofd:CommonData>
             <ofd:Pages>
               <ofd:Page ID="1" BaseLoc="Pages/Page_0.xml"/>
               <ofd:Page ID="2" BaseLoc="Pages/Page_1.xml"/>
             </ofd:Pages>
           </ofd:Document>"#
    );
    let text_page_xml = format!(
        r#"<ofd:Page xmlns:ofd="{OFD_NS}">
             <ofd:Content>
               <ofd:Layer ID="1">
                 <ofd:TextObject ID="1" Boundary="20 40 40 10" CTM="1 0 0 1 0 0"
                                 Font="1" Size="5">
                   <ofd:TextCode X="20" Y="50">0 1\000c标题</ofd:TextCode>
                 </ofd:TextObject>
               </ofd:Layer>
             </ofd:Content>
           </ofd:Page>"#
    );
    let image_page_xml = format!(
        r#"<ofd:Page xmlns:ofd="{OFD_NS}">
             <ofd:PageRes>Res_0/Res.xml</ofd:PageRes>
             <ofd:Content>
               <ofd:Layer ID="2">
                 <ofd:ImageObject ID="2" Boundary="20 40 100 100" CTM="1 0 0 1 0 0"
                                  ResourceID="2"/>
               </ofd:Layer>
             </ofd:Content>
           </ofd:Page>"#
    );
    // BaseLoc is relative to the Res file; MediaFile resolves below it.
    let res_xml = format!(
        r#"<ofd:Res xmlns:ofd="{OFD_NS}" BaseLoc="./">
             <ofd:MultiMedias>
               <ofd:MultiMedia ID="2" Type="Image" Format="png">
                 <ofd:MediaFile>dot.png</ofd:MediaFile>
               </ofd:MultiMedia>
             </ofd:MultiMedias>
           </ofd:Res>"#
    );
    zip_of(&[
        ("OFD.xml", ofd_xml.as_bytes()),
        ("Doc_0/Document.xml", document_xml.as_bytes()),
        ("Doc_0/Pages/Page_0.xml", text_page_xml.as_bytes()),
        ("Doc_0/Pages/Page_1.xml", image_page_xml.as_bytes()),
        ("Doc_0/Pages/Res_0/Res.xml", res_xml.as_bytes()),
        ("Doc_0/Pages/Res_0/dot.png", DOT_PNG),
    ])
}

#[test]
fn parse_pages_returns_one_entry_per_page() {
    let pages = anydoc::formats::ofd::parse_pages(&text_and_image_ofd()).expect("parse_pages");
    assert_eq!(pages.len(), 2, "one PageAssets per page");
    assert_eq!(pages.iter().map(|p| p.index).collect::<Vec<_>>(), vec![0, 1]);
}

#[test]
fn parse_pages_image_page_has_asset() {
    let pages = anydoc::formats::ofd::parse_pages(&text_and_image_ofd()).expect("parse_pages");
    let (text, image) = (&pages[0], &pages[1]);
    assert_eq!(image.assets.len(), 1);
    assert!(!image.assets[0].bytes.is_empty(), "image bytes must be retained");
    assert_eq!(image.assets[0].media_type, "image/png");
    assert!(text.assets.is_empty(), "text page must not carry assets");
    assert!(!text.lines.is_empty(), "text page must produce lines");
    assert_eq!(image.images.len(), 1, "image page must carry one placement");
    assert_eq!(image.images[0].asset, 0);
    let quad = image.images[0].quad;
    assert!((quad[0][0] - 20.0).abs() < 1e-9 && (quad[0][1] - 40.0).abs() < 1e-9);
    assert!((quad[2][0] - 120.0).abs() < 1e-9 && (quad[2][1] - 140.0).abs() < 1e-9);
    assert_eq!((image.width_mm, image.height_mm), (210.0, 297.0));
}

#[test]
fn unknown_bytes_with_ofd_extension_still_resolve() {
    // Signature-less detection path: extension fallback works.
    let bytes = b"not really ofd";
    assert_eq!(Format::from_extension("ofd"), Some(Format::Ofd));
    let _ = to_markdown_bytes(bytes, None);
}

#[test]
fn ocr_fills_image_pages_with_local_engine() {
    use anydoc::ocr::engine::FakeOcr;
    use anydoc::ocr::{OcrLine, OcrOptions};

    let bytes = text_and_image_ofd();
    let engine = FakeOcr::new(vec![OcrLine {
        text: "FAKE OCR LINE".to_string(),
        confidence: 0.99,
        quad: [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]],
        size: None,
        source: anydoc::layout::TextSource::Ocr,
        fill_color: None,
        alpha: None,
    }]);
    let markdown = anydoc::ocr::ofd::to_markdown_with(&engine, &bytes, &OcrOptions::default())
        .expect("ocr conversion");

    // The text page keeps the document model's Markdown …
    assert!(markdown.contains("标题"), "text page lost: {markdown}");
    // … and the image page is filled by the engine.
    assert!(markdown.contains("FAKE OCR LINE"), "image page not OCR'd: {markdown}");
}
