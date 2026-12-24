# 表格 cell 并行：V4/P20 复测（item 226）

- 日期：2026-12-24
- 工作树：`/Users/esc/orca/workspaces/anydoc/anydoc-cellbatch`
- 分支：`feat/table-cell-batch-0215`
- HEAD：`a154c26cc29d961a26b77498c53a7decdc01f9d6`
- 性质：只读基准 + 构建；未改代码语义、未升版本、未 push/tag/NAS
- P20：Huawei `EML-AL00`（Kirin 970），Termux `proot-distro` 内
  Kylin 4.0.2 SP4，glibc 2.23，`nproc=8`，内存 5661MB

## 0. 结论

1. **V4 构建完成。** 从 `a154c26` 重建了
   `/root/engines/engine-0.2.15-cellpar-glibc223/`，features=mnn，MNN bridge
   同源重编；所有交付对象的 GLIBC 上限为 2.18，满足 glibc 2.23 目标。
2. **P20 八线程有收益但未达目标。** 135 合同（40 页）qppocr：
   `table` 从新引擎串行档的 156.01s 降到 119.75s（1.30×），进程 wall
   255.76→228.54s（1.12×）；相对老基线的 wall 231.04s 仅快 1.1%。
   `table ≤ 100s` 未达到，RSS 从 1.45GiB 升到 4.28GiB。
3. **不建议在 P20/Kylin4 默认开启。** 四档输出逐字节一致，但 8 线程
   在 proot/8 核上只换来 1% 的基线 wall 改善，并付出约 3× 内存；
   `parallel=4` 甚至比串行更慢。保留 opt-in 实验开关即可。
4. **零差异通过。** 135 合同的 baseline、新引擎未设、4、8 四档均为
   `f7c8dcf4…`；103/005/page-text 也落在 V10 允许哈希集合内。

## 1. 构建

构建在 Mac 的 `kylin-v10` Docker 容器内完成（aarch64，10 核），沿用既有
glibc223 流程：

- sysroot：`/tmp/sysroot223`（Ubuntu 16.04，glibc 2.23）
- C 链接器包装：`/root/cellpar-v4-20261224/cc223`
- Rust：`rustc 1.100.1` / `cargo 1.100.1`
- 源码归档：`git archive HEAD`，SHA-256
  `42e0d261fc1a041d6d98d82e9c88f507e1e169c3809b57269e9ec13c7284a3f1`

主构建：

```sh
cd /root/cellpar-v4-20261224/src
export CARGO_TARGET_DIR=/root/v4p20-20261223/target
bash scripts/build-glibc223.sh \
  --sysroot /tmp/sysroot223 \
  --work /root/cellpar-v4-20261224 \
  --out /root/engines/engine-0.2.15-cellpar-glibc223 \
  --pdfium /root/engines/engine-0.2.15-threadfix-glibc223/lib/libpdfium.so \
  --build-id 0.2.15-cellpar-v4-p20 \
  --commit a154c26cc29d961a26b77498c53a7decdc01f9d6

RUSTFLAGS="-C linker=/root/cellpar-v4-20261224/cc223" \
ANYDOC_BUILD_ID=0.2.15-cellpar-v4-p20 \
CARGO_TARGET_DIR=/root/v4p20-20261223/target \
cargo build --release --target aarch64-unknown-linux-gnu \
  --bin anydoc --features mnn
```

bridge 同源重编：

```sh
MNN_LIB_DIR=/root/engines/engine-0.2.15-threadfix-glibc223/lib \
MNN_INCLUDE_DIR=/root/bench-mnn/include \
CARGO_TARGET_DIR=/root/v4p20-20261223/target-bridge \
RUSTFLAGS="-C linker=/root/cellpar-v4-20261224/cc223 \
  -C link-arg=-Wl,-rpath,\$ORIGIN" \
cargo build --manifest-path mnn-bridge/Cargo.toml --release \
  --target aarch64-unknown-linux-gnu
```

模型/pdfium/MNN 复用现有 V4 引擎：

| 资产 | SHA-256 |
|---|---|
| `libpdfium.so` | `707a08db629c8e05a2ef675813b7058a34451cd157dde45cd5bd4ccf69020d0a` |
| `libMNN.so` | `0466413368764ce65460c60ebb92a5a12da5b931e5d74d773455c4f194bbe32f` |
| `models/`（8 个模型 + 2 个字典） | 与 `engine-0.2.15-threadfix-glibc223/models` 逐文件一致 |

交付目录：

```text
/root/engines/engine-0.2.15-cellpar-glibc223/
  bin/anydoc
  lib/libMNN.so
  lib/libanydoc_mnn.so
  lib/libpdfium.so
  models/
  engine-commit.txt
  BUILD-INFO.txt
  SHA256SUMS
```

版本：

```text
anydoc 0.2.14 0.2.15-cellpar-v4-p20
```

ABI：

| 文件 | max GLIBC | max GLIBCXX |
|---|---|---|
| `bin/anydoc` | `GLIBC_2.18` | — |
| `lib/libanydoc_mnn.so` | `GLIBC_2.18` | `GLIBCXX_3.4.21` |
| `lib/libMNN.so` | `GLIBC_2.17` | `GLIBCXX_3.4.21` |
| `lib/libpdfium.so` | `GLIBC_2.17` | — |

打包：

- `/tmp/anydoc-engine-0.2.15-cellpar-glibc223-a154c26.tar.gz`
- 76,209,577 bytes
- SHA-256
  `9dff3a267a81abbb03c8cd877a82ac1ec3fd724c9d8257ca6a8ebba149a69cc3`
- 容器内重新解包后与构建目录 `diff -qr` 一致

容器内 smoke（不是 V4 结果）：

- `page-text` + qppocr + `ANYDOC_TABLE_CELL_PARALLEL=4`：
  `5b59caf04e30d60d7ec3b38622e15f0f32109e7e1825d22c4070226cf41022b8`
- `page-text` + MNN + `--mnn-engines 1`：bridge 成功加载，
  `9e32e2de0d84538b6ba63cf6065f67f27ff5ff9e9dab9da50bfe53e42de0b3de`

## 2. P20 环境与方法

- ICMP 始终被拦截；`08:43:37` 的 `adb connect` 成功，设备在线后即停止轮询。
- kylin4：Python 3.5.2、busybox、5661MB 内存、glibc 2.23、`nproc=8`。
- 测量前每个引擎用 `page-text` 预热一次；135 合同每档测量 1 次。
- 运行时只启动 kylin4；Termux 与容器两处 `kylin-test.lock` 均在测量期间存在。
- 屏幕常亮；`--ocr-tier tiny --ocr-dpi 300 --timing`；qppocr 默认线程池。
- 峰值 RSS 来自 `busybox time -v` 的 `Maximum resident set size`。

## 3. P20 135 合同结果

老基线 `engine-0.2.15-threadfix-glibc223` 的 `--timing` 日志没有
`table=`/`table_ocr=` 字段，所以其 table 子项为 `NA`；新引擎未设档用于
同代码的 table 计时，老基线用于输出哈希与进程 wall 对照。

| 项目 | 老基线 | 新引擎未设 | `parallel=4` | `parallel=8` |
|---|---:|---:|---:|---:|
| `table_ms` | NA | 156,010.99 | 156,951.12 | **119,749.09** |
| `table_ocr_ms` | NA | 141,728.35 | 523,935.27 | **709,788.08** |
| 进程 wall | **231.038s** | 255.757s | 263.275s | **228.541s** |
| 峰值 RSS | **1.45GiB** | 1.49GiB | 3.85GiB | **4.28GiB** |
| 输出 SHA-256 | `f7c8dcf4…` | `f7c8dcf4…` | `f7c8dcf4…` | `f7c8dcf4…` |

说明：

- `table_ocr` 在并行档是所有 cell worker 的 CPU 求和，不是墙钟；
  `parallel=8` 的 709.79s 约为 119.75s table wall 的 5.9 倍，符合 8 worker
  并行。不能直接把该数当作 90s 墙钟目标，但串行档也只有 141.73s。
- `parallel=8` 相对新引擎未设：table 1.30×、wall 1.12×；
  相对老基线 wall 只有 1.01×。相对目标 `table ≤ 100s` 仍高 19.75s。
- `parallel=4` 相对未设档没有 table 收益，wall 还慢 3%，RSS 已升到 3.85GiB。
- 新引擎未设档比老基线 wall 慢 10.7%，但输出完全一致；老引擎缺 table
  子项，单次结果不足以区分计时开销、排序和热状态影响。
- `parallel=8` 峰值时容器 free 一度只有约 150–311MB，进程未 OOM，
  但距离 5661MB 设备上限已很近。

设备状态：结束前 thermal status 0；system_h 约 42.6°C、cluster1 50°C、
battery 39°C；电量 79%。

## 4. 103 / 005 / page-text

取 contract `table_ms` 较低的 `parallel=8`，各跑 1 次：

| 输入 | table_ms | wall | RSS | SHA-256 | 与 V10 |
|---|---:|---:|---:|---|---|
| 103 | 1,635.67 | 96.886s | 1.43GiB | `08455c6ee3da…` | V10 允许变体 |
| 005 | 0.29 | 11.385s | 0.92GiB | `2ef432114df5…` | 一致 |
| page-text | 0.03 | 1.021s | 0.34GiB | `5b59caf04e30…` | 一致 |

103 的段落切分允许两套历史哈希；本次命中
`08455c6ee3da30b0345e71335a3bb3eca75b0c601ada0f68a8fc593b352f6b3c`。

## 5. 默认建议

**不建议默认开启 `ANYDOC_TABLE_CELL_PARALLEL`。** 在 P20/Kylin4 上：

- 8 线程虽把 table 降到 119.75s，但仍未达到 100s；
- 相对老基线进程 wall 只有 1% 改善，4 线程反而退化；
- RSS 约 3×，8 线程运行时接近设备内存上限；
- 收益与风险不匹配，保留 opt-in 供后续配置/环境实验。

## 6. 复现

主机侧：

```sh
adb connect 192.168.1.140:45678
adb shell svc power stayon true
adb shell settings put system screen_off_timeout 2147483647
adb shell mkdir -p /sdcard/Download/cellpar
adb push /tmp/anydoc-engine-0.2.15-cellpar-glibc223-a154c26.tar.gz \
  /sdcard/Download/cellpar/
adb push scripts/p20-run.sh scripts/run-cellpar-p20.py scripts/contract.txt \
  /sdcard/Download/cellpar/
```

Kylin4：

```sh
adb shell 'run-as com.termux touch files/usr/tmp/kylin-test.lock'
adb shell 'run-as com.termux env \
  HOME=/data/data/com.termux/files/home \
  PREFIX=/data/data/com.termux/files/usr \
  PATH=/data/data/com.termux/files/usr/bin:/data/data/com.termux/files/usr/bin/applets \
  TERM=xterm-256color \
  /data/data/com.termux/files/usr/bin/proot-distro login kylin4 -- \
  /bin/bash -c "touch /tmp/kylin-test.lock; \
    sh /sdcard/Download/cellpar/p20-run.sh"'
```

`p20-run.sh` 校验包哈希、解包到
`/root/engines/engine-0.2.15-cellpar-glibc223`，依次跑老基线、新引擎未设、
`parallel=4`、`parallel=8`，再对 4/8 较优者跑 103/005/page-text。
原始 TSV 在 `/root/cellpar-v4/raw/results.tsv`。

收尾：

```sh
adb shell 'run-as com.termux sh -c \
  "rm -f files/usr/tmp/kylin-test.lock \
   files/usr/var/lib/proot-distro/containers/kylin4/rootfs/tmp/kylin-test.lock"'
adb shell 'svc power stayon false; \
  settings delete system screen_off_timeout; \
  am force-stop com.termux'
```

## 7. 收尾

- `kylin-v10`：报告写完后 `docker stop kylin-v10`
- P20：kylin4 已退出，`proot_count=0`，`termux_count=0`
- P20 两处锁均已删除；`svc power stayon false`，屏幕超时覆盖已删除
- 工作树：仅新增报告副本，没有代码语义改动

## 8. 证据

- `raw/build/build-main.log`、`build-main-mnn.log`、`build-bridge.log`
- `raw/build/selfcheck.txt`、`abi-check.txt`、`package.sha256`
- `raw/build/package-tree-check.log`、`v10-smoke*.log`
- `raw/build/runner-v10-dryrun*`：V10 采集链路 dry run（非 V4 结果）
- `raw/p20/results.tsv`：P20 全部条目
- `raw/p20/summary.txt`：哈希与目标判定
- `raw/p20/extracted/raw/logs/`：逐输入 anydoc 日志
- `raw/p20/extracted/out/`：全部输出 Markdown
- `raw/p20/output-hashes-host.txt`：主机侧重新计算的哈希
- `raw/p20/reachability.log`、`push.log`、`preflight.log`、`launch.log`
- `raw/p20/run-console.log`、`environment.txt`
- `raw/p20/battery.txt`、`thermal.txt`、`cleanup*.log`
- `scripts/p20-run.sh`、`scripts/run-cellpar-p20.py`、`scripts/contract.txt`
