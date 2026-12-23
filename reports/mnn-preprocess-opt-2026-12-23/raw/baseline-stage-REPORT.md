# anydoc MNN 阶段计数器 + V10 分布（2026-12-23）

分支：`feat/mnn-stage-timing-0215`（基线 `6551708`，本地提交 `41b1744`，未 push）
范围：只改 MNN 计时链路；未升版本、未改默认、未改 CHANGELOG/tag/NAS/dist。

## 结论

- MNN 的 `--timing` 与 serve `timings_ms` 现在给出真实的 `preprocess/det/rec`，不再为 `null`；字段名和层级不变。
- 阶段口径下 `preprocess+det+rec` 与 `ocr` 的差为 **0.25%–3.86%**，低于 10% 阈值。
- V10 上 MNN 的主要成本是 **rec**：005 为 45.2%，103 为 71.9%，page-text 为 78.7%；103 的 MNN `ocr` 中位数是 qppocr 的 1.49 倍，绝对差主要来自 rec（137.6ms vs 97.2ms）。
- 005 / page-text 的 timing 开/关输出与 0.2.14 基线逐字节一致。103 在 0.2.14 基线上本身就有两种逐行分组的随机输出（新二进制产生同一组两种输出，没有新增变体；去掉换行/空格后文本完全相同）。详见“行为一致性”。
- 旧 `libanydoc_mnn.so`（无 `timings` 字段）仍可被新 anydoc 加载，自动退化为 `from_engine_wall`（`preprocess/det/rec=n/a`）。

## 改动文件

| 文件 | 内容 |
|---|---|
| `third_party/ocr-rs/src/engine.rs` | 新增 `Timings`、`recognize_timed`/`recognize_with_options_timed`/`recognize_pages_streaming_timed`；现有入口委托并丢弃计时。det/rec/Pre 计时接入单页与 stream。 |
| `third_party/ocr-rs/src/rec.rs` | 新增 `RecTimings`；bucket、exact-parallel、parallel-engine 三条 rec 路径返回 `preprocess/rec` 拆分（并行路径按 task 求和）。 |
| `third_party/ocr-rs/src/lib.rs` | 导出 `Timings`。 |
| `mnn-bridge/src/lib.rs` | envelope 新增 `timings`（单页）和 `page_timings`（stream），毫秒 f64，保留 `ok/error/lines/pages`；单页改走 `recognize_timed`。 |
| `src/ocr/mnn.rs` | 解析 envelope timings；覆盖 `recognize_timed`/`recognize_rgb_timed`；旧 bridge 缺字段时退化为 `from_engine_wall`。 |
| `src/ocr/timing.rs` | 新增 `StageTimings::from_mnn` 与单测。 |
| `src/ocr/mod.rs` | `recognize_page_upright_rendered_timed`；timed/非 timed 走同一清洗与重试分支，保证开关不改变结果。 |
| `src/ocr/image.rs` / `src/ocr/pdf.rs` | `--timing` 时走 timed 入口并打印 `preprocess/det/rec/post/ocr/total` 与 caller `wall`。 |
| `reports/mnn-stage-timing-2026-12-23/` | 本报告与 `raw/` 原始日志。 |

## 阶段口径

- `preprocess`：recognition 的 crop plan（含短行 materialize/归一化）、每行透视 crop/缩放/归一化、`pack_crops_batch` 打包；另含 `DynamicImage::to_rgb8()` 的页缓冲转换（很小）。
- `det`：`detect_expanded` 全流程，即检测模型自身的 resize/normalize + 推理 + 框后处理。
- `rec`：识别前向推理 + CTC 解码；方向分类在本 bridge 配置下未启用。
- `ocr`：一次引擎识别调用的墙钟（`recognize`），不含 anydoc 之后做的行恢复/表格恢复等额外引擎调用。
- `post`：引擎不填，serve 在返回前用 `total - ocr` 补；CLI 为 0。
- `total = ocr + post`；CLI 额外打印 `wall` = anydoc 调用方从解码/清洗到行/表恢复结束的墙钟。

并行说明：桥接默认 `ANYDOC_MNN_PARALLEL=false`、本测 `--mnn-engines 1`，走串行 bucket 路径，阶段和可直接与 `ocr` 比较。若用户显式打开 `ANYDOC_MNN_PARALLEL`，`rec` 是各 task CPU 时间之和，可大于墙钟。

### 未归类开销（pre+det+rec vs ocr）

| engine/file | 未归类合计 (ms, hot 3 runs) | 占 ocr |
|---|---:|---:|
| MNN / 005 | 97.49 | 3.86% |
| MNN / 103 | 393.69 | 1.72% |
| MNN / page-text | 0.64 | 0.25% |
| qppocr / 005 | 18.31 | 1.13% |
| qppocr / 103 | 85.00 | 0.58% |
| qppocr / page-text | 2.87 | 1.41% |

剩余 1%–4% 主要是结果合并/序列化、FFI、Mutex 获取与少量未覆盖的组装开销；没有发现锁等待主导。
`wall - ocr` 另计：005 约 16ms、page-text 约 7ms、103 约 1.17s（MNN）/2.21s（qppocr，37 页）。103 的这部分来自 anydoc 的逐页清洗、未覆盖行/表格恢复（会再调用引擎）和 Markdown 组装，不在单次 `ocr` 内，属于口径外而非漏计。

## 测试与 clippy

- anydoc：宿主 551 passed；V10 `cargo test --lib --features mnn` 551 passed。
- ocr-rs：113 passed；V10 带真实 tiny 模型运行 `--features mnn-dynamic`，包含 `timed_entry_matches_untimed_when_models_are_configured`（结果逐条一致、阶段和 ≤ 墙钟 1.5×+50ms）。
- bridge：2 passed（envelope 保留旧字段、stream `page_timings` 按页），V10 链接 `libMNN.so` 运行通过。
- clippy：0 error。剩余 warning 均为既有问题：anydoc lib 14 / bin 3（`serve.rs` 未使用赋值等）、ocr-rs 11（`crop_pads(*crop)` 等）、bridge 0；本次新增代码无 warning。
- 详细输出：`raw/test-*.txt`、`raw/clippy-*.txt`。

## V10 构建

容器 `kylin-v10`（Kylin V10 aarch64，10 vCPU），构建前 `docker ps` 仅有本容器。MNN 与模型复用 0.2.14 产物，未重建 MNN：

```sh
cd /root/anydoc-stage-src
PATH=/root/.cargo/bin:$PATH \
MNN_LIB_DIR=/root/engines/engine-0.2.14-final-v2/lib \
MNN_INCLUDE_DIR=/root/bench-mnn/include \
scripts/build-glibc-dynamic.sh \
  --arch arm64 --work /tmp/anydoc-g28 \
  --out /root/engines/engine-0.2.15-stage-timing \
  --pdfium /root/engines/engine-0.2.14-final-v2/lib/libpdfium.so \
  --models /root/engines/engine-0.2.14-final-v2/models --copy-all-models \
  --features mnn \
  --extra-lib /root/engines/engine-0.2.14-final-v2/lib/libMNN.so \
  --bridge-manifest /root/anydoc-stage-src/mnn-bridge/Cargo.toml \
  --toolchain stable --commit 41b1744 --build-id 0.2.15-stage-timing
```

产物：`/root/engines/engine-0.2.15-stage-timing/bin/anydoc`、`lib/libanydoc_mnn.so`、`lib/libMNN.so`、`lib/libpdfium.so`、`models/`；`engine-commit.txt` 记录 `source_commit=41b1744`。
GLIBC 实测（`readelf -V`）：`bin/anydoc` 与 `lib/libanydoc_mnn.so` 最高均为 **GLIBC_2.28**；bridge RUNPATH 为 `$ORIGIN`。完整输出见 `raw/glibc.txt`、`raw/build.log`。

## 输入与参数

| 文件 | sha256 |
|---|---|
| `005-multipage.pdf`（8 页） | `79a6ebc1a8a8de138a562aeb5d5b2a32e164db4db582c0a5b6567de5d8c6ec9f` |
| `103-nuaa_tupian.pdf`（37 页） | `3f0891bb80e981ef7a70b3f6fc1ca126a142fc0d2e359c0c74803fe2f4c10936` |
| `page-text.png`（594×1252） | `72cddc84d2e3138b28ad9312550db3be4e93e99e3bf4829138ec074d7358c7cb` |

参数：`--engine mnn|qppocr --mnn-engines 1 --ocr-tier tiny --ocr-dpi 300 --timing`，单进程单引擎，每文件 4 次（run1 为首个测量样本，run2–4 为 hot；因正式测量前做过冒烟运行，OS 文件缓存已热，run1 不是严格冷缓存）。容器空闲时顺序执行，run wall 见 `raw/runs.txt`。

## 分布（hot run 2–4，按页样本）

**005-multipage**

| page | MNN pre | MNN det | MNN rec | MNN ocr | qp pre | qp det | qp rec | qp ocr |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 26.8 | 36.4 | 63.9 | 131.2 | 9.6 | 30.7 | 31.1 | 71.8 |
| 2 | 26.1 | 26.5 | 44.9 | 101.6 | 8.1 | 27.0 | 31.1 | 67.0 |
| 3 | 25.9 | 26.4 | 46.1 | 102.7 | 7.9 | 27.7 | 30.8 | 67.0 |
| 4 | 26.6 | 26.4 | 46.5 | 103.5 | 8.0 | 26.8 | 31.2 | 66.7 |
| 5 | 26.5 | 26.6 | 44.8 | 102.1 | 8.1 | 27.9 | 30.3 | 66.9 |
| 6 | 25.9 | 26.5 | 46.5 | 103.2 | 7.9 | 27.4 | 31.3 | 67.6 |
| 7 | 26.6 | 26.4 | 44.8 | 101.8 | 8.0 | 26.2 | 29.9 | 64.6 |
| 8 | 25.8 | 26.2 | 46.5 | 102.5 | 8.0 | 26.7 | 30.3 | 66.6 |

**103-nuaa_tupian**

| page | MNN pre | MNN det | MNN rec | MNN ocr | qp pre | qp det | qp rec | qp ocr |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 4.8 | 22.5 | 32.0 | 61.0 | 2.4 | 31.2 | 17.1 | 52.0 |
| 2 | 58.7 | 26.7 | 241.1 | 331.8 | 12.3 | 30.9 | 155.1 | 199.0 |
| 3 | 65.4 | 27.5 | 260.1 | 357.9 | 12.9 | 29.1 | 169.8 | 212.0 |
| 4 | 5.6 | 26.0 | 17.2 | 53.0 | 3.1 | 27.3 | 19.4 | 50.6 |
| 5 | 20.1 | 26.3 | 97.5 | 147.9 | 5.4 | 27.4 | 70.9 | 104.4 |
| 6 | 25.9 | 26.2 | 133.9 | 189.1 | 5.0 | 28.1 | 88.1 | 122.4 |
| 7 | 23.1 | 26.3 | 126.2 | 179.5 | 4.8 | 27.5 | 84.0 | 117.1 |
| 8 | 24.7 | 26.4 | 151.1 | 205.2 | 5.9 | 27.7 | 100.1 | 134.5 |
| 9 | 22.8 | 26.3 | 102.3 | 155.2 | 4.5 | 28.7 | 81.0 | 113.7 |
| 10 | 25.6 | 26.2 | 130.1 | 185.5 | 5.5 | 27.6 | 92.2 | 125.1 |
| 11 | 32.3 | 26.4 | 183.5 | 246.1 | 7.0 | 26.3 | 121.9 | 156.1 |
| 12 | 29.6 | 26.4 | 182.8 | 242.8 | 6.2 | 27.1 | 111.5 | 147.4 |
| 13 | 26.8 | 26.3 | 134.3 | 191.1 | 5.9 | 25.8 | 96.3 | 128.6 |
| 14 | 21.4 | 26.2 | 127.6 | 178.9 | 5.4 | 26.6 | 82.2 | 114.8 |
| 15 | 32.9 | 26.5 | 177.7 | 241.6 | 5.6 | 27.6 | 125.6 | 159.4 |
| 16 | 25.8 | 26.3 | 133.8 | 190.3 | 6.0 | 26.7 | 99.0 | 133.4 |
| 17 | 26.9 | 26.2 | 136.8 | 193.9 | 6.6 | 27.0 | 100.3 | 134.6 |
| 18 | 32.9 | 26.2 | 184.0 | 247.3 | 6.0 | 27.7 | 129.6 | 163.7 |
| 19 | 31.5 | 26.5 | 166.7 | 228.3 | 6.8 | 27.5 | 110.2 | 145.5 |
| 20 | 31.9 | 26.4 | 185.1 | 248.0 | 6.8 | 27.1 | 118.5 | 153.0 |
| 21 | 33.8 | 26.4 | 190.5 | 255.4 | 7.0 | 28.9 | 130.5 | 166.7 |
| 22 | 34.0 | 27.1 | 191.9 | 257.3 | 6.8 | 27.2 | 120.1 | 156.6 |
| 23 | 33.0 | 26.9 | 168.3 | 245.2 | 6.0 | 27.5 | 112.0 | 145.3 |
| 24 | 32.7 | 26.6 | 161.4 | 225.4 | 6.9 | 27.0 | 113.7 | 149.1 |
| 25 | 32.7 | 26.4 | 153.1 | 216.5 | 6.9 | 27.2 | 110.0 | 144.8 |
| 26 | 27.1 | 26.4 | 136.8 | 193.8 | 5.2 | 28.0 | 93.8 | 127.5 |
| 27 | 22.9 | 26.4 | 115.6 | 168.8 | 5.7 | 27.8 | 81.0 | 114.5 |
| 28 | 17.2 | 26.2 | 86.0 | 133.1 | 4.0 | 26.9 | 60.0 | 92.6 |
| 29 | 29.1 | 26.2 | 172.8 | 232.3 | 6.6 | 27.8 | 109.8 | 145.4 |
| 30 | 40.1 | 26.4 | 231.7 | 301.0 | 7.1 | 27.5 | 147.8 | 183.0 |
| 31 | 10.4 | 25.9 | 41.8 | 81.2 | 4.0 | 27.9 | 35.9 | 69.4 |
| 32 | 12.8 | 20.6 | 113.5 | 148.2 | 2.5 | 25.8 | 77.8 | 106.8 |
| 33 | 25.5 | 26.2 | 122.3 | 176.6 | 5.2 | 27.8 | 88.6 | 122.1 |
| 34 | 24.8 | 26.2 | 137.6 | 192.4 | 5.8 | 28.0 | 88.5 | 123.5 |
| 35 | 24.6 | 26.3 | 134.4 | 189.7 | 5.8 | 27.3 | 97.0 | 130.3 |
| 36 | 24.7 | 26.2 | 148.5 | 201.3 | 4.0 | 27.7 | 92.8 | 125.2 |
| 37 | 24.9 | 26.6 | 145.1 | 199.8 | 5.0 | 29.3 | 85.7 | 120.8 |

## 汇总

| engine | file | pages/run | stage | min | p50 | p90 | max | mean | % of ocr |
|---|---|---:|---|---:|---:|---:|---:|---:|---:|
| mnn | 005-multipage | 8 | preprocess | 25.76 | 26.30 | 26.79 | 26.89 | 26.27 | 24.94% |
| mnn | 005-multipage | 8 | det | 26.18 | 26.46 | 27.72 | 36.76 | 27.35 | 25.97% |
| mnn | 005-multipage | 8 | rec | 44.70 | 46.07 | 51.45 | 65.78 | 47.62 | 45.22% |
| mnn | 005-multipage | 8 | ocr | 101.30 | 102.50 | 108.51 | 132.95 | 105.29 | — |
| mnn | 005-multipage | 8 | total | 101.30 | 102.50 | 108.51 | 132.95 | 105.29 | — |
| mnn | 005-multipage | 8 | wall | 101.99 | 103.17 | 109.19 | 133.67 | 105.97 | — |
| qppocr | 005-multipage | 8 | preprocess | 7.85 | 8.02 | 8.82 | 9.96 | 8.24 | 12.17% |
| qppocr | 005-multipage | 8 | det | 25.51 | 27.43 | 29.94 | 31.88 | 27.66 | 40.86% |
| qppocr | 005-multipage | 8 | rec | 29.07 | 30.93 | 31.89 | 37.03 | 31.04 | 45.84% |
| qppocr | 005-multipage | 8 | ocr | 64.46 | 67.00 | 71.08 | 74.92 | 67.71 | — |
| qppocr | 005-multipage | 8 | total | 64.46 | 67.00 | 71.08 | 74.92 | 67.71 | — |
| qppocr | 005-multipage | 8 | wall | 65.15 | 67.70 | 72.03 | 76.01 | 68.46 | — |
| mnn | 103-nuaa_tupian | 37 | preprocess | 4.73 | 25.94 | 34.23 | 65.73 | 27.60 | 13.39% |
| mnn | 103-nuaa_tupian | 37 | det | 20.50 | 26.34 | 27.13 | 43.36 | 26.80 | 13.00% |
| mnn | 103-nuaa_tupian | 37 | rec | 17.02 | 137.63 | 214.37 | 271.33 | 148.20 | 71.89% |
| mnn | 103-nuaa_tupian | 37 | ocr | 52.55 | 194.18 | 284.63 | 367.46 | 206.16 | — |
| mnn | 103-nuaa_tupian | 37 | total | 52.55 | 194.18 | 284.63 | 367.46 | 206.16 | — |
| mnn | 103-nuaa_tupian | 37 | wall | 81.49 | 202.73 | 301.76 | 368.04 | 216.67 | — |
| qppocr | 103-nuaa_tupian | 37 | preprocess | 2.36 | 5.83 | 7.03 | 13.21 | 5.95 | 4.50% |
| qppocr | 103-nuaa_tupian | 37 | det | 24.86 | 27.50 | 29.90 | 33.74 | 27.75 | 20.96% |
| qppocr | 103-nuaa_tupian | 37 | rec | 16.80 | 97.24 | 130.40 | 179.40 | 97.92 | 73.96% |
| qppocr | 103-nuaa_tupian | 37 | ocr | 48.47 | 130.64 | 165.22 | 223.31 | 132.38 | — |
| qppocr | 103-nuaa_tupian | 37 | total | 48.47 | 130.64 | 165.22 | 223.31 | 132.38 | — |
| qppocr | 103-nuaa_tupian | 37 | wall | 69.01 | 146.19 | 206.03 | 343.62 | 152.26 | — |
| mnn | page-text | 1 | preprocess | 5.07 | 5.08 | 5.09 | 5.09 | 5.08 | 5.94% |
| mnn | page-text | 1 | det | 12.80 | 13.02 | 13.08 | 13.09 | 12.97 | 15.15% |
| mnn | page-text | 1 | rec | 64.88 | 66.52 | 69.78 | 70.59 | 67.33 | 78.66% |
| mnn | page-text | 1 | ocr | 83.19 | 84.90 | 87.93 | 88.69 | 85.59 | — |
| mnn | page-text | 1 | total | 83.19 | 84.90 | 87.93 | 88.69 | 85.59 | — |
| mnn | page-text | 1 | wall | 85.56 | 87.23 | 90.27 | 91.03 | 87.94 | — |
| qppocr | page-text | 1 | preprocess | 0.96 | 0.97 | 1.01 | 1.02 | 0.98 | 1.45% |
| qppocr | page-text | 1 | det | 20.86 | 21.12 | 21.75 | 21.91 | 21.30 | 31.35% |
| qppocr | page-text | 1 | rec | 43.29 | 44.76 | 45.78 | 46.03 | 44.69 | 65.79% |
| qppocr | page-text | 1 | ocr | 67.18 | 67.48 | 68.80 | 69.13 | 67.93 | — |
| qppocr | page-text | 1 | total | 67.18 | 67.48 | 68.80 | 69.13 | 67.93 | — |
| qppocr | page-text | 1 | wall | 69.57 | 69.84 | 71.17 | 71.50 | 70.30 | — |

说明：表中 `ocr/total/wall` 的 min/p50/p90/max 按“页样本”统计，不是整文件总耗时；整文件进程墙钟见 `raw/runs.txt`。`% of ocr` 用 hot 样本的阶段总和 / `ocr` 总和。

## qppocr 对照

- 005：MNN `ocr` p50 102.5ms vs qppocr 67.0ms（1.53×）；MNN rec 46.1ms vs qp 30.9ms，MNN pre 26.3ms vs qp 8.0ms。
- 103：MNN `ocr` p50 194.2ms vs qppocr 130.6ms（1.49×）；MNN rec 137.6ms vs qp 97.2ms，pre 25.9ms vs qp 5.8ms。
- page-text：MNN 84.9ms vs qppocr 67.5ms（1.26×）；MNN pre 5.1ms vs qp 1.0ms，det 13.0ms vs qp 21.1ms，rec 66.5ms vs qp 44.8ms。
- 同样的 103 输入，MNN 与 qppocr 都有逐页 detected 行数差异，导致 rec 绝对值不可简单按页对齐；上表按页号是同一文件同一页，可作趋势对照。

**建议（仅建议，不改默认）**：优先优化 rec（103/page-text 已占 72%–79%）：可评估更大的 rec batch / 更多 MNN 引擎在 V10 上的收益，以及 tiny rec 的线程配置；005 这类多行页面 preprocess 占 25%，crop/pack 值得单独 profile。det 已不是大头（13%–31%）。

## 行为一致性

- 005、page-text：timing on/off 与 0.2.14 基线三者 sha256 完全一致。
- 103：0.2.14 基线本身在 8 次相同参数运行中给出两种结果（6× `f0c45873…`、2× `62c8a661…`）；新二进制为 5× / 3×，**没有出现第三种结果**。两种结果去掉换行和空格后均为 29448 字符且完全相同，仅行合并方式不同。`--threads 1` 仍在两种结果间摆动。每次运行内部 timing on/off 的 hash 相同。结论：这是 0.2.14 已存在的 MNN 逐行分组非确定性，不是本次计时改动引入；但“103 逐字节可复现”在基线上也不成立。
- qppocr 103 同样存在两种逐行分组（`08455c6e…` / `8bf5b860…`），基线也如此；新二进制的 on/off 与基线同集合。
- 证据：`raw/identity.txt`、`raw/nondeterminism-103.txt`、`raw/qppocr-103-on-off.txt`。

## serve 与兼容

`--serve` + `"op":"ocr_page","timings":true`（page-text.png，MNN 单引擎，`ANYDOC_MNN_ENGINES=1`）：

```json
{"preprocess":5.136,"det":25.594,"rec":95.154,"post":0.356,"ocr":126.535,"total":126.891}
```

qppocr 同页：`{"preprocess":1.249,"det":21.774,"rec":43.931,"post":0.38,"ocr":67.95,"total":68.33}`。原始响应 `raw/serve.json`。

旧 bridge 兼容：把 0.2.14 的 `libanydoc_mnn.so` 放进新引擎，新 anydoc 正常运行并输出
`preprocess=n/a det=n/a rec=n/a post=0.00ms ocr=88.64ms`（`raw/old-bridge.txt`）。

stream：bridge envelope 已实现 `pages` + `page_timings`（按页数组，单测覆盖）；ocr-rs 的 `recognize_pages_streaming_timed` 也按页返回。anydoc 的 MNN `supports_page_pipeline()=false`（stream 看不到 anydoc 的清洗与行/表恢复，且当前 vendored 路径无跨页重叠收益），所以 anydoc 的 CLI/serve 计时仍走逐页 timed 路径，不解析 `page_timings`。

## 遗留风险

1. 103 的逐行分组非确定性是既有问题（0.2.14 与 qppocr 均有），本次未修；若发布验收要求逐字节复现，需要另行定位（行合并/表格恢复的排序或浮点并列）。
2. `ocr` 只覆盖主识别调用；行/表恢复的额外引擎调用的时间落在 CLI `wall - ocr`（103 约 1.2s MNN / 2.2s qppocr），未进入阶段表，解读时不要把它当作漏计。
3. bridge 为兼容旧 anydoc，保留原有符号与字段；新字段始终计算。非 timing 路径多出 4 个 f64 的 JSON 序列化（<1µs/页），未观察到可测的吞吐变化。
4. 如果显式启用 `ANYDOC_MNN_PARALLEL`，rec 是并行 task 时间之和，可大于 `ocr` 墙钟，应按 CPU 工作量而不是墙钟占比解读。

## 证据清单（`raw/`）

- `runs.txt`、`summary.json`、`summary.txt`、`per_page.csv`：24 份日志的逐页解析与统计。
- `mnn-*.log` / `qppocr-*.log` / `*.md`：每引擎每文件 4 次原始 stderr 与输出。
- `identity.txt`、`nondeterminism-103.txt`、`qppocr-103-on-off.txt`、`old-bridge.txt`、`serve.json`。
- `test-*.txt`、`clippy-*.txt`、`build.log`、`glibc.txt`。
