//! `sidemem web`：内置的本地 Web 控制台。
//!
//! 与 CLI 共用同一个可执行文件与同一套核心逻辑，不再是独立进程或独立 crate：
//! - 直接持有 `Database`，无需解析 CLI 文本输出
//! - 静态资源放在可执行文件同级的 `statics/` 目录，运行时读取，便于用户魔改
//! - 默认只监听回环地址，避免知识库意外暴露

pub mod routes;
pub mod state;

use std::net::SocketAddr;

use anyhow::{Context, Result};

use crate::{config::AppConfig, db::Database};

/// 默认监听端口。与 CLI 的 `3306`/`8080` 等常见端口错开，减少冲突。
const DEFAULT_PORT: u16 = 7788;

/// 启动 Web 控制台并阻塞直到收到退出信号。
///
/// `database` 由调用方传入：主流程已经打开过数据库，
/// 不在这里二次 `open`，避免同一文件上多占一个连接。
pub fn serve(
    config: AppConfig,
    database: Database,
    addr: Option<String>,
    port: Option<u16>,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("could not start async runtime")?;

    runtime.block_on(async move { run(config, database, addr, port).await })
}

async fn run(
    config: AppConfig,
    database: Database,
    host: Option<String>,
    port: Option<u16>,
) -> Result<()> {
    let addr = resolve_addr(host, port)?;

    tracing_init();

    let static_root = resolve_static_root(&binary_dir()?);
    if !static_root.join("index.html").is_file() {
        tracing::warn!(
            root = %static_root.display(),
            "statics/index.html not found; set SIDEMEM_STATICS or place it beside the binary"
        );
    }

    let state = state::AppState::new(config.clone(), database, static_root);
    let router = routes::build_router(state);

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("could not bind {addr}"))?;

    tracing::info!("sidemem web listening on http://{addr}");
    tracing::info!("database: {}", config.db_path.display());
    tracing::info!("config: {}", config.config_path.display());

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("web server exited with an error")?;

    Ok(())
}

/// 可执行文件所在目录；解析静态资源时作为基准。
fn binary_dir() -> Result<std::path::PathBuf> {
    let exe = std::env::current_exe().context("could not determine executable path")?;
    exe.parent()
        .map(std::path::Path::to_path_buf)
        .context("executable has no parent directory")
}

fn resolve_addr(host: Option<String>, port: Option<u16>) -> Result<SocketAddr> {
    let host = host.unwrap_or_else(|| "127.0.0.1".to_owned());
    let port = port.unwrap_or(DEFAULT_PORT);
    let candidate = format!("{host}:{port}");
    candidate
        .parse::<SocketAddr>()
        .with_context(|| format!("invalid listen address {candidate}"))
}

fn tracing_init() {
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "sidemem=info,tower_http=info".into());

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .try_init();
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            eprintln!("failed to install Ctrl-C handler: {error}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => eprintln!("failed to install SIGTERM handler: {error}"),
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!("shutting down sidemem web");
}

/// 返回首页 HTML。
///
/// 从可执行文件同级目录的 `statics/` 读取，**不做编译期内嵌**：
/// 这样用户可以随时改样式、加页面，无需重新编译。
/// 找不到文件时返回一份最小的引导页，说明该怎么放置静态资源。
pub(crate) fn index_html(base: &std::path::Path) -> String {
    let path = base.join("index.html");
    match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) => {
            tracing::warn!(?path, %error, "static index.html unavailable");
            missing_index_page(&path)
        }
    }
}

/// 静态资源根目录，按优先级解析：
///
/// 1. `SIDEMEM_STATICS` 环境变量（绝对或相对路径）
/// 2. 可执行文件同级目录下的 `statics/`
/// 3. 编译期记录的仓库根目录下的 `statics/`（方便 `cargo run`）
pub fn resolve_static_root(binary_dir: &std::path::Path) -> std::path::PathBuf {
    if let Ok(value) = std::env::var("SIDEMEM_STATICS")
        && !value.trim().is_empty()
    {
        return std::path::PathBuf::from(value);
    }

    let beside_binary = binary_dir.join("statics");
    if beside_binary.is_dir() {
        return beside_binary;
    }

    // 回退到仓库目录，方便 `cargo run`。
    // 但只有当它确实存在时才采用：否则应返回一个不存在的路径，
    // 让上层给出「缺少静态资源」的明确提示，而不是静默读到别处的页面
    // （那会掩盖分发时漏带 statics 的问题）。
    let repo_statics = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("statics");
    if repo_statics.is_dir() {
        return repo_statics;
    }

    beside_binary
}

/// 缺少静态资源时的兜底页面，明确告知应该把文件放在哪里。
fn missing_index_page(expected: &std::path::Path) -> String {
    let escaped = expected.display().to_string().replace('<', "&lt;");
    let css = concat!(
        "body{margin:0;min-height:100vh;display:grid;place-items:center;",
        "background:#17140f;color:#fbf6ea;font:15px/1.7 Georgia,serif}",
        ".box{max-width:640px;padding:32px}",
        "h1{font-weight:400;font-size:22px;margin:0 0 14px}",
        "code{font-family:monospace;font-size:13px;color:#ffc14d;",
        "background:#272218;padding:2px 6px;border-radius:2px}",
        "p{color:#d6cdb9;margin:10px 0}"
    );

    format!(
        "<!DOCTYPE html><html lang=\"zh-CN\"><head><meta charset=\"UTF-8\">\
         <title>sidemem · 缺少静态资源</title><style>{css}</style></head>\
         <body><div class=\"box\"><h1>未找到静态页面</h1>\
         <p>请将 <code>index.html</code> 放置到：</p>\
         <p><code>{escaped}</code></p>\
         <p>或通过环境变量 <code>SIDEMEM_STATICS</code> 指定静态资源目录。</p>\
         </div></body></html>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 环境变量测试必须串行，否则并发读写 `SIDEMEM_STATICS` 会互相干扰。
    /// 这里用互斥锁把两个相关测试串起来，并用 guard 保证异常时也能解锁。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn static_root_prefers_env_override() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // SAFETY: 本进程内仅有该组测试访问此变量，且已持有锁。
        unsafe { std::env::set_var("SIDEMEM_STATICS", "/tmp/explicit-statics") };
        let resolved = resolve_static_root(std::path::Path::new("/bin"));
        unsafe { std::env::remove_var("SIDEMEM_STATICS") };
        assert_eq!(resolved, std::path::PathBuf::from("/tmp/explicit-statics"));
    }

    #[test]
    fn static_root_falls_back_to_repo_statistics() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        unsafe { std::env::remove_var("SIDEMEM_STATICS") };
        let resolved = resolve_static_root(std::path::Path::new("/definitely/not/exist"));
        assert!(
            resolved.ends_with("statics"),
            "应回退到仓库内的 statics 目录"
        );
    }

    #[test]
    fn missing_index_page_mentions_expected_path() {
        let page = missing_index_page(std::path::Path::new("/opt/sidemem/statics/index.html"));
        assert!(page.contains("未找到静态页面"));
        assert!(page.contains("/opt/sidemem/statics/index.html"));
        assert!(page.contains("SIDEMEM_STATICS"));
    }

    #[test]
    fn default_address_is_loopback() {
        let addr = resolve_addr(None, None).unwrap();
        assert!(addr.ip().is_loopback(), "默认必须只监听回环地址");
        assert_eq!(addr.port(), DEFAULT_PORT);
    }

    #[test]
    fn custom_port_is_respected() {
        let addr = resolve_addr(None, Some(17788)).unwrap();
        assert_eq!(addr.port(), 17788);
        assert!(addr.ip().is_loopback());
    }

    #[test]
    fn invalid_host_is_rejected() {
        assert!(resolve_addr(Some("not a host".to_owned()), Some(80)).is_err());
    }
}
