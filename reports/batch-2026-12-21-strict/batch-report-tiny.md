# anydoc 批量严格对齐 GT — 2026-12-21

- 样本：`/Users/esc/Documents/kylin/_shared/fixtures/postprocess-batch-2026-12-21`
- 二进制：`/Users/esc/orca/workspaces/anydoc/anydoc-postprocess-2026-12-21/target/release/anydoc`（release）
- 判定：严格比较（`strict_compare.py`）——去掉 Markdown 装饰后，空白/换行归一，正文标点逐字符比较；表格按行列 cell 比较。任何标点差异即 FAIL。
- 变体数：20；`png` 只比较 GT 第 1 页（`pages/page-1.png`）。

## tiny 严格矩阵

| 变体 | text | image | png | 首个差异 |
|---|---|---|---|---|
| v01-base | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v02-light | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v03-dark | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v04-black | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v05-angle15 | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v06-angle45 | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v07-angle60 | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v08-angle75 | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v09-angle-30 | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v10-dense | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v11-sparse | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v12-small | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v13-big | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v14-heiti | PASS | FAIL | PASS | image: 期望 `O` 实得 `C` @678 …CR的差异文字层给出的是字符和坐标，⟦O⟧CR给出的是检测框和识别结果。两者进… |
| v15-songti | PASS | FAIL | PASS | image: 期望 `G` 实得 `C` @15 …光辉公司项目验收报告文档编号：⟦G⟧H-2026-1221版本：1.0一… |
| v16-near-horizontal | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v17-near-vertical | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |
| v18-black-dense | PASS | FAIL | PASS | image: 期望 `、` 实得 `旋` @2413 …是否被误判为表格线或正文下划线。十五⟦、⟧旋转页的边界检查旋转页还原后，页面上… |
| v19-songti-light | PASS | FAIL | PASS | image: 期望 `页` 实得 `贞` @150 …后续自动化测试的真值（GT）。页眉、⟦页⟧脚、页码和斜向水印均不属于正文，应在… |
| v20-angle45-dense | PASS | FAIL | PASS | image: 期望 `、` 实得 `段` @1295 …留。四个入口各一份，最后并排对比。九⟦、⟧段落与行合并示例这是一段用于检查行合… |

## tiny serve（代表变体）

| 变体 | 6 页严格 | 页级 first-diff | 总耗时 |
|---|---|---|---|
| v01-base | PASS | — | 1.797s |
| v04-black | PASS | — | 1.928s |
| v10-dense | PASS | — | 1.807s |
| v15-songti | PASS | — | 1.787s |
| v05-angle15 | PASS | — | 1.824s |
| v17-near-vertical | PASS | — | 1.822s |

- 文档入口严格通过：40/60（text 20/20，image 0/20，png 20/20）
- serve 变体整份通过：6/6

## 差异分类

见下方逐条 first-diff；`table_diff` 中的 `table_count` 表示没有输出 GFM 表，`cell` 表示行列对齐但单元格文字不同。

