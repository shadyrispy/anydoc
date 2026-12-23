# anydoc MNN rec / 低核优化（item 220，2026-12-23）

分支：`feat/mnn-reccopy-0215`（基于 `feat/mnn-preprocess-opt-0215` / `3d64607`）  
工作树：`/Users/esc/orca/workspaces/anydoc/anydoc-reccopy`（改动未提交）  
引擎：`/root/engines/engine-0.2.15-reccopy/`（`source_commit=3d64607-dirty`，GLIBC 最高 2.28）  
基线引擎：`/root/engines/engine-0.2.15-preprocess-opt/`（`a34163b`）

## 1. 结论

本次只改了推理 I/O、动态 shape 缓存、低核线程默认值和 batch 合并；没有升版本、
没有改模型/量化/阈值/识别后处理，没有 push/tag/NAS。

**目标达成情况：**

| 判据 | 基线 | 本次 | 目标 | 结果 |
|---|---:|---:|---:|---|
| 1 核 103 | 21.17s | 20.58 / 20.67s | ≤18s | **未达标** |
| 2 核 103 | 11.18s | 10.87 / 10.97 / 11.05s | ≤9.5s | **未达标** |
| 1 核 page-text | 0.239s | 0.22 / 0.23s | ≤0.20s | **未达标（差 20-30ms）** |
| 10 核 170 文件总时长 | 47.2s | **44.71s**（同机基线 46.84s） | ≤47s | **PASS** |
| 10 核 005 / 103 / page-text | 0.63 / 5.30 / 0.07s | 0.63-0.65 / 5.14-5.23 / 0.06s | 不回退 ±3% | **PASS** |
| 峰值 RSS（103，10 核） | 613MB | 631-668MB | ≤+10% | **PASS（最差 +8.9%）** |
| 输出一致性 | — | 165/166 逐字节一致；103 为既有另一种变体 | 005/page-text 不变；103 允许两变体 | **PASS** |
| 阶段计时（1 核） | — | pre+det+rec vs ocr 差 0.27% | <10% | **PASS** |
| 测试 | — | anydoc 551、ocr-rs 114、bridge 2 全过 | 通过 | **PASS** |

低核目标没有达到。原因是可归因的结构性开销总共只有约 0.4-0.5s，而 1 核 103 的
`rec` 计算本身占 OCR 的 84.5%（15.37s / 18.18s）。在不改模型、量化、精度、DPI
和后处理的前提下，本次没有找到能再降 13-15% rec 计算且保持逐字节输出的办法。
唯一能到 8.6s 的旋钮是 MNN `Power_High`，但它会把线程亲和性扩到 `taskset` 之外
（`taskset -c 0` 实测 CPU 275%），属于破坏低核口径，已拒绝、默认不启用。

## 2. 改动

### A. 推理 I/O 零拷贝（默认开）

`third_party/ocr-rs/cpp/src/mnn_wrapper.cpp` 新增：

- `mnnr_run_dynamic_begin/end`：CPU 后端输入/输出 tensor 是 CAFFE host buffer 时，
  Rust 直接写入输入 tensor、直接读取输出 tensor；非 host/C4 时自动回退到内部
  scratch，调用方不需要第二套路径。
- det 和 rec 的 `run_dynamic` 调用点改为 `run_dynamic_inplace`；CTC/后处理直接读
  输出 view，不再生成 `ArrayD`/Rust `Vec`。`OCR_RS_MNN_IO_ZEROCOPY=0` 恢复旧路径。
- 旧 `mnnr_run_inference_dynamic` 保留，供 test/回退使用。

**A/B（1 核，默认参数，2 次）：**

| 文件 | 旧拷贝路径 | 零拷贝 | 变化 | 峰值 RSS |
|---|---:|---:|---:|---:|
| 103 | 21.24 / 21.25s | 20.53 / 20.62s | **-3.2%** | 343.1 → 268.6MB（**-21.7%**） |
| page-text | 0.23 / 0.23s | 0.22 / 0.22s | **-4.3%** | 119.7 → 93.3MB（**-22.1%**） |

**拷贝量（103，1 核）：** 旧路径每批做“Rust→host tensor”一次 + `copyFromHostTensor`
一次，输出再 `copyToHostTensor` + `memcpy`。本次 profile 的 400 次动态调用合计：

- `resizeTensor+resizeSession`：39.0ms（0.098ms/次）
- 输入拷贝：31.2ms
- 输出拷贝：**277.7ms**

按 494 个 batch 外推约 `resize 48ms + copy_in 39ms + copy_out 343ms`。实际 1 核 103
的 A/B 收益 0.67s，包含少一次 Vec 分配/释放和峰值 RSS 下降。

### B. 动态 shape 缓存（默认开）

`ensure_dynamic_shape` 只在 shape 变化时 `resizeTensor+resizeSession`；相同 shape
直接复用。`OCR_RS_MNN_RESIZE_CACHE=0` 可关闭。

实测这与任务里的假设不同：**resizeSession 不是大头**。1 核 103 的 rec 引擎 profile
到 319 次 resize、7 次 shape skip；单次约 0.1ms，全部 resize 约 40ms。保留缓存是
低风险清理，但收益 <1%。

### C. 低核线程 / 引擎

- wrapper 里 `thread_count<=0` 从固定 4 改为 `min(available_cpus, 4)`；1/2/4/10 核
  对应的每引擎线程数为 1/2/4/4，引擎数仍为 `min(cores, 8)`（1/2/4/8）。
- 全局推理锁保留。并行 rec 引擎本来就是 `thread_count=1`、已经跳过锁；去掉锁
  （`OCR_RS_MNN_NO_GLOBAL_LOCK=1`）实测 1 核 20.59s、2 核 11.05s（不变），
  10 核 5.09s（-0.8%），收益不足且会失去对 MNN 线程池耗尽的保护。

**线程 A/B（1 核 / 2 核 103）：**

| 配置 | 1 核 | 2 核 |
|---|---:|---:|
| 自动（本次默认） | 20.69s | 10.95s |
| `--threads 4`（旧默认） | 20.83s | 10.99s |

### D. 同宽 batch 合并（默认开）

串行 plan 里把已经共享同一 `max_width` 的 batch 合并到最多 8 行（主要是 103 的
211/212 窄行）。canvas 宽度和补零完全不变，只改变 batch 维。
`OCR_RS_MNN_MERGE_SAME_WIDTH=0` 可关闭。

1 核 103：关闭 20.76 / 20.78s，开启 20.70 / 20.74s（约 -0.3%），输出 sha 不变。

### 已尝试但未采用

1. **每 batch 固定 B=8 并按桶宽重排（2 核）**：把每引擎分配的 row 按同宽合并后
   再推理。实测 2 核 103 从 10.95s 变成 **11.92s**，rec elapsed 从 14.28s 涨到
   15.19s。MNN 单线程下 B=1 的逐行 kernel 反而更高效，且合批后 LPT 负载粒度变粗。
   回退为默认关闭，最终代码未启用。
2. **桶内按宽度排序再切 batch**：1 核 103 可到 19.64s（-3.9%），但输出变为第三种
   逐行分组变体 `efa13850…`（基线只有 `f0c45873…` / `62c8a661…`），违反输出判据，
   已删除。
3. **MNN `Power_High`**：1 核 `taskset -c 0` 跑出 8.57-9.13s，但 `/usr/bin/time`
   显示 CPU **275%**，MNN 把线程亲和性扩到了 affinity mask 之外；2 核 9.55-9.64s
   同样是约 2.75 核。该结果不能计入 1/2 核口径，且 10 核反而从 5.13s 掉到 5.41s，
   默认不启用。
4. **`Precision_Low` / `Memory_High`**：1 核 103 分别 20.53s / 20.58s，无收益；
   `Precision_Low` 输出仍落在允许变体，但没有保留。
5. **整页 RGB 借用（D）**：未做。bridge 仍 `to_vec()` 拷贝页缓冲；按 103 的
   37 页、约 10MB/页估算，这块上限只有几十毫秒，优先级低于 rec。

## 3. 速度矩阵（冷 1 + 热 2，默认参数）

`taskset -c 0..N-1`，`--ocr-tier tiny --ocr-dpi 300`，未显式传 `--threads`：

| 核数 | 文件 | 冷 | 热 1 | 热 2 | 峰值 RSS |
|---:|---|---:|---:|---:|---:|
| 1 | 005 | 2.00 | 2.02 | — | 191MB |
| 1 | 103 | 20.58 | 20.67 | — | 271MB |
| 1 | page-text | 0.23 | 0.22 | — | 95MB |
| 2 | 005 | 1.12 | 1.12 | 1.11 | 295MB |
| 2 | 103 | 10.97 | 10.87 | 11.05 | 448-464MB |
| 2 | page-text | 0.11 | 0.11 | 0.11 | 84MB |
| 4 | 005 | 0.71 | 0.68 | 0.68 | 340MB |
| 4 | 103 | 6.86 | 6.50 | 6.29 | 515-553MB |
| 4 | page-text | 0.07 | 0.07 | 0.08 | 111MB |
| 10 | 005 | 0.65 | 0.63 | 0.65 | 423-427MB |
| 10 | 103 | 5.14 | 5.23 | 5.23 | 631-668MB |
| 10 | page-text | 0.06 | 0.06 | 0.06 | 165MB |

低核热跑仍有约 2-5% 的机器噪声，1 核 103 在 20.58-20.87s 之间。

## 4. 10 核全语料

同一台机器、同一批 170 个文件（140 main + 30 supp），逐文件 `/usr/bin/time` 求和：

| 引擎 | 可跑/失败 | 总时长 |
|---|---:|---:|
| 本次 `engine-0.2.15-reccopy` | 166 / 4 | **44.71s** |
| 基线 `engine-0.2.15-preprocess-opt` | 166 / 4 | 46.84s |
| Owner 记录基线 | 166 | 47.2s |

4 个失败文件是既有的 `000-corrupt.pdf`、`001-encrypted.pdf`、`089-corrupt.pdf`、
`091-encrypted.pdf`，两版行为一致。

10 核 103 本次 5.14-5.23s（基线 5.27-5.30s），005 0.63-0.65s（基线 0.67s），
page-text 0.06s（基线 0.07s），无回退。

## 5. 输出一致性

对 170 个文件跑改前/改后两套引擎并比较 `.md` sha256：

- **165/166 个可跑文件逐字节一致**。
- `103-nuaa_tupian.pdf.md`：本次 `f0c45873…`，基线 `62c8a661…`；两者都是
  0.2.14 基线上已有的逐行分组变体。去掉换行/空格后文本一致。
- 005：`bb4a6ff9…` 两版一致。
- page-text：`9e32e2de…` 两版一致。
- 抽查覆盖表格、多图、OFD（例如 007-real_table、008-text.ofd、image.ofd 等），
  全部一致。

完整逐文件哈希：`raw/output-hashes.tsv`。

## 6. RSS

10 核、单次：

| 文件 | 基线 | 本次 | 变化 |
|---|---:|---:|---:|
| 103 | 613MB | 631-668MB | +2.9% ~ **+8.9%** |
| 005 | 461MB | 418-427MB | -7% ~ -9% |
| page-text | 198MB | 165MB | -17% |

1 核 103 的零拷贝 A/B：343MB → 269MB（-21.7%）。103 的 10 核峰值涨幅来自
8 个 rec 引擎同时存在，最差 +8.9%，仍在 ≤10% 内。

## 7. 阶段计时

1 核 103、37 页：

- `sum(pre)=843.5ms`、`sum(det)=1920.2ms`、`sum(rec)=15369.4ms`、
  `sum(ocr)=18183.1ms`；`pre+det+rec` 与 `ocr` 差 **0.27%**。
- page-text：3.73 + 28.12 + 180.17 = 212.02ms vs ocr 212.10ms（0.04%）。

10 核下逐页 `rec` 会跨页重叠（page 2 rec 934ms vs ocr 171ms），因此逐页相加
必然大于 `ocr`。基线引擎在同一路径上也是同样形态（page 2 rec 983ms vs ocr 175ms），
不是本次引入的计时泄漏。串行/低核口径满足 <10%。

## 8. 测试与 clippy

- `cargo test --lib --features mnn`：**551 passed**。
- `cargo test --manifest-path third_party/ocr-rs/Cargo.toml --features mnn-dynamic`：
  **114 passed**。
- `cargo test --manifest-path mnn-bridge/Cargo.toml`：**2 passed**。
- clippy：本机 `cargo clippy` 完成；anydoc 14 条、ocr-rs 7 条均为既有告警
  （`src/ocr/mod.rs` needless_range_loop、`crop.rs`/`preprocess.rs` 等），
  本次改动的 `rec.rs`/`det.rs`/`mnn/mod.rs`/wrapper 没有新增告警。
  `-D warnings` 会因这些既有告警失败；按“不修无关问题”的约束未处理。

## 9. 产物与回滚

产物：

```
/root/engines/engine-0.2.15-reccopy/
  bin/anydoc                     sha256 6b6aea347a5c214c75f92d59230b687bad15e407cb11ff317fd4ba676f408d08
  lib/libanydoc_mnn.so           sha256 fa3a04ec5cbf6521e5e1ba90ab646de8f3f5573b172565f661a6fe409f2e6dd1
  lib/libMNN.so                  sha256 0466413368764ce65460c60ebb92a5a12da5b931e5d74d773455c4f194bbe32f
  models/                        tiny/small .mnn + dict（未改）
```

`readelf` 自检最高 GLIBC 符号 2.28。构建时容器里的 `1.98.0` toolchain manifest
损坏，使用容器 `stable`（rustc 1.100.1）；仍通过 buster sysroot + gcc 包装器链接，
GLIBC 上限未变。

回滚开关：

- `OCR_RS_MNN_IO_ZEROCOPY=0`：恢复输入 host tensor 双拷贝 + 输出 Vec 拷贝。
- `OCR_RS_MNN_RESIZE_CACHE=0`：每次动态调用都 resize。
- `OCR_RS_MNN_MERGE_SAME_WIDTH=0`：不合并同宽 batch。
- `--threads 4`：恢复旧的每引擎 4 线程默认。
- 全局锁未改；`OCR_RS_MNN_NO_GLOBAL_LOCK=1` 仅作为 A/B 诊断存在。

## 10. 未达标项与后续建议

1. **1 核 103 ≤18s、2 核 ≤9.5s 未达标。** 本次能安全消掉的拷贝/resize/锁开销
   合计约 0.4-0.5s，而 rec 计算占 1 核 OCR 的 84.5%。同宽合批、桶内排序、
   固定 B=8 都试过：前两者无法在保持输出的同时再降 13-15%，排序会新增变体。
2. **1 核 page-text ≤0.20s 差 20-30ms。** 单页只有一次 det + 6 次 rec forward；
   零拷贝已经把 0.23 降到 0.22，剩余差距需要模型/kernel 级提速。
3. 建议下一步在“不改变输出”的边界内评估：
   - MNN 侧对 rec 模型做 **同精度图优化/固定 shape session cache**（需要 MNN 源码
     或 session 级 API），而不是继续抠 memcpy；
   - 用真实 1/2 核机器验证 `Power_High` 是否仍越过 `taskset`（本容器会被越过，
     不能作为低核证据）；
   - det 多页合批（本次未做，需重排跨页流水线，可能影响流式延迟）。

## 11. 原始证据

- `raw/bench-final-v2/matrix/matrix.tsv`：1/2/4/10 核矩阵（时间、RSS、sha）。
- `raw/bench-final-v2/corpus-new/`、`corpus-base/`：170 文件逐次耗时、成功/失败。
- `raw/bench-final-v2/ab-zc*`、`ab-th*`、`ab-merge*`、`nolock-*`：各项 A/B。
- `raw/bench-final-v2/probe-stats.log`：resize/copy/输出字节 probe。
- `raw/bench-final-v2/{anydoc,ocr-rs,bridge}-test.log`、`v10-env.txt`。
- `raw/anydoc-clippy.log`、`raw/ocr-rs-clippy.log`。
- `raw/output-hashes.tsv`：170 文件逐文件 sha256 对比。
- `raw/bench-base/`：早期基线 1/2 核与 probe 日志。
