#!/usr/bin/env python3
"""Strict run for the left-rotated (Ccw) sample added 2026-12-21."""

from __future__ import annotations

import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_strict as runner  # noqa: E402
import strict_compare as strict  # noqa: E402

FIXTURE = Path("/Users/esc/Documents/kylin/_shared/fixtures/postprocess-left-rot-2026-12-21")
OUT = Path(__file__).resolve().parent / "batch-matrix-left-rot.json"


def main() -> None:
    configs = []
    for tier, dpi in (("tiny", "300"), ("tiny", None)):
        label = f"{tier}-dpi{dpi}" if dpi else tier
        run_dir = runner.RUNS / f"left-rot-{label}"
        run_dir.mkdir(parents=True, exist_ok=True)
        gt_md = (FIXTURE / "gt.md").read_text(encoding="utf-8")
        document = strict.strip_watermark_frontmatter(gt_md)
        pages = strict.load_gt_pages(gt_md)

        entries = {}
        for entry, name in (("text", "sample-text.pdf"), ("image", "sample-image.pdf")):
            out = run_dir / f"{entry}.md"
            run = runner.run_cli(FIXTURE / name, out, tier, dpi)
            entries[entry] = runner.entry_result(
                strict.compare_document(document, run["text"]), run["elapsed_s"], run["code"]
            )
        out = run_dir / "png.md"
        run = runner.run_cli(FIXTURE / "pages" / "page-1.png", out, tier, dpi)
        entries["png"] = runner.entry_result(
            strict.compare_page(pages[1], run["text"]), run["elapsed_s"], run["code"]
        )
        served = runner.run_serve(FIXTURE, tier, run_dir / "serve.err")
        serve = runner.compare_serve(pages, served)
        configs.append(
            {
                "config": label,
                "entries": entries,
                "serve": serve,
                "totals": {
                    "passed": sum(int(value["pass"]) for value in entries.values()),
                    "total": len(entries),
                    "serve_passed": sum(int(page["pass"]) for page in serve["pages"].values()),
                    "serve_total": len(serve["pages"]),
                },
            }
        )
        print(
            f"[left-rot {label}] entries {configs[-1]['totals']['passed']}/3 "
            f"serve {configs[-1]['totals']['serve_passed']}/{configs[-1]['totals']['serve_total']}",
            flush=True,
        )

    OUT.write_text(json.dumps({"fixture": str(FIXTURE), "configs": configs}, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {OUT}")


if __name__ == "__main__":
    main()
