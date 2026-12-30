# Changelog

本仓库自上游 v0.2.5 fork 后自行递增版本；格式参照 Keep a Changelog。

## 0.2.18 — 2026-12-30

本版在 0.2.17 基础上合入跨页布局与表格网格两组修复（item 323、257），并修正
页首标题否决对软标点续接的误断（item 331 / audit H1）。默认行为在不满足修复判据时
与 0.2.17 一致。

### Fixed

- 页首标题否决不再误断软标点结尾的跨页续接（item 331 / audit H1）：323a 的页首标题否决此前无条件 Break，对习惯在 `，` `、` `；` `：` 或破折号处断页的公文/编号文本，会把下一页短开场行从段落里切出去（0.2.18 反而拆开了 0.2.17 能保持的段落）。现在 `CrossBreakSignals::decide` 仅当上一行不以软续接标点结尾时才否决，同一谓词抑制紧随其后的 `HeadingEvidence::plain_title`（同页不再二次拆分），且 OCR/PDF `head_is_plain_title` 采用镜像规则使纯文本缝合与布局层一致。323e 行为不变（其行尾为 `关键环节` 而非标点）。
- 跨页纯标题不再被上一页正文吞并（item 323a/e）：跨页合并判据改为带权
  `MergeEvidence` 打分并新增页/栏首 `HeadingEvidence`，纯标题在
  `title_veto_at` 处被否决；PDF 二次缝合的 `stitch_page_breaks` 也放行纯标题，
  交给布局层用真实证据判定，使 323a 的修复在 PDF 通路同样可见。目录页
  （323 §9）不受影响。
- `body_lefts` 众数 tie-break 变为确定性（item 323f）：同 x0 平票时选最接近
  页/栏中位行首的桶、再取较小 x，结果仅由输入决定，消除同二进制多次运行输出
  不一致（103 p25）。
- 行首圈号结构角色化（item 323b/c）：同一页 `starts_list_item` 拆为
  `marker_kind`（格式）与 `marker_role`（Item/Inline/None）；圈号 ①–⑳ 在页/栏首
  默认 Item，紧跟 `；，、：` 的软换行则为 Inline，`joinable` 只在
  `MarkerRole::Item` 时断行，段中被折行的 ② 不再另起段，真正的页首列表仍拆分。
- 表格跨列连写行按单格裁剪重建（item 257）：网格重建优先采用分裂格自身的裁剪，
  仅当裁剪比整行少 ≤2 字（真实丢的只是被吞掉的行名前缀）时才替换，过短裁剪视为
  错位并保留整行；新增 `SPLIT_MAX_DROPPED` 与 `split_share_ok` 保护（串行/并行
  同用），修复表格重复「内容」列与行名串列，同时避免截断合同页首段片段。

### Changed

- 引擎版本升至 `0.2.18`；python/wasm/node 包版本同步为 `0.2.18`，
  `check-versions.sh` 五处一致。`--version` 保持单行 `anydoc 0.2.18`。
- 源码基线：`shadyrispy/anydoc-xpage-323abc` @ `29ffab5`（含 323a–f 五个提交与
  257 表格网格修复）。

## 0.2.17 — 2026-12-28

本版在 0.2.16 基础上合入两项需求：跨页段落合并、识别后去页码。两者
默认开启，均可在 CLI / `--serve` 请求 / 环境变量关闭。

### Added

- 跨页/跨栏段落合并（item 291）：主判据为下一页首行是否相对版心左缘缩进；
  不缩进则合并，缩进则另起段，版面无法判定时保守不合并。第二批判据加入
  上一页末行是否到达页底 band、下一页首块是否位于左上象限、末行排满/断词、
  冒号后接正文延续、脚注/上标/小字号保护，以及 PDF 二次缝合的页内几何与
  英文断词拼接。页末 `；` 按延续处理，强句末标点仍断段；列表项、图注/表注、
  表格行、页码/页眉页脚、纯数字字段与重复水印继续作为独立负例。默认开启；
  `--no-merge-cross-page` / `ANYDOC_MERGE_CROSS_PAGE=off` 可关闭。
- 识别后页码剔除（item 292）：整行仅页码（阿拉伯/小写中文/罗马，允许
  `- — / 括号` 等装饰、`x / y`、`Page N`、`第N页`、`第N页 共M页`）且位于
  页眉/页脚带时删除；裸数字整行照删，小写中文数字支持 `一`–`九十九`、
  `百`、`零`。默认开启；`--no-strip-page-numbers` 或
  `ANYDOC_STRIP_PAGE_NUMBERS=0` 关闭。

### Changed

- 允许的输出变化类别：① 跨页合并（段间换行、句号补全、英文断词拼接）；
  ② 页码删除（整行页码，以及夹在段落中的页码行被删后的换行重排）；
  ③ 页眉家具（页眉/页脚带内容移出正文）。170 文件复核中无这三类
  以外的差异，4 个坏件/加密件在前后两侧均失败。
- 页眉/页脚带中的 URL/日期样行不再仅凭位置删除：需同一行带
  `第N页`/`共M页` 页码标记，或数字掩码后的同一行跨页重复（序列证据）；
  纯数字页码行为不变。
- 引擎版本升至 `0.2.17`；python/wasm/node 包版本同步为 `0.2.17`，
  `check-versions.sh` 五处一致。`--version` 保持单行 `anydoc 0.2.17`。

### Known limitations

- 页眉/页脚带中的裸年份或金额（如 `2024`、`十二`）会被当作页码删除；正文区内的
  数字由位置判据保护。
- 大写/财务中文数字（`壹拾贰`）、`〇`/`廿` 等形式与花式页码写法暂不处理；
  与表格行合并的页码也不处理。
- 整篇无首行缩进的文档缺少缩进信号，跨页合并可能把相邻段并成一段。
- 孤立页脚/合并行等既有限制见 `docs/page-numbers.md`。

## 0.2.16 — 2026-12-25

本版在 0.2.15 基础上修复低分辨率截图 OCR 内容丢失。二值化豁免改为 OR
判据：保留原 `midtone/ink > 0.70`，新增 `midtone/ink > 0.60` 且
`(midtone+dark)/N > 0.12` 的稠密抗锯齿文本判据；水印页仍在二值化路径。
其余功能与 0.2.15 相同。

### Changed

- 引擎版本升至 `0.2.16`；python/wasm/node 包版本同步为 `0.2.16`，
  `check-versions.sh` 五处一致。
- `--version` 改为单行 `anydoc 0.2.16`（不再附带构建号）；构建号仍由
  `--serve` 的 `hello.build` 暴露。

### Fixed

- 低分辨率截图二值化豁免改为 OR 判据。退化截图（626×1006，share
  0.6876、ink 0.2956）此前落在 `share > 0.70` 之下被二值化，OCR 内容
  丢失；现在按稠密 ink 豁免，输出与 `ANYDOC_NO_PREPROCESS=1` 逐字节一致。
  `page-text`（share 0.9257、ink 0.1143）保留原豁免；水印页（share
  0.63–0.66、ink 2.3–3.95%）仍二值化。回归集
  `lowres-screenshot-2026-12-25`（PPM+sha256）覆盖正反例。

## 0.2.15 — 2026-12-24

本版在 0.2.14 基础上合并表格 cell 批处理与零差异 OCR 内核。表格 cell
并行、条件式第二 inset 与 cell-only 引擎都以开关提供、默认关闭；默认路径
只切换 qppocr 0.5.0 的零差异内核组合（R1/R2/R3、D1/D2/D3、
DET_DW2/DET_DW0、R4），170 文件语料上 qppocr 与 MNN 均 170/170 与
0.2.14 逐字节一致。

### Added

- 表格 cell 并行识别：同页 cell 裁剪按确定的行优先顺序组成批次，在受限
  `std::thread::scope` 池内识别后按原选择逻辑回放；worker 线程把 qppocr
  切到串行执行，避免并发争用。`ANYDOC_TABLE_CELL_PARALLEL=N` 开启
  （默认关），`ANYDOC_TABLE_CELL_PARALLEL_VERIFY=1` 可串行复跑比对；
  135 合同与全语料输出逐字节不变（item 226）。
- 条件式第二 inset：`ANYDOC_TABLE_CELL_INSET_CONF` 命中时跳过第二次
  inset；所有候选阈值都会改变 135 合同输出，故保持默认关闭。
- cell-only qppocr 引擎：`ANYDOC_QPPOCR_CELL_SIDE` 选边实验开关，默认关闭；
  表重建耗时随 `--timing` 拆到 `table_ms`/`recover_ms`/`table_ocr_ms`/
  `recover_ocr_ms`。
- `--timing` 输出 MNN preprocess/det/rec 分阶段耗时。

### Changed

- 零差异 OCR 内核默认开启：R1（融合 rec 输出头）、R2（rec 缓冲复用）、
  R3（rec 分片随核数伸缩）、D1/D2（det 1×1 对折与 Resize+Add 融合）、
  D3（det 同形 work 复用与 uninit 输入）、DET_DW2（depthwise NEON 16 列）、
  DET_DW0（depthwise 零拷贝）、R4（rec 输出头向量化 argmax）；
  `ANYDOC_ZD_*=0` 或 `ANYDOC_ZD_OLD_RECHEAD=1` 可逐项回滚。D4 与
  `REC_HEADBATCH` 保持默认关。
- vendored qppocr 升至 0.5.0；MNN 预处理去掉多余拷贝并并行化 crop，推理
  改为零拷贝 I/O 与动态 shape 缓存；每引擎线程数按核数与 proot 环境缩放。
- 引擎版本升至 `0.2.15`；python/wasm/node 包版本同步为 `0.2.15`，
  `check-versions.sh` 五处一致。

### Fixed

- 低核数/proot 环境下 MNN 不再按固定线程数过订阅，按核数与 quota 缩放。
- cls `pack_crop` 保持零初始化输入契约，复用缓冲不会把旧像素带进分类器。

## 0.2.14 — 2026-12-23

本版为图片型 PDF 增加“条件式主图直取”：无文字层、单张满页图、有效分辨率
≥200 dpi、放置轴对齐且未旋转的页面直接使用内嵌图像流，其余页面仍走渲染。
输出与渲染路径共用同一套 OCR 后处理，strict 语料逐字符不变。

### Added

- PDF 页面分类（渲染前）：文字层、内嵌图像数量、Form XObject、页面
  `/Rotate`、放置矩阵（旋转/剪切/翻转）、覆盖率（≥90%）、有效 DPI
  （<200 回退）与颜色空间/位深/掩码检查；任一不满足即回退渲染。
- 编码感知取图：`DCTDecode`/`JPXDecode` 直接拷贝原始码流交给解码器，
  不解码后重编码；`FlateDecode` 解码为原始采样后直接构造 RGB，不生成 PNG。
  `--timing` 逐页输出路径（direct jpeg/flate/raw 或 render）与拷贝/解码耗时。
  开关 `ANYDOC_PDF_DIRECT=off` 可整体回退到渲染路径，便于对照或应急。
- 跨页流水线按直取图像的实际像素计算窗口内存，避免 300 dpi 主图被低估。
- `--serve` 路径请求接受可选 `"dpi"` 字段（正数），此前 `ServeRequest.dpi`
  恒为 `None`，per-request DPI 不生效。

### Changed

- 引擎版本升至 `0.2.14`；python/wasm/node 包版本同步为 `0.2.14`，
  `check-versions.sh` 五处一致。

### Fixed

- 低分辨率干净图不再被水印二值化预处理毁掉：长边 <1600 且中间调占墨迹
  七成以上的页面跳过 `ink < 140` 二值化，直接使用原图。594×1252 的
  `page-text.png` 标定图此前在 0.2.14 下输出乱码（353 字节），现恢复为
  可读文本（799 字节，0.2.13 为 804 字节）；300 dpi 语料的表格/水印页
  仍照常清理，strict 输出逐字节不变。
- MNN 多引擎行并行与串行路径输出一致：并行识别按所属串行批的宽度
  补齐，不再每行各自补零；`--mnn-engines 1` 与默认引擎数输出逐字节相同。
- MNN 检测框与 qppocr 对齐：二值化 mask 增加 2×2 膨胀后再追踪轮廓，
  300 dpi 行高不再比 qppocr 矮约 10 px，`OCR`、`OFD` 等短行不再被截断。
- 短行识别裁剪归一化并按宽度分桶：表格窄格、单字单元格和短标题不再
  因批内 padding 过宽而读错（`—`→`二`、`含税`→`合税`、`全`→`至`）。
- 彩色截图页跳过二值化：蓝色横幅上的白色标题不再被阈值挖空
  （`APPOOO店` 类乱码），彩色实心黑字扫描件仍照常清理。
- 页眉页脚边带增加内容保护：发票抬头、表题、 copier 戳记等宽行/多字行
  不再被 7%/6% 边带无条件剥离；`--keep-furniture` 现已贯通 PDF 与 OFD。
- 数字 `0` 不再被当作句号：日期、量词和度量上下文中的 `0` 保持原样
  （`2023年7月12日`、`0公顷`）。
- 表格页不再被整页旋转误判：整页旋转投票按文字长度加权，旋转后若整页
  落入边带则回退；`rotated_table` 类页面恢复完整输出。
- 文本层单字不再被当作竖排水印删除：`第`/`一` 等近方形单字 TextObject
  保留，`第一条`/`第三条` 等中文序数完整。

### Performance

- 干净页面跳过 leptonica 二值化与表格网格检测：预处理只在检测到水印型
  孤立浅中间调时执行，网格检测只在页面呈表格几何时执行；
  `recover_uncovered_rows` 先做采样覆盖率预判，覆盖充分时直接跳过。
- 识别计划每页只裁剪一次：长行只计算几何尺寸，短行复用归一化裁剪，
  串行与行并行共用同一份裁剪结果；非 `--timing` 路径下 PDF 渲染与
  OCR 重叠执行。

## 0.2.13 — 2026-12-19

本版合并四条候选：跨页 OCR det/rec 流水线与阶段耗时、识别区负载均衡、
PDF 文字层与服务端修复（含上游 #158/#166/#234），并统一格式化。
CLI 与 `--serve` 现有字段和 `--version` 输出格式不变，退出码含义不变。

### Added

- 扫描 PDF 的跨页流水：页面 N 的识别与页面 N+1 的渲染/检测重叠，det/rec 最多
  `ANYDOC_CROSS_PAGE_WINDOW`（默认 3，范围 2–4）页在途；页面像素缓冲随窗口有界。
  ≥5 页扫描文档默认启用；短文档保持逐页路径。
- 开关 `ANYDOC_CROSS_PAGE=auto|off|on`（默认 `auto`），以及
  `ANYDOC_CROSS_PAGE_MIN_PAGES`（默认 5）与 `ANYDOC_CROSS_PAGE_BUDGET_MB`
  （默认 192）阈值/预算；`ANYDOC_CROSS_PAGE_PIPELINE` 作为别名。
- MNN bridge 新增 `anydoc_mnn_recognize_pages_stream`（按需回调取页、窗口有界），
  ocr-rs 新增 `recognize_pages_streaming`；旧 bridge 缺少符号时自动退回逐页路径。
- 文档 `docs/cross-page-pipeline.md`：配置、回退条件、推荐 `--threads 1 --mnn-engines 3`。
- OCR 阶段耗时：CLI `--timing`（或 `ANYDOC_TIMING`）逐页向 stderr 输出
  `preprocess/det/rec/post/ocr/total`；`--serve` 的 `ocr_page` 接受 `"timings": true`
  并在响应中加可选 `timings_ms` 对象（qppocr 给出阶段拆分，MNN 只报整页耗时）。
- 多引擎识别按估算宽度做 LPT 负载均衡：行按 48px 画布宽度从长到短分配，
  输出顺序与逐行结果保持不变。

### Changed

- 页数不足、引擎不支持、估算缓冲超预算或流式调用异常时回退原串行路径；
  回退丢弃整批部分结果重跑，不混合两次运行。页序、表格、竖排、旋转页与
  逐页 baseline 逐字节一致。
- 全仓库按稳定工具链（1.98.1）执行一次 `cargo fmt --all`；此前基线已有文件不过格式检查。
- 引擎版本升至 `0.2.13`；python/wasm/node 包版本同步为 `0.2.13`，`check-versions.sh` 五处一致。

### Fixed

- 裸 `&`：XML/XHTML 部件里的裸 `&`（如 `R&D`）按字面文本保留，不再因一个悬空
  符号丢掉其后所有元素；合法实体照常解析（上游 firecrawl/anydoc#158）。
- PDF 文字层降级（上游 firecrawl/anydoc#166/#234）：整篇文字层有输出时，仅把被判定
  需 OCR 的页降级为警告并保留可读页；整篇无输出（Scanned/ImageBased）时仍需逐页确认，
  确实需要 OCR 的页返回 `NeedsOcr`。OCR 前端的识别页集合不受该降级影响。
- `--serve` 的 `text_only: true` 请求对 PDF 直接走文字层，不再初始化 OCR 引擎、
  不打印流水线失败警告；响应与 `anydoc --text-only` 逐字节一致，路径响应也不再
  带缓存引擎名。
- 纯文字路径的解析器 panic 边界：畸形内联图片等触发的 pdf-inspector panic 统一由
  共享边界捕获，`--text-only` 退出码为 1（而非 101），serve 返回普通 code-1 错误且循环存活。
- `text_only: true` 的图片输入按“需要 OCR”处理：`--serve` 返回 `code:3`、CLI 退出码 3
  （消息 `page 1 of 1 needs OCR`），与协议文档 §5.3 及无文字层 PDF 的语义一致；此前
  误报 `code:1`/退出码 1。
- OCR 失败后只回退一次：缺模型时 stderr 只记录一条 `local OCR pipeline failed`，
  最终结果仍为文字层输出，不再重复尝试。

## 0.2.12 — 2026-12-17

OCR 后处理统一包：图片与 `--serve` 原始帧也走整页装配（段落/页眉页脚/水印），
并收掉表单几何与页码变体残差。CLI 与 `--serve` 协议不变，`--version` 格式不变。

### Fixed

- 图片输入统一后处理：单图（CLI/`--serve` 批量与单帧）不再直接走 `text_layout`，
  改为 `ocr::assemble::assemble_page`，与扫描 PDF 页共享段落合并、页眉页脚与页码剔除、
  水印清除；`text_layout` 仅作为装配器内部的表单渲染路径。
- 对角水印：规范化阶段剔除与水平夹角 15–75°、跨页重复、明显高于正文或浅淡短宽的行；
  整页大多倾斜时按扫描倾斜处理。
- 表单几何（F1）：双栏无框表单被水印横跨栏缝时，水印行仍参与栏/表/表单投影，
  但不进入渲染行，避免误判成双栏导致行带丢失；无水印时输出不变。
- 页码范围（F2）：识别 `一1一`/`-3一`/`—1—` 等虚线包裹页码，扫描页脚底带放宽到 10%；
  纯数字/罗马数字/`第N页` 仍用 6%，并保持 `第N页`/`共N页` 的紧凑判定。
- 标题块（F3）：宽度刚超过居中阈值、与第二行共享中轴的连续同字号行不再按右对齐
  短行拆开；图片 OCR 的所有行按页面中位宽度估算，同样适用。

### Changed

- 引擎版本升至 `0.2.12`；python/wasm/node 包版本同步为 `0.2.12`，`check-versions.sh` 五处一致。

## 0.2.11 — 2026-12-16

文字层段落修复包：共享 `run → 视觉行/段落` 合并规则、OFD 旋转/表格/表单规则，
以及整页默认 tiny 档位。CLI 与 `--serve` 协议不变，`--version` 格式不变。

### Fixed

- 文字层段落：OCR 与文字层统一走 `ocr::assemble::group_runs/merge_runs`，同一视觉行
  的 run 先合并再进入段落判定，修复文字层逐 run 成段（2024 数电专票、GJB9001C 类样本）。
- OFD 旋转文字：`ReadDirection=90` 且 TextCode 无 deltas 的 run 不再按对象 x 轴推进，
  修复多栏逐字交错；run 宽度按对象/边框缩放测量。
- OFD 表格/表单：名称-说明两列规格表按表格证据（左列短键 + 同基线长值、宽度比 ≥2.5）
  在区域内断段，散文页不受影响；发票标题与 9 pt 发票号码同基线但顶边超带宽时按字号
  分行，修复字段串行。
- 段落收尾：整页均大写/展示字号的短标签结束块，不再吞并下方说明行（介绍-数科）。
- 默认档位改为 `tiny`（0.2.10 默认 small；`--ocr-tier` 行为不变）。

### Changed

- 引擎版本升至 `0.2.11`；python/wasm/node 包版本同步为 `0.2.11`，`check-versions.sh` 五处一致。

## 0.2.10 — 2026-12-15

OCR 识别预处理与 MNN 检测框后处理对齐 qppocr：识别按检测四边形在原始分辨率
裁剪并按需转正竖条，检测端拆分多行表格列、合并被分割的同行片段。CLI 与
`--serve` 协议不变，`--engine` 默认为 `auto` 的行为不变。

### Added

- ocr-rs 移植 qppocr 的 crop/orient：每个检测四边形按 8×8 目标→源单应、
  `BORDER_REPLICATE` 双线性采样在原始分辨率裁剪，`h/w ≥ 1.5` 的竖条顺时针
  转正，再按 `ceil(w/h*48)` 宽与 qppocr 的 pad 阈值装入 48px 画布。此前高窄条
  被压成几像素宽，90° 表格列与旋转块无法识别。
- 检测后处理与 qppocr 对齐：`order_box_tl_tr_br_bl`（按 x 排序）替代和差启发，
  正确标注 45° 四边形；`sort_reading_order` 以左上角为键并把同行框左对齐，
  修正旋转列阅读顺序；极宽/极扁条带增加页级纵向 padding。
- MNN det 框拆分与合并：在每个轮廓于 unclip 前的 DB 概率图上按 qppocr
  `box_score_fast` 打分并真正应用 `box_threshold`；用 qppocr `merge_same_line`
  规则（间隙 ≤ 0.5 行高）合并被印章等切断的同行片段；对高、宽、轴对齐的多行框
  按列群联合墨迹投影的行谷（Otsu + 双峰守卫）拆分，吸收重复的表头/表尾碎片，
  按列从左到右输出以保持表格列序阅读。单行旋转块/窄竖排不受影响（拆分门限
  要求高 ≥ 2× 页面行高且宽 ≥ 1.5× 行高）。det 输入尺度保持 736。
- 新增诊断示例 `det_probe`、`det_map`、`crop_compare`（后者对本 crate 与
  qppocr-core 参考裁剪逐像素对比）。

### Changed

- 公平复测（15 页真值集，同一管线）：synth-3 行 CER 0.9660 → 0.0146，
  synth-4 0.2645 → 0.1032，hard 拼接均值 0.3457 → 0.1435；clean/rotated/
  torture 页逐字节不变，总耗时 2627.8 → 2616.5 ms 基本持平；crop_compare
  0 像素差异。
- 引擎版本升至 `0.2.10`。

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
