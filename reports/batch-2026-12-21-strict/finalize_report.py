#!/usr/bin/env python3
"""Writes batch-report.md and batch-matrix.json from the per-config runs."""

from __future__ import annotations

import json
from pathlib import Path

HERE = Path(__file__).resolve().parent

CHOSEN_TIER = "tiny"
CHOSEN_DPI = "300"
CHOSEN = f"{CHOSEN_TIER}-{CHOSEN_DPI}dpi"
CONFIGS = [
    (f"tiny@{150}", "batch-matrix-tiny.json", "默认：tiny 模型，PDF 渲染 150 dpi"),
    (CHOSEN, "batch-matrix-tiny-dpi300.json", "tiny 模型 + `--ocr-dpi 300`"),
    (f"small@{150}", "batch-matrix-small.json", "`--ocr-tier small`，150 dpi"),
    (f"small@{300}", "batch-matrix-small-dpi300.json", "`--ocr-tier small` + `--ocr-dpi 300`"),
]
RESIDUAL_EVIDENCE = {
    ("v14-heiti", "image"): "evidence/v14-heiti-p1.png",
    ("v14-heiti", "png"): "evidence/v14-heiti-p1.png",
    ("v15-songti", "image"): "evidence/v15-songti-p6.png",
    ("v19-songti-light", "image"): "evidence/v19-songti-light-p6.png",
    ("v08-angle75", "text"): "evidence/v08-angle75-p4.png",
    ("v17-near-vertical", "text"): "evidence/v17-near-vertical-p4.png",
}


def load(name: str) -> dict:
    return json.loads((HERE / name).read_text(encoding="utf-8"))


def seconds(matrix: dict, entry: str | None = None) -> float:
    total = 0.0
    for result in matrix["variants"].values():
        for key, value in result.items():
            if entry is None or key == entry:
                total += value["elapsed_s"]
    return total


def first_failure(result: dict) -> str:
    table = result.get("table_diff")
    if table:
        if table.get("kind") == "cell":
            return f"table[{table['row']},{table['column']}] `{table['expected']}`→`{table['actual']}`"
        return f"table {table.get('kind')} 期望 {table.get('expected')} 实得 {table.get('actual')}"
    diff = result.get("first_diff")
    if not diff:
        return "—"
    return f"`{diff['expected']}`→`{diff['actual']}` @{diff['index']}"


def variant_matrix(matrix: dict) -> list[str]:
    lines = [
        "| 变体 | text | image | png | 首个差异（text / image / png） |",
        "|---|---|---|---|---|",
    ]
    for name, result in matrix["variants"].items():
        cells = []
        failures = []
        for entry in ("text", "image", "png"):
            value = result[entry]
            cells.append("PASS" if value["pass"] else "FAIL")
            if not value["pass"]:
                failures.append(f"{entry}: {first_failure(value)}")
        lines.append(f"| {name} | " + " | ".join(cells) + " | " + "; ".join(failures or ["—"]) + " |")
    return lines


def serve_matrix(matrix: dict) -> list[str]:
    lines = ["| 变体 | 6 页严格 | 页级 first-diff | 耗时 |", "|---|---|---|---|"]
    for name, result in matrix["serve"].items():
        failed = [
            f"p{page}: `{(value.get('first_diff') or {}).get('expected')}`→`{(value.get('first_diff') or {}).get('actual')}`"
            for page, value in result["pages"].items()
            if not value["pass"]
        ]
        lines.append(
            f"| {name} | {'PASS' if result['pass'] else 'FAIL'} | "
            + ("; ".join(failed) if failed else "—")
            + f" | {result['elapsed_s']}s |"
        )
    return lines


def residual_section(matrix: dict) -> list[str]:
    lines = ["| 变体 | 入口 | 类别 | first-diff | 证据 |", "|---|---|---|---|---|"]
    for name, result in matrix["variants"].items():
        for entry in ("text", "image", "png"):
            value = result[entry]
            if value["pass"]:
                continue
            if name in ("v08-angle75", "v17-near-vertical") and entry == "text":
                kind = "文字层（非 OCR）：旋转页阅读顺序碎裂"
            else:
                kind = "OCR 字符混淆"
            evidence = RESIDUAL_EVIDENCE.get((name, entry), "—")
            if evidence != "—":
                evidence = f"[crop]({evidence})"
            lines.append(f"| {name} | {entry} | {kind} | {first_failure(value)} | {evidence} |")
    return lines


def main() -> None:
    matrices = {label: load(path) for label, path, _ in CONFIGS}
    chosen = matrices[CHOSEN]

    lines = [
        "# anydoc 批量严格对齐 GT — 2026-12-21（strict）",
        "",
        "- 样本：`/Users/esc/Documents/kylin/_shared/fixtures/postprocess-batch-2026-12-21`（20 个变体）。",
        "- 二进制：`target/release/anydoc`（0.2.13 dev + 本轮修复，release）。",
        "- 判定：`strict_compare.py`。去掉 Markdown 装饰（`#`、`*`、`>`、列表符号、表格竖线）后，"
        "空白与换行归一，正文标点逐字符比较；GFM 表格按行列 cell 比较。任何一个 `、`/`。`/`—` "
        "不同即 FAIL，没有 `PASS*`。",
        "- `png` 入口只比较 GT 第 1 页（`pages/page-1.png`）；serve 比较 6 页并逐页判定。",
        "",
        "## 结论",
        "",
        f"- **推荐配置：tiny 模型 + `--ocr-dpi 300`**。文档入口严格通过 "
        f"{chosen['totals']['passed']}/{chosen['totals']['entries']}"
        f"（text {chosen['totals']['per_entry']['text']['passed']}/{chosen['totals']['per_entry']['text']['total']}、"
        f"image {chosen['totals']['per_entry']['image']['passed']}/{chosen['totals']['per_entry']['image']['total']}、"
        f"png {chosen['totals']['per_entry']['png']['passed']}/{chosen['totals']['per_entry']['png']['total']}），"
        f"serve 代表变体整份通过 {chosen['totals']['serve_passed']}/{chosen['totals']['serve_total']}。",
        "- 默认仍是 tiny + 150 dpi；`--ocr-dpi` 是显式选项，没有静默改默认值。"
        "150 dpi 会在 20/20 个 image 入口丢掉短标题里的 `、`（如 `九、段落` → `九段落`），300 dpi 恢复。",
        "- `--ocr-tier small` 在本批样本上严格通过率更低（35/60）、耗时约为 tiny 的 2.5–3 倍，"
        "因此没有把 small 设为默认，也没有按页启用。",
        "- 剩余 6 个失败：2 个是文字层旋转页阅读顺序问题（v08/v17 的 text 入口），"
        "4 个是 OCR 单字混淆（`全→至`、`含→合`），见文末证据；没有用 GT 文本/变体名写死规则。",
        "",
        f"## 严格矩阵（{CHOSEN}）",
        "",
    ]
    lines += variant_matrix(chosen)
    lines += [
        "",
        f"## serve（{CHOSEN}，代表变体）",
        "",
    ]
    lines += serve_matrix(chosen)
    lines += [
        "",
        "## tiny vs small / 150 vs 300",
        "",
        "| 配置 | text | image | png | 文档入口合计 | serve | 文档入口总耗时 | image 平均耗时 |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for label, _, description in CONFIGS:
        matrix = matrices[label]
        per = matrix["totals"]["per_entry"]
        serve = (
            f"{matrix['totals']['serve_passed']}/{matrix['totals']['serve_total']}"
            if matrix["totals"]["serve_total"]
            else "未跑"
        )
        average = seconds(matrix, "image") / 20
        lines.append(
            f"| {label} | {per['text']['passed']}/{per['text']['total']} | "
            f"{per['image']['passed']}/{per['image']['total']} | {per['png']['passed']}/{per['png']['total']} | "
            f"{matrix['totals']['passed']}/{matrix['totals']['entries']} | {serve} | "
            f"{seconds(matrix):.1f}s | {average:.2f}s |"
        )
    lines += [
        "",
        "读取方式：",
        "",
        "- 150→300 dpi 只增加约 0.6 s/image，却把 image 通过率从 0/20 提到 17/20；主要收益是"
        "短标题 `、` 和 6×5 表格页。",
        "- small 在 150 和 300 下都是 35/60，image 全灭；主要问题是短标题继续丢 `、`，"
        "并引入 `〇CR`、`完→宪`、`。→本` 等新错。",
        "",
        "## 差异分类与修复",
        "",
        "| 层 | 现象 | 修复 |",
        "|---|---|---|",
        "| 表格渲染 | 第 6 页 OCR 只输出粘连段落，没有 GFM 表 | `recover_table_rows` 用私有区哨兵保留单元格边界；"
        "`assemble_prose` 把连续行渲染成 GFM 5×6 表，空 cell 不再导致错列 |",
        "| 后处理 | 单元格孤立 `一` 实为 `—` | 只在表格行内、相邻 cell 为数字/空时替换 |",
        "| 后处理 | 句末 `。` 被识成 `0` | 仅当左右为汉字、且不在编号/数量/单位上下文（`第0章`、`共0页`、`1.0` 等）时还原 |",
        "| 后处理 | `PDF: 逐页` 半角冒号 + 空格 | 冒号后隔一个空格仍视作邻接汉字，并去掉中文标点两侧空格 |",
        "| 后处理 | `〇CR`/`○CR` | 大写拉丁词首的圆圈还原为字母 `O`；`二〇二六` 不受影响 |",
        "| 版面 | OCR 表格页丢失表格上方的短说明 | `strip_edge_furniture` 的“表格页首行是页眉”启发式只用于 pdf-inspector "
        "的表格 Markdown，OCR 页已由版面按几何去页眉 |",
        "| OCR 输入 | 150 dpi 短标题丢 `、` | 新增 `--ocr-dpi`，strict 批量用 300；没有用正则猜标题 |",
        "",
        "## 剩余差异（不可通用修复）",
        "",
    ]
    lines += residual_section(chosen)
    lines += [
        "",
        "- `v08-angle75` / `v17-near-vertical` 的 **text** 入口：第 4 页文字层在 75°/近垂直水印下阅读顺序碎裂"
        "（`本页模拟一张竖版页面向右旋转90` 被拆到后面），属于文字层旋转分桶/行分组问题，不是本轮 OCR "
        "后处理能修的；同页 OCR 入口（image/png/serve）都通过。",
        "- `v14-heiti`：`必须全[部]消失` 的 `全` 被识成 `至`；`v15-songti`/`v19-songti-light`：表格单元格 "
        "`含税` 被识成 `合税`。这些是单字混淆，缺少上下文可判别的证据；要修只能加词典/GT 白名单，"
        "属于任务禁止的硬编码，因此保留并附 crop。small 在这些点上也没有变好，反而更差。",
        "",
        "## 测试",
        "",
        "- `cargo test --lib`：509 passed（本轮新增/更新：GFM 表格渲染、表格 `一`/句末 `0` 上下文规则、"
        "冒号与 `〇CR`、OCR 表格页短说明保留、哨兵断行）。",
        "- `python3 -m unittest test_strict_compare.py`：8 passed（严格比较器、表格 cell 比较、first-diff）。",
        "",
        "## 复现",
        "",
        "```sh",
        "cargo build --release",
        "python3 reports/batch-2026-12-21-strict/run_strict.py --tier tiny --ocr-dpi 300   # 推荐配置",
        "python3 reports/batch-2026-12-21-strict/run_strict.py --tier tiny                  # 默认 150 dpi 对照",
        "python3 reports/batch-2026-12-21-strict/run_strict.py --tier small --ocr-dpi 300   # small 对照",
        "python3 -m unittest reports/batch-2026-12-21-strict/test_strict_compare.py",
        "```",
        "",
    ]
    (HERE / "batch-report.md").write_text("\n".join(lines) + "\n", encoding="utf-8")

    consolidated = {
        "fixture": "/Users/esc/Documents/kylin/_shared/fixtures/postprocess-batch-2026-12-21",
        "strict": "reports/batch-2026-12-21-strict/strict_compare.py",
        "chosen": CHOSEN,
        "configs": {
            label: {
                "description": description,
                "totals": matrices[label]["totals"],
                "seconds": round(seconds(matrices[label]), 3),
                "variants": matrices[label]["variants"],
                "serve": matrices[label]["serve"],
            }
            for label, _, description in CONFIGS
        },
    }
    (HERE / "batch-matrix.json").write_text(
        json.dumps(consolidated, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    print("wrote batch-report.md and batch-matrix.json")


if __name__ == "__main__":
    main()
