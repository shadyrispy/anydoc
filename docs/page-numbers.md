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

## Criteria

Deletion needs **position + format**. Cross-page sequence is only an optional
diagnostic; it is not required (owner decision 2026-12-28).

| Criterion | What qualifies | What is rejected |
|---|---|---|
| Position | Baseline in the bottom 12 % or top 7 % of the page (the older 4–6 % edge rule is a subset) | Body text, table rows, anything in the middle text block |
| Format | The whole line is a number plus decorations: bare arabic/Chinese digits, dash/parenthesis/leader variants, `12 / 30`, `Page 12`, `Page 12 of 30`, `第12页`, `第十二页`, `第十二页 共三十页`, `一百零五`, roman (`iv`, `Ⅳ`), full-width digits | Lines containing body words, units, currency, decimals (`1,000.00`, `3.2`), `2024年`, `二〇二四年`, `第三条`, or `第1页第22行…` |

A line in the band that is only a page-number-shaped label is removed even as
a single page (`12`, `十二`) or with a broken order (`7, 2, 9`). Body numbers
are protected by position: they sit outside the header/footer bands.

URL/date-only lines in the edge band are ambiguous (a printer footer, or a
short link/date that is real content). They are kept unless the line also
carries an explicit page token (`第N页`, `共M页`, `N/M`) or the same
digit-masked line repeats across pages, which is the sequence evidence used
for running footers. Bare numbers (`12`, `4/12`) keep the old behaviour and
are still removed.

## Chinese numerals

Lowercase Chinese numerals are parsed for `一`–`九十九`, `百`, and `零`
(`十二`, `二十三`, `一百零五`), with optional `第`/`页`/`頁`/`共` and
decorations. `第十二页 共三十页` is accepted. Uppercase/financial forms
(`壹拾贰`) and year glyphs (`〇`, as in `二〇二四年`) are not page-number
labels and remain body text.

## Limits

- Uppercase/financial Chinese numerals (`壹拾贰`) and `〇`/`廿` forms are not
  parsed; only lowercase `一`–`九十九`, `百`, `零` are supported.
- A page number merged into a table row or body line (same recognized line)
  is not split out, because that would damage the row.
- **Accepted risk:** a bare year or amount in the header/footer band
  (`2024`, `十二`) is indistinguishable from a folio and is removed. Body
  numbers inside the text block are kept.
- Page numbers deeper than 12 % from the edge (with no edge/soft-band
  qualification) are treated as body text.
