# cell 专用 qppocr 引擎（降 det 输入上限，实验开关，默认关闭）— item 226

- 日期：2026-12-24（任务日期 2026-12-23）
- 工作树：`/Users/esc/orca/workspaces/anydoc/anydoc-cellbatch`
- 分支：`feat/table-cell-batch-0215`
- 基线：`f47f947`；代码 commit `3d5bcdd`
- 性质：实验性性能开关；未升版本、未 push/tag/NAS
- 设备：V10 容器 `kylin-v10`（Kylin V10，glibc 2.31，10 核）；
  P20 `EML-AL00` 本轮未连接（`adb devices` 为空），见 §6

## 0. 结论

1. **trait 钩子与惰性第二 qppocr 引擎已实现，默认关闭。** `LocalOcr` 新增
   `recognize_cell_rgb`（默认转调 `recognize_rgb`），`table.rs` 的 cell 调用改走它；
   `QppOcrEngine` 在首次 cell 调用时按 `ANYDOC_QPPOCR_CELL_SIDE` 惰性构建第二个
   qppocr 引擎，线程/模型/字典与主引擎一致。未设置环境变量时不构建、输出不变。
2. **零差异门禁不通过，默认继续走主引擎。** 135 合同在
   side ∈ {736, 640, 480, 320} 上全部逐字节不同（第一处差异在 13460/15372 字节）；
   170 文件语料 side=320 有 7/170 文件（5 个不同文档）输出不同。因此该能力只保留为
   实验开关，不设为默认。
3. **V10 上降 det 上限确实显著降本，瓶颈是 det 不是 rec。** 135 合同
   `table_ocr` 12.85s（off）→ 9.11s（736）→ 7.77s（640）→ 5.69s（480）→
   3.90s（320）；单 cell 抽样首调用中位 19.4ms → 5.3ms。非空 cell 的 det/rec 中位
   由 18.1/2.2ms 降到 4.9/1.4ms，**det 占绝对主导**。
4. **额外资源远低于门槛。** 第二引擎构建 3.0–3.4ms（≤1s），构建时 RSS +0–11MiB；
   整进程峰值 RSS 最差 +13.1MiB（≤150MB）。MNN 与主引擎基线逐字节不变
   （170/170、含 103 既有两种集合）。
5. **P20 V4 未跑**：没有 side 通过零差异门禁（任务 §5 的前置条件），且本机当前
   `adb devices` 无设备。未构建 glibc223 引擎，未操作 kylin4。

## 1. 实现

### 1.1 trait 与 table 调用

- `src/ocr/engine.rs`
  - `LocalOcr::recognize_cell_rgb(w, h, rgb)`：默认 `self.recognize_rgb(...)`，
    MNN/其它后端因此逐字节不变。
  - `LocalOcr::recognize_cell_rgb_timed(...)`：默认包一层 wall timing；
    `QppOcrEngine` 覆写为返回 qppocr 的 det/rec 拆分。
- `src/ocr/table.rs`
  - cell 识别由 `engine.recognize_rgb(...)` 改为
    `engine.recognize_cell_rgb(...)`。
  - `ANYDOC_CELL_TIMING_SAMPLE=N`（默认关）只为进程内前 N 个 cell 打
    `det/rec` 日志，走同一识别路径、不改变输出。

### 1.2 第二引擎

- `QppOcrEngine` 新增 `cell_engine: OnceLock<Option<qppocr::Engine>>`，并保存
  `tier/paths/threads` 供首次构建。
- 首次 cell 调用时：
  - `ANYDOC_QPPOCR_CELL_SIDE` 未设/≤0/非数字 → 关闭，`None`，走主引擎；
  - 否则 `advanced.det_max_side = side`、`max_side_len = side`、
    `det_limit_side_len = (side*4/5).max(64)`；`threads` 与主引擎一致，模型/字典
    同主引擎。
- 构建失败只 warning 并回退主引擎；成功时记录
  `table: cell OCR engine ready (side=… det_limit=… build=…ms rss=…)`。
- 主引擎的 `ANYDOC_OCR_DET_SIDE` 语义保持不变；新开关与它独立。

### 1.3 测试

- trait 默认实现：spy 后端只覆写 `recognize_rgb`，验证 `recognize_cell_rgb`
  确实转发。
- 配置解析：`parse_cell_side`（unset/空/0/负数/非数字/正常值）与
  `cell_det_limit`（含 64 下限）。
- table 路径：`CellHookOcr` 记录 `recognize_cell_rgb` 调用，2×2 网格恢复必须
  命中该钩子、绝不走 `recognize_rgb`。
- `cargo test --lib`：555 passed / 0 failed。
- `cargo clippy --lib --tests`：仅剩本仓库既有的 3 条 warning（`mod.rs` 的
  `needless_range_loop`/`manual_clamp`、`table.rs` 的 `iter_cloned_collect`），
  新增代码无 warning。

## 2. 135 合同扫参（V10）

输入：`/root/real-corpus-2026-12-22/main/<135 合同>.pdf`（40 页）；
`qppocr + tiny + dpi300 + --timing`，`ANYDOC_CELL_TIMING_SAMPLE=20`。
`off` = 主引擎（det 960 / limit 736）。

| side | det_limit | table_ms | table_ocr_ms | cell 调用 | 抽样单 cell 中位 | 非空 cell det/rec 中位 | 构建 ms | 与 off |
|---|---|---:|---:|---:|---:|---|---:|---|
| off | 736（主） | 16214.98 | 12845.62 | 548 | 19.4 ms | 18.1 / 2.2 ms | — | 基线 |
| 736 | 588 | 11926.57 | 9105.23 | 548 | 14.0 ms | 13.1 / 2.0 ms | 2.8 | 不同 @13460 |
| 640 | 512 | 11116.18 | 7769.08 | 548 | 11.7 ms | 11.0 / 2.0 ms | 2.8 | 不同 @15372 |
| 480 | 384 | 8871.38 | 5693.63 | 548 | 8.7 ms | 7.4 / 1.9 ms | 2.8 | 不同 @15372 |
| 320 | 256 | 7101.97 | 3899.00 | 548 | 5.3 ms | 4.9 / 1.4 ms | 2.7 | 不同 @13460 |

- `cell_ocr` 相对 off：736 −29.1%，640 −39.5%，480 −55.7%，320 −69.6%。
- 20 个抽样中 8 个有 rec（其余为空 cell 的确认读），因此同时给出“全部抽样”和
  “非空子集”两个口径；两种口径都显示 **det 是主瓶颈**，降 det 上限直接砍掉
  主要成本，rec 基本不变。
- 每个 side 只构建一次第二引擎；`table_ms − table_ocr_ms` 为网格检测/恢复等
  非 OCR 部分（off 约 3.37s，320 约 3.20s）。

原始：`raw/v10/sweep/`、`raw/sweep.json`、`raw/sweep-side-*.log|.md`。

## 3. 零差异门禁

### 3.1 四个固定输入（带/不带 `--timing`）

`raw/v10/gate/gate.json`：共 32 个判定，**仅 135 合同的 qppocr 4 项失败，其余 28 项通过**。

| 输入 | qppocr 480/320 | MNN 480/320 |
|---|---|---|
| 135 合同 | **不同**（timing 开/关各 1 处） | 一致 |
| 103 | 一致（落在既有 2 哈希集合） | 一致 |
| 005 | 一致 | 一致 |
| page-text | 一致 | 一致 |

- 103 的既有集合：
  `08455c6e…`、`8bf5b860…`（本轮）以及历史 `62c8a661…`、`f0c45873…`；
  候选只在其中取值，没有新集合。
- 带/不带 `--timing` 对 135 的失败位置相同（13460 / 15372），说明差异来自识别
  本身而非计时输出。

### 3.2 170 文件语料（side=320，两引擎）

| 对比 | 结果 |
|---|---|
| qppocr off vs 320 | **7/170 不同**（5 个不同文档） |
| mnn off vs 320 | **0/170 不同** |
| 新引擎 off vs 旧 cellopt 基线（qppocr） | 0/170 不同 |
| 新引擎 off vs 旧 cellopt 基线（mnn） | 0/170 不同 |

qppocr 320 的 7 处差异：

- `002-formula_mixed.pdf`、`092-formula_mixed.pdf`、`027-formula_mixed.pdf`
  （同一文档的 3 份拷贝）：表格单元 `C 7` 被读成空；
- `123-gov-moa-883-guide.pdf`、`16-gov-moa-883-guide.pdf`（同文档 2 份）：
  表格文本变化，输出 10725 → 10603 字节；
- 135 合同 `main`/`supp` 两份拷贝：63359 → 63303 字节。

先前的“新引擎 off 与旧基线一致”证明：本改动在默认路径上没有引入回归；
所有差异都由 cell 专用引擎本身造成。

原始：`raw/v10/corpus-*/runs.tsv`、`raw/v10/corpus.log`、
`raw/corpus-diff-samples/`。

## 4. 差异样例（135 合同）

同一行 Markdown 表格的前后对比（`off` vs 候选）：

- side=736：
  - `| 楼宇 | 習科 | …` → `| 楼宇 | 者斜 | …`
  - `| 行政 | … | 1 | 0 |` → `| 行政 | … | 4 | 0 |`
  - `| | 5.6 | 5,6行政 | …` → `| | 5, 6 | 5,6行政 | …`
  - `| | 2 | | 二类 | …` → `| | | | 二类 | …`（单元变空）
- side=320：
  - `| 楼宇 | 習科 | …` → `| 楼宇 | 楼层 | …`（这一处反而改对）
  - `| | 2 | | 二类 | …` → `| | 4 | | 二类 | …`
  - 170 语料 `002-formula_mixed.pdf`：`| f | f（x) =x²+1 | C 7 |` →
    `| f | f（x) =x²+1 | |`

结论：降 det 上限既会改坏也会改好个别 cell，无法保证逐字节不变，
不能作为默认。

## 5. 资源与构建

| 指标 | 数值 | 门槛 |
|---|---|---|
| 第二引擎构建耗时（V10） | 3.0–3.4 ms | ≤1s，PASS |
| 构建时 RSS 增量（日志） | +0–11 MiB | — |
| 123 guide 峰值 RSS：off → 320 | 350032 → 363456 KB（+13.1 MiB） | ≤150MB，PASS |
| 135 合同峰值 RSS：off → 320 | 524832 → 520300 KB（−4.4 MiB） | ≤150MB，PASS |
| 引擎二进制 | `7aa496f2…`，max GLIBC 2.28 | — |

135 上 320 的峰值反而略低：更小的 det 输入缓冲抵消了第二引擎权重。

## 6. P20 V4

- 任务 §5 的前置条件是“对通过零差异的 side”才构建 glibc223 引擎并复跑。
  本轮 **没有任何 side 通过**，因此未构建 glibc223 引擎、未启动 kylin4/proot。
- 同时本机 `adb devices` 为空（P20 未连接），也无法执行设备侧步骤。
- 因此 P20 的 `table_ms`/`table_ocr_ms`、wall、RSS、哈希本轮无数据；
  V10 的相对收益与 det/rec 拆分见 §2。

## 7. 决策

- **默认：关闭。** 不设置 `ANYDOC_QPPOCR_CELL_SIDE` 时行为与 `f47f947` 完全一致
  （135 合同及 170 语料逐字节相同）。
- 需要实验时：`ANYDOC_QPPOCR_CELL_SIDE=480`（或 320）开启第二引擎；
  320 最快但差异最大，480 在 V10 上约省 56% cell OCR 时间。
- 若后续要把它变成默认，需要放宽门禁（接受部分 cell 文本变化）或引入
  “只对某类 cell 使用小 det”的判据；当前证据不支持按 side 全局默认。
- 后续优化方向仍是 det：非空 cell 的 det 占 18.1/20.3ms，rec 仅 2.2ms。

## 8. 复现

```sh
# 构建（V10 容器；sysroot 复用 /tmp/anydoc-g28/sysroot-arm64）
cd /root/anydoc-celleng-src
MNN_LIB_DIR=/opt/librapture/engine MNN_INCLUDE_DIR=/root/bench-mnn/include \
  TOOLCHAIN=stable scripts/build-glibc-dynamic.sh --arch arm64 \
  --out /root/engines/engine-0.2.15-celleng \
  --pdfium /root/engines/engine-0.2.15-cellopt/lib/libpdfium.so \
  --models /root/engines/engine-0.2.15-cellopt/models \
  --build-id 0.2.15-celleng --commit 3d5bcdd --copy-all-models \
  --features mnn --bridge-manifest mnn-bridge/Cargo.toml \
  --extra-lib /root/engines/engine-0.2.15-cellopt/lib/libMNN.so

# 135 扫参 / 四固定输入门禁 / 170 语料
python3 raw/run_sweep.py  --contract "$(head -1 /root/celleng-v10/contract.txt)" \
  --sides off,736,640,480,320 --out /root/celleng-v10/sweep
python3 raw/run_gate.py   --contract "$(head -1 /root/celleng-v10/contract.txt)" \
  --sides 480,320 --out /root/celleng-v10/gate
python3 raw/run_corpus.py --engine qppocr --side off --out /root/celleng-v10/corpus-off-q
python3 raw/run_corpus.py --engine qppocr --side 320 --out /root/celleng-v10/corpus-320-q
python3 raw/compare_corpus.py corpus-off-q/runs.tsv corpus-320-q/runs.tsv
```

## 9. 产物

- 报告：本文件；证据目录
  `/Users/esc/Documents/kylin/_shared/workspace-evidence/anydoc-cell-engine-2026-12-23/`
  （`raw/` 内为脚本、每档输出哈希/差异、逐页 timing、runs.tsv、engine-commit）。
- 代码：`3d5bcdd feat(ocr): add opt-in cell-only qppocr engine (default off)`。
- 未 push、未 tag、未上传 NAS、未升版本；结束时已执行 `docker stop kylin-v10`。
- 构建元数据 `engine-commit.txt` 的 `source_commit` 是构建时的占位标记
  `f47f947-celleng`；构建所用源码与代码 commit `3d5bcdd` 相同（构建后未再改源码）。
