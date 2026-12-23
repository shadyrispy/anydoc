# 表格 cell 条件式第二 inset + timings 口径（item 226）

- 日期：2026-12-24（任务日期 2026-12-23）
- 工作树：`/Users/esc/orca/workspaces/anydoc/anydoc-cellbatch`
- 分支：`feat/table-cell-batch-0215`，基线 `c715660`
- 性质：性能/计时改动；未升版本、未 push/tag/NAS
- 设备：V10 容器 `kylin-v10`（Kylin V10，glibc 2.31，10 核）；
  P20 `EML-AL00` / Kylin 4.0.2（proot，glibc 2.23，8 核）

## 0. 结论

1. **条件式第二 inset 已实现，但默认关闭。** 新代码在 `inset 2` 命中且置信度达到
   `ANYDOC_TABLE_CELL_INSET_CONF` 时跳过 `inset 5`；未设置该环境变量时保持原来的
   两次 inset。原因是所有候选阈值都改变了 135 合同输出，未通过“逐字节不变”硬门禁
   （下表与后续 §2.3 MNN 表同一批连续运行，§4 的默认值来自另一轮复测）：

   | 阈值 | qppocr cell 调用 | qppocr cell engine | qppocr 表格重建 | qppocr 进程 wall | 135 输出 |
   |---:|---:|---:|---:|---:|---|
   | 关闭（默认） | 548 | 12.81s | 15.47s | 24.91s | 基准 |
   | 0.90 | 459 | 10.14s | 13.07s | 22.56s | **变化** |
   | 0.95 | 466 | 10.40s | 13.21s | 22.72s | **变化** |
   | 0.98 | 474 | 10.57s | 13.54s | 23.14s | **变化** |
   | 0.99 | 481 | 10.86s | 13.75s | 23.27s | **变化** |
   | 0.995 | 492 | 11.28s | 14.34s | 23.99s | **变化**（长度也变） |
   | 0.999 | 509 | 11.84s | 14.73s | 24.37s | **变化**（长度也变） |

   MNN 同样失败：0.90 把 cell 调用从 562 降到 464、cell engine 从 3.10s 降到
   2.24s，但输出长度从 62938 变为 62939；0.95/0.98 也为 62941。
   变化不是单个坏 cell 的偶然现象，而是 `inset 5` 在相当一部分 cell 上给出更高置信度
   的不同字形；只看 `inset 2` 的置信度无法预判。

2. **timings 口径已落地。** `timings_ms` 新增
   `table_ms`、`recover_ms`、`table_ocr_ms`、`recover_ocr_ms`；原有键不变，
   `ocr` 仍是主 OCR 引擎调用，`total = ocr + post`。V10 135 合同 qppocr：
   `pre+det+rec = 4065.4ms ≈ ocr 4097.4ms`（99.2%）；表格重建 15.87s，
   其中 cell engine 12.87s；recovery 0.55s，其中 row engine 0.33s。

3. **默认行为零输出差异。** V10 170 文件语料，两引擎各跑一遍 baseline 与 cellopt
   默认配置：169 个文件哈希完全一致；唯一不同的 `103-nuaa_tupian.pdf` 在
   baseline 自己身上就有两种稳定输出（5 次运行 qppocr 2/3 分布、MNN 3/2 分布），
   cellopt 给出同一组两种输出，未引入新结果。

4. **P20 V4 默认路径与 baseline 相同**（条件跳过未启用）。135 合同两引擎各跑
   2 次：MNN 183.2 / 180.9s（baseline / cellopt 热运行），qppocr 同热窗口
   267.3 / 265.7s；调用数分别 562、548，未偷偷改默认。

## 1. 实现

### 1.1 条件式第二 inset

`src/ocr/table.rs`：

- `inset 2` 识别结果非空且置信度 `>= ANYDOC_TABLE_CELL_INSET_CONF` 时，
  跳过 `inset 5`；否则照旧跑 `inset 5` 并按置信度取更优。
- 环境变量未设置、空值或非法值 → **关闭**（两次 inset，旧行为）。
- `off` / `false` / `no` / `0` → 关闭。
- `0..=1` 的数字 → 启用该置信度阈值（`0.95` 为建议值）。
- 每次表格恢复只解析一次环境变量，不给逐 cell 热路径加 `env::var`。

新增测试：阈值解析、跳过条件（首读非空、置信度边界、非首 inset、关闭态）。

### 1.2 timings

`src/ocr/timing.rs` 的 `StageTimings` 新增四个 additive 字段：

- `table_ms`：表格重建段总 wall，含其嵌套引擎调用；
- `table_ocr_ms`：表格重建段内 `recognize_rgb` 的 wall；
- `recover_ms`：漏行恢复段总 wall；
- `recover_ocr_ms`：漏行恢复段内 `recognize_rgb` 的 wall。

`ocr` / `total` / `preprocess` / `det` / `rec` / `post` 语义不变。方向重试的
`StageTimings::merged` 会一并累加这四个字段。CLI `--timing` 的 `describe()`
仅在存在表格/恢复耗时时追加 `table=… table_ocr=… recover=… recover_ocr=…`；
serve 的 `timings_ms` 始终包含这四个键（0 也输出）。

## 2. V10 零差异验证

### 2.1 核心四文件

同一 cellopt 二进制默认配置（关闭条件跳过）对 `135 合同 / 103 / 005 / page-text`
与 phasetrace baseline 对比，Markdown 哈希全部一致；带/不带 `--timing` 也一致。
103 的单次结果可能落在其两种既有输出之一，见 2.3。

### 2.2 170 文件语料

`/root/real-corpus-2026-12-22`（main 140 + supp 30），
`--ocr-tier tiny --ocr-dpi 300`，baseline 与 cellopt 默认配置：

| 引擎 | 文件 | 相同 | 差异 |
|---|---:|---:|---|
| qppocr | 170 | 169 | 103 |
| MNN | 170 | 169 | 103 |

`103-nuaa_tupian.pdf` 的两种输出在两个二进制上都出现，哈希集合完全相同：

- qppocr：`8bf5b860…` / `08455c6e…`（baseline 5 次 2/3，cellopt 5 次 1/4）；
- MNN：`62c8a661…` / `f0c45873…`（baseline 5 次 3/2，cellopt 5 次 3/2）。

因此该文件不是本次改动引入的差异；它是既有的段落切分非确定性。

### 2.3 阈值矩阵

135 合同（40 页），同一 cellopt 二进制，只改
`ANYDOC_TABLE_CELL_INSET_CONF`。qppocr 表见 §0；MNN：

| 阈值 | MNN cell 调用 | MNN cell engine | MNN 表格重建 | MNN 进程 wall | 135 输出 |
|---:|---:|---:|---:|---:|---|
| 关闭（默认） | 562 | 3.10s | 6.40s | 15.66s | 基准（62938B） |
| 0.90 | 464 | 2.24s | 4.95s | 14.10s | **变化**（62939B） |
| 0.95 | 470 | 2.09s | 5.39s | 14.71s | **变化**（62941B） |
| 0.98 | 473 | 2.04s | 5.32s | 14.61s | **变化**（62941B） |

阈值不是单调可靠：0.98 的调用数比 0.95 多但耗时略低，属于 run-to-run 噪声；
所有档位都改变输出，故没有“零差异且最快”的档位可选。

另试过几种更保守的跳过条件，仍未通过：

- 全边框无墨（只在 crop 四边均无深色像素时跳过）：135 只少 6 次调用（548→542），
  输出仍变；
- 只检查上下边框：少 7 次（548→541），输出仍变；
- 先跑 `inset 5` 再条件跑 `inset 2`：491 次调用，输出仍变；
- 只跑 `inset 5`：336 次调用、7.82s cell engine，输出仍变。

这些实验代码已回退，未进入交付。

## 3. P20 V4（135 合同）

引擎：

- `engine-0.2.15-cellopt-glibc223`：`max GLIBC 2.18`，features=mnn，
  bridge/MNN/pdfium/models 复用 `engine-0.2.15-phasetrace-glibc223`（源码未变）。
- baseline：`engine-0.2.15-phasetrace-glibc223`。
- 配置：`--ocr-tier tiny --ocr-dpi 300 --timing`；MNN 固定 `--mnn-engines 1`
  （与 item 224 基线口径一致），qppocr 默认。

| 项目 | qppocr baseline | qppocr cellopt | MNN baseline | MNN cellopt |
|---|---:|---:|---:|---:|
| 进程 wall | 245.3s / 267.3s | 256.3s / 265.7s | 183.2s | 183.8s / 180.9s |
| 识别总 wall | 225.7s / 246.5s | 235.0s / 245.0s | 163.1s | 163.6s / 162.2s |
| 主 OCR `ocr` | 47.4s / 52.4s | 50.1s / 52.1s | 76.3s | 76.4s / 76.1s |
| 表格重建 | 152.48s* | 155.20s / 160.60s | 58.44s* | 59.34s / 58.65s |
| 其中 cell engine | 138.78s* | 141.23s / 145.17s | 44.43s* | 45.45s / 45.06s |
| recovery | 5.48s* | 5.47s / 5.76s | 3.33s* | 3.56s / 3.37s |
| 其中 row engine | 4.23s* | 4.20s / 4.32s | 2.10s* | 2.31s / 2.13s |
| cell 调用 | 548 | 548 / 548 | 562 | 562 / 562 |

\* baseline 的表格/recovery 分项来自同一引擎的 item 224 测量（当时尚未有
`table_*`/`recover_*` 字段）；baseline 本轮只复测了进程 wall、主 `ocr` 和调用数。
两次 cellopt qppocr 运行分别 256.3s、265.7s，逐次变慢；两次 baseline qppocr
也分别 245.3s、267.3s，同样变慢（电池温度 35→38°C）。同一热窗口内的配对是
baseline 267.3s vs cellopt 265.7s（−0.6%）、识别 246.5s vs 245.0s（−0.6%）、
主 `ocr` 52.4s vs 52.1s（−0.6%）；两次调用数都 548，默认路径没有跳过任何 cell。
MNN 两次 183.8s、180.9s，与 baseline 183.2s 重合。为避免把热漂移误写成优化
收益/回退，这一节只给原始样本，不给“加速百分比”。

条件跳过默认关闭，所以 cellopt 与 baseline 的输出哈希相同：
qppocr `f7c8dcf4…`，MNN `9fbc9308…`。两引擎的表格重建/cell engine 差异属于
proot 设备运行噪声，不是本次优化带来的收益；本次未在 P20 上启用会改变输出的阈值。

## 4. timings 对账（V10 135 合同）

| 项目 | qppocr | MNN |
|---|---:|---:|
| 主 OCR `ocr` | 4.10s | 3.89s |
| `pre+det+rec` | 4.07s | 20.16s |
| `table_ms` | 15.87s | 6.14s |
| `table_ocr_ms` | 12.87s | 3.00s |
| `recover_ms` | 0.55s | 0.39s |
| `recover_ocr_ms` | 0.33s | 0.17s |
| `ocr + table + recover` | 20.52s | 10.42s |
| 进程 wall | 25.51s | 15.40s |
| 表格非 OCR 开销 | 3.01s | 3.14s |
| recovery 非 OCR 开销 | 0.22s | 0.22s |

- qppocr 的 `pre+det+rec = 4065.4ms` 与 `ocr = 4097.4ms` 相差 32ms（0.8%），
  仍符合“主 ocr 是 pre+det+rec 之和”的口径。
- MNN 的 `pre+det+rec` 是 bridge 内部累计线程时间，不是 wall；它本来就可能大于
  `ocr`（本轮 20.16s vs 3.89s），这是既有 bridge 口径，不是本次改动。
- `table_ms`/`recover_ms` 是段 wall，`*_ocr_ms` 是其中的嵌套引擎 wall，前者包含后者。

## 5. 交付

- 代码：`src/ocr/table.rs`、`src/ocr/mod.rs`、`src/ocr/timing.rs`
- 引擎：
  - V10 `/root/engines/engine-0.2.15-cellopt/`（GLIBC ≤2.28）
  - V4 `/root/engines/engine-0.2.15-cellopt-glibc223/`（GLIBC ≤2.18）
- 证据：`/Users/esc/Documents/kylin/_shared/workspace-evidence/anydoc-table-cell-opt-2026-12-23/`
  - `raw/core-qppocr/`、`raw/core-qppocr-high/`、`raw/core-mnn-threshold/`：阈值矩阵
  - `raw/corpus-{base,cell}-{qppocr,mnn}/runs.tsv`、`raw/corpus-*-compare.txt`：170 文件
  - `raw/nondet/`：103 两种输出的 5 次分布
  - `raw/final-core-*`、`raw/base-core-*`、`raw/notiming/`：核心四文件与 timing 门禁
  - `raw/serve-timings.jsonl`：serve `ocr_page` 的 `timings_ms` 实例
  - `raw/p20-cellopt-runs/`：P20 135 合同的 baseline/cellopt 两引擎日志与产物
  - `raw/run_matrix.py`、`raw/run_corpus.py`、`raw/compare_corpus.py`、`raw/p20-cellopt-run.sh`
- 测试：`cargo test --lib` 551 passed；`cargo clippy --lib` 无本次新增 warning；
  V10/V4 构建最高 GLIBC 分别为 2.28/2.18。

复现：

```sh
# V10 阈值矩阵（135 合同）
python3 raw/run_matrix.py --engine qppocr \
  --inputs /root/real-corpus-2026-12-22/main/<135>.pdf \
  --thresholds off 0.90 0.95 0.98 --out /tmp/core-qppocr

# V10 170 文件
python3 raw/run_corpus.py --root base --engine qppocr --out /tmp/base
python3 raw/run_corpus.py --root cellopt --engine qppocr --out /tmp/cell
python3 raw/compare_corpus.py /tmp/base/runs.tsv /tmp/cell/runs.tsv
```

## 6. 限制与后续

- 条件跳过本轮**未采用为默认**：所有可调阈值都有 135 合同输出差异。若后续接受
  “只在部分 cell 上回退”或能证明某些 cell 类型（如单行数字）的 `inset 5` 永不改写，
  可再按 cell 特征细分，而不是只看置信度。
- 单行 cell 的 rec-only 快路径未落地：MNN 可用 `recognize_regions_rgb`，qppocr 需要
  vendor/fork，且本轮时间已用于硬门禁验证；默认关闭的前提下不影响交付。
- P20 只开 `kylin4` 跑测；结束后已退出 proot、删除锁、恢复 `svc power stayon`。
