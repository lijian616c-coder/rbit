use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use axum::extract::State;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;

use crate::engine::{AddLinkMode, EngineCommand};
use crate::http_dl::HttpRequestHeaders;

#[derive(Clone)]
struct BridgeState {
    cmd_tx: UnboundedSender<EngineCommand>,
    download_dir: Arc<RwLock<String>>,
}

#[derive(Serialize)]
struct PingResponse {
    ok: bool,
    app: &'static str,
    version: &'static str,
    download_dir: String,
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

/// 启动仅监听 `127.0.0.1:<port>` 的本地浏览器扩展桥接服务
pub async fn spawn_bridge_server(
    port: u16,
    cmd_tx: UnboundedSender<EngineCommand>,
    download_dir: Arc<RwLock<String>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> anyhow::Result<SocketAddr> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;

    let state = BridgeState {
        cmd_tx,
        download_dir,
    };

    let app = Router::new()
        .route("/api/ping", get(handle_ping).options(handle_options))
        .route("/api/add", post(handle_add).options(handle_options))
        .route(
            "/api/add_batch",
            post(handle_add_batch).options(handle_options),
        )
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
        let bound = spawn_bridge_server(0, tx, dl_dir, shut_rx).await.unwrap();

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
}
