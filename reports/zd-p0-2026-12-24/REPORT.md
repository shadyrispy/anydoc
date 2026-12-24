# 零差异 P0：R3 + R2 + D3/D4（item 230）

- 日期：2026-12-24
- 工作树：`/Users/esc/orca/workspaces/anydoc/anydoc-opt-p0`
- 分支：`opt/p0`，基线 `94cb7c2`（已 vendored qppocr 0.5.0）；代码提交
  `188edc6` + `8390721`（后者保持 cls `pack_crop` 的零初始化输入契约）
- 性质：只做调度/缓冲优化；未改版本、未 push/tag/NAS
- 构建机/运行机：V10 容器 `kylin-v10`（Kylin V10，glibc 2.31，10 核）；
  产物按 buster glibc 2.28 sysroot 链接
- 基线引擎：`/root/engines/engine-0.2.15-threadfix/`
- 新引擎：`/root/engines/engine-zd-p0/`（models/pdfium/MNN 库复用基线）

> 说明：V10 容器同时被其它 P0 worker（rechead / detfusion）用于跑语料和
> 构建，验证期间 `load average` 在 9–24 之间波动。零差异验证不受影响；
> 性能一律用 3 次交错中位（另对 103/135 做了复测），单次长任务（135/103）
> 的墙钟数据有明显负载尖峰，已在表中标注。

## 0. 结论

1. **R3 已实现并默认开启。** `QppOcrEngine::new` 的 advanced 闭包把
   `rec_shards` 设为 `min(实际线程数, 档位上限)`（tiny 12、small/medium 4），
   `ANYDOC_QPPOCR_REC_SHARDS` 可显式覆盖，`ANYDOC_ZD_R3=0` 回到 qppocr
   原规则。10 核 tiny 由 12 片降为 10 片；`taskset` 1/2 核时降为 1/2 片。
   速度上未测到稳定收益（±2–4% 噪声内），但线程数显著下降（1 核时
   25 线程 → 1 线程），无退化。

2. **R2 已实现并默认开启。** rec pack 输入缓冲改为「池化未清零块 + pack
   显式写满」：内容照旧写、padding 区显式填 0；缩放画布和解码缓冲
   （cols/ink/spaces）按 rec shard（OS 线程）thread-local 复用，跨行/跨批
   有效。`ANYDOC_ZD_R2=0` 可回退。收益小于理论值且被并发负载淹没：
   103 的 rec 页中位 −11%，page-text −2%，005 +6%，135 复测 −6.5%~+3%；
   合并 CPU 时间 005 −1%、103 −2.3%、135 复测 −4%。判为小幅正收益。

3. **D3 已实现并默认开启。** det 恒等 resize 时借用 `work`（不再
   `work.clone()`），RGB→NCHW 输入缓冲改用全量覆盖的池化 uninit（省
   8.5 MB 清零）。`ANYDOC_ZD_D3=0` 回退。005 det 页中位 −11%，103 −27%
   （37 页中位），135 的 det 变化落在并发噪声内；数学与输出不变。

4. **D4 已实现但默认关闭。** 候选门槛组
   `fork_min_macs=8e6 / gemm_par_min=4e5 / elem_fork_min_bytes=2 MiB`
   由 `ANYDOC_ZD_D4=1` 打开（`QPPOCR_*` 显式值仍优先）。threads=1 时
   调度数学不变（差异纯噪声）；threads=8 时 005 中性、page-text 与 103
   的“收益”来自负载尖峰（103 单次在 9–28 s 间跳），无可复现的更快证据，
   因此**不默认开**。

5. **零差异通过。** 170 文件语料 qppocr（tiny/300 dpi）baseline vs 新引擎
   默认配置：最终二进制复跑 166/166 个有输出的文件逐字节一致。
   `103-nuaa_tupian.pdf` 是既有两变体（baseline 自己 4 次运行 1/3 分布），
   两个哈希都复现，本次复跑落在 baseline 同变体。全开关关闭
   （`R2/R3/D3/D4=0`）与默认配置一致；D4 开关对 005/103/135/page-text 的
   MD 也字节一致。`--timing` 开/关输出一致。

6. **测试。** `cargo test --lib` 559 passed / 0 failed；`cargo clippy --lib`
   仅 13 条既有 warning（未新增在改动行）。qppocr-core 新增 2 个 padding
   覆盖测试通过。

## 1. 改动

| 项 | 文件 | 内容 | 开关（默认） |
|---|---|---|---|
| R3 | `src/ocr/engine.rs` | 按实际线程数/档位上限设 `rec_shards` | `ANYDOC_QPPOCR_REC_SHARDS` 覆盖；`ANYDOC_ZD_R3`（开） |
| R2 | `qppocr-core/src/pipeline/{engine,crop,image,rec}.rs`；`qppocr-kernels/src/buf.rs` | pack uninit + 显式清 padding；per-shard 缩放/解码 scratch；`with_uninit_for_full_write` 安全门 | `ANYDOC_ZD_R2`（开） |
| D3 | `qppocr-core/src/pipeline/engine.rs` | det same-shape 借用 `work`；det 输入 uninit（全量写） | `ANYDOC_ZD_D3`（开） |
| D4 | `qppocr-kernels/src/par.rs` | 小算子门槛候选组 | `ANYDOC_ZD_D4`（关） |

开关取值：`1/on/true/yes` 开，`0/off/false/no/空` 关；R3 的显式
`ANYDOC_QPPOCR_REC_SHARDS=<n>` 优先于 `ANYDOC_ZD_R3`。

## 2. 构建

```sh
# 容器 kylin-v10，源码 /root/zdp0-src
RUSTFLAGS="-C linker=/tmp/anydoc-g28/cc228-arm64" \
  ANYDOC_BUILD_ID=zd-p0 \
  CARGO_TARGET_DIR=/Users/esc/.cache/anydoc-target \
  cargo build --release --target aarch64-unknown-linux-gnu --bin anydoc --features mnn
```

- 产物：`/Users/esc/.cache/anydoc-target/aarch64-unknown-linux-gnu/release/anydoc`
  → `engine-zd-p0/bin/anydoc`
- GLIBC 符号上限：`2.28`（readelf 校验）
- `--version`：`anydoc 0.2.14 zd-p0`；`--engine mnn` 可加载基线
  `libanydoc_mnn.so`（与基线行为一致）
- `engine-zd-p0/lib`、`models` 从 `engine-0.2.15-threadfix` 硬链接复用

## 3. 零差异

配置：`--engine qppocr --ocr-tier tiny --ocr-dpi 300`，170 文件
（main 140 + supp 30）。166 个文件有 Markdown 输出，4 个损坏/加密文件
两边同样 rc=1：`000-corrupt.pdf`、`001-encrypted.pdf`、`089-corrupt.pdf`、
`091-encrypted.pdf`。

| 对比 | 结果 |
|---|---|
| baseline vs 新默认（最终二进制复跑） | 166/166 字节一致 |
| baseline vs 新默认 | 165/166 字节一致；`103` 为既有两变体 |
| baseline vs 全开关关闭 | 165/166 字节一致；`103` 同上 |
| 新默认 vs 全开关关闭 | 166/166 一致（含 103 同一次变体） |

`103-nuaa_tupian.pdf` 允许的两个哈希（baseline 自己 4 次运行 1/3 分布）：

- `08455c6ee3da30b0345e71335a3bb3eca75b0c601ada0f68a8fc593b352f6b3c`
- `8bf5b860099e31a192252198b1d3faf8d7630bc4e67d1eac15f877f614fff12f`

其余三项的稳定哈希（baseline、新默认、`--timing` 开/关、D4 开关均相同）：

| 输入 | sha256 |
|---|---|
| 005-multipage.pdf | `2ef432114df5f43ffac506a784f69bf4bda223b482fd1d9456eda349558d3b39` |
| 135-contract | `f7c8dcf4a1c6d61af166cbfa87e656aba7e1298feb0dd29f08b24ddfd271f941` |
| page-text.png | `5b59caf04e30d60d7ec3b38622e15f0f32109e7e1825d22c4070226cf41022b8` |

`--timing` 只写 stderr，005/103/135/page-text 的 MD 在开/关下逐字节一致。

## 4. 性能

口径：`taskset -c 0-9`，每输入 baseline/new 各 3 次，奇偶轮换顺序；
表中 det/rec/ocr/wall 是**每次运行内 37/40/8/1 页的中位数再取 3 次中位**
（ms），`procwall` 是进程墙钟中位（s），`cpu` 是 user+sys 中位（s）。

| 输入 | 引擎 | det | rec | ocr | 页 wall | procwall | cpu |
|---|---:|---:|---:|---:|---:|---:|---:|
| 005（8 页） | baseline | 36.2 | 35.8 | 97.2 | 97.9 | 1.19 | 4.00 |
| 005 | 新 | 32.3 | 38.0 | 84.1 | 84.8 | 1.09 | 3.96 |
| 103（37 页） | baseline | 77.4 | 156.0 | 254.6 | 272.0 | 14.41 | 42.49 |
| 103 | 新 | 56.3 | 139.0 | 226.4 | 240.6 | 12.39 | 41.52 |
| 135（40 页） | baseline | 28.2 | 72.2 | 107.2 | 629.5 | 26.79 | 101.38 |
| 135 | 新 | 33.8 | 85.0 | 134.2 | 833.2 | 43.29 | 105.48 |
| page-text | baseline | 23.0 | 46.8 | 72.7 | 75.4 | 0.08 | 0.47 |
| page-text | 新 | 22.4 | 45.8 | 70.2 | 72.9 | 0.08 | 0.45 |

135 这一次的 baseline/new 明显被负载错位（新 43.3 s vs 26.8 s），复测
两组（base→new 顺序）为：

| 135 复测 | det | rec | ocr | procwall | cpu |
|---|---:|---:|---:|---:|---:|
| baseline #1 | 44.5 | 77.2 | 128.2 | 48.98 | 109.71 |
| 新 #1 | 42.6 | 79.4 | 130.2 | 33.93 | 103.69 |
| baseline #2 | 28.7 | 73.4 | 108.8 | 28.57 | 100.37 |
| 新 #2 | 27.0 | 68.6 | 100.5 | 25.05 | 96.63 |

135 复测支持“新不低于 baseline”（CPU −4%），首次表的墙钟差异来自并发。

**R3：1/2 核（`taskset`，005/page-text，3 次中位）**

| 核数/输入 | 变体 | det | rec | ocr | procwall | cpu |
|---|---|---:|---:|---:|---:|---:|
| 1 核 005 | baseline（12 片） | 108.0 | 191.5 | 354.9 | 3.20 | 3.13 |
| 1 核 005 | 新 R3 开（1 片） | 106.6 | 187.4 | 330.9 | 3.08 | 3.07 |
| 1 核 005 | 新 R3 关（12 片） | 102.8 | 176.7 | 324.9 | 3.01 | 3.00 |
| 2 核 005 | baseline | 84.8 | 90.9 | 207.4 | 2.07 | 2.98 |
| 2 核 005 | 新 R3 开（2 片） | 75.1 | 97.3 | 206.6 | 2.12 | 2.99 |
| 2 核 005 | 新 R3 关（12 片） | 79.9 | 96.2 | 207.3 | 2.03 | 3.03 |
| 1 核 pt | baseline | 72.0 | 248.6 | 332.7 | 0.34 | 0.34 |
| 1 核 pt | 新 R3 开 | 78.1 | 261.8 | 333.5 | 0.34 | 0.33 |
| 1 核 pt | 新 R3 关 | 69.1 | 257.4 | 332.6 | 0.34 | 0.33 |

R3 的收益是并发度/线程数（1 核 25→1，2 核 ~25→4，10 核 24→20），
墙钟在 ±4% 噪声内；没有在 1/2 核测到稳定加速，也没有退化。

**D4（threads 1/8，`--threads` 显式；3–5 次中位）**

| 线程/输入 | D4 | det | rec | ocr | procwall | cpu |
|---|---|---:|---:|---:|---:|---:|
| 1 / 005 | 关 | 101.3 | 173.6 | 311.6 | 2.98 | 2.98 |
| 1 / 005 | 开 | 101.7 | 175.9 | 319.2 | 3.10 | 3.09 |
| 1 / pt | 关 | 65.3 | 254.2 | 320.4 | 0.32 | 0.32 |
| 1 / pt | 开 | 75.3 | 274.5 | 358.7 | 0.37 | 0.35 |
| 8 / 005 | 关 | 42.7 | 41.0 | 95.0 | 1.23 | 3.81 |
| 8 / 005 | 开 | 40.7 | 40.7 | 95.0 | 1.21 | 3.82 |
| 8 / pt | 关 | 44.6 | 59.1 | 112.7 | 0.12 | 0.44 |
| 8 / pt | 开 | 30.8 | 58.6 | 90.2 | 0.10 | 0.44 |
| 8 / 103 | 关 | 130.0 | 261.0 | 422.7 | 22.43 | 44.68 |
| 8 / 103 | 开 | 61.0 | 133.3 | 199.4 | 11.16 | 40.74 |

103 的 3 次单跑为：关 9.95/22.43/26.45 s，开 10.66/11.16/27.73 s——差异
完全由并发负载决定；threads=1 时 `worth_forking` 本就要求 `threads>1`，
门槛组不影响数学。因此 D4 保持默认关，候选值留在开关后面便于复测。

## 5. 风险 / 回滚

- R2 的未清零输入依赖 `pack_crop_with_scratch` 写满每个槽位；padding
  由显式 `fill(0.0)` 保证。新增 2 个单测（用 NaN 预填检测未写区）。
- 所有项都有独立 env 开关；任意输出异常可全量回退：
  `ANYDOC_ZD_R2=0 ANYDOC_ZD_R3=0 ANYDOC_ZD_D3=0 ANYDOC_ZD_D4=0`。
- R3 只改 `rec_shards`；`ANYDOC_QPPOCR_REC_SHARDS` 可强制旧值（12/4）。
- D4 默认关，不影响现有行为。
- 未改版本号，未 push/tag/NAS；V10 容器验证结束后停止（kylin-v4 未触碰）。
