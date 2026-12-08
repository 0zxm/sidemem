# sidemem 配置文档

本文说明 `sidemem` 的全部配置项、优先级与常见组合。命令用法见 [使用文档](USAGE.md)。

## 目录

- [配置文件位置](#配置文件位置)
- [Embedding 与 LLM 分离配置](#embedding-与-llm-分离配置)
- [优先级规则](#优先级规则)
- [config.toml 完整示例](#configtoml-完整示例)
- [环境变量清单](#环境变量清单)
- [文本切分配置](#文本切分配置)
- [数据库配置](#数据库配置)
- [兼容旧配置](#兼容旧配置)
- [常见配置组合](#常见配置组合)

## 配置文件位置

`config.toml` 是可选文件，默认读取 `sidemem` 可执行文件**同级目录**下的 `config.toml`。

```sh
target/release/sidemem
target/release/config.toml      # 同目录生效
```

也可以用 `--config <PATH>` 或环境变量 `SIDEMEM_CONFIG` 指定其它路径（全局参数，子命令前后等价）：

```sh
sidemem --config ./my.toml web
SIDEMEM_CONFIG=/etc/sidemem/config.toml sidemem web
```

显式指定的文件**必须存在**，不存在时启动直接报 `config file not found: <path>`，
不会静默退回默认值（否则路径写错时看起来"配置生效了"却什么也没读到）。
未指定时文件不存在则全部使用环境变量与内置默认值；文件存在但 TOML 解析失败时，启动会直接报错，不会静默忽略。

参考模板见 [`config.example.toml`](../config.example.toml)。

## Embedding 与 LLM 分离配置

`sidemem` 把**向量化**与**回答生成**视为两个独立服务，各自拥有 API Key、Base URL 和模型：

| 用途 | 使用命令 | 配置前缀 |
| --- | --- | --- |
| Embedding（向量化） | `add`、`search`、`ask` | `embedding_` / `EMBEDDING_` |
| LLM（回答生成） | 仅 `ask` | `llm_` / `LLM_` |

两者可以指向不同厂商、不同网关、不同 Key，互不影响。

### Embedding 配置

| config.toml | 环境变量 | 必填 | 默认值 |
| --- | --- | --- | --- |
| `embedding_api_key` | `EMBEDDING_API_KEY` | 使用 `add`/`search`/`ask` 时必填 | 无 |
| `embedding_base_url` | `EMBEDDING_BASE_URL` | 否 | `https://api.openai.com/v1` |
| `embedding_model` | `EMBEDDING_MODEL` | 否 | `text-embedding-3-small` |
| `embedding_dimensions` | `EMBEDDING_DIMENSIONS` | 否 | 不发送该参数，由服务端按模型默认维度返回 |

### Embedding 向量维度

`embedding_dimensions` 对应 `/embeddings` 请求的 `dimensions` 参数，仅部分模型支持
（如 OpenAI 的 `text-embedding-3` 系列、Qwen3-Embedding 系列支持 Matryoshka 截断）。

行为要点：

- 未配置时不发送 `dimensions` 字段，由服务端按模型默认维度返回。
- 配置了但服务端不支持或静默忽略时，请求会直接报错（`embedding API returned <N>-dimension vectors, but <M> were requested`），
  不会按服务端默认维度落库 —— 否则问题要到换库或换模型时才会暴露。
- 维度与已有数据库不一致时，检索会报 `query embedding has <N> dimensions, but this database uses <M>`；
  改维度需要换新的数据库文件重新索引。
- 取值必须是正整数，非法值（`0`、非数字）在启动时直接报错。

### LLM 配置

| config.toml | 环境变量 | 必填 | 默认值 |
| --- | --- | --- | --- |
| `llm_api_key` | `LLM_API_KEY` | 使用 `ask` 时必填 | 无 |
| `llm_base_url` | `LLM_BASE_URL` | 否 | `https://api.openai.com/v1` |
| `llm_model` | `LLM_MODEL` | 否 | `gpt-4o-mini` |

### 按需校验

凭证不是启动时全量校验，而是在真正调用对应服务时校验：

- 执行 `add` / `search` / `ask` 需要 `embedding_api_key`，缺失时报 `EMBEDDING_API_KEY is required for indexing and search`。
- 仅 `ask` 还需要 `llm_api_key`，缺失时报 `LLM_API_KEY is required for ask operations`。
- 只配置一套凭证时，`remove` / `list` 依然可用；只配 Embedding 时 `search` 可用而 `ask` 不可用。

## 优先级规则

从高到低：

1. CLI 参数（`--db`、`--config`）
2. 独立环境变量（`EMBEDDING_*`、`LLM_*`、`SIDEMEM_DB`、`SIDEMEM_CONFIG`）
3. `config.toml` 中的独立字段
4. **旧版共享环境变量**（`OPENAI_*`）
5. `config.toml` 中的旧版共享字段
6. 内置默认值

要点：

- 独立配置永远优先于旧共享配置。
- 空字符串视为未配置，会继续向下回退。
- Base URL 末尾的 `/` 会被自动去除，`https://host/v1/` 与 `https://host/v1` 等价。

## config.toml 完整示例

```toml
# 数据库路径（可选，默认二进制同级目录下的 sidemem.db）
# db_path = "sidemem.db"

# ---------- Embedding ----------
embedding_api_key = "sk-embedding-..."
embedding_base_url = "https://api.openai.com/v1"
embedding_model = "text-embedding-3-small"
# embedding_dimensions = 2048

# ---------- LLM ----------
llm_api_key = "sk-llm-..."
llm_base_url = "https://api.openai.com/v1"
llm_model = "gpt-4o-mini"

# ---------- 文本切分（可选） ----------
chunk_tokens = 400
max_chunk_tokens = 500
overlap_tokens = 60

# ---------- 旧版共享配置（可选，仅作回退） ----------
# openai_api_key = "sk-..."
# openai_base_url = "https://api.openai.com/v1"
# openai_embedding_model = "text-embedding-3-small"
# openai_chat_model = "gpt-4o-mini"
```

## 环境变量清单

| 变量 | 用途 | 默认值 |
| --- | --- | --- |
| `EMBEDDING_API_KEY` | Embedding API Key | 无（回退 `OPENAI_API_KEY`） |
| `EMBEDDING_BASE_URL` | Embedding 服务地址 | `https://api.openai.com/v1` |
| `EMBEDDING_MODEL` | Embedding 模型 | `text-embedding-3-small` |
| `EMBEDDING_DIMENSIONS` | Embedding 向量维度 | 不发送该参数 |
| `LLM_API_KEY` | LLM API Key | 无（回退 `OPENAI_API_KEY`） |
| `LLM_BASE_URL` | LLM 服务地址 | `https://api.openai.com/v1` |
| `LLM_MODEL` | LLM 模型 | `gpt-4o-mini` |
| `SIDEMEM_DB` | 数据库路径 | 二进制同级 `sidemem.db` |
| `SIDEMEM_CONFIG` | 配置文件路径 | 二进制同级 `config.toml` |
| `SIDEMEM_HYBRID_VEC_WEIGHT` | 混合检索中向量召回的融合权重 | `0.5` |
| `SIDEMEM_HYBRID_FTS_WEIGHT` | 混合检索中关键词（BM25）召回的融合权重 | `0.5` |
| `OPENAI_API_KEY` | 旧版共享 Key | 无 |
| `OPENAI_BASE_URL` | 旧版共享地址 | `https://api.openai.com/v1` |
| `OPENAI_EMBEDDING_MODEL` | 旧版 Embedding 模型 | `text-embedding-3-small` |
| `OPENAI_CHAT_MODEL` | 旧版聊天模型 | `gpt-4o-mini` |

## 文本切分配置

仅在 `config.toml` 中配置，无对应环境变量。

| 字段 | 默认值 | 说明 |
| --- | --- | --- |
| `chunk_tokens` | `400` | 目标 chunk Token 大小 |
| `max_chunk_tokens` | `500` | 弹性上限；达到目标后允许吸附完整句子收尾。小于 `chunk_tokens` 时自动提升到 `chunk_tokens` |
| `overlap_tokens` | `60` | 相邻 chunk 的回退重叠 Token 数 |

切分基于 tiktoken `cl100k_base` 度量，纯本地计算，不产生 API 调用。

调整建议：

- 需要更精确的定位 → 调小 `chunk_tokens`（如 200~300）。
- 需要更完整的上下文 → 调大 `chunk_tokens`（如 600~800）。
- 长文档跨段落关联弱 → 适当调大 `overlap_tokens`。

修改切分配置后，已索引文档的内容哈希未变，不会自动重建；需要删除后重新 `add`，或使用新的数据库文件。

## 数据库配置

| 配置 | 说明 |
| --- | --- |
| `--db <PATH>` | 最高优先级，可为绝对或相对路径 |
| `SIDEMEM_DB` | 环境变量覆盖 |
| `config.toml` 的 `db_path` | 支持绝对路径；相对路径以**配置文件所在目录**为基准，而非当前工作目录（默认配置即二进制同级目录） |
| 默认 | 二进制同级目录的 `sidemem.db` |

一个数据库会绑定首次写入时的嵌入模型与向量维度：

- 后续使用不同模型 → 报错 `database uses ... not ...`
- 后续返回不同维度 → 报错维度不一致

需要切换模型时，请使用新的数据库文件。

## 兼容旧配置

旧的共享配置仍完全可用。只写旧的 `openai_*` 字段时，Embedding 与 LLM 都会使用它：

```toml
openai_api_key = "sk-..."
openai_base_url = "https://api.openai.com/v1"
openai_embedding_model = "text-embedding-3-small"
openai_chat_model = "gpt-4o-mini"
```

可以渐进迁移：只给需要分开的维度加独立配置，其余继续走旧回退。例如只分开 Embedding：

```toml
embedding_api_key = "sk-embedding-..."
embedding_base_url = "https://emb.example.com/v1"

# LLM 继续回退到旧配置
openai_api_key = "sk-llm-..."
openai_chat_model = "gpt-4o-mini"
```

## 常见配置组合

### 1. 全部使用官方 OpenAI

```sh
export EMBEDDING_API_KEY="sk-..."
export LLM_API_KEY="sk-..."
```

### 2. Embedding 本地、LLM 云端

```sh
export EMBEDDING_BASE_URL="http://localhost:11434/v1"
export EMBEDDING_API_KEY="ollama"
export EMBEDDING_MODEL="nomic-embed-text"

export LLM_BASE_URL="https://api.openai.com/v1"
export LLM_API_KEY="sk-..."
export LLM_MODEL="gpt-4o-mini"
```

### 3. 两个不同厂商

```sh
export EMBEDDING_BASE_URL="https://emb-provider.example.com/v1"
export EMBEDDING_API_KEY="emb-key"
export EMBEDDING_MODEL="bge-m3"

export LLM_BASE_URL="https://llm-provider.example.com/v1"
export LLM_API_KEY="llm-key"
export LLM_MODEL="qwen-plus"
```

### 4. 仅做检索，不配 LLM

```sh
export EMBEDDING_API_KEY="sk-..."
sidemem add ./docs
sidemem search "架构设计"
```

`ask` 会在缺少 `LLM_API_KEY` 时明确报错，`search` 不受影响。

### 5. 全部离线本地

```sh
export EMBEDDING_BASE_URL="http://localhost:11434/v1"
export EMBEDDING_API_KEY="ollama"
export LLM_BASE_URL="http://localhost:11434/v1"
export LLM_API_KEY="ollama"
```

文档内容不会离开本机，仅发送到本地兼容服务。
