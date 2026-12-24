# 零差异 P1-R1：rec 输出头融合（item 230，FusedClassifier）

- 日期：2026-12-24
- 工作树：`/Users/esc/orca/workspaces/anydoc/anydoc-opt-rechead`
- 分支：`opt/rec-head`；基线 `94cb7c2`（vendored qppocr 0.5.0）
- 性质：实验性性能优化；未 push / tag / NAS，未改版本号
- 设备：V10 容器 `kylin-v10`（Kylin V10 / aarch64 / glibc 2.31，10 vCPU）
  - **注意**：本轮 V10 与另外两个零差异任务共用（`engine-zd-p0`、
    `engine-zd-detfusion` 的 anydoc 进程同时运行），`load average` 16–24，
    性能数据噪声大；功能与逐位验证不受影响。

## 0. 结论

1. **已实现并默认启用 `FusedClassifier`**：rec 尾部的
   `MatMul → Add(bias) → Softmax(axis=末维)` 折叠为一个节点，直接输出
   `[B,T,2]` 的 `(p_argmax, argmax 位型)` 对，走现有 `ctc_decode_pairs`。
   完整 softmax 张量不再物化；`[B,T,C]` logits 只在算子内部作为一次性
   scratch 存在（MatMul 仍只算一遍，未重复 GEMM）。旧路径保留为
   `ANYDOC_ZD_OLD_RECHEAD=1`。
2. **输出零差异**：170 文件 qppocr 语料，同二进制
   `ANYDOC_ZD_OLD_RECHEAD=1` vs 默认 **170/170 sha256 相同**；最终二进制
   vs `engine-0.2.15-threadfix` **169/170 相同**，唯一差异是 103 的既有
   两种段落拆分变体之一（两侧都能复现两种，见 §3）。
3. **confidence 逐位相同**：005 / 103 / 135 / page-text 的逐 token
   `(p_argmax, argmax)` 位型与最终每行 confidence 位型全部相同
   （005 8273 token/96 行、103 126463/1699、135 100037/3575、
   page-text 1465/28）。dump 由 `ANYDOC_ZD_RECHEAD_CONF_DUMP` 门控。
4. **测试**：`cargo test -p anydoc --lib` **559 passed**；
   qppocr-core lib **8 passed**、qppocr-kernels lib **4 passed**
   （新增融合行内核的逐位对拍）。qppocr 两 crate clippy 无新增 warning；
   anydoc clippy 仅既有 warning。
5. **性能未复现 5–10% 收益**：V10 上 rec/ocr/wall 在噪声内（005/103
   略慢、135 略快，见 §5）。原因：qppocr rec 实际每批 **1 行**
   （`[pack] 1 行 → 660–734 宽`），`[1,T,6906]` 只有 ~1 MB 且常驻 L2；
   调研报告里的 30–99 MB 来自 MNN 多行批。内存 pass 的节省在 V10 上
   被额外标量 argmax 收尾抵消。默认开关按任务约定仍打开（零差异 +
   confidence 逐位均通过）；若只关心 V10 延迟，可置
   `ANYDOC_ZD_OLD_RECHEAD=1` 回旧路径。

## 1. 实现

### 1.1 图改写

`qppocr-core/src/graph/optimize.rs::fuse_rec_classifier`

- 结构匹配（不写死模型名/维度）：`Softmax(axis=-1/2)` 产出唯一图输出，
  其输入只被一个 `Add` 消费，`Add.inputs[0]` 是 `MatMul` 输出，
  `Add.inputs[1]` 是常量 bias；`MatMul` 权重是 rank-2 常量 `[K,C]`。
- bias 形状校验：前导若干 1 + `[C]`（或纯标量），且 `numel == f32.len()`。
- 删除 `MatMul/Add/Softmax`，在 Softmax 位置放一个
  `FusedClassifier(A, W, bias)`，输出名不变；`Graph.fused_rec_head = true`。
- 只在 CPU 会话调用（`open_with` 与 anydoc 实际使用的 `open_bytes_with`
  两处），GPU 路线零改动。

### 1.2 执行器

`qppocr-core/src/executor.rs` 新增 `FusedClassifier` 分支：

1. 调 `qppocr_kernels::shape::matmul` 算 `[B,T,C]` logits——与旧
   `MatMul` 节点是同一个函数、同一分块/并行策略，保证 logits 逐位一致。
2. 调 `softmax_bias_argmax_pairs(logits, bias, C, pairs)` 逐 token 行做
   `row+bias → exp`、按旧 softmax 的 8-lane 累加顺序求 `sum`、argmax，
   只写两列 `p_max=1/sum`（`exp(0)=1` 精确，等价旧
   `ev_argmax*inv`）与 `f32::from_bits(argmax)`。
3. 输出形状 `[B,T,2]`；`DeviceSession::rec_argmax_pairs()` 读
   `Graph.fused_rec_head`，引擎自动走 `ctc_decode_pairs`。

### 1.3 数值内核

`qppocr-kernels/src/activation.rs` + `arch/mod.rs` + `aarch64.rs`

- aarch64 走 NEON 融合行内核：max / `vaddq` bias / `expq_ps` /
  8-lane `vsum` 与 `softmax_row_neon` 逐条同序；最后在
  `ev*inv` 上做与 `ctc_decode` 相同的第一严格最大扫描。
- 其它后端走标量判据（与 AVX2 逐位一致的 8-lane 镜像）；遇到 NaN/±inf
  或加 bias 后溢出时回退真正的 `arch::softmax_row`，连 NaN 的 max 语义
  都与旧路径一致。
- 单元测试对随机/大幅值/NaN/±inf 行、`inner ∈ {1,4,7,8,9,13,31,64,257,6906}`、
  标量与 SIMD 两侧断言 `p_argmax` 与 argmax 的 **to_bits() 完全相同**。

### 1.4 开关与诊断

| env | 作用 |
|---|---|
| `ANYDOC_ZD_OLD_RECHEAD=1` | 强制旧 `MatMul→Add→Softmax` 全矩阵路径（A/B） |
| `ANYDOC_ZD_RECHEAD_DEBUG=1` | 打印融合成功/结构不匹配 |
| `ANYDOC_ZD_RECHEAD_CONF_DUMP=<file>` | 逐 token `line,t,p_bits,idx` + 每行 `L,line,conf_bits` 追加 dump |

默认（不设 `ANYDOC_ZD_OLD_RECHEAD`）为新路径。

## 2. 170 文件零差异

语料 `/root/real-corpus-2026-12-22/{main,supp}`（140 + 30 = 170），
`--engine qppocr --ocr-tier tiny --ocr-dpi 300`。

| 对比 | 结果 |
|---|---|
| `engine-0.2.15-threadfix` vs 新默认（最终二进制 `new3`） | **169/170 相同**；仅 103 落在另一既有变体 |
| 新默认 vs 新 + `ANYDOC_ZD_OLD_RECHEAD=1`（`new3` vs `newold`） | **170/170 相同** |
| 早一轮（`new2`，融合逻辑相同的构建）vs 基线 | **170/170 相同**（103 同落 `8bf5…`） |

4 个文件（000/001/089/091 = corrupt/encrypted）两侧都 rc=1，无输出，
shas 一致。逐文件 sha 见 `raw/runs-{base,new,newold,new2,new3}.tsv`，
对比输出见 `raw/summary.txt`。

## 3. 103 的两种既有输出

103 在旧基线上本来就存在两种段落拆分（一行 vs 两行加空行）。本轮：

- 同一二进制反复运行会随机落到两种变体（基线、新默认、新旧路径都能
  分别复现）；
- `new3 vs newold` 在同一轮语料里 **170/170 相同**；
- 最终二进制 `new3` vs 基线：基线落 `8bf5b860…`、`new3` 落
  `08455c6e…`；早一轮 `new2` vs 基线两者都落 `8bf5b860…`（170/170）。

两种变体 sha：

```
8bf5b860099e31a192252198b1d3faf8d7630bc4e67d1eac15f877f614fff12f
08455c6ee3da30b0345e71335a3bb3eca75b0c601ada0f68a8fc593b352f6b3c
```

符合零差异定义里“103 只允许既有两种输出”。

## 4. confidence 逐位

`ANYDOC_ZD_RECHEAD_CONF_DUMP` 旧/新各跑一次，dump 按 `(line,t)` 排序后
逐字节比较。结果（最终二进制）：

| 输入 | token 行 | 文本行 | token `(p,idx)` | 每行 confidence |
|---|---:|---:|---|---|
| 005-multipage.pdf | 8273 | 96 | 相同 | 相同 |
| 103-nuaa_tupian.pdf | 126463 | 1699 | 相同 | 相同 |
| 135（contract） | 100037 | 3575 | 相同 | 相同 |
| page-text.png | 1465 | 28 | 相同 | 相同 |

完整 gz dump 在 `raw/conf3-*.tsv.gz`。

`--timing` 带/不带：

- 005、135、page-text 的 Markdown sha256 完全相同；
- 103 仍在两种既有变体之间（`--timing` 那轮为 `8bf5b860…`）。

## 5. 性能（V10，3 次 interleaved）

基线 `engine-0.2.15-threadfix` vs 新 `engine-zd-rechead`，默认线程，
`--timing` 页级求和的中位数：

| 输入 | side | rec ms | ocr ms | wall ms | 进程 wall ms |
|---|---|---:|---:|---:|---:|
| 005 (8 页) | base | 319.17 | 834.41 | 841.09 | 1231.0 |
|  | new | 338.26 | 892.79 | 900.09 | 1291.3 |
| 103 (37 页) | base | 4390.17 | 6273.38 | 7348.62 | 9545.2 |
|  | new | 4755.35 | 7312.11 | 8635.22 | 10838.5 |
| 135 (40 页) | base | 3582.55 | 6115.59 | 38669.65 | 40769.6 |
|  | new | 3475.12 | 5792.96 | 37583.30 | 39863.7 |
| page-text | base | — | — | — | 111.2 |
|  | new | — | — | — | 101.6 |

- `page-text.png` 在这条图片通路上不产生 `OCR timing page` 行，只有进程墙钟；
- **V10 结果不能支撑 rec −5–10%**：005/103 的中位数反而略慢，135 略快，
  波动 ±10–20%；同容器还有两个 zero-diff 任务在跑 anydoc，`load` 16–24。
- 更稳定的同二进制 CPU 时间对拍（`/usr/bin/time %U`）：
  - 005（5 对 median）：4.21 s → 4.26 s（**+1.2%**）；
  - 103（3 对 median）：40.93 s → 42.20 s（**+3.1%**），进程墙钟
    9.75 s → 9.79 s（+0.4%）。

**原因分析**：qppocr tiny 的 rec 实际按 1 行一批、12 分片并行
（`QPPOCR_GPU_BUILD_TIME=1` 可见 `[pack] 1 行 → 660–734 宽`），
`[1,T,6906]` ≈ 1 MB，Add/Softmax 的多趟 pass 基本在 L2；调研报告里
“每页 30–99 MB”是 MNN 多行 pack 的数字。融合省下的 DRAM pass 在 V10
单行批上很小，而新增的 per-token argmax 收尾（标量 multiply+compare）
抵消了它。若要在大批/低带宽设备上取收益，这条融合仍然有意义；若只
看 V10，建议用 `ANYDOC_ZD_OLD_RECHEAD=1`。

原始数据：`raw/perf.json`、`raw/perf.log`。

## 6. 构建与测试

- 引擎：`/root/engines/engine-zd-rechead/`
  - `bin/anydoc` sha256 `689473dddb21f70c4a64be61bc2ce76655e89bff129d856fc665ab6fde5d578c`
  - glibc 动态，`max GLIBC = 2.28`；`build_id=0.2.15-rechead`
  - 构建：`TOOLCHAIN=stable CARGO_TARGET_DIR=/root/rechead-target
    ./scripts/build-glibc-dynamic.sh --out /root/engines/engine-zd-rechead
    --pdfium … --models … --build-id 0.2.15-rechead
    --commit 94cb7c2-rechead --copy-all-models`
- `cargo test -p anydoc --lib`：**559 passed**。
- qppocr-core lib：**8 passed**；qppocr-kernels lib：**4 passed**
  （含新增 `softmax_bias_argmax_pairs_matches_old_bits` 与
  `fused_classifier_matches_softmax_bits`）。
- clippy：qppocr-core / qppocr-kernels 无新增 warning；anydoc 仅既有
  warning（`furniture.rs` 参数数、`pdf.rs` needless borrow）。

## 7. 复现

```sh
E=/root/engines/engine-zd-rechead
export LD_LIBRARY_PATH=$E/lib ANYDOC_MODELS=$E/models \
       PDFIUM_LIB_PATH=$E/lib/libpdfium.so
F=/root/real-corpus-2026-12-22/main/005-multipage.pdf

# 默认融合
ANYDOC_ZD_RECHEAD_DEBUG=1 $E/bin/anydoc $F -o /tmp/new.md \
  --engine qppocr --ocr-tier tiny --ocr-dpi 300 --timing
# 旧路径
ANYDOC_ZD_OLD_RECHEAD=1 $E/bin/anydoc $F -o /tmp/old.md \
  --engine qppocr --ocr-tier tiny --ocr-dpi 300 --timing
# confidence 位型 dump
rm -f /tmp/conf-new.tsv
ANYDOC_ZD_RECHEAD_CONF_DUMP=/tmp/conf-new.tsv $E/bin/anydoc $F \
  -o /tmp/conf.md --engine qppocr --ocr-tier tiny --ocr-dpi 300
```

## 8. 回滚

- 运行时：`ANYDOC_ZD_OLD_RECHEAD=1`。
- 代码：`zd-rechead.patch` 反向应用即可；改动集中在 8 个 vendored
  qppocr 文件，未改 anydoc 业务代码。

## 9. 容器状态

**未停 `kylin-v10`**：结束时容器内仍有另外两个零差异任务的 anydoc
进程在跑（`engine-zd-p0`、`engine-zd-detfusion`）。按“不要打断其他
任务”优先，本轮只结束自己的进程/构建，V10 留给协调者统一收口。
`kylin-v4` 全程未使用。
