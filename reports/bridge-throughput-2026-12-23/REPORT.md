# bridge 吞吐优化：短行规划复用与渲染重叠 — 2026-12-23

## 结论

发布包在 `kylin-v10` 的 300dpi 硬门禁全部达标，150dpi 同步改善：

| 语料 | 300dpi 门禁 | 修复前（69be36f 发布包） | 修复后 | 结果 |
|---|---:|---:|---:|---|
| `main/005-multipage.pdf` | ≤1000 ms | 1070 ms | **670 ms** | PASS |
| `main/103-nuaa_tupian.pdf` | ≤6800 ms | 7480 ms | **5350 ms** | PASS |

| 语料 | 150dpi 修复前 | 150dpi 修复后 |
|---|---:|---:|
| `main/005-multipage.pdf` | 570 ms | **480 ms** |
| `main/103-nuaa_tupian.pdf` | 5490 ms | **4760 ms** |

上表均为同一参数、同一容器、连续 3 次测量的中位数。修复后 005/103 在
300/150dpi 的 Markdown 与 69be36f 发布包逐字节一致。

## 改动

### 1. 识别规划只做一次裁剪（`third_party/ocr-rs`）

`f012301` 为了匹配串行路径的 padding，先由 `recognition_pad_widths` 对每行
裁一次求宽度，随后并行的每个识别引擎又裁一次。`d06d8d1` 的短行归一化让
这两次裁剪都带上逐像素扫描，成为每页固定开销。

现在 `RecModel::recognition_plan` 生成一次页面计划：

- 宽高比 ≥ `SHORT_LINE_MAX_RATIO` 的长行只由 `crop_text_box_dimensions`
  计算几何尺寸，不再为了求 bucket 宽度做整行透视裁剪；
- 短行仍执行完整的 `crop_text_box` + `normalize_short_line_crop`，结果保存在
  计划里；
- 计划行在 rayon 线程池中并行生成，串行识别和行并行识别都复用同一份 crop，
  不再重复裁剪；
- 每个 batch 仍按原串行 bucket 的 `max_width` 打包，因此 8eng/1eng 输出不变。

`crop_text_box_dimensions` 与 `crop_text_box` 共用同一套原始尺寸/旋转判定，
并新增尺寸一致性单测。

### 2. PDF 渲染与 OCR 重叠（`src/ocr/pdf.rs`）

页面仍逐页按同一顺序识别、过滤、合并，但非 `--timing` 路径增加了一个
producer/consumer：

- 主线程用 pdfium 渲染下一页；
- 工作线程对上一页调用原来的 `recognize_page_upright[_rendered]`；
- 队列容量为 1，结果按页号归位，最多同时持有两页像素；
- 单核环境自动关闭；`--timing` 保持原来的串行路径，避免破坏分阶段计时。

识别调用、页序、native line 合并和置信度过滤均未改变。

### 3. det 膨胀与前向次数

- `353583e` 的 2×2 max dilation 只在 `detect_fast` 的 mask 后处理中调用一次，
  没有发现重复膨胀。
- 默认识别路径没有对同一 crop 做两次前向；旋转恢复模式只对旋转后的页面
  重新检测/识别，不复用旧 crop，也不构成同 crop 重复前向。

## 验证

- `mac-env cargo test --lib`：**539 passed, 0 failed**。
- ocr-rs（`--features mnn-dynamic`）：**112 passed, 0 failed**。
- `scripts/check-mnn-parity.sh` 20 个变体：**40/40 ok**，8eng 与 1eng
  逐字节一致，PDF 首页与 PNG 一致。
- strict（tiny/300dpi）：
  - MNN：**60/60 entries，serve 6/6，left-rot 3/3**；
  - QPPOCR：**60/60 entries，serve 6/6，left-rot 3/3**。
- 170 文件真实语料：**44/44 既有回归 fixed，still 0**。
- 005/103 在 300/150dpi 的输出与 69be36f 发布包 byte-for-byte 相同。

## 速度拆分与风险

- 仅修 bridge 重复裁剪时约 005 0.96s / 103 6.87s；渲染重叠进一步降到
  0.67s / 5.35s。渲染自身约 1.9s（103），此前完全串行。
- 渲染重叠多用一个工作线程和一页排队缓冲；内存上限约为两页 RGB
  （300dpi A4 约 27 MiB/页），单核时自动回退串行。
- 观察到一个与本次改动无关的现象：69be36f 发布包自身在 103 上连续运行时
  会出现一次输出差异（行合并位置不同），后续运行稳定；候选包连续运行输出
  一致。该现象未归因，发布时不应把单次 103 diff 当作候选包回归。
- 本次只在 `kylin-v10` aarch64 上验证；未 push、未 tag、未更新 NAS。

## 测试包

- 源码：本工作区本次提交。
- 容器构建：`/root/bt-pkg-release`，`source_commit` 为
  `59b64ee6b3ad566d8240f795ec20553be026802b`，glibc 上限 2.28。
