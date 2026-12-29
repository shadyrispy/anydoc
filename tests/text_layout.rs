//! Line layout: columns, row bands, cell separators, blank lines.

use anydoc::ocr::OcrLine;
use anydoc::ocr::text_layout::to_markdown;

/// A quad from its bounding box, corners TL/TR/BR/BL.
fn line(text: &str, x0: f32, y0: f32, x1: f32, y1: f32) -> OcrLine {
    OcrLine {
        text: text.to_string(),
        confidence: 0.99,
        quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
        size: None,
        source: anydoc::layout::TextSource::Ocr,
        fill_color: None,
        alpha: None,
    }
}

#[test]
fn two_columns_are_separated_by_one_blank_line() {
    // Left column: 3 lines at x 50..400. Right column: 5 lines at x 550..,
    // two of which share a row band but stand far apart.
    let lines = vec![
        line("left-one", 50.0, 100.0, 400.0, 130.0),
        line("left-two", 50.0, 200.0, 400.0, 230.0),
        line("left-three", 50.0, 300.0, 400.0, 330.0),
        line("cell-a", 550.0, 100.0, 600.0, 130.0),
        line("cell-b", 800.0, 100.0, 850.0, 130.0),
        line("right-two", 550.0, 200.0, 850.0, 230.0),
        line("right-three", 550.0, 300.0, 850.0, 330.0),
        line("right-four", 550.0, 400.0, 850.0, 430.0),
    ];

    let markdown = to_markdown(&lines, 1000.0, 1000.0);

    assert_eq!(
        markdown,
        "left-one\nleft-two\nleft-three\n\n\
         cell-a\tcell-b\nright-two\nright-three\nright-four\n"
    );
    // 3 left bands + 4 right bands, one output line each.
    assert_eq!(markdown.lines().filter(|line| !line.is_empty()).count(), 7);
    // Exactly one blank line, between the columns.
    assert_eq!(markdown.matches("\n\n").count(), 1);
    assert!(!markdown.contains("\n\n\n"));
    // The two far-apart cells stay on one row, joined by a tab.
    assert!(markdown.lines().any(|line| line == "cell-a\tcell-b"));
}

#[test]
fn single_column_has_no_blank_line() {
    let lines = vec![
        line("alpha", 50.0, 100.0, 400.0, 130.0),
        line("   ", 50.0, 150.0, 400.0, 170.0),
        line("beta", 50.0, 200.0, 400.0, 230.0),
        line("gamma", 50.0, 300.0, 400.0, 330.0),
    ];

    let markdown = to_markdown(&lines, 1000.0, 1000.0);

    assert_eq!(markdown, "alpha\nbeta\ngamma\n");
    assert!(!markdown.contains("\n\n"));
    assert_eq!(markdown.lines().count(), 3);
}

#[test]
fn close_cells_on_one_band_join_with_a_space() {
    let lines = vec![
        line("alpha", 50.0, 100.0, 200.0, 130.0),
        line("beta", 220.0, 100.0, 400.0, 130.0),
        line("gamma", 50.0, 300.0, 400.0, 330.0),
    ];

    let markdown = to_markdown(&lines, 1000.0, 1000.0);

    assert_eq!(markdown, "alpha beta\ngamma\n");
}

#[test]
fn empty_input_renders_empty() {
    let lines = vec![line("  ", 0.0, 0.0, 10.0, 10.0)];
    assert_eq!(to_markdown(&lines, 1000.0, 1000.0), "");
    assert_eq!(to_markdown(&[], 1000.0, 1000.0), "");
}

#[test]
fn ocr_wrapped_line_starting_with_circled_joins_previous_row() {
    // §8.2 #3: `；②…` was wrapped to the next OCR row but the sentence has not
    // ended, so the row must join its predecessor rather than start a new one.
    let lines = vec![
        line("本条规定：①申请人应当提交完整材料；", 50.0, 100.0, 560.0, 130.0),
        line("②受理机关应当当场审查并作出决定；", 50.0, 145.0, 560.0, 175.0),
        line("③审查通过的予以登记并向社会公开；", 50.0, 190.0, 560.0, 220.0),
        line("④其他事项依照相关规定办理。", 50.0, 235.0, 560.0, 265.0),
    ];
    let markdown = to_markdown(&lines, 1000.0, 1000.0);
    assert_eq!(markdown.lines().count(), 1, "{markdown}");
    assert!(markdown.contains("；②受理机关"), "{markdown}");
}
