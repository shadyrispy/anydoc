#!/usr/bin/env python3
"""Strict GT comparison for the postprocess batch.

Differences from the lenient checker in run_batch.py:
  * Markdown decoration (#, *, _, >, list markers) is stripped, but body
    punctuation is kept: `、`, `。`, `—` must match exactly.
  * Whitespace and newlines are normalized away, nothing else.
  * GFM tables are compared cell by cell, row by row.
  * The first differing character (or cell) is reported with context.

The GT markdown's preamble (before `## 第 1 页`) is documentation, not page
content, so page comparison starts at the first page heading.
"""

from __future__ import annotations

import json
import re
import unicodedata
from dataclasses import dataclass, field

PAGE_HEADING = re.compile(r"^#{1,6}\s*第\s*(\d+)\s*页\s*$")
TABLE_SEPARATOR = re.compile(r"^\s*\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)+\|?\s*$")


def normalize_body(text: str) -> str:
    """Strip decoration and whitespace; keep every content character."""
    text = text.replace("\u200b", "").replace("\ufeff", "")
    # Emphasis and heading decoration only; `—` and Chinese punctuation stay.
    text = re.sub(r"^\s{0,3}#{1,6}\s*", "", text, flags=re.M)
    text = text.replace("**", "").replace("__", "").replace("*", "")
    text = re.sub(r"^\s{0,3}>\s?", "", text, flags=re.M)
    # Bullets are decoration; ordered markers ("1.") are body content in this
    # corpus and are kept on both sides.
    text = re.sub(r"^\s{0,3}[-+]\s+", "", text, flags=re.M)
    text = re.sub(r"^\s*\|", "", text, flags=re.M)
    text = re.sub(r"\|\s*$", "", text, flags=re.M)
    return "".join(ch for ch in text if not ch.isspace() and not unicodedata.category(ch).startswith("Z"))


def split_cells(line: str) -> list[str]:
    line = line.strip()
    if line.startswith("|"):
        line = line[1:]
    if line.endswith("|"):
        line = line[:-1]
    return [normalize_body(cell) for cell in line.split("|")]


@dataclass
class Parsed:
    body: str = ""
    tables: list[list[list[str]]] = field(default_factory=list)


def parse_markdown(text: str, page: int | None = None) -> Parsed:
    """Split one page's markdown into body text and GFM tables."""
    lines = text.splitlines()
    if page is not None:
        start = None
        for index, line in enumerate(lines):
            match = PAGE_HEADING.match(line.strip())
            if match and int(match.group(1)) == page:
                start = index + 1
                break
        if start is None:
            return Parsed()
        end = len(lines)
        for index in range(start, len(lines)):
            if PAGE_HEADING.match(lines[index].strip()):
                end = index
                break
        lines = lines[start:end]

    parsed = Parsed()
    body: list[str] = []
    index = 0
    while index < len(lines):
        line = lines[index]
        if PAGE_HEADING.match(line.strip()):
            index += 1
            continue
        if line.lstrip().startswith("|") and index + 1 < len(lines) and TABLE_SEPARATOR.match(lines[index + 1]):
            rows = [split_cells(line)]
            index += 2
            while index < len(lines) and lines[index].lstrip().startswith("|"):
                rows.append(split_cells(lines[index]))
                index += 1
            parsed.tables.append(rows)
            continue
        body.append(line)
        index += 1
    parsed.body = normalize_body("\n".join(body))
    return parsed


def first_diff(expected: str, actual: str) -> dict | None:
    limit = min(len(expected), len(actual))
    for index in range(limit):
        if expected[index] != actual[index]:
            return {
                "index": index,
                "expected": expected[index],
                "actual": actual[index],
                "expected_context": context(expected, index),
                "actual_context": context(actual, index),
            }
    if len(expected) != len(actual):
        index = limit
        return {
            "index": index,
            "expected": expected[index] if index < len(expected) else "<EOF>",
            "actual": actual[index] if index < len(actual) else "<EOF>",
            "expected_context": context(expected, index),
            "actual_context": context(actual, index),
        }
    return None


def context(text: str, index: int, radius: int = 18) -> str:
    start = max(0, index - radius)
    end = min(len(text), index + radius + 1)
    return text[start:index] + "⟦" + (text[index] if index < len(text) else "∅") + "⟧" + text[index + 1 : end]


def diff_tables(expected: list[list[list[str]]], actual: list[list[list[str]]]) -> dict | None:
    if len(expected) != len(actual):
        return {"kind": "table_count", "expected": len(expected), "actual": len(actual)}
    for table_index, (want, got) in enumerate(zip(expected, actual)):
        if len(want) != len(got):
            return {
                "kind": "row_count",
                "table": table_index,
                "expected": len(want),
                "actual": len(got),
            }
        for row_index, (want_row, got_row) in enumerate(zip(want, got)):
            if len(want_row) != len(got_row):
                return {
                    "kind": "cell_count",
                    "table": table_index,
                    "row": row_index,
                    "expected": want_row,
                    "actual": got_row,
                }
            for col_index, (want_cell, got_cell) in enumerate(zip(want_row, got_row)):
                if want_cell != got_cell:
                    return {
                        "kind": "cell",
                        "table": table_index,
                        "row": row_index,
                        "column": col_index,
                        "expected": want_cell,
                        "actual": got_cell,
                    }
    return None


def compare_page(gt_page: str, output: str) -> dict:
    want = parse_markdown(gt_page)
    got = parse_markdown(output)
    body = first_diff(want.body, got.body)
    tables = diff_tables(want.tables, got.tables)
    return {
        "pass": body is None and tables is None,
        "body": body,
        "tables": tables,
        "gt_chars": len(want.body),
        "out_chars": len(got.body),
        "gt_tables": len(want.tables),
        "out_tables": len(got.tables),
    }


def compare_document(gt_text: str, output: str) -> dict:
    # The GT file carries one `## 第 N 页` section per page; the output has no
    # page headings, so the whole document is compared at once. Callers that
    # have per-page outputs use compare_page instead.
    want = parse_markdown(gt_text)
    got = parse_markdown(output)
    body = first_diff(want.body, got.body)
    tables = diff_tables(want.tables, got.tables)
    return {"pass": body is None and tables is None, "body": body, "tables": tables}


def load_gt_pages(gt_md: str) -> dict[int, str]:
    lines = gt_md.splitlines()
    pages: dict[int, list[str]] = {}
    current = None
    for line in lines:
        match = PAGE_HEADING.match(line.strip())
        if match:
            current = int(match.group(1))
            pages[current] = []
        elif current is not None:
            pages[current].append(line)
    return {page: "\n".join(body) for page, body in pages.items()}


def strip_watermark_frontmatter(gt_text: str) -> str:
    """Drop everything before `## 第 1 页` (documentation, not page content)."""
    lines = gt_text.splitlines()
    for index, line in enumerate(lines):
        if PAGE_HEADING.match(line.strip()):
            return "\n".join(lines[index:])
    return gt_text


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser()
    parser.add_argument("gt")
    parser.add_argument("output")
    parser.add_argument("--page", type=int)
    args = parser.parse_args()
    gt = open(args.gt, encoding="utf-8").read()
    out = open(args.output, encoding="utf-8").read()
    if args.page is None:
        result = compare_document(strip_watermark_frontmatter(gt), out)
    else:
        pages = load_gt_pages(gt)
        result = compare_page(pages[args.page], out)
    print(json.dumps(result, ensure_ascii=False, indent=2))
