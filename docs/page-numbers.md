# Page-number stripping

Scanned and native PDF/OFD pages often keep the printed folio (`- 12 -`,
`12 / 30`, `第12页 共30页`, …) in the recognized flow. anydoc removes
standalone page-number lines by default (`--strip-page-numbers`); pass
`--no-strip-page-numbers` (or `ANYDOC_STRIP_PAGE_NUMBERS=0`) to keep them.

`--keep-furniture` is independent: it keeps running heads, footers and
watermarks, but page numbers are still removed unless
`--no-strip-page-numbers` is also given. Conversely,
`--no-strip-page-numbers` keeps page-number lines while ordinary running
heads/footers are still stripped.

## Three criteria

A line is removed only when all three agree:

| Criterion | What qualifies | What is rejected |
|---|---|---|
| Position | Baseline/edge in the bottom 10 % or top 10 % of the page; an isolated line in the 10–15 % soft band also qualifies | Body text, table rows, anything near the middle of the page |
| Format | The whole line is a number plus decorations: bare arabic, dash/parenthesis/leader variants, `12 / 30`, `Page 12`, `Page 12 of 30`, `第12页`, `第12页 共30页`, roman (`iv`, `Ⅳ`), full-width digits | Lines containing body words, units, currency, decimals (`1,000.00`, `3.2`), `2024年`, `第三条`, or `第1页第22行…` |
| Sequence | Across pages the value advances with the page index (same offset) or by the same step; a stated total may match the document page count; roman numerals follow the same rule | Repeated years/amounts, non-monotonic values (`7, 2, 9`), values far beyond the page count, a lone bare number with no sequence evidence |

When any criterion is missing the line stays. The older unconditional
4–6 % edge rule still treats an obvious folio there as furniture; the
sequence check applies to the wider bands and to repeated page-number-shaped
lines.

## Limits

- Chinese numerals (`第十二页`) are not parsed; use arabic or roman folios.
- A page number merged into a table row or body line (same recognized line)
  is not split out, because that would damage the row.
- A bare number at the very bottom edge of a single-page document is
  indistinguishable from a page number; the legacy edge rule removes it.
  Isolated body numbers inside the text block are outside the position bands
  and are kept.
- Page numbers at 15–20 % from the edge with no isolation from the body are
  treated as body text.
