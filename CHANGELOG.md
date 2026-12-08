# Changelog

本项目遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/) 风格。

## [Unreleased]

### Added

- **支持 PDF / DOCX / DOC 文档**：`sidemem add`（含目录递归、MCP `sidemem_add`）现在接受 `.pdf`、`.docx`、`.doc`，先抽取成纯文本，再走与 Markdown 完全相同的「切块 → Embedding → 检索」流程。抽取为纯 Rust 实现，不依赖 LibreOffice / antiword / poppler 等外部程序。
  - 选型：PDF 用 `pdf-extract`（中文 PDF 普遍是 CID 字体 + CMap 映射，需要 `adobe-cmap-parser`）；DOCX 自写 `zip` + `roxmltree`（实测比通用 Word 库快一个量级、少 13 个依赖，保留标题层级与表格行）；`.doc` 用 `rwml` 并关闭其默认特性（只多 6 个依赖、约 0.3 MB）。
  - 按格式拆成 Cargo feature（`pdf` / `docx` / `doc`，默认全开）；`cargo build --release --no-default-features` 可得到只支持纯文本的最小二进制。
  - 抽取文本统一后处理：清理控制字符（含 NUL，实测真实 PDF 输出里出现过，会污染 SQLite TEXT 与 FTS5）、压缩空行、还原全角字母数字与表意空格。中文全角标点刻意保持原样，不做整串 NFKC。
  - 新增 `src/radicals.rs`：CJK 部首 → 统一表意文字的映射表（Unicode 官方 `EquivalentUnifiedIdeograph.txt` 18.0.0，U+2E80–U+2FDF 共 328 条，约 2 KB）。康熙部首（`⾕`）NFKC 能还原，但 **CJK 部首补充（`⻛`）没有兼容分解**，只能查表；实测一份真实中文 PDF 有 18 处 `⻛` / `⺠`，还原前「风控」在 FTS5 命中 0，还原后命中 3 个 chunk。
  - 文档元数据新增 `format` 字段；抽取文档的 `source_type` 为 `extracted_document`，检索结果的来源标注会附带 `(extracted text)`（Web 控制台显示「抽取文本」标签），提示行号指向抽取文本而非源文件。
  - 不支持 OCR：扫描件与空白文档会被识别为「无可抽取文本」并跳过；加密 PDF、`.xlsx` / `.pptx` / `.rtf` / `.odt` 仍不支持。
- 批量索引的错误隔离：目录模式下单个文件解析失败或没有可用文本时，记入 `failed` / `skipped` 并继续索引其余文件，原因逐条写到 stderr，汇总行追加 `K skipped.` / `F failed.`（退出码仍为 0）。单文件模式仍然直接报错。
- 单个二进制文档超过 64 MiB 时跳过（抽取峰值内存实测约为文件大小的 40 倍）。
- `sidemem web` 子命令：在同一可执行文件内启动本地 Web 控制台。提供文档列表、混合检索与 RAG 问答，默认只监听 `127.0.0.1:7788`。
- Web 问答改为 SSE 流式返回，前端逐段渲染形成打字机效果；`sources` 事件先于回答推送。
- 新增 `build.rs`：构建后自动把 `statics/` 拷贝到 `target/<profile>/statics/`，构建产物目录即可直接分发；内容未变时跳过拷贝。
- 静态资源改为运行时目录 `statics/`（优先级：`SIDEMEM_STATICS` > 可执行文件同级 > 仓库根目录），支持直接改样式/加页面，刷新即生效，并可承载后续的敏感词汇表等自定义资源。
- 流式回答自动剥离 `<think>...</think>` 思维链标记，避免推理过程泄漏到用户可见答案。
- Web 检索结果默认截断为约 220 字并支持「展开全文」；CLI 保持完整原文以服务 agent 消费。
- Web 控制台增加请求日志：每个请求记录方法、路径、状态、耗时与是否流式（INFO 级别，写 stderr）；此前 `TraceLayer` 的默认级别是 DEBUG，在默认过滤器下看不到任何请求痕迹。
- AI 回答里的 `file://` 引用链接改为应用内预览：浏览器禁止 http 页面跳转 `file://`，此前点击毫无反应；现在点击调用新增的 `GET /api/file` 在弹层里渲染 Markdown，并提供「复制路径」与「用默认程序打开」（`POST /api/open`）。两个接口都只放行索引里出现过的绝对路径，并拒绝目录与超过 5 MiB 的文件。
- 索引过程增加进度反馈：扫描与索引两阶段显示「已完成/总数 + 当前文件」，写入 stderr 且 stdout 保持干净（供 agent 解析）；stderr 非终端时自动降级为每 20 项一行纯文本。
- 混合检索：`sqlite-vec` 向量召回 + SQLite FTS5 全文召回，按 RRF（Reciprocal Rank Fusion）融合排序。
- `sidemem search --json`：以 JSON 数组输出检索结果（路径、行号、原文、`distance`、`score`），便于脚本评测与外部集成。
- 中文全文检索：引入纯 Rust 分词器 `jieba-rs`，主词典压缩内嵌进二进制（不依赖外部文件），写入与查询两侧统一分词，修复中文关键词在 FTS 一路命中 0 的问题。
- chunk 级元数据：`start_line`、`end_line`、`chunk_index`、`token_count`、`char_count`、Markdown 标题。
- 文档级 JSON 元数据：文件名、扩展名、文件大小、来源类型。
- `ask` 支持 SSE 流式输出，逐 token 实时打印。
- Embedding 与 LLM 可独立配置 API Key、Base URL 与模型（`EMBEDDING_*` / `LLM_*`），旧 `OPENAI_*` 配置作为回退仍可用。
- Embedding 请求遇网络错误、429、5xx 时指数退避自动重试（最多 3 次）。
- 递归索引遵循 `.gitignore` 与 Git 排除规则，避免收录无关目录。
- 新增使用文档 [docs/USAGE.md](docs/USAGE.md) 与配置文档 [docs/CONFIGURATION.md](docs/CONFIGURATION.md)。

### Fixed

- Web 预览 PDF / Word 文档时返回 500 `stream did not contain valid UTF-8`：`/api/file` 此前把所有文件按 UTF-8 读入，而这类文件是二进制。现在抽取型文档改为重新抽取为文本再返回；确实无法预览时返回 400 并说明原因（如扫描件无文本层），不再报内部错误。
- Web 控制台的「展开全文」按钮此前 100% 失败：前端请求 `full=1`，而后端把该参数声明为 `Option<bool>`，axum 只接受 `true`/`false`，请求在反序列化阶段就被 400 拒绝。现在后端接受 `1/0`、`true/false`、`yes/no`、`on/off`（`?full=` 视为 `true`），非法值返回带字段名的 400。
- Web 端错误归类不再靠匹配错误文案。此前用 `text.contains("API")` 判断「是否为上游故障」，导致本地缺少 `EMBEDDING_API_KEY` / `LLM_API_KEY` 被误报成 502 且正文被替换为 "internal server error"。现在 `openai` 模块用 `UpstreamError` / `MissingConfig` 两个错误类型标记来源：远端故障 → 502 并回显远端原因，缺少配置 → 503 `not_configured` 并提示需要补哪个 Key，其余本地故障 → 500 且不泄露细节。
- Web 端检索不再在持有数据库锁时发起 Embedding 网络请求：此前一次慢检索会把 `/api/docs` 等其他请求一起堵在锁上，最长可达 HTTP 超时时间。现在锁只覆盖 `validate_embedding_model` 与 `search_hybrid`，编码查询在锁外完成。
- `src/preview.rs` 的模块注释称截断「供 CLI 与 Web 两端复用」，与实现不符（CLI 输出完整原文），已更正。
- MCP `tools/list` 中 `sidemem_prune` 被重复注册两次，导致工具列表出现重名项；已去重。
- Web 流式输出中 `<think>` 被拆分到多个 token 时可能残留，且按字节切分多字节字符会导致 panic；改为按字符边界的增量状态机过滤。
- 旧库的 FTS 索引保存的是未分词原文，升级后中文仍然无法命中；新增 `fts_tokenizer` 版本标记，检测到未分词状态时自动从 `chunks` 重建索引，无需重新调用 Embedding API。
- 首次建库时索引 0 chunk 的空文件会报 `no such table: vec_items`。
- `config.toml` 中的空白值此前会被采用为有效配置，现与空环境变量一致视为未配置并继续回退。
- 旧数据库升级后 FTS 索引缺失，启动时从 `chunks` 表自动回填。

### Changed

- 混合检索由 RRF 名次融合改为**归一化分数加权融合**：向量距离映射为 `1/(1+d)`，BM25 以本批次最优值归一，默认权重 0.5/0.5；可用 `SIDEMEM_HYBRID_VEC_WEIGHT` / `SIDEMEM_HYBRID_FTS_WEIGHT` 在评测集上扫参，融合后的 `score` 落在 [0, 1]。
- 内容哈希改为基于**原始字节**（此前是「UTF-8 解码后的文本」）。对合法 UTF-8 的文本文件两者逐字节相同，**存量库不会因此全量重索引**；对 PDF / Word 来说，未变化的文件连抽取都不用做，直接跳过。
- `cl100k_base()` 改为 `OnceLock` 全局复用：此前每索引一个文件就重新构造一次 BPE 合并表，实测约 29 ms/次，1000 个文件白烧近 30 秒——比抽取 PDF 本身还贵。
- 不受支持的扩展名错误文案由 `only .md and .txt files are supported: <path>` 改为 `unsupported file type: <path>; supported: .md, .txt, .pdf, .docx, .doc`，扩展名清单与识别逻辑同源生成，不会再漂移。
- 目录内没有可索引文件时的提示由 `No .md or .txt files found.` 改为 `No supported files found.`（CLI 与 MCP 同步）。
- 检索管线收敛到 `src/search.rs`：CLI、MCP 与 Web 不再各自维护「校验模型 → 编码查询 → 混合检索」和结果渲染。Web 端因为要把编码请求放在数据库锁外，按共享模块暴露的 `validate_model` / `retrieve` 两步调用，检索语义与另外两个入口完全一致。
- 流式回答的回调改为返回 `bool`：调用方返回 `false` 即中止。Web 前端断开时，服务端据此立即停止读取上游流，避免继续为无人接收的回答消耗模型 token。
- `send_with_retry` 区分幂等与有副作用的请求：Embedding 在任意传输错误下重试，Chat 只在连接未建立时重试。此前两者都会在连接中断/读超时后重发，Chat 可能让上游重复生成并重复计费。429 与 5xx 的重试行为不变。

- 向量块大小改为按维度自适应：`chunk_size` 不再是默认的 1024，而是按「单块约 1 MB」反算（4096 维时为 64），4096 维新库文件占用从 16 MB 降至约 1 MB。仅对新建数据库生效，存量库需删库重建。
- Web 端 API 错误响应统一为 JSON：axum 提取器拒绝时产生的 `text/plain` 响应（如 `Failed to parse the request body as JSON`）会被包装成 JSON 错误，调用方始终能读到 `message`。
  - 修复该中间件的一个回归：它曾对**所有**非 JSON 响应读取 body，导致 `/api/ask` 的 SSE 流被当作错误处理，且读取流式 body 会阻塞到流结束，问答永远收不到回复。现只转换**错误状态**的响应，成功响应（含 SSE 流）一律原样透传。
- 前端请求改为先取文本再解析 JSON，失败时报告 HTTP 状态码、content-type 与响应片段，不再暴露无信息量的 JSON 语法错误。
- 搜索结果改为展示来源行号范围（如 `docs/design.md:L42-L58`）、向量距离与 RRF 融合分数。

### Pending / Todo

- [ ] **Prompt 硬编码**：`ask` 的 system prompt 与 user prompt 模板写死在 `src/openai.rs`，无法按项目或场景定制。
  - 计划：支持在 `config.toml` 中配置 `system_prompt` 与 `user_prompt_template`，未配置时回退到内置默认值。
  - 模板需要占位符（如 `{query}`、`{context}`），并在渲染时校验缺失占位符。
