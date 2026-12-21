# anydoc 批量严格对齐 GT — 2026-12-21

- 样本：`/Users/esc/Documents/kylin/_shared/fixtures/postprocess-batch-2026-12-21`
- 二进制：`/Users/esc/orca/workspaces/anydoc/anydoc-postprocess-2026-12-21/target/release/anydoc`（release）
- 判定：严格比较（`strict_compare.py`）——去掉 Markdown 装饰后，空白/换行归一，正文标点逐字符比较；表格按行列 cell 比较。任何标点差异即 FAIL。
- 变体数：20；`png` 只比较 GT 第 1 页（`pages/page-1.png`）。

## tiny 严格矩阵

| 变体 | text | image | png | 首个差异 |
|---|---|---|---|---|
| v01-base | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v02-light | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v03-dark | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v04-black | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v05-angle15 | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v06-angle45 | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v07-angle60 | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v08-angle75 | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v09-angle-30 | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v10-dense | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v11-sparse | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v12-small | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v13-big | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v14-heiti | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v15-songti | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v16-near-horizontal | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v17-near-vertical | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v18-black-dense | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v19-songti-light | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |
| v20-angle45-dense | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 3, 'expected': '—', 'actual': '1'} |

## tiny serve（代表变体）

| 变体 | 6 页严格 | 页级 first-diff | 总耗时 |
|---|---|---|---|

- 文档入口严格通过：40/60（text 20/20，image 0/20，png 20/20）
- serve 变体整份通过：0/0

## 差异分类

见下方逐条 first-diff；`table_diff` 中的 `table_count` 表示没有输出 GFM 表，`cell` 表示行列对齐但单元格文字不同。

