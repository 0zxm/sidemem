use std::{env, path::Path, sync::Once};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::chunking::Chunk;

static REGISTER_SQLITE_VEC: Once = Once::new();

type SqliteExtensionInit = unsafe extern "C" fn(
    *mut rusqlite::ffi::sqlite3,
    *mut *const std::os::raw::c_char,
    *const rusqlite::ffi::sqlite3_api_routines,
) -> std::os::raw::c_int;

pub struct Database {
    connection: Connection,
    dimension: Option<usize>,
    embedding_model: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchHit {
    pub path: String,
    pub content: String,
    /// 向量距离（越小越相似）。
    ///
    /// 纯关键词（FTS5）命中的片段没有向量距离，此时为 `None`。
    /// 早期版本这里硬编码 `1.0`，会被当成真实距离展示给用户，属于误导性数据。
    pub distance: Option<f64>,
    pub score: f64,
    #[allow(dead_code)]
    pub doc_metadata: serde_json::Value,
    pub chunk_metadata: serde_json::Value,
}

/// 向量召回与关键词召回的融合权重。
///
/// 默认 0.5/0.5。评测调参时可用环境变量覆盖，避免为每个权重重新编译：
/// `SIDEMEM_HYBRID_VEC_WEIGHT` 与 `SIDEMEM_HYBRID_FTS_WEIGHT`（非负有限数）。
#[derive(Debug, Clone, Copy)]
struct HybridWeights {
    vector: f64,
    fts: f64,
}

impl Default for HybridWeights {
    fn default() -> Self {
        Self {
            vector: 0.5,
            fts: 0.5,
        }
    }
}

impl HybridWeights {
    fn from_env() -> Self {
        let mut weights = Self::default();
        if let Some(value) = env_weight("SIDEMEM_HYBRID_VEC_WEIGHT") {
            weights.vector = value;
        }
        if let Some(value) = env_weight("SIDEMEM_HYBRID_FTS_WEIGHT") {
            weights.fts = value;
        }
        // 两个都为 0 会让分数永远为 0、排序退化为哈希序，退回默认值。
        if weights.vector == 0.0 && weights.fts == 0.0 {
            Self::default()
        } else {
            weights
        }
    }
}

fn env_weight(key: &str) -> Option<f64> {
    env::var(key)
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        REGISTER_SQLITE_VEC.call_once(|| unsafe {
            let extension: SqliteExtensionInit =
                std::mem::transmute::<*const (), SqliteExtensionInit>(
                    sqlite_vec::sqlite3_vec_init as *const (),
                );
            rusqlite::ffi::sqlite3_auto_extension(Some(extension));
        });

        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        let connection =
            Connection::open(path).with_context(|| format!("could not open {}", path.display()))?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.execute_batch(
            r#"CREATE TABLE IF NOT EXISTS metadata (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS documents (
                 id INTEGER PRIMARY KEY,
                 path TEXT NOT NULL UNIQUE,
                 content_hash TEXT NOT NULL,
                 metadata TEXT NOT NULL DEFAULT '{}',
                 updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );
             CREATE TABLE IF NOT EXISTS chunks (
                 id INTEGER PRIMARY KEY,
                 document_id INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
                 chunk_index INTEGER NOT NULL DEFAULT 0,
                 content TEXT NOT NULL,
                 metadata TEXT NOT NULL DEFAULT '{}'
             );
             CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
                 content,
                 tokenize = 'unicode61'
             );"#,
        )?;

        // 兼容已有旧数据库结构迁移
        migrate_schema_if_needed(&connection)?;

        let dimension = metadata_value(&connection, "embedding_dimension")?
            .map(|value| value.parse::<usize>())
            .transpose()
            .context("invalid embedding_dimension in database metadata")?;
        let embedding_model = metadata_value(&connection, "embedding_model")?;
        if let Some(dimension) = dimension {
            create_vector_table(&connection, dimension)?;
        }

        Ok(Self {
            connection,
            dimension,
            embedding_model,
        })
    }

    pub fn is_unchanged(&self, path: &Path, hash: &str) -> Result<bool> {
        let existing: Option<String> = self
            .connection
            .query_row(
                "SELECT content_hash FROM documents WHERE path = ?1",
                [path.to_string_lossy().as_ref()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(existing.as_deref() == Some(hash))
    }

    pub fn upsert_document(
        &mut self,
        path: &Path,
        hash: &str,
        doc_metadata: &serde_json::Value,
        chunks: &[Chunk],
        vectors: &[Vec<f32>],
        model: &str,
    ) -> Result<()> {
        if chunks.len() != vectors.len() {
            bail!("internal error: chunk and embedding counts differ");
        }
        if let Some(vector) = vectors.first() {
            if vector.is_empty() {
                bail!("embedding API returned an empty vector");
            }
            if vectors
                .iter()
                .any(|embedding| embedding.len() != vector.len())
            {
                bail!("embedding API returned vectors with inconsistent dimensions");
            }
            self.ensure_vector_table(vector.len(), model)?;
        }

        let transaction = self.connection.transaction()?;
        let path_str = path.to_string_lossy().into_owned();
        let doc_metadata_str = doc_metadata.to_string();

        let existing_id: Option<i64> = transaction
            .query_row(
                "SELECT id FROM documents WHERE path = ?1",
                [&path_str],
                |row| row.get(0),
            )
            .optional()?;

        let document_id = if let Some(id) = existing_id {
            let mut statement =
                transaction.prepare("SELECT id FROM chunks WHERE document_id = ?1")?;
            let chunk_ids = statement
                .query_map([id], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(statement);
            let has_vec = has_vector_table(&transaction)?;
            for chunk_id in chunk_ids {
                if has_vec {
                    transaction.execute("DELETE FROM vec_items WHERE rowid = ?1", [chunk_id])?;
                }
                transaction.execute("DELETE FROM chunks_fts WHERE rowid = ?1", [chunk_id])?;
            }
            transaction.execute("DELETE FROM chunks WHERE document_id = ?1", [id])?;
            transaction.execute(
                "UPDATE documents SET content_hash = ?1, metadata = ?2, updated_at = CURRENT_TIMESTAMP WHERE id = ?3",
                params![hash, doc_metadata_str, id],
            )?;
            id
        } else {
            transaction.execute(
                "INSERT INTO documents(path, content_hash, metadata) VALUES (?1, ?2, ?3)",
                params![path_str, hash, doc_metadata_str],
            )?;
            transaction.last_insert_rowid()
        };

        let chunk_count = chunks.len();
        if chunk_count > 0 {
            let mut insert_chunk = transaction.prepare(
                "INSERT INTO chunks(document_id, chunk_index, content, metadata) VALUES (?1, ?2, ?3, ?4)",
            )?;
            let mut insert_fts =
                transaction.prepare("INSERT INTO chunks_fts(rowid, content) VALUES (?1, ?2)")?;
            let mut insert_vec = if has_vector_table(&transaction)? {
                Some(
                    transaction
                        .prepare("INSERT INTO vec_items(rowid, embedding) VALUES (?1, ?2)")?,
                )
            } else {
                None
            };

            for (chunk, vector) in chunks.iter().zip(vectors) {
                insert_chunk.execute(params![
                    document_id,
                    chunk.chunk_index as i64,
                    chunk.content,
                    chunk.metadata.to_string(),
                ])?;
                let chunk_id = transaction.last_insert_rowid();
                if let Some(statement) = insert_vec.as_mut() {
                    statement.execute(params![chunk_id, encode_vector(vector)])?;
                }
                // 写入侧分词：把中文切成以空格分隔的词，供 unicode61 建立索引。
                // 查询侧必须用同一个分词器处理后才能命中。
                insert_fts.execute(params![chunk_id, crate::tokenizer::segment(&chunk.content)])?;
            }
        }

        transaction.commit()?;
        Ok(())
    }

    pub fn remove_document(&mut self, path: &Path) -> Result<bool> {
        let transaction = self.connection.transaction()?;
        let document_id: Option<i64> = transaction
            .query_row(
                "SELECT id FROM documents WHERE path = ?1",
                [path.to_string_lossy().as_ref()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(document_id) = document_id else {
            transaction.rollback()?;
            return Ok(false);
        };

        let mut statement = transaction.prepare("SELECT id FROM chunks WHERE document_id = ?1")?;
        let chunk_ids = statement
            .query_map([document_id], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let has_vec = has_vector_table(&transaction)?;
        for chunk_id in chunk_ids {
            if has_vec {
                transaction.execute("DELETE FROM vec_items WHERE rowid = ?1", [chunk_id])?;
            }
            transaction.execute("DELETE FROM chunks_fts WHERE rowid = ?1", [chunk_id])?;
        }
        transaction.execute("DELETE FROM documents WHERE id = ?1", [document_id])?;
        transaction.commit()?;
        Ok(true)
    }

    pub fn list_documents(&self) -> Result<Vec<(String, usize)>> {
        let mut statement = self.connection.prepare(
            "SELECT d.path, COUNT(c.id)
             FROM documents d LEFT JOIN chunks c ON c.document_id = d.id
             GROUP BY d.id ORDER BY d.path",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, usize>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 指定路径是否已经建立索引。
    ///
    /// Web 端「预览 / 用默认程序打开」用它做准入校验：只放行索引里出现过的
    /// 绝对路径，避免这些接口退化成任意本地文件读取或任意程序启动。
    pub fn has_document(&self, path: &Path) -> Result<bool> {
        let exists: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM documents WHERE path = ?1)",
            [path.to_string_lossy().as_ref()],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    /// 纯向量检索（向后兼容）
    #[allow(dead_code)]
    pub fn search(&self, query_vector: &[f32], limit: usize) -> Result<Vec<SearchHit>> {
        self.search_hybrid("", query_vector, limit)
    }

    /// 混合检索（向量相似度 + FTS5 全文搜索，按归一化分数加权融合）。
    ///
    /// 权重读取环境变量；需要显式指定权重的场景（测试、评测）用
    /// `search_hybrid_with_weights`。
    pub fn search_hybrid(
        &self,
        query_text: &str,
        query_vector: &[f32],
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        self.search_hybrid_with_weights(query_text, query_vector, limit, HybridWeights::from_env())
    }

    fn search_hybrid_with_weights(
        &self,
        query_text: &str,
        query_vector: &[f32],
        limit: usize,
        weights: HybridWeights,
    ) -> Result<Vec<SearchHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if query_vector.is_empty() {
            bail!("query embedding is empty");
        }
        if let Some(dimension) = self.dimension {
            if query_vector.len() != dimension {
                bail!(
                    "query embedding has {} dimensions, but this database uses {dimension}; check EMBEDDING_MODEL and EMBEDDING_DIMENSIONS",
                    query_vector.len()
                );
            }
        } else {
            return Ok(Vec::new());
        }

        struct Candidate {
            chunk_id: i64,
            path: String,
            content: String,
            distance: Option<f64>,
            /// FTS5 的 BM25 原始分数（越负越好）；纯向量召回为 `None`。
            fts_score: Option<f64>,
            doc_metadata: serde_json::Value,
            chunk_metadata: serde_json::Value,
        }

        let mut candidates: std::collections::HashMap<i64, Candidate> =
            std::collections::HashMap::new();

        let candidate_k = (limit * 2).max(10) as i64;

        // 1. 向量相似度召回
        let mut vec_stmt = self.connection.prepare(
            "SELECT c.id, d.path, c.content, v.distance, d.metadata, c.metadata
             FROM vec_items v
             JOIN chunks c ON c.id = v.rowid
             JOIN documents d ON d.id = c.document_id
             WHERE v.embedding MATCH ?1 AND k = ?2
             ORDER BY v.distance
             LIMIT ?2",
        )?;

        let vec_rows =
            vec_stmt.query_map(params![encode_vector(query_vector), candidate_k], |row| {
                let chunk_id: i64 = row.get(0)?;
                let path: String = row.get(1)?;
                let content: String = row.get(2)?;
                let distance: f64 = row.get(3)?;
                let doc_meta_raw: String = row.get(4)?;
                let chunk_meta_raw: String = row.get(5)?;
                Ok((
                    chunk_id,
                    path,
                    content,
                    distance,
                    doc_meta_raw,
                    chunk_meta_raw,
                ))
            })?;

        for row in vec_rows {
            let (chunk_id, path, content, distance, doc_meta_raw, chunk_meta_raw) = row?;
            let doc_meta = serde_json::from_str(&doc_meta_raw).unwrap_or(serde_json::Value::Null);
            let chunk_meta =
                serde_json::from_str(&chunk_meta_raw).unwrap_or(serde_json::Value::Null);
            candidates.insert(
                chunk_id,
                Candidate {
                    chunk_id,
                    path,
                    content,
                    distance: Some(distance),
                    fts_score: None,
                    doc_metadata: doc_meta,
                    chunk_metadata: chunk_meta,
                },
            );
        }

        // 2. FTS5 全文关键词检索召回（如查询文本非空）
        let fts_query = sanitize_fts5_query(query_text);
        if !fts_query.is_empty()
            && let Ok(mut fts_stmt) = self.connection.prepare(
                "SELECT c.id, d.path, c.content, bm25(chunks_fts), d.metadata, c.metadata
                 FROM chunks_fts
                 JOIN chunks c ON c.id = chunks_fts.rowid
                 JOIN documents d ON d.id = c.document_id
                 WHERE chunks_fts MATCH ?1
                 ORDER BY rank
                 LIMIT ?2",
            )
            && let Ok(fts_rows) = fts_stmt.query_map(params![fts_query, candidate_k], |row| {
                let chunk_id: i64 = row.get(0)?;
                let path: String = row.get(1)?;
                let content: String = row.get(2)?;
                let bm25_score: f64 = row.get(3)?;
                let doc_meta_raw: String = row.get(4)?;
                let chunk_meta_raw: String = row.get(5)?;
                Ok((
                    chunk_id,
                    path,
                    content,
                    bm25_score,
                    doc_meta_raw,
                    chunk_meta_raw,
                ))
            })
        {
            for row in fts_rows {
                if let Ok((chunk_id, path, content, bm25_score, doc_meta_raw, chunk_meta_raw)) = row
                {
                    if let Some(existing) = candidates.get_mut(&chunk_id) {
                        existing.fts_score = Some(bm25_score);
                    } else {
                        let doc_meta =
                            serde_json::from_str(&doc_meta_raw).unwrap_or(serde_json::Value::Null);
                        let chunk_meta = serde_json::from_str(&chunk_meta_raw)
                            .unwrap_or(serde_json::Value::Null);
                        candidates.insert(
                            chunk_id,
                            Candidate {
                                chunk_id,
                                path,
                                content,
                                // 纯关键词命中没有向量距离，留空而不是伪造一个 1.0。
                                distance: None,
                                fts_score: Some(bm25_score),
                                doc_metadata: doc_meta,
                                chunk_metadata: chunk_meta,
                            },
                        );
                    }
                }
            }
        }

        // 3. 分数融合：向量距离转相似度，BM25 以本批次最优值为基准归一化。
        //
        // 向量用 1/(1+distance)：L2 距离没有上界，这个映射单调且有界；
        // BM25 是负数（越负越相关），除以最负值后落在 (0, 1]。
        // 最后按实际参与的两路权重和归一化，保证 score 落在 [0, 1]。
        let best_fts = candidates
            .values()
            .filter_map(|candidate| candidate.fts_score)
            .fold(f64::INFINITY, f64::min);
        let has_fts = best_fts.is_finite() && best_fts < 0.0;
        let has_vector = candidates
            .values()
            .any(|candidate| candidate.distance.is_some());
        let total_weight = weights.vector * if has_vector { 1.0 } else { 0.0 }
            + weights.fts * if has_fts { 1.0 } else { 0.0 };
        let total_weight = if total_weight > 0.0 {
            total_weight
        } else {
            1.0
        };

        let mut hit_list: Vec<(f64, Candidate)> = candidates
            .into_values()
            .map(|candidate| {
                let vector_similarity = candidate
                    .distance
                    .map(|distance| 1.0 / (1.0 + distance.max(0.0)))
                    .unwrap_or(0.0);
                let fts_strength = candidate
                    .fts_score
                    .filter(|_| has_fts)
                    .map(|score| (score / best_fts).clamp(0.0, 1.0))
                    .unwrap_or(0.0);
                let score = (weights.vector * vector_similarity + weights.fts * fts_strength)
                    / total_weight;
                (score, candidate)
            })
            .collect();

        // 按融合分数由高到低排序。
        //
        // 同分时的规则必须确定：HashMap 的遍历顺序不稳定，若只比分数，
        // 同一查询的多条结果顺序会漂移。这里让关键词命中的片段优先
        // （精确词命中比同分的纯语义命中更可解释），再按 chunk_id 兜底。
        hit_list.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.1.fts_score.is_some().cmp(&a.1.fts_score.is_some()))
                .then_with(|| a.1.chunk_id.cmp(&b.1.chunk_id))
        });
        hit_list.truncate(limit);

        Ok(hit_list
            .into_iter()
            .map(|(score, candidate)| SearchHit {
                path: candidate.path,
                content: candidate.content,
                distance: candidate.distance,
                score,
                doc_metadata: candidate.doc_metadata,
                chunk_metadata: candidate.chunk_metadata,
            })
            .collect())
    }

    pub fn validate_embedding_model(&self, model: &str) -> Result<()> {
        if let Some(existing) = self.embedding_model.as_deref()
            && existing != model
        {
            bail!(
                "database uses embedding model {existing:?}, not {model:?}; use a fresh database to change models"
            );
        }
        Ok(())
    }

    fn ensure_vector_table(&mut self, dimension: usize, model: &str) -> Result<()> {
        self.validate_embedding_model(model)?;
        if let Some(existing_dimension) = self.dimension
            && existing_dimension != dimension
        {
            bail!(
                "database uses {existing_dimension}-dimension vectors, but received {dimension}; use a fresh database to change embedding models"
            );
        }
        if self.dimension.is_none() {
            create_vector_table(&self.connection, dimension)?;
            set_metadata(
                &self.connection,
                "embedding_dimension",
                &dimension.to_string(),
            )?;
            self.dimension = Some(dimension);
        }
        if self.embedding_model.is_none() {
            set_metadata(&self.connection, "embedding_model", model)?;
            self.embedding_model = Some(model.to_owned());
        }
        Ok(())
    }
}

fn migrate_schema_if_needed(connection: &Connection) -> Result<()> {
    let mut stmt = connection.prepare("PRAGMA table_info(documents)")?;
    let doc_cols = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    drop(stmt);

    if !doc_cols.iter().any(|name| name == "metadata") {
        connection.execute_batch(
            "ALTER TABLE documents ADD COLUMN metadata TEXT NOT NULL DEFAULT '{}';",
        )?;
    }

    let mut stmt = connection.prepare("PRAGMA table_info(chunks)")?;
    let chunk_cols = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    drop(stmt);

    if !chunk_cols.iter().any(|name| name == "chunk_index") {
        connection.execute_batch(
            "ALTER TABLE chunks ADD COLUMN chunk_index INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    if !chunk_cols.iter().any(|name| name == "metadata") {
        connection
            .execute_batch("ALTER TABLE chunks ADD COLUMN metadata TEXT NOT NULL DEFAULT '{}';")?;
    }

    backfill_fts(connection)?;

    Ok(())
}

/// 确保 FTS 索引与 `chunks` 表一致，并使用**分词后的文本**。
///
/// 两种需要修复的情况：
/// 1. 缺少 FTS 记录（旧库升级）
/// 2. FTS 里存的是未分词的原文（分词器上线前的旧库）
///
/// 判据：对同一 chunk，若 FTS 内容与其原文一致，说明尚未分词，需要重建。
/// 用 `fts_meta` 记录分词版本，避免对已处理的库反复全量重建。
fn backfill_fts(connection: &Connection) -> Result<()> {
    const TOKENIZER_VERSION: &str = "jieba-1";

    let current = metadata_value(connection, "fts_tokenizer")?;
    if current.as_deref() == Some(TOKENIZER_VERSION) {
        return Ok(());
    }

    let transaction = connection.unchecked_transaction()?;
    transaction.execute("DELETE FROM chunks_fts", [])?;

    let chunks: Vec<(i64, String)> = {
        let mut statement = transaction.prepare("SELECT id, content FROM chunks")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    {
        let mut insert =
            transaction.prepare("INSERT INTO chunks_fts(rowid, content) VALUES (?1, ?2)")?;
        for (id, content) in &chunks {
            insert.execute(params![id, crate::tokenizer::segment(content)])?;
        }
    }

    set_metadata(&transaction, "fts_tokenizer", TOKENIZER_VERSION)?;
    transaction.commit()?;
    Ok(())
}

fn has_vector_table(connection: &Connection) -> Result<bool> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'vec_items')",
        [],
        |row| row.get(0),
    )?;
    Ok(exists)
}

/// 单块向量的目标字节数：约 1 MB。
///
/// sqlite-vec 按块预分配空间，默认 `chunk_size = 1024`。在高维模型下这会让
/// 单块非常庞大（4096 维时 1024 × 16 KB = 16 MB），即使库里只有几条向量
/// 也要占满一个块。按维度反算块大小后，单块稳定在 1 MB 左右。
const TARGET_BLOCK_BYTES: usize = 1024 * 1024;

/// 计算适合当前维度的 `chunk_size`。
///
/// 约束来自 sqlite-vec 本身：
/// - 必须是 8 的倍数，否则建表报 `chunk_size must be divisible by 8`
/// - 必须为正数
/// - 上限保持默认的 1024，避免单个高维块过大
///
/// 结果对同一维度是确定值，便于测试与排障。
fn vector_chunk_size(dimension: usize) -> usize {
    const MIN_CHUNK: usize = 8;
    const MAX_CHUNK: usize = 1024;

    let bytes_per_vector = dimension.saturating_mul(4);
    if bytes_per_vector == 0 {
        return MIN_CHUNK;
    }

    let raw = TARGET_BLOCK_BYTES / bytes_per_vector;
    let clamped = raw.clamp(MIN_CHUNK, MAX_CHUNK);
    // 向下取整到 8 的倍数，保证满足 sqlite-vec 的约束。
    (clamped / 8 * 8).max(MIN_CHUNK)
}

fn create_vector_table(connection: &Connection, dimension: usize) -> Result<()> {
    if dimension == 0 {
        bail!("embedding dimension must be greater than zero");
    }
    let chunk_size = vector_chunk_size(dimension);
    connection.execute_batch(&format!(
        "CREATE VIRTUAL TABLE IF NOT EXISTS vec_items \
         USING vec0(embedding float[{dimension}], chunk_size={chunk_size});"
    ))?;
    Ok(())
}

fn metadata_value(connection: &Connection, key: &str) -> Result<Option<String>> {
    Ok(connection
        .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?)
}

fn set_metadata(connection: &Connection, key: &str, value: &str) -> Result<()> {
    connection.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn encode_vector(vector: &[f32]) -> Vec<u8> {
    vector
        .iter()
        .flat_map(|value| value.to_ne_bytes())
        .collect()
}

fn sanitize_fts5_query(query: &str) -> String {
    // 用与写入侧相同的分词器切词，否则中文词永远对不上索引。
    let tokens: Vec<String> = crate::tokenizer::segment_words(query)
        .into_iter()
        .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
        .collect();

    if tokens.is_empty() {
        String::new()
    } else {
        tokens.join(" OR ")
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn documents_can_be_indexed_searched_updated_and_removed() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("test.db");
        let file_path = directory.path().join("note.md");
        let mut db = Database::open(&db_path).unwrap();
        let path = Path::new(&file_path);
        let chunks = vec![Chunk::new("local knowledge", 0, 1, 1)];
        let vectors = vec![vec![1.0, 0.0, 0.0]];

        db.upsert_document(
            path,
            "hash-1",
            &serde_json::json!({"file_type": "md"}),
            &chunks,
            &vectors,
            "test-model",
        )
        .unwrap();
        assert!(!db.is_unchanged(path, "different").unwrap());
        assert!(db.is_unchanged(path, "hash-1").unwrap());
        let hits = db.search(&[1.0, 0.0, 0.0], 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].content, "local knowledge");
        assert_eq!(hits[0].doc_metadata["file_type"], "md");
        assert_eq!(hits[0].chunk_metadata["start_line"], 1);

        db.upsert_document(
            path,
            "hash-2",
            &serde_json::json!({"file_type": "md"}),
            &[Chunk::new("updated note", 0, 1, 1)],
            &[vec![0.0, 1.0, 0.0]],
            "test-model",
        )
        .unwrap();
        assert_eq!(db.search(&[1.0, 0.0, 0.0], 5).unwrap().len(), 1);
        assert_eq!(db.list_documents().unwrap()[0].1, 1);
        assert!(db.remove_document(path).unwrap());
        assert!(!db.remove_document(path).unwrap());
        assert!(db.search(&[1.0, 0.0, 0.0], 5).unwrap().is_empty());
    }

    #[test]
    fn database_rejects_mixed_embedding_models() {
        let directory = tempfile::tempdir().unwrap();
        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        db.upsert_document(
            Path::new("/tmp/a.md"),
            "hash",
            &serde_json::json!({}),
            &[Chunk::new("a", 0, 1, 1)],
            &[vec![1.0, 0.0]],
            "model-a",
        )
        .unwrap();
        assert!(db.validate_embedding_model("model-b").is_err());
        let result = db.upsert_document(
            Path::new("/tmp/b.md"),
            "hash",
            &serde_json::json!({}),
            &[Chunk::new("b", 0, 1, 1)],
            &[vec![0.0, 1.0]],
            "model-b",
        );
        assert!(result.is_err());
    }

    #[test]
    fn empty_documents_can_be_indexed_before_vector_table_exists() {
        let directory = tempfile::tempdir().unwrap();
        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        let path = Path::new("/tmp/empty.md");

        // 首次建库时向量表尚不存在，0 chunk 文档也应能正常写入与删除。
        db.upsert_document(path, "hash", &serde_json::json!({}), &[], &[], "")
            .unwrap();
        assert_eq!(
            db.list_documents().unwrap(),
            vec![(path.to_string_lossy().into_owned(), 0)]
        );
        assert!(db.remove_document(path).unwrap());
    }

    #[test]
    fn vectors_persist_after_reopening_the_database() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("test.db");
        {
            let mut db = Database::open(&db_path).unwrap();
            db.upsert_document(
                Path::new("/tmp/persistent.md"),
                "hash",
                &serde_json::json!({}),
                &[Chunk::new("persistent content", 0, 1, 1)],
                &[vec![0.25, 0.75]],
                "test-model",
            )
            .unwrap();
        }

        let db = Database::open(&db_path).unwrap();
        let hits = db.search(&[0.25, 0.75], 1).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].content, "persistent content");
    }

    /// 中文查询必须能命中 FTS：这是引入 jieba 分词的核心目标。
    #[test]
    fn chinese_keywords_are_matchable_in_fts() {
        let directory = tempfile::tempdir().unwrap();
        let mut db = Database::open(&directory.path().join("cn.db")).unwrap();
        let chunks = vec![
            Chunk::new("先执行 add 命令索引文档，再执行 search 检索", 0, 1, 2),
            Chunk::new("向量维度由首次写入的嵌入模型决定", 1, 3, 4),
        ];
        let vectors = vec![vec![1.0, 0.0], vec![0.0, 1.0]];
        db.upsert_document(
            Path::new("/tmp/cn.md"),
            "hash",
            &serde_json::json!({}),
            &chunks,
            &vectors,
            "test-model",
        )
        .unwrap();

        // 中文二字词，unicode61 时代命中 0
        let fts_hits: i64 = db
            .connection
            .query_row(
                "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH ?1",
                ["\"索引\""],
                |row| row.get(0),
            )
            .unwrap();
        assert!(fts_hits > 0, "「索引」应在分词后命中 FTS");

        let fts_hits: i64 = db
            .connection
            .query_row(
                "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH ?1",
                ["\"文档\""],
                |row| row.get(0),
            )
            .unwrap();
        assert!(fts_hits > 0, "「文档」应在分词后命中 FTS");
    }

    /// 旧库的 FTS 保存的是未分词原文，升级后应自动重建并使用分词结果。
    #[test]
    fn legacy_unsegmented_fts_is_rebuilt_on_open() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("legacy.db");

        {
            let mut db = Database::open(&db_path).unwrap();
            db.upsert_document(
                Path::new("/tmp/legacy.md"),
                "hash",
                &serde_json::json!({}),
                &[Chunk::new("命令索引文档", 0, 1, 1)],
                &[vec![1.0, 0.0]],
                "test-model",
            )
            .unwrap();

            // 模拟旧版本行为：FTS 存原文、且无分词版本标记。
            db.connection.execute("DELETE FROM chunks_fts", []).unwrap();
            db.connection
                .execute(
                    "INSERT INTO chunks_fts(rowid, content) SELECT id, content FROM chunks",
                    [],
                )
                .unwrap();
            db.connection
                .execute("DELETE FROM metadata WHERE key = 'fts_tokenizer'", [])
                .unwrap();

            // 未分词时「索引」命中 0
            let before: i64 = db
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH ?1",
                    ["\"索引\""],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(before, 0, "前置条件：未分词状态下不应命中");
        }

        // 重新打开触发回填
        let db = Database::open(&db_path).unwrap();
        let after: i64 = db
            .connection
            .query_row(
                "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH ?1",
                ["\"索引\""],
                |row| row.get(0),
            )
            .unwrap();
        assert!(after > 0, "重新打开后应自动分词并命中");
    }

    /// chunk_size 必须满足 sqlite-vec 的约束：正数且为 8 的倍数。
    #[test]
    fn chunk_size_is_multiple_of_eight() {
        for dimension in [1, 8, 128, 384, 768, 1024, 1536, 3072, 4096, 8192, 16384] {
            let chunk = vector_chunk_size(dimension);
            assert!(chunk > 0, "{dimension} 维应得到正数");
            assert_eq!(chunk % 8, 0, "{dimension} 维 -> {chunk} 不是 8 的倍数");
            assert!(chunk <= 1024, "{dimension} 维 -> {chunk} 超过上限 1024");
        }
    }

    /// 单块大小应接近 1 MB，且在高维下也成立。
    #[test]
    fn block_size_stays_near_one_megabyte() {
        for dimension in [768, 1024, 1536, 3072, 4096, 8192] {
            let chunk = vector_chunk_size(dimension);
            let block = chunk * dimension * 4;
            let mb = block as f64 / 1_048_576.0;
            assert!(
                (0.5..=1.1).contains(&mb),
                "{dimension} 维单块 {mb:.2} MB，偏离 1 MB 目标"
            );
        }
    }

    /// 默认 1024 条会让 4096 维单块达到 16 MB；改动后应显著变小。
    #[test]
    fn high_dimension_block_is_far_smaller_than_default() {
        let dimension = 4096;
        let old = 1024 * dimension * 4; // 默认 chunk_size=1024
        let new = vector_chunk_size(dimension) * dimension * 4;
        assert!(
            new * 8 < old,
            "4096 维新单块应远小于默认值：new={new} old={old}"
        );
    }

    /// 建表语句应真的写入 chunk_size 参数。
    #[test]
    fn create_table_records_chunk_size() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::open(&directory.path().join("t.db")).unwrap();
        create_vector_table(&db.connection, 4096).unwrap();

        let sql: String = db
            .connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'vec_items'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            sql.contains("chunk_size="),
            "建表语句应包含 chunk_size：{sql}"
        );
        assert!(
            sql.contains(&format!("chunk_size={}", vector_chunk_size(4096))),
            "chunk_size 应与计算结果一致：{sql}"
        );
    }

    /// 块大小只影响存储布局，不应改变检索结果。
    #[test]
    fn search_results_are_independent_of_chunk_size() {
        let results: Vec<Vec<(String, Option<f64>)>> = [8usize, 64, 1024]
            .into_iter()
            .map(|chunk_size| {
                let directory = tempfile::tempdir().unwrap();
                let mut db = Database::open(&directory.path().join("t.db")).unwrap();

                // 手动按指定 chunk_size 建表，绕过自适应逻辑。
                db.connection
                    .execute_batch(&format!(
                        "CREATE VIRTUAL TABLE IF NOT EXISTS vec_items \
                         USING vec0(embedding float[4], chunk_size={chunk_size});"
                    ))
                    .unwrap();
                db.dimension = Some(4);

                let chunks: Vec<Chunk> = (0..10)
                    .map(|i| Chunk::new(format!("内容 {i}"), i, i + 1, i + 1))
                    .collect();
                let vectors: Vec<Vec<f32>> = (0..10)
                    .map(|i| {
                        let base = i as f32;
                        vec![base, 1.0, 0.5, 0.25]
                    })
                    .collect();
                db.upsert_document(
                    Path::new("/tmp/x.md"),
                    "hash",
                    &serde_json::json!({}),
                    &chunks,
                    &vectors,
                    "m",
                )
                .unwrap();

                db.search(&[0.0, 1.0, 0.5, 0.25], 5)
                    .unwrap()
                    .into_iter()
                    .map(|hit| (hit.content, hit.distance))
                    .collect()
            })
            .collect();

        for pair in results.windows(2) {
            assert_eq!(
                pair[0].len(),
                pair[1].len(),
                "不同 chunk_size 下命中数应一致"
            );
            for (a, b) in pair[0].iter().zip(pair[1].iter()) {
                assert_eq!(a.0, b.0, "命中内容顺序应一致");
                match (a.1, b.1) {
                    (Some(x), Some(y)) => {
                        assert!((x - y).abs() < 1e-6, "distance 应一致：{x} vs {y}")
                    }
                    (None, None) => {}
                    other => panic!("distance 的可空性应一致：{other:?}"),
                }
            }
        }
    }

    #[test]
    fn hybrid_search_boosts_fts_exact_matches() {
        let directory = tempfile::tempdir().unwrap();
        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        let chunks = vec![
            Chunk::new("Rust SQLite 数据库存储架构", 0, 1, 2),
            Chunk::new("Python 机器学习大模型算法", 1, 3, 4),
        ];
        let vectors = vec![vec![1.0, 0.0], vec![0.0, 1.0]];
        db.upsert_document(
            Path::new("/tmp/doc.md"),
            "hash",
            &serde_json::json!({}),
            &chunks,
            &vectors,
            "test-model",
        )
        .unwrap();

        // 即使向量靠近 Python，如果关键词是 SQLite，通过 hybrid 搜索会匹配并提升排名
        let hits = db
            .search_hybrid_with_weights("SQLite", &[0.1, 0.9], 2, HybridWeights::default())
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits[0].content.contains("SQLite"));
    }

    /// 融合权重应能在两路召回之间切换排序，且归一化后分数落在 [0, 1]。
    #[test]
    fn fusion_weights_switch_between_vector_and_keyword_hits() {
        let directory = tempfile::tempdir().unwrap();
        let mut db = Database::open(&directory.path().join("test.db")).unwrap();
        let chunks = vec![
            Chunk::new("alpha keyword", 0, 1, 1),
            Chunk::new("beta other", 1, 2, 2),
        ];
        // alpha 在向量上离查询很远但命中关键词；beta 相反。
        let vectors = vec![vec![1.0, 0.0], vec![0.0, 1.0]];
        db.upsert_document(
            Path::new("/tmp/doc.md"),
            "hash",
            &serde_json::json!({}),
            &chunks,
            &vectors,
            "test-model",
        )
        .unwrap();

        let query = "alpha";
        let query_vector = [0.0, 1.0];

        let by_vector = db
            .search_hybrid_with_weights(
                query,
                &query_vector,
                2,
                HybridWeights {
                    vector: 1.0,
                    fts: 0.0,
                },
            )
            .unwrap();
        assert!(
            by_vector[0].content.contains("beta"),
            "纯向量权重下应由向量最近的 beta 排第一"
        );

        let by_fts = db
            .search_hybrid_with_weights(
                query,
                &query_vector,
                2,
                HybridWeights {
                    vector: 0.0,
                    fts: 1.0,
                },
            )
            .unwrap();
        assert!(
            by_fts[0].content.contains("alpha"),
            "纯关键词权重下应由关键词命中的 alpha 排第一"
        );

        let balanced = db
            .search_hybrid_with_weights(query, &query_vector, 2, HybridWeights::default())
            .unwrap();
        assert!(
            balanced[0].content.contains("alpha"),
            "默认权重下两路都命中的 alpha 应排第一"
        );
        assert!(
            balanced.iter().all(|hit| (0.0..=1.0).contains(&hit.score)),
            "归一化后的分数应落在 [0, 1]：{:?}",
            balanced.iter().map(|hit| hit.score).collect::<Vec<_>>()
        );
    }

    /// 纯关键词命中的片段没有向量距离，`distance` 必须是 `None`。
    ///
    /// 早期版本硬编码 `1.0`，会被 CLI 打印成看似真实的向量距离。
    #[test]
    fn fts_only_hits_have_no_vector_distance() {
        let directory = tempfile::tempdir().unwrap();
        let mut db = Database::open(&directory.path().join("test.db")).unwrap();

        // 关键构造：目标片段在**向量**上离查询最远，因此不会进入向量召回的
        // top-k（candidate_k = max(limit * 2, 10)）；它只能靠 FTS 关键词进来。
        // 若候选片段太少，两者都会进入向量召回，就测不到「纯关键词命中」这条路。
        let mut chunks = vec![Chunk::new("retry policy details", 0, 1, 1)];
        let mut vectors = vec![vec![0.0, 1.0]];
        for index in 1..=12 {
            chunks.push(Chunk::new(
                format!("unrelated filler chunk {index}"),
                index,
                index + 1,
                index + 1,
            ));
            vectors.push(vec![1.0, 0.0]);
        }

        db.upsert_document(
            Path::new("/tmp/doc.md"),
            "hash",
            &serde_json::json!({}),
            &chunks,
            &vectors,
            "test-model",
        )
        .unwrap();

        // limit = 5 → candidate_k = 10，12 个 filler 占满向量召回的 10 个名额，
        // 第 0 个 chunk 只能通过 FTS 关键词召回进入候选池（rank 0，排进前 5）。
        let hits = db
            .search_hybrid_with_weights("retry", &[1.0, 0.0], 5, HybridWeights::default())
            .unwrap();

        let fts_only = hits
            .iter()
            .find(|hit| hit.content.contains("retry"))
            .expect("关键词命中的片段应出现在结果中");
        assert!(fts_only.distance.is_none(), "纯关键词命中不应伪造向量距离");

        // 被向量召回的片段仍然带有真实距离。
        assert!(
            hits.iter().any(|hit| hit.distance.is_some()),
            "向量召回的片段应带有真实距离"
        );
    }
}
