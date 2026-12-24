# fork 级 det kernel 深挖（item 230）

- 日期：2026-12-24
- 分支：`opt/zd-detkernel`，起点 `a7a7a0d`（vendored qppocr fork 94cb7c2 + D1/D2/D3）
- 工作树：`/Users/esc/orca/workspaces/anydoc/zd-detkernel`
- 构建机：kylin-v10 容器（aarch64，glibc 2.31）；运行机：`zd-kylin-v4`（glibc 2.23）
- 性质：det kernel 级优化，硬门槛为 det boxes f32 逐位 + 170 文件 qppocr MD 逐字节
- 提交：kernel `2d7b057` + 开关重构 `4051580` + stride-2 零拷贝 `a6d6803`（分支 tip 另含本报告副本提交）
- 引擎：`engine-zd-detkernel`，`bin/anydoc` sha256
  `509dade72644054fd9ba451622a6903e4ea3e093036a589ab91d7ada2b84121d`，
  max GLIBC 2.18，`anydoc 0.2.14 0.2.15-zd-detkernel2`
- 引擎路径：`kylin-v10:/root/engines/engine-zd-detkernel` 与
  `zd-kylin-v4:/root/engines/engine-zd-detkernel`（lib/models 复用
  engine-baseline-v4）
- 状态：交付完成

## 0. 结论

1. **主线「1x1 去 im2col/direct GEMM」在当前 fork 已经完成。** a7a7a0d 的
   1x1 s1 g1 直接走 `sgemm`；dense 3x3/2x2 已走 implicit GEMM（slab +
   per-row `sgemm_bptrs_serial`），没有 materialize patch。V4 profile 里
   3x3s2 已接近 NEON 峰值，1x1 主要受 DRAM 带宽限制。
2. **尝试增大 implicit GEMM 的 tile 高度（减少 slab 重复拷贝）→ 负收益，
   已回退。** 大 tile 让 slab 超出 L2，写出去再读回来；同进程 A/B
   0.70–0.94×。小 tile（2–4 行）在噪声内（≈1.0×）。不作为交付。
3. **交付项：depthwise 16 列 NEON 内核（`ANYDOC_ZD_DET_DW2=1`，默认关）。**
   每发 16 列、4 条独立累加链，隐藏 FMA 依赖；每个输出元素的 tap 顺序与
   原 4 列内核完全相同，kernel 级 f32 逐位相同。同进程 A/B：
   k5x5 1.95×、k3x3 1.26–1.75×（bit-exact）。
4. **engine 级零差异成立。** 4 个样本输入（005/103/135/page-text）的
   det box dump f32 位型逐位相同；170 文件 qppocr Markdown 与
   `/root/zd-baseline` **170/170**（rc 全同，103 命中既有合法变体）。
5. **engine 级 det 边际（indicative）：−3% ～ −6%**（005 −3.0%、
   135 −5.5%、page-text −15.2%、103 同负载轮 −3.1%），整页 OCR 变化
   在 −0.5% ～ −4%（宿主同时有 rec worker，绝对计时只作参考）。
6. **1x1 深挖结论：没有可交付的 direct GEMM 改动。** 现有路径已是
   direct `sgemm`（无 im2col/转置），K 序固定；M/N/panel 重排实测无
   可复现收益。stride-2 depthwise 零拷贝实现了并逐位证明（1.29×），
   但 s2 总量小，det 净收益只 ≈0.3%，默认关。**零差异 kernel 级新增
   空间 <1–1.5% det**；更大收益必须 f16/int8（改数值）。

## 1. V4 实测 op-level profile

`QPPOCR_PROF=1`，005-multipage 第 1 页，tiny det，10 线程，冷启动首轮
（kernel 36.8 ms，wall 37.0 ms，executor 0.5%）。top 项：

| op | ms | 判断 |
|---|---:|---|
| Conv 64->16 k3x3 @240x168 g1 s1 | 3.8 | implicit GEMM，slab 拷贝 + 短 M |
| Conv 32->64 k1x1 @240x168 g1 s1 ×3 | 3.5 | direct sgemm，DRAM 带宽 |
| Conv 32->16 k3x3 @480x336 g1 s2 | 2.5 | 已接近 NEON 峰值 |
| Conv 64->64 k5x5 @240x168 g64 | 1.9 | depthwise，FMA 依赖链 |
| Conv 64->32 k1x1 @240x168 ×2 | 1.7 | direct sgemm |
| Conv 48->96 k1x1 @120x84 ×2 | 1.6 | direct sgemm |
| Conv 64->128 k1x1 @120x84 ×2 | 1.2 | direct sgemm |
| depthwise 其余 3x3/5x5/s2 合计 | ≈2.3 | 本轮优化对象 |

合计 depthwise ≈ 5.2 ms / 36.8 ms（14%）。1x1 ≈ 10–11 ms，dense
3x3/2x2 ≈ 9 ms，其余 resize/concat/post ≈ 2–3 ms。与 2026-12-23 的
study profile（1x1 35.8%、depthwise 14.9%、dense im2col 24.7%）一致，
但 dense 的 im2col 已在 fork 中改成 implicit slab。

## 2. 改动与开关

### DET_DW2：depthwise 16 列 NEON 内核（交付，默认关）

- 开关：`ANYDOC_ZD_DET_DW2=1` 开启；未设 / `0` 关闭。`=8` 只开 8 列
  版本，保留作对照。只改 aarch64；x86 不受影响。
- 位置：`third_party/qppocr/qppocr-kernels/src/aarch64.rs`
  `depthwise_plane_padded_neon`。
- 做法：原内核每 4 列一条 25-tap FMA 依赖链；新内核每 16 列发 4 条
  独立累加链（每 tap 4 次 load + 4 次 FMA），尾部依次退到 8/4 列。
  每个输出元素的累加仍从 0 开始、按 ky→kx 相同顺序 `vfmaq`，bias 仍在
  循环后加一次。没有改任何权重/输入布局或 pad 逻辑。
- 逐位依据：改动只重排**互相独立**的输出列；K/tap 顺序不变。

### 已否决：implicit GEMM tile 高度（未提交）

在同一份 `conv2d_res_into` 中试过按 slab 实际大小放大 tile（1/2/4 MiB
预算）以及强制 2/3/4/6 行。k3x3s1 64->16 的同进程结果：

| 配置 | off ms | on ms | 比值 |
|---|---:|---:|---:|
| 1 MiB | 2.528 | 2.791 | 0.906 |
| 2 MiB | 2.462 | 2.824 | 0.872 |
| 4 MiB | 2.378 | 2.816 | 0.845 |
| 固定 2 行 | 2.603 | 2.586 | 1.007 |
| 固定 3 行 | 2.602 | 2.519 | 1.033 |
| 固定 4 行 | 3.082 | 2.635 | 1.170（off 为离群） |

结论：小 tile 的 slab（≈271 KB/块）留在 L2，写后立刻读；放大后 slab
出 L2，虽然总拷贝字节变少，DRAM 往返反而更多。代码已回退，不保留开关。

### 2.3 1x1 conv：现有路径已经是 direct GEMM（无可去 im2col）

- 路径：`group=1, kh=kw=1, s=1` 直接走 `sgemm_res(A=W[m,k], B=X[k,ohw])`，
  `B` 是 NCHW 的通道主序（行距 `ohw`），**没有 materialize patch，也没有
  transpose**（`QPPOCR_DENSE_T` 默认关）。det 的 1x1 大项也已被 D1 融成
  `ConvGeluPair`（2 个 GEMM 共享 tile 内中间张量）。
- K 累加顺序：每个输出元素固定 `k=0..c-1` 升序；aarch64 面板微内核按
  6 行 × 16 列条带、k 内层，整 32 列面板 bias 在链末加、非整面板尾列
  bias 提前（文件顶部已有位级约定）。M/N 分块只决定哪个 worker 算哪个
  (row-block, panel)，不改任何元素的 K 序列。
- M/N 重排实验（都已存在开关，默认不变）：
  `QPPOCR_GEMM_MB` = 512/1024/2048/4096 字节预算 → page-text 的
  `ConvGeluPair` 时间 6.8→7.1→8.8/9.5 ms（更差）；005 det 无一致收益。
  `ANYDOC_ZD_D1_TILE` = 16K(tile 32) / 32K(64) / 64K(128, 默认) /
  256K(512) / 1M(1024) → tile=64 在 page-text 偶见 −5%，但 005 +2%，
  1024 明显更差（中间张量出 L2）。**没有可复现收益，默认保持 128。**
- 结论：1x1 的零差异可调空间只在 M/N/panel 顺序，而它已经是带宽/冷输出
  受限（不是 im2col 拷贝）；本轮没有可交付的 1x1 改动。

### 2.4 stride-2 depthwise 零拷贝（新增，默认关）

- 开关：`ANYDOC_ZD_DET_DW0=1`；默认关。只接管 `sh==sw==2` 的 depthwise；
  s1 仍走 padded 路径（直读原行在 s1 上只打平，见 §4）。
- 位置：`qppocr-kernels/src/aarch64.rs::depthwise_plane_direct_neon` +
  `arch/mod.rs::depthwise_plane_direct` + `conv.rs` 分支。
- 做法：不建 padded 平面，逐输出行直接读原始 NCHW 行；越界纵向行指向
  一行零，横向边界列显式用 `0.0` 参与 FMA（不是跳过），因此与 padded
  路径的 `fma(w, 0.0, acc)` 位级等价（含 -0.0 符号）。内部列仍按
  16 列 × 4 累加链、ky→kx 顺序。
- 为什么只开 s2：s1 的源平面本来就在 L2，padded 只多写一小张平面；
  直读没有净收益。s2 的 padded 平面要按 2× 列距展开，省掉这次写才有
  1.3× 左右收益。

## 3. 逐位证据

### 3.1 kernel 级

- `det_dw_ab` 在 kylin-v10 上同进程交错跑 DW2 关/开，6 个 det 常用
  depthwise 形状全部 `bitexact`（输出 f32 bit pattern 全等）。
- 证明只来自「输出列互相独立」：16 列内核的每个输出元素仍按
  ky→kx 相同 tap 顺序、从 0 累加、最后加 bias；没有改输入/权重布局。

### 3.2 det box dump（V4，DW2 二进制 `05f0dde8…`；DW0 二进制 `509dade7…` 复验）

D1/D2=1；新引擎再加 `ANYDOC_ZD_DET_DW2=1`。box dump 文件逐字节比较：

| 输入 | det box dump sha256（前后 16 位） | 结果 |
|---|---|---|
| 005-multipage | `b29d3b4f7c5b941f…` | 逐位相同 |
| 103-nuaa_tupian | `47175feb99067497…` | 逐位相同 |
| 135-… | `a637e8ce0e11df17…` | 逐位相同 |
| page-text.png | `7df17642f514b942…` | 逐位相同 |

4 个输入的 Markdown 也与集成引擎相同（103 另一次运行命中了既有
`8bf5…` / `0845…` 两变体中的另一个，rc=0，属已知现象）。

### 3.3 开关矩阵（V4，四输入，qppocr）

`ANYDOC_ZD_DET_DW2` = default（未设）/ off（`0`）/ on（`1`），D1/D2 固定
开；12 次 rc 全 0（`/root/zd-dw2-matrix.tsv`），Markdown：

| 输入 | default | off | on |
|---|---|---|---|
| 005 | `2ef432…` | `2ef432…` | `2ef432…` |
| 103 | `08455c…` | `8bf5b8…` | `8bf5b8…` |
| 135 | `f7c8dc…` | `f7c8dc…` | `f7c8dc…` |
| page-text | `5b59ca…` | `5b59ca…` | `5b59ca…` |

103 的三个值都在既有两合法 hash 内，rc 与 baseline 一致；其余三输入
三档完全一致。

### 3.4 170 文件语料（qppocr）

`/root/zd-detkernel.py`（D1/D2/DW2 全开）vs `/root/zd-baseline`：
**170/170 PASS**，rc 全部与 baseline.tsv 一致，rc=0 的 Markdown
SHA-256 相同；103 的两种既有合法 hash 均接受。最终二进制 `509dade7…`
上 `DW0=0` 与 `DW0=1` 各重跑一遍：**两次都是 170/170**。

### 3.5 DW0 的 det box dump（最终二进制）

D1/D2=1、DW2=1、DW0=1（s2 depthwise 走零拷贝）vs 集成引擎：
005/103/135/page-text **4/4 box dump 逐字节相同**；Markdown 4 个中
3 个相同，103 命中既有 `8bf5…`/`0845…` 两变体之一。

### 3.6 DW0 开关矩阵（V4，四输入，qppocr）

`ANYDOC_ZD_DET_DW0` = default / `0` / `1`（D1/D2/DW2 固定开）：
12/12 rc=0；005、135、page-text 三档 hash 完全一致，103 三档均落在
既有两合法 hash（`/root/zd-dw0-matrix.tsv`）。

## 4. A/B

### 4.1 kernel 级同进程（kylin-v10，10 线程，11 轮中位）

`det_dw_ab`：同一进程内交错跑 DW2 关/开，输出逐位比较。

| shape | off ms | on ms | 加速 | 结果 |
|---|---:|---:|---:|---|
| dw 64->64 k5x5 @240x168 | 1.150 | 0.590 | 1.95× | bitexact |
| dw 32->32 k3x3 @240x168 | 0.288 | 0.169 | 1.71× | bitexact |
| dw 64->64 k3x3 @60x42 | 0.142 | 0.081 | 1.75× | bitexact |
| dw 48->48 k3x3 @120x84 | 0.127 | 0.091 | 1.39× | bitexact |
| dw 160->160 k3x3 @30x21 | 0.101 | 0.068 | 1.49× | bitexact |
| dw 32->32 k3x3 @240x168 s2 | 0.506 | 0.401 | 1.26× | bitexact |

8 列版本（`=8`）也有 1.09–1.53×，但 16 列全面更好。

### 4.2 engine 级 det（V4，D1/D2 固定开，5 轮/3 轮交错）

同进程 kernel A/B 之外，用 `QPPOCR_PROF=1` 提取每个 det 前向的
`kernel` ms，按输入求和；每个输入两引擎交替（顺序逐轮交换）跑 3 轮、
5 轮各一组。宿主有并行 rec worker，load 4.7–12，绝对值和个别轮次
会被拉偏；取中位数并只把「同负载轮」当强证据：

| 输入 | 集成 det ms | detkernel det ms | 变化 | 备注 |
|---|---:|---:|---:|---|
| 005（8 页） | 214.5 | 208.0 | **−3.0%** | 3 轮，全程同负载 |
| 135（608 页） | 24991 | 23612 | **−5.5%** | 3 轮中位；高负载轮 −3.5%/−6.4% |
| page-text（1 页） | 21.7 | 18.4 | **−15.2%** | det 占比高 |
| 103（60 页） | 1193 | 1156 | −3.1% | 只取同负载第 0 轮；后两轮 load 突变 |

第一次 5 轮高负载（load 8–12）对照组里，135 det 中位 −15.7%，
说明 CPU 争用时 16 列内核的指令数优势更明显；该组不作为主证据。

整页（QPPOCR `ocr=` 中位）：005 −2.6%、page-text −2.3%、135 −4.3%
（wall），103 同负载轮 +0.1%。均标 indicative。

### 4.3 DW0 stride-2 零拷贝（同进程成对，11 轮中位）

`det_dw_ab` 每个 variant 的 off/on 只差一个开关，逐位比较：

| 对照 | shape | off ms | on ms | 比值 |
|---|---|---:|---:|---:|
| 16 列 vs 4 列 | dw 64 k5x5 @240x168 s1 | 1.157 | 0.608 | **1.90×** |
| 16 列 vs 4 列 | dw 32 k3x3 @240x168 s1 | 0.258 | 0.173 | 1.49× |
| 16 列 vs 4 列 | dw 32 k3x3 @240x168 s2 | 0.575 | 0.410 | 1.40× |
| 零拷贝 vs 16 列 | dw 64 k5x5 @240x168 s1 | 0.565 | 0.581 | 0.97× |
| 零拷贝 vs 16 列 | dw 32 k3x3 @240x168 s1 | 0.182 | 0.170 | 1.07× |
| 零拷贝 vs 16 列 | dw 32 k3x3 @240x168 s2 | 0.426 | 0.330 | **1.29×** |
| 零拷贝 vs 16 列 | dw 16 k3x3 @31x19 s2 | 0.010 | 0.013 | 0.79× |

所有行 `bitexact`。s1 基本打平（0.97–1.07×），s2 大形状 +29%；
小 s2（31×19）被建零行/尾列开销拖慢。det 里 s2 depthwise 总量只有
≈0.35 ms/图，按 1.29× 估 **≈0.08–0.12 ms（det 0.3%）**，低于
engine 级噪声，故 DW0 默认关、不并入 DW2。

## 5. 零差异上限 / 超越零差异选项粗估

### 零差异剩余空间（明确结论）

- **1x1：0%。** 已经是 direct `sgemm`（无 patch/转置），K 序固定；
  M/N/panel 重排（GEMM_MB、D1 tile）都试过，无可复现收益。成本是
  冷输出/DRAM，且大项已被 D1 融合。
- **depthwise pad 消除：≈0.3% det。** 已实现并逐位证明；s1 打平，
  s2 大形状 1.29×，但 s2 总量只有 0.35 ms/图，净收益 0.1 ms 级，
  低于测量噪声，默认关。
- **dense implicit GEMM tile：0 或负。** slab 放大出 L2（§2 已列），
  小 tile 在噪声内；不再尝试。
- **pre/post：未动。** profile <5%，且不在本轮 kernel 范围。
- **结论：在 a7a7a0d 图上，零差异 kernel 级新增空间 <1–1.5% det**
  （DW2 的 3–6% 已在上一轮交付）。研究里 2–4% 的估计来自「1x1 仍有
  im2col」的错误前提；实际 fork 已经 direct，无法再靠重排拿到。
- **超过零差异：** f16 1.3–1.6×、int8 2–3×、Winograd ≈5% 但改数值，
  都需要完整 170 文件 + box + 表格 cell 回归门禁，本轮不实施。

### 超越零差异（只评估，未实施）

- **f16**：study 估算 det 1.3–1.6×；需改输出并建立 170 文件 + det box +
  表格 cell 的完整回归门禁，本轮时间盒不覆盖。
- **int8**：理论 2–3×，但 det 概率图/框坐标对量化误差敏感，校准与
  回归成本最高。
- **Winograd**：只覆盖 1 个 3×3s1（理论 ≈5% det），且改数值，性价比低。
- NHWC（depthwise 慢 4.6–4.8×）与纯调度阈值（D4 判噪声先例）不建议。

## 6. 风险与未覆盖

- **并发负载**：A/B 期间另一个 rec worker 在跑整语料，宿主 load
  4.7–12；整页与 engine 级 det 计时只作 indicative，主证据是同进程
  kernel A/B（kylin-v10，11 轮中位）。
- **平台覆盖**：DW2 只改 aarch64 NEON；x86 AVX2 路径保持原样（开关
  在 x86 上无效果），未在 x86 上验证。
- **形状覆盖**：16 列内核要求 `ow>=16`，8/4 列尾部与 `ow<4` 标量回退
  都保留；`sw` 只支持 1/2（与原内核一致，det 全部命中）。
- **默认关闭**：交付保持 `ANYDOC_ZD_DET_DW2` 默认关；证明后可把默认
  改成开，但本分支按硬门槛不默认开。回滚：不设该变量即原路径。
- **未做**：depthwise pad 消除、direct 1x1 进一步手写、pre/post 深挖、
  f16/int8/Winograd 实施。
- 未 push / 未 tag / 未动 NAS / 未写 /vol1 / 未改语料与 `/root/zd-baseline`。
