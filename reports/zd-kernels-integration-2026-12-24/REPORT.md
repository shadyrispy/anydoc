# 零差异 OCR kernel 集成（item 230 收口）

- 日期：2026-12-24
- 状态：交付完成
- 集成分支：`opt/zd-integrated`
- 代码/构建 tip：`91d49e9`（报告随后提交）
- 引擎：`engine-zd-kernels-v4`
- 运行环境：Kylin V4 容器 `zd-kylin-v4`，glibc 2.23
- 约束：不 push、不 tag、不动 NAS、不写 /vol1、不发布

## 0. 结论

1. **零差异成立。** 四输入上，旧组合、四个新开关单独开、全开组合的
   Markdown 全部与基线一致；det box f32 在 005/103/page-text 原始 dump
   逐字节相同，135 用 `--threads 1` 串行化 append 后也逐字节相同
   （`a637e8ce…`）。全语料 qppocr 旧组合 **170/170**、全开 **170/170**。
2. **推荐的零差异组合是旧 D1/D2 + `DET_DW2=1` + `DET_DW0=1` + `R4=1`，
   `REC_HEADBATCH` 保持关。** 四输入按页加权 OCR
   **111.429 → 105.176 ms，−5.61%**；四个输入全部不回退。
3. **仍未达到 −8%。** 距目标还差 **2.39 个百分点**。全语料 qppocr
   clean-start wall **66.786s → 64.139s，−3.96%**，没有回退。
4. **DW2 是主要新增收益。** 相对上一轮 base，四输入加权
   **OCR −2.18%、CPU −3.30%**；DW0/R4 边际分别为 −0.53%/−0.77%，
   `REC_HEADBATCH` 为 +2.29%（变慢，默认关）。
5. **零差异 kernel 空间基本到顶。** det 剩余 **<1–1.5% det**；rec 1×1
   已达到单核 FP32 峰值约 93–96%，零差异剩余是“个位数 % rec”，主要在
   输出头/stem 结构而非新 kernel。超越零差异只能转向 f16/int8（改数值，
   本轮未实施）。

## 1. 分支与合并

- 起点：`a7a7a0d`（上一轮 P0 + R1 + D1/D2 集成）。
- det kernel：`opt/zd-detkernel`，tip `86851c5`；新开关 `DET_DW2`、
  `DET_DW0`，默认关。
- rec kernel：`opt/zd-reckernel`，tip `8a3c238`；新开关 `R4`、
  `REC_HEADBATCH`，默认关。
- 集成：
  - `e616d05`：合并 `opt/zd-detkernel`，无冲突。
  - `91d49e9`：合并 `opt/zd-reckernel`，无冲突。
- 合并后原有 R1/R2/R3/D1/D2/D3 代码与开关仍完整；新增开关名和默认值
  未改。
- 验证：`cargo test --lib` **559 passed / 0 failed**；
  `cargo test -p qppocr-kernels --lib` **5 passed**；clippy 仅保留既有
  `anydoc` 与 qppocr-kernels malloc/free 告警，无新增告警。

## 2. 构建

构建机：`kylin-v10`（aarch64，容器 glibc 2.31）；源码从 `91d49e9`
`git archive` 到容器，复用既有 `scripts/build-glibc223.sh`、`/tmp/sysroot223`
和 `/root/cargo-target`。

```sh
cd /root/zd-kernels-src
CARGO_TARGET_DIR=/root/cargo-target \
  bash scripts/build-glibc223.sh \
    --sysroot /tmp/sysroot223 \
    --work /root/zd-kernels-build \
    --out /root/engines/engine-zd-kernels-v4 \
    --pdfium /root/anydoc-v4-p20-build/old/lib/libpdfium.so \
    --build-id 0.2.15-zd-kernels-v4 --commit 91d49e9

RUSTFLAGS="-C linker=/root/zd-kernels-build/cc223" \
ANYDOC_BUILD_ID=0.2.15-zd-kernels-v4 \
CARGO_TARGET_DIR=/root/cargo-target \
  cargo build --release --target aarch64-unknown-linux-gnu \
    --bin anydoc --features mnn
```

| 项 | 值 |
|---|---|
| `bin/anydoc` SHA-256 | `cf39bd959ba69c108b0e6c82ed1a1809fd13023650e7463a31075d00650347ab` |
| max GLIBC（主程序） | 2.18 |
| max GLIBC（MNN bridge） | 2.18 |
| `--version` | `anydoc 0.2.14 0.2.15-zd-kernels-v4` |
| V4 路径 | `/root/engines/engine-zd-kernels-v4` |
| 宿主备份 | `/tmp/engine-zd-kernels-v4-20261224` |

布局与 `engine-baseline-v4` 一致；`lib/`、`models/` 复用基线 V4 bridge/
模型。冒烟：005 qppocr rc=0、Markdown 5678 bytes。

## 3. 零差异验证

### 3.1 四输入（005 / 103 / 135 / page-text）

基础组合沿用上一轮：`ANYDOC_ZD_D1=1 ANYDOC_ZD_D2=1`。新开关逐个加在
基础组合上；“all”同时打开四个新开关。MD 与基线路径逐字节比较；det box
与同版本 base 配置的 f32 dump 逐字节比较。

| 配置 | 005 | 103 | 135 | page-text |
|---|---|---|---|---|
| base（新开关默认关） | PASS | PASS | PASS | PASS |
| `DET_DW2=1` | PASS | PASS | PASS | PASS |
| `DET_DW0=1` | PASS | PASS | PASS | PASS |
| `R4=1` | PASS | PASS | PASS | PASS |
| `REC_HEADBATCH=1` | PASS | PASS | PASS | PASS |
| all（四个新开关全开） | PASS | PASS | PASS | PASS |

103 在所有配置都落在既有 `8bf5…` / `0845…` 白名单内。135 的 box dump
是多个并行 worker 对同一 append 文件做多次 `write!`，原始块顺序天然交错；
用 `--threads 1` 串行化后，base/DW2/DW0/R4/HB/all 六次 dump 全部等于
`a637e8ce0e11df179786bb3d7d2e08916ed4e90239726dc5ad5a2dfc47b068d5`。
这是调试输出写入顺序问题，不是 det 数值差异。

### 3.2 全语料 170

| 配置 | 一致数 | 说明 |
|---|---:|---|
| base（D1/D2） | **170/170** | rc 与基线相同，rc=0 MD SHA-256 相同 |
| all（四个新开关全开） | **170/170** | 同上 |

103 在两个全语料跑中分别命中既有两变体：base 为 `08455c6e…52f6b3c`，
all 为 `8bf5b860…fff12f`；两者均是白名单。

## 4. 开关矩阵与 A/B

### 4.1 四输入 5 轮交错 A/B

基线 `engine-baseline-v4` 与 kernel 引擎交替轮换顺序；每轮提取
`--timing` 的每页 `ocr=` 中位，再取 5 轮中位。CPU 为
`RUSAGE_CHILDREN` user+sys；四输入按页数（8/37/40/1）加权。

| 配置（相对基线） | 加权 OCR | 加权 CPU |
|---|---:|---:|
| base（上一轮 D1/D2） | −1.54% | −0.87% |
| DW2 | −3.69% | −4.14% |
| DW0 | −2.07% | −0.96% |
| R4 | −2.30% | −1.42% |
| REC_HEADBATCH | **+0.71%** | −1.41% |
| all（四个全开） | −4.48% | −5.01% |
| **rec（DW2+DW0+R4）** | **−5.61%** | **−5.16%** |

`rec` 的逐输入结果（同一次 5 轮交错）：

| 输入 | 基线 OCR ms | rec OCR ms | 变化 |
|---|---:|---:|---:|
| 005 | 66.65 | 65.52 | **−1.70%** |
| 103 | 131.54 | 124.27 | **−5.53%** |
| 135 | 102.84 | 96.38 | **−6.28%** |
| page-text | 70.59 | 66.37 | **−5.98%** |

新开关相对上一轮 base 的边际（四输入加权）：

| 新开关 | OCR 边际 | CPU 边际 | 判断 |
|---|---:|---:|---|
| DW2 | −2.18% | −3.30% | 明确收益，推荐 |
| DW0 | −0.53% | −0.10% | 小幅正收益，推荐组合保留 |
| R4 | −0.77% | −0.55% | 小幅正收益，推荐组合保留 |
| REC_HEADBATCH | +2.29% | −0.55% | OCR 变慢，不推荐 |
| all | −2.98% | −4.18% | all 中 HB 拖累，故推荐 rec |

**目标回答：**推荐组合整页 OCR 提升 **5.61%**，四个输入均未回退；
距 −8% 还差 **2.39 个百分点**（还需在 105.18 ms 上再降约 2.8 ms，
或相对基线再降 2.39%）。

### 4.2 全语料 wall

qppocr 170 行，基线跑完后再跑推荐组合，clean-start；起始宿主 load
**1.58**、V4 load **0.52**。两轮串行本身会抬高结束负载，故为
clean-start/indicative。

| 引擎 | 总和 | 中位/文件 | rc 非零 |
|---|---:|---:|---:|
| baseline | 66.786s | 5.85ms | 4 |
| rec | 64.139s | 6.50ms | 4 |

- 总和 **−3.96%**，全语料 qppocr wall **没有回退**。
- 逐文件配对中位为 +4.78%，被大量毫秒级 OFD/文本文件主导；总和和
  rc 校验才是本轮 wall 结论。

## 5. 推荐默认组合与回滚

推荐生产环境（其余旧开关保持上一轮默认）：

```sh
ANYDOC_ZD_D1=1
ANYDOC_ZD_D2=1
ANYDOC_ZD_DET_DW2=1
ANYDOC_ZD_DET_DW0=1
ANYDOC_ZD_R4=1
# ANYDOC_ZD_REC_HEADBATCH 保持未设/0
```

R1/R2/R3/D3 默认开；D4、REC_HEADBATCH 默认关。

| 开关 | 默认 | 回滚 / 说明 |
|---|---|---|
| `ANYDOC_ZD_OLD_RECHEAD=1` | 新融合头开 | 设 1 回旧 rec 头 |
| `ANYDOC_ZD_R2=0` | 开 | 设 0 关闭 |
| `ANYDOC_ZD_R3=0` | 开 | 设 0；`ANYDOC_QPPOCR_REC_SHARDS` 优先 |
| `ANYDOC_ZD_D3=0` | 开 | 设 0 关闭 |
| `ANYDOC_ZD_D4=1` | 关 | 保留实验开关，默认不开 |
| `ANYDOC_ZD_D1=1` / `D2=1` | 关 | 推荐组合显式开 |
| `ANYDOC_ZD_D1_TILE` | 65536 | 调优覆盖 |
| `ANYDOC_ZD_DET_DW2=1` | 关 | 不设 / 0 回原 depthwise |
| `ANYDOC_ZD_DET_DW0=1` | 关 | 不设 / 0 回原 stride-2 depthwise |
| `ANYDOC_ZD_R4=1` | 关 | 不设 / 0 回标量 argmax |
| `ANYDOC_ZD_REC_HEADBATCH=1` | 关 | 保持关；实测 OCR 变慢 |

代码默认值未改，以上是生产环境推荐组合；新开关都可独立回滚。

## 6. 零差异上限与超越零差异

### 6.1 det kernel

- 1×1 已经是 direct `sgemm`，无 im2col/转置；M/N/panel 重排无收益，
  D1 已把大项融合。
- DW2 已交付 3–6% det 级收益；stride-2 depthwise 只剩约 0.35ms/图，
  DW0 的上限约 det 0.3%。
- pad/tail、dense tile、pre/post 剩余很小。**零差异 det kernel 新增空间
  <1–1.5% det。**

### 6.2 rec kernel

- rec 1×1 单线程 84–91 GFLOP/s，引擎内 `ConvGeluPair` 折算为单核峰值
  的 93–96%；1×1 零差异上界基本到顶。
- 输出头页级合批（REC_HEADBATCH）已实现并零差异，但阶段屏障与拷贝导致
  整页慢 1–3%，不作为默认。
- 剩余可在逐位约束下挖的是“个位数 % rec”，主要集中在 stem direct conv
  与结构重组，不是新的通用 kernel。

### 6.3 超越零差异（只估算，未实施）

- det：f16 约 1.3–1.6×；int8 约 2–3×；Winograd 约 5% det，均改数值。
- rec：f16/混合精度约 −25–30%；int8 约 −25–40%，但 logits/confidence
  位型必变，需要重新标定阈值并建立完整文本回归门禁。
- 因此继续在“逐位相同”门槛内追 −8% 不现实；若必须达标，应走量化精度
  评审，而不是再接零差异 kernel。

## 7. 风险与未覆盖

1. **性能目标未达。** 推荐组合 −5.61%，差 −8% 2.39 个百分点；这是
   零差异约束下的实际结论，不应把 V10 的单项微基准收益直接相加。
2. **135 box dump 的并行交错。** 默认多线程 dump 不能直接按文件 hash
   比较；本轮用 `--threads 1` 串行化证明 f32 逐位相同。产品 Markdown
   不受影响。
3. **page-text 不在 170 文件语料中。** 使用
   `tests/serve-data/page-text.png` 作为补充样本。
4. **噪声。** 起始 load <2，但全语料串行结束时 load 升高；整页 OCR
   使用同进程分段计时和 5 轮中位，CPU 作兜底。REC_HEADBATCH/DW0 的
   小边际仍受 ±1% 噪声影响。
5. **未实施量化。** f16/int8/Winograd 没有代码、没有精度回归，只是
   路线粗估。
6. **MNN 不参与性能。** 本轮只改 qppocr；MNN 未计时。

## 8. 容器清理

- `kylin-v10` 构建完成后停止。
- `zd-kylin-v4` 中无活动的 anydoc/zd-*.py 计时或构建进程；保留引擎、
  零差异输出与原始计时文件供复核。`ps` 仍可见 PID 366595 的 anydoc
  `<defunct>` zombie（PPID 1，创建于本任务开始前），不耗 CPU/内存；
  PID 1 为 `tail -f /dev/null` 不会主动 reap，未为清理它重启 V4。
- 未动 `slint-fidelity`、语料、`/root/zd-baseline`。
- 未 push、未 tag、未动 NAS、未写 `/vol1`、未发布。
