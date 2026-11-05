# sidemem

`sidemem` is a lightweight local knowledge base for people and AI agents. It stores Markdown/text documents and their vectors in one SQLite database file, then exposes simple CLI workflows for indexing, searching, and RAG questions.

## Requirements

- Rust 2024 edition toolchain
- An OpenAI-compatible API key for embedding and question-answering operations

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

# OpenAI-compatible API credentials & endpoints
openai_api_key = "sk-..."
openai_base_url = "https://api.openai.com/v1"
openai_embedding_model = "text-embedding-3-small"
openai_chat_model = "gpt-4o-mini"
```

### 2. Environment Variables / CLI Overrides
Values can also be injected or overridden via environment variables or CLI flags:

- `OPENAI_API_KEY`: API key
- `OPENAI_BASE_URL`: API Base URL (defaults to `https://api.openai.com/v1`)
- `OPENAI_EMBEDDING_MODEL`: Embedding model (defaults to `text-embedding-3-small`)
- `OPENAI_CHAT_MODEL`: Chat model for `ask` (defaults to `gpt-4o-mini`)
- `SIDEMEM_DB` or `--db <PATH>`: Database path (defaults to `sidemem.db` alongside the executable)

**Precedence**: CLI flag (`--db`) > Environment Variables > `config.toml` > Built-in defaults.

## Use

```sh
sidemem add ./docs             # recursively index .md and .txt files
sidemem add ./README.md        # index or update one file
sidemem list
sidemem search "how do retries work?" --limit 5
sidemem ask "how do retries work?"
sidemem remove ./README.md
```

`add` skips files whose content has not changed. Changed files are split into overlapping chunks and embedded through the configured API. `search` and `ask` embed the query with the same model. Document chunks and queries are sent to the configured API; point `OPENAI_BASE_URL` at a local compatible service if you do not want them sent to a hosted provider. A database is tied to its first embedding model; use a fresh database to switch models.

## Current MVP scope

- Markdown and plain-text files; recursive directory indexing
- Single-file SQLite database with the bundled `sqlite-vec` extension
- OpenAI-compatible `/embeddings` and `/chat/completions` endpoints
- CLI document management, vector search, and RAG question answering

## Roadmap / Future Plans

- **Web Management GUI (`sidemem ui`)**
  - Add a `ui` CLI subcommand to launch a lightweight local Web management server.
  - Interactive document browsing, status inspection, manual document upload/re-indexing, and visual search/RAG test playground.
- **Agent Integration (MCP Protocol & Skill Suite)**
  - **Model Context Protocol (MCP) Server**: Expose `sidemem` resources and tools via stdio/SSE for native integration into Cursor, Claude Desktop, Windsurf, DSH, and other MCP-enabled AI agents.
  - **Planned Agent Tool-Calling Suite**:
    - `sidemem_search(query: string, limit?: number)`: Semantic vector search over indexed documents, returning ranked text chunks with source file paths and similarity scores.
    - `sidemem_add(path: string)`: Vectorize and index a specific file or directory into the knowledge base (automatically hashes and skips unchanged content).
    - `sidemem_ask(query: string, limit?: number)`: High-level RAG query that retrieves context chunks and synthesizes an answer directly.
    - `sidemem_remove(path: string)`: Evict an obsolete document and its vector chunks from the memory store.
    - `sidemem_list()`: Inspect currently indexed documents and chunk statistics.
  - **Skill / Extension Suite**: Provide out-of-the-box agent skills/prompt recipes enabling agents to autonomously consult, maintain, and expand their external memory during coding and research tasks.
