//! A page that opens with an unnumbered plain title keeps it as its own block.
//!
//! Regression fixture from item 323 (independent verifier B1): page 1 ends
//! mid-sentence on `……包括以下方面`, page 2 opens with the short title
//! `质量管理体系要求` and continues with a long body line. The text-only stitch
//! pass used to glue the title back onto page 1, and the layout pass used to
//! glue the body line onto the title, so neither layer could see it.

use std::path::{Path, PathBuf};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("pdf")
        .join("page-start-plain-title.pdf")
}

#[test]
fn page_start_plain_title_is_its_own_paragraph() {
    let markdown = anydoc::to_markdown(fixture()).expect("convert the fixture");
    assert!(
        !markdown.contains("包括以下方面质量管理体系要求"),
        "the page-1 tail swallowed the page-2 title:\n{markdown}"
    );
    assert!(
        markdown.contains("包括以下方面\n\n质量管理体系要求\n\n"),
        "the title is not its own paragraph:\n{markdown}"
    );
    assert!(
        markdown.contains("\n\n质量管理体系要求\n\n本标准为承担军队装备"),
        "the title absorbed the body line under it:\n{markdown}"
    );
}
