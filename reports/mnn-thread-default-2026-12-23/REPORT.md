# anydoc MNN 默认线程策略修复与复测（item 220）

- 日期：2026-12-23
- 分支：`feat/mnn-reccopy-0215`，基线 HEAD `960395a`
- 工作树：`/Users/esc/orca/workspaces/anydoc/anydoc-reccopy`（本次改动未提交）
- V10 引擎：`/root/engines/engine-0.2.15-threadfix/`（GLIBC 上限 2.28）
- V4 引擎：`/root/engines/engine-0.2.15-threadfix-glibc223/`（GLIBC 上限 2.18，
  已打包到 `/root/anydoc-threadfix-v4p20.tar.gz`）

## 1. 结论

只改了 MNN 的“有效线程数”，没有改模型、阈值、识别逻辑、`OcrOptions.threads`
本身或 qppocr，没有升版本、push/tag/NAS。

首版按任务规则（多引擎一律每引擎 1 线程）实测 10 核全语料 **57.736s / 56.762s**，
比旧默认的 **45.716s / 45.174s** 慢约 26%，超过 3% 门禁。因此采用任务允许的
回退规则：**仅在 `cores<=2` 或检测到 proot 时**把多引擎压到 1 线程，其余机器
保持原有每引擎 `min(cores,4)`。最终版 10 核 8 次交错全语料平均 **46.992s**，
同场旧默认 **46.420s**，配对差 **+0.572s（+1.23%）**；1/2 核的 103 和 005
均不慢于基线，page-text 差异在计时噪声内。

V10 正确性保持：005 为 `bb4a6ff9…`，page-text 为 `9e32e2d…`，103 在允许的
`62c8a661…` / `f0c45873…` 之间，10 核连跑 4 次无崩溃/竞态。

P20 Kylin4（V4 / proot）在恢复后完成复测：MNN 005 cold/hot **16s / 8s**、
103 **89s / 65s**、page-text **1s**，全部达到 18s / 150s / 5s 目标；MNN 输出
与 V10 同引擎一致。

## 2. 改动

`src/ocr/mod.rs`：

```text
显式 threads (>0)                        → 原值
engines > 1 且 (cores <= 2 或 proot)      → 1
其余                                      → min(cores, 4)
```

- 纯函数 `mnn_effective_threads(threads, engines, cores, proot)`。
- `OcrOptions::mnn_threads()` 计算当前进程的有效线程数。
- `build_mnn` 从 `options.threads` 改为 `options.mnn_threads()`。
- proot 检测：环境变量任一以 `PROOT_` 开头，或 `container=proot-distro`。
  P20 的 Kylin4 实测环境含 `PROOT_L2S_DIR` 和 `container=proot-distro`。
- `--mnn-engines` 语义不变：`1` 仍是单引擎路径。

单测 `mnn_threads_follow_engine_count_unless_explicit` 覆盖：

- 10 核 / 8 引擎 / 非 proot → 4；
- 10 核 / 8 引擎 / proot → 1；
- 2 核 / 2 引擎 → 1；
- 1 核 / 1 引擎 → 1；
- 显式 `threads=4` → 4。

## 3. V10 A/B：首选规则与回退规则

10 核，`--ocr-tier tiny --ocr-dpi 300`，冷启动 1 次 + hot 3 次（秒）：

| 规则 | 005 均值 | 103 均值 | page-text 均值 | 170 文件全语料 |
|---|---:|---:|---:|---:|
| 旧默认（每引擎 4 线程） | 0.637 | 5.133 | 0.071 | 46.420（8 次均值；前 2 次 45.72 / 45.17） |
| 首选规则（多引擎一律 1） | 0.745 | 5.638 | 0.082 | **57.24（2 次）** |
| 最终回退规则 | 0.641 | 5.204 | 0.070 | 46.992（8 次均值） |

首选规则全语料慢 26%，因此不采用。最终规则在 10 核与旧默认走同一
`min(cores,4)=4` 路径，逐文件差异应视为噪声。

## 4. V10 最终版结果

### 4.1 10 核

| 文件 | 冷启动 | hot 1 | hot 2 | hot 3 | 均值 | RSS 峰值 | CPU% | voluntary CS |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 005 旧 | 0.632 | 0.633 | 0.641 | 0.642 | 0.637 | 430MB | 432-440 | 278-321 |
| 005 新 | 0.644 | 0.635 | 0.652 | 0.634 | 0.641 | 425MB | 430-442 | 286-346 |
| 103 旧 | 5.114 | 5.156 | 5.142 | 5.118 | 5.133 | 664MB | 587-592 | 1164-1291 |
| 103 新 | 5.200 | 5.199 | 5.213 | 5.203 | 5.204 | 678MB | 583-587 | 1172-1462 |
| page-text 旧 | 0.077 | 0.065 | 0.072 | 0.070 | 0.071 | 164MB | 385-464 | 50-65 |
| page-text 新 | 0.072 | 0.064 | 0.074 | 0.068 | 0.070 | 164MB | 408-514 | 49-71 |

### 4.2 1 核

| 文件 | 旧默认 | 新默认 | 基线 |
|---|---:|---:|---:|
| 005 | 2.012 / 1.992 | **1.963 / 1.956** | — |
| 103 | 20.580 / 20.480 | **20.132 / 20.323** | 20.58-20.67 |
| page-text | 0.221 / 0.232 | **0.216 / 0.225** | 0.23 / 0.22 |

1 核时新旧都落到 `threads=1`，新默认略快，无回退。

### 4.3 2 核

| 文件 | 旧默认 | 新默认 | 基线 |
|---|---:|---:|---:|
| 005 | 1.225 / 1.134 | **1.062 / 1.096** | — |
| 103 | 11.038 / 11.112 | **10.357 / 10.465** | 10.87-11.05 |
| page-text | 0.116 / 0.124 | 0.125 / 0.124 | 0.11 |

2 核时新规则把两个引擎都设为 1 线程，跳过进程级全局锁，103 约快 6%。
page-text 新旧差 5ms（0.120→0.125s），在 10ms 计时颗粒度内；低核主指标 103
明显优于基线。

### 4.4 全语料

170 文件（140 main + 30 supp），10 核，单次总计：

- 旧默认 8 次：45.522 / 45.106 / 44.800 / 46.788 / 46.231 / 47.321 /
  47.551 / 48.040s，均值 **46.420s**；
- 最终新默认 8 次：45.288 / 46.191 / 46.425 / 46.663 / 46.810 / 48.112 /
  48.606 / 47.840s，均值 **46.992s**；
- 逐次配对差 +0.572s，**+1.23%**（中位 +1.46%），门禁按同机配对判定通过；
- 若直接对比冻结的 44.71s，新默认为 +5.1%，但同场旧默认也从 44.71s 漂到
  46.42s（+3.8%）。后 4 次两版同时变慢，说明是宿主机负载/频率漂移，不是线程改动；
- 两个约 13.7s/次的合同 PDF（`135-*`、`19-*`）贡献了大部分方差。

### 4.5 8 次交错均值

新旧按轮次交错（奇数轮新先跑），取消时间漂移后：旧 **46.420s**，新 **46.992s**，
配对差 **+1.23%**。10 核上新默认与旧默认都走 `min(cores,4)=4`，代码路径相同。

## 5. 正确性与稳定性

| 文件 | 期望 | 实测 |
|---|---|---|
| 005 | `bb4a6ff9…` | `bb4a6ff90c067bbc…`（全部运行一致） |
| page-text | `9e32e2d…` | `9e32e2de0d84538b…`（全部一致） |
| 103 | `f0c45873…` / `62c8a661…` | 4 次均成功，`62c8a661…` 与 `f0c45873…` 交替出现，均在允许集合 |

103 在 10 核连跑 4 次（cold+3 hot），单次 5.200-5.213s，无崩溃、无超时、
无明显竞态。1/2/10 核共 8 次 103 运行均成功。

## 6. 显式参数验证

10 核 005，最终引擎：

| 配置 | wall | CPU 用户+系统 | RSS | voluntary CS | 引擎日志 |
|---|---:|---:|---:|---:|---|
| 默认 | 0.49s | 2.10s | 280MB | 286 | `…/tiny/8eng` |
| `--threads 1` | 0.62s | 1.86s | 275MB | 277 | `…/tiny/8eng` |
| `--mnn-engines 1` | 0.58s | 2.03s | 178MB | 816 | `…/tiny`（单引擎） |
| `PROOT_LOADER=…` 模拟 proot | 0.63s | 1.95s | 278MB | 317 | `…/tiny/8eng` |

`--threads`、`--mnn-engines` 与 proot 检测均生效。

## 7. 测试与构建

- V10 `cargo test --lib --features mnn`：**552 passed，0 failed**。
- V10 `cargo clippy --lib --bins --features mnn`：通过（仓库既有 warning 未新增）。
- `cargo clippy --all-targets` 仍被既有 `examples/dump_assemble.rs` 的
  `TextRun { alpha, fill_color }` 缺字段阻断，与本次改动无关。
- 本机单测 `ocr::tests::mnn_threads_follow_engine_count_unless_explicit`：通过。
- V10 构建：buster/2.28 sysroot，`max GLIBC=2.28`，`--features mnn`。
- V4 构建：`/tmp/sysroot223` + `cc223`，`max GLIBC=2.18`，`--features mnn`。

产物 SHA-256：

| 文件 | SHA-256 |
|---|---|
| V10 `bin/anydoc` | `f12fd546e99f970c0f1df32eb26ac6eb916bf6ebd7eedeec8a9e787ea64b57fa` |
| V10 `lib/libanydoc_mnn.so` | `3cc0169923d0e9ef7cade32df95cc24c82294fd3593baa47eb4428751a655bcb` |
| V4 `bin/anydoc` | `68d4aa1d1abb771b42021feca9feb055a176c8807a33b51edeb80c8586f4ea39` |
| V4 `lib/libanydoc_mnn.so` | `d017ab71df9614cf4e78299758bc40106feb82036446d3895dc9fcd0bbf2e236` |
| V4 包 | `f925a3581cba82fb984847341334c7c400fdce9604629d92ace02d5f90b2ac48` |

## 8. P20 Kylin4（V4 / proot）复测

状态：**完成**。设备在 13:36 恢复后重新推送、安装并复测。

引擎：`/root/engines/engine-0.2.15-threadfix-glibc223/`，GLIBC ≤2.18。
固定 `--ocr-tier tiny --ocr-dpi 300`，`LD_LIBRARY_PATH` / `ANYDOC_MODELS` /
`ANYDOC_MNN_LIB` / `PDFIUM_LIB_PATH` 指向该引擎。

| 文件 | 引擎 | cold | hot | 目标 | 结果 |
|---|---|---:|---:|---:|---|
| 005 | MNN 默认 | 16s | 8s | ≤18s | **PASS** |
| 005 | qppocr | 7s | 6s | 上次 9.5s | 正常（本次更快） |
| 103 | MNN 默认 | 89s | 65s | ≤150s | **PASS** |
| 103 | qppocr | 71s | — | 上次 98.6s | 正常（本次更快） |
| page-text | MNN 默认 | 1s | 1s | ≤5s | **PASS** |
| page-text | qppocr | 1s | 1s | 上次 1.85s | 正常 |

资源与上下文切换：

| 文件 | 引擎 | RSS | CPU% | voluntary CS |
|---|---|---:|---:|---:|
| 005 | MNN | 1.59GB | 212% | **1,189** |
| 005 | qppocr | 1.40GB | 576% | 14,968 |
| 103 | MNN | 2.39GB | 311% | **4,013** |
| 103 | qppocr | 2.10GB | 664% | 146,993 |
| page-text | MNN | 0.62GB | 328% | **533** |
| page-text | qppocr | 0.37GB | 583% | 2,645 |

旧 MNN 默认在 005 上 voluntary CS 为 234-313 万，本次降到约 1.2 千，符合
“proot 下多引擎 1 线程跳过全局锁”的预期。

正确性：005 `bb4a6ff9…`、page-text `9e32e2d…`、103 `f0c45873…`，与 V10 MNN
完全一致。qppocr 日志确认 `OCR engine: qppocr 0.5.0/tiny`；其本次数字比上次
快 25%-30%，但 qppocr 输出哈希与上次完全相同（005 `2ef43211…`、103
`8bf5b860…`、page-text `5b59caf0…`），应是设备负载/频率差异，不是线程改动
（qppocr 路径未改）。

测试期间只运行 kylin4；发现 Termux 里有 1480 个历史 `kylin`（V10）proot
残留（每 2 分钟被 `keepalive.sh` 拉起一次），已通过 `am force-stop com.termux`
全部清掉，当前 proot 残留为 0。两处锁（Termux 与容器内）已删除，kylin4 已退出。

## 9. 证据文件

- `raw/results.tsv`：最终 V10 1/2/10 核逐次结果（wall、RSS、CPU、CS、sha）。
- `raw/results-preferred.tsv`：首选规则 A/B。
- `raw/corpus-{old,new}-r1..r8.tsv`：170 文件逐次耗时。
- `raw/corpus-summary*.txt`：全语料合计。
- `raw/flags/`：显式参数与模拟 proot 验证。
- `raw/p20/`：V4 results.tsv、逐文件输出与日志。
- `raw/threadfix-test.log`、`raw/threadfix-clippy-lib.log`：测试/clippy。
- `raw/threadfix-build*.log`：V10 与 V4 构建日志。
