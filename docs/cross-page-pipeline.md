# Cross-page det/rec pipeline

Scanned-PDF OCR used to run one page at a time: detect all text boxes on page N,
recognize them, then move to page N+1. The cross-page pipeline keeps detection on
the calling thread but hands page N's rows to the independent recognition engines
as soon as that page is detected, so page N's recognition overlaps page N+1's
render and detection. Recognition results are still assembled per page in page
order, so Markdown is byte-identical to the page-at-a-time path.

The pipeline is **on by default for the MNN backend with at least five scanned
pages** (`ANYDOC_CROSS_PAGE=auto`). It requires `--engine mnn` or
`--engine auto`; the default qppocr backend does not support cross-page and
stays page-at-a-time. Short MNN documents, a window over the memory budget, or
a streaming error also keep the page-at-a-time path. Set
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
- Does not change the engine version or CLI contract; with the 0.2.17 default
  qppocr engine it is inactive unless MNN is selected explicitly.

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
