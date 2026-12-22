# 回归修复 A：整页旋转误判 + 单字竖排误删 — 2026-12-22

## 结论

两个 P0 根因已修复，只改 `src/ocr/assemble.rs`，未触碰边带/句号相关文件。

- `cargo test --lib`：533 passed（新增 4 个回归测试）。
- `107-rotated_table.pdf`：0 B → 485 B，含 `Body line 1` 与表格行。
- `01-gov-moa-645-gonggao.ofd`：`第一条`/`第二条`/`第三条` 恢复；序数出现次数 29 → 50（基线 50）。
- `postprocess-batch-2026-12-21` 20 变体 strict：60/60，serve 6/6，无回退。
- `postprocess-left-rot-2026-12-21`：3/3 页，serve 3/3，无回退。

## 根因 1：单字文本层被当作竖排残片删除

`drop_stray_vertical_glyphs` 原先只要一行是单个 CJK 字符、`skew_degrees >= 85°`，
并且在横排行占多数的页面上就删除。OFD 文字层把每个字输出为独立 TextObject，
`第`/`一` 的 quad 约为 14.70×14.75 pt，几乎是正方形；`skew_degrees` 取上下边中
较长的一条，高度边略长就得到 90°，于是被误判成竖排单字。

修复：

- 该规则只对 `source == Ocr` 的行生效，`TextLayer` 永不按此规则删除。
- OCR 行还必须“明显竖排”：长边 > 1.2 × 短边。近方形识别框不再被删，
  真正的细长竖排水印残片仍会被删。
- 文档注释同步说明 OFD 单字 TextObject 的情况。

## 根因 2：表格页被整页旋转后清空

`page_turn` 原先按行数投票。`rotated_table` 形状里有 6 条长横排正文和约 24 条
短竖排表格单元格；竖排行数超过 60% 门槛，整页被旋转。旋转后正文落到页边带，
furniture 剥离掉所有行，输出 0 字节。

修复：

- 方向投票改为按 advance 长度加权：非空白字符数 × 字号；识别结果没有字号时
  用 quad 短边。短表格单元格权重低，长正文行权重高。
- 增加空页回退：若旋转后所有非空行都落入页眉/页脚边带，撤销这次旋转，
  保留识别时的方向。只在启用 furniture 剥离时判定。

## 改动

- `src/ocr/assemble.rs`
  - `page_turn` 改用 advance 加权投票。
  - 新增 `line_advance`、`quad_sides`、`is_obviously_vertical`。
  - `drop_stray_vertical_glyphs` 限制为 OCR 行并要求明显竖排。
  - 新增 `page_is_all_edge_band`；`restore_page_directions` 接收
    `strip_furniture`，旋转后空页时回退。

## 测试

新增 4 个回归测试：

- `near_square_text_layer_glyphs_survive_on_a_horizontal_page`：
  14.70×14.75 pt 的 `第`/`一`/`条` TextLayer 单字必须保留，拼回 `第一条第三条`。
- `table_of_short_vertical_cells_does_not_turn_the_page`：
  6 条横排正文 + 24 条短竖排单元格，`page_turn` 必须返回 `None`。
- `a_page_of_long_vertical_lines_still_turns`：
  长竖排正文占主体时仍返回 `PageTurn::Cw`。
- `a_page_turn_that_would_empty_the_page_is_undone`：
  旋转会把全部行推入边带时，恢复原方向和原 quad，正文不丢失。

验证命令与结果：

```text
cargo test --lib                                  533 passed
run_strict.py --tier tiny --ocr-dpi 300           60/60 entries, serve 6/6
run_left_rot.py                                   3/3 entries, serve 3/3 (dpi300 + tiny)
```

## 前后对比

| 样本 | 修复前（bf51243） | 修复后 |
|---|---|---|
| `main/107-rotated_table.pdf` auto | 0 B | 485 B；含 `Body line 1`、`part-01 description` 等表格行 |
| `supp/01-gov-moa-645-gonggao.ofd` | 29 个序数；`条` / `第 条` | 50 个序数；`第一条` / `第二条` / `第三条` 完整 |
| 20 变体 strict | 60/60 | 60/60 |
| left-rot 3 页 | 3/3 | 3/3 |

`107-rotated_table.pdf` 的容器内复测（`kylin-v10`）与本地一致：485 B，
`Body line 1` 与 `part-01 description` 均存在；furniture 只剥离 1 行，不再整页清空。
