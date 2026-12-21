# anydoc 批量严格对齐 GT — 2026-12-21（strict）

- 样本：`/Users/esc/Documents/kylin/_shared/fixtures/postprocess-batch-2026-12-21`（20 个变体）。
- 二进制：`target/release/anydoc`（0.2.13 dev + 本轮修复，release）。
- 判定：`strict_compare.py`。去掉 Markdown 装饰（`#`、`*`、`>`、列表符号、表格竖线）后，空白与换行归一，正文标点逐字符比较；GFM 表格按行列 cell 比较。任何一个 `、`/`。`/`—` 不同即 FAIL，没有 `PASS*`。
- `png` 入口只比较 GT 第 1 页（`pages/page-1.png`）；serve 比较 6 页并逐页判定。

## 结论

- **推荐配置：tiny 模型 + `--ocr-dpi 300`**。文档入口严格通过 54/60（text 18/20、image 17/20、png 19/20），serve 代表变体整份通过 6/6。
- 默认仍是 tiny + 150 dpi；`--ocr-dpi` 是显式选项，没有静默改默认值。150 dpi 会在 20/20 个 image 入口丢掉短标题里的 `、`（如 `九、段落` → `九段落`），300 dpi 恢复。
- `--ocr-tier small` 在本批样本上严格通过率更低（35/60）、耗时约为 tiny 的 2.5–3 倍，因此没有把 small 设为默认，也没有按页启用。
- 剩余 6 个失败：2 个是文字层旋转页阅读顺序问题（v08/v17 的 text 入口），4 个是 OCR 单字混淆（`全→至`、`含→合`），见文末证据；没有用 GT 文本/变体名写死规则。

## 严格矩阵（tiny-300dpi）

| 变体 | text | image | png | 首个差异（text / image / png） |
|---|---|---|---|---|
| v01-base | PASS | PASS | PASS | — |
| v02-light | PASS | PASS | PASS | — |
| v03-dark | PASS | PASS | PASS | — |
| v04-black | PASS | PASS | PASS | — |
| v05-angle15 | PASS | PASS | PASS | — |
| v06-angle45 | PASS | PASS | PASS | — |
| v07-angle60 | PASS | PASS | PASS | — |
| v08-angle75 | FAIL | PASS | PASS | text: `本`→`度` @1964 |
| v09-angle-30 | PASS | PASS | PASS | — |
| v10-dense | PASS | PASS | PASS | — |
| v11-sparse | PASS | PASS | PASS | — |
| v12-small | PASS | PASS | PASS | — |
| v13-big | PASS | PASS | PASS | — |
| v14-heiti | PASS | FAIL | FAIL | image: `全`→`至` @511; png: `全`→`至` @511 |
| v15-songti | PASS | FAIL | PASS | image: table[5,4] `含税`→`合税` |
| v16-near-horizontal | PASS | PASS | PASS | — |
| v17-near-vertical | FAIL | PASS | PASS | text: `本`→`度` @1964 |
| v18-black-dense | PASS | PASS | PASS | — |
| v19-songti-light | PASS | FAIL | PASS | image: table[5,4] `含税`→`合税` |
| v20-angle45-dense | PASS | PASS | PASS | — |

## serve（tiny-300dpi，代表变体）

| 变体 | 6 页严格 | 页级 first-diff | 耗时 |
|---|---|---|---|
| v01-base | PASS | — | 1.707s |
| v04-black | PASS | — | 1.622s |
| v10-dense | PASS | — | 1.621s |
| v15-songti | PASS | — | 1.623s |
| v05-angle15 | PASS | — | 1.643s |
| v17-near-vertical | PASS | — | 1.685s |

## tiny vs small / 150 vs 300

| 配置 | text | image | png | 文档入口合计 | serve | 文档入口总耗时 | image 平均耗时 |
|---|---|---|---|---|---|---|---|
| tiny@150 | 18/20 | 0/20 | 19/20 | 37/60 | 6/6 | 29.8s | 1.08s |
| tiny-300dpi | 18/20 | 17/20 | 19/20 | 54/60 | 6/6 | 41.1s | 1.64s |
| small@150 | 18/20 | 0/20 | 17/20 | 35/60 | 未跑 | 106.0s | 4.33s |
| small@300 | 18/20 | 0/20 | 17/20 | 35/60 | 未跑 | 109.2s | 4.56s |

读取方式：

- 150→300 dpi 只增加约 0.6 s/image，却把 image 通过率从 0/20 提到 17/20；主要收益是短标题 `、` 和 6×5 表格页。
- small 在 150 和 300 下都是 35/60，image 全灭；主要问题是短标题继续丢 `、`，并引入 `〇CR`、`完→宪`、`。→本` 等新错。

## 差异分类与修复

| 层 | 现象 | 修复 |
|---|---|---|
| 表格渲染 | 第 6 页 OCR 只输出粘连段落，没有 GFM 表 | `recover_table_rows` 用私有区哨兵保留单元格边界；`assemble_prose` 把连续行渲染成 GFM 5×6 表，空 cell 不再导致错列 |
| 后处理 | 单元格孤立 `一` 实为 `—` | 只在表格行内、相邻 cell 为数字/空时替换 |
| 后处理 | 句末 `。` 被识成 `0` | 仅当左右为汉字、且不在编号/数量/单位上下文（`第0章`、`共0页`、`1.0` 等）时还原 |
| 后处理 | `PDF: 逐页` 半角冒号 + 空格 | 冒号后隔一个空格仍视作邻接汉字，并去掉中文标点两侧空格 |
| 后处理 | `〇CR`/`○CR` | 大写拉丁词首的圆圈还原为字母 `O`；`二〇二六` 不受影响 |
| 版面 | OCR 表格页丢失表格上方的短说明 | `strip_edge_furniture` 的“表格页首行是页眉”启发式只用于 pdf-inspector 的表格 Markdown，OCR 页已由版面按几何去页眉 |
| OCR 输入 | 150 dpi 短标题丢 `、` | 新增 `--ocr-dpi`，strict 批量用 300；没有用正则猜标题 |

## 剩余差异（不可通用修复）

| 变体 | 入口 | 类别 | first-diff | 证据 |
|---|---|---|---|---|
| v08-angle75 | text | 文字层（非 OCR）：旋转页阅读顺序碎裂 | `本`→`度` @1964 | [crop](evidence/v08-angle75-p4.png) |
| v14-heiti | image | OCR 字符混淆 | `全`→`至` @511 | [crop](evidence/v14-heiti-p1.png) |
| v14-heiti | png | OCR 字符混淆 | `全`→`至` @511 | [crop](evidence/v14-heiti-p1.png) |
| v15-songti | image | OCR 字符混淆 | table[5,4] `含税`→`合税` | [crop](evidence/v15-songti-p6.png) |
| v17-near-vertical | text | 文字层（非 OCR）：旋转页阅读顺序碎裂 | `本`→`度` @1964 | [crop](evidence/v17-near-vertical-p4.png) |
| v19-songti-light | image | OCR 字符混淆 | table[5,4] `含税`→`合税` | [crop](evidence/v19-songti-light-p6.png) |

- `v08-angle75` / `v17-near-vertical` 的 **text** 入口：第 4 页文字层在 75°/近垂直水印下阅读顺序碎裂（`本页模拟一张竖版页面向右旋转90` 被拆到后面），属于文字层旋转分桶/行分组问题，不是本轮 OCR 后处理能修的；同页 OCR 入口（image/png/serve）都通过。
- `v14-heiti`：`必须全[部]消失` 的 `全` 被识成 `至`；`v15-songti`/`v19-songti-light`：表格单元格 `含税` 被识成 `合税`。这些是单字混淆，缺少上下文可判别的证据；要修只能加词典/GT 白名单，属于任务禁止的硬编码，因此保留并附 crop。small 在这些点上也没有变好，反而更差。

## 测试

- `cargo test --lib`：509 passed（本轮新增/更新：GFM 表格渲染、表格 `一`/句末 `0` 上下文规则、冒号与 `〇CR`、OCR 表格页短说明保留、哨兵断行）。
- `python3 -m unittest test_strict_compare.py`：8 passed（严格比较器、表格 cell 比较、first-diff）。

## 复现

```sh
cargo build --release
python3 reports/batch-2026-12-21-strict/run_strict.py --tier tiny --ocr-dpi 300   # 推荐配置
python3 reports/batch-2026-12-21-strict/run_strict.py --tier tiny                  # 默认 150 dpi 对照
python3 reports/batch-2026-12-21-strict/run_strict.py --tier small --ocr-dpi 300   # small 对照
python3 -m unittest reports/batch-2026-12-21-strict/test_strict_compare.py
```

