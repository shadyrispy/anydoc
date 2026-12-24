# 表格 cell：线程数 + 并行调用（零差异）— item 226

- 日期：2026-12-24（任务日期 2026-12-23）
- 工作树：`/Users/esc/orca/workspaces/anydoc/anydoc-cellbatch`
- 分支：`feat/table-cell-batch-0215`，基线 `d2aab62`
- 性质：实验性性能开关；未升版本（仍 `0.2.14 dev`）、未 push/tag/NAS
- 设备：V10 容器 `kylin-v10`（银河麒麟 V10，aarch64，10 核）；
  P20 `EML-AL00` 本轮 `adb devices` 为空，V4 未测（见 §6）

## 0. 结论

1. **零差异通过。** 新配置（threads=1 串行、threads=8 并行 2/4/8）对着
   baseline（threads=8、串行）在四个固定输入上逐字节一致，`--timing`
   开/关也一致（56 个判定全过）；170 文件语料（main+supp）三档新配置
   全部 0 差异；103 只出现既有的两个 qppocr 哈希，没有新输出集合。
2. **关键假设有一处不成立：qppocr 线程池是进程级、首次使用定容的。**
   `Engine::threads(n)` 只在建引擎时 `par::set_threads(n)`，池首次使用时
   定容、之后 no-op。cell 引擎是页面 OCR 之后才惰性构建的，所以
   `ANYDOC_QPPOCR_CELL_THREADS=1` 在流水线里**不可能**只把 cell 引擎降到
   1 线程：实测日志为 `threads=1 pool=8`。因此真正的“每 cell 单线程”杠杆
   不是线程数，而是 `qppocr_kernels::par::set_serial_execution(true)`
   （逐位一致，只是不 fork）。
3. **“小 cell 用 8 线程反而慢”在 V10 上不成立。** 单 cell 8 线程 24.43ms，
   1 线程 67.63ms（慢 2.77×）。8 线程池的 fork/join 开销约占单次 24.43ms
   的 **65%**（理想 8 路 = 8.45ms，实际 24.43ms，差 15.98ms）。
4. **cell 级并行（每 cell 关掉内部 fork）在 V10 上只拿到 ~1.5×。**
   table 墙钟 16.39s → 11.01s（par8），进程墙钟 26.32s → 20.79s（1.27×），
   代价是 RSS 388MB → 1317MB（3.4×）。因为 baseline 本来就把每个 cell 内部
   铺满 8 核；并行 cell 省下的是每次调用的 fork/join，不是新增核。
5. **默认关闭**（`ANYDOC_TABLE_CELL_PARALLEL` 未设/0）。零差异成立，但
   V10 收益温和、RSS 3.4×，P20 未测；先留作 opt-in（依据见 §7）。

## 1. 假设验证

| 假设 | 结果 | 证据 |
|---|---|---|
| `Engine: Send + Sync`，并发 `&self` 调用类型安全 | 成立 | `DeviceSession: Send + Sync`；`Engine` 只含 `Arc<dyn DeviceSession>` + 只读配置 |
| 线程数只影响调度、不影响结果 | 成立（本语料） | threads 8/4/2/1 串行，contract/005/page-text 哈希完全一致；103 仅在既有两哈希间跳 |
| 小 cell 用 8 线程池更慢 | **不成立（V10）** | 24.43ms/cell（t8）< 67.63ms/cell（t1） |
| cell 引擎可单独设 threads=1 | **不可表达** | 池进程级首次定容；日志 `threads=1 pool=8` |

补充：`set_serial_execution(true)` 保持 `threads()` 报真实池大小，只把
parallel_for 在本线程串行跑完，分块/累加序不变，所以**逐位一致**；
但它按 8 路切块、单线程跑，实测 106.6ms/cell，比真 t1（67.6ms）还慢 1.6×，
这是 par8 的 `table_ocr` 求和（58400ms）远高于 baseline 的原因。

## 2. 实现

- `src/ocr/engine.rs`
  - 新增 `ANYDOC_QPPOCR_CELL_THREADS`（`qppocr_cell_threads()`，正数，默认 1），
    只用于可选 cell 引擎的构建；日志追加 `threads=… pool=…`，
    `pool` 取 `qppocr_kernels::par::threads()`，直接暴露“请求 vs 实际池”。
  - det side 不动：主引擎仍 960；cell 引擎仍走既有 `ANYDOC_QPPOCR_CELL_SIDE`
    （`det_limit = side*4/5`），本次未改检测输入规则。
- `src/ocr/table.rs`
  - 开关 `ANYDOC_TABLE_CELL_PARALLEL`：未设/`0`/`off` = 串行（默认）；
    正整数 = worker 数（clamp 到任务数）。`ANYDOC_TABLE_CELL_PARALLEL_VERIFY=1`
    时并行后再串行跑一遍并逐条比对，漂移则用串行结果。
  - 先按原行主序生成**确定性任务表**（`build_cell_plans`）：同一 `lines_in_cell`、
    同两个 inset（2/5）、同一 `MAX_CELL_CROPS=48` 配额、同顺序；纯函数，无引擎调用。
  - `run_cell_jobs` 用 `std::thread::scope` 起 `min(parallel, jobs)` 个受限 worker，
    `AtomicUsize` 取任务；每个 worker `set_serial_execution(true)` +
    `enable_flush_denormals()`，结果按索引回填。
  - 回填后的“取更高置信度 / 拼 cell 文本 / 行输出”与串行代码逐行相同
    （`recover_rows_serial` 是原循环原样搬出，`recover_rows_parallel` 只替换
    取数来源）。第二 inset 的跳过判定依赖首个结果，故 skip 开启时走串行，
    保证配额与顺序完全一致。
  - worker panic 自动退回串行并记日志。
- `Cargo.toml` / `Cargo.lock`：新增直接依赖
  `qppocr-kernels = "=0.5.0"`（本就在依赖树里，仅多一条边）以调用
  `par::set_serial_execution` / `enable_flush_denormals`。

## 3. 零差异验证（V10）

固定输入：contract（`135-zcy-contract-jinhua.pdf`，40 页）、`103`、`005`、
`page-text.png`。配置：`B_t8_serial`（基线）、`t4/t2/t1_serial`、
`t8_par2/4/8`。每个都跑 `--timing` 开与关。

- 结果：56/56 判定 PASS；contract/005/page-text 哈希全等；103 只在
  `8bf5b860…` / `08455c6e…` 之间跳（历史集合），无新哈希。
- 漂移验证：`t8_par8_verify` 对 contract 的 548 个 cell 全部“并行结果 == 串行结果”，
  日志无 `drift`；哈希 == 基线。
- 170 文件语料（main 140 + supp 30）：`t1_serial`、`t8_par4`、`t8_par8`
  对 `B_t8_serial` 均 `common=170 only=0 diffs=0`。4 个 non-zero rc 是
  `000-corrupt / 001-encrypted / 089-corrupt / 091-encrypted`，四档一致（预期失败）。
- 无 crash/retry：所有 gate 日志无 `panicked` / `falling back` / `drift`。
- 单测 559 passed（≥555）；`cargo clippy --release --lib` 无 error，
  新函数无告警，`table.rs:205/210` 两条是既有网格检测告警。

原始数据：`raw/gate.json`（逐页 timing + RSS + 每配置哈希）、
`raw/gate_logs/`、`raw/diag/`、`raw/corpus/*.runs.tsv`。

## 4. V10 sweep（contract，40 页，548 个 cell 调用）

| 配置 | threads | parallel | wall s | table ms | table_ocr ms(Σ) | ms/cell | RSS MB |
|---|---:|---:|---:|---:|---:|---:|---:|
| B_t8_serial | 8 | 0 | 26.32 | 16388.3 | 13388.4 | 24.43 | 388 |
| t4_serial | 4 | 0 | 28.99 | 18595.2 | 15633.2 | 28.53 | 380 |
| t2_serial | 2 | 0 | 35.35 | 24501.4 | 21754.4 | 39.70 | 405 |
| t1_serial | 1 | 0 | 52.61 | 39777.2 | 37058.8 | 67.63 | 387 |
| t8_par2 | 8 | 2 | 31.95 | 22258.6 | 38593.1 | 70.42 | 519 |
| t8_par4 | 8 | 4 | 24.61 | 14683.1 | 42206.5 | 77.02 | 1001 |
| **t8_par8** | 8 | 8 | **20.79** | **11007.4** | 58400.8 | 106.57 | 1317 |

- 最优：`t8_par8`。table 墙钟 16.39s→11.01s（**1.49×**），进程墙钟
  26.32s→20.79s（**1.27×**）；`t8_par4` 只有 1.12×/1.07× 但 RSS 低一些。
- `table_ocr` 在并行档是“各调用墙钟之和”（跨线程相加≈CPU 时间），
  不能和串行的墙钟直接比；墙钟看 `table`/`wall`。
- **“253ms/cell 里池开销占多少”**：V10 上单 cell 8 线程 24.43ms，1 线程
  67.63ms；理想 8 路 8.45ms，故 fork/join+调度 ≈ **15.98ms/cell（65%）**，
  有用计算 ≈ 35%。这与“253ms 里大头是池开销”的方向一致，但 V10 的绝对值
  是 ~24ms/cell，不是 253ms（253ms 应属 P20 档）。
- 崩溃/重试：0；验证模式漂移：0。

## 5. 默认值

- `ANYDOC_TABLE_CELL_PARALLEL` 默认 **0（关闭）**。
- 依据：零差异成立；但 V10 最好档仅 1.27× 墙钟、RSS 3.4×（1.32GB），
  P20 未连线无法验证设备上收益/内存，故保持 opt-in，不改变默认路径。
  现场若选开启，建议 `ANYDOC_TABLE_CELL_PARALLEL=8`（10 核 V10），
  内存敏感则 4。
- `ANYDOC_QPPOCR_CELL_THREADS` 默认 1，但**只在 cell 引擎是首个开池者时才有
  效**；当前“页面 OCR → 表格恢复”顺序下恒为 no-op（日志 `pool=8`），
  保留作隔离实验用。
- 回滚：不设任何新 env 即完全回到旧行为；代码层串行路径就是原循环。

## 6. P20 V4（未执行）

`adb devices` 为空（P20 `EML-AL00` 未连接），故未做 glibc223 构建与
135 合同两引擎各 1 次最优配置，也未取 V4 的 `table_ocr ≤90s / table ≤100s`
目标。V10 上零差异与 1.49× table 收益可作为 V4 复测的前置依据。

## 7. 交付

- 代码：本地 commit（见 `git log`），未 push/tag/NAS、未升版本。
- 报告：本文件；工作树 `reports/cell-parallel-2026-12-23/` 留一份，
  证据目录 `/Users/esc/Documents/kylin/_shared/workspace-evidence/anydoc-cell-parallel-2026-12-23/`。
- 引擎：`/root/engines/engine-0.2.15-cellpar/`（V10 原生 aarch64，
  复用 celleng 的 models/libpdfium）；`engine-commit.txt` 记 `build_id=0.2.15-cellpar-v10native`。
- 收尾：已 `docker stop kylin-v10`；P20/proot/锁未涉及（设备未连）。

## 8. 复现

```sh
# gate + sweep（V10 容器内）
cd /root/cellpar-v10
python3 raw/bench.py --out gate

# 170 文件语料
for c in B_t8_serial t1_serial t8_par4 t8_par8; do
  python3 raw/corpus.py --config $c --out corpus-$c
done
python3 raw/compare_corpus.py corpus-B_t8_serial/runs.tsv corpus-t8_par8/runs.tsv
```

## 9. 限制

- qppocr 池进程级，无法做“cell=1、主引擎=8”的并存配置；本报告的
  “threads=1”是整进程池=1（会拖慢页面 OCR），仅用于标定池开销。
- `set_serial_execution` 与真 1 线程逐位一致但性能不同（前者更慢），
  并行档的 `table_ocr` 是 CPU 求和，解读以 `table`/`wall` 为准。
- 103 的段落切分本身非确定，判定按“历史哈希集合”而非单值。
