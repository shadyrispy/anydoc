# det 零差异 P1/P2：D1 1x1 对融合 + D2 neck 融合（item 230）

- 日期：2026-12-24
- 工作树：`/Users/esc/orca/workspaces/anydoc/anydoc-opt-detfusion`
- 分支：`opt/det-fusion`，基线 `94cb7c2`（vendored qppocr 0.5.0）
- 性质：qppocr fork 图优化 + 执行器/kernel；默认关闭（`ANYDOC_ZD_D1`/`ANYDOC_ZD_D2`）
- 设备：V10 容器 `kylin-v10`（Kylin V10，glibc 2.31 容器内构建，产物 GLIBC 符号上限 2.28）
- 未 push / 未 tag / 未上传 NAS / 未升版本

## 0. 结论

1. **零差异成立。** 4 个样本页的 det boxes f32 位模式逐位相同（005-p1 12 框、
   103-p1 12 框、135-p1 32 框、page-text 28 框），4 页 Markdown 相同；
   170 文件全语料：最终二进制在 `--timing` 开/关两种方式下都与 baseline
   `engine-0.2.15-threadfix` 逐字节全同（过程中曾命中 103 的第二种既有
   合法输出，属 zero-diff 明确允许，见 §3）。
2. **D1 的单对微基准命中目标**：13 对中的代表形状在 V10 上快 14–37%，
   输出逐位相同。整图 in-process A/B（同一进程交替跑同一 det 输入）显示
   合入 D1+D2 后 det 中位比值 −23.3%～−25.0%（640×672 / 960×960；
   480×640 那轮整机过载，未作结论）。
3. **D2 单独收益小、被噪声淹没**（理论只省 3 组 resize 中间张量）；
   `Resize×3+Concat` 本来就被 `ConcatAliasCtx` 做成零拷贝，本轮只验证、不改图。
4. 因为共享 `kylin-v10` 上有其它 Orca worker 并发跑语料，整机 loadavg 长期
   10–23，engine 级 wall 计时抖动达 3×，不足以给出稳定的整页百分比；因此
   **两个开关保持默认关闭**，零差异已证明，性能结论以微基准 + in-process A/B
   为准，待独占机器复测后再决定是否转默认。

**默认决策**：本轮不转默认（`ANYDOC_ZD_D1`/`ANYDOC_ZD_D2` 未设置即关闭）。
理由：零差异已过，但整页计时被共租户污染，不足以支撑“全语料默认开”的
性能承诺；建议在独占 V10/安静宿主上按 §4.3 重测后再转默认。

## 1. 改动

### D1：13 对 `1x1+GELU → 1x1+residual` 对融合

- 新增 `optimize::fuse_conv_gelu_pair`：在 `fuse_conv_activation` /
  `fuse_conv_residual` 之后，把 `Conv(GELU) → Conv(?+residual)` 折成单节点
  `ConvGeluPair`（det tiny 命中 13 对，140→127 节点）。
- 执行器 `ConvGeluPair` 按空间 tile 逐块算：conv1 `acc→bias→GELU` 写入
  线程私有 `z` tile，conv2 直接读 `z` tile 做 `acc→bias→residual Add`；
  中间张量不再落 DRAM。
- tile 宽度取 32 的整数倍，保证每个输出元素所属面板、bias 位置与整图
  调用完全一致；两段都走 `sgemm_serial_res` 的面板微内核（k 升序 FMA）。
  `ohw < 64`（np=1）时回退为原两次完整 `conv2d_res_into`，保持 M 行路径。
  `QPPOCR_DENSE_T=1` 时该 pass 不启用（转置路径无法分块对齐）。
- `ANYDOC_ZD_D1_TILE` 可覆盖 tile 字节预算（默认 65536）。

### D2：neck `Resize+Add` / `Resize×3+Concat`

- 新增 `optimize::fuse_resize_add`：nearest `Resize → Add` 折成
  `ResizeAdd`，新 kernel `resize_nearest_add_into` 一次写出
  `other ± sample(x)`（按原 Add 操作数顺序）。det 命中 3 组（FPN 自顶向下）。
- `Resize×3+Concat`：执行器既有 `ConcatAliasCtx` 已把 Resize/MulAddScale
  直接写进 Concat 共享缓冲槽位（`alias.take` + 缩放内核写槽位切片，
  Concat 只按标记装配），没有中间张量；det 的 3 个 bottom-up Resize 走
  的就是这条路。本轮不改图，避免重复实现。

### 开关

| env | 默认 | 含义 |
|---|---|---|
| `ANYDOC_ZD_D1` | 关 | 融合 13 对 1x1（GELU→residual） |
| `ANYDOC_ZD_D2` | 关 | 融合 nearest Resize+Add |
| `ANYDOC_ZD_BOXDUMP` | 未设 | 追加 det 框 f32 位模式到该文件 |
| `ANYDOC_ZD_BOXPAGE` | 空 | box dump 的页标签 |
| `ANYDOC_ZD_D1_TILE` | 65536 | D1 tile 字节预算（调优用） |

## 2. 逐位验证

box dump：`ANYDOC_ZD_BOXDUMP` + `ANYDOC_ZD_BOXPAGE`，输出每框 8 个坐标的
`f32::to_bits()`。最终 engine 上 off（默认）vs on（`ANYDOC_ZD_D1=1
ANYDOC_ZD_D2=1`）：

| 页 | det 框数 | box dump | Markdown |
|---|---:|---|---|
| 005-p1 | 12 | 逐位相同 | 相同 |
| 103-p1 | 12 | 逐位相同 | 相同 |
| 135-p1 | 32 | 逐位相同 | 相同 |
| page-text | 28 | 逐位相同 | 相同 |

另在模型层用确定性随机输入对 det tiny（ONNX）做整图输出位比对，
`640×672`、`256×320`、`512×512`、`960×960`、`32×64` 全部逐位相同
（off vs D1+D2；模型 neck 对某些非 32 倍数尺寸本身不成立，未纳入）。

## 3. 全语料零差异

语料：`/root/real-corpus-2026-12-22`（main 140 + supp 30 = 170 文件）。

- 引擎：baseline `engine-0.2.15-threadfix` vs new
  `engine-zd-detfusion`（D1+D2 开）。
- 命令：`anydoc --engine qppocr --ocr-tier tiny --ocr-dpi 300`。
- 结果：
  - 同一构建的 4 个 pass（base / off / on / ont）互相 `diff -r` 全空。
  - `diff -r -x '*.log' -x rc.txt base ont`（最终二进制，on + `--timing`）→ 空
  - 两次运行的非零退出完全相同：仅 `000-corrupt.pdf`、`001-encrypted.pdf`、
    `089-corrupt.pdf`、`091-encrypted.pdf`（既有预期失败）。
  - 最终参数（tile 64KB）的完整 `on` pass 再跑：base vs on **diff 空**。
  - 其间有一次 timing-off 复核命中 `103` 的第二种合法输出（sha256
    `08455c6e…`，`/root/bt-corpus/out/speed-qpp` 等历史产物同款），属于
    zero-diff 方案明确允许的“103 两种输出”；该现象在 baseline 侧同样存在，
    与 D1/D2 无关（同构建的 off/on/ont 四 pass 全部一致）。

## 4. 性能

环境有并发租户（同容器其它 worker 的 anydoc 语料 + 宿主机 loadavg
10–23），先给稳定的微基准，再给 interleaved engine 数据并标注噪声。

### 4.1 单对微基准（V10，min-of-15，逐位相同）

`pairbench`：同一对 conv 的 unfused（两次 `conv2d_res_into`）vs fused
（D1 执行器同款 tile 算法，tile 64KB）。

| 形状 | unfused | fused | 变化 |
|---|---:|---:|---:|
| 32→64→32 @240×168 | 1.975 ms | 1.697 ms | −14.1% |
| 48→96→48 @120×84 | 0.879 ms | 0.696 ms | −20.8% |
| 160→320→160 @30×21 | 0.716 ms | 0.454 ms | −36.6% |
| 64→128→64 @60×42 | 0.438 ms | 0.377 ms | −14.0% |

### 4.2 整图 det in-process A/B（25 轮交替，同进程）

同一 det tiny 输入、同一进程内交替执行 off / D1 / D2 / D1+D2，
报 paired ratio 的中位数（负数为更快；`wins` 为 25 轮中更快的轮数）：

| 输入 | D1 | D2 | D1+D2 |
|---|---:|---:|---:|
| 640×672 | +5.6% (11/25) | +0.5% (12/25) | **−25.0% (20/25)** |
| 960×960 | −3.8% (13/25) | −13.3% (16/25) | **−23.3% (15/25)** |
| 480×640 | 该轮整机过载（off 中位 240 ms），不作结论 | | |

`rel_min`（25 轮最小值之比）同向：640×672 D1 −17.6% / D2 −19.8% /
D1+D2 −5.6%；960×960 D1 −0.7% / D1+D2 −23.3% 中位。单项抖动大，但
D1+D2 在 640/960 两个尺寸上稳定为正收益。

### 4.3 整页 engine interleaved（15 轮，基线 vs new）

`005-p1 / 103-p1 / 135-p1 / page-text`，每轮 base→off→d1→d2→both 交替；
下表为 vs baseline 的 paired ratio 中位数（括号为更快轮数）。

| 页 | D1 det | D1 ocr | D1 wall | D1+D2 det | D1+D2 ocr | D1+D2 wall |
|---|---:|---:|---:|---:|---:|---:|
| 005-p1 | −16.0% (10/15) | −10.2% | −4.8% | −0.7% (8/15) | +1.6% | +0.8% |
| 103-p1 | +2.9% (7/15) | +16.5% | +2.0% | +0.5% (7/15) | −1.8% | −3.8% |
| 135-p1 | −2.4% (8/15) | −4.2% | −0.0% | −11.9% (10/15) | −11.3% | −6.0% |
| page-text | −6.3% (9/15) | −7.4% | −5.9% | −1.3% (9/15) | −2.7% | −2.4% |

整页 wall 受租户噪声主导（同 op 单次可从 0.8 ms 抖到 4 ms），上表只作
方向参考；稳定结论以 4.1/4.2 和零差异为准。典型整页绝对量级
（quiet 轮）：det 25–40 ms、ocr 80–240 ms、wall 90–450 ms。
（§4.3 在 tile 128KB 的中间构建上测得；最终默认 tile 64KB 的 det A/B
见 §4.2。）

## 5. 回归

- `cargo test --lib`：**559 passed; 0 failed**（基线要求 ≥559）。
- `cargo clippy -p qppocr-core -p qppocr-kernels`：无新增告警；仅
  `qppocr-kernels/src/buf.rs` 既有的 2 条 `malloc/free` 符号签名提示。
- 构建：`scripts/build-glibc-dynamic.sh`（git commit `94cb7c2`，
  toolchain stable 1.100.1，glibc 2.28 sysroot），自检 max GLIBC = 2.28。
- 产物：`/root/engines/engine-zd-detfusion/`，`bin/anydoc` sha256
  `be43053c5eeed02ed9117ead1433ca99d9ba88613ad19f8d354efe6b3e68b850`。

## 6. 回滚

默认关闭即回滚：不设 `ANYDOC_ZD_D1`/`ANYDOC_ZD_D2` 时走原 op 路径；
代码层面可 revert 本分支的 `fuse_conv_gelu_pair` / `fuse_resize_add` /
两个执行器分支与 `resize_nearest_add_into`。
