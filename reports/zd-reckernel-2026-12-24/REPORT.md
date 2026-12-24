# rec kernel 级深挖（item 230，owner 选择继续深挖）

- 日期：2026-12-24
- 工作树/分支：`/Users/esc/orca/workspaces/anydoc/zd-reckernel` · `opt/zd-reckernel`，起点 `a7a7a0d`，代码提交 `e766f33`（引擎即此源构建），报告另提交
- 引擎：`engine-zd-reckernel`（bin sha256 `09ba7d06950a1449b3895545971fbca1fa85ad9ceb0734c69ce73ac4c6c2806f`，
  `anydoc 0.2.14 v4-zd-reckernel`，max GLIBC **2.18**）
- 对照：`engine-zd-integrated-v4`（a7a7a0d 原样）、`engine-baseline-v4`（绝对值）
- 设备：`zd-kylin-v4`（Kylin V10 / aarch64 / glibc 2.23，10 vCPU）；构建 `kylin-v10`
- 约束：不 push/tag/NAS、不写 /vol1、不动 slint-fidelity、不改语料与 `/root/zd-baseline`

## 0. 结论

1. **rec 1×1 已经在零差异上限附近，不是 im2col 问题。** rec 走 NCHW 的
   1×1 直连 sgemm（无 im2col；`QPPOCR_PROF` 的 rec 表 im2col **0.0 MB**，
   仅补零 1.9 MB）。实际形状微基准：**单线程 84–91 GFLOP/s**；引擎里
   `ConvGeluPair` 的 1×1 折算 81–84 GFLOP/s（**≈ 单核峰值的 93–96%**）。
   改 direct GEMM 不再有可回收的拷贝，**K 累加顺序无须动**（本来就
   `k=0..K-1` 升序单链，bias 在 store 后加）。
2. **平台真正缺的是“多核”而不是“单核”。** 同形状 10 线程 sgemm 只有
   **200–343 GFLOP/s（2.9–3.9×）**；rec 每页 12 条 batch 的串行工作量
   176 ms 对 rec 墙钟 32.6 ms = **5.4× 并发**。这台 10 vCPU 实际可用的
   FP32 吞吐约 3–5 个核当量，rec 的“逐行并行 + 行内串行”已经把它吃满。
3. **剩下的零差异余量只有“头”和“3×3 stem”两块，而且是内存/调度型。**
   单行 14.7 ms 的构成：1×1 融合对 9.0 ms（61%，已到峰值）、输出头
   3.3 ms（22%）、3×3 stem 1.3 ms（9%）、其它 0.9 ms。输出头单独微基准
   = matmul 1.07 ms + fused softmax/argmax 0.156 ms = 1.23 ms，引擎内
   3.3 ms → **2.7× 的差不在算子本身**，最可能是 12 个分片线程并发流式
   同一份 2.2 MB 分类权重，跨核 L2 不复用、L3 互相挤占（未在本轮修复）。
4. **本轮落地一项新的、逐位可证的微优化 `ANYDOC_ZD_R4`（缺省关）**：
   把输出头最后的 `argmax(ev·inv)` 标量严格扫描换成 NEON 两遍扫描
   （`vmaxq` 求值 + 首个等值下标），p_argmax/下标**逐位相同**。该 pass
   82×6906 在安静机器上 0.156 → 0.111 ms（−29%），但只占 rec 单行
   0.3%；**rec 级/整页 A/B 分辨不出来（±2–4% 噪声），本轮不做提速声明**。
5. **零差异硬门槛全部通过**：4 输入 conf dump 位型、170 文件 MD 逐字节
   （R4=1）。详见 §3。
6. **进一步提速只能走非逐位路线**（int8/f16），粗估见 §6。

## 1. V4 实测 rec 级 profile

方法：`QPPOCR_PROF=1`（executor 自带 per-op 累计；每个分片会话独立打印，
取**会话首块**= 单次 run）。输入 `005-multipage.pdf` 第 1 页可读 12 个分片
batch，下表是其中一个 run（14.7 ms，行宽 660 → T=82）：

| 节点 | 次数 | ms/run | 备注 |
|---|---:|---:|---|
| ConvGeluPair [1,160,3,165] | 4 | 5.0 | 160↔320 的 1×1 对（D1） |
| FusedClassifier [1,82,2] | 1 | 3.3 | R1 融合头（matmul+softmax+argmax） |
| ConvGeluPair [1,96,6,165] | 3 | 2.6 | 96↔192 |
| ConvGeluPair [1,48,12,165] | 2 | 1.4 | 48↔96 |
| Conv 24→48 k3×3 @24×330 s2 | 1 | 0.7 | stem |
| Conv 3→24 k3×3 @48×660 s2 | 1 | 0.6 | stem |
| Conv 48→48 k3×3 dw @12×165 | 1 | 0.2 | dw |
| 其余（dw 96/160、pool、Transpose、Squeeze、SE 1×1） | — | ≈0.9 | 单点均 ≤0.15 |
| **合计** | | **14.7** | |

FLOP 记账（从 ONNX 权重形状 + 特征图尺寸推出，单行 48×660）：

- 1×1 合计 **≈600 MFLOP**（三档：1980 px×48↔96、990 px×96↔192、
  495 px×160↔320；含 SE 的 1×1 极小项）
- 输出头 matmul **93 MFLOP**（82×80×6906 + 82×160×80）
- 3×3 stem **≈45 MFLOP**；dw 合计 <5 MFLOP

单线程 sgemm 微基准（`qppocr-kernels/tests/gemm_bench.rs` 新增
`rec_tiny_shapes` / `rec_head_softmax_r4`，kylin-v10 原生 aarch64）：

| 形状 (M,N,K) | 串行 ms | 串行 GFLOP/s | 10 线程 GFLOP/s |
|---|---:|---:|---:|
| 320,495,160 | 0.57 | 88.9 | 239.8 |
| 160,495,320 | 0.60 | 84.5 | 236.6 |
| 192,990,96 | 0.41 | 88.8 | 261.4 |
| 96,990,192 | 0.41 | 88.6 | 261.4 |
| 96,1980,48 | 0.20 | 90.1 | 250.9 |
| 48,1980,96 | 0.20 | 91.4 | 258.2 |
| 82,6906,80（头） | 1.07 | 84.3 | 343.4 |

判断：**单核峰值 ≈ 91 GFLOP/s**（f32/NEON，和 `asimdfhm`/`i8mm` 无关）。
把上面 1×1 的 7 个形状按次数加权，串行合计 7.94 ms，引擎实测 9.0 ms →
1×1 的效率 **88–96%**（余下是 fork/边界/端到端缓存效应）。
**1×1 没有“去 im2col”可赚**：rec 的 1×1 分支直接
`C[M,ohw] = W[M,C] · X[C,ohw]`，`X` 就是 NCHW 特征图本身，K 链逐元素升序，
bias 在 store 阶段最后加；任何“reshape/direct”都只是同一个循环换写法。

平台并发判断：10 线程 sgemm 只有 2.9–3.9×（上表）。rec 阶段
`12 batch × 串行节点时间 / rec 墙钟` 在 005 上是 176/32.6 = **5.4×**，
即“逐行并行”的调度已经压到了这台机器真实可用的 FP32 吞吐上限附近
（12 分片线程 + 每片 2 参与者的池本来就会互相挤占）。

## 2. 改动与开关

### 2.1 `ANYDOC_ZD_R4`：输出头 argmax 向量化（**缺省关**）

- 位置：`third_party/qppocr/qppocr-kernels/src/aarch64.rs`
  （`argmax_scaled_neon`）+ `par.rs`（一次缓存的环境开关）。
- 旧路径：softmax 后对 `ev·inv` 做标量严格 `>` 扫描（`ctc_decode` 同语义，
  平局取首个）。
- 新路径：两遍 NEON —— `vmaxq(row·inv)` 求最大 scaled 值，再取第一个
  `row·inv == max` 的下标；两者都是**同一批 mul 结果**，`max` 与
  “首个等值”合起来就是“第一严格最大”，因此 p 与下标逐位相同。
- 默认关；`ANYDOC_ZD_R4=1/on/true/yes` 打开。关闭时走到与旧路径逐字相同的
  `argmax_scaled_scalar`（不是“另一份实现”）。

### 2.2 未落地（探明后判定不值得）

- **1×1 direct/reshape**：见 §1，rec 本就是 direct sgemm，单核 93–96%，
  没有 im2col 可去。
- **3×3 stem direct（去 im2col）**：stem 合计 1.3 ms（9%），im2col 只要
  ~0.2 MB/行；GEMM 侧已 67 GFLOP/s（K=27 的窄 K 尾块），收益上界
  ~0.3–0.5 ms/行（2–3% rec），且要重写“按 (c,ky,kx) 升序 + bias 末加”的
  累加链才能逐位——本轮时间不够，列为可选项。
- **输出头权重共享/合批**：12 个分片并发流同一份 2.2 MB 权重是 3.3 ms 的
  主要嫌疑（算子单独 1.23 ms），但把“头”跨行合批要在分片 barrier 后做
  一个页级 GEMM，属流水线结构改动（且容易触碰“rec 合批”禁忌），未做。

## 3. 逐位证据

### 3.1 四输入：conf/argmax 位型 + Markdown

方法：`ANYDOC_ZD_RECHEAD_CONF_DUMP=<path>` 把每个 token 的
`(p_argmax bits, idx)` 写入文件（分片完成顺序追加，**必须排序后比**）。
`K` = `engine-zd-reckernel`，`I` = `engine-zd-integrated-v4`；均带
`ANYDOC_ZD_D1=1 D2=1`。

| 输入 | token 数 | K off sortconf | K on sortconf | I off/on | MD（K off / K on / I） |
|---|---:|---|---|---|---|
| 005-multipage | 8,369 | `1ad1f44dc20452cd` | `1ad1f44dc20452cd` | 同 | `2ef432114df5f43f` ×3 |
| 103-nuaa_tupian | 128,162 | `de777588726c779e` | `de777588726c779e` | 同 | `8bf5b860…`（K on 该次命中既有另一变体 `08455c6e…`，见下） |
| 135-zcy-contract | 103,612 | `19876e4fddd75078` | `19876e4fddd75078` | 同 | `f7c8dcf4a1c6d61a` ×3 |
| page-text.png | 1,493 | `f3f2da0eed37272b` | `f3f2da0eed37272b` | 同 | `5b59caf04e30d60d` ×3 |

→ **R4 关闭/打开、以及新引擎 vs 集成引擎，逐 token confidence/argmax
位型全部相同**（排序后 12 个 hash 两两相等）。

**103 的 Markdown 变体说明**：conf 位型完全相同的前提下，K-on 单次命中了
`08455c6e…`（集成报告 §3 记录的既有合法变体之一）；同一输入在 170 文件
跑测（R4=1）里仍是 `8bf5b860…`。这是模型输出之后（覆盖行恢复/空格插入）
的既有非确定性，与 R4 无关——若 R4 改了什么，conf 位型不可能全同。

### 3.2 170 文件语料（R4=1）

`/tmp/corpus170.py`：逐文件跑 `engine-zd-reckernel`（`R4=1 D1=1 D2=1`），
与已验过的 `/root/zd-integrated/qppocr` 比 rc + Markdown SHA-256
（参考 rc 取自 `/root/zd-integrated.tsv`）：

- **170/170 通过**：166 个 rc=0 文件 MD 逐字节相同；4 个
  rc≠0（000/089 corrupt、001/091 encrypted）rc 与参考相同、无输出。
- 103 命中 `8bf5b860099e31a192252198b1d3faf8d7630bc4e67d1eac15f877f614fff12f`。
- 首轮脚本有 24 个非 ASCII 文件名的 tsv key 编码不匹配（macOS NFD），
  用 `utf-8/surrogateescape` 重算后为 0 例失败（见 raw/corpus170.txt）。

### 3.3 单元测试（aarch64 原生）

- `activation::tests::zd_r4_argmax_matches_scalar_scan`：`inner ∈
  {8,9,13,37,64,257,6906}` × bias 1/len、三处同值平局、全相等行，
  p/idx 与整行 ev 的 `to_bits()` 全部相同。
- `activation::tests::softmax_bias_argmax_pairs_matches_old_bits`（既有）
  继续通过（R4 缺省关）。
- `gemm_bench::rec_head_softmax_r4`：真实 82×6906 上 R4=0/1 的
  `pairs_hash` 都是 `c3f6a74fc49bfff4`。

## 4. 性能 A/B

### 4.1 同进程交错（5 轮中位数，indicative）

`/tmp/ab2.py`：`I` 与 `K(R4=1)` 每轮交替，取每页 `--timing` 的 `rec=`/
`ocr=` 中位数再取 5 轮中位数。**测试期间另一个 det worker 的
`/root/zd-det-ab.py` 正在跑**（宿主/容器 load 高，且 135 单文件过大被
跳过），所以绝对值和差值都只作 indicative：

| 输入 | I rec ms | K rec ms | Δrec | I ocr ms | K ocr ms | Δocr |
|---|---:|---:|---:|---:|---:|---:|
| 005 | 36.11 | 36.81 | +2.0% | 89.63 | 88.70 | −1.0% |
| 103 | 110.89 | 107.88 | −2.7% | 160.05 | 157.84 | −1.4% |
| page-text | 48.71 | 50.71 | +4.1% | 82.00 | 88.98 | +8.5% |

差值符号不一致、量级就是噪声；**与预期一致**（R4 只动 softmax 之后
0.156 ms 的 argmax pass，rec 单行 14.7 ms 的 0.3%）。本轮**不宣称 rec 级
提速**；R4 的价值是 kernel 级 0.156→0.111 ms 且逐位可证。

**135 未做 A/B**（单文件墙钟过长；只做了 conf/MD 位型验证）。

### 4.2 kernel 级微基准（安静窗口，kylin-v10）

| 项 | 结果 |
|---|---|
| rec 1×1 单线程 | 84.5–91.4 GFLOP/s（7 个真实形状） |
| rec 1×1 10 线程 | 200–343 GFLOP/s（2.9–3.9×） |
| 输出头 matmul 82×6906×80 串行 | 1.07 ms = 84.3 GFLOP/s |
| 输出头 softmax+argmax 82×6906 | 0.156 ms（R4=0）→ 0.111 ms（R4=1），−29% |

注：同一组微基准在 det worker 的 A/B 期间重跑会掉到 47–80 GFLOP/s、
softmax 0.557 ms——**这正好量化了“整机被并发抢核”的影响**，两轮数据
都在 `raw/bench-rec-tiny.txt`。

## 5. 零差异上限判断

- rec 单行 14.7 ms 里，**9.0 ms（61%）已经在单核 91 GFLOP/s 的 93–96%**，
  1×1 的零差异上界基本到顶（最多少 3–5%，且要动 kernel 循环体）。
- 输出头 3.3 ms 有 2.7× 的“引擎内 vs 单独”差，**这是本轮最大的零差异
  疑点**；若确认是跨分片权重流竞争，页级共享权重（不改任何输入/累加顺序）
  理论可把 3.3 → ~1.5 ms/行（**rec −12%**），但属结构改动，未验证。
- 3×3 stem 1.3 ms 有 ~0.3–0.5 ms 的 direct-conv 空间（rec −2–3%）。
- 其余（pool/Transpose/Squeeze/SE/CTC）单点都 ≤0.15 ms，合计 <1 ms。

结论：**在“逐位零差异”约束下，rec kernel 级已接近上限**；可再挖的
量级是“个位数 % rec”，且集中在内核之外（权重共享、stem im2col）。

## 6. 超越零差（只评估，未实施）：int8 / f16 粗估

- 硬件支持：`/proc/cpuinfo` 有 **i8mm / bf16 / asimdfhm**。当前 f32 已用到
  ~91 GFLOP/s/核。
- **int8（i8mm，SMMLA/USDOT）**：1×1 的 MAC 是主项。理论上 8-bit 点积
  吞吐可达 f32 的 3–4×；端到端 1×1 占 61%，即使 3× 也只把 rec 拉
  −40% 左右，但需要 per-channel 量化 + 反量化，**logits 必然变**；
  要过精度门槛需要重新标定 confidence 阈值与文本回归语料（本轮未做）。
- **f16/bf16**：`asimdfhm`（f16 FMA）约 2× f32；模型权重量化到 f16、
  激活 f16、累加 f32 的“混合”路线对 1×1 的收益 ~1.6–1.8×，
  rec 端 −25–30% 量级；但 conv 边界、GELU 与 softmax 都要保 f32，
  否则文本/置信度会漂。
- 结论：量化是唯一能把 rec 再拉一个档位的路线（−25~40%），
  但与“per-token logits/confidence 位型不变”互斥，必须走精度评审。

## 7. 风险与未覆盖

- **并发噪声**：另一个 det worker 同时使用宿主机；`rec=` 是进程内分段
  计时（同进程交错可比），但整页 wall 只作 indicative。§4 的绝对数
  不要跨日比较。
- **`QPPOCR_PROF` 是累计值**：同一会话的第 n 块是 n 次 run 的累计；本轮
  只用“会话首块”，并注明 12 分片各一份。
- **未覆盖**：页级权重共享（§5 的最大疑点）、stem direct conv、
  真实 MNN 侧（本轮按要求不动 MNN）、int8/f16 精度评估。
- 构建复用 `/root/cargo-target`（与 det worker 共用），构建期有 cargo 锁
  等待属正常；引擎 `lib/`、`models/` 复用 `engine-baseline-v4`。
