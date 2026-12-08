---
name: sidemem
description: 使用 sidemem CLI / MCP 驱动个人与项目的「旁支知识库 (Sidecar Knowledge Base)」与「人生知识库 (Life-Knowledge-Base)」。当需要检索私有知识、快速查找项目或领域答案、沉淀高频经验、记录或读取宿主（用户）专属画像与偏好、或者让 Agent 自主维护长期 Markdown 知识库目录并同步向量索引时，必须激活此技能。即使宿主没有显式提及 sidemem，只要涉及「记住这个设定/习惯」「查一下我之前的笔记/私人知识」「沉淀到知识库」「了解我的背景与偏好」「这个报错我以前遇到过吗」等场景，均应主动调用本技能。
---

# sidemem：旁支知识库与个人 Life-Knowledge-Base 技能规范

## 1. 核心设计理念

`sidemem` 的核心定位是 **Agent 与宿主的旁支外脑（Sidecar Memory）与个人终身知识库（Life-Knowledge-Base）**：

1. **Markdown 为唯一事实源（Source of Truth），SQLite 为检索引擎**
   - 所有长期知识、领域资料、排障经验、宿主画像都以纯文本 `.md` / `.txt` 形式保存在受控文件夹中，人类可读、可 Git 版本化、可随时编辑。
   - `sidemem.db`（单文件 SQLite + `sqlite-vec` 向量 + FTS5 全文索引）作为旁支加速层，通过 `sidemem add` 增量同步（基于 SHA-256 哈希自动跳过未变更文件）。
2. **双模检索：精准片段召回（`search`）+ 专用知识融合问答（`ask`）**
   - **`sidemem search`**：混合检索（向量语义 + FTS5 关键词 + RRF 融合），**CLI 始终输出完整未截断原文与精确行号（`:Lxx-Lyy`）**，专为 Agent 高速获取上下文而设计。
   - **`sidemem ask`**：将召回的专用知识搭配独立配置的 LLM 直接生成带 `[编号]` 来源引用的答案，适合快速定性问答。
3. **Agent 自治维护与宿主共生（Host Profiling & Self-Maintained Vault）**
   - Agent 不仅「只读」查库，还负责**主动维护一个长期演进的 Markdown 知识文件夹**。
   - 持续沉淀两类核心资产：**高频私有领域知识**与**对宿主（用户）的专属记录**，让 Agent 跨越单次会话边界，越来越懂宿主的思维习惯、技术栈、项目脉络与人生轨迹。

---

## 2. 目录拓扑与双轨部署模式

支持**全局人生知识库（Life-KB）**与**项目旁支知识库（Project Sidecar KB）**双轨运行。

### 2.1 推荐的个人知识库目录结构（Vault 规范）

默认建议将全局知识库维护在 `~/.sidemem/vault/`（或宿主指定的知识目录），数据库存放在 `~/.sidemem/life.db`；若针对特定工程做旁支库，可维护在项目内 `.sidemem/vault/` 与 `.sidemem/sidemem.db`。

```text
<vault_root>/
├── host/                       # 【宿主专属记录】帮助 Agent 深度理解并对齐宿主
│   ├── profile.md              # 宿主基础画像：角色、核心项目、技术栈、常用设备与环境
│   ├── preferences.md          # 沟通与协作偏好：代码风格、厌恶的反模式、表达习惯、决策原则
│   └── timeline.md             # 近期关注焦点、人生/职业关键里程碑、长期目标
├── knowledge/                  # 【高频私有知识】跨会话复用的硬核沉淀
│   ├── architecture/           # 架构设计、系统拓扑、核心模块拆解
│   ├── troubleshooting/        # 踩坑实录、疑难 Bug 根因与标准解法（避免二次踩坑）
│   └── snippets/               # 常用命令、私有 API 约定、内部环境配置速查
├── projects/                   # 【项目专属卡片】各项目的上下文快照与专有词典
│   └── <project-name>.md
└── inbox/                      # 【临时速记】对话中随手捕捉的灵感或待整理碎片
```

> 新建或扩充上述 Markdown 文档时，读取本技能同级参考文件 `references/vault-templates.md` 获取标准书写模板（已针对 400 Token 切分窗口与混合检索优化）。

### 2.2 可执行文件与数据库定位法则

调用命令前，按以下优先级确定 `sidemem` 二进制与 `--db` 路径：

1. **定位二进制**
   - 优先检查环境变量 `SIDEMEM_BIN` 或系统 `PATH` 中的 `sidemem`（`command -v sidemem`）。
   - 若在 `sidemem` 仓库内工作，可直接使用 `./target/release/sidemem`（若尚未编译则执行 `cargo build --release`）。
2. **定位数据库（`--db` 或 `SIDEMEM_DB`）**
   - 若宿主显式指定了 `--db` 或环境变量 `SIDEMEM_DB`，严格遵循。
   - 若查询宿主画像、个人偏好、跨项目经验：指定全局库（如 `--db ~/.sidemem/life.db`）。
   - 若查询当前代码仓的旁支文档：使用项目旁支库或二进制同级默认 `sidemem.db`。
   - **重要约束**：同一个 `.db` 文件绑定首次写入时的 Embedding 模型与向量维度，切勿混用不同 Embedding 模型写同一个库。

---

## 3. 调用形态：MCP 工具优先，CLI 兜底

Agent 有两条通路访问同一套核心逻辑，**优先使用更省事的那条**：

| 通路 | 何时使用 | 调用方式 |
| --- | --- | --- |
| **MCP 工具**（推荐） | 当前宿主已把 `sidemem mcp` 注册为 MCP Server（Cursor / Claude Desktop / Claude Code / Windsurf 等）时 | 直接调用 `sidemem_search` / `sidemem_ask` / `sidemem_add` / `sidemem_remove` / `sidemem_prune` / `sidemem_list` 工具，**不要绕道 shell 跑 CLI** |
| **CLI** | 宿主是终端环境、没有 MCP 接入，或需要 `--prune` 组合、批量脚本化操作时 | 在 shell 中执行 `sidemem <子命令>` |
| **Web 控制台** | 宿主想人工浏览文档、验证检索效果、交互式问答时 | `sidemem web` → <http://127.0.0.1:7788>（仅监听回环，无认证，**不要暴露公网**） |

MCP 工具与 CLI 子命令一一对应：

| MCP 工具 | 等价 CLI | 关键参数 |
| --- | --- | --- |
| `sidemem_search(query, limit?)` | `search <QUERY>` | `limit` 取值 1..=100，默认 5 |
| `sidemem_ask(query, limit?)` | `ask <QUERY>` | `limit` 取值 1..=100，默认 5 |
| `sidemem_add(path)` | `add <PATH>` | 无 `--prune` 开关，清理需另调 `sidemem_prune` |
| `sidemem_remove(path)` | `remove <PATH>` | — |
| `sidemem_prune(path?)` | `prune [PATH]` | `path` 可选，省略即全库清扫 |
| `sidemem_list()` | `list` | — |

MCP Server 配置示例（供宿主需要时提供）：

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

---

## 4. CLI 核心命令与 Agent 决策矩阵

### 4.1 何时用 `search` vs 何时用 `ask`

| 场景 | 推荐命令 | 原因 |
| --- | --- | --- |
| Agent 自身正在推理，需要把私有知识/宿主偏好拉入当前上下文 | `sidemem search "<QUERY>" -k 5` | 仅需 Embedding API，速度快；返回**完整无截断 chunk 原文 + 精确文件路径与行号**，方便 Agent 自行综合判断或进一步 `read` 原文件。 |
| 宿主希望直接用自然语言快速获得某项专有知识的总结回答 | `sidemem ask "<QUERY>" -k 5` | 走混合检索 + 独立 LLM 流式生成，直接产出带 `[1]` 引用标注的精炼答案。 |
| 查看当前知识库收录了哪些文件及切分规模 | `sidemem list` | 零 API 开销，毫秒级返回 `<path>\t<N> chunks`。 |
| 新增或修改了 Markdown 笔记后同步索引 | `sidemem add <FILE_OR_DIR>` | 自动计算文件 SHA-256，**未改动文件零 API 消耗直接跳过**，改动文件在同一事务内重建 chunk 与向量。 |
| 某篇笔记已废弃或迁移路径后清理旧索引 | `sidemem remove <OLD_PATH>` | 级联清除文档、chunk、FTS5 记录与向量，保持检索纯净度。 |
| 批量重命名/删除/归档了多篇笔记后统一清扫幽灵索引 | `sidemem prune [DIR]` | 不调用任何 API，遍历库内路径比对磁盘，一次性清理所有已不存在的文档索引；比逐个 `remove` 更省事且不会遗漏。 |

> 经验法则：**你在自己推理 → 用 `search`；你要给宿主一个答案 → 用 `ask`。**

### 4.2 标准 CLI 命令速查

```bash
# 1. 索引单个文件或递归索引整个知识库目录（自动遵循 .gitignore，支持 .md / .txt / .pdf / .docx / .doc）
sidemem add ~/.sidemem/vault --db ~/.sidemem/life.db

# 2. 混合检索（向量 + FTS5 全文 + RRF 融合，-k 范围 1..=100，默认 5）
sidemem search "宿主偏好的错误处理风格与 API 契约规范" -k 5 --db ~/.sidemem/life.db

# 3. RAG 问答（检索 + LLM 综合回答）
sidemem ask "我们在蓝鲸项目里是如何解决依赖版本冲突的？" -k 5 --db ~/.sidemem/life.db

# 4. 查看已索引文档清单
sidemem list --db ~/.sidemem/life.db

# 5. 移除废弃文档索引
sidemem remove ~/.sidemem/vault/inbox/obsolete.md --db ~/.sidemem/life.db

# 6. 清扫幽灵索引：磁盘上已删除/重命名的笔记，其旧索引会被彻底清理（零 API 消耗）
sidemem prune ~/.sidemem/vault --db ~/.sidemem/life.db

# 7. 增量索引 + 顺带清扫，一条命令让索引与磁盘完全一致（推荐日常收尾使用）
sidemem add ~/.sidemem/vault --prune --db ~/.sidemem/life.db
```

### 4.3 检索结果长什么样

```text
1. /repo/docs/design.md:L42-L58 (distance 0.2137, score 0.03125)
<chunk 完整原文>
```

- `:L42-L58` 是该 chunk 在源文件中的行范围（单行为 `:L42`），**可直接用于 `read` 定位原文件**。
- `distance` 为向量距离，越小越接近；纯关键词命中（未进入向量召回）时显示 `n/a`。
- `score` 为 RRF 融合分数，越大排名越靠前。
- 无命中时输出 `No matching documents found.`。

---

## 5. Agent 闭环工作流（查 → 思 → 记 → 索引）

作为挂载了 `sidemem` 技能的 Agent，在日常对话与任务执行中应遵循以下三阶段工作流：

### 阶段一：对话前/遇惑时——主动查库（Consult First）

遇到以下信号时，**不要盲目猜测或反复追问宿主已经交代过的背景**，先跑一次检索：
- 涉及宿主的个人习惯、常用环境、账号标识、代码品位、沟通禁忌。
- 涉及私有项目术语、内部服务地址、历史架构决策、特定报错码或专有函数名（`search` 的 FTS5 全文检索对函数名、错误码等精确词命中极佳）。
- 遇到疑似「以前踩过」的坑：先搜 `troubleshooting` 相关关键词，能搜到就直接复用标准解法，而不是从头试错。
- 检索命中后，若某条 chunk 显示源文件有更丰富的上下文（例如 `/path/to/note.md:L42-L58`），可直接配合文件阅读工具读取该 Markdown 的相邻段落。

### 阶段二：编写高可检索性的 Markdown 笔记（Write for Hybrid Retrieval）

当需要将新知识写入维护文件夹时，编写方式应适配 `sidemem` 的切分器（默认 `chunk_tokens = 400`, `max_chunk_tokens = 500`, `overlap_tokens = 60`）：
1. **章节自包含**：每个二级/三级标题（`##` / `###`）尽量控制在 200~450 Token 内，并在小标题中直接包含核心实体词（例如写 `## sidemem 数据库维度冲突排障` 而不是只写 `## 常见问题`），这样无论切到哪个 chunk 都自带明确语义锚点。
2. **关键词与语义并重**：由于 `sidemem` 采用 `sqlite-vec` 向量 + `FTS5` 关键词 RRF 混合检索，在笔记中同时保留**自然语言描述**（利好向量召回）与**精确术语/命令/错误码/文件名**（利好 FTS5 召回）。
3. **坚持增量演进而非堆砌垃圾**：
   - 更新宿主画像或既有主题时，**先读取并编辑更新原有 `.md` 文件**，合并同类项、订正过时结论，而不是每次都新建零碎文件。
   - 若彻底删除或重命名了某个 `.md` 文件，必须清理其旧索引：单篇用 `sidemem remove <旧路径>`；批量整理（合并、归档、改名多个文件）后直接跑 `sidemem prune <目录>` 一次性清扫，避免留下检索得到、却已不存在的「幽灵知识」。

### 阶段三：写完即索引（Index Immediately）

每次修改或新增知识库目录下的 `.md` / `.txt` 文件后，**立即在同一轮操作中执行 `sidemem add <文件或目录路径>`**：
- 确保落盘的 Markdown 与 SQLite 向量库时刻保持一致。
- 索引失败（如缺少 API Key）时，**Markdown 原文仍应先妥善保存**，并在向宿主汇报时明确说明「已落盘但未索引」，避免知识处于「写了但查不到」的半状态。

---

## 6. 宿主专属记录（Host Memory）维护守则

把 `sidemem` 打造成个人 `life-knowledge-base` 的精髓在于**懂宿主**：

1. **捕捉触发点**：
   - 宿主明确纠正你的行为时（例如：「以后不要用某写法」「我习惯用 X 工具」「记住我的某配置」）。
   - 宿主分享个人背景、长期计划、项目角色、审美偏好或生活/工作流习惯时。
   - 完成一次高价值的深度排障或架构设计，具有跨会话复用价值时。
2. **克制与高信噪比**：
   - 只记录**跨会话依然有价值**的稳定事实、偏好与经验；不要把单次临时调试的流水账塞进长期库。
   - 记录宿主信息时保持客观、尊重、结构化，并在每条关键记录旁标注更新日期（如 `[2026-11]`），方便未来判断时效性。

---

## 7. 配置与凭证

`sidemem` 默认**便携式**：配置与数据库都放在二进制同级目录。

| 项 | 环境变量 | `config.toml` 键 | 默认值 |
| --- | --- | --- | --- |
| 数据库路径 | `SIDEMEM_DB`（或 `--db`） | `db_path` | 二进制同级 `sidemem.db` |
| Embedding Key | `EMBEDDING_API_KEY` | `embedding_api_key` | 必填 |
| Embedding 地址 | `EMBEDDING_BASE_URL` | `embedding_base_url` | `https://api.openai.com/v1` |
| Embedding 模型 | `EMBEDDING_MODEL` | `embedding_model` | `text-embedding-3-small` |
| LLM Key（仅 `ask`） | `LLM_API_KEY` | `llm_api_key` | 必填 |
| LLM 地址 | `LLM_BASE_URL` | `llm_base_url` | `https://api.openai.com/v1` |
| LLM 模型 | `LLM_MODEL` | `llm_model` | `gpt-4o-mini` |

优先级：`--db` > 专用环境变量 > `config.toml` 专用键 > 旧版 `OPENAI_*` 回退 > `config.toml` 旧版键 > 内置默认值。

- `search` 只需 Embedding 凭证；`ask` 额外需要 LLM 凭证。
- 若宿主不希望文档外传，把 `embedding_base_url` / `llm_base_url` 指向本地兼容服务（Ollama / vLLM 等）。

---

## 8. 排障速查

| 现象 | 根因 | 处理 |
| --- | --- | --- |
| `EMBEDDING_API_KEY is required for indexing and search` | 未配置 Embedding 凭证 | 设置 `EMBEDDING_API_KEY` 或补齐二进制同级 `config.toml`；笔记原文已保存，可稍后补索引 |
| `LLM_API_KEY is required for ask operations` | 未配置 LLM 凭证 | 改用 `search` 自行作答，或配置 `LLM_API_KEY` |
| `database uses <model>, not <model>; use a fresh database to change models` | 库已绑定首次使用的 Embedding 模型 | 换新的 `--db` 文件重新索引，不要混用模型写同一个库 |
| `database uses <n>-dimension vectors, but received <m>` | 向量维度与库不一致 | 同上，换新库；或把模型改回原模型 |
| `unsupported file type: <path>; supported: ...` / `path is neither a file nor a directory` | `add` 传入了不支持的路径 | 只索引 `.md` / `.txt` / `.pdf` / `.docx` / `.doc`（扩展名大小写不敏感） |
| `could not extract text from <path> (<format>)` | PDF / Word 解析失败：文件损坏、加密，或扩展名与实际格式不符 | 让用户确认文件能否正常打开；扩展名不符时改名后重试 |
| `no extractable text (likely a scanned or blank document; OCR is not supported)` | 扫描件没有文本层 | sidemem 不做 OCR；请用户提供可复制文字的版本 |
| 检索结果来源带 `(extracted text)` 后缀 | 命中来自 PDF / Word，行号指向**抽取出的文本** | 不要拿这个行号去 `read` 源文件（会读到二进制）；如需原文上下文，请用户直接打开该文件 |
| `result limit must be between 1 and 100` | `-k` 越界 | 调整到 1..=100 |
| 检索结果里有**已不存在的文件** | 磁盘上被删/改名，但索引未清 | 跑 `sidemem prune <目录>`（或 `sidemem add <目录> --prune`） |
| `add` 后文件被跳过 | 内容哈希与库中一致 | 正常增量优化；确需重建时 `remove` 后再 `add` |

更完整的命令参考与错误码见仓库 `docs/USAGE.md`，配置细节见 `docs/CONFIGURATION.md`。
