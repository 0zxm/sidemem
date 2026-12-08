# sidemem 使用文档

本文是 `sidemem` 的完整命令参考与使用说明。配置项的详细说明另见 [配置文档](CONFIGURATION.md)。

## 目录

- [安装与构建](#安装与构建)
- [命令总览](#命令总览)
- [全局选项](#全局选项)
- [add 索引文档](#add-索引文档)
- [remove 删除文档](#remove-删除文档)
- [prune 清理失效索引](#prune-清理失效索引)
- [list 查看已索引文档](#list-查看已索引文档)
- [search 检索](#search-检索)
- [ask RAG 问答](#ask-rag-问答)
- [web Web 控制台](#web-web-控制台)
- [mcp MCP Server](#mcp-mcp-server)
- [help 帮助](#help-帮助)
- [典型工作流](#典型工作流)
- [退出码与错误信息](#退出码与错误信息)
- [数据库与文件位置](#数据库与文件位置)
- [常见问题](#常见问题)

## 安装与构建

需要 Rust 2024 edition 工具链。

```sh
cargo build --release
```

产物位于 `target/release/sidemem`。为方便描述，下文统一用 `sidemem` 表示该可执行文件。

将二进制放到任意目录后，`config.toml` 与 `sidemem.db` 默认都会放在该二进制同级目录（便携式设计）。

### 可选特性：按需裁剪文档抽取能力

PDF / Word 抽取按格式拆成 Cargo feature，默认全开：

| 特性 | 作用 | 依赖增量 |
| --- | --- | --- |
| `pdf` | 支持 `.pdf` | 约 60 个 crate、+1.3 MB |
| `docx` | 支持 `.docx` | 约 20 个 crate、+0.7 MB |
| `doc` | 支持 `.doc`（Word 97-2003） | 约 6 个 crate、+0.3 MB |

只想要纯文本知识库时，可以关掉全部抽取能力，得到与历史版本相当的最小二进制：

```sh
cargo build --release --no-default-features
```

关闭后 `add` 遇到对应格式会明确报「support is not compiled in」，不会静默跳过。

## 命令总览

| 命令 | 作用 | 是否需要 Embedding API | 是否需要 LLM API |
| --- | --- | --- | --- |
| `add <PATH>` | 索引或更新单个文件、递归索引目录 | 是（仅当文件含可切分内容） | 否 |
| `remove <PATH>` | 按原始路径移除已索引文档 | 否 | 否 |
| `prune [PATH]` | 清理磁盘上已不存在的文档索引 | 否 | 否 |
| `list` | 列出已索引文档与 chunk 数量 | 否 | 否 |
| `search <QUERY>` | 混合检索（向量 + 全文关键词） | 是 | 否 |
| `ask <QUERY>` | 检索后用 LLM 生成带引用的回答 | 是 | 是 |
| `web` | 启动本地 Web 控制台 | 是（检索/问答时） | 是（问答时） |
| `mcp` | 以 MCP Server 模式通过 stdio 服务 Agent | 是（检索/问答时） | 是（问答时） |
| `help [COMMAND]` | 打印帮助信息 | 否 | 否 |

顶层帮助与版本：

```sh
sidemem --help
sidemem --version
sidemem help add
```

## 全局选项

以下选项对所有子命令可用。

| 选项 | 环境变量 | 说明 |
| --- | --- | --- |
| `--db <PATH>` | `SIDEMEM_DB` | 指定数据库文件路径 |
| `--config <PATH>` | `SIDEMEM_CONFIG` | 指定配置文件路径（默认二进制同级的 `config.toml`） |
| `-h, --help` | — | 打印帮助 |
| `-V, --version` | — | 打印版本 |

`--db` / `--config` 可放在子命令之前或之后，两种写法等价：

```sh
sidemem --db ./notes.db list
sidemem list --db ./notes.db
```

数据库路径优先级：`--db` > `SIDEMEM_DB` 环境变量 > `config.toml` 的 `db_path` > 二进制同级目录的 `sidemem.db`。

配置文件路径优先级：`--config` > `SIDEMEM_CONFIG` 环境变量 > 二进制同级目录的 `config.toml`。
显式指定的配置文件必须存在，不存在时直接报 `config file not found: <path>`，不会静默退回默认值。
用 `--config` 指定其它目录时，`config.toml` 中的相对 `db_path` 以**该配置文件所在目录**为基准。

## add 索引文档

```sh
sidemem add <PATH>
```

### 参数

| 参数 | 是否必填 | 说明 |
| --- | --- | --- |
| `<PATH>` | 是 | 单个文件路径，或需要递归扫描的目录路径 |

### 进度反馈

索引大目录时，命令会持续输出进度：

```text
扫描 40 个文件 · /repo/docs/cmp-6x-billing.md
索引 20/52 · /repo/docs/cmp-6x-i18n.md
索引 40/52 · /repo/docs/data-report.md
```

进度信息一律写 **stderr**，`stdout` 只保留最终结果，便于 agent 解析：

- stderr 是终端时，进度在单行原地刷新（回车 + 清行）。
- stderr 被重定向到文件或管道时，降级为每 20 项打印一行纯文本。

### 行为说明

- 支持的文件类型：`.md`、`.txt`、`.pdf`、`.docx`、`.doc`，扩展名大小写不敏感（`notes.MD`、`REPORT.PDF` 也可）。
- 传入目录时会递归扫描；使用 `ignore` 规则，自动遵循 `.gitignore` 与 Git 排除配置，避免索引 `target/`、`node_modules/` 等无关文件。
- 扫描结果按路径排序，处理顺序稳定。
- 每个文件先计算**原始字节**的 SHA-256。若数据库中的哈希一致，直接跳过，不重复调用 Embedding API，**也不会重新抽取**。
- 内容变化的文件会重新切分并重建该文档的全部 chunk 与向量，旧数据在同一事务内清理。
- 目录下没有可索引文件时输出 `No supported files found.` 并正常退出。
- 结束时输出汇总，例如 `3 indexed, 2 unchanged.`；出现跳过或失败时追加 `K skipped.` / `F failed.`。

#### PDF 与 Word 支持

`.pdf` / `.docx` / `.doc` 会先被抽取成纯文本，再走与 Markdown 完全相同的「切块 → Embedding → 检索」流程，因此检索、问答、Web 控制台对格式没有感知。

- **`.docx`**：读取 `word/document.xml`，保留标题层级（还原成 `#` 标题）、段落换行与表格行（单元格以 ` | ` 分隔）；跳过 `mc:Fallback` 重复内容、域代码与修订删除内容。
- **`.doc`**：Word 97-2003 二进制格式，只取扁平文本，不还原标题结构。
- **`.pdf`**：按字体与 CMap 映射还原文本；抽取结果会清理控制字符（含 NUL）并做字符归一化，中文全角标点原样保留。归一化包含两类：
  - **CJK 部首 → 统一表意文字**：PDF 里常出现部首字符（康熙部首 `⾕`、CJK 部首补充 `⻛`）。前者 NFKC 能还原，后者没有兼容分解、NFKC 原样返回，必须查表。实测一份真实中文 PDF 有 18 处 `⻛` / `⺠`，不还原时「风控」「民」在 FTS5 一路命中为 0。映射表来自 Unicode 官方 `EquivalentUnifiedIdeograph.txt`（18.0.0，328 条，约 2 KB）。
  - **全角字母数字与表意空格 → 半角**，以及康熙部首的 NFKC 兜底。
- **不支持**：OCR（扫描件没有文本层，只会被跳过并提示）、加密 PDF、`.xlsx` / `.pptx` / `.rtf` / `.odt`。

#### 抽取失败与跳过的处理

批量索引时，单个文件的问题不会打断其余文件：

| 情况 | 目录模式（`add <目录>`） | 单文件模式（`add <文件>`） |
| --- | --- | --- |
| 解析失败（文件损坏、加密、格式不符） | 记为 `failed`，继续索引其余文件 | 直接报错，退出码 1 |
| 没有可用文本（扫描件、空白页） | 记为 `skipped`，继续索引其余文件 | 直接报错，退出码 1 |
| 文件超过 64 MiB 抽取上限 | 记为 `skipped` | 直接报错，退出码 1 |

跳过与失败的原因逐条写到 **stderr**（`Skipped <path>: <原因>` / `Failed <path>: <原因>`），汇总行里带计数；`stdout` 仍只保留结果，便于 agent 解析。目录模式即使有文件失败，退出码仍为 `0`——失败已在 stderr 与汇总中可见。

#### 检索结果里的「抽取文本」标记

PDF / Word 的行号指向**抽取出的文本**，不是源文件里的真实行。因此命中这类文档时，来源标注会多一个 `(extracted text)` 后缀（Web 控制台显示为「抽取文本」标签）：

```text
1. /repo/docs/report.pdf:L2-L4 (extracted text) (distance 0.2137, score 0.03125)
```

不要拿这个行号去 `read` 源文件——你会读到二进制内容。

### 示例

```sh
sidemem add ./docs                 # 递归索引整个 docs 目录
sidemem add ./README.md            # 索引或更新单个文件
sidemem add .                      # 索引当前目录（受 .gitignore 约束）
sidemem add ./docs --db ./kb.db    # 写入指定数据库
sidemem add ./docs --prune         # 索引完成后顺带清理该目录下的失效索引
```

### 输出示例

```text
Indexed /repo/docs/design.md (12 chunks)
Indexed /repo/docs/usage.md (7 chunks)
3 indexed, 2 unchanged.
```

注意：空文件或只有空白字符的文件会以 `0 chunks` 成功入库，不产生向量。这类文档不会出现在检索结果中，但仍会出现在 `list` 中。

## remove 删除文档

```sh
sidemem remove <PATH>
```

### 参数

| 参数 | 是否必填 | 说明 |
| --- | --- | --- |
| `<PATH>` | 是 | 索引时使用的原始路径 |

### 行为说明

- 删除该文档及其全部 chunk、向量、全文索引记录，级联清理在同一事务内完成。
- 路径不存在或未被索引时输出 `Not indexed: <path>`，退出码仍为 `0`。
- 删除成功输出 `Removed <path>`。

### 示例

```sh
sidemem remove ./README.md
sidemem remove /repo/docs/design.md --db ./kb.db
```

### 输出示例

```text
Removed /repo/docs/usage.md
```

## prune 清理失效索引

```sh
sidemem prune [PATH]
```

### 参数

| 参数 | 是否必填 | 说明 |
| --- | --- | --- |
| `[PATH]` | 否 | 限定清理的目录前缀；省略时清理整个数据库 |

### 行为说明

- 遍历数据库中记录的所有文档路径，逐个检查源文件是否仍存在于磁盘。
- 源文件已不存在（被删除、重命名或移动）的文档，连同其 chunk、FTS5 记录与向量在事务内级联清除。
- 传入 `PATH` 时只处理该目录前缀下的文档，其它目录的失效记录保持不变。
- 幂等：没有需要清理的记录时输出 `0 pruned.`，退出码为 `0`。
- 不调用任何 API，纯本地操作。

### 为什么需要它

`sidemem add <DIR>` 只负责新增与更新，**不会感知磁盘上被删除的文件**。当 Agent 持续维护知识库目录（合并笔记、重命名章节、归档旧文档）时，被删文件会变成“幽灵索引”，仍会出现在 `search` 与 `ask` 的结果里。定期执行 `prune` 或使用 `add --prune` 可以保持索引与磁盘一致。

### 示例

```sh
sidemem prune                      # 全库清理
sidemem prune ~/.sidemem/vault     # 只清理个人知识库目录
sidemem add ~/.sidemem/vault --prune   # 增量索引 + 顺带清理，一步到位
```

### 输出示例

```text
Pruned /Users/me/.sidemem/vault/inbox/obsolete.md
Pruned /Users/me/.sidemem/vault/knowledge/old-draft.md
2 pruned.
```

## list 查看已索引文档

```sh
sidemem list
```

### 行为说明

- 无参数。
- 每行输出 `路径 <TAB> chunk 数量`，按路径排序。
- 数据库为空时输出 `No documents indexed.`。

### 示例

```sh
sidemem list
sidemem list --db ./kb.db
```

### 输出示例

```text
/repo/docs/design.md	12 chunks
/repo/docs/usage.md	7 chunks
```

## search 检索

```sh
sidemem search <QUERY> [-k <LIMIT>]
```

### 参数与选项

| 名称 | 是否必填 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `<QUERY>` | 是 | — | 自然语言查询 |
| `-k, --limit <LIMIT>` | 否 | `5` | 返回条数，允许范围 `1..=100` |
| `--json` | 否 | — | 以 JSON 输出结果，便于脚本评测与外部集成 |

### 检索机制

`search` 使用混合检索：

1. **向量召回**：用 Embedding 模型编码查询，在 `sqlite-vec` 中做相似度检索。
2. **全文召回**：用 SQLite FTS5 对 chunk 文本做关键词匹配。
3. **加权融合**：把向量相似度与 FTS5 的 BM25 分数分别归一化后加权合并（默认 0.5/0.5，可用 `SIDEMEM_HYBRID_VEC_WEIGHT` / `SIDEMEM_HYBRID_FTS_WEIGHT` 调整），兼顾语义相似与精确关键词命中。

因此像函数名 `split_text_with_options`、错误码、专有名词这类查询，比纯向量检索命中率更高。

### 中文检索

全文一路使用 **jieba 分词**：写入索引时把中文切成以空格分隔的词，查询时用同一分词器切词后按 `OR` 组合。所以「索引文档」「配置优先级」这类中文短语能够命中，而不会被当成一个整词。

分词带来一个可预期的限制：**只有被切成词的中文片段才能命中**。

| 索引文本 | 分词结果 | 能否命中「维」 |
| --- | --- | --- |
| 向量维度说明 | `向量 / 维度 / 说明` | 否（无独立「维」） |
| 命令索引文档 | `命令 / 索引 / 文档` | — 能命中「索引」「文档」 |

换言之，查一个被并入长词的**单字**可能不命中，查**完整词**则正常。这是分词器的正常行为；向量一路仍会作为兜底参与召回。

主词典压缩内嵌在二进制中，无需外部文件；暂不支持自定义用户词典。

### 输出说明

**CLI 输出完整原文，不做截断。** CLI 主要面向 agent，
截断会不可逆地丢失信息，省略标记也可能被误读为正文的一部分。
Web 端则默认展示截断预览（见 [web Web 控制台](#web-web-控制台)）。

每条结果包含序号、来源、向量距离、融合分数与正文：

```text
1. /repo/docs/design.md:L42-L58 (distance 0.2137, score 0.03125)
<chunk 正文>
```

- 来源中的 `:L42-L58` 表示该 chunk 在源文件中的行范围；单行时为 `:L42`。
- `distance` 为向量空间距离，越小越接近。
- `score` 为融合分数（0~1），越大排名越靠前。

无命中时输出 `No matching documents found.`。

### 示例

```sh
sidemem search "重试机制是怎么实现的"
sidemem search "create_vector_table" -k 3
sidemem search "sqlite vec" --limit 10 --db ./kb.db
```

### 参数校验

`-k` 超出 `1..=100` 会直接报错退出：

```text
Error: result limit must be between 1 and 100
```

## ask RAG 问答

```sh
sidemem ask <QUERY> [-k <LIMIT>]
```

### 参数与选项

| 名称 | 是否必填 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `<QUERY>` | 是 | — | 自然语言问题 |
| `-k, --limit <LIMIT>` | 否 | `5` | 送入 LLM 的上下文条数，允许范围 `1..=100` |

### 行为说明

1. 用与 `search` 相同的混合检索召回 top-k chunk。
2. 将带来源行号的上下文拼入提示词。
3. 调用配置的 LLM（`/chat/completions`），以 SSE 流式输出回答，逐 token 打印到终端。
4. 系统提示要求模型只依据本地文档作答、无法回答时明确说明，并用 `[number]` 标注来源。

无召回结果时不会调用 LLM，直接输出 `No matching documents found.`。

### 示例

```sh
sidemem ask "重试机制是怎么实现的"
sidemem ask "向量表是怎么创建的" -k 3
sidemem ask "如何切换嵌入模型" --db ./kb.db
```

### 输出示例

```text
向量表在首次写入向量时创建，维度由首次调用的嵌入模型决定[1]。

1. /repo/src/db.rs:L282
...
```

## web Web 控制台

```sh
sidemem web [--host <HOST>] [--port <PORT>]
```

### 选项

| 选项 | 默认值 | 说明 |
| --- | --- | --- |
| `--host <HOST>` | `127.0.0.1` | 监听地址，默认只绑回环 |
| `--port <PORT>` | `7788` | 监听端口 |
| `--db <PATH>` | 见全局选项 | 复用同一个数据库 |

### 行为说明

- 在**同一个可执行文件**内启动本地 Web 服务，与 CLI 共享同一套核心逻辑与数据库连接。
- 静态资源放在**运行时目录** `statics/`，不做编译期内嵌，因此可以直接改样式、加页面，**刷新即生效**，无需重新编译。
- 页面提供三块能力：文档列表、混合检索、基于检索结果的问答。
- 问答使用 SSE 流式返回，前端逐段渲染，形成打字机效果；推理模型的 `<think>` 内容会被自动剥离。
- 默认只监听 `127.0.0.1`。界面**没有任何认证**，不要直接暴露到公网。

### 示例

```sh
sidemem web
sidemem web --port 8080
sidemem web --host 0.0.0.0 --port 8080   # 谨慎：会暴露到局域网
sidemem web --db ./project.db --port 9000
```

启动后打开 <http://127.0.0.1:7788>。

### 静态资源

页面与后续要加的样式、脚本、敏感词汇表等，统一放在 `statics/` 目录，运行时按以下优先级查找：

| 优先级 | 位置 | 说明 |
| --- | --- | --- |
| 1 | `SIDEMEM_STATICS` 环境变量 | 显式指定目录，优先级最高 |
| 2 | 可执行文件同级 `statics/` | 分发场景，与二进制一起拷走 |
| 3 | 仓库根目录 `statics/` | 仅当该目录**实际存在**时使用，方便 `cargo run` |

`cargo build` 会自动把 `statics/` 拷贝到 `target/<profile>/statics/`（由 `build.rs` 完成），
所以构建产物目录本身就是可分发单元：

```text
target/release/
├── sidemem
└── statics/
    └── index.html
```

把这两者一起拷走即可运行。内容未变时不会重复拷贝，因此不会无谓刷新文件时间戳。

```text
sidemem            <- 可执行文件
sidemem.db
config.toml
statics/
└── index.html     <- 可自由修改
```

检索结果默认每条约 220 字，超出部分截断并由页面提供「展开全文」。
这与 CLI 不同：CLI 面向 agent，始终输出完整原文。

未找到 `index.html` 时会返回一个说明页，直接告诉你应该把文件放到哪里，不会白屏。

页面内引用其它资源时用 `/statics/<文件名>`，例如：

```html
<link rel="stylesheet" href="/statics/app.css" />
```

该路径已做目录穿越防护，`..` 与绝对路径会被拒绝。

### 请求日志

服务会把每个请求记为一行 INFO 日志：

```text
INFO sidemem::web::routes: request method=GET path=/api/docs status=200 OK elapsed_ms=7 streaming=false
INFO sidemem::web::routes: request method=POST path=/api/ask status=200 OK elapsed_ms=0 streaming=true
```

| 字段 | 含义 |
| --- | --- |
| `method` / `path` | 请求方法与路径（**不记录 query string**，避免把用户查询内容写进日志） |
| `status` | 响应状态码 |
| `elapsed_ms` | 处理耗时；`streaming=true` 时表示**响应头返回耗时**，不是整个回答的生成时间 |
| `streaming` | 是否为 SSE 流式响应 |

日志级别可用环境变量调整：

```sh
RUST_LOG=sidemem=debug,tower_http=debug sidemem web   # 更详细（含 TraceLayer 的 span）
```

### HTTP 接口

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/` | 管理页面 |
| `GET` | `/api/health` | 健康检查 |
| `GET` | `/api/docs` | 已索引文档列表 |
| `GET` | `/api/search?q=<查询>&limit=<1..=100>` | 混合检索；默认返回截断预览，`full=1` 返回完整片段 |
| `GET` | `/api/file?path=<绝对路径>` | 读取一篇已索引文档的完整内容，供页面内预览；超过 5 MiB 拒绝 |
| `POST` | `/api/open` | 用系统默认程序打开一篇已索引文档，请求体 `{"path":"..."}` |
| `POST` | `/api/ask` | 流式问答（SSE），请求体 `{"q":"...","limit":5}` |

AI 回答里的 `file://` 链接由页面拦截，不交给浏览器直接跳转——浏览器禁止 http 页面访问 `file://`，此前点击没有任何反应。点击后调用 `/api/file` 在弹层里渲染原文，「用默认程序打开」再调用 `/api/open`。两个接口都只放行索引里出现过的绝对路径，不接受目录、未索引文件或相对路径，预览也拒绝超过 5 MiB 的文件。

`/api/ask` 返回 `text/event-stream`，事件序列为：

| 事件 | 数据 | 说明 |
| --- | --- | --- |
| `sources` | JSON 数组 | 检索到的来源，先于回答推送 |
| `token` | 文本片段 | 回答增量，前端可即时拼接渲染 |
| `done` | 空 | 回答结束 |
| `error` | 错误信息 | 中途失败，前端应提示用户 |

错误响应统一为：

```json
{ "error": "bad_request", "message": "limit must be between 1 and 100, got 0" }
```

| 状态码 | `error` | 含义 |
| --- | --- | --- |
| 400 | `bad_request` | 参数非法 |
| 502 | `upstream_error` | Embedding 或 LLM 调用失败 |
| 500 | `internal_error` | 服务端内部错误（不泄露细节） |

## mcp MCP Server

```sh
sidemem mcp
```

以 **Model Context Protocol（MCP）Server** 模式运行，通过 `stdio` 与 AI 客户端（Cursor、Claude Desktop、Claude Code、Windsurf 等）通信。

### 行为说明

- 从 `stdin` 逐行读取 JSON-RPC 2.0 请求，向 `stdout` 写回响应；不使用网络端口。
- 数据库在启动时打开一次并常驻，工具调用直接穿透到 SQLite（含 `sqlite-vec` 与 FTS5），没有进程反复冷启动的开销。
- 数据库路径同样遵循全局选项优先级（`--db` > `SIDEMEM_DB` > `config.toml` > 二进制同级）。

### 客户端配置示例

```json
{
  "mcpServers": {
    "sidemem": {
      "command": "/path/to/sidemem",
      "args": ["mcp", "--db", "/Users/me/.sidemem/life.db"]
    }
  }
}
```

### 暴露的工具

| 工具 | 等价 CLI | 说明 |
| --- | --- | --- |
| `sidemem_search` | `search` | 混合检索，返回完整 chunk 与 `:Lxx-Lyy` 行号 |
| `sidemem_ask` | `ask` | 检索 + LLM 生成带引用的回答 |
| `sidemem_add` | `add` | 索引文件或目录，按 SHA-256 跳过未变更文件 |
| `sidemem_remove` | `remove` | 按路径移除文档及其全部索引 |
| `sidemem_prune` | `prune` | 清理磁盘上已不存在的文档索引（可选 `path` 限定范围） |
| `sidemem_list` | `list` | 列出已索引文档与 chunk 数量 |

### 手工验证

```sh
printf '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}\n' | sidemem mcp
```

## help 帮助

```sh
sidemem help
sidemem help add
sidemem help search
```

也可用 `-h` / `--help`：

```sh
sidemem --help
sidemem search --help
```

## 典型工作流

### 1. 初次建立知识库

```sh
export EMBEDDING_API_KEY="sk-embedding-..."
sidemem add ./docs
sidemem list
```

### 2. 日常增量更新

```sh
sidemem add ./docs      # 未变化文件自动跳过
sidemem list
```

### 3. 检索与问答

```sh
sidemem search "配置优先级" -k 5
sidemem ask "配置优先级是什么" -k 5
```

`ask` 需要额外配置 LLM 凭证：

```sh
export LLM_API_KEY="sk-llm-..."
sidemem ask "配置优先级是什么"
```

### 4. 清理过期文档

```sh
sidemem remove ./docs/deprecated.md
```

### 5. 使用多个独立知识库

通过 `--db` 或 `SIDEMEM_DB` 隔离不同库：

```sh
sidemem add ./project-a --db ./a.db
sidemem add ./project-b --db ./b.db
sidemem ask "项目 A 的架构" --db ./a.db
```

注意：同一个数据库会绑定首次使用的嵌入模型与维度，切换模型需使用新的数据库文件。

## 退出码与错误信息

| 退出码 | 含义 |
| --- | --- |
| `0` | 成功，包括 `remove` 未命中、目录无可索引文件等幂等情况 |
| `1` | 出错，错误信息以 `Error:` 开头输出到 stderr |

常见错误：

| 错误信息 | 原因与处理 |
| --- | --- |
| `EMBEDDING_API_KEY is required for indexing and search` | 未配置 Embedding Key，设置 `EMBEDDING_API_KEY` 或 `config.toml` |
| `LLM_API_KEY is required for ask operations` | 未配置 LLM Key，设置 `LLM_API_KEY` 或 `config.toml` |
| `only .md and .txt files are supported: <path>` | （旧版本文案）`add` 传入了不支持的文件类型 |
| `unsupported file type: <path>; supported: .md, .txt, .pdf, .docx, .doc` | `add` 传入了不支持的文件类型 |
| `path is neither a file nor a directory: <path>` | 传入路径既不是普通文件也不是目录 |
| `could not access <path>` | 路径不存在或不可读 |
| `could not extract text from <path> (<format>)` | 二进制文档解析失败：文件损坏、加密，或扩展名与实际格式不符（例如把 `.docx` 存成 `.doc`） |
| `no extractable text (likely a scanned or blank document; OCR is not supported)` | 扫描件或空白文档，没有文本层；sidemem 不做 OCR |
| `file is larger than the 64 MiB extraction limit` | 单个二进制文档超过抽取体积上限（抽取峰值内存约为文件大小的 40 倍） |
| `<format> support is not compiled in` | 构建时关掉了对应 feature（`--no-default-features`） |
| `result limit must be between 1 and 100` | `-k` 越界 |
| `database uses <model>, not <model>; use a fresh database to change models` | 使用了与库内不同的嵌入模型 |
| `database uses <n>-dimension vectors, but received <m>` | 嵌入向量维度与库不一致 |
| `query embedding has <n> dimensions, but this database uses <m>` | 查询向量维度与库不一致 |
| `embedding API returned <n>-dimension vectors, but <m> were requested` | 设置了 `embedding_dimensions`，但服务端不支持或忽略了 `dimensions` 参数 |
| `invalid embedding dimensions` / `embedding dimensions must be greater than zero` | `EMBEDDING_DIMENSIONS` 或 `embedding_dimensions` 不是正整数 |
| `config file not found: <path>` | `--config` / `SIDEMEM_CONFIG` 指定的配置文件不存在 |
| `API request returned an error status <status>: <body>` | 上游返回 4xx/5xx（正文附在错误里）；429 与 5xx 已自动重试 3 次 |
| `could not read UTF-8 text file <path>` | 文件不是合法 UTF-8 文本 |

## 数据库与文件位置

| 文件 | 默认位置 | 说明 |
| --- | --- | --- |
| 可执行文件 | `target/release/sidemem` | `cargo build --release` 产物 |
| `config.toml` | 可执行文件同级目录 | 可选，参考 [`config.example.toml`](../config.example.toml) |
| `sidemem.db` | 可执行文件同级目录 | 可用 `--db` / `SIDEMEM_DB` 覆盖 |

数据库为单个 SQLite 文件，内含：文档表、chunk 表及其 JSON 元数据、FTS5 全文索引、`sqlite-vec` 向量虚表、模型与维度元信息。直接复制该文件即可迁移或备份。

### 向量存储的块大小

`sqlite-vec` 按「块」预分配向量空间，块大小在**建表时固化**。本项目不再使用默认的每块 1024 条，而是按维度反算，使单块约 1 MB：

| 维度 | chunk_size | 单块大小 |
| --- | --- | --- |
| 768 | 336 | 约 0.98 MB |
| 1536 | 168 | 约 0.98 MB |
| 3072 | 80 | 约 0.94 MB |
| 4096 | 64 | 约 1.00 MB |

这样小库不会因为预分配而虚占空间：4096 维下索引一篇文档，库文件约 1 MB，而默认块大小会直接占满 16 MB。

块大小与数据量无关，只决定扩容的粒度：装满一个块后才会分配下一个。

由于该参数写死在表结构里，**修改块大小只对新建数据库生效**。希望已有库瘦身，需删除数据库文件后重新 `add`（无需改动任何配置）。

## 常见问题

**Q：`add` 时文件被跳过了？**
A：该文件内容哈希与库中一致，属于正常的增量优化。修改内容后再次执行即可重建。

**Q：`search` 结果里的 `distance` 全是 1.0？**
A：该条仅被全文检索召回、未进入向量召回候选，因此没有真实向量距离。

**Q：库文件比预期大？**
A：旧版本使用默认块大小（4096 维时单块 16 MB）。升级后新建的库单块约 1 MB；已有库需删库重建才会变小，见「向量存储的块大小」。

**Q：想更换嵌入模型？**
A：同一数据库绑定首次使用的模型与维度，更换模型请用新的 `--db` 文件重新索引。

**Q：没有配置 LLM Key，`search` 能用吗？**
A：可以。`search` 只依赖 Embedding；只有 `ask` 需要 LLM Key。

**Q：如何避免把文档发送到托管服务？**
A：把 `embedding_base_url` / `llm_base_url` 指向本地兼容服务（如 vLLM、Ollama 的 OpenAI 兼容端点）。
