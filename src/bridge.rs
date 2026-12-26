use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use axum::extract::{DefaultBodyLimit, State};
#[cfg(feature = "baidu")]
use axum::http::HeaderMap;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;

#[cfg(feature = "baidu")]
use crate::baidu::BaiduCommand;
use crate::engine::{AddLinkMode, EngineCommand};
use crate::format::format_bytes;
use crate::http_dl::{HttpRequestHeaders, sanitize_filename};

#[derive(Clone)]
struct BridgeState {
    cmd_tx: UnboundedSender<EngineCommand>,
    download_dir: Arc<RwLock<String>>,
    baidu_logged_in: Arc<AtomicBool>,
}

#[derive(Serialize)]
struct PingResponse {
    ok: bool,
    app: &'static str,
    version: &'static str,
    download_dir: String,
    baidu_enabled: bool,
    baidu_logged_in: bool,
}

#[derive(Debug, Deserialize)]
pub struct AddSingleRequest {
    pub url: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub cookies_txt: Option<String>,
    #[serde(default)]
    pub video_quality: Option<String>,
    #[serde(default)]
    pub output_folder: Option<String>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub http_threads: Option<usize>,
    #[serde(default)]
    pub resolve_html_image: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct AddBatchRequest {
    pub items: Vec<AddSingleRequest>,
    #[serde(default)]
    pub output_folder: Option<String>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub http_threads: Option<usize>,
    #[serde(default)]
    pub resolve_html_image: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct SaveTextRequest {
    pub filename: String,
    pub content: String,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub output_folder: Option<String>,
}

#[derive(Serialize)]
struct SaveTextResponse {
    ok: bool,
    filename: String,
    saved_path: String,
    bytes: usize,
    message: String,
}

#[derive(Serialize)]
struct ActionResponse {
    ok: bool,
    accepted: usize,
    message: String,
}

fn parse_mode(s: Option<&str>) -> AddLinkMode {
    match s.map(|v| v.to_ascii_lowercase()).as_deref() {
        Some("bt") | Some("torrent") | Some("magnet") => AddLinkMode::Bt,
        Some("http") | Some("https") => AddLinkMode::Http,
        Some("video") | Some("yt-dlp") | Some("ytdlp") => AddLinkMode::Video,
        _ => AddLinkMode::Auto,
    }
}

fn with_cors(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type"),
    );
    resp
}

async fn handle_options() -> Response {
    with_cors(StatusCode::NO_CONTENT.into_response())
}

#[cfg(feature = "baidu")]
#[derive(Debug, Deserialize)]
pub struct BaiduSessionSyncRequest {
    pub cookie_header: String,
}

#[cfg(feature = "baidu")]
#[derive(Debug, Deserialize)]
pub struct BaiduShareRequest {
    pub url: String,
    #[serde(default)]
    pub pwd: Option<String>,
    #[serde(default)]
    pub bdclnd: Option<String>,
    #[serde(default = "default_true")]
    pub open: bool,
}

#[cfg(feature = "baidu")]
fn default_true() -> bool {
    true
}

/// 仅允许浏览器扩展 Origin（chrome-extension:// / moz-extension:// / extension://），拒绝普通网页与无 Origin 请求
#[cfg(feature = "baidu")]
fn extension_origin(headers: &HeaderMap) -> Option<&str> {
    let origin = headers.get(header::ORIGIN)?.to_str().ok()?.trim();
    if origin.starts_with("chrome-extension://")
        || origin.starts_with("moz-extension://")
        || origin.starts_with("extension://")
    {
        Some(origin)
    } else {
        None
    }
}

#[cfg(feature = "baidu")]
fn with_ext_cors(mut resp: Response, origin: Option<&str>) -> Response {
    let headers = resp.headers_mut();
    if let Some(o) = origin
        && let Ok(hv) = HeaderValue::from_str(o)
    {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
    }
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("POST, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type"),
    );
    resp
}

#[cfg(feature = "baidu")]
async fn handle_baidu_options(headers: HeaderMap) -> Response {
    let origin = extension_origin(&headers);
    if origin.is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    with_ext_cors(StatusCode::NO_CONTENT.into_response(), origin)
}

#[cfg(feature = "baidu")]
async fn handle_baidu_session(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    Json(req): Json<BaiduSessionSyncRequest>,
) -> Response {
    let Some(origin) = extension_origin(&headers) else {
        return (
            StatusCode::FORBIDDEN,
            Json(ActionResponse {
                ok: false,
                accepted: 0,
                message: "仅允许清流浏览器扩展同步登录态".to_string(),
            }),
        )
            .into_response();
    };
    if req.cookie_header.trim().is_empty() {
        return with_ext_cors(
            (
                StatusCode::BAD_REQUEST,
                Json(ActionResponse {
                    ok: false,
                    accepted: 0,
                    message: "cookie_header 不能为空".to_string(),
                }),
            )
                .into_response(),
            Some(origin),
        );
    }
    let _ = state.cmd_tx.send(EngineCommand::Baidu(
        BaiduCommand::SyncSessionFromExtension {
            cookie_header: req.cookie_header,
        },
    ));
    // 绝不在响应中回显任何 Cookie/凭证内容
    with_ext_cors(
        Json(ActionResponse {
            ok: true,
            accepted: 1,
            message: "已接收百度网盘登录态同步".to_string(),
        })
        .into_response(),
        Some(origin),
    )
}

#[cfg(feature = "baidu")]
async fn handle_baidu_share(
    State(state): State<BridgeState>,
    headers: HeaderMap,
    Json(req): Json<BaiduShareRequest>,
) -> Response {
    let Some(origin) = extension_origin(&headers) else {
        return (
            StatusCode::FORBIDDEN,
            Json(ActionResponse {
                ok: false,
                accepted: 0,
                message: "仅允许清流浏览器扩展发送分享链接".to_string(),
            }),
        )
            .into_response();
    };
    let trimmed = req.url.trim().to_string();
    if trimmed.is_empty() {
        return with_ext_cors(
            (
                StatusCode::BAD_REQUEST,
                Json(ActionResponse {
                    ok: false,
                    accepted: 0,
                    message: "url 不能为空".to_string(),
                }),
            )
                .into_response(),
            Some(origin),
        );
    }
    let _ = state
        .cmd_tx
        .send(EngineCommand::Baidu(BaiduCommand::ShareOpen {
            text: trimmed,
            pwd: req.pwd.filter(|s| !s.trim().is_empty()),
            bdclnd: req.bdclnd.filter(|s| !s.trim().is_empty()),
            activate_window: req.open,
        }));
    with_ext_cors(
        Json(ActionResponse {
            ok: true,
            accepted: 1,
            message: "已在清流下载中打开分享链接".to_string(),
        })
        .into_response(),
        Some(origin),
    )
}

async fn handle_ping(State(state): State<BridgeState>) -> Response {
    let dir = state
        .download_dir
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();
    with_cors(
        Json(PingResponse {
            ok: true,
            app: "rbit",
            version: env!("CARGO_PKG_VERSION"),
            download_dir: dir,
            baidu_enabled: cfg!(feature = "baidu"),
            baidu_logged_in: state.baidu_logged_in.load(Ordering::Relaxed),
        })
        .into_response(),
    )
}

async fn handle_add(
    State(state): State<BridgeState>,
    Json(req): Json<AddSingleRequest>,
) -> Response {
    let trimmed = req.url.trim().to_string();
    if trimmed.is_empty() {
        return with_cors(
            (
                StatusCode::BAD_REQUEST,
                Json(ActionResponse {
                    ok: false,
                    accepted: 0,
                    message: "url 不能为空".to_string(),
                }),
            )
                .into_response(),
        );
    }

    let _ = state.cmd_tx.send(EngineCommand::AddLink {
        url: trimmed,
        mode: parse_mode(req.mode.as_deref()),
        output_folder: req.output_folder.filter(|s| !s.trim().is_empty()),
        paused: req.paused,
        http_threads: req.http_threads,
        headers: HttpRequestHeaders {
            referer: req.referer,
            user_agent: req.user_agent,
            cookie: req.cookie,
        },
        suggested_filename: req.filename.filter(|s| !s.trim().is_empty()),
        resolve_html_image: req.resolve_html_image,
        video_quality: req.video_quality.filter(|s| !s.trim().is_empty()),
        cookies_txt: req.cookies_txt.filter(|s| !s.trim().is_empty()),
    });

    with_cors(
        Json(ActionResponse {
            ok: true,
            accepted: 1,
            message: "已发送到 rbit 下载队列".to_string(),
        })
        .into_response(),
    )
}

async fn handle_add_batch(
    State(state): State<BridgeState>,
    Json(req): Json<AddBatchRequest>,
) -> Response {
    let shared_dir = req.output_folder.filter(|s| !s.trim().is_empty());
    let mut accepted = 0usize;

    for item in req.items {
        let trimmed = item.url.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let dir = item
            .output_folder
            .filter(|s| !s.trim().is_empty())
            .or_else(|| shared_dir.clone());
        let _ = state.cmd_tx.send(EngineCommand::AddLink {
            url: trimmed,
            mode: parse_mode(item.mode.as_deref()),
            output_folder: dir,
            paused: item.paused || req.paused,
            http_threads: item.http_threads.or(req.http_threads),
            headers: HttpRequestHeaders {
                referer: item.referer,
                user_agent: item.user_agent,
                cookie: item.cookie,
            },
            suggested_filename: item.filename.filter(|s| !s.trim().is_empty()),
            resolve_html_image: item.resolve_html_image.or(req.resolve_html_image),
            video_quality: item.video_quality.filter(|s| !s.trim().is_empty()),
            cookies_txt: item.cookies_txt.filter(|s| !s.trim().is_empty()),
        });
        accepted += 1;
    }

    with_cors(
        Json(ActionResponse {
            ok: accepted > 0,
            accepted,
            message: format!("已批量发送 {accepted} 个任务到 rbit"),
        })
        .into_response(),
    )
}

fn ensure_text_extension(raw_name: &str, format: Option<&str>) -> String {
    let ext = match format.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("md") | Some("markdown") => "md",
        _ => "txt",
    };
    let clean = sanitize_filename(raw_name);
    let trimmed = if clean.chars().count() > 120 {
        clean.chars().take(120).collect::<String>()
    } else {
        clean
    };
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with(".txt") || lower.ends_with(".md") || lower.ends_with(".markdown") {
        trimmed
    } else {
        format!("{trimmed}.{ext}")
    }
}

fn unique_text_path(dir: &Path, filename: &str) -> PathBuf {
    let first = dir.join(filename);
    if !first.exists() {
        return first;
    }
    let stem = first
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("extracted");
    let ext = first.extension().and_then(|e| e.to_str()).unwrap_or("txt");
    for i in 1..10_000 {
        let cand = dir.join(format!("{stem} ({i}).{ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    dir.join(format!("{stem}_copy.{ext}"))
}

async fn handle_save_text(
    State(state): State<BridgeState>,
    Json(req): Json<SaveTextRequest>,
) -> Response {
    if req.content.trim().is_empty() {
        return with_cors(
            (
                StatusCode::BAD_REQUEST,
                Json(SaveTextResponse {
                    ok: false,
                    filename: String::new(),
                    saved_path: String::new(),
                    bytes: 0,
                    message: "提取的文本内容为空，未保存".to_string(),
                }),
            )
                .into_response(),
        );
    }

    let base_dir = req
        .output_folder
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let dir = state
                .download_dir
                .read()
                .map(|g| g.clone())
                .unwrap_or_else(|_| ".".to_string());
            PathBuf::from(dir)
        });

    if let Err(e) = tokio::fs::create_dir_all(&base_dir).await {
        return with_cors(
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(SaveTextResponse {
                    ok: false,
                    filename: String::new(),
                    saved_path: String::new(),
                    bytes: 0,
                    message: format!("创建保存目录失败: {e}"),
                }),
            )
                .into_response(),
        );
    }

    let name_seed = if req.filename.trim().is_empty() {
        "网页正文"
    } else {
        req.filename.trim()
    };
    let final_filename = ensure_text_extension(name_seed, req.format.as_deref());
    let target_path = unique_text_path(&base_dir, &final_filename);
    let actual_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&final_filename)
        .to_string();

    let tmp_path = target_path.with_extension("rbit_txt_tmp");
    let bytes = req.content.len();
    let write_res = match tokio::fs::write(&tmp_path, req.content.as_bytes()).await {
        Ok(_) => tokio::fs::rename(&tmp_path, &target_path).await,
        Err(e) => Err(e),
    };

    match write_res {
        Ok(_) => {
            let saved_path = target_path.to_string_lossy().into_owned();
            let _ = state.cmd_tx.send(EngineCommand::Notify {
                is_error: false,
                text: format!("已保存网页文字：{actual_name} ({})", format_bytes(bytes as u64)),
            });
            with_cors(
                Json(SaveTextResponse {
                    ok: true,
                    filename: actual_name,
                    saved_path: saved_path.clone(),
                    bytes,
                    message: format!("已保存到 {saved_path}"),
                })
                .into_response(),
            )
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            with_cors(
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(SaveTextResponse {
                        ok: false,
                        filename: actual_name,
                        saved_path: String::new(),
                        bytes: 0,
                        message: format!("写入文件失败: {e}"),
                    }),
                )
                    .into_response(),
            )
        }
    }
}

/// 启动仅监听 `127.0.0.1:<port>` 的本地浏览器扩展桥接服务
pub async fn spawn_bridge_server(
    port: u16,
    cmd_tx: UnboundedSender<EngineCommand>,
    download_dir: Arc<RwLock<String>>,
    baidu_logged_in: Arc<AtomicBool>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> anyhow::Result<SocketAddr> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;

    let state = BridgeState {
        cmd_tx,
        download_dir,
        baidu_logged_in,
    };

    let router = Router::new()
        .route("/api/ping", get(handle_ping).options(handle_options))
        .route("/api/add", post(handle_add).options(handle_options))
        .route(
            "/api/add_batch",
            post(handle_add_batch).options(handle_options),
        )
        .route(
            "/api/save_text",
            post(handle_save_text)
                .options(handle_options)
                .layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        );

    #[cfg(feature = "baidu")]
    let router = router
        .route(
            "/api/baidu/session",
            post(handle_baidu_session).options(handle_baidu_options),
        )
        .route(
            "/api/baidu/share",
            post(handle_baidu_share).options(handle_baidu_options),
        );

    let app = router
        .fallback(|method: Method| async move {
            if method == Method::OPTIONS {
                handle_options().await
            } else {
                with_cors(StatusCode::NOT_FOUND.into_response())
            }
        })
        .with_state(state);

    tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = shutdown_rx.changed().await;
        });
        if let Err(e) = server.await {
            tracing::warn!("浏览器桥接服务异常退出: {e:#}");
        }
    });

    tracing::info!("浏览器桥接服务已启动: http://{bound}");
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn test_bridge_ping_and_batch_add() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (shut_tx, shut_rx) = watch::channel(false);
        let dl_dir = Arc::new(RwLock::new("/tmp/rbit-downloads".to_string()));
        let baidu_in = Arc::new(AtomicBool::new(false));
        let bound = spawn_bridge_server(0, tx, dl_dir, baidu_in, shut_rx)
            .await
            .unwrap();

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let ping_resp = client
            .get(format!("http://{bound}/api/ping"))
            .send()
            .await
            .unwrap();
        assert_eq!(ping_resp.status(), StatusCode::OK);
        assert_eq!(
            ping_resp.headers().get("access-control-allow-origin").unwrap(),
            "*"
        );
        let ping_json: serde_json::Value = ping_resp.json().await.unwrap();
        assert_eq!(ping_json["ok"], true);
        assert_eq!(ping_json["app"], "rbit");

        let batch_resp = client
            .post(format!("http://{bound}/api/add_batch"))
            .json(&serde_json::json!({
                "items": [
                    { "url": "https://example.com/a.zip", "referer": "https://example.com/" },
                    { "url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567" }
                ],
                "http_threads": 6
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(batch_resp.status(), StatusCode::OK);
        let batch_json: serde_json::Value = batch_resp.json().await.unwrap();
        assert_eq!(batch_json["accepted"], 2);

        let cmd1 = rx.recv().await.unwrap();
        assert!(matches!(cmd1, EngineCommand::AddLink { .. }));
        let cmd2 = rx.recv().await.unwrap();
        assert!(matches!(cmd2, EngineCommand::AddLink { .. }));

        let _ = shut_tx.send(true);
    }

    #[tokio::test]
    async fn test_bridge_save_text_endpoint_writes_utf8_and_dedups_filename() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (shut_tx, shut_rx) = watch::channel(false);
        let tmp_dir = std::env::temp_dir().join(format!("rbit_save_text_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let dl_dir = Arc::new(RwLock::new(tmp_dir.to_string_lossy().into_owned()));
        let baidu_in = Arc::new(AtomicBool::new(false));
        let bound = spawn_bridge_server(0, tx, dl_dir, baidu_in, shut_rx)
            .await
            .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let resp1 = client
            .post(format!("http://{bound}/api/save_text"))
            .json(&serde_json::json!({
                "filename": "第一章: 起始/测试",
                "format": "md",
                "content": "# 第一章\n\n这是网页提取的正文内容。"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        let j1: serde_json::Value = resp1.json().await.unwrap();
        assert_eq!(j1["ok"], true);
        assert_eq!(j1["filename"], "第一章_ 起始_测试.md");
        let saved1 = std::fs::read_to_string(j1["saved_path"].as_str().unwrap()).unwrap();
        assert_eq!(saved1, "# 第一章\n\n这是网页提取的正文内容。");

        // 同名二次保存自动编号避免覆盖
        let resp2 = client
            .post(format!("http://{bound}/api/save_text"))
            .json(&serde_json::json!({
                "filename": "第一章: 起始/测试",
                "format": "md",
                "content": "第二份内容"
            }))
            .send()
            .await
            .unwrap();
        let j2: serde_json::Value = resp2.json().await.unwrap();
        assert_eq!(j2["filename"], "第一章_ 起始_测试 (1).md");

        let notify = rx.recv().await.unwrap();
        assert!(matches!(notify, EngineCommand::Notify { is_error: false, .. }));

        let _ = shut_tx.send(true);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[cfg(feature = "baidu")]
    #[tokio::test]
    async fn test_bridge_baidu_endpoints_enforce_extension_origin() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (shut_tx, shut_rx) = watch::channel(false);
        let dl_dir = Arc::new(RwLock::new("/tmp".to_string()));
        let baidu_in = Arc::new(AtomicBool::new(true));
        let bound = spawn_bridge_server(0, tx, dl_dir, baidu_in, shut_rx)
            .await
            .unwrap();

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // /api/ping 暴露登录状态布尔值（不含任何凭证）
        let ping_text = client
            .get(format!("http://{bound}/api/ping"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let ping: serde_json::Value = serde_json::from_str(&ping_text).unwrap();
        assert_eq!(ping["baidu_enabled"], true);
        assert_eq!(ping["baidu_logged_in"], true);

        // 1. 普通网页 Origin 必须被 403 拒绝
        let evil = client
            .post(format!("http://{bound}/api/baidu/session"))
            .header("Origin", "https://evil.example")
            .header("Content-Type", "application/json")
            .body(r#"{"cookie_header":"BDUSS=secret12345678901234567890"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(evil.status(), StatusCode::FORBIDDEN);

        // 2. 缺失 Origin 也必须被 403 拒绝
        let no_origin = client
            .post(format!("http://{bound}/api/baidu/share"))
            .header("Content-Type", "application/json")
            .body(r#"{"url":"https://pan.baidu.com/s/1abc"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(no_origin.status(), StatusCode::FORBIDDEN);

        // 3. 合法扩展 Origin 放行且响应不回显凭证
        let ok_sess = client
            .post(format!("http://{bound}/api/baidu/session"))
            .header("Origin", "chrome-extension://abcdefghijklmnop")
            .header("Content-Type", "application/json")
            .body(r#"{"cookie_header":"BDUSS=secret12345678901234567890; STOKEN=tok"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(ok_sess.status(), StatusCode::OK);
        let body = ok_sess.text().await.unwrap();
        assert!(!body.contains("secret12345678901234567890"));
        assert!(matches!(
            rx.recv().await.unwrap(),
            EngineCommand::Baidu(BaiduCommand::SyncSessionFromExtension { .. })
        ));

        let ok_share = client
            .post(format!("http://{bound}/api/baidu/share"))
            .header("Origin", "chrome-extension://abcdefghijklmnop")
            .header("Content-Type", "application/json")
            .body(r#"{"url":"https://pan.baidu.com/s/1abc","pwd":"x9y8","bdclnd":"c1","open":true}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(ok_share.status(), StatusCode::OK);
        assert!(matches!(
            rx.recv().await.unwrap(),
            EngineCommand::Baidu(BaiduCommand::ShareOpen { activate_window: true, .. })
        ));

        let _ = shut_tx.send(true);
    }
}
