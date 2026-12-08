//! Web 路由

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{
        Html, IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use std::{
    convert::Infallible,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use tower_http::trace::TraceLayer;

use super::{index_html, state::AppState};
use crate::extract::{self, Extracted, Format};

const DEFAULT_LIMIT: usize = 5;
const MAX_LIMIT: usize = 100;

/// 单个文件预览的上限。超过后不读入内存，提示用户改用默认程序打开。
const MAX_PREVIEW_BYTES: u64 = 5 * 1024 * 1024;

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/statics/{*path}", get(serve_static))
        .route("/api/health", get(health))
        .route("/api/docs", get(list_documents))
        .route("/api/file", get(document_content))
        .route("/api/open", post(open_document))
        .route("/api/search", get(search))
        .route("/api/ask", post(ask))
        .with_state(state)
        .layer(axum::middleware::from_fn(ensure_json_api))
        .layer(axum::middleware::from_fn(log_request))
        .layer(TraceLayer::new_for_http())
}

/// 记录每个请求的方法、路径、状态与耗时。
///
/// `TraceLayer` 的默认消息级别是 DEBUG，在默认的 `tower_http=info` 过滤器下
/// 看不到任何请求痕迹，因此这里单独补一行 INFO 级别的摘要日志。
///
/// 只记录 path，不记录 query string：`/api/search?q=...` 里可能带用户查询内容，
/// 无需写进日志。
async fn log_request(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let started = std::time::Instant::now();

    let response = next.run(request).await;

    // SSE 的响应头会立即返回，正文随后流式传输，
    // 因此这里记录的是「响应头耗时」而非整个回答的生成时间。
    let is_streaming = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));

    tracing::info!(
        method = %method,
        path = %path,
        status = %response.status(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        streaming = is_streaming,
        "request"
    );

    response
}

/// 保证 `/api/*` 的响应一律是 JSON。
///
/// axum 的提取器（Json / Query / Form）在拒绝请求时会返回 `text/plain`
/// 的纯文本，例如 `Failed to parse the request body as JSON`。
/// 前端按 JSON 解析时会得到「Unexpected token 'F'」这类语法错误，
/// 真实原因被完全掩盖。这里把非 JSON 的 API 响应统一包装成 JSON 错误，
/// 让调用方始终能读到 `message`。
async fn ensure_json_api(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // 路径必须从 request 取：Uri 不在 response 的 extensions 里。
    let is_api = request.uri().path().starts_with("/api");
    let response = next.run(request).await;

    if !is_api {
        return response;
    }

    // 只处理**错误响应**。
    //
    // 成功响应必须原样返回：`/api/ask` 是 SSE 流（text/event-stream），
    // 若一并读取 body 会一直阻塞到流结束，问答就永远得不到回复。
    if response.status().is_success() {
        return response;
    }

    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();

    // 已经是 JSON，或是流式响应，都无需转换。
    if content_type.starts_with("application/json") || content_type.starts_with("text/event-stream")
    {
        return response;
    }

    // 非 JSON 响应：取出正文并转成标准错误结构。
    let status = response.status();
    let (_, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (
                status,
                Json(ErrorBody {
                    error: "upstream_error",
                    message: "failed to read non-JSON response body".to_owned(),
                }),
            )
                .into_response();
        }
    };

    let text = String::from_utf8_lossy(&bytes);
    let message = text.trim();
    let message = if message.is_empty() {
        format!("unexpected {status} response from API")
    } else {
        message.chars().take(500).collect()
    };

    tracing::warn!(%status, %message, "converted non-JSON API response to JSON error");

    // 直接用 Json 构造，确保 content-type 是 application/json。
    (
        status,
        Json(ErrorBody {
            error: "upstream_error",
            message,
        }),
    )
        .into_response()
}

/// 首页：每次请求都从 `statics/` 读取，改文件后刷新即生效。
#[cfg(test)]
mod router_tests {
    use super::*;
    use crate::{config::AppConfig, db::Database, web::state::AppState};
    use tower::ServiceExt;

    /// 路由构造本身会校验路径语法，语法错误会在运行时 panic。
    /// 这个测试守住「Router 能被成功构造」这条底线。
    /// `/api/*` 的错误响应必须是 JSON：axum 的提取器拒绝会返回纯文本，
    /// 前端按 JSON 解析时会得到语法错误而看不到真实原因。
    #[tokio::test]
    async fn api_errors_are_json() {
        use axum::body::to_bytes;

        let directory = tempfile::tempdir().unwrap();
        let db = Database::open(&directory.path().join("t.db")).unwrap();
        let config = AppConfig {
            binary_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.toml"),
            db_path: directory.path().join("t.db"),
            embedding_api_key: None,
            embedding_base_url: String::new(),
            embedding_model: String::new(),
            embedding_dimensions: None,
            llm_api_key: None,
            llm_base_url: String::new(),
            llm_model: String::new(),
            chunk_tokens: 400,
            max_chunk_tokens: 500,
            overlap_tokens: 60,
        };
        let state = AppState::new(config, db, directory.path().to_path_buf());
        let router = build_router(state);

        // 非法 query：axum 提取器会拒绝，响应原本是纯文本。
        let request = axum::http::Request::builder()
            .uri("/api/search?q=x&limit=not-a-number")
            .body(axum::body::Body::empty())
            .unwrap();

        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.starts_with("application/json"),
            "API 错误响应的 content-type 应为 JSON，实际: {content_type}"
        );

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(&body).expect("API 错误响应应为合法 JSON");
        assert_eq!(parsed["error"], "upstream_error");
        assert!(
            parsed["message"]
                .as_str()
                .unwrap_or_default()
                .contains("Failed to deserialize query string"),
            "应保留原始错误信息，实际: {parsed}"
        );
    }

    /// 已索引的 docx 通过 `/api/file` 预览时应返回抽取文本，而不是 500。
    ///
    /// 回归自线上故障：`.docx` 被当成 UTF-8 文本读取，
    /// `stream did not contain valid UTF-8` 让预览接口直接 500。
    #[cfg(feature = "docx")]
    #[tokio::test]
    async fn docx_document_content_is_previewed_as_text() {
        use crate::chunking::Chunk;
        use axum::body::to_bytes;

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/basic.docx")
            .canonicalize()
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut db = Database::open(&directory.path().join("t.db")).unwrap();
        db.upsert_document(
            &fixture,
            "hash",
            &serde_json::json!({ "source_type": crate::extract::SOURCE_TYPE_EXTRACTED }),
            &[Chunk::new("placeholder", 0, 1, 1)],
            &[vec![1.0, 0.0]],
            "test-model",
        )
        .unwrap();

        let config = AppConfig {
            binary_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.toml"),
            db_path: directory.path().join("t.db"),
            embedding_api_key: None,
            embedding_base_url: String::new(),
            embedding_model: String::new(),
            embedding_dimensions: None,
            llm_api_key: None,
            llm_base_url: String::new(),
            llm_model: String::new(),
            chunk_tokens: 400,
            max_chunk_tokens: 500,
            overlap_tokens: 60,
        };
        let state = AppState::new(config, db, directory.path().to_path_buf());
        let router = build_router(state);

        let request = axum::http::Request::builder()
            .uri(format!("/api/file?path={}", fixture.to_str().unwrap()))
            .body(axum::body::Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            parsed["content"]
                .as_str()
                .unwrap_or_default()
                .contains("第一段：这是中文测试"),
            "{parsed}"
        );
    }

    /// 请求日志中间件必须透明：不能改变状态码与响应体。
    #[tokio::test]
    async fn request_logging_is_transparent() {
        use axum::body::to_bytes;

        let app = Router::new()
            .route(
                "/api/ping",
                get(|| async { Json(serde_json::json!({"ok": true})) }),
            )
            .layer(axum::middleware::from_fn(log_request));

        let request = axum::http::Request::builder()
            .uri("/api/ping")
            .body(axum::body::Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["ok"], true);
    }

    /// SSE 流式响应必须**原样透传**。
    ///
    /// 回归用例：中间件曾把 `text/event-stream` 当成非 JSON 错误处理，
    /// 而读取流式 body 会一直阻塞到流结束，导致问答永远收不到回复。
    #[tokio::test]
    async fn sse_response_is_passed_through_untouched() {
        use axum::body::to_bytes;
        use axum::response::sse::{Event, Sse};
        use futures_util::stream;
        use std::convert::Infallible;

        let app = Router::new()
            .route(
                "/api/stream",
                get(|| async {
                    let events = stream::iter([Ok::<Event, Infallible>(
                        Event::default().event("token").data("你好"),
                    )]);
                    Sse::new(events)
                }),
            )
            .layer(axum::middleware::from_fn(ensure_json_api));

        let request = axum::http::Request::builder()
            .uri("/api/stream")
            .body(axum::body::Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.starts_with("text/event-stream"),
            "SSE 的 content-type 必须保持不变，实际: {content_type}"
        );

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("event: token") && text.contains("你好"),
            "SSE 事件内容必须原样透传，实际: {text:?}"
        );
    }

    /// 错误状态的非 JSON 响应仍应被包装成 JSON。
    #[tokio::test]
    async fn plain_text_error_is_converted_to_json() {
        use axum::body::to_bytes;

        let app = Router::new()
            .route(
                "/api/boom",
                get(|| async {
                    (
                        StatusCode::BAD_REQUEST,
                        [("content-type", "text/plain")],
                        "Failed to do something",
                    )
                }),
            )
            .layer(axum::middleware::from_fn(ensure_json_api));

        let request = axum::http::Request::builder()
            .uri("/api/boom")
            .body(axum::body::Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.starts_with("application/json"),
            "错误响应的 content-type 应为 JSON，实际: {content_type}"
        );

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(&body).expect("错误响应应为合法 JSON");
        assert_eq!(parsed["error"], "upstream_error");
        assert!(
            parsed["message"]
                .as_str()
                .unwrap_or_default()
                .contains("Failed to do something")
        );
    }

    /// `/api/search?full=1` 必须能进入处理函数。
    ///
    /// 回归用：字段曾是 `Option<bool>`，`full=1` 在反序列化阶段就被拒绝，
    /// 前端「展开全文」永远拿不到完整内容。这里用未配置 Key 的 state，
    /// 让请求停在 embedding 之前并返回 503——只要不是 400，就说明参数已解析通过。
    #[tokio::test]
    async fn full_one_reaches_the_handler_instead_of_a_parse_error() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::open(&directory.path().join("t.db")).unwrap();
        let config = AppConfig {
            binary_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.toml"),
            db_path: directory.path().join("t.db"),
            embedding_api_key: None,
            embedding_base_url: String::new(),
            embedding_model: String::new(),
            embedding_dimensions: None,
            llm_api_key: None,
            llm_base_url: String::new(),
            llm_model: String::new(),
            chunk_tokens: 400,
            max_chunk_tokens: 500,
            overlap_tokens: 60,
        };
        let state = AppState::new(config, db, directory.path().to_path_buf());
        let router = build_router(state);

        let request = axum::http::Request::builder()
            .uri("/api/search?q=retry&limit=5&full=1")
            .body(axum::body::Body::empty())
            .unwrap();

        let response = router.oneshot(request).await.unwrap();
        assert_ne!(response.status(), StatusCode::BAD_REQUEST, "`full=1` 不应被拒绝");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn router_builds_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("t.db")).unwrap();
        let config = AppConfig {
            binary_dir: dir.path().to_path_buf(),
            config_path: dir.path().join("config.toml"),
            db_path: dir.path().join("t.db"),
            embedding_api_key: None,
            embedding_base_url: String::new(),
            embedding_model: String::new(),
            embedding_dimensions: None,
            llm_api_key: None,
            llm_base_url: String::new(),
            llm_model: String::new(),
            chunk_tokens: 400,
            max_chunk_tokens: 500,
            overlap_tokens: 60,
        };
        let state = AppState::new(config, db, dir.path().to_path_buf());
        let _router = build_router(state);
    }
}

async fn index(State(state): State<AppState>) -> Html<String> {
    Html(index_html(state.static_root()))
}

/// 提供 `statics/` 下的静态文件（CSS/JS/图片等）。
///
/// 只允许相对路径，并显式拒绝 `..`，防止目录穿越读取任意文件。
async fn serve_static(
    State(state): State<AppState>,
    axum::extract::Path(path): axum::extract::Path<String>,
) -> Result<Response, AppError> {
    if path.contains("..") || path.starts_with('/') {
        return Err(AppError::bad_request("illegal static path"));
    }

    let target = state.static_root().join(&path);
    match tokio::fs::read(&target).await {
        Ok(bytes) => {
            let mime = match target.extension().and_then(|ext| ext.to_str()) {
                Some("css") => "text/css; charset=utf-8",
                Some("js") => "text/javascript; charset=utf-8",
                Some("svg") => "image/svg+xml",
                Some("png") => "image/png",
                Some("jpg" | "jpeg") => "image/jpeg",
                Some("webp") => "image/webp",
                Some("json") => "application/json",
                _ => "text/plain; charset=utf-8",
            };
            Ok(([(axum::http::header::CONTENT_TYPE, mime)], bytes).into_response())
        }
        Err(_) => Err(AppError::bad_request(format!(
            "static file not found: {path}"
        ))),
    }
}

#[derive(Serialize)]
struct Health {
    status: &'static str,
    service: &'static str,
    version: &'static str,
}

async fn health() -> Json<Health> {
    Json(Health {
        status: "ok",
        service: "sidemem-web",
        version: env!("CARGO_PKG_VERSION"),
    })
}

#[derive(Serialize)]
struct DocumentEntry {
    path: String,
    chunks: usize,
}

#[derive(Serialize)]
struct DocumentList {
    total: usize,
    documents: Vec<DocumentEntry>,
}

async fn list_documents(State(state): State<AppState>) -> Result<Json<DocumentList>, AppError> {
    // rusqlite 是同步阻塞 API，放进 blocking 线程池，避免卡住 async 反应器。
    let documents =
        run_blocking(move || state.with_database(|database| database.list_documents())).await?;

    let documents = documents
        .into_iter()
        .map(|(path, chunks)| DocumentEntry { path, chunks })
        .collect::<Vec<_>>();

    Ok(Json(DocumentList {
        total: documents.len(),
        documents,
    }))
}

#[derive(Deserialize)]
struct FileParams {
    path: String,
}

#[derive(Serialize)]
struct FileView {
    path: String,
    extension: Option<String>,
    content: String,
}

#[derive(Deserialize)]
struct OpenRequest {
    path: String,
}

#[derive(Serialize)]
struct OpenResult {
    opened: bool,
}

/// 读取一篇**已索引**文档的完整内容，供前端弹层预览。
///
/// 浏览器不允许 http 页面直接跳转 `file://`，所以把「打开本地文件」收敛成
/// 只读接口：只放行索引里保存过的绝对路径，且不读取超大文件。
async fn document_content(
    State(state): State<AppState>,
    Query(params): Query<FileParams>,
) -> Result<Json<FileView>, AppError> {
    let requested = normalize_requested_path(&params.path)?;
    ensure_indexed(&state, &requested).await?;

    let metadata = std::fs::metadata(&requested)
        .with_context(|| format!("could not read {}", requested.display()))
        .map_err(AppError::from)?;
    if metadata.len() > MAX_PREVIEW_BYTES {
        return Err(AppError::bad_request(format!(
            "{} is {} bytes, larger than the {MAX_PREVIEW_BYTES}-byte preview limit; open it with the default application instead",
            requested.display(),
            metadata.len()
        )));
    }

    let view = run_blocking(move || -> anyhow::Result<Result<FileView, String>> {
        let content = match read_preview_content(&requested)? {
            Ok(content) => content,
            Err(message) => return Ok(Err(message)),
        };
        Ok(Ok(FileView {
            content,
            extension: requested
                .extension()
                .and_then(|extension| extension.to_str())
                .map(str::to_owned),
            path: requested.to_string_lossy().into_owned(),
        }))
    })
    .await?;
    let view = view.map_err(AppError::bad_request)?;

    Ok(Json(view))
}

/// 读取预览内容。
///
/// 抽取格式（PDF/Word）必须重新抽取成文本：索引里保存的行号指向抽取文本，
/// 直接按 UTF-8 读原始字节既会失败（`.docx` 本质是 ZIP），也无法与行号对应。
/// 返回 `Ok(Err(message))` 表示文件可读但不适合预览，调用方应作为 4xx 返回。
fn read_preview_content(path: &Path) -> anyhow::Result<Result<String, String>> {
    let raw = std::fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
    let Some(format) = Format::from_path(path) else {
        return Ok(Err(format!(
            "unsupported file type for preview: {}",
            path.display()
        )));
    };

    if format.is_extracted() {
        return Ok(match extract::extract(path, format, &raw)? {
            Extracted::Text(text) => Ok(text),
            Extracted::NoText { reason } => Err(format!("{}: {reason}", path.display())),
        });
    }

    Ok(String::from_utf8(raw).map_err(|_| format!("{} is not valid UTF-8 text", path.display())))
}

/// 用系统默认程序打开一篇**已索引**文档。
///
/// 只把索引里出现过的绝对路径交给系统，不拼接 shell 命令。接口用 POST +
/// JSON 请求体：跨站表单只能发出简单请求，无法直接命中这里。
async fn open_document(
    State(state): State<AppState>,
    Json(body): Json<OpenRequest>,
) -> Result<Json<OpenResult>, AppError> {
    let requested = normalize_requested_path(&body.path)?;
    ensure_indexed(&state, &requested).await?;

    run_blocking(move || open_with_system(&requested)).await?;
    Ok(Json(OpenResult { opened: true }))
}

/// 校验并规范化前端传来的路径。
///
/// 必须是绝对路径、必须真实存在、必须是普通文件；返回 canonicalize 后的路径，
/// 与索引里保存的路径形式一致。
fn normalize_requested_path(raw: &str) -> Result<PathBuf, AppError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(AppError::bad_request("`path` must not be empty"));
    }

    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(AppError::bad_request(format!(
            "`path` must be an absolute path, got {raw:?}"
        )));
    }

    let canonical = path.canonicalize().map_err(|error| {
        AppError::bad_request(format!("could not access {}: {error}", path.display()))
    })?;
    if !canonical.is_file() {
        return Err(AppError::bad_request(format!(
            "{} is not a file",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// 确认路径在索引中；不在索引里就拒绝，避免任意文件读取。
async fn ensure_indexed(state: &AppState, path: &Path) -> Result<(), AppError> {
    let state = state.clone();
    let requested = path.to_path_buf();
    let display = path.display().to_string();
    let indexed =
        run_blocking(move || state.with_database(|database| database.has_document(&requested)))
            .await?;
    if !indexed {
        return Err(AppError::bad_request(format!(
            "file is not indexed: {display}"
        )));
    }
    Ok(())
}

/// 交给系统默认程序打开。
///
/// `Command::arg` 直接传路径参数，不经过 shell，文件名里的空格/引号不会造成注入。
fn open_with_system(path: &Path) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = std::process::Command::new("open");
        command.arg(path);
        command
    };

    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", ""]).arg(path);
        command
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(path);
        command
    };

    let status = command.status().with_context(|| {
        format!(
            "could not launch the default application for {}",
            path.display()
        )
    })?;
    if !status.success() {
        bail!("default application exited with {status}");
    }
    Ok(())
}

#[derive(Deserialize)]
struct SearchParams {
    q: String,
    limit: Option<usize>,
    /// 传 `full=1` / `full=true` 时返回完整片段，供用户主动展开。
    ///
    /// 保留为字符串再自行解析：axum 对 `Option<bool>` 只接受 `true`/`false`，
    /// 而调用方（含本项目前端）习惯写 `full=1`，直接反序列化会 400。
    full: Option<String>,
}

/// 解析布尔型查询参数，接受 `1/0`、`true/false`、`yes/no`、`on/off`；
/// 参数存在但无值时（`?full=`）按 `true` 处理，与复选框语义一致。
fn parse_flag(name: &str, raw: Option<&str>) -> Result<bool, AppError> {
    let Some(raw) = raw else {
        return Ok(false);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(AppError::bad_request(format!(
            "`{name}` must be one of 1/0, true/false, yes/no, on/off; got {other:?}"
        ))),
    }
}

/// 检索结果条目。
///
/// 默认返回截断预览并附带长度信息，前端据此显示「已省略 N 字」以及是否还
/// 需要「展开全文」。CLI 输出完整原文，不做截断。
#[derive(Serialize)]
struct SearchHitView {
    path: String,
    content: String,
    /// 向量距离；纯关键词命中时为 `null`（没有向量距离可言）。
    distance: Option<f64>,
    score: f64,
    doc_metadata: serde_json::Value,
    chunk_metadata: serde_json::Value,
    /// 正文是否被截断。
    truncated: bool,
    /// 正文总字符数。
    total_chars: usize,
}

#[derive(Serialize)]
struct SearchResponse {
    query: String,
    limit: usize,
    full: bool,
    hits: Vec<SearchHitView>,
}

async fn search(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> Result<Json<SearchResponse>, AppError> {
    let query = params.q.trim().to_owned();
    if query.is_empty() {
        return Err(AppError::bad_request(
            "query parameter `q` must not be empty",
        ));
    }
    let limit = validate_limit(params.limit)?;
    let full = parse_flag("full", params.full.as_deref())?;

    let hits = run_blocking(move || {
        let client = crate::openai::OpenAi::from_config(state.config())?;
        search_hits(&client, &state, &query, limit)
    })
    .await?;

    let hits = hits
        .into_iter()
        .map(|hit| {
            let preview = crate::preview::truncate_default(&hit.content);
            let content = if full {
                hit.content.clone()
            } else {
                preview.text
            };
            SearchHitView {
                path: hit.path,
                content,
                distance: hit.distance,
                score: hit.score,
                doc_metadata: hit.doc_metadata,
                chunk_metadata: hit.chunk_metadata,
                truncated: preview.truncated && !full,
                total_chars: preview.total_chars,
            }
        })
        .collect::<Vec<_>>();

    Ok(Json(SearchResponse {
        query: params.q,
        limit,
        full,
        hits,
    }))
}

#[derive(Deserialize)]
struct AskRequest {
    q: String,
    limit: Option<usize>,
}

/// 流式问答（SSE），实现前端打字机效果。
///
/// 事件顺序：
/// 1. `sources`：先推送检索到的来源，前端可立即展示引用
/// 2. `token`：逐段推送回答文本
/// 3. `done`：流结束
///
/// 任何一步失败都会推送 `error` 事件，而不是直接断连，便于前端提示。
async fn ask(
    State(state): State<AppState>,
    Json(payload): Json<AskRequest>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>>, AppError> {
    let query = payload.q.trim().to_owned();
    if query.is_empty() {
        return Err(AppError::bad_request("field `q` must not be empty"));
    }
    let limit = validate_limit(payload.limit)?;

    // 用有界 channel 把阻塞回调式的 answer_stream 桥接到 async 流。
    // 容量取 64：足够吸收突发 token，又能在前端消费慢时形成背压。
    let (sender, receiver) = tokio::sync::mpsc::channel::<SseMessage>(64);

    tokio::task::spawn_blocking(move || {
        let outcome = run_ask_blocking(&state, &query, limit, &sender);
        if let Err(error) = outcome {
            // 发送失败通常意味着前端已断开，无需再报错。
            let _ = sender.blocking_send(SseMessage::Error(error.to_string()));
        }
    });

    let stream = stream::unfold(receiver, |mut receiver| async move {
        let message = receiver.recv().await?;
        Some((Ok(message.into_event()), receiver))
    });

    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// 阻塞执行检索与生成，通过 channel 回传事件。
fn run_ask_blocking(
    state: &AppState,
    query: &str,
    limit: usize,
    sender: &tokio::sync::mpsc::Sender<SseMessage>,
) -> anyhow::Result<()> {
    let client = crate::openai::OpenAi::from_config(state.config())?;
    let hits = search_hits(&client, state, query, limit)?;

    if hits.is_empty() {
        sender.blocking_send(SseMessage::Sources(Vec::new()))?;
        sender.blocking_send(SseMessage::Token("未在参考文档中找到相关内容。".to_owned()))?;
        sender.blocking_send(SseMessage::Done)?;
        return Ok(());
    }

    sender.blocking_send(SseMessage::Sources(hits.clone()))?;

    client.answer_stream(query, &hits, |token| {
        if token.is_empty() {
            return true;
        }
        // 发送失败说明前端已断开（SSE 的接收端被丢弃）：返回 false 让
        // answer_stream 停止读取上游，不再为无人接收的回答继续生成。
        sender
            .blocking_send(SseMessage::Token(token.to_owned()))
            .is_ok()
    })?;

    // 前端断开时 Done 发不出去属于正常情况，不当作错误。
    let _ = sender.blocking_send(SseMessage::Done);
    Ok(())
}

/// SSE 事件载荷。
enum SseMessage {
    Sources(Vec<crate::db::SearchHit>),
    Token(String),
    Done,
    Error(String),
}

impl SseMessage {
    fn into_event(self) -> Event {
        match self {
            Self::Sources(hits) => Event::default()
                .event("sources")
                .json_data(hits)
                .unwrap_or_else(|_| Event::default().event("error").data("serialization failed")),
            Self::Token(text) => Event::default().event("token").data(text),
            Self::Done => Event::default().event("done").data(""),
            Self::Error(message) => Event::default().event("error").data(message),
        }
    }
}

/// 检索管线：校验模型 → 编码查询 → 混合检索（与 CLI / MCP 同一份语义）。
///
/// `embed_one` 是网络请求，必须在数据库锁**之外**执行：放在锁内会让一次慢
/// 检索把所有其他请求（包括 `/api/docs`）堵到超时。因此这里按共享模块暴露的
/// 两步调用，而不是直接用 `search::search`。
fn search_hits(
    client: &crate::openai::OpenAi,
    state: &AppState,
    query: &str,
    limit: usize,
) -> anyhow::Result<Vec<crate::db::SearchHit>> {
    state.with_database(|database| crate::search::validate_model(database, client))?;
    let embedding = client.embed_one(query)?;
    state.with_database(|database| crate::search::retrieve(database, query, &embedding, limit))
}

/// 在 blocking 线程池执行同步逻辑，并把两层错误（任务 panic / 业务错误）统一成 `AppError`。
async fn run_blocking<T, F>(task: F) -> Result<T, AppError>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(task).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(AppError::from(error)),
        Err(join) => Err(AppError::internal(format!("worker task failed: {join}"))),
    }
}

fn validate_limit(limit: Option<usize>) -> Result<usize, AppError> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(AppError::bad_request(format!(
            "limit must be between 1 and {MAX_LIMIT}, got {limit}"
        )));
    }
    Ok(limit)
}

// ---------------------------------------------------------------------------
// 统一错误处理
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum AppError {
    BadRequest(String),
    /// 本地缺少必要配置（如 API Key），提示用户去补配置。
    NotConfigured(String),
    /// 远端 Embedding / LLM 服务失败，正文来自远端，可回显。
    Upstream(String),
    /// 本地故障，5xx 时不回显细节。
    Internal(String),
}

impl AppError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self::BadRequest(message.into())
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }
}

impl From<anyhow::Error> for AppError {
    fn from(error: anyhow::Error) -> Self {
        // 按错误**类型**分类，而不是匹配错误文案：文案里出现 "API" 之类的
        // 关键词并不代表是远端故障（例如 "EMBEDDING_API_KEY is required" 是
        // 本地没配置 Key），按文案判断会把配置问题误报成上游 502。
        if let Some(missing) = error.downcast_ref::<crate::openai::MissingConfig>() {
            return Self::NotConfigured(missing.0.clone());
        }
        if error.downcast_ref::<crate::openai::UpstreamError>().is_some() {
            return Self::Upstream(format!("{error:#}"));
        }
        Self::Internal(format!("{error:#}"))
    }
}

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
    message: String,
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, code, message, expose) = match self {
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, "bad_request", message, true),
            Self::NotConfigured(message) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "not_configured",
                message,
                true,
            ),
            Self::Upstream(message) => (StatusCode::BAD_GATEWAY, "upstream_error", message, true),
            Self::Internal(message) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                message,
                false,
            ),
        };

        if status.is_server_error() {
            tracing::error!(code, message, "request failed");
        } else {
            tracing::warn!(code, message, "request rejected");
        }

        // 只有本地故障才隐藏细节，避免泄露路径等信息；
        // 配置提示与远端错误都来自可公开的信息，必须原样回显才有用。
        let message = if expose {
            message
        } else {
            "internal server error".to_owned()
        };

        (
            status,
            Json(ErrorBody {
                error: code,
                message,
            }),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_defaults_to_five() {
        assert_eq!(validate_limit(None).unwrap(), DEFAULT_LIMIT);
    }

    #[test]
    fn limit_boundaries_are_inclusive() {
        assert!(validate_limit(Some(1)).is_ok());
        assert!(validate_limit(Some(MAX_LIMIT)).is_ok());
        assert!(validate_limit(Some(0)).is_err());
        assert!(validate_limit(Some(MAX_LIMIT + 1)).is_err());
    }

    /// 前端「展开全文」发的是 `full=1`。若只认 `true`/`false`，
    /// 这个按钮会 100% 失败（axum 反序列化直接 400）。
    #[test]
    fn full_accepts_one_and_zero_like_the_frontend_sends() {
        assert!(parse_flag("full", Some("1")).unwrap());
        assert!(!parse_flag("full", Some("0")).unwrap());
    }

    #[test]
    fn full_accepts_common_spellings() {
        for value in ["true", "TRUE", "yes", "on", ""] {
            assert!(parse_flag("full", Some(value)).unwrap(), "{value:?}");
        }
        for value in ["false", "No", "off"] {
            assert!(!parse_flag("full", Some(value)).unwrap(), "{value:?}");
        }
    }

    #[test]
    fn full_is_false_when_absent() {
        assert!(!parse_flag("full", None).unwrap());
    }

    #[test]
    fn unknown_flag_values_are_rejected_with_the_field_name() {
        let error = parse_flag("full", Some("maybe")).unwrap_err();
        let rendered = format!("{error:?}");
        assert!(rendered.contains("full"), "{rendered}");
    }

    /// 缺 Key 是本地配置问题，不能被误判成上游 502 并把原因藏起来。
    #[test]
    fn missing_config_is_not_reported_as_upstream() {
        let error = anyhow::Error::new(crate::openai::MissingConfig(
            "EMBEDDING_API_KEY is required".to_owned(),
        ));
        match AppError::from(error) {
            AppError::NotConfigured(message) => {
                assert!(message.contains("EMBEDDING_API_KEY"), "{message}");
            }
            other => panic!("应归类为 NotConfigured，实际: {other:?}"),
        }
    }

    #[test]
    fn remote_failures_are_reported_as_upstream() {
        let error = anyhow::Error::new(crate::openai::UpstreamError(
            "API request returned an error status 429: slow down".to_owned(),
        ));
        assert!(matches!(AppError::from(error), AppError::Upstream(_)));
    }

    #[test]
    fn local_failures_are_internal() {
        let error = anyhow::anyhow!("could not read /etc/secret/config.toml");
        assert!(matches!(AppError::from(error), AppError::Internal(_)));
    }

    /// 5xx 默认隐藏细节，但配置提示必须原样回显，否则用户无从下手。
    #[tokio::test]
    async fn not_configured_message_is_visible_to_the_caller() {
        let response =
            AppError::NotConfigured("EMBEDDING_API_KEY is required".to_owned()).into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["error"], "not_configured");
        assert!(
            parsed["message"]
                .as_str()
                .unwrap_or_default()
                .contains("EMBEDDING_API_KEY"),
            "配置提示应回显给调用方，实际: {parsed}"
        );
    }

    /// 本地故障仍然不外泄细节（可能包含路径）。
    #[tokio::test]
    async fn internal_error_details_are_hidden() {
        let response =
            AppError::Internal("could not read /etc/secret".to_owned()).into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["message"], "internal server error");
    }

    /// 相对路径不接受：预览/打开接口只认索引里保存的绝对路径。
    #[test]
    fn relative_paths_are_rejected_before_touching_the_filesystem() {
        let error = normalize_requested_path("notes/readme.md").unwrap_err();
        assert!(matches!(error, AppError::BadRequest(message) if message.contains("absolute")));
    }

    /// 空路径是明确的 400，而不是读到当前目录。
    #[test]
    fn blank_paths_are_rejected() {
        let error = normalize_requested_path("   ").unwrap_err();
        assert!(matches!(error, AppError::BadRequest(message) if message.contains("empty")));
    }

    /// 不存在的路径不能被当作可预览文件。
    #[test]
    fn missing_files_are_rejected() {
        let error = normalize_requested_path("/definitely/not/here.md").unwrap_err();
        assert!(
            matches!(error, AppError::BadRequest(message) if message.contains("could not access"))
        );
    }

    /// 目录也必须拒绝，否则等于给了遍历目录的入口。
    #[test]
    fn directories_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let raw = directory.path().to_str().unwrap();
        let error = normalize_requested_path(raw).unwrap_err();
        assert!(matches!(error, AppError::BadRequest(message) if message.contains("not a file")));
    }

    /// 正常文件返回 canonicalize 后的绝对路径，与索引里的路径形式一致。
    #[test]
    fn existing_files_are_canonicalized() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("note.md");
        std::fs::write(&path, "# note").unwrap();

        let normalized = normalize_requested_path(path.to_str().unwrap()).unwrap();
        assert!(normalized.is_absolute());
        assert_eq!(normalized, path.canonicalize().unwrap());
    }

    /// docx 预览必须返回抽取后的文本，而不是把 ZIP 当 UTF-8 读。
    ///
    /// 线上真实故障：已索引的 `.docx` 点开预览时 `read_to_string` 直接报
    /// `stream did not contain valid UTF-8`，接口返回 500。
    #[cfg(feature = "docx")]
    #[test]
    fn docx_preview_returns_extracted_text() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/basic.docx");
        let content = read_preview_content(&fixture)
            .expect("读取预览不应失败")
            .expect("docx 应有可预览文本");
        assert!(
            content.contains("第一段：这是中文测试，包含标点。"),
            "{content}"
        );
    }

    /// 抽取不出文本的文件（扫描件 PDF）应作为可读错误返回，而不是 500。
    #[cfg(feature = "pdf")]
    #[test]
    fn empty_pdf_preview_reports_no_text() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/empty.pdf");
        let error = read_preview_content(&fixture)
            .expect("读取预览不应失败")
            .expect_err("空 PDF 不应返回正文");
        assert!(error.contains("no extractable text"), "{error}");
    }

    /// 非 UTF-8 的文本文件应给出明确错误，而不是把二进制当字符串。
    #[test]
    fn non_utf8_text_preview_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bad.txt");
        std::fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        let error = read_preview_content(&path)
            .expect("读取预览不应失败")
            .expect_err("非 UTF-8 文本应被拒绝");
        assert!(error.contains("not valid UTF-8"), "{error}");
    }

    /// `open_with_system` 应把路径作为**单个参数**交给系统命令，不拼 shell。
    ///
    /// 用临时目录里的假 `open`/`xdg-open` 脚本记录收到的参数：既执行了真实调用
    /// 路径，又不会在桌面上弹应用。含空格的文件名同时验证了参数没有被拆分。
    #[cfg(unix)]
    #[test]
    fn open_with_system_passes_the_path_as_one_argument() {
        use std::os::unix::fs::PermissionsExt;

        static PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = PATH_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        #[cfg(target_os = "macos")]
        let command_name = "open";
        #[cfg(all(unix, not(target_os = "macos")))]
        let command_name = "xdg-open";

        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join(command_name);
        let log = directory.path().join("args.txt");
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let target = directory.path().join("带 空格.md");
        std::fs::write(&target, "# note").unwrap();

        let original_path = std::env::var_os("PATH").unwrap_or_default();
        // SAFETY: 本进程内只有该测试修改 PATH，且已持有互斥锁。
        unsafe { std::env::set_var("PATH", directory.path()) };
        let result = open_with_system(&target);
        unsafe { std::env::set_var("PATH", original_path) };

        result.unwrap();
        let recorded = std::fs::read_to_string(&log).unwrap();
        assert_eq!(recorded.trim_end(), target.to_str().unwrap());
    }
}
