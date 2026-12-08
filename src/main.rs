mod chunking;
mod config;
mod db;
mod extract;
mod indexer;
mod mcp;
mod openai;
mod preview;
mod progress;
mod prompt;
// 只在有抽取特性时参与编译：没有抽取能力就不需要部首映射表。
#[cfg(any(feature = "pdf", feature = "docx", feature = "doc"))]
mod radicals;
mod search;
mod tokenizer;
mod web;

use std::{
    env,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crate::{
    config::AppConfig,
    db::{Database, SearchHit},
    indexer::{IndexOutcome, index_path},
    openai::OpenAi,
    search::search,
};

#[derive(Parser)]
#[command(
    name = "sidemem",
    version,
    about = "A local knowledge base for people and agents"
)]
struct Cli {
    // arg宏，long表示cli的长参数名，global表示所有顶层命令和子命令都能用，env表示没有--db指定的时候可以从环境变量中读取
    #[arg(long, global = true, env = "SIDEMEM_DB")]
    db: Option<PathBuf>,
    /// 配置文件路径。默认读取可执行文件同级的 config.toml。
    #[arg(long, global = true, env = "SIDEMEM_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Add or update a Markdown/text/PDF/Word file, or recursively scan a directory.
    Add {
        path: PathBuf,
        /// Also remove indexed documents under this directory that no longer exist on disk.
        #[arg(long)]
        prune: bool,
    },
    /// Remove an indexed file by its original path.
    Remove { path: PathBuf },
    /// Remove indexed documents whose source files no longer exist on disk.
    Prune {
        /// Optional directory prefix to scope pruning; defaults to all indexed documents.
        path: Option<PathBuf>,
    },
    /// List indexed documents.
    List,
    /// Search for relevant chunks.
    Search {
        query: String,
        // 下面的写法为clap包引入的宏， #[arg(short = 'k', long, default_value_t = 5)]，表示该参数可以通过命令行选项 -k 或 --limit 来指定，默认值为 5
        #[arg(short = 'k', long, default_value_t = 5)]
        limit: usize,
        /// 以 JSON 输出结果，便于脚本评测与外部集成。
        #[arg(long)]
        json: bool,
    },
    /// Retrieve relevant chunks and answer with the configured chat model.
    Ask {
        query: String,
        #[arg(short = 'k', long, default_value_t = 5)]
        limit: usize,
    },
    /// Launch the local web console for browsing and querying the knowledge base.
    Web {
        /// Listen host. Defaults to 127.0.0.1 (loopback only).
        #[arg(long)]
        host: Option<String>,
        /// Listen port. Defaults to 7788.
        #[arg(long)]
        port: Option<u16>,
    },
    /// Launch the MCP server over stdio.
    Mcp,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = AppConfig::load(cli.db, cli.config)?;
    let mut db = Database::open(&config.db_path)
        .with_context(|| format!("could not open database at {}", config.db_path.display()))?;

    match cli.command {
        Command::Add { path, prune } => {
            report_index(index_path(&mut db, &config, &path)?);
            if prune {
                let removed = prune_missing(&mut db, Some(&path))?;
                for item in &removed {
                    println!("Pruned {item}");
                }
                if !removed.is_empty() {
                    println!("{} pruned.", removed.len());
                }
            }
            Ok(())
        }
        Command::Remove { path } => {
            let path = resolve_path(&path)?;
            if db.remove_document(&path)? {
                println!("Removed {}", path.display());
            } else {
                println!("Not indexed: {}", path.display());
            }
            Ok(())
        }
        Command::Prune { path } => {
            let removed = prune_missing(&mut db, path.as_deref())?;
            for item in &removed {
                println!("Pruned {item}");
            }
            println!("{} pruned.", removed.len());
            Ok(())
        }
        Command::List => {
            let documents = db.list_documents()?;
            if documents.is_empty() {
                println!("No documents indexed.");
            } else {
                for (path, chunks) in documents {
                    println!("{path}\t{chunks} chunks");
                }
            }
            Ok(())
        }
        Command::Search {
            query,
            limit,
            json,
        } => {
            validate_limit(limit)?;
            let client = OpenAi::from_config(&config)?;
            let hits = search(&db, &client, &query, limit)?;
            if json {
                println!("{}", serde_json::to_string(&hits)?);
            } else {
                print_hits(&hits);
            }
            Ok(())
        }
        Command::Web { host, port } => web::serve(config, db, host, port),
        Command::Mcp => mcp::serve(&mut db, &config),
        Command::Ask { query, limit } => {
            validate_limit(limit)?;
            let client = OpenAi::from_config(&config)?;
            let hits = search(&db, &client, &query, limit)?;
            if hits.is_empty() {
                println!("No matching documents found.");
                return Ok(());
            }
            client.answer_stream(&query, &hits, |token| {
                print!("{token}");
                use std::io::Write;
                let _ = std::io::stdout().flush();
                true
            })?;
            println!();
            Ok(())
        }
    }
}

/// 打印索引结果。
///
/// 索引流程本身在 `indexer` 模块中，CLI 与 MCP 共用；
/// 这里只负责把结果渲染成 CLI 的输出格式。
///
/// 跳过与失败的原因写 **stderr**：stdout 面向 agent 解析，只保留结果与汇总。
fn report_index(outcome: IndexOutcome) {
    if !outcome.found_files {
        println!("No supported files found.");
        return;
    }
    for (path, chunks) in &outcome.indexed {
        println!("Indexed {} ({} chunks)", path.display(), chunks);
    }
    for item in &outcome.skipped {
        eprintln!("Skipped {}: {}", item.path.display(), item.reason);
    }
    for item in &outcome.failed {
        eprintln!("Failed {}: {}", item.path.display(), item.reason);
    }
    println!("{}", outcome.summary());
}

fn print_hits(hits: &[SearchHit]) {
    if hits.is_empty() {
        println!("No matching documents found.");
        return;
    }
    // 渲染逻辑与 MCP 共用 `search::format_hits`。
    println!("{}", crate::search::format_hits(hits));
}

fn resolve_path(path: &Path) -> Result<PathBuf> {
    if let Ok(canonical) = path.canonicalize() {
        return Ok(canonical);
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

fn validate_limit(limit: usize) -> Result<()> {
    if !(1..=100).contains(&limit) {
        bail!("result limit must be between 1 and 100");
    }
    Ok(())
}

pub(crate) fn prune_missing(db: &mut Database, scope: Option<&Path>) -> Result<Vec<String>> {
    let prefix = match scope {
        Some(path) => Some(resolve_path(path)?),
        None => None,
    };
    let mut removed = Vec::new();
    for (doc_path, _) in db.list_documents()? {
        let candidate = Path::new(&doc_path);
        if let Some(prefix) = &prefix
            && !candidate.starts_with(prefix)
        {
            continue;
        }
        if !candidate.exists() && db.remove_document(candidate)? {
            removed.push(doc_path);
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::{Database, prune_missing, resolve_path, validate_limit};
    use std::{fs, path::Path};
    use tempfile::TempDir;

    #[test]
    fn result_limit_is_bounded() {
        assert!(validate_limit(1).is_ok());
        assert!(validate_limit(100).is_ok());
        assert!(validate_limit(0).is_err());
        assert!(validate_limit(101).is_err());
    }

    #[test]
    fn missing_path_resolution_is_absolute_and_normalized() {
        let path = resolve_path(Path::new("./missing/../notes.md")).unwrap();
        assert!(path.is_absolute());
        assert!(path.ends_with("notes.md"));
    }

    #[test]
    fn prune_removes_documents_whose_files_are_gone() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");
        let mut db = Database::open(&db_path).unwrap();

        let kept = dir.path().join("kept.md");
        let gone = dir.path().join("gone.md");
        fs::write(&kept, "").unwrap();
        fs::write(&gone, "").unwrap();

        for path in [&kept, &gone] {
            let canonical = path.canonicalize().unwrap();
            db.upsert_document(&canonical, "hash", &serde_json::json!({}), &[], &[], "")
                .unwrap();
        }
        fs::remove_file(&gone).unwrap();

        let removed = prune_missing(&mut db, None).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(removed[0].ends_with("gone.md"));

        let remaining = db.list_documents().unwrap();
        assert_eq!(remaining.len(), 1);
        assert!(remaining[0].0.ends_with("kept.md"));
    }

    #[test]
    fn prune_scope_skips_documents_outside_the_prefix() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");
        let mut db = Database::open(&db_path).unwrap();

        let inside_dir = dir.path().join("vault");
        let outside_dir = dir.path().join("other");
        fs::create_dir_all(&inside_dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let inside_gone = inside_dir.join("inside.md");
        let outside_gone = outside_dir.join("outside.md");
        fs::write(&inside_gone, "").unwrap();
        fs::write(&outside_gone, "").unwrap();

        for path in [&inside_gone, &outside_gone] {
            let canonical = path.canonicalize().unwrap();
            db.upsert_document(&canonical, "hash", &serde_json::json!({}), &[], &[], "")
                .unwrap();
        }
        fs::remove_file(&inside_gone).unwrap();
        fs::remove_file(&outside_gone).unwrap();

        let removed = prune_missing(&mut db, Some(&inside_dir)).unwrap();
        assert_eq!(removed.len(), 1, "only the in-scope document is pruned");
        assert!(removed[0].ends_with("inside.md"));

        // The out-of-scope ghost record survives until a full prune runs.
        assert_eq!(db.list_documents().unwrap().len(), 1);
        let all = prune_missing(&mut db, None).unwrap();
        assert_eq!(all.len(), 1);
        assert!(db.list_documents().unwrap().is_empty());
    }
}
