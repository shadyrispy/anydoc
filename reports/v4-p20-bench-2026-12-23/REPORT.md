# anydoc MNN vs qppocr 在 P20 Kylin4（V4 / glibc 2.23）的速度对比

- 日期：2026-12-23
- 源码：`feat/mnn-reccopy-0215`，`960395a5a34622b355e68f246940f5d55706add9`
- 目标机：Huawei P20（EML-AL00，Kirin 970，4×A73 + 4×A53），Termux `proot-distro` 内的 Kylin 4.0.2 SP4，glibc 2.23
- 性质：只读基准测试；未改产品代码、未升版本、未 push/tag/NAS
- 引擎：`/root/engines/engine-0.2.15-reccopy-glibc223/`

## 1. 结论

在 P20/Kylin4 的 proot 环境中，**默认参数下 qppocr 在三个固定输入上都明显快于 MNN**。MNN 的默认并行配置在该环境中被线程/proot 系统调用开销拖住，尤其表现为大量 voluntary context switch 和低 CPU 利用率。

| 输入 | MNN cold | qppocr cold | MNN/qppocr | MNN hot 中位数 | qppocr hot 中位数 | MNN/qppocr |
|---|---:|---:|---:|---:|---:|---:|
| `005-multipage.pdf` | 61.98s | 9.50s | 6.53× | 55.73s | 8.97s | 6.21× |
| `103-nuaa_tupian.pdf` | 358.96s | 98.58s | 3.64× | 473.88s（仅 1 次 hot） | 115.89s | 4.09× |
| `page-text.png` | 12.86s | 1.85s | 6.95× | 26.67s | 1.77s | 15.11× |

关键限定：

- 这是 **P20 单机结果**，只代表 Kirin 970 + proot/Kylin4，不代表 FT-2000。
- MNN 的 `005` 在默认 8 引擎下约 50–62s；仅作为诊断加上 `--threads 1` 后降到 **15.58s**，voluntary context switch 从约 313 万降到 2.0 万。正式矩阵没有改默认并行参数。
- `103` 的 MNN 第二个 hot 跑到 7m53s 后按协调器要求停止；cold 359s + 一次 hot 474s 已足以确认慢，未继续消耗时间。
- P20 热降频和内存压力明显：`page-text` MNN hot 从 19.0s 升到 28.2s；`103` MNN 峰值 RSS 2.44GB，当时主机只剩约 98MB free。

## 2. V4 构建

### 2.1 工具链与 sysroot

构建在 Mac 的 `kylin-v10` Docker 容器内完成（aarch64，容器 glibc 2.31），目标工具链：

- sysroot：`/tmp/sysroot223`（Ubuntu 16.04，glibc 2.23；`libc6`/`libc6-dev`/`linux-libc-dev`）
- C 链接器包装：`/root/anydoc-v4/cc223`
- C++ 链接器包装：`/root/v4p20-20261223/cxx223`
- Rust：`rustc 1.100.1` / `cargo 1.100.1`
- MNN 头文件：`/root/bench-mnn/include`（3.6.2）
- V4 `libMNN.so`：`0.2.14-badfcb4-aarch64-glibc223/lib/libMNN.so`，SHA-256
  `0466413368764ce65460c60ebb92a5a12da5b931e5d74d773455c4f194bbe32f`
- `libpdfium.so`：V4 旧包，SHA-256
  `707a08db629c8e05a2ef675813b7058a34451cd157dde45cd5bd4ccf69020d0a`

### 2.2 主程序

从 `git archive HEAD` 的干净源码构建：

```sh
cd /root/v4p20-20261223/src
OUT=/root/engines/engine-0.2.15-reccopy-glibc223 \
CARGO_TARGET_DIR=/root/v4p20-20261223/target \
bash scripts/build-glibc223.sh \
  --sysroot /tmp/sysroot223 \
  --work /root/v4p20-20261223 \
  --out /root/engines/engine-0.2.15-reccopy-glibc223 \
  --pdfium /root/anydoc-v4-p20-build/old/lib/libpdfium.so \
  --build-id 0.2.15-reccopy-v4-p20 \
  --commit 960395a5a34622b355e68f246940f5d55706add9

cd /root/v4p20-20261223/src
RUSTFLAGS="-C linker=/root/v4p20-20261223/cc223" \
ANYDOC_BUILD_ID=0.2.15-reccopy-v4-p20 \
CARGO_TARGET_DIR=/root/v4p20-20261223/target \
cargo build --release --target aarch64-unknown-linux-gnu \
  --bin anydoc --features mnn
```

说明：`scripts/build-glibc223.sh` 本身没有传 `--features mnn`，第一次产物因此报
`this anydoc build has no MNN support`；随后用同一工具链补建 `--features mnn`，
最终 `bin/anydoc` 才是本报告使用的二进制。`engine-commit.txt` 已写
`source_commit=960395a5a34622b355e68f246940f5d55706add9`。

### 2.3 MNN bridge

```sh
cd /root/v4p20-20261223/src
CC=/root/anydoc-v4/cc223 \
CXX=/root/v4p20-20261223/cxx223 \
RUSTFLAGS="-C linker=/root/anydoc-v4/cc223 -C link-arg=-Wl,-rpath,\$ORIGIN" \
MNN_LIB_DIR=/root/anydoc-v4-p20-build/old/lib \
MNN_INCLUDE_DIR=/root/bench-mnn/include \
CARGO_TARGET_DIR=/root/v4p20-20261223/target-bridge \
cargo build --release --target aarch64-unknown-linux-gnu \
  --manifest-path mnn-bridge/Cargo.toml
```

第一次 bridge 编译缺 `/tmp/sysroot223/usr/include/linux/errno.h`，用
`/root/dkbuild3/dockeeper/v4/setup-sysroot223.sh /tmp/sysroot223` 补齐
`linux-libc-dev` 后通过，没有用产品代码绕过。

### 2.4 GLIBC 与依赖自检

在 P20 Kylin4 内用 `readelf` 实测：

| 文件 | max GLIBC | max GLIBCXX | 关键依赖 |
|---|---:|---:|---|
| `bin/anydoc` | **2.18** | — | libdl, libgcc_s, libpthread, libm, libc |
| `lib/libanydoc_mnn.so` | **2.18** | **3.4.21** | libMNN, libstdc++, libm, libpthread, libgcc_s, libdl, libc, ld |
| `lib/libMNN.so` | 2.17 | 3.4.21 | 旧 V4 包原库 |
| `lib/libpdfium.so` | 2.17 | — | 旧 V4 包原库 |

bridge 的 `RUNPATH` 为 `$ORIGIN`；`ldd` 只列出 V4 包/sysroot 可用库。
`anydoc --version` 输出：`anydoc 0.2.14 0.2.15-reccopy-v4-p20`。

### 2.5 组装清单

| 路径 | 大小 | 说明 |
|---|---:|---|
| `bin/anydoc` | 14,161,840 | 本次 `960395a`，`--features mnn` |
| `lib/libanydoc_mnn.so` | 4,674,240 | 本次 bridge 重编 |
| `lib/libMNN.so` | 3,109,480 | V4 旧包复用 |
| `lib/libpdfium.so` | 7,866,704 | V4 旧包复用 |
| `models/` | — | V4 旧包整目录复用（tiny/small 的 `.mnn`/`.onnx` 和词典） |
| `engine-commit.txt` | 366 | `source_commit=960395a...` |
| `BUILD-INFO.txt` | — | `features=mnn`、bridge/GLIBC 信息 |
| `SHA256SUMS` | — | 关键文件校验 |

最终包：

- `/tmp/anydoc-v4p20-20261223-v2.tar.gz`
- 76,188,141 bytes
- SHA-256 `cf9aba3d0ab0a916dfbb8df31ef8d52db8de47c4bd2b7dabc68872ffe69a03ce`

## 3. 基准环境与方法

- 容器：Kylin 4.0.2 SP4，`nproc=8`，Kirin 970，内存 5661MB；开始时容器报告 available 1775MB，容器 loadavg 0.12/0.07/0.02。
- 运行时是 Termux `proot-distro login kylin4`；`proot` 本身在采样时约 101% CPU，MNN 线程池会触发大量 syscall 拦截。
- Android 主机侧 `uptime`/`loadavg` 在测试时为 47–49，但 `top` 显示约 678–725% / 800% 空闲，3580+ 个任务基本都在 sleeping；这是华为后台任务和容器混合下的 loadavg 噪声，不是持续 49 核 CPU 占用。测试时没有启动 WPS/桌面/X。
- 内存不是完全宽裕：MNN 103 峰值 RSS 2.44GB，采样时主机 free 约 98MB，swap 已使用约 600MB。
- 输入：
  - `/root/real-corpus-2026-12-22/main/005-multipage.pdf`
  - `/root/real-corpus-2026-12-22/main/103-nuaa_tupian.pdf`
  - `/root/page-text.png`
- 固定环境变量：

```sh
LD_LIBRARY_PATH=<engine>/lib
ANYDOC_MODELS=<engine>/models
ANYDOC_MNN_LIB=<engine>/lib/libanydoc_mnn.so
PDFIUM_LIB_PATH=<engine>/lib/libpdfium.so
```

- 命令统一为：

```sh
anydoc <input> --engine <mnn|qppocr> --ocr-tier tiny --ocr-dpi 300
```

- 不传 `--threads`、不传 `--mnn-engines`，保持默认并行参数。
- 每文件每引擎 cold 1 + hot 2；`page-text` 额外 hot 1 次。
- cold 前用 `dd iflag=nocache` 逐出输入和引擎库/模型缓存，hot 不逐出。
- 用 `date +%s%N` 包围进程，并同时用 `busybox time -v` 取 elapsed / CPU / 峰值 RSS；表中 wall 用 `date` 前后差。
- 两处锁 `$PREFIX/tmp/kylin-test.lock` 和容器 `/tmp/kylin-test.lock` 全程持有。

## 4. 基准结果

### 4.1 主表

| 文件 | 引擎 | cold | hot 明细 | hot 中位数 | 峰值 RSS | 输出 SHA-256 |
|---|---|---:|---|---:|---:|---|
| 005 | MNN | 61.977s | 49.734 / 61.732s | 55.733s | 1,662,048 KB | `bb4a6ff9…` |
| 005 | qppocr | 9.498s | 8.983 / 8.954s | 8.969s | 1,436,128 KB | `2ef43211…` |
| 103 | MNN | 358.958s | 473.881s（hot 1；hot 2 已停止） | 473.881s | 2,441,120 KB | `62c8a661…` |
| 103 | qppocr | 98.583s | 116.299 / 115.473s | 115.886s | 2,095,184 KB | `08455c6e… / 8bf5b860…` |
| page-text | MNN | 12.855s | 19.031 / 28.175 / 26.674s | 26.674s | 625,264 KB | `9e32e2de…` |
| page-text | qppocr | 1.849s | 1.847 / 1.765 / 1.699s | 1.765s | 392,160 KB | `5b59caf0…` |

RSS 为对应引擎该文件所有 runs 的最大值。MNN/qppocr 比值见第 1 节。

### 4.2 输出一致性

MNN：

- `005`：`bb4a6ff90c067bbcbeb9847aa30ba5c875302e7eaa089b54a3fda081cb2d6638`，与 V10 基线一致。
- `103`：`62c8a661607cd292e1d0ee78397650482f3b83d84ce40269da93dbc7de912aed`，属于任务允许的 `62c8a661…`，不属于 `f0c45873…`。
- `page-text`：`9e32e2de0d84538b6ba63cf6065f67f27ff5ff9e9dab9da50bfe53e42de0b3de`，与 V10 基线一致。

qppocr：

- `005`：`2ef432114df5f43ffac506a784f69bf4bda223b482fd1d9456eda349558d3b39`
- `103`：前两次 `08455c6ee3da30b0345e71335a3bb3eca75b0c601ada0f68a8fc593b352f6b3c`，第三次 `8bf5b860099e31a192252198b1d3faf8d7630bc4e67d1eac15f877f614fff12f`，两者都在允许变体内
- `page-text`：`5b59caf04e30d60d7ec3b38622e15f0f32109e7e1825d22c4070226cf41022b8`

**qppocr 的 `005` / `page-text` 哈希与 MNN 的 `bb4a…` / `9e32…` 不同是引擎差异，不是 V4 回归。** 我在 V10 上用 `engine-0.2.15-reccopy` 重跑 qppocr，得到：

```text
005.md    2ef43211…
103.md    8bf5b860…
page.md   5b59caf0…
```

即 V4 与 V10 的当前 qppocr 输出在同文件上完全一致。旧 V4 包（`badfcb4`）的 qppocr 输出是
`1c896ff3…`（005）和 `c8f2718e…`（page-text），对应旧提交的输出；不能把旧包和
`960395a` 的 qppocr 输出直接当成 A/B 回归。

## 5. 诊断：为什么 MNN 在 P20 上会慢

### 5.1 旧 V4 包对照

同一容器、同一 `005`、同一 `--engine mnn --ocr-tier tiny --ocr-dpi 300`：

| 引擎 | cold wall | 峰值 RSS | voluntary context switches | 输出 |
|---|---:|---:|---:|---|
| 旧 V4 0.2.14 `badfcb4` | **96.76s** | 1,323,696 KB | 5,293,342 | `21b24bae…` |
| 新 `960395a` 默认 | **61.98s** | 1,601,424 KB | 3,128,168 | `bb4a6ff9…` |
| 新 `960395a` `--threads 1` | **15.58s** | 1,621,296 KB | 20,419 | `bb4a6ff9…` |

旧包也慢，因此 **50–60s 不是本次 glibc223 重编引入的**；新包默认比旧包快约
1.56×，但仍被 proot/线程同步开销拖住。

`--threads 1` 只是诊断，不是正式基准：它把 CPU 使用率从约 96% 提高到 217%，
voluntary context switch 降到约 1/153，005 降到 15.58s，输出哈希仍是 `bb4a…`。
这指向 MNN 默认 8 个识别 session + det 多线程在 proot 下过度同步/超订，而不是
模型或输出正确性问题。

### 5.2 热降频/负载

- `page-text` MNN：cold 12.86s，随后 hot 19.03 → 28.18 → 26.67s。
- `103` MNN：cold 358.96s，hot 473.88s；hot 比 cold 慢 32%，与持续高 CPU、内存压力和热降频一致。
- `103` qppocr：cold 98.58s，hot 116.30 / 115.47s，也存在同类热降频。

因此 hot 数据有明显时间漂移，不应把两次 hot 当成精确可重复常量；报告保留全部
实测值和热中位数。

## 6. 失败项与限制

1. **首次主程序构建没有 MNN feature**：`build-glibc223.sh` 只执行
   `cargo build --bin anydoc`，最初产生 `this anydoc build has no MNN support`；
   已用同一 sysroot/cc223 补建 `--features mnn`，最终包为修正版。
2. **首次 bridge 构建缺 `linux/errno.h`**：sysroot 少了 `linux-libc-dev`；
   用既有 `setup-sysroot223.sh` 补齐后通过，未改产品代码。
3. **103 MNN 的第二个 hot 被停止**：第一版长跑在 6m36s 处被手动终止（rc=15，
   未计入主表）；专门重跑得到 cold 358.96s，hot 1 473.88s。按协调器要求不再
   追第二个 hot。
4. **主机/容器指标口径**：容器 `uptime` 是 proot 的合成低负载（0.12），不能
   代表 Android 主机；主机 loadavg 47–49 与 `top` 的 678–725% idle 矛盾，说明
   它是华为后台任务/负载统计噪声。实际 CPU 和 context switch 以 run 日志为准。
5. **内存压力**：MNN 103 峰值 2.44GB，采样时主机 free 约 98MB，swap 已使用；
   这会影响 103 的绝对时间，不能与 V10 的 5.2s 直接按 CPU 主频比例换算。
6. **单机结论**：P20 Kirin 970 的结果不代表 FT-2000，也不代表 V10 容器内的
   原生（非 proot）性能。
7. **qppocr 数据的二进制版本**：qppocr 三组 runs 取自同一 `960395a` 源码的首版
   main（尚未补 `--features mnn`）；MNN feature 只增加 MNN 支持，不改 qppocr
   代码路径，且 qppocr 输出已与 V10 当前 qppocr 逐文件哈希一致。MNN 表内数据
   全部来自最终 `--features mnn` 二进制。

## 7. 原始证据

- `raw/summary.json`：机器可读汇总、比值、构建与环境
- `raw/p20/v4p20-evidence.tar.gz`：P20 拉回的原始 results/load/env/ELF 输出
- `raw/p20/v4p20-bench/results.tsv.bak-…`：qppocr 全部 runs
- `raw/p20/v4p20-bench/mnn-103-result.tsv`：MNN 103 cold/hot
- `raw/p20/v4p20-bench/mnn-page-results.tsv`：MNN page-text cold/hot
- `raw/p20/v4p20-bench/out/`：所有 `.md` 与 `busybox time -v` 日志
- `raw/p20/old014-005-mnn.log`、`raw/p20/old014-page-text-mnn.log`：旧 V4 对照
- `raw/p20/diag-threads1-005.log`：`--threads 1` 诊断
- `raw/build/`：主程序/bridge 构建日志、`engine-commit.txt`、`BUILD-INFO.txt`、`SHA256SUMS`
- `raw/v10-qpp-check.txt`：V10 当前 qppocr 对同输入的哈希
- `raw/host-env-idle.txt`：Android 主机环境/负载快照

## 8. 收尾

测试结束删除两处锁、退出 kylin4、执行 `docker stop kylin-v10`；未 stop 手机。
