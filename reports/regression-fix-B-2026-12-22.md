# 回归修复 B：边带过激 + 数字 0 句号（2026-12-22）

## 结论

边带剥离过激和数字 `0` 被当句号两组根因已修复。`cargo test --lib` 533 通过（基线 527），
20 变体 strict 批测恢复 **60/60**，serve **6/6**；真实语料的发票首行、表题、copier 戳记、
native 摘要行和 `0公顷` 均恢复，水印/页眉页脚仍会被删除。

本次只改边带与 `0` 句号相关代码，未触碰整页旋转、`page_turn` 或
`drop_stray_vertical_glyphs`（由另一 worker 负责）。

## 根因

### 1. 边带无条件剥离

- `furniture::strip` 的第一条规则是 `edge_of(line) && pages.len()==1` 直接删除：
  页面顶部 7%、底部 6% 内的单页行不看内容、不看宽度、不打日志。发票抬头正好在顶部
  边带，表题也在顶部边带，copier 戳记在右下边带——共 28 行主因。
- `corner_stamp` 保护写在第二次过滤里，位于上面那条提前 `return false` 之后，
  对单页行不可达；右对齐页脚又会被它误当成戳记保护。
- `assemble_form` 里还有第二次 `in_edge_band` 过滤，只按位置、不按内容，且静默删除。
- `--keep-furniture` 只到 `OcrOptions.strip_furniture`，`pdf.rs`/`ofd.rs` 仍硬编码
  `assemble::assemble`（strip=true）；PDF 的文字级 `strip_edge_furniture` 也无条件执行。
- 被剥的行没有 debug 日志，无法按页定位。

### 2. 数字 `0` 被当句号

`looks_like_sentence_stop` 的规则是“前一个字符是汉字且不是第/共，后一个字符不是量词就
转 `。`”，因此：

- `耕地0公顷`：后一个字符是“公”，不在原量词表里，被转成 `耕地。公顷`；
- OCR 把测量行断在括号内时（`…（耕地0` + 下一行 `公顷…`），`0` 位于行尾，
  下一字符为空，被当成句末；
- 日期 `12日0` 这类“日”后零也会被误判。

## 改动

### `src/layout/furniture.rs`

- `in_edge_band` / 新的 `edge_band_protects` 成为唯一判定入口，满足任一条件即保护：
  - 行宽 ≥ 页宽 35%（layout 侧按字符宽度和字号估算，form 侧用 bbox 实宽）；
  - ≥ 8 个汉字或 ≥ 12 个有效字符；
  - 不是 folio/URL/日期/纯编号形态（复用 `assemble::looks_like_folio`，补 URL、日期、
    纯编号和页脚内嵌 `第 N 页/共 N 页` 形态）。
- 增加两个“页眉页脚仍要删”的判据：
  - 字号小于正文中位字号 85% 的行（长页眉也随之剥离）；
  - 与最近正文行距离超过页高 6.5% 的孤立行（页眉页脚浮在正文块外；表题/抬头紧贴正文）。
- `corner_stamp` 检查提前到 `edge_of` 之前，并收紧为“右下 + 至少 8 个非空白字符 +
  不是 folio/页码形态”，避免右对齐页脚被误保护。
- `strip` 按页输出 debug 日志：`furniture: page N stripped X line(s), first: …`。
- 单页长正文行不再被无条件边带删除；重复页眉仍由重复规则删除。

### `src/ocr/assemble.rs`

- `assemble_form` 的第二次过滤改为调用同一个 `in_edge_band`，并传入 bbox 实宽、行高、
  页内正文行高中位数和孤立标记；`strip_furniture=false` 时整段过滤跳过。
- `looks_like_sentence_stop`：
  - 量词表扩充到 `公/亩/斤/升/户/台/套/张/只/头/辆/艘/件/所/间/门/支/把/份/批/种/类/笔/宗/万/千/百/十/余/平/立` 等；
  - 前一字符为 `年/月/日` 时不转（数字、`-`、`/`、`.` 本来就不是汉字）；
  - 整行以数字和日期/表格分隔符为主时不转；
  - 行内有未闭合括号时不转（修复 OCR 把测量行断在 `0` 后的场景）。

### `src/ocr/pdf.rs` / `src/ocr/ofd.rs` / `src/bin/anydoc.rs`

- PDF/OFD 改为 `assemble::assemble_with(..., options.strip_furniture)`。
- PDF 的文字级 `strip_edge_furniture` 仅在 `strip_furniture=true` 时执行，
  `--keep-furniture` 现在对 PDF/OFD/图片一致生效；CLI 帮助文本同步说明。

### 测试

- 新增边带内容保护单测：发票抬头、表题、copier 戳记、folio/URL/日期/号码形态、
  小字号长页眉、孤立页眉、重复短页眉仍删除。
- 新增 `0` 回归用例：`2023年7月12日`、`0公顷`、`耕地0公顷`、`从0开始`、`第0章`、
  `价格 0.50 元`、整行测量数据、括号断行。
- `tests/ofd.rs`：OFD 文本层顶部边带行默认删除，`strip_furniture=false` 时保留；
  同时补齐旧 `OcrLine` 字面量缺失字段。
- `tests/snapshots.rs`：扫描 PDF + FakeOcr，验证 `--keep-furniture` 贯通 PDF 前端。

## 验证

| 项目 | 结果 |
|---|---|
| `cargo test --lib` | 533 passed / 0 failed（基线 527，新增 6 个） |
| `cargo test --test ofd` | 8 passed |
| `cargo test --test snapshots keep_furniture_option` | 1 passed |
| 20 变体 strict（tiny@300dpi） | 60/60 entries，6/6 serve |

### 真实语料前后对比（候选 bf51243 → 本次）

| 文件 | 修复前 | 修复后 |
|---|---|---|
| `017-ofdrw-zj-vat-invoice-2020.ofd` | 首行丢失，从“发票号码”开始 | `浙江增值税电子普通发票 发票代码：033002000211` 恢复 |
| `022-发票示例.ofd` | 首行丢失 | `重庆增值税电子普通发票 发票代码：050001700111` 恢复 |
| `012-2024数电专票-福昕.ofd` | 首行丢失 | `电子发票（增值税专用发票） 发票号码：…` 恢复 |
| `007/018/104-real_table.pdf` | `月度销售统计表` 表题丢失 | 表题与表头均保留 |
| `010-watermark_scan.pdf` | `Scanned by Office Copier …` 丢失 | 戳记保留，页眉页脚/水印仍删除 |
| `006-native_text_scan.pdf` | 首行 `line 6` 丢失 | `line 6` 与 `line 5` 均保留 |
| `073-testImageOverridePage.ofd` | 5 处 `0公顷` → `。公顷` | 全部 `0公顷` 保持 |

## 未覆盖 / 边界

- 整页旋转与单字竖排（`page_turn`、`drop_stray_vertical_glyphs`）仍在另一 worker 的
  改动中；本报告未验证那两组回归（例如 075/122/123 的竖排日期丢字）。
- 边带保护依赖正文行高/间距：单行封面、极端海报式版式可能因“孤立标题”被保守剥离；
  当前真实语料与 strict GT 均未出现该形态。
