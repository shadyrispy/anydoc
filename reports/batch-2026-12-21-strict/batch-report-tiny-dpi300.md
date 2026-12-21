# anydoc 批量严格对齐 GT — 2026-12-21

- 样本：`/Users/esc/Documents/kylin/_shared/fixtures/postprocess-batch-2026-12-21`
- 二进制：`/Users/esc/orca/workspaces/anydoc/anydoc-postprocess-2026-12-21/target/release/anydoc`（release）
- 判定：严格比较（`strict_compare.py`）——去掉 Markdown 装饰后，空白/换行归一，正文标点逐字符比较；表格按行列 cell 比较。任何标点差异即 FAIL。
- 变体数：20；`png` 只比较 GT 第 1 页（`pages/page-1.png`）。

## tiny 严格矩阵

| 变体 | text | image | png | 首个差异 |
|---|---|---|---|---|
| v01-base | PASS | PASS | PASS |  |
| v02-light | PASS | PASS | PASS |  |
| v03-dark | PASS | PASS | PASS |  |
| v04-black | PASS | PASS | PASS |  |
| v05-angle15 | PASS | PASS | PASS |  |
| v06-angle45 | PASS | PASS | PASS |  |
| v07-angle60 | PASS | PASS | PASS |  |
| v08-angle75 | FAIL | PASS | PASS | text: 期望 `本` 实得 `度` @1964 …会被误删。十二、横版页面（竖向文字）⟦本⟧页模拟一张竖版页面向右旋转90度后的… |
| v09-angle-30 | PASS | PASS | PASS |  |
| v10-dense | PASS | PASS | PASS |  |
| v11-sparse | PASS | PASS | PASS |  |
| v12-small | PASS | PASS | PASS |  |
| v13-big | PASS | PASS | PASS |  |
| v14-heiti | PASS | FAIL | FAIL | image: 期望 `全` 实得 `至` @511 …对比。2.页眉、页脚、页码、水印必须⟦全⟧部消失。3.表格页必须保留行列，不能… |
| v15-songti | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 4, 'expected': '含税', 'actual': '合税'} |
| v16-near-horizontal | PASS | PASS | PASS |  |
| v17-near-vertical | FAIL | PASS | PASS | text: 期望 `本` 实得 `度` @1964 …会被误删。十二、横版页面（竖向文字）⟦本⟧页模拟一张竖版页面向右旋转90度后的… |
| v18-black-dense | PASS | PASS | PASS |  |
| v19-songti-light | PASS | FAIL | PASS | image: table {'kind': 'cell', 'table': 0, 'row': 5, 'column': 4, 'expected': '含税', 'actual': '合税'} |
| v20-angle45-dense | PASS | PASS | PASS |  |

## tiny serve（代表变体）

| 变体 | 6 页严格 | 页级 first-diff | 总耗时 |
|---|---|---|---|
| v01-base | PASS | — | 1.707s |
| v04-black | PASS | — | 1.622s |
| v10-dense | PASS | — | 1.621s |
| v15-songti | PASS | — | 1.623s |
| v05-angle15 | PASS | — | 1.643s |
| v17-near-vertical | PASS | — | 1.685s |

- 文档入口严格通过：54/60（text 18/20，image 17/20，png 19/20）
- serve 变体整份通过：6/6

## 差异分类

见下方逐条 first-diff；`table_diff` 中的 `table_count` 表示没有输出 GFM 表，`cell` 表示行列对齐但单元格文字不同。

