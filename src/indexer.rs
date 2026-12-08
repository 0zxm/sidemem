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

use crate::{
    chunking::split_text_with_options,
    config::AppConfig,
    db::Database,
    extract::{
        Extracted, Format, MAX_EXTRACT_BYTES, SOURCE_TYPE_EXTRACTED, SOURCE_TYPE_LOCAL, extract,
    },
    openai::OpenAi,
};

/// 本次索引中被跳过的文件：解析成功但没有可用文本（例如扫描件）。
#[derive(Debug)]
pub struct SkippedFile {
    pub path: PathBuf,
    pub reason: String,
}

/// 本次索引中失败的文件：读取或解析出错。
#[derive(Debug)]
pub struct FailedFile {
    pub path: PathBuf,
    pub reason: String,
}

/// 单次索引操作的结果汇总。
#[derive(Debug, Default)]
pub struct IndexOutcome {
    /// 本次真正写入数据库的文档：`(路径, chunk 数)`。
    pub indexed: Vec<(PathBuf, usize)>,
    /// 内容哈希未变化、被跳过的文档数。
    pub unchanged: usize,
    /// 扫描范围内是否存在可索引文件。
    pub found_files: bool,
    /// 解析成功但没有可用文本的文件（扫描件、空白页）。
    pub skipped: Vec<SkippedFile>,
    /// 读取或解析失败的文件。
    pub failed: Vec<FailedFile>,
}

impl IndexOutcome {
    /// 本次实际写入的文档数。
    pub fn indexed_count(&self) -> usize {
        self.indexed.len()
    }

    /// 一行式统计摘要，CLI 与 MCP 共用同一措辞。
    ///
    /// 前半段措辞与历史版本保持一致，脚本可以继续按 `N indexed, M unchanged.` 解析；
    /// 只有真的出现跳过/失败时才追加后缀。
    pub fn summary(&self) -> String {
        let mut summary = format!(
            "{} indexed, {} unchanged.",
            self.indexed_count(),
            self.unchanged
        );
        if !self.skipped.is_empty() {
            summary.push_str(&format!(" {} skipped.", self.skipped.len()));
        }
        if !self.failed.is_empty() {
            summary.push_str(&format!(" {} failed.", self.failed.len()));
        }
        summary
    }
}

/// 判断文件扩展名是否受支持（大小写不敏感）。
pub fn is_supported(path: &Path) -> bool {
    Format::from_path(path).is_some()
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
/// - 内容哈希未变化的文件直接跳过，不消耗 Embedding API，也**不做抽取**
/// - 单个文件：读取/抽取失败或没有可用文本 → 报错（让调用方明确知道）
/// - 目录批量：单个文件失败/无文本 → 记入 `failed` / `skipped` 并继续，
///   一个坏 PDF 不该挡住整批文档
pub fn index_path(db: &mut Database, config: &AppConfig, input: &Path) -> Result<IndexOutcome> {
    let root = input
        .canonicalize()
        .with_context(|| format!("could not access {}", input.display()))?;

    let single_file = root.is_file();
    let files = if single_file {
        if !is_supported(&root) {
            bail!(
                "unsupported file type: {}; supported: {}",
                root.display(),
                Format::supported_extensions()
            );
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
        let format = Format::from_path(&path).expect("collected files passed the format filter");

        // 元数据读取同样要隔离：扫描与索引之间文件被删/权限变化时，
        // 目录模式不应因此中断整批。
        let file_metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                if single_file {
                    return Err(error)
                        .with_context(|| format!("could not read metadata of {}", path.display()));
                }
                outcome.failed.push(FailedFile {
                    path,
                    reason: format!("could not read metadata: {error}"),
                });
                progress.advance();
                continue;
            }
        };

        // 体积保护：PDF 抽取的峰值内存约为文件大小的 40 倍，超限文件直接不读进内存。
        if format.is_extracted() && file_metadata.len() > MAX_EXTRACT_BYTES {
            let reason = format!(
                "file is larger than the {} MiB extraction limit",
                MAX_EXTRACT_BYTES / (1024 * 1024)
            );
            if single_file {
                bail!("{}: {reason}", path.display());
            }
            outcome.skipped.push(SkippedFile { path, reason });
            progress.advance();
            continue;
        }

        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(error) => {
                if single_file {
                    return Err(error)
                        .with_context(|| format!("could not read {}", path.display()));
                }
                outcome.failed.push(FailedFile {
                    path,
                    reason: format!("could not read file: {error}"),
                });
                progress.advance();
                continue;
            }
        };

        // 哈希基于**原始字节**：对合法 UTF-8 的文本文件，这与历史上的
        // 「解码后文本哈希」逐字节相同（存量库不会因此全量重索引），
        // 而对 PDF / Word 来说，未变化的文件连抽取都不用做。
        let hash = format!("{:x}", Sha256::digest(&raw));
        if db.is_unchanged(&path, &hash)? {
            outcome.unchanged += 1;
            progress.advance();
            continue;
        }

        let content = match extract(&path, format, &raw) {
            Ok(Extracted::Text(text)) => text,
            Ok(Extracted::NoText { reason }) => {
                if single_file {
                    bail!("{}: {reason}", path.display());
                }
                outcome.skipped.push(SkippedFile { path, reason });
                progress.advance();
                continue;
            }
            Err(error) => {
                if single_file {
                    return Err(error);
                }
                outcome.failed.push(FailedFile {
                    path,
                    reason: format!("{error:#}"),
                });
                progress.advance();
                continue;
            }
        };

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
        let doc_metadata = serde_json::json!({
            "file_name": path.file_name().and_then(|name| name.to_str()),
            "extension": path.extension().and_then(|ext| ext.to_str()),
            "file_size": file_metadata.len(),
            "format": format.label(),
            "source_type": if format.is_extracted() {
                SOURCE_TYPE_EXTRACTED
            } else {
                SOURCE_TYPE_LOCAL
            },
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
        assert!(is_supported(Path::new("notes.PDF")));
        assert!(is_supported(Path::new("notes.Docx")));
        assert!(is_supported(Path::new("notes.doc")));
        assert!(!is_supported(Path::new("notes.png")));
        assert!(!is_supported(Path::new("notes")));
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
        fs::write(directory.path().join("report.pdf"), "x").unwrap();
        fs::write(directory.path().join("spec.docx"), "x").unwrap();
        fs::write(directory.path().join("legacy.doc"), "x").unwrap();
        fs::write(directory.path().join("skip.png"), "x").unwrap();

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
        assert!(names.contains(&"report.pdf".to_owned()), "PDF 应被收录");
        assert!(names.contains(&"spec.docx".to_owned()), "DOCX 应被收录");
        assert!(names.contains(&"legacy.doc".to_owned()), "DOC 应被收录");
        assert!(
            !names.contains(&"skip.png".to_owned()),
            "不支持的扩展名应被排除"
        );
    }

    /// 没有可索引文件时不应报错，但 `found_files` 必须为 false，
    /// 让入口能区分「目录为空」与「索引成功」。
    #[test]
    fn empty_directory_reports_no_files() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("readme.png"), "x").unwrap();

        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        let config = config_for(directory.path());
        let outcome = index_path(&mut db, &config, directory.path()).unwrap();

        assert!(!outcome.found_files);
        assert_eq!(outcome.indexed_count(), 0);
        assert_eq!(outcome.unchanged, 0);
    }

    /// 不受支持的单个文件应直接报错，且错误信息要列出真正支持的扩展名。
    #[test]
    fn unsupported_single_file_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("image.png");
        fs::write(&path, "x").unwrap();

        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        let config = config_for(directory.path());
        let error = index_path(&mut db, &config, &path).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("unsupported file type"), "{message}");
        assert!(message.contains(".pdf"), "错误信息应列出支持的扩展名: {message}");
    }

    /// 二进制文档的内容哈希必须基于**原始字节**：预先按字节哈希入库后，
    /// 再次索引应判定为未变化，且**不能**因为要判断「变没变」而触发抽取或 Embedding。
    /// （测试配置里没有 API Key：一旦走到 Embedding 就会报错。）
    #[test]
    fn unchanged_binary_document_skips_extraction_and_embedding() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("doc.docx");
        let raw = include_bytes!("../tests/fixtures/basic.docx");
        fs::write(&path, raw).unwrap();

        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        let canonical = path.canonicalize().unwrap();
        let hash = format!("{:x}", Sha256::digest(raw));
        db.upsert_document(
            &canonical,
            &hash,
            &serde_json::json!({}),
            &[],
            &[],
            "test-model",
        )
        .unwrap();

        let config = config_for(directory.path());
        let outcome = index_path(&mut db, &config, &path).unwrap();

        assert_eq!(outcome.unchanged, 1, "{outcome:?}");
        assert_eq!(outcome.indexed_count(), 0);
        assert!(outcome.skipped.is_empty() && outcome.failed.is_empty());
    }

    /// 目录批量索引时，单个损坏文件不能打断其余文件。
    ///
    /// 完好的文件用空 `.md`（0 chunks），这样不需要 Embedding API 也能入库。
    #[test]
    fn directory_index_isolates_failing_files() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("good.md"), "   \n").unwrap();
        fs::write(directory.path().join("broken.pdf"), b"%PDF-1.4\nnot a pdf").unwrap();
        fs::write(directory.path().join("blank.pdf"), include_bytes!("../tests/fixtures/empty.pdf")).unwrap();

        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        let config = config_for(directory.path());
        let outcome = index_path(&mut db, &config, directory.path()).unwrap();

        assert_eq!(outcome.indexed_count(), 1, "完好的文件必须照常入库: {outcome:?}");
        assert_eq!(outcome.failed.len(), 1, "损坏的 PDF 应记为失败: {outcome:?}");
        assert!(outcome.failed[0].path.ends_with("broken.pdf"));
        assert_eq!(outcome.skipped.len(), 1, "空白 PDF 应记为跳过: {outcome:?}");
        assert!(outcome.skipped[0].path.ends_with("blank.pdf"));
        assert_eq!(outcome.summary(), "1 indexed, 0 unchanged. 1 skipped. 1 failed.");
    }

    /// 单文件模式下，抽取失败必须直接报错，不能静默返回空结果。
    #[test]
    fn single_failing_file_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("broken.pdf");
        fs::write(&path, b"%PDF-1.4\nnot a pdf").unwrap();

        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        let config = config_for(directory.path());
        assert!(index_path(&mut db, &config, &path).is_err());
    }

    /// 单文件模式下，没有可用文本（扫描件）同样要报错，而不是入库一个空文档。
    #[test]
    fn single_blank_pdf_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("blank.pdf");
        fs::write(&path, include_bytes!("../tests/fixtures/empty.pdf")).unwrap();

        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        let config = config_for(directory.path());
        let error = index_path(&mut db, &config, &path).unwrap_err();
        assert!(format!("{error:#}").contains("no extractable text"), "{error:#}");
    }

    /// 抽取必须真的产出 chunk：`.docx` 解析成功且切块非空时，索引会走到 Embedding，
    /// 而测试配置里没有 API Key —— 报错信息必须是「缺 Key」而不是「无可抽取文本」。
    /// 这条断言确保抽取链路被真实执行过，而不是被错误分支掩盖。
    #[test]
    fn extraction_feeds_the_chunking_pipeline() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("doc.docx");
        fs::write(&path, include_bytes!("../tests/fixtures/basic.docx")).unwrap();

        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        let config = config_for(directory.path());
        let error = index_path(&mut db, &config, &path).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("EMBEDDING_API_KEY"),
            "应走到 Embedding 才失败（证明已抽出文本并切块），实际: {message}"
        );
    }
}
