//! A PDF parser panic must surface as an ordinary conversion error, not
//! unwind out of the library (upstream firecrawl/anydoc#189 aborts the host
//! process on a malformed inline image; the boundary fix is ported from
//! upstream PR #218).

use anydoc::{ConvertError, Format, to_markdown_bytes};

mod common;

use common::inline_image_pdf;

#[test]
fn inline_image_parser_failure_returns_a_conversion_error() {
    let result = to_markdown_bytes(&inline_image_pdf(b"/G true"), Format::Pdf);
    assert!(
        matches!(result, Err(ConvertError::Malformed { .. })),
        "parser panic must become Malformed, got {result:?}"
    );
    // 确认边界没有误伤正常转换
    assert!(to_markdown_bytes(b"first,second\n1,2\n", Format::Csv).is_ok());
}
