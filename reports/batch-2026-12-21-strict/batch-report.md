# anydoc 批量严格对齐 GT — 2026-12-21（strict）

- 样本：`/Users/esc/Documents/kylin/_shared/fixtures/postprocess-batch-2026-12-21`（20 个变体）。
- 二进制：`target/release/anydoc`（0.2.13 dev + 本轮修复，release）。
- 判定：`strict_compare.py`。去掉 Markdown 装饰（`#`、`*`、`>`、列表符号、表格竖线）后，空白与换行归一，正文标点逐字符比较；GFM 表格按行列 cell 比较。任何一个 `、`/`。`/`—` 不同即 FAIL，没有 `PASS*`。
- `png` 入口只比较 GT 第 1 页（`pages/page-1.png`）；serve 比较 6 页并逐页判定。

## 结论

- **推荐配置：tiny 模型 + `--ocr-dpi 300`**。文档入口严格通过 60/60（text 20/20、image 20/20、png 20/20），serve 代表变体整份通过 6/6。
- 默认仍是 tiny + 150 dpi；`--ocr-dpi` 是显式选项，没有静默改默认值。150 dpi 会在 20/20 个 image 入口丢掉短标题里的 `、`（如 `九、段落` → `九段落`），300 dpi 恢复。
- `tiny@300` 是唯一全通过的配置：text/image/png 各 20/20。400/600 dpi 反而变差（表格单价列的 `—` 被识成 `1`），small@300 为 39/60 且耗时约 2.7 倍，因此默认和 strict 选项都保持 tiny。
- 上一轮的 6 个失败已全部修掉：v08/v17 的文字层旋转页、v14 的 `全→至`、v15/v19 的 `含→合`。新增左侧 90° 样本也做到 text/image/png 3/3、serve 3/3。没有用 GT 文本/变体名/页号白名单。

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
| v08-angle75 | PASS | PASS | PASS | — |
| v09-angle-30 | PASS | PASS | PASS | — |
| v10-dense | PASS | PASS | PASS | — |
| v11-sparse | PASS | PASS | PASS | — |
| v12-small | PASS | PASS | PASS | — |
| v13-big | PASS | PASS | PASS | — |
| v14-heiti | PASS | PASS | PASS | — |
| v15-songti | PASS | PASS | PASS | — |
| v16-near-horizontal | PASS | PASS | PASS | — |
| v17-near-vertical | PASS | PASS | PASS | — |
| v18-black-dense | PASS | PASS | PASS | — |
| v19-songti-light | PASS | PASS | PASS | — |
| v20-angle45-dense | PASS | PASS | PASS | — |

## serve（tiny-300dpi，代表变体）

| 变体 | 6 页严格 | 页级 first-diff | 耗时 |
|---|---|---|---|
| v01-base | PASS | — | 1.824s |
| v04-black | PASS | — | 1.855s |
| v10-dense | PASS | — | 1.908s |
| v15-songti | PASS | — | 1.791s |
| v05-angle15 | PASS | — | 1.825s |
| v17-near-vertical | PASS | — | 1.917s |

## dpi / tier 对照（20 变体）

| 配置 | text | image | png | 文档入口合计 | serve | 文档入口总耗时 | image 平均耗时 |
|---|---|---|---|---|---|---|---|
| tiny@150 | 20/20 | 0/20 | 20/20 | 40/60 | 6/6 | 33.1s | 1.25s |
| tiny-300dpi | 20/20 | 20/20 | 20/20 | 60/60 | 6/6 | 45.3s | 1.83s |
| tiny@400 | 20/20 | 0/20 | 20/20 | 40/60 | 未跑 | 59.2s | 2.54s |
| tiny@600 | 20/20 | 0/20 | 20/20 | 40/60 | 未跑 | 135.4s | 6.36s |
| small@300 | 20/20 | 0/20 | 19/20 | 39/60 | 未跑 | 121.9s | 5.20s |

读取方式：

- 150→300 dpi 把 image 从 0/20 提到 20/20，代价约 +0.6 s/image；主要收益是短标题 `、`、表格线和 6×5 表格页。
- 400/600 dpi 的 image 全部失败在同一处：单价列的 `—` 被识成 `1`（表格 cell crop 在高分辨率下过锐），所以 300 是本批的最佳点。
- small@300 为 39/60，image 全灭（短标题丢 `、`、表格 clip 成空 cell），耗时约 tiny 的 2.7 倍；没有把 small 设为默认或按页启用。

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
| 文字层 | 右转页（v08/v17）第 4 页阅读顺序碎裂 | 文本项的四角原来是把“已旋转的轴对齐框”再转一次，11×172 的竖行变成 172×11 的横行；改为同一 bbox 上的真旋转矩形，第一边仍表示基线方向 |
| OCR 方向 | 左转页（Ccw）整页乱码 | 识别框是轴对齐的，几何上分不出左转/右转；竖直页两个方向都识别，按置信度加权字符数选（Ccw 0.47 vs Cw 0.99），只对旋转页多付一次识别 |
| 表格检测 | 左转样本 4 列表变成 3 列 | OCR 前二值化（ink<140）抹掉了亮度 142 的右边框；网格检测改用未二值化像素，阈值 210，裁剪仍用干净图 |
| 表格 cell | 300 dpi 把 `含` 识成 `合` | 低置信 cell 用 2px 和 5px 两种内缩各识别一次，取置信度高者 |
| 表格 cell | 左转 300 dpi 把 `1` 识成 `L` | 数值列中唯一的字母形 cell（`I/l/L/O/o`）按列上下文还原成数字 |
| 后处理 | `段落。` 的句号被挤到下一行行首并丢失 | OCR 段落末行达到版心宽度、以汉字结尾且同页还有下一段时补 `。`；页末段落不补（可能跨页续写） |
| 后处理 | `全部` 识成 `至部`（置信度 0.96，无法靠阈值） | 通用词典 + 字形混淆表（仅 `至/全`、`合/含`，人工整理的常用二字词）；原 bigram 不在词表且唯一替换命中时才改。`人/入`、`日/目` 等更宽的映射在回归中把 `入口` 改成 `人口`，已移除 |

## 剩余差异

- `tiny-300dpi`：**无**。20 个变体 × text/image/png = 60/60，serve 6/6。
- 150 dpi 的 image 仍全部失败（短标题 `、`），400/600 dpi 的 image 全部失败（表格 `—`→`1`），small@300 为 39/60；这些配置只作为对照保留，不是推荐配置。

无。

## 左侧 90°（Ccw）样本

样本：`/Users/esc/Documents/kylin/_shared/fixtures/postprocess-left-rot-2026-12-21`（3 页）。

| 配置 | text | image | png | serve |
|---|---|---|---|---|
| tiny-dpi300 | PASS | PASS | PASS | PASS（3/3 页） |
| tiny | PASS | PASS | PASS | PASS（3/3 页） |

## 测试

- `cargo test --lib`：512 passed（新增：竖直页 Ccw/Cw 双识别选择、文字层旋转 quad、表格数值列字母修正、词典 bigram 修复、丢失句末 `。`、cell 双内缩重识别）。
- `python3 -m unittest test_strict_compare.py`：8 passed（严格比较器、表格 cell 比较、first-diff）。

## 复现

```sh
cargo build --release
python3 reports/batch-2026-12-21-strict/run_strict.py --tier tiny --ocr-dpi 300   # 推荐配置
python3 reports/batch-2026-12-21-strict/run_strict.py --tier tiny                  # 默认 150 dpi 对照
python3 reports/batch-2026-12-21-strict/run_strict.py --tier tiny --ocr-dpi 400    # 400 dpi 对照
python3 reports/batch-2026-12-21-strict/run_strict.py --tier small --ocr-dpi 300   # small 对照
python3 reports/batch-2026-12-21-strict/run_left_rot.py                            # Ccw 样本
cd reports/batch-2026-12-21-strict && python3 -m unittest -q test_strict_compare
```

