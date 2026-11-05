mod chunking;
mod config;
mod db;
mod openai;

use std::{
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::{
    chunking::split_text_with_options,
    config::AppConfig,
    db::{Database, SearchHit},
    openai::OpenAi,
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
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Add or update a Markdown/text file or recursively scan a directory.
    Add { path: PathBuf },
    /// Remove an indexed file by its original path.
    Remove { path: PathBuf },
    /// List indexed documents.
    List,
    /// Search for relevant chunks.
    Search {
        query: String,
        // 下面的写法为clap包引入的宏， #[arg(short = 'k', long, default_value_t = 5)]，表示该参数可以通过命令行选项 -k 或 --limit 来指定，默认值为 5
        #[arg(short = 'k', long, default_value_t = 5)]
        limit: usize,
    },
    /// Retrieve relevant chunks and answer with the configured chat model.
    Ask {
        query: String,
        #[arg(short = 'k', long, default_value_t = 5)]
        limit: usize,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = AppConfig::load(cli.db)?;
    let mut db = Database::open(&config.db_path)
        .with_context(|| format!("could not open database at {}", config.db_path.display()))?;

    match cli.command {
        Command::Add { path } => add_path(&mut db, &config, &path),
        Command::Remove { path } => {
            let path = resolve_path(&path)?;
            if db.remove_document(&path)? {
                println!("Removed {}", path.display());
            } else {
                println!("Not indexed: {}", path.display());
            }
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
        Command::Search { query, limit } => {
            validate_limit(limit)?;
            let client = OpenAi::from_config(&config)?;
            db.validate_embedding_model(client.embedding_model())?;
            let embedding = client.embed_one(&query)?;
            let hits = db.search(&embedding, limit)?;
            print_hits(&hits);
            Ok(())
        }
        Command::Ask { query, limit } => {
            validate_limit(limit)?;
            let client = OpenAi::from_config(&config)?;
            db.validate_embedding_model(client.embedding_model())?;
            let embedding = client.embed_one(&query)?;
            let hits = db.search(&embedding, limit)?;
            if hits.is_empty() {
                println!("No matching documents found.");
                return Ok(());
            }
            println!("{}", client.answer(&query, &hits)?);
            Ok(())
        }
    }
}

fn add_path(db: &mut Database, config: &AppConfig, input: &Path) -> Result<()> {
    let root = input
        .canonicalize()
        .with_context(|| format!("could not access {}", input.display()))?;
    let files = if root.is_file() {
        if !is_supported(&root) {
            bail!("only .md and .txt files are supported: {}", root.display());
        }
        vec![root]
    } else if root.is_dir() {
        let mut files = Vec::new();
        for entry in WalkDir::new(&root).follow_links(false) {
            let entry = entry.with_context(|| format!("could not scan {}", root.display()))?;
            if entry.file_type().is_file() && is_supported(entry.path()) {
                files.push(entry.path().to_path_buf());
            }
        }
        files.sort();
        files
    } else {
        bail!("path is neither a file nor a directory: {}", root.display());
    };

    if files.is_empty() {
        println!("No .md or .txt files found.");
        return Ok(());
    }

    let mut client = None;
    let mut indexed = 0usize;
    let mut unchanged = 0usize;

    for path in files {
        let content = fs::read_to_string(&path)
            .with_context(|| format!("could not read UTF-8 text file {}", path.display()))?;
        let hash = format!("{:x}", Sha256::digest(content.as_bytes()));
        if db.is_unchanged(&path, &hash)? {
            unchanged += 1;
            continue;
        }

        let chunks = split_text_with_options(
            &content,
            config.chunk_tokens,
            config.max_chunk_tokens,
            config.overlap_tokens,
        );
        let vectors = if chunks.is_empty() {
            Vec::new()
        } else {
            if client.is_none() {
                client = Some(OpenAi::from_config(config)?);
            }
            client
                .as_ref()
                .expect("client was initialized")
                .embed(&chunks)?
        };
        db.upsert_document(
            &path,
            &hash,
            &chunks,
            &vectors,
            client.as_ref().map(OpenAi::embedding_model).unwrap_or(""),
        )?;
        indexed += 1;
        println!("Indexed {} ({} chunks)", path.display(), chunks.len());
    }

    println!("{indexed} indexed, {unchanged} unchanged.");
    Ok(())
}

fn print_hits(hits: &[SearchHit]) {
    if hits.is_empty() {
        println!("No matching documents found.");
        return;
    }
    for (index, hit) in hits.iter().enumerate() {
        println!(
            "{}. {} (distance {:.4})\n{}",
            index + 1,
            hit.path,
            hit.distance,
            hit.content
        );
    }
}

fn is_supported(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("md" | "txt")
    )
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

#[cfg(test)]
mod tests {
    use super::{is_supported, resolve_path, validate_limit};
    use std::path::Path;

    #[test]
    fn supported_extensions_are_case_insensitive() {
        assert!(is_supported(Path::new("notes.MD")));
        assert!(is_supported(Path::new("notes.txt")));
        assert!(!is_supported(Path::new("notes.pdf")));
    }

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
}
