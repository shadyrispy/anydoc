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
| v08-angle75 | PASS | PASS | PASS |  |
| v09-angle-30 | PASS | PASS | PASS |  |
| v10-dense | PASS | PASS | PASS |  |
| v11-sparse | PASS | PASS | PASS |  |
| v12-small | PASS | PASS | PASS |  |
| v13-big | PASS | PASS | PASS |  |
| v14-heiti | PASS | PASS | PASS |  |
| v15-songti | PASS | PASS | PASS |  |
| v16-near-horizontal | PASS | PASS | PASS |  |
| v17-near-vertical | PASS | PASS | PASS |  |
| v18-black-dense | PASS | PASS | PASS |  |
| v19-songti-light | PASS | PASS | PASS |  |
| v20-angle45-dense | PASS | PASS | PASS |  |

## tiny serve（代表变体）

| 变体 | 6 页严格 | 页级 first-diff | 总耗时 |
|---|---|---|---|
| v01-base | PASS | — | 1.824s |
| v04-black | PASS | — | 1.855s |
| v10-dense | PASS | — | 1.908s |
| v15-songti | PASS | — | 1.791s |
| v05-angle15 | PASS | — | 1.825s |
| v17-near-vertical | PASS | — | 1.917s |

- 文档入口严格通过：60/60（text 20/20，image 20/20，png 20/20）
- serve 变体整份通过：6/6

## 差异分类

见下方逐条 first-diff；`table_diff` 中的 `table_count` 表示没有输出 GFM 表，`cell` 表示行列对齐但单元格文字不同。

