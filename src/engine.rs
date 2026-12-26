use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
#[cfg(feature = "baidu")]
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use librqbit::api::{ApiTorrentListOpts, TorrentIdOrHash};
use librqbit::dht::DhtPersistenceConfig;
use librqbit::http_api_types::PeerStatsFilter;
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, Api, ConnectionOptions, DhtSessionConfig,
    ListenerMode, ListenerOptions, Session, SessionOptions, SessionPersistenceConfig,
    TorrentStatsState,
};
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::sync::watch;
use url::form_urlencoded;

#[cfg(feature = "baidu")]
use crate::baidu::{BaiduCommand, BaiduManager, BaiduViewState, is_baidu_share_url};
use crate::bridge::spawn_bridge_server;
use crate::bt_history::{BtCompletedStore, CompletedBtRecord};
use crate::config::AppConfig;
use crate::format::kib_to_bps;
use crate::http_dl::{
    HttpAddOutcome, HttpManager, HttpRequestHeaders, HttpTaskSnapshot, HttpTaskSource,
    HttpTaskStatus, fetch_torrent_bytes, is_probable_torrent_url,
};
use crate::magnet_boost::{
    MagnetBoostOutcome, boost_magnet_resolution, dht_bootstrap_addrs, normalize_bt_socks_proxy,
    parse_magnet_target,
};
use crate::trackers::{
    TrackerSyncResult, fetch_public_trackers, load_cached_or_fallback, merge_trackers, to_url_set,
};
use crate::video_dl::{
    VideoManager, VideoTaskSnapshot, VideoTaskStatus, VideoToolsStatus, download_or_update_yt_dlp,
    is_probable_video_site_url,
};
use crate::wechat_channels::{WeChatChannelsManager, WeChatChannelsSnapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskKey {
    Bt(usize),
    BtArchived(u64),
    Http(u64),
    Video(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskProtocol {
    Bt,
    Http,
    Video,
    Pan,
}

impl TaskProtocol {
    pub fn label(self) -> &'static str {
        match self {
            Self::Bt => "BT",
            Self::Http => "HTTP",
            Self::Video => "视频",
            Self::Pan => "网盘",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddLinkMode {
    Auto,
    Bt,
    Http,
    Video,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatusKind {
    Initializing,
    Downloading,
    Merging,
    Seeding,
    Completed,
    Paused,
    Error,
}

impl TaskStatusKind {
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Initializing => "解析/校验",
            Self::Downloading => "下载中",
            Self::Merging => "合并转码",
            Self::Seeding => "做种中",
            Self::Completed => "已完成",
            Self::Paused => "已暂停",
            Self::Error => "出错",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TaskRowView {
    pub key: TaskKey,
    pub protocol: TaskProtocol,
    /// BT 为 InfoHash，HTTP 为原始下载 URL
    pub source_id: String,
    pub name: String,
    pub output_folder: String,
    pub status: TaskStatusKind,
    pub error: Option<String>,
    pub progress_bytes: u64,
    pub total_bytes: u64,
    pub uploaded_bytes: u64,
    pub finished: bool,
    pub download_speed_bps: u64,
    pub upload_speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub conn_summary: String,
    pub live_peers: u32,
    pub live_seeders: u32,
    pub seen_peers: u32,
    pub total_pieces: u32,
    pub downloaded_pieces: u64,
}

impl TaskRowView {
    pub fn progress_fraction(&self) -> f32 {
        if self.total_bytes == 0 {
            if self.finished { 1.0 } else { 0.0 }
        } else {
            (self.progress_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        }
    }
}

#[derive(Debug, Clone)]
pub struct TorrentFileView {
    pub index: usize,
    pub name: String,
    pub length: u64,
    pub progress_bytes: u64,
    pub included: bool,
}

#[derive(Debug, Clone)]
pub struct PeerRowView {
    pub addr: String,
    pub client_name: String,
    pub conn_kind: String,
    pub state: String,
    pub fetched_bytes: u64,
    pub uploaded_bytes: u64,
    pub checked_pieces: u32,
    pub errors: u32,
}

#[derive(Debug, Clone)]
pub struct TorrentDetailView {
    pub id: usize,
    pub files: Vec<TorrentFileView>,
    pub peers: Vec<PeerRowView>,
    pub trackers: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum SelectedDetailView {
    Bt(TorrentDetailView),
    Http(HttpTaskSnapshot),
    Video(VideoTaskSnapshot),
}

#[derive(Debug, Clone, Default)]
pub struct GlobalStatsView {
    pub download_speed_bps: u64,
    pub upload_speed_bps: u64,
    pub fetched_bytes: u64,
    pub uploaded_bytes: u64,
    pub live_tcp: u32,
    pub live_utp: u32,
    pub live_seeders: u32,
    pub uptime_seconds: u64,
    pub listen_addr: String,
    pub dht_nodes: Option<usize>,
    pub bridge_addr: Option<String>,
    pub video_yt_dlp_ready: bool,
    pub video_ffmpeg_ready: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TrackerStateView {
    pub public_trackers: Vec<String>,
    pub active_count: usize,
    pub syncing: bool,
    pub last_status: String,
}

#[derive(Debug, Clone)]
pub struct PendingAddView {
    pub id: u64,
    pub label: String,
    pub full_url: String,
    pub stage: String,
    pub started_at: Instant,
}

#[derive(Debug, Clone)]
pub struct ToastMessage {
    pub is_error: bool,
    pub text: String,
    pub created_at: Instant,
}

#[derive(Debug, Clone, Default)]
pub struct EngineSnapshot {
    pub ready: bool,
    pub init_error: Option<String>,
    pub global: GlobalStatsView,
    pub tasks: Vec<TaskRowView>,
    pub selected_detail: Option<SelectedDetailView>,
    pub trackers: TrackerStateView,
    pub wechat: WeChatChannelsSnapshot,
    pub pending_adds: Vec<PendingAddView>,
    pub toasts: VecDeque<ToastMessage>,
}

pub enum EngineCommand {
    TorrentSearch(crate::torrent_search::Request),
    #[cfg(feature = "baidu")]
    Baidu(BaiduCommand),
    AddLink {
        url: String,
        mode: AddLinkMode,
        output_folder: Option<String>,
        paused: bool,
        http_threads: Option<usize>,
        headers: HttpRequestHeaders,
        suggested_filename: Option<String>,
        resolve_html_image: Option<bool>,
        video_quality: Option<String>,
        cookies_txt: Option<String>,
    },
    AddTorrentFile {
        filename: String,
        bytes: Vec<u8>,
        output_folder: Option<String>,
        paused: bool,
    },
    Pause(TaskKey),
    Resume(TaskKey),
    PauseAll,
    ResumeAll,
    Delete {
        key: TaskKey,
        delete_files: bool,
    },
    DeleteBatch {
        keys: Vec<TaskKey>,
        delete_files: bool,
    },
    CancelPendingAdd(u64),
    CancelAllPendingAdds,
    Notify {
        is_error: bool,
        text: String,
    },
    UpdateOnlyFiles {
        id: usize,
        file_indices: HashSet<usize>,
    },
    SelectTask(Option<TaskKey>),
    RefreshTrackers,
    UpdateYtDlp,
    StartWeChatSniffer,
    StopWeChatSniffer,
    RestoreSystemProxy,
    ApplyRateLimits {
        download_kib: u32,
        upload_kib: u32,
    },
    UpdateConfig(AppConfig),
    Shutdown,
}

/// UI 线程持有的轻量句柄，与后台 Tokio 引擎完全异步解耦
pub struct EngineHandle {
    tx: UnboundedSender<EngineCommand>,
    snapshot: Arc<RwLock<EngineSnapshot>>,
    repaint_ctx: Arc<RwLock<Option<eframe::egui::Context>>>,
    window_activator: Arc<RwLock<Option<Arc<dyn Fn() + Send + Sync>>>>,
    #[cfg(feature = "baidu")]
    baidu_state: Arc<RwLock<BaiduViewState>>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl EngineHandle {
    #[cfg(test)]
    pub fn test_channel() -> (Self, mpsc::UnboundedReceiver<EngineCommand>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let handle = Self {
            tx,
            snapshot: Default::default(),
            repaint_ctx: Default::default(),
            window_activator: Default::default(),
            #[cfg(feature = "baidu")]
            baidu_state: Default::default(),
            runtime: None,
        };
        (handle, rx)
    }

    pub fn start(initial_config: AppConfig) -> anyhow::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("rbit-engine")
            .build()
            .context("创建 Tokio 运行时失败")?;

        let (tx, rx) = mpsc::unbounded_channel();
        let snapshot = Arc::new(RwLock::new(EngineSnapshot::default()));
        let repaint_ctx = Arc::new(RwLock::new(None));
        let window_activator: Arc<RwLock<Option<Arc<dyn Fn() + Send + Sync>>>> =
            Arc::new(RwLock::new(None));
        #[cfg(feature = "baidu")]
        let baidu_state = Arc::new(RwLock::new(BaiduViewState::default()));

        let snap_clone = snapshot.clone();
        let ctx_clone = repaint_ctx.clone();
        let activator_clone = window_activator.clone();
        #[cfg(feature = "baidu")]
        let baidu_state_clone = baidu_state.clone();
        let tx_clone = tx.clone();

        runtime.spawn(async move {
            run_engine_loop(
                initial_config,
                rx,
                tx_clone,
                snap_clone,
                ctx_clone,
                activator_clone,
                #[cfg(feature = "baidu")]
                baidu_state_clone,
            )
            .await;
        });

        Ok(Self {
            tx,
            snapshot,
            repaint_ctx,
            window_activator,
            #[cfg(feature = "baidu")]
            baidu_state,
            runtime: Some(runtime),
        })
    }

    pub fn set_egui_ctx(&self, ctx: eframe::egui::Context) {
        if let Ok(mut guard) = self.repaint_ctx.write() {
            *guard = Some(ctx);
        }
    }

    pub fn set_window_activator(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.window_activator.write() {
            *guard = Some(cb);
        }
    }

    #[cfg(feature = "baidu")]
    pub fn baidu_state(&self) -> Arc<RwLock<BaiduViewState>> {
        self.baidu_state.clone()
    }

    pub fn send(&self, cmd: EngineCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn sender(&self) -> UnboundedSender<EngineCommand> {
        self.tx.clone()
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        self.snapshot
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn shutdown(&mut self) {
        let _ = self.tx.send(EngineCommand::Shutdown);
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_secs(3));
        }
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn request_repaint(repaint_ctx: &Arc<RwLock<Option<eframe::egui::Context>>>) {
    if let Ok(guard) = repaint_ctx.read()
        && let Some(ctx) = guard.as_ref()
    {
        ctx.request_repaint();
    }
}

fn push_toast(
    snapshot: &Arc<RwLock<EngineSnapshot>>,
    repaint_ctx: &Arc<RwLock<Option<eframe::egui::Context>>>,
    is_error: bool,
    text: impl Into<String>,
) {
    if let Ok(mut g) = snapshot.write() {
        g.toasts.push_back(ToastMessage {
            is_error,
            text: text.into(),
            created_at: Instant::now(),
        });
        while g.toasts.len() > 6 {
            g.toasts.pop_front();
        }
    }
    request_repaint(repaint_ctx);
}

fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .user_agent(format!(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) rbit/{}",
            env!("CARGO_PKG_VERSION")
        ))
        .build()
        .unwrap_or_default()
}

/// 将公共/自定义 Tracker 安全注入磁力链接（若是 40 位裸 info_hash 会先自动转为标准 magnet）
pub fn prepare_magnet_url(raw: &str, extra_trackers: &[String]) -> String {
    let trimmed = raw.trim();
    let base = if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("magnet:?xt=urn:btih:{trimmed}")
    } else {
        trimmed.to_string()
    };

    if !base.starts_with("magnet:") || extra_trackers.is_empty() {
        return base;
    }

    let existing_lower = base.to_ascii_lowercase();
    let mut result = base;
    let mut has_query = result.contains('?');

    for tracker in extra_trackers {
        let encoded: String = form_urlencoded::byte_serialize(tracker.as_bytes()).collect();
        if existing_lower.contains(&encoded.to_ascii_lowercase())
            || existing_lower.contains(&tracker.to_ascii_lowercase())
        {
            continue;
        }
        if has_query {
            result.push('&');
        } else {
            result.push('?');
            has_query = true;
        }
        result.push_str("tr=");
        result.push_str(&encoded);
    }

    result
}

async fn create_session(
    config: &AppConfig,
    initial_trackers: &[String],
) -> anyhow::Result<Arc<Session>> {
    std::fs::create_dir_all(&config.download_dir)
        .with_context(|| format!("创建下载目录失败: {}", config.download_dir.display()))?;
    let session_dir = AppConfig::session_persistence_dir();
    std::fs::create_dir_all(&session_dir)
        .with_context(|| format!("创建会话目录失败: {}", session_dir.display()))?;

    let listen_addr = if config.ipv4_only {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, config.listen_port))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, config.listen_port))
    };

    let listen_mode = if config.enable_utp {
        ListenerMode::TcpAndUtp
    } else {
        ListenerMode::TcpOnly
    };

    let bt_connect_proxy = if config.bt_proxy_enabled {
        match normalize_bt_socks_proxy(&config.bt_proxy_url) {
            Ok(proxy) => {
                tracing::info!("BT 引擎将通过 SOCKS5 代理出站: {proxy}");
                Some(proxy)
            }
            Err(e) => {
                tracing::warn!("BT SOCKS5 代理配置无效，已回退直连: {e:#}");
                None
            }
        }
    } else {
        None
    };

    let make_opts = |addr: SocketAddr| SessionOptions {
        dht: if config.enable_dht {
            Some(DhtSessionConfig {
                bootstrap_addrs: Some(dht_bootstrap_addrs()),
                persistence: Some(DhtPersistenceConfig {
                    config_filename: Some(AppConfig::dht_persistence_file()),
                    ..Default::default()
                }),
                ..Default::default()
            })
        } else {
            None
        },
        fastresume: true,
        persistence: Some(SessionPersistenceConfig::Json {
            folder: Some(AppConfig::session_persistence_dir()),
        }),
        listen: Some(ListenerOptions {
            mode: listen_mode,
            listen_addr: addr,
            enable_upnp_port_forwarding: config.enable_upnp,
            ipv4_only: config.ipv4_only,
            ..Default::default()
        }),
        connect: bt_connect_proxy.clone().map(|proxy_url| ConnectionOptions {
            enable_tcp: true,
            proxy_url: Some(proxy_url),
            peer_opts: None,
        }),
        ratelimits: LimitsConfig {
            download_bps: kib_to_bps(config.download_limit_kib),
            upload_bps: kib_to_bps(config.upload_limit_kib),
        },
        trackers: if config.auto_inject_trackers {
            to_url_set(initial_trackers)
        } else {
            HashSet::new()
        },
        peer_limit: if config.peer_limit > 0 {
            Some(config.peer_limit)
        } else {
            None
        },
        ipv4_only: config.ipv4_only,
        client_name_and_version: Some(format!("rbit {}", env!("CARGO_PKG_VERSION"))),
        ..Default::default()
    };

    // 优先绑定配置端口；如果端口已被占用，自动回退随机端口避免启动失败
    match Session::new_with_opts(config.download_dir.clone(), make_opts(listen_addr)).await {
        Ok(session) => Ok(session),
        Err(first_err) if config.listen_port != 0 => {
            tracing::warn!(
                "监听端口 {} 失败 ({first_err:#})，自动回退随机端口重试",
                config.listen_port
            );
            let fallback_addr = if config.ipv4_only {
                SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
            } else {
                SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
            };
            Session::new_with_opts(config.download_dir.clone(), make_opts(fallback_addr)).await
        }
        Err(e) => Err(e),
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_snapshot(
    api: &Api,
    http_mgr: &HttpManager,
    video_mgr: &VideoManager,
    wx_mgr: &WeChatChannelsManager,
    bt_archived: &[CompletedBtRecord],
    selected_key: Option<TaskKey>,
    public_trackers: &[String],
    custom_trackers: &[String],
    syncing_trackers: bool,
    tracker_status: &str,
    bridge_addr: Option<&str>,
    video_tools: &VideoToolsStatus,
    pending_adds: &[PendingAddView],
    existing_toasts: &VecDeque<ToastMessage>,
) -> EngineSnapshot {
    let session = api.session();
    let sess_stats = api.api_session_stats();
    let (http_tasks, http_total_dl_bps) = http_mgr.snapshot();
    let (video_tasks, video_total_dl_bps) = video_mgr.snapshot();

    let dht_nodes = api
        .api_dht_stats()
        .ok()
        .map(|s| s.routing_table_size + s.routing_table_size_v6);

    let listen_addr = session
        .listen_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|| "未监听".to_string());

    let global = GlobalStatsView {
        download_speed_bps: sess_stats
            .download_speed
            .as_bytes()
            .saturating_add(http_total_dl_bps)
            .saturating_add(video_total_dl_bps),
        upload_speed_bps: sess_stats.upload_speed.as_bytes(),
        fetched_bytes: sess_stats
            .counters
            .fetched_bytes
            .saturating_add(http_mgr.session_fetched_bytes())
            .saturating_add(video_mgr.session_fetched_bytes()),
        uploaded_bytes: sess_stats.counters.uploaded_bytes,
        live_tcp: sess_stats.peers.live_tcp,
        live_utp: sess_stats.peers.live_utp,
        live_seeders: sess_stats.peers.live_seeders,
        uptime_seconds: sess_stats.uptime_seconds,
        listen_addr,
        dht_nodes,
        bridge_addr: bridge_addr.map(|s| s.to_string()),
        video_yt_dlp_ready: video_tools.yt_dlp_path.is_some(),
        video_ffmpeg_ready: video_tools.ffmpeg_path.is_some(),
    };

    let list = api.api_torrent_list_ext(ApiTorrentListOpts { with_stats: true });
    let mut tasks = Vec::with_capacity(
        list.torrents.len() + bt_archived.len() + http_tasks.len() + video_tasks.len(),
    );

    // 1. 收集所有 BT 任务
    let mut live_bt_hashes = HashSet::new();
    for t in list.torrents {
        let Some(id) = t.id else { continue };
        live_bt_hashes.insert(t.info_hash.to_ascii_lowercase());
        let name = t
            .name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| format!("InfoHash {}", &t.info_hash[..8.min(t.info_hash.len())]));

        let (
            status,
            error,
            progress_bytes,
            total_bytes,
            uploaded_bytes,
            finished,
            download_speed_bps,
            upload_speed_bps,
            eta_secs,
            live_peers,
            live_seeders,
            seen_peers,
            downloaded_pieces,
        ) = if let Some(st) = t.stats {
            let status = match st.state {
                TorrentStatsState::Initializing { paused } => {
                    if paused {
                        TaskStatusKind::Paused
                    } else {
                        TaskStatusKind::Initializing
                    }
                }
                TorrentStatsState::Live => {
                    if st.finished {
                        TaskStatusKind::Seeding
                    } else {
                        TaskStatusKind::Downloading
                    }
                }
                TorrentStatsState::Paused => TaskStatusKind::Paused,
                TorrentStatsState::Error => TaskStatusKind::Error,
            };

            let (dl_bps, ul_bps, live_p, seeders, seen, dl_pieces) = if let Some(live) = st.live {
                (
                    live.download_speed.as_bytes(),
                    live.upload_speed.as_bytes(),
                    live.snapshot.peer_stats.live,
                    live.snapshot.peer_stats.live_seeders,
                    live.snapshot.peer_stats.seen,
                    live.snapshot.downloaded_and_checked_pieces,
                )
            } else {
                (0, 0, 0, 0, 0, 0)
            };

            let eta_secs = if st.finished {
                Some(0)
            } else if dl_bps > 0 && st.total_bytes > st.progress_bytes {
                Some((st.total_bytes - st.progress_bytes) / dl_bps)
            } else {
                None
            };

            (
                status,
                st.error,
                st.progress_bytes,
                st.total_bytes,
                st.uploaded_bytes,
                st.finished,
                dl_bps,
                ul_bps,
                eta_secs,
                live_p,
                seeders,
                seen,
                dl_pieces,
            )
        } else {
            (
                TaskStatusKind::Initializing,
                None,
                0,
                0,
                0,
                false,
                0,
                0,
                None,
                0,
                0,
                0,
                0,
            )
        };

        tasks.push(TaskRowView {
            key: TaskKey::Bt(id),
            protocol: TaskProtocol::Bt,
            source_id: t.info_hash,
            name,
            output_folder: t.output_folder,
            status,
            error,
            progress_bytes,
            total_bytes,
            uploaded_bytes,
            finished,
            download_speed_bps,
            upload_speed_bps,
            eta_secs,
            conn_summary: format!("{live_peers} ({live_seeders})"),
            live_peers,
            live_seeders,
            seen_peers,
            total_pieces: t.total_pieces,
            downloaded_pieces,
        });
    }

    // 2. 收集所有 HTTP/HTTPS 任务
    for h in &http_tasks {
        let status = match h.status {
            HttpTaskStatus::Probing => TaskStatusKind::Initializing,
            HttpTaskStatus::Downloading => TaskStatusKind::Downloading,
            HttpTaskStatus::Paused => TaskStatusKind::Paused,
            HttpTaskStatus::Completed => TaskStatusKind::Completed,
            HttpTaskStatus::Error => TaskStatusKind::Error,
        };
        let finished = h.status == HttpTaskStatus::Completed;
        let conn_summary = if h.active_threads > 0 {
            format!("{} 线程", h.active_threads)
        } else if h.accept_ranges {
            format!("{} 分片(续传)", h.segments.len())
        } else {
            "单流".to_string()
        };

        let (protocol, source_id) = match &h.source {
            Some(HttpTaskSource::BaiduPan { path, .. }) => (TaskProtocol::Pan, path.clone()),
            None => (TaskProtocol::Http, h.url.clone()),
        };

        tasks.push(TaskRowView {
            key: TaskKey::Http(h.id),
            protocol,
            source_id,
            name: h.filename.clone(),
            output_folder: h.output_folder.clone(),
            status,
            error: h.error.clone(),
            progress_bytes: h.progress_bytes,
            total_bytes: h.total_bytes,
            uploaded_bytes: 0,
            finished,
            download_speed_bps: h.download_speed_bps,
            upload_speed_bps: 0,
            eta_secs: h.eta_secs,
            conn_summary,
            live_peers: h.active_threads as u32,
            live_seeders: 0,
            seen_peers: h.segments.len() as u32,
            total_pieces: h.segments.len() as u32,
            downloaded_pieces: h
                .segments
                .iter()
                .filter(|s| s.total > 0 && s.downloaded >= s.total)
                .count() as u64,
        });
    }

    // 3. 收集所有视频站点任务（B站 / 抖音 / YouTube / m3u8 等）
    for v in &video_tasks {
        let status = match v.status {
            VideoTaskStatus::Preparing => TaskStatusKind::Initializing,
            VideoTaskStatus::Downloading => TaskStatusKind::Downloading,
            VideoTaskStatus::Merging => TaskStatusKind::Merging,
            VideoTaskStatus::Paused => TaskStatusKind::Paused,
            VideoTaskStatus::Completed => TaskStatusKind::Completed,
            VideoTaskStatus::Error => TaskStatusKind::Error,
        };
        let finished = v.status == VideoTaskStatus::Completed;
        let conn_summary = match v.quality.as_str() {
            "1080p" => "1080P MP4".to_string(),
            "720p" => "720P MP4".to_string(),
            "audio_mp3" => "仅音频 MP3".to_string(),
            _ => "最高画质".to_string(),
        };

        tasks.push(TaskRowView {
            key: TaskKey::Video(v.id),
            protocol: TaskProtocol::Video,
            source_id: v.url.clone(),
            name: v.title.clone(),
            output_folder: v.output_folder.clone(),
            status,
            error: v.error.clone(),
            progress_bytes: v.progress_bytes,
            total_bytes: v.total_bytes,
            uploaded_bytes: 0,
            finished,
            download_speed_bps: v.download_speed_bps,
            upload_speed_bps: 0,
            eta_secs: v.eta_secs,
            conn_summary,
            live_peers: 0,
            live_seeders: 0,
            seen_peers: 0,
            total_pieces: 0,
            downloaded_pieces: 0,
        });
    }

    // 4. 收集已归档的已完成 BT 任务（原文件已被用户解压删除或移走，不重新下载）
    for a in bt_archived {
        if live_bt_hashes.contains(&a.info_hash) {
            continue;
        }
        tasks.push(TaskRowView {
            key: TaskKey::BtArchived(a.id),
            protocol: TaskProtocol::Bt,
            source_id: a.info_hash.clone(),
            name: a.name.clone(),
            output_folder: a.output_folder.to_string_lossy().into_owned(),
            status: TaskStatusKind::Completed,
            error: None,
            progress_bytes: a.total_bytes,
            total_bytes: a.total_bytes,
            uploaded_bytes: a.uploaded_bytes,
            finished: true,
            download_speed_bps: 0,
            upload_speed_bps: 0,
            eta_secs: Some(0),
            conn_summary: "已完成(文件已移走)".to_string(),
            live_peers: 0,
            live_seeders: 0,
            seen_peers: 0,
            total_pieces: 0,
            downloaded_pieces: 0,
        });
    }

    // 按协议+ID 稳定排序（BT -> BT归档 -> HTTP -> 视频，各自按 ID 递增）
    tasks.sort_by_key(|t| match t.key {
        TaskKey::Bt(id) => (0u8, id as u64),
        TaskKey::BtArchived(id) => (1u8, id),
        TaskKey::Http(id) => (2u8, id),
        TaskKey::Video(id) => (3u8, id),
    });

    // 仅为当前选中任务收集详情
    let selected_detail = match selected_key {
        Some(TaskKey::Bt(sel_id)) => {
            let idx = TorrentIdOrHash::Id(sel_id);
            api.api_torrent_details(idx).ok().map(|details| {
                let stats = api.api_stats_v1(idx).ok();
                let file_progress = stats
                    .as_ref()
                    .map(|s| s.file_progress.clone())
                    .unwrap_or_default();

                let files = details
                    .files
                    .unwrap_or_default()
                    .into_iter()
                    .enumerate()
                    .map(|(i, f)| TorrentFileView {
                        index: i,
                        name: f.name,
                        length: f.length,
                        progress_bytes: file_progress.get(i).copied().unwrap_or(0),
                        included: f.included,
                    })
                    .collect();

                let mut peers = Vec::new();
                if let Ok(peer_snap) = api.api_peer_stats(idx, PeerStatsFilter::default()) {
                    for (addr, ps) in peer_snap.peers {
                        let conn_kind = ps
                            .conn_kind
                            .map(|k| format!("{k:?}"))
                            .unwrap_or_else(|| "-".to_string());
                        peers.push(PeerRowView {
                            addr,
                            client_name: ps
                                .client_name
                                .unwrap_or_else(|| "未知客户端".to_string()),
                            conn_kind,
                            state: ps.state.to_string(),
                            fetched_bytes: ps.counters.fetched_bytes,
                            uploaded_bytes: ps.counters.uploaded_bytes,
                            checked_pieces: ps.counters.downloaded_and_checked_pieces,
                            errors: ps.counters.errors,
                        });
                    }
                    peers.sort_by(|a, b| b.fetched_bytes.cmp(&a.fetched_bytes));
                }

                let mut trackers: Vec<String> = api
                    .mgr_handle(idx)
                    .ok()
                    .map(|h| {
                        h.shared()
                            .trackers
                            .iter()
                            .map(|u| u.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                trackers.sort();

                SelectedDetailView::Bt(TorrentDetailView {
                    id: sel_id,
                    files,
                    peers,
                    trackers,
                })
            })
        }
        Some(TaskKey::Http(hid)) => http_tasks
            .into_iter()
            .find(|h| h.id == hid)
            .map(SelectedDetailView::Http),
        Some(TaskKey::Video(vid)) => video_tasks
            .into_iter()
            .find(|v| v.id == vid)
            .map(SelectedDetailView::Video),
        Some(TaskKey::BtArchived(_)) | None => None,
    };

    let merged_count = merge_trackers(public_trackers, custom_trackers).len();
    let now = Instant::now();
    let toasts = existing_toasts
        .iter()
        .filter(|t| now.duration_since(t.created_at) < Duration::from_secs(6))
        .cloned()
        .collect();

    EngineSnapshot {
        ready: true,
        init_error: None,
        global,
        tasks,
        selected_detail,
        trackers: TrackerStateView {
            public_trackers: public_trackers.to_vec(),
            active_count: merged_count,
            syncing: syncing_trackers,
            last_status: tracker_status.to_string(),
        },
        wechat: wx_mgr.snapshot(),
        pending_adds: pending_adds.to_vec(),
        toasts,
    }
}

async fn run_engine_loop(
    mut config: AppConfig,
    mut rx: mpsc::UnboundedReceiver<EngineCommand>,
    self_tx: UnboundedSender<EngineCommand>,
    snapshot: Arc<RwLock<EngineSnapshot>>,
    repaint_ctx: Arc<RwLock<Option<eframe::egui::Context>>>,
    window_activator: Arc<RwLock<Option<Arc<dyn Fn() + Send + Sync>>>>,
    #[cfg(feature = "baidu")] baidu_state: Arc<RwLock<BaiduViewState>>,
) {
    #[cfg(not(feature = "baidu"))]
    let _ = &window_activator;

    let http_client = build_http_client();
    let http_mgr = HttpManager::load_or_new(
        http_client.clone(),
        AppConfig::http_tasks_file(),
        u64::from(config.download_limit_kib).saturating_mul(1024),
    );
    let baidu_logged_in = Arc::new(AtomicBool::new(false));
    #[cfg(feature = "baidu")]
    let baidu_mgr = {
        let snap_t = snapshot.clone();
        let rctx_t = repaint_ctx.clone();
        let toast_fn = Arc::new(move |is_error: bool, text: String| {
            push_toast(&snap_t, &rctx_t, is_error, text);
        });
        BaiduManager::new(
            &config,
            http_mgr.clone(),
            baidu_state,
            repaint_ctx.clone(),
            window_activator,
            toast_fn,
        )
    };
    let video_mgr = VideoManager::load_or_new(
        AppConfig::video_tasks_file(),
        config.download_limit_kib,
    );
    let wx_mgr = WeChatChannelsManager::new(
        &config.download_dir,
        config.wx_proxy_port,
        config.wx_api_port,
    );
    let mut video_tools = VideoToolsStatus::detect();

    let cache_path = AppConfig::trackers_cache_file();
    let mut public_trackers = load_cached_or_fallback(&cache_path);
    let mut tracker_status = format!("已从本地/内置加载 {} 条 Tracker", public_trackers.len());
    let mut syncing_trackers = false;

    // 启动 librqbit 前先检查已完成 BT 记录：若用户已将下载好的文件解压删除或移走，自动从 session.json 摘除并归档，绝不重新下载
    let mut bt_history = BtCompletedStore::load_or_new(AppConfig::bt_completed_file());
    let pruned_bt_names =
        bt_history.prune_moved_completed_from_session(&AppConfig::session_persistence_dir());
    if !pruned_bt_names.is_empty() {
        tracing::info!(
            "启动前自动归档 {} 个本地文件已移走的已完成 BT 任务: {:?}",
            pruned_bt_names.len(),
            pruned_bt_names
        );
    }

    let initial_merged = merge_trackers(&public_trackers, &config.custom_trackers);

    let session = match create_session(&config, &initial_merged).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("初始化 BT 会话失败: {e:#}");
            if let Ok(mut g) = snapshot.write() {
                g.ready = false;
                g.init_error = Some(format!("初始化 BT 引擎失败: {e:#}"));
            }
            request_repaint(&repaint_ctx);
            return;
        }
    };

    let api = Api::new(session.clone(), None);
    let mut selected_key: Option<TaskKey> = None;
    let pending_adds = Arc::new(RwLock::new(Vec::<PendingAddView>::new()));
    let pending_cancels = Arc::new(RwLock::new(HashMap::<u64, watch::Sender<bool>>::new()));
    let mut next_pending_id: u64 = 1;
    let mut tick_count: u64 = 0;

    let (tracker_done_tx, mut tracker_done_rx) = mpsc::unbounded_channel::<TrackerSyncResult>();

    // 启动仅监听 127.0.0.1 的本地浏览器扩展桥接服务
    let (bridge_shutdown_tx, bridge_shutdown_rx) = watch::channel(false);
    let shared_dl_dir = Arc::new(RwLock::new(
        config.download_dir.to_string_lossy().into_owned(),
    ));
    let bridge_addr = if config.bridge_enabled {
        match spawn_bridge_server(
            config.bridge_port,
            self_tx.clone(),
            shared_dl_dir.clone(),
            baidu_logged_in.clone(),
            bridge_shutdown_rx,
        )
        .await
        {
            Ok(addr) => Some(addr.to_string()),
            Err(e) => {
                tracing::warn!("启动浏览器桥接服务失败（端口 {}）: {e:#}", config.bridge_port);
                None
            }
        }
    } else {
        None
    };

    if config.auto_update_trackers {
        let _ = self_tx.send(EngineCommand::RefreshTrackers);
    }

    if !pruned_bt_names.is_empty() {
        push_toast(
            &snapshot,
            &repaint_ctx,
            false,
            format!(
                "已自动归档 {} 个已完成但本地文件已移走的 BT 任务，防止重复下载",
                pruned_bt_names.len()
            ),
        );
    }

    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // 首次立即采集一次快照
    {
        let existing_toasts = snapshot
            .read()
            .map(|g| g.toasts.clone())
            .unwrap_or_default();
        let pendings = pending_adds.read().map(|p| p.clone()).unwrap_or_default();
        let archived_bt = bt_history.archived_records();
        let fresh = collect_snapshot(
            &api,
            &http_mgr,
            &video_mgr,
            &wx_mgr,
            &archived_bt,
            selected_key,
            &public_trackers,
            &config.custom_trackers,
            syncing_trackers,
            &tracker_status,
            bridge_addr.as_deref(),
            &video_tools,
            &pendings,
            &existing_toasts,
        );
        if let Ok(mut g) = snapshot.write() {
            *g = fresh;
        }
        request_repaint(&repaint_ctx);
    }

    loop {
        let mut force_refresh = false;

        tokio::select! {
            _ = tick.tick() => {
                tick_count += 1;
                #[cfg(feature = "baidu")]
                {
                    baidu_mgr.pump_queue();
                    baidu_logged_in.store(baidu_mgr.is_logged_in(), Ordering::Relaxed);
                }
                // 定期记录已完成 BT 文件清单（用于重启防重下）并将 HTTP/视频断点落盘
                if tick_count == 2 || tick_count.is_multiple_of(10) {
                    sync_completed_bt_history(&api, &mut bt_history, config.bt_pause_on_complete).await;
                    http_mgr.save_state();
                    video_mgr.save_state();
                    video_tools = VideoToolsStatus::detect();
                }
                force_refresh = true;
            }
            Some(sync_res) = tracker_done_rx.recv() => {
                syncing_trackers = false;
                public_trackers = sync_res.trackers;
                if sync_res.from_remote {
                    tracker_status = format!("已更新 {} 条 ({})", public_trackers.len(), sync_res.source);
                    push_toast(&snapshot, &repaint_ctx, false, format!("公共 Tracker 已更新：共 {} 条", public_trackers.len()));
                } else {
                    tracker_status = format!("远程拉取失败，使用缓存 {} 条", public_trackers.len());
                    push_toast(&snapshot, &repaint_ctx, true, "远程 Tracker 拉取失败，已保留本地缓存列表");
                }
                force_refresh = true;
            }
            Some(cmd) = rx.recv() => {
                match cmd {
                    EngineCommand::Shutdown => {
                        tracing::info!("收到退出信号，正在保存断点、还原代理并优雅关闭引擎...");
                        if let Ok(mut cancels) = pending_cancels.write() {
                            for (_, tx) in cancels.drain() {
                                let _ = tx.send(true);
                            }
                        }
                        sync_completed_bt_history(&api, &mut bt_history, false).await;
                        let _ = bridge_shutdown_tx.send(true);
                        #[cfg(feature = "baidu")]
                        baidu_mgr.shutdown();
                        wx_mgr.shutdown();
                        http_mgr.shutdown();
                        video_mgr.shutdown();
                        session.stop().await;
                        break;
                    }
                    EngineCommand::CancelPendingAdd(pid) => {
                        let canceled = if let Ok(mut cancels) = pending_cancels.write() {
                            if let Some(tx) = cancels.remove(&pid) {
                                let _ = tx.send(true);
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if let Ok(mut p) = pending_adds.write() {
                            p.retain(|x| x.id != pid);
                        }
                        if canceled {
                            push_toast(&snapshot, &repaint_ctx, false, "已取消解析磁力元数据");
                        }
                        force_refresh = true;
                    }
                    EngineCommand::CancelAllPendingAdds => {
                        let mut count = 0usize;
                        if let Ok(mut cancels) = pending_cancels.write() {
                            count = cancels.len();
                            for (_, tx) in cancels.drain() {
                                let _ = tx.send(true);
                            }
                        }
                        if let Ok(mut p) = pending_adds.write() {
                            count = count.max(p.len());
                            p.clear();
                        }
                        if count > 0 {
                            push_toast(
                                &snapshot,
                                &repaint_ctx,
                                false,
                                format!("已取消全部 {count} 个正在解析的磁力任务"),
                            );
                        }
                        force_refresh = true;
                    }
                    EngineCommand::Notify { is_error, text } => {
                        push_toast(&snapshot, &repaint_ctx, is_error, text);
                        force_refresh = true;
                    }
                    EngineCommand::SelectTask(key) => {
                        selected_key = key;
                        force_refresh = true;
                    }
                    EngineCommand::TorrentSearch(request) => {
                        let ctx = repaint_ctx.clone();
                        tokio::spawn(async move {
                            request.run().await;
                            request_repaint(&ctx);
                        });
                    }
                    #[cfg(feature = "baidu")]
                    EngineCommand::Baidu(bcmd) => {
                        baidu_mgr.handle_command(bcmd);
                        baidu_logged_in.store(baidu_mgr.is_logged_in(), Ordering::Relaxed);
                        force_refresh = true;
                    }
                    EngineCommand::RefreshTrackers => {
                        if !syncing_trackers {
                            syncing_trackers = true;
                            tracker_status = "正在同步公共 Tracker...".to_string();
                            let client = http_client.clone();
                            let urls = config.tracker_list_urls.clone();
                            let cpath = cache_path.clone();
                            let done_tx = tracker_done_tx.clone();
                            tokio::spawn(async move {
                                let res = fetch_public_trackers(&client, &urls, &cpath).await;
                                let _ = done_tx.send(res);
                            });
                            force_refresh = true;
                        }
                    }
                    EngineCommand::StartWeChatSniffer => {
                        match wx_mgr.start() {
                            Ok(Some(up)) => {
                                push_toast(
                                    &snapshot,
                                    &repaint_ctx,
                                    false,
                                    format!("微信视频号嗅探已开启（已自动串联原代理 {up}）"),
                                );
                            }
                            Ok(None) => {
                                push_toast(
                                    &snapshot,
                                    &repaint_ctx,
                                    false,
                                    "微信视频号嗅探已开启，请切回 PC 微信播放视频号",
                                );
                            }
                            Err(e) => {
                                push_toast(&snapshot, &repaint_ctx, true, format!("启动视频号嗅探失败：{e:#}"));
                            }
                        }
                        force_refresh = true;
                    }
                    EngineCommand::StopWeChatSniffer => {
                        wx_mgr.stop();
                        push_toast(
                            &snapshot,
                            &repaint_ctx,
                            false,
                            "已停止微信视频号嗅探并还原原系统代理",
                        );
                        force_refresh = true;
                    }
                    EngineCommand::RestoreSystemProxy => {
                        match wx_mgr.force_restore_proxy() {
                            Ok(true) => {
                                push_toast(&snapshot, &repaint_ctx, false, "已从备份恢复你原有的 Windows 系统代理");
                            }
                            Ok(false) => {
                                push_toast(&snapshot, &repaint_ctx, false, "当前无待恢复的代理备份（系统代理未改动）");
                            }
                            Err(e) => {
                                push_toast(&snapshot, &repaint_ctx, true, format!("恢复代理失败：{e:#}"));
                            }
                        }
                        force_refresh = true;
                    }
                    EngineCommand::UpdateYtDlp => {
                        let client = http_client.clone();
                        let snap = snapshot.clone();
                        let rctx = repaint_ctx.clone();
                        push_toast(&snapshot, &repaint_ctx, false, "正在从官方源下载/更新 yt-dlp 视频引擎...");
                        tokio::spawn(async move {
                            match download_or_update_yt_dlp(&client).await {
                                Ok(path) => {
                                    push_toast(
                                        &snap,
                                        &rctx,
                                        false,
                                        format!("yt-dlp 视频引擎已更新就绪：{}", path.display()),
                                    );
                                }
                                Err(e) => {
                                    push_toast(&snap, &rctx, true, format!("更新 yt-dlp 失败：{e:#}"));
                                }
                            }
                        });
                        force_refresh = true;
                    }
                    EngineCommand::AddLink {
                        url,
                        mode,
                        output_folder,
                        paused,
                        http_threads,
                        headers,
                        suggested_filename,
                        resolve_html_image,
                        video_quality,
                        cookies_txt,
                    } => {
                        let raw_trimmed = url.trim().to_string();
                        if raw_trimmed.is_empty() {
                            continue;
                        }

                        #[cfg(feature = "baidu")]
                        if mode == AddLinkMode::Auto && is_baidu_share_url(&raw_trimmed) {
                            baidu_mgr.handle_command(BaiduCommand::ShareOpen {
                                text: raw_trimmed,
                                pwd: None,
                                bdclnd: None,
                                activate_window: false,
                            });
                            continue;
                        }

                        let target_protocol = match mode {
                            AddLinkMode::Bt => TaskProtocol::Bt,
                            AddLinkMode::Http => TaskProtocol::Http,
                            AddLinkMode::Video => TaskProtocol::Video,
                            AddLinkMode::Auto => {
                                if is_probable_torrent_url(&raw_trimmed) {
                                    TaskProtocol::Bt
                                } else if is_probable_video_site_url(&raw_trimmed) {
                                    TaskProtocol::Video
                                } else {
                                    TaskProtocol::Http
                                }
                            }
                        };

                        if target_protocol == TaskProtocol::Bt {
                            let active_trackers = if config.auto_inject_trackers {
                                merge_trackers(&public_trackers, &config.custom_trackers)
                            } else {
                                Vec::new()
                            };
                            let is_http_torrent_url = raw_trimmed.starts_with("http://")
                                || raw_trimmed.starts_with("https://");
                            let final_url = if is_http_torrent_url {
                                raw_trimmed.clone()
                            } else {
                                prepare_magnet_url(&raw_trimmed, &active_trackers)
                            };
                            let pending_id = next_pending_id;
                            next_pending_id += 1;
                            let short_label = extract_pending_bt_label(&raw_trimmed);

                            let (cancel_tx, mut cancel_rx) = watch::channel(false);
                            if let Ok(mut cancels) = pending_cancels.write() {
                                cancels.insert(pending_id, cancel_tx);
                            }
                            let initial_stage = if is_http_torrent_url {
                                "正在拉取种子文件...".to_string()
                            } else if config.enable_torrent_cache {
                                "查缓存与做种节点...".to_string()
                            } else {
                                "正在向 Tracker 预查节点...".to_string()
                            };
                            if let Ok(mut p) = pending_adds.write() {
                                p.push(PendingAddView {
                                    id: pending_id,
                                    label: short_label,
                                    full_url: raw_trimmed.clone(),
                                    stage: initial_stage,
                                    started_at: Instant::now(),
                                });
                            }
                            push_toast(&snapshot, &repaint_ctx, false, "正在解析磁力/种子元数据...");

                            let sess = session.clone();
                            let api_clone = api.clone();
                            let client_clone = http_client.clone();
                            let snap = snapshot.clone();
                            let rctx = repaint_ctx.clone();
                            let p_list = pending_adds.clone();
                            let p_cancels = pending_cancels.clone();
                            let boost_trackers = active_trackers.clone();
                            let trackers_opt = if active_trackers.is_empty() {
                                None
                            } else {
                                Some(active_trackers)
                            };
                            let announce_port = sess.announce_port().unwrap_or(config.listen_port);
                            let ipv4_only = config.ipv4_only;
                            let enable_torrent_cache = config.enable_torrent_cache;

                            tokio::spawn(async move {
                                let update_stage = |stage: String| {
                                    if let Ok(mut p) = p_list.write()
                                        && let Some(item) =
                                            p.iter_mut().find(|x| x.id == pending_id)
                                    {
                                        item.stage = stage;
                                    }
                                    request_repaint(&rctx);
                                };

                                // HTTP(S) .torrent 链接统一携带浏览器 Cookie/Referer/UA 在内存中拉取字节后直接开下正片；
                                // 磁力链接先走「HTTPS 公共种子缓存秒拉 + Leecher 模式(left>0)预汇报找 Seeder」，
                                // 未命中缓存时将发现的做种节点通过 initial_peers 喂给 librqbit，并每 50 秒自动刷新重连一次
                                let add_fut = async {
                                    if is_http_torrent_url {
                                        let opts = AddTorrentOptions {
                                            paused,
                                            overwrite: true,
                                            output_folder,
                                            trackers: trackers_opt,
                                            ..Default::default()
                                        };
                                        let res = match fetch_torrent_bytes(
                                            &client_clone,
                                            &final_url,
                                            &headers,
                                        )
                                        .await
                                        {
                                            Ok(bytes) => {
                                                sess.add_torrent(
                                                    AddTorrent::from_bytes(bytes),
                                                    Some(opts),
                                                )
                                                .await
                                            }
                                            Err(e) => Err(e),
                                        };
                                        return (res, None::<String>);
                                    }

                                    let Some(magnet_target) = parse_magnet_target(&final_url)
                                    else {
                                        let opts = AddTorrentOptions {
                                            paused,
                                            overwrite: true,
                                            output_folder,
                                            trackers: trackers_opt,
                                            ..Default::default()
                                        };
                                        let res = sess
                                            .add_torrent(
                                                AddTorrent::from_url(final_url),
                                                Some(opts),
                                            )
                                            .await;
                                        return (res, None::<String>);
                                    };

                                    let mut round: u32 = 0;
                                    loop {
                                        round += 1;
                                        if round > 1 {
                                            update_stage(format!(
                                                "第 {round} 轮重连 · 刷新做种节点..."
                                            ));
                                        }

                                        let outcome = boost_magnet_resolution(
                                            &client_clone,
                                            &magnet_target,
                                            &boost_trackers,
                                            announce_port,
                                            ipv4_only,
                                            enable_torrent_cache && round == 1,
                                        )
                                        .await;

                                        match outcome {
                                            MagnetBoostOutcome::CachedTorrent {
                                                bytes,
                                                source,
                                                peers,
                                                ..
                                            } => {
                                                update_stage(format!(
                                                    "命中缓存 ({source})，正在入库..."
                                                ));
                                                let mut all_tr =
                                                    magnet_target.magnet_trackers.clone();
                                                if let Some(extra) = trackers_opt.as_ref() {
                                                    all_tr.extend(extra.iter().cloned());
                                                }
                                                let opts = AddTorrentOptions {
                                                    paused,
                                                    overwrite: true,
                                                    output_folder: output_folder.clone(),
                                                    only_files: magnet_target.select_only.clone(),
                                                    trackers: if all_tr.is_empty() {
                                                        None
                                                    } else {
                                                        Some(all_tr)
                                                    },
                                                    initial_peers: if peers.is_empty() {
                                                        None
                                                    } else {
                                                        Some(peers)
                                                    },
                                                    ..Default::default()
                                                };
                                                let res = sess
                                                    .add_torrent(
                                                        AddTorrent::from_bytes(bytes),
                                                        Some(opts),
                                                    )
                                                    .await;
                                                return (res, Some(source));
                                            }
                                            MagnetBoostOutcome::DiscoveredPeers(summary) => {
                                                let stage = if !summary.peers.is_empty() {
                                                    if summary.max_seeders > 0 {
                                                        format!(
                                                            "已发现 {} 节点（汇报 {} 做种），拉取元数据...",
                                                            summary.peers.len(),
                                                            summary.max_seeders
                                                        )
                                                    } else {
                                                        format!(
                                                            "已发现 {} 个节点，握手拉取元数据...",
                                                            summary.peers.len()
                                                        )
                                                    }
                                                } else if summary.max_seeders > 0 {
                                                    format!(
                                                        "Tracker 汇报 {} 做种，继续寻找节点...",
                                                        summary.max_seeders
                                                    )
                                                } else {
                                                    "DHT / Tracker 搜索节点中...".to_string()
                                                };
                                                update_stage(stage);

                                                let opts = AddTorrentOptions {
                                                    paused,
                                                    overwrite: true,
                                                    output_folder: output_folder.clone(),
                                                    trackers: trackers_opt.clone(),
                                                    initial_peers: if summary.peers.is_empty() {
                                                        None
                                                    } else {
                                                        Some(summary.peers)
                                                    },
                                                    ..Default::default()
                                                };

                                                // 每轮最多等待 50s；超时则重置 librqbit 的单次已试节点缓存并重新向 Tracker 预汇报重试
                                                match tokio::time::timeout(
                                                    Duration::from_secs(50),
                                                    sess.add_torrent(
                                                        AddTorrent::from_url(final_url.clone()),
                                                        Some(opts),
                                                    ),
                                                )
                                                .await
                                                {
                                                    Ok(res) => return (res, None::<String>),
                                                    Err(_) => continue,
                                                }
                                            }
                                        }
                                    }
                                };

                                let maybe_res = tokio::select! {
                                    res = add_fut => Some(res),
                                    _ = cancel_rx.changed() => None,
                                };

                                if let Ok(mut cancels) = p_cancels.write() {
                                    cancels.remove(&pending_id);
                                }
                                if let Ok(mut p) = p_list.write() {
                                    p.retain(|x| x.id != pending_id);
                                }

                                let Some((add_res, cache_source)) = maybe_res else {
                                    // 用户主动取消解析
                                    request_repaint(&rctx);
                                    return;
                                };

                                // 极短竞态兜底：若刚完成解析的同时已被用户取消，自动从会话撤回
                                if *cancel_rx.borrow() {
                                    if let Ok(AddTorrentResponse::Added(tid, _)) = add_res {
                                        let _ = api_clone
                                            .api_torrent_action_forget(TorrentIdOrHash::Id(tid))
                                            .await;
                                    }
                                    request_repaint(&rctx);
                                    return;
                                }

                                match add_res {
                                    Ok(AddTorrentResponse::Added(_, handle)) => {
                                        let name = handle.name().unwrap_or_else(|| handle.info_hash().as_string());
                                        let msg = if let Some(src) = cache_source {
                                            format!("已通过缓存 ({src}) 秒拉元数据：{name}")
                                        } else {
                                            format!("已添加 BT 任务：{name}")
                                        };
                                        push_toast(&snap, &rctx, false, msg);
                                    }
                                    Ok(AddTorrentResponse::AlreadyManaged(_, handle)) => {
                                        let name = handle.name().unwrap_or_else(|| handle.info_hash().as_string());
                                        push_toast(&snap, &rctx, false, format!("BT 任务已在列表中：{name}"));
                                    }
                                    Ok(AddTorrentResponse::ListOnly(_)) => {}
                                    Err(e) => {
                                        push_toast(&snap, &rctx, true, format!("添加 BT 任务失败：{e:#}"));
                                    }
                                }
                            });
                        } else if target_protocol == TaskProtocol::Video {
                            let target_dir = output_folder
                                .map(PathBuf::from)
                                .unwrap_or_else(|| config.download_dir.clone());
                            let quality = video_quality.unwrap_or_else(|| config.video_quality.clone());
                            let cookies_browser = Some(config.video_cookies_browser.clone());
                            let vmgr = video_mgr.clone();
                            let snap = snapshot.clone();
                            let rctx = repaint_ctx.clone();

                            push_toast(&snapshot, &repaint_ctx, false, "正在调用视频引擎解析链接（B站/抖音/YouTube等）...");

                            tokio::spawn(async move {
                                match vmgr
                                    .add_task(
                                        raw_trimmed,
                                        target_dir,
                                        quality,
                                        paused,
                                        headers.referer,
                                        cookies_txt,
                                        cookies_browser,
                                        suggested_filename,
                                    )
                                    .await
                                {
                                    Ok((_, title)) => {
                                        push_toast(&snap, &rctx, false, format!("已加入视频下载：{title}"));
                                    }
                                    Err(e) => {
                                        push_toast(&snap, &rctx, true, format!("视频任务添加失败：{e:#}"));
                                    }
                                }
                            });
                        } else {
                            let target_dir = output_folder
                                .clone()
                                .map(PathBuf::from)
                                .unwrap_or_else(|| config.download_dir.clone());
                            let threads = http_threads.unwrap_or(config.http_threads).clamp(1, 32);
                            let resolve_html =
                                resolve_html_image.unwrap_or(config.resolve_html_image);
                            let allow_torrent_handoff = mode == AddLinkMode::Auto;
                            let hmgr = http_mgr.clone();
                            let tx_cmd = self_tx.clone();
                            let snap = snapshot.clone();
                            let rctx = repaint_ctx.clone();

                            push_toast(&snapshot, &repaint_ctx, false, format!("正在探测 HTTP 直链（{threads} 线程）..."));

                            tokio::spawn(async move {
                                match hmgr
                                    .add_task(
                                        raw_trimmed,
                                        target_dir,
                                        threads,
                                        paused,
                                        headers,
                                        suggested_filename,
                                        resolve_html,
                                        allow_torrent_handoff,
                                    )
                                    .await
                                {
                                    Ok(HttpAddOutcome::AddedHttp { filename: name, .. }) => {
                                        push_toast(&snap, &rctx, false, format!("已添加 HTTP 直链：{name}"));
                                    }
                                    Ok(HttpAddOutcome::HandoffTorrent { filename, bytes }) => {
                                        push_toast(
                                            &snap,
                                            &rctx,
                                            false,
                                            format!("识别到种子响应（{filename}），自动转 BT 直接下载内容..."),
                                        );
                                        let _ = tx_cmd.send(EngineCommand::AddTorrentFile {
                                            filename,
                                            bytes,
                                            output_folder,
                                            paused,
                                        });
                                    }
                                    Err(e) => {
                                        push_toast(&snap, &rctx, true, format!("添加 HTTP 任务失败：{e:#}"));
                                    }
                                }
                            });
                        }
                        force_refresh = true;
                    }
                    EngineCommand::AddTorrentFile { filename, bytes, output_folder, paused } => {
                        let active_trackers = if config.auto_inject_trackers {
                            merge_trackers(&public_trackers, &config.custom_trackers)
                        } else {
                            Vec::new()
                        };
                        let sess = session.clone();
                        let snap = snapshot.clone();
                        let rctx = repaint_ctx.clone();
                        let trackers_opt = if active_trackers.is_empty() { None } else { Some(active_trackers) };

                        tokio::spawn(async move {
                            let opts = AddTorrentOptions {
                                paused,
                                overwrite: true,
                                output_folder,
                                trackers: trackers_opt,
                                ..Default::default()
                            };
                            match sess.add_torrent(AddTorrent::from_bytes(bytes), Some(opts)).await {
                                Ok(AddTorrentResponse::Added(_, handle)) => {
                                    let name = handle.name().unwrap_or(filename);
                                    push_toast(&snap, &rctx, false, format!("已添加种子：{name}"));
                                }
                                Ok(AddTorrentResponse::AlreadyManaged(_, handle)) => {
                                    let name = handle.name().unwrap_or(filename);
                                    push_toast(&snap, &rctx, false, format!("种子已在列表中：{name}"));
                                }
                                Ok(AddTorrentResponse::ListOnly(_)) => {}
                                Err(e) => {
                                    push_toast(&snap, &rctx, true, format!("解析种子失败：{e:#}"));
                                }
                            }
                        });
                        force_refresh = true;
                    }
                    EngineCommand::Pause(key) => {
                        match key {
                            TaskKey::Bt(id) => {
                                if let Err(e) = api.api_torrent_action_pause(TorrentIdOrHash::Id(id)).await {
                                    push_toast(&snapshot, &repaint_ctx, true, format!("暂停失败：{e}"));
                                }
                            }
                            TaskKey::BtArchived(_) => {}
                            TaskKey::Http(id) => {
                                http_mgr.pause(id);
                            }
                            TaskKey::Video(id) => {
                                video_mgr.pause(id);
                            }
                        }
                        force_refresh = true;
                    }
                    EngineCommand::Resume(key) => {
                        match key {
                            TaskKey::Bt(id) => {
                                if let Err(e) = api.api_torrent_action_start(TorrentIdOrHash::Id(id)).await {
                                    push_toast(&snapshot, &repaint_ctx, true, format!("继续失败：{e}"));
                                }
                            }
                            TaskKey::BtArchived(_) => {}
                            TaskKey::Http(id) => {
                                let hmgr = http_mgr.clone();
                                let snap = snapshot.clone();
                                let rctx = repaint_ctx.clone();
                                tokio::spawn(async move {
                                    if let Err(e) = hmgr.resume(id).await {
                                        push_toast(&snap, &rctx, true, format!("断点续传启动失败：{e:#}"));
                                    }
                                });
                            }
                            TaskKey::Video(id) => {
                                if let Err(e) = video_mgr.resume(id) {
                                    push_toast(&snapshot, &repaint_ctx, true, format!("视频续传失败：{e:#}"));
                                }
                            }
                        }
                        force_refresh = true;
                    }
                    EngineCommand::PauseAll => {
                        let ids: Vec<usize> = session.with_torrents(|it| it.map(|(id, _)| id).collect());
                        for id in ids {
                            let _ = api.api_torrent_action_pause(TorrentIdOrHash::Id(id)).await;
                        }
                        http_mgr.pause_all();
                        video_mgr.pause_all();
                        push_toast(&snapshot, &repaint_ctx, false, "已暂停全部下载任务");
                        force_refresh = true;
                    }
                    EngineCommand::ResumeAll => {
                        let ids: Vec<usize> = session.with_torrents(|it| it.map(|(id, _)| id).collect());
                        for id in ids {
                            let _ = api.api_torrent_action_start(TorrentIdOrHash::Id(id)).await;
                        }
                        let hmgr = http_mgr.clone();
                        tokio::spawn(async move {
                            hmgr.resume_all().await;
                        });
                        #[cfg(feature = "baidu")]
                        baidu_mgr.requeue_paused_tasks();
                        video_mgr.resume_all();
                        push_toast(&snapshot, &repaint_ctx, false, "已恢复全部下载任务");
                        force_refresh = true;
                    }
                    EngineCommand::Delete { key, delete_files } => {
                        match key {
                            TaskKey::Bt(id) => {
                                let removed_hash = api
                                    .mgr_handle(TorrentIdOrHash::Id(id))
                                    .ok()
                                    .map(|h| h.info_hash().as_string());
                                let res = if delete_files {
                                    api.api_torrent_action_delete(TorrentIdOrHash::Id(id)).await
                                } else {
                                    api.api_torrent_action_forget(TorrentIdOrHash::Id(id)).await
                                };
                                match res {
                                    Ok(_) => {
                                        if let Some(h) = removed_hash {
                                            bt_history.remove_by_hash(&h);
                                        }
                                        if selected_key == Some(key) {
                                            selected_key = None;
                                        }
                                        let msg = if delete_files {
                                            "已移除任务并删除本地文件"
                                        } else {
                                            "已从列表移除任务（保留本地文件）"
                                        };
                                        push_toast(&snapshot, &repaint_ctx, false, msg);
                                    }
                                    Err(e) => {
                                        push_toast(&snapshot, &repaint_ctx, true, format!("删除任务失败：{e}"));
                                    }
                                }
                            }
                            TaskKey::BtArchived(aid) => {
                                bt_history.remove_by_id(aid);
                                if selected_key == Some(key) {
                                    selected_key = None;
                                }
                                push_toast(&snapshot, &repaint_ctx, false, "已移除已归档的 BT 完成记录");
                            }
                            TaskKey::Http(id) => {
                                http_mgr.delete(id, delete_files);
                                if selected_key == Some(key) {
                                    selected_key = None;
                                }
                                let msg = if delete_files {
                                    "已移除 HTTP 任务并删除本地文件"
                                } else {
                                    "已从列表移除 HTTP 任务（保留本地文件）"
                                };
                                push_toast(&snapshot, &repaint_ctx, false, msg);
                            }
                            TaskKey::Video(id) => {
                                video_mgr.delete(id, delete_files);
                                if selected_key == Some(key) {
                                    selected_key = None;
                                }
                                let msg = if delete_files {
                                    "已移除视频任务并删除本地文件"
                                } else {
                                    "已从列表移除视频任务（保留本地文件）"
                                };
                                push_toast(&snapshot, &repaint_ctx, false, msg);
                            }
                        }
                        force_refresh = true;
                    }
                    EngineCommand::DeleteBatch { keys, delete_files } => {
                        let total = keys.len();
                        let mut bt_ids = Vec::new();
                        let mut bt_archived_ids = Vec::new();
                        let mut http_ids = Vec::new();
                        let mut video_ids = Vec::new();
                        for key in &keys {
                            match *key {
                                TaskKey::Bt(id) => bt_ids.push(id),
                                TaskKey::BtArchived(aid) => bt_archived_ids.push(aid),
                                TaskKey::Http(id) => http_ids.push(id),
                                TaskKey::Video(id) => video_ids.push(id),
                            }
                            if selected_key == Some(*key) {
                                selected_key = None;
                            }
                        }

                        let mut failed_bt = 0usize;
                        for id in bt_ids {
                            let removed_hash = api
                                .mgr_handle(TorrentIdOrHash::Id(id))
                                .ok()
                                .map(|h| h.info_hash().as_string());
                            let res = if delete_files {
                                api.api_torrent_action_delete(TorrentIdOrHash::Id(id)).await
                            } else {
                                api.api_torrent_action_forget(TorrentIdOrHash::Id(id)).await
                            };
                            if res.is_ok() {
                                if let Some(h) = removed_hash {
                                    bt_history.remove_by_hash(&h);
                                }
                            } else {
                                failed_bt += 1;
                            }
                        }
                        for aid in bt_archived_ids {
                            bt_history.remove_by_id(aid);
                        }
                        http_mgr.delete_many(&http_ids, delete_files);
                        video_mgr.delete_many(&video_ids, delete_files);

                        let removed = total.saturating_sub(failed_bt);
                        let msg = if delete_files {
                            format!("已批量删除 {removed} 个任务并清理本地文件")
                        } else {
                            format!("已从列表批量移除 {removed} 个任务（保留本地文件）")
                        };
                        push_toast(&snapshot, &repaint_ctx, failed_bt > 0, msg);
                        force_refresh = true;
                    }
                    EngineCommand::UpdateOnlyFiles { id, file_indices } => {
                        match api
                            .api_torrent_action_update_only_files(
                                TorrentIdOrHash::Id(id),
                                &file_indices,
                            )
                            .await
                        {
                            Ok(_) => {
                                push_toast(
                                    &snapshot,
                                    &repaint_ctx,
                                    false,
                                    format!("已更新下载文件选择（共选中 {} 个文件）", file_indices.len()),
                                );
                            }
                            Err(e) => {
                                push_toast(&snapshot, &repaint_ctx, true, format!("更新文件选择失败：{e}"));
                            }
                        }
                        force_refresh = true;
                    }
                    EngineCommand::ApplyRateLimits { download_kib, upload_kib } => {
                        config.download_limit_kib = download_kib;
                        config.upload_limit_kib = upload_kib;
                        session.ratelimits.set_download_bps(kib_to_bps(download_kib));
                        session.ratelimits.set_upload_bps(kib_to_bps(upload_kib));
                        http_mgr.set_download_limit_bps(u64::from(download_kib).saturating_mul(1024));
                        video_mgr.set_download_limit_kib(download_kib);
                        let _ = config.save();
                        push_toast(&snapshot, &repaint_ctx, false, "已应用全局限速（BT / HTTP / 视频同步生效）");
                        force_refresh = true;
                    }
                    EngineCommand::UpdateConfig(new_cfg) => {
                        let trackers_changed =
                            new_cfg.tracker_list_urls != config.tracker_list_urls;
                        let need_restart_hint = new_cfg.listen_port != config.listen_port
                            || new_cfg.bridge_enabled != config.bridge_enabled
                            || new_cfg.bridge_port != config.bridge_port
                            || new_cfg.enable_upnp != config.enable_upnp
                            || new_cfg.enable_utp != config.enable_utp
                            || new_cfg.enable_dht != config.enable_dht
                            || new_cfg.ipv4_only != config.ipv4_only
                            || new_cfg.bt_proxy_enabled != config.bt_proxy_enabled
                            || new_cfg.bt_proxy_url != config.bt_proxy_url
                            || new_cfg.download_dir != config.download_dir;
                        let proxy_invalid_msg = if new_cfg.bt_proxy_enabled {
                            normalize_bt_socks_proxy(&new_cfg.bt_proxy_url)
                                .err()
                                .map(|e| format!("BT 代理地址无效（{e}），重启后将回退直连"))
                        } else {
                            None
                        };

                        session
                            .ratelimits
                            .set_download_bps(kib_to_bps(new_cfg.download_limit_kib));
                        session
                            .ratelimits
                            .set_upload_bps(kib_to_bps(new_cfg.upload_limit_kib));
                        http_mgr.set_download_limit_bps(
                            u64::from(new_cfg.download_limit_kib).saturating_mul(1024),
                        );
                        video_mgr.set_download_limit_kib(new_cfg.download_limit_kib);
                        wx_mgr.update_config(
                            &new_cfg.download_dir,
                            new_cfg.wx_proxy_port,
                            new_cfg.wx_api_port,
                        );
                        #[cfg(feature = "baidu")]
                        baidu_mgr.update_config(&new_cfg);
                        if let Ok(mut g) = shared_dl_dir.write() {
                            *g = new_cfg.download_dir.to_string_lossy().into_owned();
                        }
                        config = new_cfg;
                        if let Err(e) = config.save() {
                            push_toast(&snapshot, &repaint_ctx, true, format!("保存配置失败：{e:#}"));
                        } else if let Some(warn_msg) = proxy_invalid_msg {
                            push_toast(&snapshot, &repaint_ctx, true, warn_msg);
                        } else if need_restart_hint {
                            push_toast(
                                &snapshot,
                                &repaint_ctx,
                                false,
                                "配置已保存（限速/HTTP线程/缓存加速立即生效，BT 代理/监听端口/默认目录将在重启后生效）",
                            );
                        } else {
                            push_toast(&snapshot, &repaint_ctx, false, "配置已保存并生效");
                        }
                        if trackers_changed {
                            let _ = self_tx.send(EngineCommand::RefreshTrackers);
                        }
                        force_refresh = true;
                    }
                }
            }
            else => break,
        }

        if force_refresh {
            let existing_toasts = snapshot
                .read()
                .map(|g| g.toasts.clone())
                .unwrap_or_default();
            let pendings = pending_adds.read().map(|p| p.clone()).unwrap_or_default();
            let archived_bt = bt_history.archived_records();
            let fresh = collect_snapshot(
                &api,
                &http_mgr,
                &video_mgr,
                &wx_mgr,
                &archived_bt,
                selected_key,
                &public_trackers,
                &config.custom_trackers,
                syncing_trackers,
                &tracker_status,
                bridge_addr.as_deref(),
                &video_tools,
                &pendings,
                &existing_toasts,
            );
            if let Ok(mut g) = snapshot.write() {
                *g = fresh;
            }
            request_repaint(&repaint_ctx);
        }
    }
}

/// 同步已 100% 完成的 BT 任务文件清单到 `bt_completed.json`，防止文件被解压/移走后重启自动重下
async fn sync_completed_bt_history(
    api: &Api,
    bt_history: &mut BtCompletedStore,
    pause_on_complete: bool,
) {
    let list = api.api_torrent_list_ext(ApiTorrentListOpts { with_stats: true });
    for t in list.torrents {
        let Some(id) = t.id else { continue };
        let Some(st) = t.stats else { continue };
        if !st.finished || st.total_bytes == 0 {
            continue;
        }
        let name = t
            .name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| format!("InfoHash {}", &t.info_hash[..8.min(t.info_hash.len())]));
        let files: Vec<String> = api
            .api_torrent_details(TorrentIdOrHash::Id(id))
            .ok()
            .and_then(|d| d.files)
            .map(|fs| {
                fs.into_iter()
                    .filter(|f| f.included)
                    .map(|f| f.name)
                    .collect()
            })
            .unwrap_or_default();

        let newly_finished = bt_history.record_completed(
            &t.info_hash,
            name,
            PathBuf::from(&t.output_folder),
            files,
            st.total_bytes,
            st.uploaded_bytes,
        );

        if newly_finished
            && pause_on_complete
            && !matches!(st.state, TorrentStatsState::Paused)
        {
            let _ = api.api_torrent_action_pause(TorrentIdOrHash::Id(id)).await;
        }
    }
}

/// 从磁力链接优先提取可读名称 (`dn=`)，否则展示精简哈希/链接
fn extract_pending_bt_label(raw: &str) -> String {
    if let Ok(parsed) = url::Url::parse(raw) {
        if parsed.scheme().eq_ignore_ascii_case("magnet") {
            if let Some((_, dn)) = parsed.query_pairs().find(|(k, v)| k == "dn" && !v.trim().is_empty()) {
                return dn.trim().to_string();
            }
            if let Some((_, xt)) = parsed.query_pairs().find(|(k, _)| k == "xt") {
                if let Some(hash) = xt.strip_prefix("urn:btih:") {
                    let short = &hash[..hash.len().min(12)];
                    return format!("磁力 {short}...");
                }
            }
        }
    }
    if raw.chars().count() > 36 {
        let short: String = raw.chars().take(36).collect();
        format!("{short}...")
    } else {
        raw.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prepare_magnet_url_bare_hash_and_dedup() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let trackers = vec![
            "udp://tracker.opentrackr.org:1337/announce".to_string(),
            "https://tracker.tamersunion.org/announce".to_string(),
        ];
        let out = prepare_magnet_url(hash, &trackers);
        assert!(out.starts_with("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"));
        assert!(out.contains("tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce"));
        assert!(out.contains("tr=https%3A%2F%2Ftracker.tamersunion.org%2Fannounce"));

        // 二次注入不应重复追加已存在的 Tracker
        let out2 = prepare_magnet_url(&out, &trackers);
        assert_eq!(out, out2);

        // 普通 HTTP 种子 URL 不应被改写
        let http_url = "https://example.com/ubuntu.torrent";
        assert_eq!(prepare_magnet_url(http_url, &trackers), http_url);
    }
}
