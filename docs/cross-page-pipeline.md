# Cross-page det/rec pipeline

Scanned-PDF OCR used to run one page at a time: detect all text boxes on page N,
recognize them, then move to page N+1. The cross-page pipeline keeps detection on
the calling thread but hands page N's rows to the independent recognition engines
as soon as that page is detected, so page N's recognition overlaps page N+1's
render and detection. Recognition results are still assembled per page in page
order, so Markdown is byte-identical to the page-at-a-time path.

The pipeline is **on by default for documents with at least five scanned
pages** (`ANYDOC_CROSS_PAGE=auto`). Short documents, engines without cross-page
support, a window over the memory budget, or a streaming error keep the
page-at-a-time path, so small jobs behave exactly as before. Set
`ANYDOC_CROSS_PAGE=off` to force the serial path or `on` to opt in explicitly.

## Switches

| Variable | Values | Default | Meaning |
|---|---|---|---|
| `ANYDOC_CROSS_PAGE` | `auto`, `off`, `on` (also `1`/`0`, `true`/`false`, `yes`/`no`; empty = `off`) | `auto` | Master switch. `auto` engages at `MIN_PAGES` and keeps every fallback below; `on` engages under the same conditions; `off` forces page-at-a-time. `ANYDOC_CROSS_PAGE_PIPELINE` is accepted as an alias. |
| `ANYDOC_CROSS_PAGE_WINDOW` | `2`–`4` | `3` | Pages that may be detected-but-not-fully-recognized at once. This is also the bound on live page pixel buffers. |
| `ANYDOC_CROSS_PAGE_MIN_PAGES` | integer ≥ 2 | `5` | Documents with fewer OCR pages stay page-at-a-time; there is not enough work to hide the pipeline start-up. |
| `ANYDOC_CROSS_PAGE_BUDGET_MB` | MiB | `192` | Ceiling for the estimated in-flight RGB buffers (largest page at the configured DPI × window). Over budget falls back to page-at-a-time. |

`ANYDOC_THREADS` / `--threads` and `ANYDOC_MNN_ENGINES` / `--mnn-engines` keep
their existing meaning; the pipeline does not change them.

Recommended split on the 4-core Kylin devices: `--threads 1 --mnn-engines 3`
(one detection thread, three single-thread recognition engines, detection max side
fixed at 736). Item 126 measured that split; the default all-core split
(`--threads 4 --mnn-engines 4` on a 4-core host) also gained in a smaller
side comparison, but only the det1+rec3 split has the full 5-repeat matrix.

## Fallbacks

The front-end calls the streaming engine only when all of these hold, and
otherwise runs the previous serial path:

- the mode is not `off`;
- the backend reports cross-page support (MNN with at least two recognition
  engines; the pure-Rust qppocr backend does not support it);
- the document has at least `MIN_PAGES` scanned pages;
- the estimated window buffers fit `BUDGET_MB`.

At runtime, a streaming error, a page-count mismatch, or a short read discards
the partial result and re-runs the scanned pages serially. A fallback therefore
never mixes outputs from two runs.

## Scope

- Applies to the PDF front-end (CLI and any library path that converts a PDF).
- Does not change `--serve` request/response fields or per-image OCR; a
  single-image request has no pages to overlap.
- Does not change the engine version, CLI contract, or default output.

## Evidence

Item 126 acceptance (2026-12-18, Kylin V4/V10 containers, 4 cores, det1+rec3):
13-page and 21-page scanned corpora, pipeline on versus off, same engine build,
Markdown MD5 compared page by page. Wall time improved 12.7–16.8% against the
all-core serial baseline and 28–35% against the same split without the
pipeline; peak RSS rose 2–7 MB against the same split (21 pages: 195 MB on
V10, versus 214 MB for the all-core serial baseline) and stayed flat across
windows 2–4. 1/2-page documents and a 5-page document with `MIN_PAGES` raised
above its page count confirm the serial fallback; table, vertical and rotated
pages confirm no layout regression. Every corpus produced one MD5
across all configurations, repeats, and both glibc versions.

## Paragraph merge across page and column breaks

The prose path (`layout::flow`) already assembles blocks from recognized lines.
A paragraph that runs past the bottom of a page, or past a column gutter, is
merged back into one block before Markdown assembly. This is **on by default**
(item 291): the gap it fixes is a paragraph split by the page edge.

### Positive rule

Merge the previous flow's last line with the next flow's first line only when
all of these hold:

- the previous line does not end in terminal punctuation (`.` `?` `!` or the
  CJK `。！？…`; `;`/`:` and their full-width forms also end a block);
- punctuation is a continuation signal rather than a terminator: the previous
  or current line ends in `,` `，` `、` or a hyphen (`-` `‐` `–` `—` `\u{AD}`);
- the current line starts at the body margin of its page/column (modal
  line-start x), not at a first-line indent; for a same-page column break an
  inset may continue at the previous line's x even when that differs from the
  column body;
- font size matches within 0.7 pt;
- neither line looks like furniture (see below);
- for Latin text, one of: open punctuation, a lowercase first word, a trailing
  hyphen, or both lines are full-measure. A short standalone Latin line is not
  merged just because it lacks a period.
- for CJK text, a short previous line (a label) is merged only when either side
  has open punctuation. This is what joins `澎思科技` + `是一家…，` while
  leaving `核心优势` + `全自研…` as separate display labels.

When the previous line ends in a real hyphen and both fragments are alphabetic,
the existing de-hyphenation cascade still decides whether the hyphen survives;
the merged paragraph preserves one ASCII space between English words and no
space between CJK characters.

### Negative rule (any signal blocks the merge)

- heading/subheading (`is_heading_like`, display-size headings, English
  `Chapter/Section/Part/Article/Appendix/Annex` starts);
- list item (`a)` `1.` `1)` `1、` `（1）` `①`, or `-`/`*`/`•` bullets);
- clause/article starts (`第十二条`, `第三条 …`) and note lines (`注：`);
- figure/table/formula captions (`图 1`, `表2-1`, `Figure 3`, `Table 4`,
  `公式(2)`);
- a detected table row (`table_row_lines`);
- a page folio (`第 5 页`, `共 12 页`, `Page 5`, `p. 5`, `- 5 -`) or a bare
  numeric/currency line (`1`, `¥156.00`, `2025.10.24`);
- digit-masked text repeated on three or more pages (two for documents of at
  most three pages) and at most 40 characters wide: running heads, footers,
  watermarks that the band pass left inline. Long repeated body paragraphs are
  deliberately not treated as furniture;
- first-line indent at the start of the new page/column;
- a previous line that already ends in terminal punctuation;
- a centered line (titles and centered captions).

### Switch

Merging is enabled by default. Disable it per run with:

```sh
anydoc --no-merge-cross-page input.pdf
# or
ANYDOC_MERGE_CROSS_PAGE=off anydoc input.pdf
# equivalent explicit form
ANYDOC_NO_MERGE_CROSS_PAGE=1 anydoc input.pdf
```

`--serve` accepts `"no_merge_cross_page": true`; `assemble_with_merge` and
`LayoutOptions { merge_cross_page }` expose the same switch to library users.
The PDF path's second per-page stitching pass (`stitch_page_breaks`) uses the
same switch and a text-only subset of the negative rules (headings, clauses,
list items, captions, folios, bare fields, repeated masked lines), so disabling
the feature also disables that pass.

### Limits

- The form frontend (pages with a column gutter, `assemble_form`) keeps its
  own per-page column layout; the prose merge rules do not apply there.
- A running head that the band-based furniture pass misses and that is longer
  than 40 characters can still sit between two halves of a paragraph. The
  repeated-text guard prevents it from being merged into body text, but the
  paragraph stays split. Prefer fixing the furniture band rather than loosening
  this rule.
- “Unfinished” is punctuation + geometry, not language understanding. A short
  label that genuinely wraps without a comma cannot be distinguished with full
  confidence from a heading; the rule stays conservative and reports such
  cases in the evidence report rather than guessing.
