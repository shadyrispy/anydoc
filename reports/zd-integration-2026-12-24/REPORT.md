# 零差异 OCR 集成交付（item 230）

- 日期：2026-12-24
- 状态：交付完成（零差异、构建、开关矩阵、qppocr 性能 A/B）
- 约束：不 push、不 tag、不动 NAS、不写 /vol1、不发布
- 集成分支：`opt/zd-integrated`；代码/构建 tip `a7a7a0d`，报告随后提交
- 引擎：`engine-zd-integrated-v4`
- 运行环境：Kylin V4 容器 `zd-kylin-v4`，glibc 2.23

## 0. 结论

1. **零差异成立。** D1/D2 开启时，170 文件语料上 qppocr 与 mnn 均为
   **170/170**：退出码与基线全部相同，rc=0 的 Markdown SHA-256 相同。
2. **103 例外已复核。** qppocr 命中既有 `8bf5…` 变体；mnn 命中
   `f0c4…`。用未改动的基线 mnn 连跑 8 次，`62c8…` / `f0c4…` 各 4 次，
   证明两者都是既有合法变体。
3. **开关矩阵 24/24。** 005、103、135、page-text 在 qppocr/mnn ×
   default/off/on 下均与基线一致。
4. **V4 兼容。** `bin/anydoc` max GLIBC 2.18，`--version` 为
   `anydoc 0.2.14 0.2.15-zd-integrated-v4`，两引擎冒烟 rc=0 且输出非空。
5. **性能目标未达成。** 5 轮交错 A/B 的整页 OCR 只有 103/135/page-text
   下降 1.2–1.8%，005 反而上升 3.1%；四输入按页加权为 **−2.19%**，
   未达到至少 −8% 的目标。全语料 qppocr wall 干净起跑为
   **68.545s → 67.369s（−1.72%）**，没有回退。

## 1. 分支与合并

- 共同基础：`a43f753`（`feat/table-cell-batch-0215`）。
- P0：`opt/p0`，tip `7fb9a64`；含 vendoring `94cb7c2` 与 P0 功能提交
  `188edc6`、`8390721`。
- R1：`opt/rec-head`，源码与报告提交 `58b3c52`
  (`perf(qppocr): fuse rec classifier head, zero-diff (item 230)`)。
- D1/D2：`opt/det-fusion`，源码与报告提交 `3b8fda2`
  (`perf(qppocr): det pointwise and neck fusion behind switches, zero-diff (item 230)`)。
- 集成分支 `opt/zd-integrated` 从 `7fb9a64` 建立，合并提交：
  - `3c0dce3`：合并 `opt/rec-head`；仅 `pipeline/engine.rs` 一个文本冲突，
    双方都是相邻新增 helper，按两方语义全部保留。
  - `a7a7a0d`：合并 `opt/det-fusion`；自动合并，无冲突。
- 合并后核对：`fused_rec_head`、`fused_conv_pair`、`FusedClassifier`、
  `ConvGeluPair`、`ResizeAdd` 及全部 `ANYDOC_ZD_*` 开关均存在；R1/R2/R3/
  D1/D2/D3/D4 默认语义未改。
- 验证：`cargo test --lib` **559 passed / 0 failed**。`cargo clippy --lib`
  维持 13 条既有 `anydoc` 告警；qppocr-kernels 维持 2 条既有 malloc/free
  告警，qppocr-core 无告警。

## 2. 构建

构建机：`kylin-v10` 容器（aarch64，容器 glibc 2.31）。源码以 `git archive`
从集成分支 `a7a7a0d` 导出到容器，不改目标 V4 容器。

配方（复用仓库既有脚本与既有工具链）：

```sh
cd /root/zd-integration-src
CARGO_TARGET_DIR=/root/cargo-target \
  bash scripts/build-glibc223.sh \
    --sysroot /tmp/sysroot223 \
    --work /root/zd-integration-build \
    --out /root/engines/engine-zd-integrated-v4 \
    --pdfium /root/anydoc-v4-p20-build/old/lib/libpdfium.so \
    --build-id 0.2.15-zd-integrated-v4 \
    --commit a7a7a0d

RUSTFLAGS="-C linker=/root/zd-integration-build/cc223" \
ANYDOC_BUILD_ID=0.2.15-zd-integrated-v4 \
CARGO_TARGET_DIR=/root/cargo-target \
  cargo build --release --target aarch64-unknown-linux-gnu \
    --bin anydoc --features mnn
```

第二次构建补上 `--features mnn`，否则主程序无法加载 MNN bridge。最终
`lib/libanydoc_mnn.so`、`lib/libMNN.so`、`lib/libpdfium.so` 与 `models/`
复用 `zd-kylin-v4:/root/engines/engine-baseline-v4`，其中 bridge SHA-256
`d017ab71df9614cf4e78299758bc40106feb82036446d3895dc9fcd0bbf2e236`。

| 项 | 值 |
|---|---|
| `bin/anydoc` SHA-256 | `8f5cbbabf13eec374cd9d5460b4c11df3ccbd02c3c37aee7f9c67f02ac0ca08f` |
| max GLIBC（主程序） | 2.18 |
| max GLIBC（MNN bridge） | 2.18 |
| `--version` | `anydoc 0.2.14 0.2.15-zd-integrated-v4` |
| V4 路径 | `/root/engines/engine-zd-integrated-v4` |
| 宿主备份 | `/tmp/engine-zd-integrated-v4-20261224` |

冒烟：`main/005-multipage.pdf` 两引擎各跑一次，qppocr rc=0 / 5678 bytes，
mnn rc=0 / 5608 bytes。

## 3. 零差异验证

- harness：`/root/zd-integrated.py`，输出 `/root/zd-integrated/` 与
  `/root/zd-integrated.tsv`；环境与基线一致，另加
  `ANYDOC_ZD_D1=1 ANYDOC_ZD_D2=1`。
- 比较脚本：`/root/zd-compare.py`。每项先比退出码；rc=0 时比 Markdown
  SHA-256。rc 非零项只要求退出码相同。

| 引擎 | 一致数 | 总数 | 结果 |
|---|---:|---:|---|
| qppocr | 170 | 170 | PASS |
| mnn | 170 | 170 | PASS |
| 合计 | 340 | 340 | PASS |

103 变体：

- qppocr 本次为 `8bf5b860099e31a192252198b1d3faf8d7630bc4e67d1eac15f877f614fff12f`，
  既有另一种为
  `08455c6ee3da30b0345e71335a3bb3eca75b0c601ada0f68a8fc593b352f6b3c`。
- mnn 本次为 `f0c458738c7ce876770acff84b9dad229739ae156a332ff96cdbc27fa1d012d1`，
  基线文件为
  `62c8a661607cd292e1d0ee78397650482f3b83d84ce40269da93dbc7de912aed`。
  未改动基线引擎连跑 8 次：`f0c4…` 4 次、`62c8…` 4 次，二者均属既有
  合法变体。

## 4. 开关矩阵

文件：`005-multipage.pdf`、`103-nuaa_tupian.pdf`、
`135-zcy-contract-jinhua.pdf`、`page-text.png`（来自
`tests/serve-data/page-text.png`，不在 170 文件语料中）。

qppocr/mnn × default/off/on，共 24 次；D1/D2 off 显式设 0，on 设 1，
default 不设。结果 **24/24 PASS**，明细在
`/root/zd-switch-matrix/matrix.tsv`。

## 5. 性能 A/B

qppocr 专用（本轮未改 MNN）；MNN 引擎未改动，170/170 零差异已验证，
不参与性能对比。

### 5.1 四输入 5 轮交错

方法：基线 `engine-baseline-v4` 与集成引擎每轮交替先后，共 5 轮；
从 `--timing` 提取每页 `ocr=` 后取该轮中位数，再取 5 轮中位数。
CPU 为 `RUSAGE_CHILDREN` 的 user+sys。开始前宿主 load 1.55、V4 load
0.55；测试期间无其它容器 CPU 负载。

| 输入 | 基线 OCR ms | 集成 OCR ms | OCR 变化 | wall 变化 | CPU 变化 |
|---|---:|---:|---:|---:|---:|
| 005 | 66.55 | 68.59 | **+3.07%** | +1.14% | −2.83% |
| 103 | 129.33 | 127.03 | **−1.78%** | −2.78% | −1.91% |
| 135 | 102.07 | 100.35 | **−1.69%** | −0.98% | +0.33% |
| page-text | 68.00 | 67.21 | **−1.16%** | −0.78% | −1.56% |
| 四输入按页加权 | 113.98 | 111.48 | **−2.19%** | — | **−5.20%** |

结论：**整页 OCR 未达到至少 −8%，也未达到 10–11% 目标。** 103/135/
page-text 有小幅正收益，005 的页 OCR 中位数反而变慢；CPU 兜底显示四输入
合计约 −5.2%，说明部分收益被 wall 噪声掩盖，但仍不足以支撑 −8% 结论。
明细：`raw/zd-ab-qppocr.tsv`。

### 5.2 单项贡献（3 轮 leave-one-out）

以四输入按页加权 OCR 为指标，比较“全开”与“只关一项”；负值表示该开关
开启后更快。D1/D2 全开为 `=1`，关闭单项时另一项仍为 1。

| 开关 | OCR 变化 | CPU 变化 | 判读 |
|---|---:|---:|---|
| R1（`OLD_RECHEAD=1` 关闭新头） | −1.48% | −0.06% | 小幅正收益 |
| R2（`R2=0`） | +0.92% | +0.32% | V4 上未测出收益 |
| R3（`R3=0`） | +1.02% | +0.43% | V4 上未测出收益 |
| D1（`D1=0`） | −2.00% | −0.87% | 最明确的正收益 |
| D2（`D2=0`） | +0.58% | +0.68% | 低于噪声/未测出收益 |
| D3（`D3=0`） | +0.82% | +0.37% | 低于噪声/未测出收益 |
| D4 | 默认关 | — | 前序无可复现收益，本轮不测 |

说明：3 轮数据中 R2/R3/D2/D3 的符号在单个文件间会翻转，幅度约 ±1%，
不足以在 V4 容器上认定独立收益；R1 与 D1 的收益方向较稳定。明细：
`raw/zd-ab-switches.tsv`。

### 5.3 全语料 wall

- 零差异跑 `integrated.tsv` 的 qppocr 毫秒和 vs 既有 `baseline.tsv`：
  66.3s vs 147.2s。该旧基线文件缺少当时负载记录，差异主要受历史负载
  影响，只能算 indicative，不能当作性能收益。
- 安静重跑：首轮基线完成后串行跑集成引擎，只统计 qppocr 170 行。
  起始负载宿主 **1.98** / V4 **0.44**；两轮串行本身使结束时 load 升高，
  因此仍属 clean-start/indicative。总和 **68.545s → 67.369s，
  −1.72%**；逐文件配对中位数受大量毫秒级文件影响为 +3.75%，但总 wall
  未回退，且集成引擎是第二轮、承受了不更高的负载。
- 结论：**全语料 qppocr wall 没有回退。** 明细：`raw/zd-corpus-ab.tsv`。

### 5.4 原始数据

- `raw/zd-ab-qppocr.tsv`：四输入 5 轮 A/B（仅 qppocr）。
- `raw/zd-ab-switches.tsv`：R1/R2/R3/D1/D2/D3 leave-one-out。
- `raw/zd-corpus-ab.tsv`：170 文件 qppocr clean-start 串行 wall。
- `raw/zd-integrated.tsv`、`raw/baseline.tsv`：零差异跑与历史基线时间。

## 6. 开关默认值与回滚

| 开关 | 默认 | 回滚 |
|---|---|---|
| `ANYDOC_ZD_OLD_RECHEAD=1` | 新融合头开 | 设 1 走旧路径 |
| `ANYDOC_ZD_R2=0` | 开 | 设 0 关 |
| `ANYDOC_ZD_R3=0` | 开 | 设 0 关；`ANYDOC_QPPOCR_REC_SHARDS` 优先 |
| `ANYDOC_ZD_D3=0` | 开 | 设 0 关 |
| `ANYDOC_ZD_D4=1` | 关 | 默认关；设 1 开 |
| `ANYDOC_ZD_D1=1` / `ANYDOC_ZD_D2=1` | 关 | 默认关；设 1 开 |
| `ANYDOC_ZD_D1_TILE` | 65536 | 调优覆盖 |

## 7. 未覆盖项与风险

1. **性能目标未达。** 预期 10–11% 的整页 OCR 收益没有迁移到该 V4/
   Zd-kylin 容器；实测仅约 −2.2%（加权），005 还回退 3.1%。若下游要求
   −8%，本集成分支不能作为达标版本，需要继续定位 det/rec 在 V4 上的
   CPU/内存瓶颈。
2. **page-text 不在 170 文件语料中。** 使用仓库测试夹具
   `tests/serve-data/page-text.png`，因此它的矩阵/A/B 数据是补充样本，
   不属于零差异语料统计。
3. **103 的随机段落变体。** qppocr 两种、mnn 两种均用未改动基线复现过；
   比较脚本按白名单放行。若未来渲染顺序改变，需要重新建立白名单。
4. **单项贡献噪声。** leave-one-out 只有 3 轮；R2/R3/D2/D3 在 V4 上的
   独立贡献无法与 ±1% 噪声可靠区分，报告中的符号不应作为生产调参依据。
5. **MNN 库复用。** 主程序以 `--features mnn` 重编，但 `libanydoc_mnn.so`
   和 `libMNN.so` 复用 V4 基线；MNN 已做 170/170 零差异，性能不在本轮
   范围内。
6. **V10 可选复核未做。** 任务将其列为可选，且收尾时宿主不安静；未在
   kylin-v10 上重跑四输入 A/B。

## 8. 容器清理

- `kylin-v10` 已停止（`docker stop kylin-v10`，状态 exited）。
- `zd-kylin-v4` 内无遗留 anydoc/zd-*.py 进程；保留引擎、基线、集成输出和
  `/root/zd-*.py` 供复核。
- 未操作 `slint-fidelity`，未动语料与 `/root/zd-baseline`。
- 未 push、未 tag、未动 NAS、未写 `/vol1`、未发布。
