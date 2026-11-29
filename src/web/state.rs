//! Web 层共享状态。

use std::sync::{Arc, Mutex};

use crate::{config::AppConfig, db::Database};

/// axum 要求 `State` 满足 `Clone + Send + Sync`。
///
/// `rusqlite::Connection` 是 `Send` 但不是 `Sync`，因此用 `Arc<Mutex<_>>` 包裹，
/// 保证同一时刻只有一个请求在操作数据库。本项目的并发量很小，
/// 串行化访问既简单又不会成为瓶颈。
#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

struct Inner {
    config: AppConfig,
    database: Mutex<Database>,
    static_root: std::path::PathBuf,
}

impl AppState {
    pub fn new(config: AppConfig, database: Database, static_root: std::path::PathBuf) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                database: Mutex::new(database),
                static_root,
            }),
        }
    }

    /// 静态资源根目录。
    pub fn static_root(&self) -> &std::path::Path {
        &self.inner.static_root
    }

    pub fn config(&self) -> &AppConfig {
        &self.inner.config
    }

    /// 在锁保护下访问数据库。
    ///
    /// 锁被 poison 时返回明确错误，而不是 panic 或静默继续。
    pub fn with_database<T>(
        &self,
        action: impl FnOnce(&mut Database) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut database = self
            .inner
            .database
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock was poisoned by an earlier panic"))?;
        action(&mut database)
    }
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppState")
            .field("db_path", &self.inner.config.db_path)
            .finish()
    }
}
