# anydoc `--serve` 协议 v2

- 状态：随 anydoc 0.2.8 提供；字段随 0.2.9（`ocr_engine`）与 0.2.13（`timings`）、0.2.14（路径请求 `dpi`）、item 291（`no_merge_cross_page`）增补；0.2.17 起 `ocr_engine` 默认 `qppocr`（字段不变）
- 适用范围：`anydoc --serve` 的 stdin/stdout NDJSON 契约
- 兼容性：v1 的路径请求字段与响应含义不变；v2 只新增 `hello` 与 `ocr_page`

本文是引擎侧契约。客户端（见字等）只需按本文发请求、按 `id` 收响应；
OCR 模型、线程与并发调度都在引擎内部完成。

---

## 1. 总体形态

`--serve` 是一个常驻进程：

- stdin：一行一个 JSON 请求（UTF-8，`\n` 结尾）；
- stdout：一行一个 JSON 响应（UTF-8，`\n` 结尾，逐条 flush）；
- stderr：日志，不属于协议。

协议 v1 的请求是“文件路径 → Markdown 文件”：

```json
{"id":"j1","input":"/abs/page.png","output":"/abs/page.md","tier":"small","threads":4,"text_only":false}
{"id":"j1","ok":true,"code":0,"out":"/abs/page.md","message":null,"elapsed_ms":1234,"load_ms":3100}
```

v2 在同一个流里新增两种请求：

1. `hello`：能力握手；
2. `ocr_page`：请求行之后紧跟原始 RGB 帧，识别结果直接回传，不落盘。

响应一律按 `id` 关联，**允许乱序**。客户端不得依赖响应顺序（v1 路径请求
除外，见 §6）。

---

## 2. `hello` 能力握手

请求：

```json
{"id":"h1","op":"hello","protocol":2}
```

响应：

```json
{
  "id": "h1",
  "ok": true,
  "code": 0,
  "protocol": 2,
  "capabilities": ["raw_rgb", "concurrent", "ocr_page", "markdown", "timings"],
  "features": ["raw_rgb", "concurrent", "ocr_page", "markdown", "timings"],
  "pixfmt": ["rgb8", "rgb24"],
  "max_inflight": 4,
  "threads": 10,
  "memory_bytes": 268435456,
  "max_frame_bytes": 134217728,
  "engine": "anydoc",
  "ocr_engine": "qppocr",
  "build": "0.2.17",
  "elapsed_ms": 0
}
```

| 字段 | 含义 |
|---|---|
| `protocol` | 引擎支持的协议版本，当前 `2` |
| `capabilities` | 权威能力列表：`raw_rgb`=接受原始像素；`concurrent`=支持多请求在途；`ocr_page`；`markdown`=`want:"md"`；`timings`=支持 `timings_ms` |
| `features` | `capabilities` 的兼容别名（早期草稿用 `features`），内容始终相同；客户端读任一即可 |
| `pixfmt` | 接受的像素格式别名（`rgb8`、`rgb24`），均表示紧密排列 RGB |
| `max_inflight` | 本进程允许的在途 `ocr_page` 上限（也是 worker 数） |
| `threads` | OCR 引擎实际使用的线程预算（进程级固定，见 §5） |
| `memory_bytes` | 在途帧的总字节预算 |
| `max_frame_bytes` | 单帧字节上限（`min(128 MiB, memory_bytes)`） |
| `engine` | 进程标识，固定为 `anydoc` |
| `ocr_engine` | 默认 OCR 后端选择（`auto`/`mnn`/`qppocr`，来自 `--engine` 或 `ANYDOC_ENGINE`；默认 `qppocr`） |
| `build` | 构建号，来自 `ANYDOC_BUILD_ID`（`--version` 不再输出构建号） |
| `elapsed_ms` | 处理 `hello` 的墙钟时间（通常为 `0`） |

`hello` 不加载模型，开销接近零。客户端可以在首个 OCR 请求前发一次，
把 `max_inflight`、`threads`、`memory_bytes`、`max_frame_bytes` 作为自己的
限流依据；也可以直接发 `ocr_page`，引擎不要求握手先行。

`max_inflight` 和 `threads` 是**服务端上限**：客户端可以在 hello 请求里带
更小的值并自行遵守，但进程启动后不会再扩容 worker 或重建线程池（见 §5）。
`memory_bytes` 是帧字节预算，`max_frame_bytes` 是单帧上限，二者都由服务端
决定并如实回报。

> 旧引擎会把 `op:"hello"` 当作未知请求并返回 `code:2`，客户端据此回退到
> v1 路径模式即可。

---

## 3. `ocr_page` 请求与帧格式

请求行：

```json
{"id":"p1","op":"ocr_page","width":1654,"height":2339,"pixfmt":"rgb8","tier":"small","threads":4,"want":"md","min_confidence":0.0}
```

紧接着的帧：

- 恰好 `width * height * 3` 字节；
- 行优先（row-major），每像素 `R,G,B` 各 1 字节；
- 无行 padding（`stride` 必须等于 `width * 3`）；
- 帧后**不要求**分隔符。引擎读完 `W*H*3` 字节后用 `poll(2)` 零超时非阻塞探测
  一个可选的 `\n` 或 `\r\n`：有就消费，没有就立即处理本页，**绝不会为了探测
  分隔符等待下一页或更多输入**。客户端补 `\n`/`\r\n` 的写法同样兼容；即使
  探测错过了一个晚到的分隔符，下一轮也会把它当作空行跳过。

```
{"id":"p1","op":"ocr_page","width":2,"height":1,"pixfmt":"rgb8"}\n
<R0><G0><B0><R1><G1><B1>\n
{"id":"p2",...}\n
```

字段：

| 字段 | 必填 | 说明 |
|---|---|---|
| `id` | 建议 | 响应回显；缺省为 `null` |
| `op` | 是 | 固定 `"ocr_page"` |
| `width` / `height` | 是 | 必须 > 0；缺任一项则**不读取帧**并报协议错误 |
| `pixfmt` | 否 | `rgb8` / `rgb24`（大小写不敏感），默认 `rgb8` |
| `stride` | 否 | 若给出必须等于 `width*3`，否则报错（读完帧后） |
| `tier` | 否 | `tiny` / `small` / `medium`，默认 `tiny` |
| `threads` | 否 | 建议值；引擎可能下调，实际值见响应 `threads` |
| `want` | 否 | `text`（默认，逐行纯文本）或 `md`（`text_layout` 渲染） |
| `output` | 否 | 文件路径；给出时响应带 `out`，不返回 `text` |
| `min_confidence` | 否 | `0.0..=1.0`，默认 `0.0` |
| `no_merge_cross_page` | 否 | `true` 时每个分页/分栏边界都保留为段落边界；默认 `false`（跨页段落合并开启） |
| `timings` | 否 | `true` 时响应带 `timings_ms` 阶段耗时；默认 `false` |

成功响应：

```json
{"id":"p1","ok":true,"code":0,"text":"第一行\n第二行\n","elapsed_ms":1270,"engine":"qppocr 0.5.0/small","threads":10}
```

请求 `"timings":true` 时额外带（仅 qppocr 能拆分内部阶段；MNN 的
`preprocess`/`det`/`rec` 为 `null`，`post` 为 `0`，只报整次调用 `ocr`）：

```json
{"id":"p1","ok":true,"code":0,"text":"...","elapsed_ms":1270,"engine":"qppocr 0.5.0/small","threads":10,
 "timings_ms":{"preprocess":18.234,"det":41.702,"rec":1120.44,"post":2.913,"ocr":1183.812,"total":1186.725}}
```

写文件时：

```json
{"id":"p1","ok":true,"code":0,"out":"/abs/page.md","elapsed_ms":1204,"engine":"qppocr 0.5.0/small","threads":10}
```

| 字段 | 含义 |
|---|---|
| `ok` / `code` | 成功为 `true`/`0`；否则见 §4 |
| `text` | `want:"text"` 为逐行纯文本；`want:"md"` 为 Markdown |
| `out` | 给出 `output` 时的落盘路径 |
| `message` | 失败原因（仅失败时出现） |
| `elapsed_ms` | 本请求处理墙钟时间 |
| `load_ms` | 仅当本请求触发了引擎加载时出现（与 v1 同义） |
| `engine` | 引擎/模型标识；协议/帧错误或引擎未能建立时为 `"none"`（`ocr_page` 的约定）；推理失败时为实际服务过该请求的后端标识；路径请求见 §5.3 |
| `threads` | 进程实际线程预算，不是请求里的建议值 |
| `timings_ms` | 仅在请求 `timings:true` 且成功时出现；`preprocess`/`det`/`rec`/`post` 为阶段毫秒，`ocr` 为整次引擎调用，`total=ocr+post` |

`want` 的两种取值识别结果相同，差别只在渲染：

- `want:"text"`（默认）：按识别顺序把每行文本用 `\n` 连接，末尾保留换行；
  不做段落/分栏/标题/列表推断，适合客户端自己合并或只取文字。
- `want:"md"`：把同一批 `OcrLine` 交给 `ocr::text_layout` 渲染成 Markdown
  （段落合并、栏/标题/列表标记等），与同图 PNG 走 `image::to_markdown` 的
  结果逐行一致；`tests/serve.rs::raw_frame_matches_the_png_path` 对同一张图
  比较两条路径。

`output` 给出时，两种 `want` 都写入该文件，响应返回 `out` 而不是 `text`。

---

## 4. 错误码与恢复语义

| `code` | 含义 | 流是否继续 |
|---|---|---|
| `0` | 成功 | 是 |
| `1` | 转换/推理/落盘错误，包括 panic、短帧 | 短帧：报错后停止；其他：继续 |
| `2` | 协议/参数错误：坏 JSON、未知 `op`、字段非法、超长帧 | 继续（超长帧在丢弃后继续） |
| `3` | 模型缺失/需要 OCR（与 v1 一致） | 继续 |

具体行为：

- **非法 JSON / 未知 `op`**：立即回 `code:2`，继续读下一行。
- **`width`/`height` 缺失或为 0**：回 `code:2`。此时**不消费帧**，客户端必须
  保证只有尺寸合法时才发送帧。
- **字段非法**（`pixfmt`、`stride`、`tier`、`want`、`min_confidence`）：
  帧仍会被完整读走/丢弃，然后回 `code:2`，下一条请求正常解析。
- **超长帧**：声明字节数超过 `max_frame_bytes` 但不超过 1 GiB 时，引擎丢弃
  恰好这么多字节并回 `code:2`，继续服务；超过 1 GiB 无法在有限时间内重新
  同步，回 `code:2` 后停止。
- **短帧（stdin 提前 EOF）**：回 `code:1`，排空已入队任务后退出。
- **引擎错误 / panic**：只影响当前请求，回 `code:1`/`3`，进程继续。
- **stdout 写失败**：视为客户端断开，停止读入并退出。

---

## 5. 并发与资源语义

### 5.1 在途请求

- `ocr_page` 走任务池，worker 数 = `max_inflight`，默认 4，可用
  `ANYDOC_SERVE_MAX_INFLIGHT` 调到 1–8。
- 客户端可以同时在途最多 `max_inflight` 个帧；响应按完成顺序返回，可能乱序。
- 读取线程在以下任一条件满足时阻塞（背压到客户端 stdin）：
  - 在途任务已达 `max_inflight`；
  - 在途帧字节数将超过 `memory_bytes`。
- 内存预算默认 256 MiB，可用 `ANYDOC_SERVE_MEMORY_MB` 调整（16–4096）。
  单帧上限取 `min(128 MiB, memory_bytes)`。预算只统计帧字节，不含引擎模型与
  推理工作内存；整机峰值见 §7。

### 5.2 线程调度

qppocr 的 fork-join 线程池是**进程级**的，首次构造引擎时确定，不能按请求
重建。因此 serve 的做法是：

1. 进程启动时解析一份线程预算：`ANYDOC_THREADS`（0/缺省 = 逻辑核数），
   上限 16；
2. 所有 tier/请求共享这一个预算；
3. **不**把“在途数 × 每请求线程数”相乘；
4. 请求里的 `threads` 只作建议，响应里的 `threads` 是实际值。

这样多页在途主要重叠推理流水线中的串行段（检测/识别切换、后处理、版面与
I/O），而不是把同一台机器的核数重复分配。

> v1 路径请求仍按自己的 `threads` 字段构造引擎；如果进程先跑了带不同
> `threads` 的路径请求，qppocr 池会以**首次构造**的值为准。混用两种请求
> 的客户端应先发 `hello`，再发 `ocr_page`，避免线程预算被路径请求抢先固定。

### 5.3 路径请求（v1）

- 带 `input`/`output` 且无 `op` 的请求仍然可用，字段与响应结构不变（v1 语义）；
- 它们跑在**单独的一条串行通道**上，因此旧客户端仍按请求顺序收到响应；
- `max_inflight` **只作用于 `ocr_page`**：路径通道固定 1 条，调大
  `max_inflight` 不会提升路径请求的并发，也不会改变其响应顺序；
- 路径请求与 `ocr_page` 可以混用，但响应之间可能交错，必须按 `id` 关联；
- 路径请求不会占用 `ocr_page` 的在途配额，也不受 `memory_bytes` 约束；
- 可选 `"dpi"`（正数）设置扫描 PDF 页面的渲染 DPI，省略或非法值按默认
  （150）处理；非法值返回 `code=2`。

路径请求的响应字段（v1 语义）：

- `out` / `message` / `elapsed_ms` 与 v1 相同；
- `load_ms` 仅当本请求**构建**了引擎时出现（复用已有引擎的请求不带）；
- `engine` 仅当本请求构建或复用了 OCR 引擎时出现，值为实际服务该请求的引擎
  标识；引擎不可用或构建失败时两个字段都不出现（路径请求不使用 `ocr_page`
  的 `"none"` 约定）；
- `text_only:true` 的请求既不构建也不复用引擎，因此响应**不带** `load_ms`
  和 `engine`。

`text_only:true`（仅路径请求）的语义：

- 跳过 OCR，完全不加载模型；图片输入因此没有文字层，返回 `code:3`；
- PDF/OFD 只抽取文字层，扫描页不会补 OCR；
- Office/CSV/文本等输入本来就不走 OCR，行为不变；
- 该字段对 `ocr_page` 无效——页请求按定义总是做 OCR。

### 5.4 关闭

stdin EOF 后：停止读取 → 关闭队列 → 已入队任务执行完 → flush stdout →
正常退出（`0`）。

---

## 6. 兼容性

- v1 请求/响应字段一个不改；旧客户端不需要感知 v2。
- 旧引擎不认 `hello` 或 `ocr_page` 时返回 `code:2`，客户端回退路径模式。
- `--version` 输出 `anydoc <crate版本>` 单行；构建号见 `hello.build`。0.2.14 只增补路径请求 `dpi`，0.2.15/0.2.16 无字段变化；0.2.17 仅改默认引擎为 `qppocr`，无字段变化。

---

## 7. 测量

环境：Apple M4，10 逻辑核，16 GiB，macOS 27.2.1；anydoc 0.2.8 release
（协议 v2 首发时的基线，后续版本未重测；`lto="thin"`）；qppocr 0.5.0 自带
small/tiny 模型；6 张真实页面截图
（594×1252、936×1272×2、936×1360×2、338×640），每档先预热一页再计时。

| tier | 在途 | 6 页总耗时 | 相对串行 | 峰值 RSS | 预热后 RSS |
|---|---|---|---|---|---|
| tiny | 1 | 0.392 s | — | 153 MiB | 89 MiB |
| tiny | 2 | 0.365 s | −6.9% | 189 MiB | 87 MiB |
| tiny | 4 | 0.389 s | −0.8% | 279 MiB | 89 MiB |
| small | 1 | 2.015 s | — | 190 MiB | 133 MiB |
| small | 2 | 1.783 s | −11.5% | 243 MiB | 135 MiB |
| small | 4 | 1.773 s | −12.0% | 375 MiB | 133 MiB |

同一批页面在 1/2/4 在途下的逐页文本完全一致（按 `id` 归位后比较）。
单次测量有约 ±5–10% 的波动，重复运行的趋势是：2 在途稳定低于串行，
4 在途与 2 在途基本持平。

结论与默认值：

- 在这台 10 核机器上，2 在途是时间/内存的折中点；4 在途没有稳定收益，
  但 small 档峰值内存比 2 在途多约 130 MiB。
- 默认仍取 `max_inflight=4`，因为客户端真正的收益来自“采集与 OCR 重叠”：
  在途页让引擎在下一页截图完成前就开始工作。若客户端更在意内存，可按
  `hello.max_inflight` 自行只保持 2 页在途，或把环境变量调成 2。
- 加速有限（约 7–12%）的根因是 qppocr 的进程级 fork-join 池会串行化并行区；
  serve 的并发价值主要在流水线重叠与错误隔离，而不是把单页推理再并行化。

复现命令（仓库根目录）：

```sh
ANYDOC_MODELS=../librapture/models \
  mac-env cargo test --test serve -- --nocapture
```

测量脚本不入库；页面样本取自 `../sightread/tests/fixtures/`。
