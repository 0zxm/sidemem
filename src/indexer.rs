//! 索引逻辑：CLI 与 MCP 共用同一份实现。
//!
//! 历史上 `main.rs` 与 `mcp.rs` 各写了一份「扫描目录 → 切块 → 向量化 → 落库」的
//! 逻辑，两份代码的目录遍历参数已经开始漂移（CLI 收录隐藏文件、MCP 不收录），
//! 同一个知识库经不同入口会得到不一致的结果。
//!
//! 这里把流程收敛到单一实现，入口只负责决定「怎么把结果呈现给用户」。

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use sha2::{Digest, Sha256};

use crate::{chunking::split_text_with_options, config::AppConfig, db::Database, openai::OpenAi};

/// 单次索引操作的结果汇总。
#[derive(Debug, Default)]
pub struct IndexOutcome {
    /// 本次真正写入数据库的文档：`(路径, chunk 数)`。
    pub indexed: Vec<(PathBuf, usize)>,
    /// 内容哈希未变化、被跳过的文档数。
    pub unchanged: usize,
    /// 扫描范围内是否存在可索引文件。
    pub found_files: bool,
}

impl IndexOutcome {
    /// 本次实际写入的文档数。
    pub fn indexed_count(&self) -> usize {
        self.indexed.len()
    }

    /// 一行式统计摘要，CLI 与 MCP 共用同一措辞。
    pub fn summary(&self) -> String {
        format!(
            "{} indexed, {} unchanged.",
            self.indexed_count(),
            self.unchanged
        )
    }
}

/// 判断文件扩展名是否受支持（`.md` / `.txt`，大小写不敏感）。
pub fn is_supported(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("md" | "txt")
    )
}

/// 收集目录下所有受支持的文件（已排序，保证输出稳定）。
///
/// 遍历参数在此处**唯一定义**，CLI 与 MCP 不允许各自设置：
/// - `hidden(false)`：收录隐藏目录中的文档（`.obsidian/` 这类笔记库常见）
/// - `follow_links(false)`：不跟随符号链接，避免重复索引或越出根目录
/// - `git_ignore(true)` / `git_exclude(true)`：尊重仓库的忽略规则
/// - `git_global(false)`：不引入用户全局 gitignore，保持行为可预期
fn collect_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let walker = WalkBuilder::new(root)
        .follow_links(false)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .build();

    let mut progress = crate::progress::Progress::new(crate::progress::Phase::Scanning, None);
    for entry in walker {
        let entry = entry.with_context(|| format!("could not scan {}", root.display()))?;
        if entry.file_type().is_some_and(|kind| kind.is_file()) && is_supported(entry.path()) {
            progress.set_current(entry.path().display().to_string());
            files.push(entry.into_path());
            progress.advance();
        }
    }
    progress.finish();
    files.sort();
    Ok(files)
}

/// 索引一个文件或目录。
///
/// 语义约定：
/// - 目标不存在 → 报错
/// - 目标为文件但扩展名不受支持 → 报错
/// - 目标为目录但没有可索引文件 → 返回 `found_files = false` 的空结果，不报错
/// - 内容哈希未变化的文件直接跳过，不消耗 Embedding API
pub fn index_path(db: &mut Database, config: &AppConfig, input: &Path) -> Result<IndexOutcome> {
    let root = input
        .canonicalize()
        .with_context(|| format!("could not access {}", input.display()))?;

    let files = if root.is_file() {
        if !is_supported(&root) {
            bail!("only .md and .txt files are supported: {}", root.display());
        }
        vec![root]
    } else if root.is_dir() {
        collect_files(&root)?
    } else {
        bail!("path is neither a file nor a directory: {}", root.display());
    };

    let mut outcome = IndexOutcome {
        found_files: !files.is_empty(),
        ..IndexOutcome::default()
    };
    if files.is_empty() {
        return Ok(outcome);
    }

    // 客户端按需初始化：全部文件都未变化时，一次 API 都不该发。
    let mut client: Option<OpenAi> = None;

    let mut progress =
        crate::progress::Progress::new(crate::progress::Phase::Indexing, Some(files.len()));

    for path in files {
        progress.set_current(path.display().to_string());
        let content = fs::read_to_string(&path)
            .with_context(|| format!("could not read UTF-8 text file {}", path.display()))?;
        let hash = format!("{:x}", Sha256::digest(content.as_bytes()));
        if db.is_unchanged(&path, &hash)? {
            outcome.unchanged += 1;
            progress.advance();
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
            let contents: Vec<String> = chunks.iter().map(|chunk| chunk.content.clone()).collect();
            client
                .as_ref()
                .expect("client was initialized")
                .embed(&contents)?
        };
        let file_metadata = fs::metadata(&path)?;
        let doc_metadata = serde_json::json!({
            "file_name": path.file_name().and_then(|name| name.to_str()),
            "extension": path.extension().and_then(|ext| ext.to_str()),
            "file_size": file_metadata.len(),
            "source_type": "local_file",
        });
        // 即使没有 chunk 也要记录真实模型名，否则库里会写入一个空的模型标识。
        let model = client
            .as_ref()
            .map(OpenAi::embedding_model)
            .unwrap_or(config.embedding_model.as_str());
        db.upsert_document(&path, &hash, &doc_metadata, &chunks, &vectors, model)?;
        outcome.indexed.push((path, chunks.len()));
        progress.advance();
    }

    progress.finish();

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_for(directory: &Path) -> AppConfig {
        AppConfig {
            binary_dir: directory.to_path_buf(),
            config_path: directory.join("config.toml"),
            db_path: directory.join("test.db"),
            embedding_api_key: None,
            embedding_base_url: String::new(),
            embedding_model: "test-model".to_owned(),
            embedding_dimensions: None,
            llm_api_key: None,
            llm_base_url: String::new(),
            llm_model: String::new(),
            chunk_tokens: 400,
            max_chunk_tokens: 500,
            overlap_tokens: 60,
        }
    }

    #[test]
    fn supported_extensions_are_case_insensitive() {
        assert!(is_supported(Path::new("notes.MD")));
        assert!(is_supported(Path::new("notes.txt")));
        assert!(!is_supported(Path::new("notes.pdf")));
    }

    /// 目录扫描必须同时覆盖隐藏目录与普通子目录，且顺序稳定可复现。
    #[test]
    fn directory_scan_includes_hidden_files_and_is_sorted() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join(".hidden")).unwrap();
        fs::create_dir_all(directory.path().join("sub")).unwrap();
        fs::write(directory.path().join(".hidden/c.md"), "c").unwrap();
        fs::write(directory.path().join("sub/b.md"), "b").unwrap();
        fs::write(directory.path().join("a.md"), "a").unwrap();
        fs::write(directory.path().join("skip.pdf"), "x").unwrap();

        let files = collect_files(directory.path()).unwrap();
        let mut sorted = files.clone();
        sorted.sort();
        assert_eq!(files, sorted, "扫描结果必须已排序，保证多次运行的输出一致");

        // 隐藏目录下的文档也要被收录（CLI 与 MCP 现在行为一致）。
        let names: Vec<String> = files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"c.md".to_owned()), "隐藏目录应被收录");
        assert!(names.contains(&"b.md".to_owned()));
        assert!(names.contains(&"a.md".to_owned()));
        assert!(
            !names.contains(&"skip.pdf".to_owned()),
            "不支持的扩展名应被排除"
        );
    }

    /// 没有可索引文件时不应报错，但 `found_files` 必须为 false，
    /// 让入口能区分「目录为空」与「索引成功」。
    #[test]
    fn empty_directory_reports_no_files() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("readme.pdf"), "x").unwrap();

        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        let config = config_for(directory.path());
        let outcome = index_path(&mut db, &config, directory.path()).unwrap();

        assert!(!outcome.found_files);
        assert_eq!(outcome.indexed_count(), 0);
        assert_eq!(outcome.unchanged, 0);
    }

    /// 不受支持的单个文件应直接报错。
    #[test]
    fn unsupported_single_file_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("image.png");
        fs::write(&path, "x").unwrap();

        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        let config = config_for(directory.path());
        assert!(index_path(&mut db, &config, &path).is_err());
    }
}
