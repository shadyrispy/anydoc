# anydoc MNN preprocess 开销优化（item 219，2026-12-23）

分支：`feat/mnn-preprocess-opt-0215`  
代码提交：`a34163b perf(ocr): remove MNN preprocess copies and parallelize crops`（本地，未 push）  
引擎：`/root/engines/engine-0.2.15-preprocess-opt/`（`source_commit=a34163b`，GLIBC 2.28）  
基线：`feat/mnn-stage-timing-0215` / `1ea4a2e`，识别输出基线 `6551708`

## 结论

- **三个 preprocess 门禁全部通过**：005 `6.64 ms`（≤16），103 `9.31 ms`（≤12），page-text `2.22 ms`（≤2.5）。
- 相对优化前 p50：005 `26.30 → 6.64 ms`（3.96×），103 `25.94 → 9.31 ms`（2.79×），page-text `5.08 → 2.22 ms`（2.29×）。
- 26 ms 的主要答案：005 的 `crop` 占 `22.46 ms`，`pack` `2.90 ms`，`to_rgb8` 页拷贝 `1.40 ms`，`plan` `0.10 ms`；另有外层 `DynamicImage::clone` `1.63 ms`（原先不计入 preprocess 阶段）。
- 默认路径识别结果未变：005、page-text 逐字节等于 0.2.14 基线；103 落在既有允许变体 `62c8a661…`。005 全部 96 个 crop、103 全部 1,636 个 crop 的像素 hash 多重集在优化前后完全一致。
- 未改模型、阈值、DPI、默认引擎数、后处理或 `timings_ms` 契约；未升版本、未 push/tag/NAS。

## 1. preprocess 细分（改前）

V10，`--engine mnn --mnn-engines 1 --ocr-tier tiny --ocr-dpi 300`，hot 3；`OCR_RS_PROFILE=1` 逐页采集后取 p50。各列是独立 p50，列和可能与逐页 `preprocess` p50 有 0.1 ms 级差异。

| 文件 | page_clone<br>（外层，不计入 pre） | page_rgb_copy | plan | crop | pack | preprocess p50 |
|---|---:|---:|---:|---:|---:|---:|
| 005-multipage | 1.63 | 1.40 | 0.10 | **22.46** | 2.90 | 26.93 |
| 103-nuaa_tupian | 1.60 | 1.53 | 0.21 | **15.28** | 7.19 | 25.94 |
| page-text | 0.13 | 0.07 | 0.31 | 0.85 | **3.85** | 5.08 |

占 005 preprocess 的比例：crop `83.6%`、pack `10.8%`、页 RGB 拷贝 `5.2%`、plan `0.4%`。  
103：crop `63.1%`、pack `29.7%`、页 RGB 拷贝 `6.3%`、plan `0.9%`。  
page-text：pack `75.8%`、crop `16.7%`、plan `6.1%`、页 RGB 拷贝 `1.4%`。

## 2. 逐项优化与收益

1. **去掉整页 RGB 克隆**
   - `recognize_with_options_inner` 无 orientation model 时直接借用输入，不再 `image.clone()`。
   - `recognize_regions_timed` 在 `DynamicImage` 已是 RGB8 时用 `as_rgb8()` 借用，不再 `to_rgb8()`；parallel-engine 路径也只解码一次。
   - 收益：005 去掉 1.63 ms close + 1.40 ms RGB copy；page-text 去掉 0.13 + 0.07 ms。
2. **按行并行 crop，保序 collect**
   - 单引擎 batch 路径在一页开始时并行 materialize 所有尚未裁切的 long rows，之后按原 batch/行顺序取用，消除逐 batch 的并行栅栏。
   - 短行仍复用 `recognition_plan` 已生成的 crop；没有重复裁切。
   - 默认开启，仅在 `available_parallelism() > 1` 启用；`ANYDOC_MNN_ROW_PARALLEL=0|false` 可关闭。
   - 引擎级并行/`ANYDOC_MNN_PARALLEL=true` 路径不走这层新增并行，避免叠加超订。
3. **pack 融合 resize + normalize**
   - 删除中间 `RgbImage`，直接把 bilinear resize 后的 u8 值归一化写入 `[3,48,W]` f32 目标。
   - 预计算 x 方向索引/权重；保留原 `v00 * ... + FMA` 运算顺序和 `+0.5` clamp。
   - batch 内独立 crop 的 pack 也并行；单元测试逐 f32 bit 对比“旧 resize→normalize”参考实现。
4. **严格轴对齐 crop 快路径**
   - 仅当 `hm1==hm3==hm6==hm7==0.0` 时，把 `sx`/`sy` 的 x-only/y-only 部分提出循环；采样表达式和 FMA 次序保持原样。
   - 不满足条件仍走原逐像素路径；真实 crop hash 验证逐位一致。

阶段性累计结果（同口径 hot 3）：

| 阶段 | 005 pre | 103 pre | page-text pre |
|---|---:|---:|---:|
| 基线 | 26.30 | 25.94 | 5.08 |
| 借用 RGB + 行并行 crop + pack 融合/并行 | 8.64 | 12.77 | 2.59 |
| 增加轴对齐 crop 快路径 | 7.78 | 12.53 | 2.46 |
| 整页 long-row crop 一次性并行 materialize | 6.39 | 9.29 | 2.17 |
| 最终清理后复测 | 6.64 | 9.31 | 2.22 |

## 3. 最终分布与门禁

hot 3 p50（最后一轮最终引擎）：

| 文件 | preprocess | det | rec | ocr/total | preprocess 门禁 | 结果 |
|---|---:|---:|---:|---:|---:|---|
| 005-multipage | **6.64** | 26.55 | 46.17 | 81.60 | ≤16 | PASS |
| 103-nuaa_tupian | **9.31** | 26.59 | 145.35 | 183.38 | ≤12 | PASS |
| page-text | **2.22** | 13.72 | 67.33 | 87.96 | ≤2.5 | PASS |

相对基线（preprocess）：005 `-74.8%`，103 `-64.1%`，page-text `-56.3%`。  
相对 qppocr 的 preprocess（基线报告值）：005 `6.64/8.02=0.83×`，103 `9.31/5.83=1.60×`，page-text `2.22/0.97=2.29×`。

最终 preprocess 细分：

| 文件 | page_rgb_copy | plan | crop | pack | 观察 |
|---|---:|---:|---:|---:|---|
| 005 | 0.00 | 0.09 | 5.45 | 1.03 | 并行 crop 后仍以采样/内存带宽为主 |
| 103 | 0.00 | 0.19 | 4.54 | 3.31 | 大图多行 crop + pack 并存 |
| page-text | 0.00 | 0.32 | 0.37 | 1.79 | pack 仍占 72% |

## 4. 逐位一致性

### Markdown 输出

| 文件 | 最终 sha256 | 判定 |
|---|---|---|
| 005-multipage（4/4 次） | `bb4a6ff90c067bbcbeb9847aa30ba5c875302e7eaa089b54a3fda081cb2d6638` | 与 0.2.14 基线一致 |
| page-text（4/4 次） | `9e32e2de0d84538b6ba63cf6065f67f27ff5ff9e9dab9da50bfe53e42de0b3de` | 与 0.2.14 基线一致 |
| 103-nuaa_tupian（4/4 次） | `62c8a661607cd292e1d0ee78397650482f3b83d84ce40269da93dbc7de912aed` | 属于既有 `f0c45873…` / `62c8a661…` 允许变体 |

### crop 像素

用改前/改后引擎把 `crop_text_box` 原始输出写成 PPM，逐文件 sha256 后排序比较多重集：

| 数据 | crop 数 | 多重集 sha256 | 结果 |
|---|---:|---|---|
| 005 全部页面，改前 | 96 | `3de34a055ff3a1cd5926c591b83805243e46557ce87db50b1bfef55749cc4bdd` | — |
| 005 全部页面，改后 | 96 | 同上 | 完全相同 |
| 103 全部页面，改前 | 1,636 | `b1e1ea53b88747df67f9fdfa4425c1aee915f510deeadf544c4938887691f859` | — |
| 103 全部页面，改后 | 1,636 | 同上 | 完全相同 |

这覆盖了比“005 全页 + 103 前 3 页”更强的范围（103 全部 37 页），包括垂直条旋转后的 crop。

## 5. 单核、并行与内存

### 单核

`taskset -c 0`（`nproc` 返回 1，新增行并行自动关闭），hot 3 p50：

| 文件 | 基线 preprocess | 优化后 preprocess | 比值 |
|---|---:|---:|---:|
| 005-multipage | 26.77 | 19.38 | 0.72× |
| page-text | 5.00 | 3.69 | 0.74× |

均低于“不得高于基线 1.2×”的限制，且串行路径未崩溃。单核下仍有收益，来自 RGB 借用、pack 融合和轴对齐快路径。

### 并行路径

- `--mnn-engines 4 --threads 1`：005 输出 `bb4a6ff…`，103 输出 `62c8a66…`，均落在允许结果；新增行并行只在单引擎 batch 路径，不会叠加到引擎级并行。
- `ANYDOC_MNN_PARALLEL=true`：走既有 exact-width 并行路径；最终复测 005 `35e84cad…`、103 `58851e7a…`，与基线的对应并行运行一致。103 的该实验路径本身存在既有的逐行调度/分组波动，默认路径稳定性不受影响。

### peak RSS（`/usr/bin/time -v`）

| 文件 | 基线 KiB | 优化后 KiB | 变化 |
|---|---:|---:|---:|
| 005-multipage | 363,364 | 331,000 | -8.9% |
| 103-nuaa_tupian | 542,564 | 459,836 | -15.2% |
| page-text | 124,120 | 121,476 | -2.1% |

整页 crop materialize 没有造成 RSS 上涨；去掉整页副本后三项均下降。

## 6. 未达标项与剩余瓶颈

- 绝对门禁全部达标，没有未通过项。
- 相对 qppocr，103 仍有 `1.60×`、page-text `2.29×` 的 preprocess 比值；但绝对残差已降到 `3.5 ms` / `1.25 ms`。
- 103 剩余主要是 long-row 透视采样和像素内存带宽（`crop 4.54 ms`），继续压缩需要在不改采样数学的前提下重排整个 crop→pack 数据流。
- page-text 剩余 72% 是 pack（`1.79 ms`）；它已做融合和 batch 并行，继续优化需要更激进的输出布局改动，风险高于本次目标。
- 最终 page-text 的 `ocr/total` 受 rec 短样本抖动影响（3 个样本），报告只以 preprocess 门禁作结论，不把 total 的小幅波动包装成收益。

## 7. 回滚与开关

- `ANYDOC_MNN_ROW_PARALLEL=0` 或 `=false`：关闭整页 long-row 并行 crop 和 pack 并行，恢复单线程逐 batch 路径；数学、crop 选择、padding 与输出不变。
- `OCR_RS_PROFILE`：仅在设置时输出 `PROFILE preprocess ...` stderr；不改变 `timings_ms` 字段或 JSON 契约。
- 完整回滚：`git revert a34163b`。代码只改 `third_party/ocr-rs/src/{engine,rec,crop}.rs`。

## 8. 验证与构建

- host：`cargo test --lib`（anydoc）`547 passed`；`third_party/ocr-rs cargo test --lib` `114 passed`。
- V10：`mnn-bridge cargo test` `2 passed`（需 `LD_LIBRARY_PATH` 指向 `libMNN.so`）。
- clippy：anydoc/ocr-rs/bridge 均 0 error；仅剩基线已有 warning，新增代码无 warning。`cargo fmt --check` 通过。
- V10 引擎：`--build-id 0.2.15-preprocess-opt --commit a34163b`，`max GLIBC=2.28`。
- 构建产物 sha256：
  - `bin/anydoc` `ff58882ce21e82cdef6dc178894eb8121341cf160317ecf8846b12b811bc682f`
  - `lib/libanydoc_mnn.so` `015f875422bbb30290ca0eb244207d2dd1f44de57b4678eb7b1c3ee6721cd7a7`
  - `lib/libMNN.so` `0466413368764ce65460c60ebb92a5a12da5b931e5d74d773455c4f194bbe32f`

## 9. 原始证据

`raw/` 包括：

- `profile-before/`、`final-bench/profile/`：改前/改后逐页 profile 日志。
- `final-bench/speed/`、`singlecore/`、`final-bench/rss/`、`final-bench/parallel/`：最终速度、单核、RSS、并行路径日志与输出。
- `crops-{before,after}-{005,103}.sha`：crop 像素 sha256 列表；`summary.json` 为汇总机器可读数据。
- `anydoc-test.log`、`ocr-rs-test.log`、`bridge-test.log`、`*-clippy.log`、`v10-env.txt`、`engine-commit.txt`。
