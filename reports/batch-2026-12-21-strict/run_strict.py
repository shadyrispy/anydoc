#!/usr/bin/env python3
"""Strict batch: every entry against gt.md, character for character.

Entries per variant:
  text   sample-text.pdf          -> runs/text/<variant>.md
  image  sample-image.pdf         -> runs/image/<variant>.md
  png    pages/page-1.png         -> runs/png/<variant>.md   (GT page 1 only)
  serve  pages/page-N.png raw RGB -> runs/serve/<variant>.json (representative)

Unlike run_batch.py this does not fall back to a punctuation-insensitive pass:
a `、`, `。` or `—` difference fails the entry. Markdown decoration and
whitespace are normalized by strict_compare.parse_markdown; everything else
must match.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import time
from pathlib import Path

from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parent))
import strict_compare as strict  # noqa: E402

WORKSPACE = Path("/Users/esc/orca/workspaces/anydoc/anydoc-postprocess-2026-12-21")
BIN = WORKSPACE / "target/release/anydoc"
FIXTURE = Path("/Users/esc/Documents/kylin/_shared/fixtures/postprocess-batch-2026-12-21")
REPORT_DIR = Path(os.environ.get("STRICT_REPORT_DIR", WORKSPACE / "reports/batch-2026-12-21-strict"))
RUNS = REPORT_DIR / "runs"
PDFIUM = "/Users/esc/Documents/kylin/_shared/ofd-tools/pdfium-venv/lib/python3.13/site-packages/pypdfium2_raw/libpdfium.dylib"
ENV = {**os.environ, "PDFIUM_LIB_PATH": PDFIUM}

SERVE_VARIANTS = ["v01-base", "v04-black", "v10-dense", "v15-songti", "v05-angle15", "v17-near-vertical"]


def run_cli(input_path: Path, out_path: Path, tier: str, dpi: str | None) -> dict:
    started = time.monotonic()
    command = [str(BIN), str(input_path), "-o", str(out_path), "--ocr-tier", tier]
    if dpi:
        command += ["--ocr-dpi", dpi]
    proc = subprocess.run(
        command,
        capture_output=True,
        text=True,
        env=ENV,
        timeout=600,
    )
    elapsed = round(time.monotonic() - started, 3)
    return {
        "elapsed_s": elapsed,
        "code": proc.returncode,
        "stderr_tail": "\n".join(proc.stderr.strip().splitlines()[-3:]),
        "text": out_path.read_text(encoding="utf-8") if out_path.exists() else "",
    }


def run_serve(variant_dir: Path, tier: str, out_path: Path) -> dict:
    frames = sorted((variant_dir / "pages").glob("page-*.png"))
    started = time.monotonic()
    with out_path.open("w", encoding="utf-8") as err:
        proc = subprocess.Popen(
            [str(BIN), "--serve", "--ocr-tier", tier],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=err,
            env=ENV,
        )
        assert proc.stdin and proc.stdout

        def send(request: dict) -> dict:
            proc.stdin.write((json.dumps(request) + "\n").encode())
            proc.stdin.flush()
            line = proc.stdout.readline()
            if not line:
                raise RuntimeError("serve closed stdout")
            return json.loads(line)

        hello = send({"id": "hello", "op": "hello", "protocol": 2})
        pages = {}
        page_ms = {}
        errors = []
        for index, frame in enumerate(frames, 1):
            image = Image.open(frame).convert("RGB")
            width, height = image.size
            proc.stdin.write(
                (
                    json.dumps(
                        {
                            "id": f"p{index}",
                            "op": "ocr_page",
                            "width": width,
                            "height": height,
                            "pixfmt": "rgb8",
                            "want": "md",
                            "timings": True,
                        }
                    )
                    + "\n"
                ).encode()
            )
            proc.stdin.write(image.tobytes())
            proc.stdin.flush()
            line = proc.stdout.readline()
            if not line:
                raise RuntimeError("serve closed stdout mid-page")
            response = json.loads(line)
            if response.get("ok"):
                pages[index] = response.get("text", "")
                page_ms[index] = response.get("elapsed_ms")
            else:
                errors.append(response)
        proc.stdin.close()
        proc.wait(timeout=60)
    return {
        "elapsed_s": round(time.monotonic() - started, 3),
        "engine": hello.get("ocr_engine"),
        "pages": pages,
        "page_ms": page_ms,
        "errors": errors,
    }


def entry_result(comparison: dict, elapsed: float, code: int = 0, extra: dict | None = None) -> dict:
    result = {
        "pass": bool(comparison.get("pass")),
        "elapsed_s": round(elapsed, 3),
        "code": code,
        "first_diff": comparison.get("body"),
        "table_diff": comparison.get("tables"),
        "gt_chars": comparison.get("gt_chars"),
        "out_chars": comparison.get("out_chars"),
    }
    if extra:
        result.update(extra)
    return result


def compare_serve(gt_pages: dict[int, str], served: dict) -> dict:
    per_page = {}
    for page in sorted(gt_pages):
        if page not in served["pages"]:
            per_page[page] = {"pass": False, "missing": True}
            continue
        comparison = strict.compare_page(gt_pages[page], served["pages"][page])
        per_page[page] = {
            "pass": comparison["pass"],
            "first_diff": comparison["body"],
            "table_diff": comparison["tables"],
            "elapsed_ms": served["page_ms"].get(page),
        }
    return {
        "pass": all(page["pass"] for page in per_page.values()),
        "pages": per_page,
        "elapsed_s": served["elapsed_s"],
        "engine": served["engine"],
        "errors": served["errors"],
    }


def run_tier(tier: str, variants: list[str], serve_variants: list[str], full: bool, dpi: str | None = None) -> dict:
    gt_md = (FIXTURE / "gt.md").read_text(encoding="utf-8")
    gt_document = strict.strip_watermark_frontmatter(gt_md)
    gt_pages = strict.load_gt_pages(gt_md)
    label = f"{tier}-dpi{dpi}" if dpi else tier
    tier_dir = RUNS / label
    for entry in ("text", "image", "png", "serve"):
        (tier_dir / entry).mkdir(parents=True, exist_ok=True)

    matrix = {"tier": tier, "dpi": dpi or "default", "variants": {}, "serve": {}}
    for position, name in enumerate(variants, 1):
        variant_dir = FIXTURE / name
        result = {}
        out = tier_dir / "text" / f"{name}.md"
        run = run_cli(variant_dir / "sample-text.pdf", out, tier, dpi)
        result["text"] = entry_result(
            strict.compare_document(gt_document, run["text"]), run["elapsed_s"], run["code"]
        )

        if full:
            out = tier_dir / "image" / f"{name}.md"
            run = run_cli(variant_dir / "sample-image.pdf", out, tier, dpi)
            result["image"] = entry_result(
                strict.compare_document(gt_document, run["text"]), run["elapsed_s"], run["code"]
            )

            out = tier_dir / "png" / f"{name}.md"
            run = run_cli(variant_dir / "pages" / "page-1.png", out, tier, dpi)
            result["png"] = entry_result(
                strict.compare_page(gt_pages[1], run["text"]), run["elapsed_s"], run["code"]
            )

        matrix["variants"][name] = result
        summary = " ".join(
            f"{entry}:{'PASS' if result[entry]['pass'] else 'FAIL'}"
            for entry in ("text", "image", "png")
            if entry in result
        )
        print(f"[{label}] {position}/{len(variants)} {name} {summary}", flush=True)

    for name in serve_variants:
        out = tier_dir / "serve" / f"{name}.json"
        served = run_serve(FIXTURE / name, tier, tier_dir / "serve" / f"{name}.err")
        (tier_dir / "serve" / f"{name}.json").write_text(
            json.dumps(served, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
        )
        matrix["serve"][name] = compare_serve(gt_pages, served)
        print(f"[{label}] serve {name} {'PASS' if matrix['serve'][name]['pass'] else 'FAIL'}", flush=True)

    totals = {"entries": 0, "passed": 0}
    per_entry = {"text": [0, 0], "image": [0, 0], "png": [0, 0]}
    for result in matrix["variants"].values():
        for entry, value in result.items():
            totals["entries"] += 1
            totals["passed"] += int(value["pass"])
            per_entry[entry][0] += int(value["pass"])
            per_entry[entry][1] += 1
    matrix["totals"] = {
        "entries": totals["entries"],
        "passed": totals["passed"],
        "per_entry": {key: {"passed": value[0], "total": value[1]} for key, value in per_entry.items()},
        "serve_passed": sum(int(value["pass"]) for value in matrix["serve"].values()),
        "serve_total": len(matrix["serve"]),
    }
    return matrix


def write_report(tiny: dict, small: dict | None, built_count: int) -> None:
    lines = [
        "# anydoc 批量严格对齐 GT — 2026-12-21",
        "",
        "- 样本：`/Users/esc/Documents/kylin/_shared/fixtures/postprocess-batch-2026-12-21`",
        f"- 二进制：`{BIN}`（release）",
        "- 判定：严格比较（`strict_compare.py`）——去掉 Markdown 装饰后，空白/换行归一，"
        "正文标点逐字符比较；表格按行列 cell 比较。任何标点差异即 FAIL。",
        f"- 变体数：{built_count}；`png` 只比较 GT 第 1 页（`pages/page-1.png`）。",
        "",
        "## tiny 严格矩阵",
        "",
        "| 变体 | text | image | png | 首个差异 |",
        "|---|---|---|---|---|",
    ]
    for name, result in tiny["variants"].items():
        cells = []
        first = ""
        for entry in ("text", "image", "png"):
            value = result.get(entry)
            if value is None:
                cells.append("—")
                continue
            cells.append("PASS" if value["pass"] else "FAIL")
            if not value["pass"] and not first:
                first = describe_diff(entry, value)
        lines.append(f"| {name} | " + " | ".join(cells) + f" | {first} |")
    lines += ["", "## tiny serve（代表变体）", "", "| 变体 | 6 页严格 | 页级 first-diff | 总耗时 |", "|---|---|---|---|"]
    for name, result in tiny["serve"].items():
        failed = [
            f"p{page}: {describe_page_diff(value)}"
            for page, value in result["pages"].items()
            if not value["pass"]
        ]
        lines.append(
            f"| {name} | {'PASS' if result['pass'] else 'FAIL'} | "
            + ("; ".join(failed) if failed else "—")
            + f" | {result['elapsed_s']}s |"
        )
    totals = tiny["totals"]
    lines += [
        "",
        f"- 文档入口严格通过：{totals['passed']}/{totals['entries']}"
        f"（text {totals['per_entry']['text']['passed']}/{totals['per_entry']['text']['total']}，"
        f"image {totals['per_entry']['image']['passed']}/{totals['per_entry']['image']['total']}，"
        f"png {totals['per_entry']['png']['passed']}/{totals['per_entry']['png']['total']}）",
        f"- serve 变体整份通过：{totals['serve_passed']}/{totals['serve_total']}",
        "",
    ]
    if small:
        lines += [
            "## tiny vs small",
            "",
            "| 档位 | text 通过 | image 通过 | png 通过 | serve 通过 | 全量耗时 |",
            "|---|---|---|---|---|---|",
        ]
        for label, matrix in (("tiny", tiny), ("small", small)):
            per = matrix["totals"]["per_entry"]
            seconds = sum(
                value["elapsed_s"]
                for result in matrix["variants"].values()
                for value in result.values()
            )
            lines.append(
                f"| {label} | {per['text']['passed']}/{per['text']['total']} | "
                f"{per['image']['passed']}/{per['image']['total']} | "
                f"{per['png']['passed']}/{per['png']['total']} | "
                f"{matrix['totals']['serve_passed']}/{matrix['totals']['serve_total']} | "
                f"{seconds:.1f}s |"
            )
        lines.append("")
        lines.append("### small 仍失败的首个差异")
        lines.append("")
        for name, result in small["variants"].items():
            for entry in ("text", "image", "png"):
                value = result.get(entry)
                if value and not value["pass"]:
                    lines.append(f"- `{name}` {entry}: {describe_diff(entry, value)}")
        for name, result in small["serve"].items():
            for page, value in result["pages"].items():
                if not value["pass"]:
                    lines.append(f"- `{name}` serve p{page}: {describe_page_diff(value)}")
        lines.append("")
    lines += [
        "## 差异分类",
        "",
        "见下方逐条 first-diff；`table_diff` 中的 `table_count` 表示没有输出 GFM 表，"
        "`cell` 表示行列对齐但单元格文字不同。",
        "",
    ]
    label = f"{tiny['tier']}-dpi{tiny['dpi']}" if tiny['dpi'] != 'default' else tiny['tier']
    (REPORT_DIR / f"batch-report-{label}.md").write_text("\n".join(lines) + "\n", encoding="utf-8")


def describe_diff(entry: str, value: dict) -> str:
    if value.get("table_diff"):
        return f"{entry}: table {value['table_diff']}"
    diff = value.get("first_diff")
    if not diff:
        return f"{entry}: pass"
    return (
        f"{entry}: 期望 `{diff['expected']}` 实得 `{diff['actual']}` @{diff['index']} "
        f"…{diff['expected_context']}…"
    )


def describe_page_diff(value: dict) -> str:
    if value.get("missing"):
        return "missing page"
    if value.get("table_diff"):
        return f"table {value['table_diff']}"
    diff = value.get("first_diff")
    if not diff:
        return "pass"
    return (
        f"期望 `{diff['expected']}` 实得 `{diff['actual']}` @{diff['index']} "
        f"…{diff['expected_context']}…"
    )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--tier", default="tiny", choices=["tiny", "small", "medium"])
    parser.add_argument("--small", action="store_true", help="also run the small tier for comparison")
    parser.add_argument("--variants", default="", help="comma-separated subset")
    parser.add_argument("--skip-serve", action="store_true")
    parser.add_argument("--ocr-dpi", default="")
    parser.add_argument("--skip-image", action="store_true", help="text entries only")
    args = parser.parse_args()

    REPORT_DIR.mkdir(parents=True, exist_ok=True)
    RUNS.mkdir(parents=True, exist_ok=True)
    metadata = json.loads((FIXTURE / "variants.json").read_text(encoding="utf-8"))
    built = [variant["variant"] for variant in metadata["variants"] if variant["build"]["ok"]]
    if args.variants:
        wanted = args.variants.split(",")
        built = [name for name in built if name in wanted]
    serve_variants = [] if args.skip_serve else [name for name in SERVE_VARIANTS if name in built]

    dpi = args.ocr_dpi or None
    tiny = run_tier(args.tier, built, serve_variants, full=not args.skip_image, dpi=dpi)
    (REPORT_DIR / f"batch-matrix-{args.tier}{('-dpi' + dpi) if dpi else ''}.json").write_text(
        json.dumps(tiny, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )

    small = None
    if args.small:
        small = run_tier("small", built, serve_variants, full=True, dpi=dpi)
        (REPORT_DIR / f"batch-matrix-small{('-dpi' + dpi) if dpi else ''}.json").write_text(
            json.dumps(small, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
        )

    write_report(tiny, small, len(built))
    label = f"{args.tier}-dpi{dpi}" if dpi else args.tier
    print(f"per-config matrix: {REPORT_DIR / f'batch-matrix-{label}.json'}", flush=True)
    print(
        f"tiny {tiny['totals']['passed']}/{tiny['totals']['entries']} entries, "
        f"serve {tiny['totals']['serve_passed']}/{tiny['totals']['serve_total']}",
        flush=True,
    )


if __name__ == "__main__":
    main()
