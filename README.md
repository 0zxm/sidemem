# sidemem

`sidemem` is a lightweight local knowledge base for people and AI agents. It stores Markdown/text documents (plus PDF and Word files, extracted to text) and their vectors in one SQLite database file, then exposes simple CLI workflows for indexing, searching, and RAG questions.

## Requirements

- Rust 2024 edition toolchain
- An OpenAI-compatible API key for embedding and question-answering operations

## Install

Prebuilt binaries for macOS (Apple Silicon / Intel) and Linux (x86_64 / arm64) are attached to each [release](https://github.com/0zxm/sidemem/releases). Download the archive for your platform, extract it, and run `./sidemem`.

Each archive contains the `sidemem` binary, the `statics/` web assets, `config.example.toml`, and the license files.

## Build

```sh
cargo build --release
```

The binary is `target/release/sidemem`.

## Configure

`sidemem` is portable by default: both the configuration file and the database are located alongside the `sidemem` binary.

### 1. File Configuration (`config.toml`)
Place a `config.toml` in the same directory as the `sidemem` executable (refer to [`config.example.toml`](config.example.toml)):

```toml
# Database path (optional, defaults to "sidemem.db" next to the binary)
# db_path = "sidemem.db"

# Embedding provider (used by add / search / ask for vectors)
embedding_api_key = "sk-embedding-..."
embedding_base_url = "https://api.openai.com/v1"
embedding_model = "text-embedding-3-small"
# embedding_dimensions = 2048

# LLM provider (used only by ask for answer generation)
llm_api_key = "sk-llm-..."
llm_base_url = "https://api.openai.com/v1"
llm_model = "gpt-4o-mini"

# Legacy shared settings are still accepted as a fallback:
# openai_api_key = "sk-..."
# openai_base_url = "https://api.openai.com/v1"
# openai_embedding_model = "text-embedding-3-small"
# openai_chat_model = "gpt-4o-mini"
```

### 2. Environment Variables / CLI Overrides
Values can also be injected or overridden via environment variables or CLI flags:

**Embedding (add / search / ask)**

- `EMBEDDING_API_KEY`: Embedding API key
- `EMBEDDING_BASE_URL`: Embedding API Base URL (defaults to `https://api.openai.com/v1`)
- `EMBEDDING_MODEL`: Embedding model (defaults to `text-embedding-3-small`)
- `EMBEDDING_DIMENSIONS`: Embedding vector dimensions (omitted by default, letting the server decide)

**LLM (ask only)**

- `LLM_API_KEY`: LLM API key
- `LLM_BASE_URL`: LLM API Base URL (defaults to `https://api.openai.com/v1`)
- `LLM_MODEL`: Chat model for `ask` (defaults to `gpt-4o-mini`)

**Legacy shared fallback (still supported)**

- `OPENAI_API_KEY`, `OPENAI_BASE_URL`, `OPENAI_EMBEDDING_MODEL`, `OPENAI_CHAT_MODEL`

**Other**

- `SIDEMEM_DB` or `--db <PATH>`: Database path (defaults to `sidemem.db` alongside the executable)
- `SIDEMEM_CONFIG` or `--config <PATH>`: Config file path (defaults to `config.toml` alongside the executable)

**Precedence**: CLI flag (`--db`) > dedicated `EMBEDDING_*` / `LLM_*` env vars > `config.toml` dedicated keys > legacy `OPENAI_*` env vars > `config.toml` legacy keys > built-in defaults.

## Use

Full command reference: [`docs/USAGE.md`](docs/USAGE.md). Configuration details: [`docs/CONFIGURATION.md`](docs/CONFIGURATION.md).

```sh
sidemem add ./docs             # recursively index .md, .txt, .pdf, .docx and .doc files
sidemem add ./README.md        # index or update one file
sidemem list
sidemem search "how do retries work?" --limit 5
sidemem ask "how do retries work?"
sidemem web                    # launch the local web console (http://127.0.0.1:7788)
sidemem mcp                    # run as an MCP server over stdio for AI agents
sidemem remove ./README.md
sidemem prune                  # drop indexes whose source files are gone
```

`add` skips files whose content has not changed. Changed files are split into overlapping chunks and embedded through the configured embedding API. `search` and `ask` embed the query with the same embedding model. Document chunks and queries are sent to the configured embedding API; point `EMBEDDING_BASE_URL` at a local compatible service if you do not want them sent to a hosted provider. Only `ask` calls the configured LLM (`LLM_BASE_URL` / `LLM_MODEL`), so embedding and answer generation can use different providers and keys. A database is tied to its first embedding model; use a fresh database to switch models.

PDF, DOCX and DOC files are extracted to plain text first, then go through exactly the same chunking and retrieval pipeline. Extraction is pure Rust and needs no external tools; scanned documents without a text layer are reported as skipped (no OCR). Extraction is behind Cargo features (`pdf`, `docx`, `doc`), so `cargo build --release --no-default-features` gives you a text-only binary. See [`docs/USAGE.md`](docs/USAGE.md) for details and limits.

## Current MVP scope

- Markdown, plain-text, PDF, DOCX and DOC files; recursive directory indexing
- Single-file SQLite database with the bundled `sqlite-vec` extension
- OpenAI-compatible `/embeddings` and `/chat/completions` endpoints
- CLI document management, vector search, and RAG question answering
- Built-in `web` subcommand serving a local console from the same binary (no external assets)
- Built-in `mcp` subcommand exposing the knowledge base as an MCP server over stdio
- `prune` (or `add --prune`) to drop indexes whose source files no longer exist

## Roadmap / Future Plans

- **Web Management GUI (`sidemem ui`)**
  - Add a `ui` CLI subcommand to launch a lightweight local Web management server.
  - Interactive document browsing, status inspection, manual document upload/re-indexing, and visual search/RAG test playground.
- **Agent Integration (MCP Protocol & Skill Suite)**
  - **Model Context Protocol (MCP) Server**: ✅ Done — `sidemem mcp` exposes the tools below over stdio. An SSE/HTTP transport is still planned for remote clients.
  - **Agent Tool-Calling Suite** (all shipped via `sidemem mcp`):
    - `sidemem_search(query: string, limit?: number)`: Hybrid vector + FTS5 search, returning ranked chunks with source paths and line ranges. ✅
    - `sidemem_add(path: string)`: Vectorize and index a file or directory (hashes and skips unchanged content). ✅
    - `sidemem_ask(query: string, limit?: number)`: High-level RAG query that retrieves context and synthesizes an answer. ✅
    - `sidemem_remove(path: string)`: Evict an obsolete document and its vector chunks. ✅
    - `sidemem_prune(path?: string)`: Drop indexes whose source files no longer exist on disk. ✅
    - `sidemem_list()`: Inspect indexed documents and chunk statistics. ✅
  - **Skill / Extension Suite**: ✅ Shipped as [`skills/sidemem/SKILL.md`](skills/sidemem/SKILL.md), which teaches agents when to consult, how to author retrievable Markdown, and how to keep the vault in sync.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
