use std::{
    io::{self, BufRead, Write},
    path::Path,
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    config::AppConfig, db::Database, indexer::index_path, openai::OpenAi, prune_missing,
    resolve_path, validate_limit,
};

#[derive(Deserialize)]
struct Request {
    jsonrpc: String,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

/// Run the MCP server over stdio (newline-delimited JSON-RPC 2.0).
pub fn serve(db: &mut Database, config: &AppConfig) -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    for line in stdin.lock().lines() {
        let line = line.context("failed to read from stdin")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(trimmed) {
            Ok(req) => handle(db, config, req),
            Err(e) => Some(rpc_err(Value::Null, -32700, format!("Parse error: {e}"))),
        };
        if let Some(resp) = resp {
            writeln!(stdout, "{resp}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

fn handle(db: &mut Database, config: &AppConfig, req: Request) -> Option<Value> {
    if req.jsonrpc != "2.0" {
        return req
            .id
            .map(|id| rpc_err(id, -32600, "jsonrpc must be \"2.0\""));
    }
    let id = req.id?; // Notifications have no id and need no reply

    match req.method.as_str() {
        "initialize" => {
            let version = req
                .params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2024-11-05");
            Some(rpc_ok(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": env!("CARGO_PKG_NAME"),
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ))
        }
        "ping" => Some(rpc_ok(id, json!({}))),
        "tools/list" => Some(rpc_ok(id, json!({ "tools": tools_schema() }))),
        "tools/call" => {
            let Some(name) = req.params.get("name").and_then(Value::as_str) else {
                return Some(rpc_err(id, -32602, "Missing tool name"));
            };
            let args = req.params.get("arguments").unwrap_or(&Value::Null);
            let (text, is_error) = match call_tool(db, config, name, args) {
                Ok(out) => (out, false),
                Err(e) => (format!("Error: {e:#}"), true),
            };
            Some(rpc_ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": is_error
                }),
            ))
        }
        "resources/list" => Some(rpc_ok(id, json!({ "resources": [] }))),
        "prompts/list" => Some(rpc_ok(id, json!({ "prompts": [] }))),
        other => Some(rpc_err(id, -32601, format!("Method not found: {other}"))),
    }
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_err(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

fn call_tool(db: &mut Database, config: &AppConfig, name: &str, args: &Value) -> Result<String> {
    match name {
        "sidemem_search" => {
            let query = req_str(args, "query")?;
            let limit = opt_limit(args)?;
            let client = OpenAi::from_config(config)?;
            let hits = crate::search::search(db, &client, &query, limit)?;
            if hits.is_empty() {
                return Ok("No matching documents found.".to_owned());
            }
            Ok(crate::search::format_hits(&hits))
        }
        "sidemem_ask" => {
            let query = req_str(args, "query")?;
            let limit = opt_limit(args)?;
            let client = OpenAi::from_config(config)?;
            let hits = crate::search::search(db, &client, &query, limit)?;
            if hits.is_empty() {
                return Ok("No matching documents found.".to_owned());
            }
            // 结果已经在返回值里，回调无需接收 token。
            client.answer_stream(&query, &hits, |_| true)
        }
        "sidemem_add" => {
            let path = req_str(args, "path")?;
            report_index(index_path(db, config, Path::new(&path))?)
        }
        "sidemem_remove" => {
            let path = resolve_path(Path::new(&req_str(args, "path")?))?;
            if db.remove_document(&path)? {
                Ok(format!("Removed {}", path.display()))
            } else {
                Ok(format!("Not indexed: {}", path.display()))
            }
        }
        "sidemem_prune" => {
            let scope = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let removed = prune_missing(db, scope.map(Path::new))?;
            let mut lines: Vec<String> = removed.iter().map(|p| format!("Pruned {p}")).collect();
            lines.push(format!("{} pruned.", removed.len()));
            Ok(lines.join("\n"))
        }
        "sidemem_list" => {
            let docs = db.list_documents()?;
            if docs.is_empty() {
                Ok("No documents indexed.".to_owned())
            } else {
                Ok(docs
                    .into_iter()
                    .map(|(p, c)| format!("{p}\t{c} chunks"))
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
        }
        other => bail!("unknown tool: {other}"),
    }
}

fn req_str(args: &Value, key: &str) -> Result<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("missing or empty required string argument '{key}'"))
}

fn opt_limit(args: &Value) -> Result<usize> {
    let Some(val) = args.get("limit").filter(|v| !v.is_null()) else {
        return Ok(5);
    };
    let limit = val
        .as_u64()
        .and_then(|v| usize::try_from(v).ok())
        .context("'limit' must be an integer between 1 and 100")?;
    validate_limit(limit)?;
    Ok(limit)
}

/// 渲染索引结果为 MCP 工具的文本输出。
///
/// 索引流程本身在 `indexer` 模块中，与 CLI 共用同一实现，
/// 这里只负责把结果拼成 Agent 可读的多行文本。
///
/// 跳过与失败必须一并返回：agent 需要知道哪些文件**没有**进库，
/// 否则会误以为整个目录都已可检索。
fn report_index(outcome: crate::indexer::IndexOutcome) -> Result<String> {
    if !outcome.found_files {
        return Ok("No supported files found.".to_owned());
    }
    let mut lines: Vec<String> = outcome
        .indexed
        .iter()
        .map(|(path, chunks)| format!("Indexed {} ({} chunks)", path.display(), chunks))
        .collect();
    lines.extend(
        outcome
            .skipped
            .iter()
            .map(|item| format!("Skipped {}: {}", item.path.display(), item.reason)),
    );
    lines.extend(
        outcome
            .failed
            .iter()
            .map(|item| format!("Failed {}: {}", item.path.display(), item.reason)),
    );
    lines.push(outcome.summary());
    Ok(lines.join("\n"))
}

fn tools_schema() -> Value {
    let query_schema = json!({        "type": "object",
        "properties": {
            "query": { "type": "string", "description": "Natural-language question or keyword query." },
            "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 5 }
        },
        "required": ["query"],
        "additionalProperties": false
    });
    let path_schema = json!({
        "type": "object",
        "properties": { "path": { "type": "string", "description": "File or directory path." } },
        "required": ["path"],
        "additionalProperties": false
    });
    // prune 的路径是可选的：省略表示清扫整个知识库。
    let optional_path_schema = json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Optional directory prefix to scope pruning; defaults to all indexed documents."
            }
        },
        "additionalProperties": false
    });
    json!([
        {
            "name": "sidemem_search",
            "description": "Hybrid vector + FTS5 search over the sidemem knowledge base. Returns full text chunks with file paths and line ranges.",
            "inputSchema": query_schema
        },
        {
            "name": "sidemem_ask",
            "description": "Retrieve relevant chunks from sidemem and synthesize a cited answer with the configured LLM.",
            "inputSchema": query_schema
        },
        {
            "name": "sidemem_add",
            "description": "Index or update a .md/.txt/.pdf/.docx/.doc file or directory into sidemem (skips unchanged files via SHA-256). PDF and Word files are extracted to text first; scanned documents without a text layer are reported as skipped.",
            "inputSchema": path_schema
        },
        {
            "name": "sidemem_remove",
            "description": "Remove an indexed document and its chunks from sidemem by path.",
            "inputSchema": path_schema
        },
        {
            "name": "sidemem_prune",
            "description": "Remove indexed documents whose source files no longer exist on disk. Optionally scoped to a directory prefix.",
            "inputSchema": optional_path_schema
        },
        {
            "name": "sidemem_list",
            "description": "List all indexed documents and their chunk counts in sidemem.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 客户端靠 `tools/list` 发现工具。
    /// 实现了却没有注册的工具，Agent 永远调不到。
    #[test]
    fn every_implemented_tool_is_registered() {
        let tools = tools_schema();
        let names: Vec<&str> = tools
            .as_array()
            .expect("tools schema should be an array")
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect();

        for expected in [
            "sidemem_search",
            "sidemem_ask",
            "sidemem_add",
            "sidemem_remove",
            "sidemem_prune",
            "sidemem_list",
        ] {
            assert!(
                names.contains(&expected),
                "工具 {expected} 必须出现在 tools/list 中"
            );
        }
    }

    /// prune 的 `path` 是可选的：省略表示清扫整个知识库。
    #[test]
    fn prune_path_argument_is_optional() {
        let tools = tools_schema();
        let prune = tools
            .as_array()
            .expect("tools schema should be an array")
            .iter()
            .find(|tool| tool.get("name").and_then(Value::as_str) == Some("sidemem_prune"))
            .expect("sidemem_prune should be registered");

        let schema = prune.get("inputSchema").expect("inputSchema should exist");
        assert!(
            schema.get("required").is_none(),
            "prune 不应把 path 设为必填"
        );
        assert!(
            schema
                .get("properties")
                .and_then(|properties| properties.get("path"))
                .is_some(),
            "prune 应声明可选的 path 参数"
        );
    }
}
