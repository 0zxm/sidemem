use std::{path::Path, sync::Once};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

// 静态全局原语，Once用于确保某个初始化操作只执行一次，通常用于线程安全的全局初始化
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

#[derive(Debug)]
pub struct SearchHit {
    pub path: String,
    pub content: String,
    pub distance: f64,
}

impl Database {
    pub fn  open(path: &Path) -> Result<Self> {
        REGISTER_SQLITE_VEC.call_once(|| unsafe {
            let extension: SqliteExtensionInit =
                std::mem::transmute::<*const (), SqliteExtensionInit>(
                    sqlite_vec::sqlite3_vec_init as *const (),
                );
            rusqlite::ffi::sqlite3_auto_extension(Some(extension));
        });

        if let Some(parent) = path
            .parent()
            // Option<T>.filter方法首先会判断Optioin是否为Some，是就继续执行闭包，将Some(val)的val传入闭包执行返回bool值确定最后返回Some还是None
            // filter方法的参数是一个闭包，闭包的参数是parent，不会转移所有权
            .filter(|parent| !parent.as_os_str().is_empty())  // !!!这里is_empty()是判断父目录是否为空字符串，而不是判断目录是否存在
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        let connection =
            Connection::open(path).with_context(|| format!("could not open {}", path.display()))?;
        // SQLite默认不开启外键约束，需要通过PRAGMA命令手动开启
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
                 updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );
             CREATE TABLE IF NOT EXISTS chunks (
                 id INTEGER PRIMARY KEY,
                 document_id INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
                 content TEXT NOT NULL
             );"#,
        )?;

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
        chunks: &[String],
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
        let path = path.to_string_lossy().into_owned();
        let existing_id: Option<i64> = transaction
            .query_row("SELECT id FROM documents WHERE path = ?1", [&path], |row| {
                row.get(0)
            })
            .optional()?;
        let document_id = if let Some(id) = existing_id {
            let mut statement =
                transaction.prepare("SELECT id FROM chunks WHERE document_id = ?1")?;
            let chunk_ids = statement
                .query_map([id], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(statement);
            for chunk_id in chunk_ids {
                transaction.execute("DELETE FROM vec_items WHERE rowid = ?1", [chunk_id])?;
            }
            transaction.execute("DELETE FROM chunks WHERE document_id = ?1", [id])?;
            transaction.execute(
                "UPDATE documents SET content_hash = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
                params![hash, id],
            )?;
            id
        } else {
            transaction.execute(
                "INSERT INTO documents(path, content_hash) VALUES (?1, ?2)",
                params![path, hash],
            )?;
            transaction.last_insert_rowid()
        };

        for (content, vector) in chunks.iter().zip(vectors) {
            transaction.execute(
                "INSERT INTO chunks(document_id, content) VALUES (?1, ?2)",
                params![document_id, content],
            )?;
            let chunk_id = transaction.last_insert_rowid();
            transaction.execute(
                "INSERT INTO vec_items(rowid, embedding) VALUES (?1, ?2)",
                params![chunk_id, encode_vector(vector)],
            )?;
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
        for chunk_id in chunk_ids {
            transaction.execute("DELETE FROM vec_items WHERE rowid = ?1", [chunk_id])?;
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

    pub fn search(&self, query_vector: &[f32], limit: usize) -> Result<Vec<SearchHit>> {
        if query_vector.is_empty() {
            bail!("query embedding is empty");
        }
        if let Some(dimension) = self.dimension {
            if query_vector.len() != dimension {
                bail!(
                    "query embedding has {} dimensions, but this database uses {dimension}; check OPENAI_EMBEDDING_MODEL",
                    query_vector.len()
                );
            }
        } else {
            return Ok(Vec::new());
        }

        let mut statement = self.connection.prepare(
            "SELECT d.path, c.content, v.distance
             FROM vec_items v
             JOIN chunks c ON c.id = v.rowid
             JOIN documents d ON d.id = c.document_id
             WHERE v.embedding MATCH ?1 AND k = ?2
             ORDER BY v.distance
             LIMIT ?2",
        )?;
        let hits =
            statement.query_map(params![encode_vector(query_vector), limit as i64], |row| {
                Ok(SearchHit {
                    path: row.get(0)?,
                    content: row.get(1)?,
                    distance: row.get(2)?,
                })
            })?;
        Ok(hits.collect::<rusqlite::Result<Vec<_>>>()?)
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

fn create_vector_table(connection: &Connection, dimension: usize) -> Result<()> {
    if dimension == 0 {
        bail!("embedding dimension must be greater than zero");
    }
    connection.execute_batch(&format!(
        "CREATE VIRTUAL TABLE IF NOT EXISTS vec_items USING vec0(embedding float[{dimension}]);"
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

#[cfg(test)]
mod tests {
    use super::Database;
    use std::path::Path;

    #[test]
    fn documents_can_be_indexed_searched_updated_and_removed() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("test.db");
        let file_path = directory.path().join("note.md");
        let mut db = Database::open(&db_path).unwrap();
        let path = Path::new(&file_path);
        let chunks = vec!["local knowledge".to_owned()];
        let vectors = vec![vec![1.0, 0.0, 0.0]];

        db.upsert_document(path, "hash-1", &chunks, &vectors, "test-model")
            .unwrap();
        assert!(!db.is_unchanged(path, "different").unwrap());
        assert!(db.is_unchanged(path, "hash-1").unwrap());
        let hits = db.search(&[1.0, 0.0, 0.0], 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].content, "local knowledge");

        db.upsert_document(
            path,
            "hash-2",
            &["updated note".to_owned()],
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
            &["a".to_owned()],
            &[vec![1.0, 0.0]],
            "model-a",
        )
        .unwrap();
        assert!(db.validate_embedding_model("model-b").is_err());
        let result = db.upsert_document(
            Path::new("/tmp/b.md"),
            "hash",
            &["b".to_owned()],
            &[vec![0.0, 1.0]],
            "model-b",
        );
        assert!(result.is_err());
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
                &["persistent content".to_owned()],
                &[vec![0.25, 0.75]],
                "test-model",
            )
            .unwrap();
        }

        let db = Database::open(&db_path).unwrap();
        let hits = db.search(&[0.25, 0.75], 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].content, "persistent content");
    }
}
