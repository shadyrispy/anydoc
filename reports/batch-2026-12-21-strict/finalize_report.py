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
    (f"tiny@{400}", "batch-matrix-tiny-dpi400.json", "tiny 模型 + `--ocr-dpi 400`"),
    (f"tiny@{600}", "batch-matrix-tiny-dpi600.json", "tiny 模型 + `--ocr-dpi 600`"),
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
    if len(lines) == 2:
        return ["无。"]
    return lines


def left_rot_section() -> list[str]:
    path = HERE / "batch-matrix-left-rot.json"
    if not path.exists():
        return ["（未运行）"]
    data = json.loads(path.read_text(encoding="utf-8"))
    lines = ["", "| 配置 | text | image | png | serve |", "|---|---|---|---|---|"]
    for config in data["configs"]:
        entries = config["entries"]
        serve = config["serve"]
        lines.append(
            f"| {config['config']} | "
            + " | ".join("PASS" if entries[key]["pass"] else "FAIL" for key in ("text", "image", "png"))
            + f" | {'PASS' if serve['pass'] else 'FAIL'}（{config['totals']['serve_passed']}/{config['totals']['serve_total']} 页） |"
        )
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
        "- `tiny@300` 是唯一全通过的配置：text/image/png 各 20/20。400/600 dpi 反而变差"
        "（表格单价列的 `—` 被识成 `1`），small@300 为 39/60 且耗时约 2.7 倍，因此默认和 strict 选项都保持 tiny。",
        "- 上一轮的 6 个失败已全部修掉：v08/v17 的文字层旋转页、v14 的 `全→至`、v15/v19 的 `含→合`。"
        "新增左侧 90° 样本也做到 text/image/png 3/3、serve 3/3。没有用 GT 文本/变体名/页号白名单。",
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
        "## dpi / tier 对照（20 变体）",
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
        "- 150→300 dpi 把 image 从 0/20 提到 20/20，代价约 +0.6 s/image；主要收益是短标题 `、`、"
        "表格线和 6×5 表格页。",
        "- 400/600 dpi 的 image 全部失败在同一处：单价列的 `—` 被识成 `1`（表格 cell crop 在高分辨率下过锐），"
        "所以 300 是本批的最佳点。",
        "- small@300 为 39/60，image 全灭（短标题丢 `、`、表格 clip 成空 cell），耗时约 tiny 的 2.7 倍；"
        "没有把 small 设为默认或按页启用。",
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
        "| 文字层 | 右转页（v08/v17）第 4 页阅读顺序碎裂 | 文本项的四角原来是把“已旋转的轴对齐框”再转一次，"
        "11×172 的竖行变成 172×11 的横行；改为同一 bbox 上的真旋转矩形，第一边仍表示基线方向 |",
        "| OCR 方向 | 左转页（Ccw）整页乱码 | 识别框是轴对齐的，几何上分不出左转/右转；竖直页两个方向都识别，"
        "按置信度加权字符数选（Ccw 0.47 vs Cw 0.99），只对旋转页多付一次识别 |",
        "| 表格检测 | 左转样本 4 列表变成 3 列 | OCR 前二值化（ink<140）抹掉了亮度 142 的右边框；"
        "网格检测改用未二值化像素，阈值 210，裁剪仍用干净图 |",
        "| 表格 cell | 300 dpi 把 `含` 识成 `合` | 低置信 cell 用 2px 和 5px 两种内缩各识别一次，取置信度高者 |",
        "| 表格 cell | 左转 300 dpi 把 `1` 识成 `L` | 数值列中唯一的字母形 cell（`I/l/L/O/o`）按列上下文还原成数字 |",
        "| 后处理 | `段落。` 的句号被挤到下一行行首并丢失 | OCR 段落末行达到版心宽度、以汉字结尾且同页还有下一段时补 `。`；"
        "页末段落不补（可能跨页续写） |",
        "| 后处理 | `全部` 识成 `至部`（置信度 0.96，无法靠阈值） | 通用词典 + 字形混淆表（仅 `至/全`、`合/含`，"
        "人工整理的常用二字词）；原 bigram 不在词表且唯一替换命中时才改。`人/入`、`日/目` 等更宽的映射在回归中"
        "把 `入口` 改成 `人口`，已移除 |",
        "",
        "## 剩余差异",
        "",
        f"- `{CHOSEN}`：**无**。20 个变体 × text/image/png = 60/60，serve 6/6。",
        "- 150 dpi 的 image 仍全部失败（短标题 `、`），400/600 dpi 的 image 全部失败（表格 `—`→`1`），"
        "small@300 为 39/60；这些配置只作为对照保留，不是推荐配置。",
        "",
    ]
    lines += residual_section(chosen)
    lines += ["", "## 左侧 90°（Ccw）样本", "", "样本：`/Users/esc/Documents/kylin/_shared/fixtures/postprocess-left-rot-2026-12-21`（3 页）。"]
    lines += left_rot_section()
    lines += [
        "",
        "## 测试",
        "",
        "- `cargo test --lib`：512 passed（新增：竖直页 Ccw/Cw 双识别选择、文字层旋转 quad、"
        "表格数值列字母修正、词典 bigram 修复、丢失句末 `。`、cell 双内缩重识别）。",
        "- `python3 -m unittest test_strict_compare.py`：8 passed（严格比较器、表格 cell 比较、first-diff）。",
        "",
        "## 复现",
        "",
        "```sh",
        "cargo build --release",
        "python3 reports/batch-2026-12-21-strict/run_strict.py --tier tiny --ocr-dpi 300   # 推荐配置",
        "python3 reports/batch-2026-12-21-strict/run_strict.py --tier tiny                  # 默认 150 dpi 对照",
        "python3 reports/batch-2026-12-21-strict/run_strict.py --tier tiny --ocr-dpi 400    # 400 dpi 对照",
        "python3 reports/batch-2026-12-21-strict/run_strict.py --tier small --ocr-dpi 300   # small 对照",
        "python3 reports/batch-2026-12-21-strict/run_left_rot.py                            # Ccw 样本",
        "cd reports/batch-2026-12-21-strict && python3 -m unittest -q test_strict_compare",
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
        "left_rot": json.loads((HERE / "batch-matrix-left-rot.json").read_text(encoding="utf-8"))
        if (HERE / "batch-matrix-left-rot.json").exists()
        else None,
    }
    (HERE / "batch-matrix.json").write_text(
        json.dumps(consolidated, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    print("wrote batch-report.md and batch-matrix.json")


if __name__ == "__main__":
    main()
