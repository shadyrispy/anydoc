# Changelog

本仓库自上游 v0.2.5 fork 后自行递增版本；格式参照 Keep a Changelog。

## 0.2.9 — 2026-12-14

MNN 成为默认 OCR 引擎（ocr-rs 行间并行），qppocr 保底；修复目录模式跨页
furniture 误删正文。协议只加字段，旧路径请求语义不变。

### Added

- `--engine auto|mnn|qppocr`（默认 `auto`）：有 bridge + `libMNN.so` + 对应
  档位 `.mnn` 时用 MNN，缺任一项回退 qppocr 并在 stderr 记录原因。serve
  路径请求与 `ocr_page` 也可带 `engine`，响应 `engine` 字段写实际引擎身份
  （如 `mnn ocr-rs 2.4.1/tiny/8eng`）。
- `--mnn-engines N` / `ANYDOC_MNN_ENGINES`：独立识别引擎数，默认可用核数
  （上限 8，4 核用 4）；`1` 为串行。每引擎 `numThread=1`、`batch_size=1`、
  独立互斥；CPU backend only；整页 RGB 只解码一次，各引擎共享。
  `ANYDOC_MNN_BATCH=0` 可让串行路径也按 batch1 跑（与并行输出逐字节一致）。
- `--keep-furniture` / `ANYDOC_FURNITURE=off`：目录模式保留页眉页脚，
  只重复不删行；启用剥离时 INFO 日志给出剥离行数。
- serve `hello` 增加 `ocr_engine`（默认后端），路径请求响应增加 `engine`。

### Changed

- 引擎版本升至 `0.2.9`。
- vendored `third_party/ocr-rs`（2.4.1 + `parallel_engines` 补丁）：MNN 全局
  推理锁改为按引擎生效（`numThread=1` 的引擎自带互斥即可，多线程/检测引擎
  仍走全局锁），并修正并行路径 join panic 转为 `OcrError`、按 CPU 核数收敛
  引擎数。
- MNN 模型为 fp32 `.mnn`（`--no-fp16`）、ARMv8.0 基线（`MNN_ARM82=OFF`），
  分 glibc 2.23 / 2.28 两套引擎包。

### Fixed

- 目录模式丢行：顶部 furniture 带阈值从 0.88 收紧到 0.93，band 外豁免
  余量从 0.05 缩到 0.02。5 页样本 p1/p4/p5 的 token 行恢复（修复前
  0/1/1/0/0，修复后 1/1/1/1/1），且两项改动都只减少剥离，不会新增删行。

### Compatibility

- 0.2.8 的 serve v2 帧格式、`ocr_page`、路径请求与错误码不变。
- 未安装 MNN（无 bridge/libMNN/.mnn）的部署仍以 qppocr 工作，行为与 0.2.8 相同。

## 0.2.8 — 2026-12-14

serve 协议 v2：raw RGB 分帧与并发任务池。协议只加不改，旧路径请求语义不变。

### Added

- `hello` 能力握手：返回 `protocol`、`capabilities`（`raw_rgb`、`concurrent`、
  `ocr_page`、`markdown`；`features` 为兼容别名）、`max_inflight`、`threads`、
  `memory_bytes`、`max_frame_bytes` 与构建号。
- `ocr_page` 请求：请求行后紧跟 `width * height * 3` 字节行优先 RGB（无 padding），
  帧后**不要求**分隔符；响应按 `id` 关联、允许乱序，可直接返回 `text` 或写入
  `out` 文件。`want:"text"` 为逐行纯文本，`want:"md"` 为 `text_layout` 的
  Markdown 渲染，两者识别行相同。
- 并发任务池：默认 4 个在途页（`ANYDOC_SERVE_MAX_INFLIGHT` 可调 1–8），
  有界队列 + 字节预算（`ANYDOC_SERVE_MEMORY_MB`，默认 256 MiB）背压到 stdin。
- 单页错误隔离：错误帧、超长帧（丢弃后继续）、短帧（报错后停止）、
  引擎/模型错误与 panic 都只影响当前请求。
- `docs/SERVE_PROTOCOL_V2.md`：协议 v2 的请求/响应/帧格式/错误码/并发语义。

### Changed

- serve 进程在启动时固定一份 OCR 线程预算（`ANYDOC_THREADS`，默认逻辑核数，
  上限 16），并发页共享该预算，不做“在途数 × 每请求线程数”的相乘。
- `--version` 的 crate 版本升至 `0.2.8`，输出格式不变。

### Fixed

- 帧分隔符探测不再阻塞：旧实现用 `fill_buf()` 等待可选 `\n`，客户端若只发
  `W*H*3` 字节且后面没有下一页，本页会永久无响应。现改为先看缓冲、再用
  `poll(2)` 零超时探测，无分隔符立即处理本页；客户端补 `\n`/`\r\n` 仍兼容。

### Compatibility

- v1 路径请求（`input`/`output`/`tier`/`threads`/`text_only`/`attachments`）
  字段与响应含义不变，并在单独通道上顺序执行，旧客户端响应顺序不变。
- 旧引擎不识别 `hello` 时，客户端应回退到路径模式；新引擎不要求客户端先握手。
