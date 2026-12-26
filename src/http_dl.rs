use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, COOKIE, ETAG,
    LAST_MODIFIED, RANGE, REFERER, USER_AGENT,
};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::fs::OpenOptions;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex, Semaphore, watch};
use url::Url;

use crate::html_media::{
    ensure_filename_extension, extract_primary_image_url, has_valid_extension, is_html_content_type,
};

/// 小于此阈值的文件不切分多线程，单连接直接拉完更高效
const MIN_SPLIT_SIZE: u64 = 1024 * 1024; // 1 MiB
/// 单个分片网络写缓冲刷新粒度
const FLUSH_THRESHOLD_BYTES: usize = 256 * 1024; // 256 KiB
/// 百度网盘 PCS 节点单次 Range 窗口上限（实测超过 ~5 MiB 会触发 403 error_code:31326 hitcode:104）
const BAIDU_MAX_RANGE_CHUNK: u64 = 4 * 1024 * 1024; // 4 MiB

const MAX_TORRENT_BYTES: usize = 32 * 1024 * 1024; // 32 MiB 上限

#[derive(Debug)]
pub enum HttpAddOutcome {
    AddedHttp {
        #[allow(dead_code)]
        id: u64,
        filename: String,
    },
    HandoffTorrent {
        filename: String,
        bytes: Vec<u8>,
    },
}

pub fn is_torrent_content_type(ct: Option<&str>) -> bool {
    ct.is_some_and(|c| {
        let lower = c.to_ascii_lowercase();
        lower.contains("application/x-bittorrent") || lower.contains("application/bittorrent")
    })
}

fn filename_looks_like_torrent(name: Option<&str>) -> bool {
    name.is_some_and(|n| n.trim().to_ascii_lowercase().ends_with(".torrent"))
}

/// 携带浏览器 Cookie / Referer / UA 直接在内存中拉取 .torrent 种子字节（不落地临时文件）
pub async fn fetch_torrent_bytes(
    client: &Client,
    url: &str,
    headers: &HttpRequestHeaders,
) -> anyhow::Result<Vec<u8>> {
    let resp = apply_extra_headers(client.get(url.trim()), headers)
        .timeout(Duration::from_secs(25))
        .send()
        .await
        .with_context(|| format!("拉取种子文件失败: {url}"))?;

    if !resp.status().is_success() {
        bail!("拉取种子文件返回 HTTP {}", resp.status());
    }

    if let Some(len) = resp.content_length()
        && len as usize > MAX_TORRENT_BYTES
    {
        bail!("种子文件体积异常过大 ({len} bytes)");
    }

    let bytes = resp.bytes().await.context("读取种子响应内容失败")?;
    if bytes.is_empty() {
        bail!("服务器返回的种子内容为空");
    }
    if bytes.len() > MAX_TORRENT_BYTES {
        bail!("种子文件体积超出安全上限 ({} bytes)", bytes.len());
    }
    if bytes[0] != b'd' {
        bail!("服务器返回的不是有效的 .torrent 种子文件（可能需要先在浏览器登录或刷新页面）");
    }
    Ok(bytes.to_vec())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpSegmentState {
    pub index: usize,
    pub start: u64,
    /// 包含端点的闭区间 `[start, end]`；若 `single_stream == true` 则忽略 `end`
    pub end: u64,
    pub downloaded: u64,
}

impl HttpSegmentState {
    pub fn total_len(&self, single_stream: bool) -> u64 {
        if single_stream {
            0
        } else {
            self.end.saturating_sub(self.start).saturating_add(1)
        }
    }

    pub fn is_done(&self, single_stream: bool) -> bool {
        !single_stream && self.downloaded >= self.total_len(false)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HttpTaskStatus {
    Probing,
    Downloading,
    Paused,
    Completed,
    Error,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpRequestHeaders {
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    pub cookie: Option<String>,
}

/// 任务来源：用于在临时下载链接（如网盘 dlink）过期后重新解析出新的直链
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HttpTaskSource {
    BaiduPan { path: String, fs_id: u64 },
}

/// 链接刷新结果：按优先级排列的候选直链 + 配套请求头
#[derive(Debug, Clone)]
pub struct RefreshedLink {
    pub urls: Vec<String>,
    pub headers: HttpRequestHeaders,
}

pub type LinkRefreshFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<RefreshedLink>> + Send>>;
pub type LinkRefresher = Arc<dyn Fn(HttpTaskSource) -> LinkRefreshFuture + Send + Sync>;

/// 带来源的任务下载出错时最多自动续签重试的次数
const MAX_AUTO_LINK_REFRESH: u8 = 1;

/// 临时链接失效的典型错误（403 / 401 / 410 / 服务器不再返回 206 分片等）
fn looks_like_link_expired(err: &str) -> bool {
    ["403", "401", "410", "未返回 206", "错误状态码", "ETag"]
        .iter()
        .any(|m| err.contains(m))
}

fn apply_extra_headers(mut req: RequestBuilder, headers: &HttpRequestHeaders) -> RequestBuilder {
    if let Some(ref r) = headers.referer
        && !r.trim().is_empty()
    {
        req = req.header(REFERER, r.trim());
    }
    if let Some(ref ua) = headers.user_agent
        && !ua.trim().is_empty()
    {
        req = req.header(USER_AGENT, ua.trim());
    }
    if let Some(ref ck) = headers.cookie
        && !ck.trim().is_empty()
    {
        req = req.header(COOKIE, ck.trim());
    }
    req
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpTaskRecord {
    pub id: u64,
    pub url: String,
    pub final_url: String,
    pub filename: String,
    pub output_folder: PathBuf,
    pub part_path: PathBuf,
    pub final_path: PathBuf,
    pub total_bytes: Option<u64>,
    pub accept_ranges: bool,
    pub single_stream: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    #[serde(default)]
    pub headers: HttpRequestHeaders,
    pub threads: usize,
    pub segments: Vec<HttpSegmentState>,
    pub status: HttpTaskStatus,
    pub error: Option<String>,
    pub created_ts: u64,
    /// 任务来源（旧版 http_tasks.json 无此字段，默认 None）
    #[serde(default)]
    pub source: Option<HttpTaskSource>,
}

impl HttpTaskRecord {
    pub fn downloaded_bytes(&self) -> u64 {
        self.segments.iter().map(|s| s.downloaded).sum()
    }
}

#[derive(Debug, Clone)]
pub struct HttpSegmentView {
    pub index: usize,
    pub start: u64,
    pub end: u64,
    pub downloaded: u64,
    pub total: u64,
}

#[derive(Debug, Clone)]
pub struct HttpTaskSnapshot {
    pub id: u64,
    pub url: String,
    pub final_url: String,
    pub filename: String,
    pub output_folder: String,
    pub final_path: String,
    pub status: HttpTaskStatus,
    pub error: Option<String>,
    pub progress_bytes: u64,
    pub total_bytes: u64,
    pub accept_ranges: bool,
    pub active_threads: usize,
    pub download_speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub segments: Vec<HttpSegmentView>,
    pub source: Option<HttpTaskSource>,
}

/// 轻量级异步全局下载限速令牌桶（0 表示不限速）
pub struct AsyncRateLimiter {
    limit_bps: AtomicU64,
    state: Mutex<TokenBucketState>,
}

struct TokenBucketState {
    tokens: f64,
    last_refill: Instant,
}

impl AsyncRateLimiter {
    pub fn new(limit_bps: u64) -> Self {
        Self {
            limit_bps: AtomicU64::new(limit_bps),
            state: Mutex::new(TokenBucketState {
                tokens: limit_bps as f64,
                last_refill: Instant::now(),
            }),
        }
    }

    pub fn set_limit_bps(&self, bps: u64) {
        self.limit_bps.store(bps, Ordering::Relaxed);
    }

    pub async fn acquire(&self, bytes: usize) {
        let rate = self.limit_bps.load(Ordering::Relaxed);
        if rate == 0 || bytes == 0 {
            return;
        }
        let need = bytes as f64;
        loop {
            let sleep_dur = {
                let mut st = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now.duration_since(st.last_refill).as_secs_f64();
                st.last_refill = now;
                let max_burst = (rate as f64).max(65536.0);
                st.tokens = (st.tokens + elapsed * rate as f64).min(max_burst);

                if st.tokens >= need {
                    st.tokens -= need;
                    None
                } else {
                    let deficit = need - st.tokens;
                    st.tokens = 0.0;
                    Some(Duration::from_secs_f64((deficit / rate as f64).min(0.5)))
                }
            };
            match sleep_dur {
                None => return,
                Some(d) => tokio::time::sleep(d).await,
            }
        }
    }
}

struct RunningHandle {
    cancel_tx: watch::Sender<bool>,
    seg_counters: Vec<Arc<AtomicU64>>,
    active_workers: Arc<AtomicU64>,
}

struct SpeedTracker {
    last_bytes: u64,
    last_time: Instant,
    smoothed_bps: f64,
}

struct HttpManagerInner {
    next_id: u64,
    tasks: HashMap<u64, HttpTaskRecord>,
    running: HashMap<u64, RunningHandle>,
    speeds: HashMap<u64, SpeedTracker>,
    session_fetched_bytes: u64,
    /// 带来源任务自动续签重试计数（用户手动继续或成功完成后清零）
    auto_refresh_attempts: HashMap<u64, u8>,
}

/// 管理所有 HTTP/HTTPS 多线程分片下载任务与断点续传持久化
#[derive(Clone)]
pub struct HttpManager {
    inner: Arc<RwLock<HttpManagerInner>>,
    client: Client,
    state_file: PathBuf,
    rate_limiter: Arc<AsyncRateLimiter>,
    /// 限制 HTML 二级页面并发解析数，防止批量下载画廊触发站点限流
    html_resolve_sem: Arc<Semaphore>,
    /// 带来源任务的临时链接刷新器（由网盘模块注册）
    refresher: Arc<RwLock<Option<LinkRefresher>>>,
}

impl HttpManager {
    pub fn load_or_new(client: Client, state_file: PathBuf, download_limit_bps: u64) -> Self {
        let mut tasks = HashMap::new();
        let mut next_id = 1u64;

        if let Ok(raw) = std::fs::read_to_string(&state_file)
            && let Ok(list) = serde_json::from_str::<Vec<HttpTaskRecord>>(&raw)
        {
            for mut rec in list {
                // 上次退出时若仍标记为下载中或探测中，启动后自动置为暂停等待用户继续（避免意外偷跑流量）
                if matches!(rec.status, HttpTaskStatus::Downloading | HttpTaskStatus::Probing) {
                    rec.status = HttpTaskStatus::Paused;
                }
                next_id = next_id.max(rec.id + 1);
                tasks.insert(rec.id, rec);
            }
        }

        Self {
            inner: Arc::new(RwLock::new(HttpManagerInner {
                next_id,
                tasks,
                running: HashMap::new(),
                speeds: HashMap::new(),
                session_fetched_bytes: 0,
                auto_refresh_attempts: HashMap::new(),
            })),
            client,
            state_file,
            rate_limiter: Arc::new(AsyncRateLimiter::new(download_limit_bps)),
            html_resolve_sem: Arc::new(Semaphore::new(2)),
            refresher: Arc::new(RwLock::new(None)),
        }
    }

    /// 注册带来源任务的临时链接刷新器
    #[cfg_attr(not(feature = "baidu"), allow(dead_code))]
    pub fn set_link_refresher(&self, refresher: LinkRefresher) {
        if let Ok(mut g) = self.refresher.write() {
            *g = Some(refresher);
        }
    }

    /// 全部带来源任务的 `(id, 状态)`，供网盘模块做并发排队调度
    #[cfg_attr(not(feature = "baidu"), allow(dead_code))]
    pub fn sourced_task_states(&self) -> Vec<(u64, HttpTaskStatus)> {
        let Ok(g) = self.inner.read() else {
            return Vec::new();
        };
        let mut v: Vec<(u64, HttpTaskStatus)> = g
            .tasks
            .values()
            .filter(|r| r.source.is_some())
            .map(|r| {
                let st = if g.running.contains_key(&r.id) && r.status == HttpTaskStatus::Paused {
                    HttpTaskStatus::Downloading
                } else {
                    r.status
                };
                (r.id, st)
            })
            .collect();
        v.sort_unstable_by_key(|(id, _)| *id);
        v
    }

    /// 新增一个「带来源、暂不解析直链」的暂停任务：真正开始下载（resume）时才通过刷新器取得最新直链，
    /// 适合网盘整目录排队下载（避免提前解析的 dlink 在排队期间过期）
    #[cfg_attr(not(feature = "baidu"), allow(dead_code))]
    pub fn add_deferred_sourced_task(
        &self,
        filename: &str,
        size_hint: Option<u64>,
        output_folder: PathBuf,
        threads: usize,
        headers: HttpRequestHeaders,
        source: HttpTaskSource,
    ) -> anyhow::Result<u64> {
        std::fs::create_dir_all(&output_folder)
            .with_context(|| format!("创建下载目录失败: {}", output_folder.display()))?;
        let safe_name = sanitize_filename(filename);
        let id = {
            let mut g = self.inner.write().unwrap();
            let id = g.next_id;
            g.next_id += 1;
            let reserved: Vec<PathBuf> = g
                .tasks
                .values()
                .filter(|r| r.status != HttpTaskStatus::Completed)
                .map(|r| r.final_path.clone())
                .collect();
            let final_path = unique_target_path_excluding(&output_folder, &safe_name, &reserved);
            let part_path = make_part_path(&final_path);
            let rec = HttpTaskRecord {
                id,
                url: String::new(),
                final_url: String::new(),
                filename: final_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&safe_name)
                    .to_string(),
                output_folder,
                part_path,
                final_path,
                total_bytes: size_hint,
                accept_ranges: false,
                single_stream: true,
                etag: None,
                last_modified: None,
                headers,
                threads: threads.clamp(1, 32),
                segments: Vec::new(),
                status: HttpTaskStatus::Paused,
                error: None,
                created_ts: now_unix_secs(),
                source: Some(source),
            };
            g.tasks.insert(id, rec);
            id
        };
        self.save_state();
        Ok(id)
    }

    /// 通过刷新器重新解析带来源任务的直链并探测：文件大小不变则保留已下载分片无缝续传，否则重建分片
    async fn refresh_sourced_link(&self, id: u64, source: HttpTaskSource) -> anyhow::Result<()> {
        let refresher = self
            .refresher
            .read()
            .ok()
            .and_then(|g| g.clone())
            .context("下载链接已过期且刷新服务未就绪（请先登录百度网盘）")?;

        if let Ok(mut g) = self.inner.write()
            && let Some(rec) = g.tasks.get_mut(&id)
        {
            rec.status = HttpTaskStatus::Probing;
            rec.error = None;
        }

        let skip_head = matches!(source, HttpTaskSource::BaiduPan { .. });
        let fresh = refresher(source).await?;
        let mut last_err: Option<anyhow::Error> = None;
        let mut picked: Option<(String, ProbeInfo)> = None;
        for candidate in &fresh.urls {
            match probe_http_resource(
                &self.client,
                candidate,
                &fresh.headers,
                skip_head || is_baidu_pcs_url(candidate),
            )
            .await
            {
                Ok(p) => {
                    picked = Some((candidate.clone(), p));
                    break;
                }
                Err(e) => {
                    tracing::debug!("候选直链探测失败 {candidate}: {e:#}");
                    last_err = Some(e);
                }
            }
        }
        let (url, probe) = match picked {
            Some(v) => v,
            None => {
                return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未获取到可用的下载直链")));
            }
        };

        let mut g = self.inner.write().unwrap();
        let rec = g.tasks.get_mut(&id).context("HTTP 任务不存在")?;
        let size_changed = !rec.segments.is_empty()
            && rec.total_bytes.is_some()
            && probe.total_bytes.is_some()
            && rec.total_bytes != probe.total_bytes;
        let mode_changed = !rec.segments.is_empty()
            && (rec.single_stream != !(probe.accept_ranges && probe.total_bytes.is_some_and(|t| t > 0)));
        let rebuild = rec.segments.is_empty() || size_changed || mode_changed || rec.single_stream;

        rec.url = url;
        rec.final_url = probe.final_url;
        rec.headers = fresh.headers;
        rec.etag = probe.etag;
        rec.last_modified = probe.last_modified;
        if rebuild {
            rec.total_bytes = probe.total_bytes;
            rec.accept_ranges = probe.accept_ranges;
            let (single_stream, segments) = match probe.total_bytes {
                Some(total) if total > 0 && probe.accept_ranges => {
                    let seg_count = if total >= MIN_SPLIT_SIZE { rec.threads } else { 1 };
                    (false, build_segments(total, seg_count))
                }
                Some(0) => (false, Vec::new()),
                _ => (
                    true,
                    vec![HttpSegmentState {
                        index: 0,
                        start: 0,
                        end: 0,
                        downloaded: 0,
                    }],
                ),
            };
            rec.single_stream = single_stream;
            rec.segments = segments;
            if size_changed {
                let _ = std::fs::remove_file(&rec.part_path);
            }
        } else if !rec.part_path.exists() {
            for seg in &mut rec.segments {
                seg.downloaded = 0;
            }
        }

        if probe.total_bytes == Some(0) {
            let _ = std::fs::File::create(&rec.final_path);
            rec.status = HttpTaskStatus::Completed;
        } else {
            rec.status = HttpTaskStatus::Downloading;
        }
        rec.error = None;
        Ok(())
    }

    pub fn set_download_limit_bps(&self, bps: u64) {
        self.rate_limiter.set_limit_bps(bps);
    }

    pub fn session_fetched_bytes(&self) -> u64 {
        self.inner
            .read()
            .map(|g| g.session_fetched_bytes)
            .unwrap_or(0)
    }

    /// 将当前全部 HTTP 任务进度落盘到 JSON，确保随时崩溃或退出都能精确断点续传
    pub fn save_state(&self) {
        let records: Vec<HttpTaskRecord> = {
            let Ok(mut g) = self.inner.write() else {
                return;
            };
            // 先把运行中原子计数器同步回 segments
            let updates: Vec<(u64, Vec<u64>)> = g
                .running
                .iter()
                .map(|(id, rh)| {
                    (
                        *id,
                        rh.seg_counters
                            .iter()
                            .map(|c| c.load(Ordering::Relaxed))
                            .collect(),
                    )
                })
                .collect();
            for (id, vals) in updates {
                if let Some(rec) = g.tasks.get_mut(&id) {
                    for (seg, val) in rec.segments.iter_mut().zip(vals) {
                        seg.downloaded = val;
                    }
                }
            }
            let mut list: Vec<HttpTaskRecord> = g.tasks.values().cloned().collect();
            list.sort_by_key(|r| r.id);
            list
        };

        if let Some(parent) = self.state_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&records) {
            let tmp = self.state_file.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &self.state_file);
            }
        }
    }

    /// 采集 UI 所需的全部 HTTP 任务快照，同时计算瞬时速率与 ETA
    pub fn snapshot(&self) -> (Vec<HttpTaskSnapshot>, u64) {
        let Ok(mut g) = self.inner.write() else {
            return (Vec::new(), 0);
        };

        // 同步运行中原子计数到 segments，并累加本次会话下载量
        let mut live_updates: Vec<(u64, Vec<u64>, usize)> = Vec::new();
        for (id, rh) in &g.running {
            let vals: Vec<u64> = rh
                .seg_counters
                .iter()
                .map(|c| c.load(Ordering::Relaxed))
                .collect();
            let workers = rh.active_workers.load(Ordering::Relaxed) as usize;
            live_updates.push((*id, vals, workers));
        }

        let mut active_workers_map: HashMap<u64, usize> = HashMap::new();
        for (id, vals, workers) in live_updates {
            active_workers_map.insert(id, workers);
            if let Some(rec) = g.tasks.get_mut(&id) {
                let prev_sum = rec.downloaded_bytes();
                for (seg, val) in rec.segments.iter_mut().zip(vals) {
                    seg.downloaded = val;
                }
                let new_sum = rec.downloaded_bytes();
                if new_sum > prev_sum {
                    g.session_fetched_bytes =
                        g.session_fetched_bytes.saturating_add(new_sum - prev_sum);
                }
            }
        }

        let now = Instant::now();
        let mut total_dl_bps: u64 = 0;
        let mut out = Vec::with_capacity(g.tasks.len());

        let ids: Vec<u64> = {
            let mut v: Vec<u64> = g.tasks.keys().copied().collect();
            v.sort_unstable();
            v
        };

        for id in ids {
            let rec = match g.tasks.get(&id) {
                Some(r) => r.clone(),
                None => continue,
            };
            let downloaded = rec.downloaded_bytes();
            let is_downloading = rec.status == HttpTaskStatus::Downloading;

            let dl_bps = if is_downloading {
                let entry = g.speeds.entry(id).or_insert(SpeedTracker {
                    last_bytes: downloaded,
                    last_time: now,
                    smoothed_bps: 0.0,
                });
                let dt = now.duration_since(entry.last_time).as_secs_f64();
                if dt >= 0.25 {
                    let delta = downloaded.saturating_sub(entry.last_bytes) as f64;
                    let inst = delta / dt;
                    entry.smoothed_bps = if entry.smoothed_bps <= 1.0 {
                        inst
                    } else {
                        entry.smoothed_bps * 0.6 + inst * 0.4
                    };
                    entry.last_bytes = downloaded;
                    entry.last_time = now;
                }
                entry.smoothed_bps.max(0.0) as u64
            } else {
                g.speeds.remove(&id);
                0
            };

            total_dl_bps = total_dl_bps.saturating_add(dl_bps);

            let total_bytes = rec.total_bytes.unwrap_or(downloaded);
            let eta_secs = if rec.status == HttpTaskStatus::Completed {
                Some(0)
            } else if dl_bps > 0 && rec.total_bytes.is_some_and(|t| t > downloaded) {
                Some((total_bytes - downloaded) / dl_bps)
            } else {
                None
            };

            let segments = rec
                .segments
                .iter()
                .map(|s| HttpSegmentView {
                    index: s.index,
                    start: s.start,
                    end: s.end,
                    downloaded: s.downloaded,
                    total: s.total_len(rec.single_stream),
                })
                .collect();

            out.push(HttpTaskSnapshot {
                id: rec.id,
                url: rec.url,
                final_url: rec.final_url,
                filename: rec.filename,
                output_folder: rec.output_folder.to_string_lossy().into_owned(),
                final_path: rec.final_path.to_string_lossy().into_owned(),
                status: rec.status,
                error: rec.error,
                progress_bytes: downloaded,
                total_bytes,
                accept_ranges: rec.accept_ranges,
                active_threads: active_workers_map.get(&id).copied().unwrap_or(0),
                download_speed_bps: dl_bps,
                eta_secs,
                segments,
                source: rec.source,
            });
        }

        (out, total_dl_bps)
    }

    /// 添加一个新的 HTTP/HTTPS 直链下载任务（自动探测大小/文件名/Range 支持；必要时自动穿透二级画廊页提取原图，或遇到动态 .torrent 种子响应头时无缝转交 BT 引擎）
    #[allow(clippy::too_many_arguments)]
    pub async fn add_task(
        &self,
        url: String,
        output_folder: PathBuf,
        threads: usize,
        paused: bool,
        mut headers: HttpRequestHeaders,
        suggested_filename: Option<String>,
        resolve_html_image: bool,
        allow_torrent_handoff: bool,
    ) -> anyhow::Result<HttpAddOutcome> {
        let parsed = Url::parse(url.trim()).context("无效的 HTTP/HTTPS 链接")?;
        if !matches!(parsed.scheme(), "http" | "https") {
            bail!("仅支持 http:// 或 https:// 协议链接");
        }
        std::fs::create_dir_all(&output_folder)
            .with_context(|| format!("创建下载目录失败: {}", output_folder.display()))?;

        let threads = threads.clamp(1, 32);
        let original_url_name = extract_filename_from_url(&parsed);
        let id = {
            let mut g = self.inner.write().unwrap();
            let id = g.next_id;
            g.next_id += 1;
            let placeholder_name = suggested_filename
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(sanitize_filename)
                .or_else(|| original_url_name.clone())
                .unwrap_or_else(|| format!("http_download_{id}.bin"));
            let final_path = unique_target_path(&output_folder, &placeholder_name);
            let part_path = make_part_path(&final_path);
            let rec = HttpTaskRecord {
                id,
                url: url.trim().to_string(),
                final_url: url.trim().to_string(),
                filename: final_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&placeholder_name)
                    .to_string(),
                output_folder: output_folder.clone(),
                part_path,
                final_path,
                total_bytes: None,
                accept_ranges: false,
                single_stream: true,
                etag: None,
                last_modified: None,
                headers: headers.clone(),
                threads,
                segments: Vec::new(),
                status: HttpTaskStatus::Probing,
                error: None,
                created_ts: now_unix_secs(),
                source: None,
            };
            g.tasks.insert(id, rec);
            id
        };

        let mut probe = match probe_http_resource(
            &self.client,
            url.trim(),
            &headers,
            is_baidu_pcs_url(url.trim()),
        )
        .await
        {
            Ok(p) => p,
            Err(e) => {
                if let Ok(mut g) = self.inner.write()
                    && let Some(rec) = g.tasks.get_mut(&id)
                {
                    rec.status = HttpTaskStatus::Error;
                    rec.error = Some(format!("探测文件信息失败: {e:#}"));
                }
                self.save_state();
                return Err(e);
            }
        };

        // 若动态接口（如 download.php?id=123）返回了 application/x-bittorrent 或 .torrent 文件名，
        // 直接带 Cookie 在内存中拉取种子字节并转交 BT 引擎开下正片，不留 .torrent 垃圾文件！
        let looks_like_torrent = allow_torrent_handoff
            && probe.total_bytes.is_none_or(|b| b <= MAX_TORRENT_BYTES as u64)
            && (is_torrent_content_type(probe.content_type.as_deref())
                || filename_looks_like_torrent(probe.filename.as_deref())
                || filename_looks_like_torrent(suggested_filename.as_deref()));
        if looks_like_torrent {
            match fetch_torrent_bytes(&self.client, &probe.final_url, &headers).await {
                Ok(bytes) => {
                    if let Ok(mut g) = self.inner.write() {
                        g.tasks.remove(&id);
                        g.speeds.remove(&id);
                    }
                    self.save_state();
                    let name = probe
                        .filename
                        .or(suggested_filename)
                        .unwrap_or_else(|| "dynamic.torrent".to_string());
                    tracing::info!("检测到动态种子响应 ({name})，已携带 Cookie 内存拉取并无缝转交 BT 引擎");
                    return Ok(HttpAddOutcome::HandoffTorrent {
                        filename: name,
                        bytes,
                    });
                }
                Err(e) => {
                    tracing::warn!("动态种子响应内存解析失败，回退普通 HTTP 下载: {e:#}");
                }
            }
        }

        // 如果目标是画廊/图站二级预览网页（返回 text/html 且并非显式下载 .html 文件），自动穿透提取真正的高清原图
        let explicit_html_ext = {
            let path_l = parsed.path().to_ascii_lowercase();
            path_l.ends_with(".html") || path_l.ends_with(".htm")
        };
        let mut resolved_from_html = false;
        if resolve_html_image
            && !explicit_html_ext
            && is_html_content_type(probe.content_type.as_deref())
            && probe.total_bytes.is_none_or(|b| b <= 2 * 1024 * 1024)
        {
            if let Ok(_permit) = self.html_resolve_sem.acquire().await {
                if let Ok(html_text) =
                    fetch_html_page(&self.client, &probe.final_url, &headers).await
                    && let Ok(base_url) = Url::parse(&probe.final_url)
                    && let Some(img_url) = extract_primary_image_url(&html_text, &base_url)
                    && img_url != probe.final_url
                {
                    tracing::info!(
                        "从二级网页 {} 自动解析出主图直链: {}",
                        probe.final_url,
                        img_url
                    );
                    headers.referer = Some(probe.final_url.clone());
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    if let Ok(img_probe) =
                        probe_http_resource(&self.client, &img_url, &headers, false).await
                    {
                        probe = img_probe;
                        resolved_from_html = true;
                    }
                }
            }
        }

        let base_filename = if resolved_from_html {
            // 若原图自身名称有效（非无意义的超长纯 hash），优先使用原图名；否则使用二级页编号（如 4430909-1）
            match probe.filename.clone() {
                Some(ref name) if has_valid_extension(name) && name.len() <= 80 => name.clone(),
                _ => original_url_name
                    .or(probe.filename)
                    .unwrap_or_else(|| format!("image_{id}")),
            }
        } else {
            suggested_filename
                .filter(|s| !s.trim().is_empty())
                .or(probe.filename)
                .unwrap_or_else(|| format!("download_{id}.bin"))
        };
        let raw_filename =
            ensure_filename_extension(&base_filename, probe.content_type.as_deref());
        let safe_filename = sanitize_filename(&raw_filename);
        let final_path = unique_target_path(&output_folder, &safe_filename);
        let final_name = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&safe_filename)
            .to_string();
        let part_path = make_part_path(&final_path);

        let (single_stream, segments) = match probe.total_bytes {
            Some(total) if total > 0 && probe.accept_ranges => {
                let seg_count = if total >= MIN_SPLIT_SIZE { threads } else { 1 };
                (false, build_segments(total, seg_count))
            }
            Some(0) => (false, Vec::new()),
            _ => (
                true,
                vec![HttpSegmentState {
                    index: 0,
                    start: 0,
                    end: 0,
                    downloaded: 0,
                }],
            ),
        };

        // 处理 0 字节空文件直接完成
        let zero_byte_done = probe.total_bytes == Some(0);
        if zero_byte_done {
            let _ = std::fs::File::create(&final_path);
        }

        {
            let mut g = self.inner.write().unwrap();
            if let Some(rec) = g.tasks.get_mut(&id) {
                rec.final_url = probe.final_url;
                rec.filename = final_name.clone();
                rec.final_path = final_path;
                rec.part_path = part_path;
                rec.total_bytes = probe.total_bytes;
                rec.accept_ranges = probe.accept_ranges;
                rec.single_stream = single_stream;
                rec.etag = probe.etag;
                rec.last_modified = probe.last_modified;
                rec.headers = headers;
                rec.segments = segments;
                rec.status = if zero_byte_done {
                    HttpTaskStatus::Completed
                } else if paused {
                    HttpTaskStatus::Paused
                } else {
                    HttpTaskStatus::Downloading
                };
                rec.error = None;
            }
        }
        self.save_state();

        if !paused && !zero_byte_done {
            self.start_workers(id).await?;
        }

        Ok(HttpAddOutcome::AddedHttp {
            id,
            filename: final_name,
        })
    }

    pub async fn resume(&self, id: u64) -> anyhow::Result<()> {
        self.resume_inner(id, false).await
    }

    async fn resume_inner(&self, id: u64, auto: bool) -> anyhow::Result<()> {
        // 带来源的任务（网盘等临时直链）：每次继续前先重新解析最新直链，再无缝续传
        let source = {
            let mut g = self.inner.write().unwrap();
            if !auto {
                g.auto_refresh_attempts.remove(&id);
            }
            if g.running.contains_key(&id) {
                return Ok(());
            }
            let Some(rec) = g.tasks.get(&id) else {
                bail!("HTTP 任务 {id} 不存在");
            };
            if rec.status == HttpTaskStatus::Completed {
                return Ok(());
            }
            rec.source.clone()
        };
        if let Some(src) = source {
            if let Err(e) = self.refresh_sourced_link(id, src).await {
                if let Ok(mut g) = self.inner.write()
                    && let Some(rec) = g.tasks.get_mut(&id)
                {
                    rec.status = HttpTaskStatus::Error;
                    rec.error = Some(format!("获取下载直链失败: {e:#}"));
                }
                self.save_state();
                return Err(e);
            }
            self.save_state();
            let completed = self
                .inner
                .read()
                .ok()
                .and_then(|g| g.tasks.get(&id).map(|r| r.status == HttpTaskStatus::Completed))
                .unwrap_or(false);
            if completed {
                return Ok(());
            }
            return self.start_workers(id).await;
        }

        let should_start = {
            let mut g = self.inner.write().unwrap();
            if g.running.contains_key(&id) {
                return Ok(());
            }
            let Some(rec) = g.tasks.get_mut(&id) else {
                bail!("HTTP 任务 {id} 不存在");
            };
            if rec.status == HttpTaskStatus::Completed {
                return Ok(());
            }
            // 如果之前探测阶段就失败导致没有 segments，尝试重新探测
            if rec.segments.is_empty() && rec.total_bytes.is_none() {
                rec.status = HttpTaskStatus::Probing;
                rec.error = None;
                false
            } else {
                // 如果临时文件丢失，清零分片进度从头拉取，确保不会产生空洞损坏文件
                if !rec.part_path.exists() {
                    for seg in &mut rec.segments {
                        seg.downloaded = 0;
                    }
                }
                rec.status = HttpTaskStatus::Downloading;
                rec.error = None;
                true
            }
        };

        if !should_start {
            let (url, threads, output_folder, headers) = {
                let g = self.inner.read().unwrap();
                let rec = g.tasks.get(&id).context("任务不存在")?;
                (
                    rec.url.clone(),
                    rec.threads,
                    rec.output_folder.clone(),
                    rec.headers.clone(),
                )
            };
            let probe = probe_http_resource(
                &self.client,
                &url,
                &headers,
                is_baidu_pcs_url(&url),
            )
            .await?;
            let raw_filename = probe.filename.unwrap_or_else(|| format!("download_{id}.bin"));
            let safe_filename = sanitize_filename(&raw_filename);
            let final_path = unique_target_path(&output_folder, &safe_filename);
            let part_path = make_part_path(&final_path);
            let (single_stream, segments) = match probe.total_bytes {
                Some(total) if total > 0 && probe.accept_ranges => {
                    let seg_count = if total >= MIN_SPLIT_SIZE { threads } else { 1 };
                    (false, build_segments(total, seg_count))
                }
                _ => (
                    true,
                    vec![HttpSegmentState {
                        index: 0,
                        start: 0,
                        end: 0,
                        downloaded: 0,
                    }],
                ),
            };
            {
                let mut g = self.inner.write().unwrap();
                if let Some(rec) = g.tasks.get_mut(&id) {
                    rec.final_url = probe.final_url;
                    rec.filename = final_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&safe_filename)
                        .to_string();
                    rec.final_path = final_path;
                    rec.part_path = part_path;
                    rec.total_bytes = probe.total_bytes;
                    rec.accept_ranges = probe.accept_ranges;
                    rec.single_stream = single_stream;
                    rec.etag = probe.etag;
                    rec.last_modified = probe.last_modified;
                    rec.segments = segments;
                    rec.status = HttpTaskStatus::Downloading;
                    rec.error = None;
                }
            }
        }

        self.save_state();
        self.start_workers(id).await
    }

    pub fn pause(&self, id: u64) {
        {
            let mut g = self.inner.write().unwrap();
            if let Some(rh) = g.running.remove(&id) {
                let _ = rh.cancel_tx.send(true);
                if let Some(rec) = g.tasks.get_mut(&id) {
                    for (seg, counter) in rec.segments.iter_mut().zip(rh.seg_counters.iter()) {
                        seg.downloaded = counter.load(Ordering::Relaxed);
                    }
                    if rec.status == HttpTaskStatus::Downloading {
                        rec.status = HttpTaskStatus::Paused;
                    }
                }
            } else if let Some(rec) = g.tasks.get_mut(&id)
                && matches!(rec.status, HttpTaskStatus::Downloading | HttpTaskStatus::Probing)
            {
                rec.status = HttpTaskStatus::Paused;
            }
            g.speeds.remove(&id);
        }
        self.save_state();
    }

    pub fn pause_all(&self) {
        let ids: Vec<u64> = self
            .inner
            .read()
            .map(|g| g.tasks.keys().copied().collect())
            .unwrap_or_default();
        for id in ids {
            self.pause(id);
        }
    }

    pub async fn resume_all(&self) {
        let ids: Vec<u64> = {
            let g = self.inner.read().unwrap();
            g.tasks
                .values()
                .filter(|r| {
                    // 带来源的网盘任务由网盘模块按并发上限排队恢复，避免一次性全部开始触发限流
                    r.source.is_none()
                        && matches!(r.status, HttpTaskStatus::Paused | HttpTaskStatus::Error)
                })
                .map(|r| r.id)
                .collect()
        };
        for id in ids {
            let _ = self.resume(id).await;
        }
    }

    pub fn delete(&self, id: u64, delete_files: bool) {
        self.delete_many(&[id], delete_files);
    }

    pub fn delete_many(&self, ids: &[u64], delete_files: bool) {
        if ids.is_empty() {
            return;
        }
        let mut removed_records = Vec::with_capacity(ids.len());
        {
            let mut g = self.inner.write().unwrap();
            for &id in ids {
                if let Some(rh) = g.running.remove(&id) {
                    let _ = rh.cancel_tx.send(true);
                }
                g.speeds.remove(&id);
                if let Some(rec) = g.tasks.remove(&id) {
                    removed_records.push(rec);
                }
            }
        }
        self.save_state();

        if delete_files && !removed_records.is_empty() {
            let mut retry_paths = Vec::new();
            for rec in removed_records {
                for path in [rec.part_path, rec.final_path] {
                    if path.exists() && std::fs::remove_file(&path).is_err() {
                        retry_paths.push(path);
                    }
                }
            }
            if !retry_paths.is_empty() {
                // Windows 上刚取消的下载线程可能短暂占用 .rbitpart 句柄，延迟重试确保彻底清理
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    for p in retry_paths {
                        let _ = std::fs::remove_file(p);
                    }
                });
            }
        }
    }

    pub fn shutdown(&self) {
        self.pause_all();
        self.save_state();
    }

    async fn start_workers(&self, id: u64) -> anyhow::Result<()> {
        let rec = {
            let g = self.inner.read().unwrap();
            g.tasks.get(&id).cloned().context("HTTP 任务不存在")?
        };

        // 确保下载目录与 `.rbitpart` 文件就绪（多片续传不截断，仅在新建或单流重下时建文件）
        if let Some(parent) = rec.part_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .open(&rec.part_path)
            .await
            .with_context(|| format!("打开临时文件失败: {}", rec.part_path.display()))?;

        if let Some(total) = rec.total_bytes
            && !rec.single_stream
        {
            let meta = file.metadata().await?;
            if meta.len() != total {
                file.set_len(total).await.context("预分配文件空间失败")?;
            }
        } else if rec.single_stream {
            // 不支持 Range 的服务器无法断点续传，重启流式任务时需清零重下
            file.set_len(0).await?;
        }
        drop(file);

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let seg_counters: Vec<Arc<AtomicU64>> = rec
            .segments
            .iter()
            .map(|s| {
                Arc::new(AtomicU64::new(if rec.single_stream {
                    0
                } else {
                    s.downloaded
                }))
            })
            .collect();
        let active_workers = Arc::new(AtomicU64::new(0));

        {
            let mut g = self.inner.write().unwrap();
            if rec.single_stream
                && let Some(t) = g.tasks.get_mut(&id)
                && let Some(first) = t.segments.first_mut()
            {
                first.downloaded = 0;
            }
            g.running.insert(
                id,
                RunningHandle {
                    cancel_tx,
                    seg_counters: seg_counters.clone(),
                    active_workers: active_workers.clone(),
                },
            );
        }

        let initial_downloaded = if rec.single_stream {
            0
        } else {
            rec.downloaded_bytes()
        };
        let max_range_chunk = if matches!(rec.source, Some(HttpTaskSource::BaiduPan { .. }))
            || is_baidu_pcs_url(&rec.final_url)
        {
            Some(BAIDU_MAX_RANGE_CHUNK)
        } else {
            None
        };

        let mgr = self.clone();
        tokio::spawn(async move {
            let mut join_handles = Vec::new();
            for (idx, seg) in rec.segments.iter().cloned().enumerate() {
                if seg.is_done(rec.single_stream) {
                    continue;
                }
                let counter = seg_counters[idx].clone();
                let client = mgr.client.clone();
                let limiter = mgr.rate_limiter.clone();
                let part_path = rec.part_path.clone();
                let url = rec.final_url.clone();
                let etag = rec.etag.clone();
                let headers = rec.headers.clone();
                let single_stream = rec.single_stream;
                let mut rx = cancel_rx.clone();
                let workers_ref = active_workers.clone();

                let h = tokio::spawn(async move {
                    workers_ref.fetch_add(1, Ordering::Relaxed);
                    let res = download_segment_with_retry(
                        &client,
                        &url,
                        &headers,
                        &part_path,
                        seg,
                        single_stream,
                        etag.as_deref(),
                        max_range_chunk,
                        counter,
                        &limiter,
                        &mut rx,
                    )
                    .await;
                    workers_ref.fetch_sub(1, Ordering::Relaxed);
                    res
                });
                join_handles.push(h);
            }

            let mut first_error: Option<String> = None;
            for h in join_handles {
                match h.await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        if first_error.is_none() {
                            first_error = Some(format!("{e:#}"));
                        }
                    }
                    Err(e) => {
                        if first_error.is_none() {
                            first_error = Some(format!("下载线程异常退出: {e}"));
                        }
                    }
                }
            }

            // 如果是用户主动暂停/取消，不改写为错误状态
            if *cancel_rx.borrow() {
                mgr.save_state();
                return;
            }

            // 汇总结果
            let mut auto_retry = false;
            let finalized = {
                let mut g = mgr.inner.write().unwrap();
                if let Some(rh) = g.running.remove(&id)
                    && let Some(t) = g.tasks.get_mut(&id)
                {
                    for (seg, c) in t.segments.iter_mut().zip(rh.seg_counters.iter()) {
                        seg.downloaded = c.load(Ordering::Relaxed);
                    }
                }
                g.speeds.remove(&id);

                if let Some(err_msg) = first_error {
                    // 若本轮下载已有实际进度（例如长时间下载后 dlink 8 小时自然过期），重置连续自动续签计数
                    let progressed = g
                        .tasks
                        .get(&id)
                        .is_some_and(|t| t.downloaded_bytes() > initial_downloaded);
                    if progressed {
                        g.auto_refresh_attempts.remove(&id);
                    }
                    let can_retry = g.tasks.get(&id).is_some_and(|t| t.source.is_some())
                        && looks_like_link_expired(&err_msg)
                        && g.auto_refresh_attempts.get(&id).copied().unwrap_or(0)
                            < MAX_AUTO_LINK_REFRESH;
                    if can_retry {
                        *g.auto_refresh_attempts.entry(id).or_insert(0) += 1;
                        if let Some(t) = g.tasks.get_mut(&id) {
                            t.status = HttpTaskStatus::Paused;
                            t.error = Some(format!("下载链接已失效，正在自动续签：{err_msg}"));
                        }
                        auto_retry = true;
                    } else if let Some(t) = g.tasks.get_mut(&id) {
                        t.status = HttpTaskStatus::Error;
                        t.error = Some(err_msg);
                    }
                    None
                } else if let Some(t) = g.tasks.get_mut(&id) {
                    if t.single_stream {
                        t.total_bytes = Some(t.downloaded_bytes());
                    }
                    let paths = (t.part_path.clone(), t.final_path.clone());
                    g.auto_refresh_attempts.remove(&id);
                    Some(paths)
                } else {
                    None
                }
            };

            if auto_retry {
                mgr.save_state();
                spawn_auto_refresh_resume(mgr.clone(), id);
                return;
            }

            if let Some((part_path, final_path)) = finalized {
                // 全部片完成，将 `.rbitpart` 原子重命名为最终文件
                let rename_res = tokio::fs::rename(&part_path, &final_path).await;
                let mut g = mgr.inner.write().unwrap();
                if let Some(t) = g.tasks.get_mut(&id) {
                    match rename_res {
                        Ok(()) => {
                            t.status = HttpTaskStatus::Completed;
                            t.error = None;
                        }
                        Err(e) => {
                            t.status = HttpTaskStatus::Error;
                            t.error = Some(format!("写入最终文件失败: {e}"));
                        }
                    }
                }
            }
            mgr.save_state();
        });

        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_segment_with_retry(
    client: &Client,
    url: &str,
    headers: &HttpRequestHeaders,
    part_path: &Path,
    seg: HttpSegmentState,
    single_stream: bool,
    expected_etag: Option<&str>,
    max_range_chunk: Option<u64>,
    counter: Arc<AtomicU64>,
    limiter: &AsyncRateLimiter,
    cancel_rx: &mut watch::Receiver<bool>,
) -> anyhow::Result<()> {
    const MAX_RETRIES: usize = 3;
    let mut attempt = 0usize;

    loop {
        if *cancel_rx.borrow() {
            return Ok(());
        }

        let before = counter.load(Ordering::Relaxed);
        let res = download_segment_once(
            client,
            url,
            headers,
            part_path,
            &seg,
            single_stream,
            expected_etag,
            max_range_chunk,
            &counter,
            limiter,
            cancel_rx,
        )
        .await;

        match res {
            Ok(()) => return Ok(()),
            Err(e) => {
                if *cancel_rx.borrow() {
                    return Ok(());
                }
                let after = counter.load(Ordering::Relaxed);
                if after > before {
                    // 本轮已取得实际数据进度，重置连续失败计数，防止超大文件偶发断流耗尽重试次数
                    attempt = 1;
                } else {
                    attempt += 1;
                }
                let err_text = format!("{e:#}");
                // 403 / 401 / 410 等临时链接失效类错误立即返回，交由外层触发自动续签，不空等退避重试
                if single_stream || looks_like_link_expired(&err_text) || attempt > MAX_RETRIES {
                    return Err(e);
                }
                tracing::warn!(
                    "HTTP 分片 #{} 传输中断，第 {attempt}/{MAX_RETRIES} 次断点重连: {e:#}",
                    seg.index
                );
                let backoff = Duration::from_secs(attempt as u64 * 2);
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = cancel_rx.changed() => return Ok(()),
                }
            }
        }
    }
}

/// 读取错误响应体的简短文本摘要（限长且带超时），便于定位 CDN 错误码（如 31326 / hitcode）
async fn read_error_body_snippet(mut resp: reqwest::Response) -> String {
    let mut buf = Vec::with_capacity(256);
    let read_fut = async {
        while let Ok(Some(chunk)) = resp.chunk().await {
            let take = chunk.len().min(256usize.saturating_sub(buf.len()));
            buf.extend_from_slice(&chunk[..take]);
            if buf.len() >= 256 {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), read_fut).await;
    let text = String::from_utf8_lossy(&buf);
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        String::new()
    } else {
        let truncated: String = compact.chars().take(160).collect();
        format!(" - {truncated}")
    }
}

fn is_baidu_pcs_url(url: &str) -> bool {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| h == "baidupcs.com" || h.ends_with(".baidupcs.com"))
}

#[allow(clippy::too_many_arguments)]
async fn download_segment_once(
    client: &Client,
    url: &str,
    headers: &HttpRequestHeaders,
    part_path: &Path,
    seg: &HttpSegmentState,
    single_stream: bool,
    expected_etag: Option<&str>,
    max_range_chunk: Option<u64>,
    counter: &Arc<AtomicU64>,
    limiter: &AsyncRateLimiter,
    cancel_rx: &mut watch::Receiver<bool>,
) -> anyhow::Result<()> {
    if single_stream {
        let req = apply_extra_headers(client.get(url), headers);
        let mut resp = tokio::select! {
            r = req.send() => r.context("HTTP 连接失败")?,
            _ = cancel_rx.changed() => return Ok(()),
        };
        let status = resp.status();
        if !status.is_success() {
            let detail = read_error_body_snippet(resp).await;
            bail!("服务器返回错误状态码: {status}{detail}");
        }

        let mut file = OpenOptions::new()
            .write(true)
            .open(part_path)
            .await
            .with_context(|| format!("打开分片写入句柄失败: {}", part_path.display()))?;
        file.seek(SeekFrom::Start(0)).await?;

        let mut buf = Vec::with_capacity(FLUSH_THRESHOLD_BYTES);
        let mut written_in_seg = 0u64;

        loop {
            let next_chunk = tokio::select! {
                c = resp.chunk() => c.context("读取响应数据流失败")?,
                _ = cancel_rx.changed() => {
                    if !buf.is_empty() {
                        file.write_all(&buf).await?;
                        written_in_seg += buf.len() as u64;
                        counter.store(written_in_seg, Ordering::Relaxed);
                        buf.clear();
                    }
                    file.flush().await?;
                    return Ok(());
                }
            };
            let Some(chunk) = next_chunk else {
                break;
            };
            limiter.acquire(chunk.len()).await;
            buf.extend_from_slice(&chunk);
            if buf.len() >= FLUSH_THRESHOLD_BYTES {
                file.write_all(&buf).await?;
                written_in_seg += buf.len() as u64;
                counter.store(written_in_seg, Ordering::Relaxed);
                buf.clear();
            }
        }
        if !buf.is_empty() {
            file.write_all(&buf).await?;
            written_in_seg += buf.len() as u64;
            counter.store(written_in_seg, Ordering::Relaxed);
        }
        file.flush().await?;
        return Ok(());
    }

    let target_len = seg.total_len(false);
    let mut written_in_seg = counter.load(Ordering::Relaxed);
    if written_in_seg >= target_len {
        return Ok(());
    }

    let mut file = OpenOptions::new()
        .write(true)
        .open(part_path)
        .await
        .with_context(|| format!("打开分片写入句柄失败: {}", part_path.display()))?;
    file.seek(SeekFrom::Start(seg.start + written_in_seg)).await?;

    let mut buf = Vec::with_capacity(FLUSH_THRESHOLD_BYTES);

    while written_in_seg < target_len {
        if *cancel_rx.borrow() {
            file.flush().await?;
            return Ok(());
        }

        let range_start = seg.start + written_in_seg;
        let range_end = match max_range_chunk {
            Some(cap) if cap > 0 => range_start
                .saturating_add(cap.saturating_sub(1))
                .min(seg.end),
            _ => seg.end,
        };
        let window_target = range_end - range_start + 1;

        let req = apply_extra_headers(client.get(url), headers)
            .header(RANGE, format!("bytes={range_start}-{range_end}"));

        let mut resp = tokio::select! {
            r = req.send() => r.context("HTTP 连接失败")?,
            _ = cancel_rx.changed() => {
                file.flush().await?;
                return Ok(());
            }
        };

        let status = resp.status();
        if status == StatusCode::PARTIAL_CONTENT {
            if let Some(exp) = expected_etag
                && let Some(actual) = resp.headers().get(ETAG).and_then(|v| v.to_str().ok())
                && actual != exp
            {
                bail!("远端文件 ETag 已变更（源文件已更新），请删除任务重新下载");
            }
        } else if status == StatusCode::OK
            && seg.index == 0
            && written_in_seg == 0
            && max_range_chunk.is_none()
        {
            // 某些单分片场景服务器忽略 Range 直接返回 200 OK，允许继续写入
        } else {
            let detail = read_error_body_snippet(resp).await;
            bail!(
                "服务器未返回 206 分片响应（实际返回 {status}{detail}），可能不支持断点续传"
            );
        }

        let mut window_written = 0u64;

        loop {
            let next_chunk = tokio::select! {
                c = resp.chunk() => c.context("读取响应数据流失败")?,
                _ = cancel_rx.changed() => {
                    if !buf.is_empty() {
                        file.write_all(&buf).await?;
                        written_in_seg += buf.len() as u64;
                        counter.store(written_in_seg, Ordering::Relaxed);
                        buf.clear();
                    }
                    file.flush().await?;
                    return Ok(());
                }
            };

            let Some(chunk) = next_chunk else {
                break;
            };

            // 防止部分不规范服务器多吐字节越界覆盖下一窗口/分片
            let remain = window_target.saturating_sub(window_written + buf.len() as u64) as usize;
            if remain == 0 {
                break;
            }
            let slice = &chunk[..chunk.len().min(remain)];

            limiter.acquire(slice.len()).await;
            buf.extend_from_slice(slice);

            if buf.len() >= FLUSH_THRESHOLD_BYTES {
                file.write_all(&buf).await?;
                let n = buf.len() as u64;
                written_in_seg += n;
                window_written += n;
                counter.store(written_in_seg, Ordering::Relaxed);
                buf.clear();
            }
        }

        if !buf.is_empty() {
            file.write_all(&buf).await?;
            let n = buf.len() as u64;
            written_in_seg += n;
            window_written += n;
            counter.store(written_in_seg, Ordering::Relaxed);
            buf.clear();
        }

        if window_written < window_target {
            file.flush().await?;
            bail!(
                "分片 #{} 提前断流（已收到 {written_in_seg} / {target_len} 字节）",
                seg.index
            );
        }
    }

    file.flush().await?;
    Ok(())
}

struct ProbeInfo {
    final_url: String,
    filename: Option<String>,
    content_type: Option<String>,
    total_bytes: Option<u64>,
    accept_ranges: bool,
    etag: Option<String>,
    last_modified: Option<String>,
}

async fn fetch_html_page(
    client: &Client,
    url: &str,
    extra_headers: &HttpRequestHeaders,
) -> anyhow::Result<String> {
    let mut resp = apply_extra_headers(client.get(url), extra_headers)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .context("拉取二级 HTML 页面失败")?;
    if !resp.status().is_success() {
        bail!("拉取二级 HTML 失败: {}", resp.status());
    }
    let mut buf = Vec::new();
    const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
    while let Some(chunk) = resp.chunk().await? {
        let take = chunk.len().min(MAX_HTML_BYTES.saturating_sub(buf.len()));
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_HTML_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn probe_http_resource(
    client: &Client,
    url: &str,
    extra_headers: &HttpRequestHeaders,
    skip_head: bool,
) -> anyhow::Result<ProbeInfo> {
    // 先尝试 HEAD 探测（百度网盘 PCS 节点会直接 403 拒绝 HEAD，skip_head 时跳过省一次无效 RTT）
    if !skip_head
        && let Ok(resp) = apply_extra_headers(client.head(url), extra_headers)
            .timeout(Duration::from_secs(15))
            .send()
            .await
        && resp.status().is_success()
    {
        let final_url = resp.url().to_string();
        let headers = resp.headers();
        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let total_bytes = headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        let accept_ranges = headers
            .get(ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("bytes"));
        let etag = headers
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let last_modified = headers
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let filename = extract_filename_from_cd(headers)
            .or_else(|| extract_filename_from_url(resp.url()));

        // 若 HEAD 已清晰给出大小且声明支持 bytes，或明确返回了 text/html 页面，直接返回
        if (total_bytes.is_some() && accept_ranges)
            || is_html_content_type(content_type.as_deref())
        {
            return Ok(ProbeInfo {
                final_url,
                filename,
                content_type,
                total_bytes,
                accept_ranges,
                etag,
                last_modified,
            });
        }
    }

    // 回退或二次确认：发送 Range: bytes=0-0 GET 请求实测服务器对断点续传的支持
    let resp = apply_extra_headers(client.get(url), extra_headers)
        .header(RANGE, "bytes=0-0")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .context("连接 HTTP 服务器失败")?;

    let status = resp.status();
    if status == StatusCode::RANGE_NOT_SATISFIABLE
        && resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total)
            == Some(0)
    {
        let final_url = resp.url().to_string();
        let headers = resp.headers();
        return Ok(ProbeInfo {
            final_url,
            filename: extract_filename_from_cd(headers)
                .or_else(|| extract_filename_from_url(resp.url())),
            content_type: headers
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            total_bytes: Some(0),
            accept_ranges: true,
            etag: headers
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            last_modified: headers
                .get(LAST_MODIFIED)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
        });
    }
    if !status.is_success() && status != StatusCode::PARTIAL_CONTENT {
        let detail = read_error_body_snippet(resp).await;
        bail!("HTTP 探测失败，服务器返回状态码: {status}{detail}");
    }

    let final_url = resp.url().to_string();
    let headers = resp.headers();
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let etag = headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let last_modified = headers
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let filename = extract_filename_from_cd(headers)
        .or_else(|| extract_filename_from_url(resp.url()));

    if status == StatusCode::PARTIAL_CONTENT {
        let total_from_range = headers
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total);
        return Ok(ProbeInfo {
            final_url,
            filename,
            content_type,
            total_bytes: total_from_range,
            accept_ranges: total_from_range.is_some(),
            etag,
            last_modified,
        });
    }

    let total_bytes = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());

    Ok(ProbeInfo {
        final_url,
        filename,
        content_type,
        total_bytes,
        accept_ranges: false,
        etag,
        last_modified,
    })
}

/// 解析 `Content-Range: bytes 0-0/123456` 中的总字节数 `123456`
pub fn parse_content_range_total(header_val: &str) -> Option<u64> {
    let slash = header_val.rfind('/')?;
    let total_part = header_val[slash + 1..].trim();
    if total_part == "*" {
        return None;
    }
    total_part.parse::<u64>().ok()
}

/// 均匀切分 `[0, total - 1]` 为 `threads` 个闭区间分片
pub fn build_segments(total: u64, threads: usize) -> Vec<HttpSegmentState> {
    let n = threads.max(1).min(total as usize).max(1);
    let base = total / n as u64;
    let rem = total % n as u64;
    let mut out = Vec::with_capacity(n);
    let mut cursor = 0u64;
    for i in 0..n {
        let len = base + if (i as u64) < rem { 1 } else { 0 };
        let start = cursor;
        let end = start + len - 1;
        out.push(HttpSegmentState {
            index: i,
            start,
            end,
            downloaded: 0,
        });
        cursor = end + 1;
    }
    out
}

/// 仅解码 URL 路径/文件名中的 `%XX` 字节序列（保留 `+` 原样，不会误转空格）
pub fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 从 `Content-Disposition` 响应头提取文件名（优先支持 RFC 5987 `filename*=UTF-8''...`）
pub fn extract_filename_from_cd(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let raw = headers.get(CONTENT_DISPOSITION)?.to_str().ok()?;
    for part in raw.split(';') {
        let p = part.trim();
        let lower = p.to_ascii_lowercase();
        if lower.starts_with("filename*=") {
            let val = p[10..].trim().trim_matches('"');
            let encoded = val.split("''").nth(1).unwrap_or(val);
            let decoded = percent_decode_utf8(encoded);
            if !decoded.trim().is_empty() {
                return Some(decoded);
            }
        }
    }
    for part in raw.split(';') {
        let p = part.trim();
        let lower = p.to_ascii_lowercase();
        if lower.starts_with("filename=") {
            let val = p[9..].trim().trim_matches('"');
            if !val.trim().is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

pub fn extract_filename_from_url(url: &Url) -> Option<String> {
    let seg = url.path_segments()?.rfind(|s| !s.is_empty())?;
    let decoded = percent_decode_utf8(seg);
    if decoded.trim().is_empty() {
        None
    } else {
        Some(decoded)
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() {
        "download.bin".to_string()
    } else {
        trimmed.to_string()
    }
}

fn unique_target_path(folder: &Path, filename: &str) -> PathBuf {
    let candidate = folder.join(filename);
    if !candidate.exists() && !make_part_path(&candidate).exists() {
        return candidate;
    }
    let stem = candidate
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let ext = candidate.extension().and_then(|e| e.to_str());
    for i in 1..10000 {
        let next_name = match ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let next = folder.join(next_name);
        if !next.exists() && !make_part_path(&next).exists() {
            return next;
        }
    }
    folder.join(format!("{stem}_{}", now_unix_secs()))
}

fn make_part_path(final_path: &Path) -> PathBuf {
    let mut os = final_path.as_os_str().to_os_string();
    os.push(".rbitpart");
    PathBuf::from(os)
}

/// 与 `unique_target_path` 相同，但额外避开已被其他未完成任务预占的路径（排队任务尚未创建临时文件）
#[cfg_attr(not(feature = "baidu"), allow(dead_code))]
fn unique_target_path_excluding(folder: &Path, filename: &str, reserved: &[PathBuf]) -> PathBuf {
    let taken = |p: &Path| p.exists() || make_part_path(p).exists() || reserved.iter().any(|r| r == p);
    let candidate = folder.join(filename);
    if !taken(&candidate) {
        return candidate;
    }
    let stem = candidate
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download")
        .to_string();
    let ext = candidate.extension().and_then(|e| e.to_str()).map(str::to_string);
    for i in 1..10000 {
        let next_name = match &ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let next = folder.join(next_name);
        if !taken(&next) {
            return next;
        }
    }
    folder.join(format!("{stem}_{}", now_unix_secs()))
}

/// 带来源任务链接失效时自动续签并重启（经由普通函数 + Box::pin 断开 async 递归类型）
fn spawn_auto_refresh_resume(mgr: HttpManager, id: u64) {
    let fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            if let Err(e) = mgr.resume_inner(id, true).await {
                tracing::warn!("任务 {id} 自动续签下载链接失败: {e:#}");
            }
        });
    tokio::spawn(fut);
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 智能判断一个 HTTP(S) 链接应走 BT 种子解析还是 HTTP 直链下载
pub fn is_probable_torrent_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.starts_with("magnet:") {
        return true;
    }
    if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if let Ok(parsed) = Url::parse(trimmed) {
        return parsed.path().to_ascii_lowercase().ends_with(".torrent");
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_segments_exact_coverage() {
        let segs = build_segments(100, 8);
        assert_eq!(segs.len(), 8);
        assert_eq!(segs.first().unwrap().start, 0);
        assert_eq!(segs.last().unwrap().end, 99);
        let sum: u64 = segs.iter().map(|s| s.total_len(false)).sum();
        assert_eq!(sum, 100);
        for w in segs.windows(2) {
            assert_eq!(w[0].end + 1, w[1].start);
        }
    }

    #[test]
    fn test_parse_content_range_total() {
        assert_eq!(parse_content_range_total("bytes 0-0/1048576"), Some(1048576));
        assert_eq!(parse_content_range_total("bytes 0-100/*"), None);
    }

    #[test]
    fn test_is_probable_torrent_url() {
        assert!(is_probable_torrent_url("magnet:?xt=urn:btih:1234"));
        assert!(is_probable_torrent_url(
            "https://releases.ubuntu.com/24.04/ubuntu.iso.torrent?mirror=1"
        ));
        assert!(!is_probable_torrent_url(
            "https://releases.ubuntu.com/24.04/ubuntu.iso"
        ));
    }

    #[test]
    fn test_sanitize_filename() {
        assert_eq!(sanitize_filename("hello:world?.zip"), "hello_world_.zip");
    }

    #[test]
    fn test_percent_decode_utf8_preserves_plus() {
        assert_eq!(
            percent_decode_utf8("C%2B%2B+A%E6%B5%8B%E8%AF%95.zip"),
            "C+++A测试.zip"
        );
    }

    #[tokio::test]
    async fn test_http_multithread_and_resume_after_restart() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 准备 2.5 MiB 可验证的确定性负载（触发多线程 Range 切分）
        let payload_len = 2 * 1024 * 1024 + 512 * 1024;
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..payload_len)
                .map(|i| ((i * 31 + 17) % 251) as u8)
                .collect(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_data = payload.clone();
        let server_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let data = server_data.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let n = match sock.read(&mut req_buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req_str = String::from_utf8_lossy(&req_buf[..n]);
                    let first_line = req_str.lines().next().unwrap_or("");
                    let is_head = first_line.starts_with("HEAD ");
                    let range_hdr = req_str.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.trim().eq_ignore_ascii_case("range") {
                            Some(v.trim().to_string())
                        } else {
                            None
                        }
                    });

                    if is_head {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                            data.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }

                    if let Some(r) = range_hdr.and_then(|s| s.strip_prefix("bytes=").map(str::to_string)) {
                        let (a, b) = r.split_once('-').unwrap();
                        let start: usize = a.parse().unwrap();
                        let end: usize = b.parse().unwrap_or(data.len() - 1).min(data.len() - 1);
                        let slice = &data[start..=end];
                        let header = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            data.len()
                        );
                        if sock.write_all(header.as_bytes()).await.is_err() {
                            return;
                        }
                        // 分块缓速写出，方便测试中途触发暂停和断点续传
                        for chunk in slice.chunks(64 * 1024) {
                            if sock.write_all(chunk).await.is_err() {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(8)).await;
                        }
                    } else {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(&data).await;
                    }
                });
            }
        });

        let tmp_dir = std::env::temp_dir().join(format!("rbit_http_test_{}", now_unix_secs()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let state_file = tmp_dir.join("http_tasks.json");
        let client = Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{addr}/test_archive.bin");

        // 阶段一：4 线程开始下载，下载中途暂停并模拟退出
        let mgr1 = HttpManager::load_or_new(client.clone(), state_file.clone(), 0);
        let HttpAddOutcome::AddedHttp { id: task_id, filename: name } = mgr1
            .add_task(
                url,
                tmp_dir.clone(),
                4,
                false,
                HttpRequestHeaders::default(),
                None,
                true,
                true,
            )
            .await
            .unwrap()
        else {
            panic!("预期普通 HTTP 文件任务");
        };
        assert_eq!(name, "test_archive.bin");

        // 等待至少写入一部分分片数据后立即暂停
        for _ in 0..40 {
            let (snaps, _) = mgr1.snapshot();
            if snaps.first().is_some_and(|s| s.progress_bytes > 256 * 1024) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        mgr1.shutdown();
        drop(mgr1);

        // 阶段二：模拟重启程序从 http_tasks.json 加载断点并继续下载
        let mgr2 = HttpManager::load_or_new(client, state_file.clone(), 0);
        let (snaps_before, _) = mgr2.snapshot();
        assert_eq!(snaps_before.len(), 1);
        assert!(snaps_before[0].accept_ranges);
        assert_eq!(snaps_before[0].segments.len(), 4);
        assert!(snaps_before[0].progress_bytes > 0);

        if snaps_before[0].status != HttpTaskStatus::Completed {
            mgr2.resume(task_id).await.unwrap();
            for _ in 0..200 {
                let (snaps, _) = mgr2.snapshot();
                if snaps[0].status == HttpTaskStatus::Completed {
                    break;
                }
                assert_ne!(
                    snaps[0].status,
                    HttpTaskStatus::Error,
                    "断点续传失败: {:?}",
                    snaps[0].error
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        let (snaps_after, _) = mgr2.snapshot();
        assert_eq!(snaps_after[0].status, HttpTaskStatus::Completed);
        assert_eq!(snaps_after[0].progress_bytes, payload_len as u64);

        let final_file = tmp_dir.join("test_archive.bin");
        let downloaded = std::fs::read(&final_file).unwrap();
        assert_eq!(downloaded.len(), payload.len());
        assert_eq!(downloaded, *payload);
        assert!(!make_part_path(&final_file).exists());

        server_task.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn test_html_gallery_page_auto_resolves_real_image() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let fake_jpeg: Arc<Vec<u8>> = Arc::new(
            (0..65536usize)
                .map(|i| if i == 0 { 0xFF } else if i == 1 { 0xD8 } else { (i % 251) as u8 })
                .collect(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let img_data = fake_jpeg.clone();
        let server_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let data = img_data.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let n = match sock.read(&mut req_buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let is_head = first.starts_with("HEAD ");
                    let path = first.split_whitespace().nth(1).unwrap_or("/");

                    if path.starts_with("/s/abc/4430909-1") {
                        let html = format!(
                            "<html><body><img id=\"img\" src=\"http://{addr}/h/1234567890abcdef1234567890abcdef?k=1&amp;v=2\" style=\"width:1280px;height:1800px\" /></body></html>"
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            html.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        if !is_head {
                            let _ = sock.write_all(html.as_bytes()).await;
                        }
                    } else if path.starts_with("/h/") {
                        // 验证自动带上了二级页作为 Referer，且返回无后缀 image/jpeg
                        let has_referer = req.lines().any(|l| {
                            l.to_ascii_lowercase().starts_with("referer:")
                                && l.contains("/s/abc/4430909-1")
                        });
                        if !has_referer {
                            let _ = sock
                                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                            return;
                        }
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        if !is_head {
                            let _ = sock.write_all(&data).await;
                        }
                    }
                });
            }
        });

        let tmp_dir = std::env::temp_dir().join(format!("rbit_gallery_test_{}", now_unix_secs()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let mgr = HttpManager::load_or_new(
            Client::builder().no_proxy().build().unwrap(),
            tmp_dir.join("http_tasks.json"),
            0,
        );

        let page_url = format!("http://{addr}/s/abc/4430909-1");
        let HttpAddOutcome::AddedHttp { filename: name, .. } = mgr
            .add_task(
                page_url,
                tmp_dir.clone(),
                4,
                false,
                HttpRequestHeaders::default(),
                None,
                true,
                true,
            )
            .await
            .unwrap()
        else {
            panic!("预期解析出画廊原图任务");
        };

        // 应保留清晰的二级页编号并由 image/jpeg 自动补上 .jpg 后缀！
        assert_eq!(name, "4430909-1.jpg");

        for _ in 0..80 {
            let (snaps, _) = mgr.snapshot();
            if snaps.first().is_some_and(|s| s.status == HttpTaskStatus::Completed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let final_bytes = std::fs::read(tmp_dir.join("4430909-1.jpg")).unwrap();
        assert_eq!(final_bytes, *fake_jpeg);

        server_task.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn test_dynamic_torrent_url_with_cookie_auto_hands_off_to_bt() {
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        use axum::{Router, routing::get};
        use tokio::net::TcpListener;

        let fake_torrent = b"d8:announce24:http://t.example/ann4:infod4:name4:testee".to_vec();
        let torrent_for_srv = fake_torrent.clone();

        let app = Router::new().route(
            "/download.php",
            get(move |hdrs: HeaderMap| {
                let body = torrent_for_srv.clone();
                async move {
                    let ok_cookie = hdrs
                        .get("cookie")
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|c| c.contains("passkey=secret123"));
                    if !ok_cookie {
                        return (StatusCode::FORBIDDEN, "login required").into_response();
                    }
                    (
                        [
                            ("content-type", "application/x-bittorrent"),
                            (
                                "content-disposition",
                                "attachment; filename=\"season1.torrent\"",
                            ),
                        ],
                        body,
                    )
                        .into_response()
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp_dir = std::env::temp_dir().join(format!("rbit_dyn_torrent_{}", now_unix_secs()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let client = Client::builder().no_proxy().build().unwrap();
        let mgr = HttpManager::load_or_new(client, tmp_dir.join("http_tasks.json"), 0);

        let url = format!("http://{addr}/download.php?id=999");
        let headers = HttpRequestHeaders {
            cookie: Some("passkey=secret123".to_string()),
            referer: Some(format!("http://{addr}/details.php?id=999")),
            user_agent: None,
        };

        let outcome = mgr
            .add_task(url, tmp_dir.clone(), 4, false, headers, None, true, true)
            .await
            .unwrap();

        match outcome {
            HttpAddOutcome::HandoffTorrent { filename, bytes } => {
                assert_eq!(filename, "season1.torrent");
                assert_eq!(bytes, fake_torrent);
            }
            HttpAddOutcome::AddedHttp { .. } => panic!("动态种子接口应自动转交 BT 引擎而非落盘"),
        }

        // 不应在 HTTP 列表残留任务，也不应在硬盘留下 .torrent 文件
        let (snaps, _) = mgr.snapshot();
        assert!(snaps.is_empty());
        assert!(!tmp_dir.join("season1.torrent").exists());

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn test_fetch_torrent_bytes_sends_cookie_and_validates_bencode() {
        use axum::http::HeaderMap;
        use axum::{Router, routing::get};
        use tokio::net::TcpListener;

        let app = Router::new()
            .route(
                "/ok.torrent",
                get(|hdrs: HeaderMap| async move {
                    let has_ck = hdrs
                        .get("cookie")
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|c| c.contains("uid=42"));
                    if has_ck {
                        "d4:infod4:name1:aee"
                    } else {
                        "<html>login</html>"
                    }
                }),
            )
            .route("/html.torrent", get(|| async { "<html>403</html>" }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::builder().no_proxy().build().unwrap();
        let ok_hdrs = HttpRequestHeaders {
            cookie: Some("uid=42".to_string()),
            ..Default::default()
        };
        let bytes = fetch_torrent_bytes(&client, &format!("http://{addr}/ok.torrent"), &ok_hdrs)
            .await
            .unwrap();
        assert_eq!(bytes, b"d4:infod4:name1:aee");

        // 无 Cookie 返回 HTML 登录页时应清晰报错而非静默损坏
        let err = fetch_torrent_bytes(
            &client,
            &format!("http://{addr}/html.torrent"),
            &HttpRequestHeaders::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("不是有效的 .torrent"));

        srv.abort();
    }

    #[tokio::test]
    async fn test_sourced_task_auto_refreshes_expired_link_and_resumes_intact() {
        use axum::body::Body;
        use axum::http::{HeaderMap, Response};
        use axum::{Router, routing::get};
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;

        let payload: Vec<u8> = (0..(1536 * 1024)).map(|i| ((i * 31) % 251) as u8).collect();
        let data_v1 = Arc::new(payload.clone());
        let data_v2 = Arc::new(payload.clone());
        let v1_hits = Arc::new(AtomicUsize::new(0));
        let v1_hits_srv = v1_hits.clone();

        let serve_range = |data: Arc<Vec<u8>>, hdrs: HeaderMap| {
            let total = data.len();
            if let Some(range) = hdrs.get("range").and_then(|v| v.to_str().ok())
                && let Some(spec) = range.strip_prefix("bytes=")
                && let Some((s, e)) = spec.split_once('-')
                && let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>())
            {
                let end = end.min(total - 1);
                let slice = data[start..=end].to_vec();
                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                    .header(CONTENT_LENGTH, slice.len())
                    .header(ACCEPT_RANGES, "bytes")
                    .body(Body::from(slice))
                    .unwrap();
            }
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_LENGTH, total)
                .header(ACCEPT_RANGES, "bytes")
                .body(Body::from((*data).clone()))
                .unwrap()
        };

        let app = Router::new()
            .route(
                "/expired",
                get({
                    let d = data_v1.clone();
                    let hits = v1_hits_srv.clone();
                    move |hdrs: HeaderMap| {
                        let d = d.clone();
                        let h = hits.fetch_add(1, Ordering::SeqCst);
                        async move {
                            // 仅首次探测放行，实际分片拉取返回 403 模拟 dlink 过期
                            if h == 0 {
                                serve_range(d, hdrs)
                            } else {
                                Response::builder()
                                    .status(StatusCode::FORBIDDEN)
                                    .body(Body::from("link expired"))
                                    .unwrap()
                            }
                        }
                    }
                }),
            )
            .route(
                "/fresh",
                get(move |hdrs: HeaderMap| {
                    let d = data_v2.clone();
                    async move { serve_range(d, hdrs) }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp_dir = std::env::temp_dir().join(format!(
            "rbit_sourced_refresh_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let client = Client::builder().no_proxy().build().unwrap();
        let mgr = HttpManager::load_or_new(client, tmp_dir.join("http_tasks.json"), 0);

        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let refresh_calls_cb = refresh_calls.clone();
        mgr.set_link_refresher(Arc::new(move |_src| {
            let n = refresh_calls_cb.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let path = if n == 0 { "/expired" } else { "/fresh" };
                Ok(RefreshedLink {
                    urls: vec![format!("http://{addr}{path}")],
                    headers: HttpRequestHeaders::default(),
                })
            })
        }));

        let id = mgr
            .add_deferred_sourced_task(
                "archive.bin",
                Some(payload.len() as u64),
                tmp_dir.clone(),
                2,
                HttpRequestHeaders::default(),
                HttpTaskSource::BaiduPan {
                    path: "/test/archive.bin".to_string(),
                    fs_id: 777,
                },
            )
            .unwrap();

        mgr.resume(id).await.unwrap();

        let mut completed = false;
        for _ in 0..80 {
            let (snaps, _) = mgr.snapshot();
            if let Some(s) = snaps.iter().find(|x| x.id == id)
                && s.status == HttpTaskStatus::Completed
            {
                completed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(completed, "403 链接过期后应自动续签并完成下载");
        assert!(refresh_calls.load(Ordering::SeqCst) >= 2);

        let written = std::fs::read(tmp_dir.join("archive.bin")).unwrap();
        assert_eq!(written.len(), payload.len());
        assert_eq!(written, payload);

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn test_baidu_pan_max_range_chunk_4mib_windowing() {
        use axum::body::Body;
        use axum::http::{HeaderMap, Method, Response};
        use axum::{Router, routing::get};
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;

        // 10 MiB 负载 + 2 线程 => 每段 5 MiB，必然大于 4 MiB 窗口上限，触发每段多次滑动窗口请求
        let payload_len = 10 * 1024 * 1024usize;
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..payload_len)
                .map(|i| ((i.wrapping_mul(131) ^ (i >> 7)) & 0xFF) as u8)
                .collect(),
        );
        let head_hits = Arc::new(AtomicUsize::new(0));
        let range_hits = Arc::new(AtomicUsize::new(0));
        let max_seen_span = Arc::new(AtomicUsize::new(0));

        let app = Router::new().route(
            "/pcs/file",
            get({
                let data = payload.clone();
                let head_hits = head_hits.clone();
                let range_hits = range_hits.clone();
                let max_seen_span = max_seen_span.clone();
                move |method: Method, hdrs: HeaderMap| {
                    let data = data.clone();
                    let head_hits = head_hits.clone();
                    let range_hits = range_hits.clone();
                    let max_seen_span = max_seen_span.clone();
                    async move {
                        if method == Method::HEAD {
                            head_hits.fetch_add(1, Ordering::SeqCst);
                            return Response::builder()
                                .status(StatusCode::FORBIDDEN)
                                .body(Body::from("head forbidden"))
                                .unwrap();
                        }
                        let Some(range_val) = hdrs.get("range").and_then(|v| v.to_str().ok())
                        else {
                            return Response::builder()
                                .status(StatusCode::FORBIDDEN)
                                .body(Body::from(
                                    r#"{"error_code":31326,"error_msg":"user is not authorized, hitcode:104"}"#,
                                ))
                                .unwrap();
                        };
                        let Some(spec) = range_val.strip_prefix("bytes=") else {
                            return Response::builder()
                                .status(StatusCode::BAD_REQUEST)
                                .body(Body::empty())
                                .unwrap();
                        };
                        let Some((s, e)) = spec.split_once('-') else {
                            return Response::builder()
                                .status(StatusCode::BAD_REQUEST)
                                .body(Body::empty())
                                .unwrap();
                        };
                        let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>()) else {
                            return Response::builder()
                                .status(StatusCode::FORBIDDEN)
                                .body(Body::from(
                                    r#"{"error_code":31326,"error_msg":"user is not authorized, hitcode:104"}"#,
                                ))
                                .unwrap();
                        };
                        let end = end.min(data.len() - 1);
                        let span = end.saturating_sub(start).saturating_add(1);
                        max_seen_span.fetch_max(span, Ordering::SeqCst);
                        if span as u64 > BAIDU_MAX_RANGE_CHUNK {
                            return Response::builder()
                                .status(StatusCode::FORBIDDEN)
                                .body(Body::from(
                                    r#"{"error_code":31326,"error_msg":"user is not authorized, hitcode:104"}"#,
                                ))
                                .unwrap();
                        }
                        range_hits.fetch_add(1, Ordering::SeqCst);
                        let slice = data[start..=end].to_vec();
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(CONTENT_RANGE, format!("bytes {start}-{end}/{}", data.len()))
                            .header(CONTENT_LENGTH, slice.len())
                            .header(ACCEPT_RANGES, "bytes")
                            .body(Body::from(slice))
                            .unwrap()
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp_dir = std::env::temp_dir().join(format!(
            "rbit_baidu_window_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let client = Client::builder().no_proxy().build().unwrap();
        let mgr = HttpManager::load_or_new(client, tmp_dir.join("http_tasks.json"), 0);
        mgr.set_link_refresher(Arc::new(move |_src| {
            Box::pin(async move {
                Ok(RefreshedLink {
                    urls: vec![format!("http://{addr}/pcs/file")],
                    headers: HttpRequestHeaders::default(),
                })
            })
        }));

        let id = mgr
            .add_deferred_sourced_task(
                "large_baidu.rar",
                Some(payload_len as u64),
                tmp_dir.clone(),
                2,
                HttpRequestHeaders::default(),
                HttpTaskSource::BaiduPan {
                    path: "/test/large_baidu.rar".to_string(),
                    fs_id: 9527,
                },
            )
            .unwrap();

        mgr.resume(id).await.unwrap();

        let mut completed = false;
        for _ in 0..120 {
            let (snaps, _) = mgr.snapshot();
            if let Some(s) = snaps.iter().find(|x| x.id == id) {
                assert_ne!(
                    s.status,
                    HttpTaskStatus::Error,
                    "百度网盘 4 MiB 窗口下载不应失败: {:?}",
                    s.error
                );
                if s.status == HttpTaskStatus::Completed {
                    completed = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(completed, "10 MiB 百度网盘任务应通过 4 MiB 窗口切分顺利完成");
        assert_eq!(
            head_hits.load(Ordering::SeqCst),
            0,
            "百度网盘任务探测应跳过 HEAD 直接使用 Range GET"
        );
        assert!(
            max_seen_span.load(Ordering::SeqCst) as u64 <= BAIDU_MAX_RANGE_CHUNK,
            "任意单次 Range 请求跨度不得超过 4 MiB"
        );
        assert!(
            range_hits.load(Ordering::SeqCst) >= 5,
            "1 次 bytes=0-0 探测 + 2 段×2 窗口应至少产生 5 次 Range 请求"
        );

        let written = std::fs::read(tmp_dir.join("large_baidu.rar")).unwrap();
        assert_eq!(written.len(), payload.len());
        assert_eq!(written, *payload);

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_legacy_http_tasks_json_without_source_loads_cleanly() {
        let legacy = r#"[{
            "id": 1,
            "url": "https://example.com/a.bin",
            "final_url": "https://example.com/a.bin",
            "filename": "a.bin",
            "output_folder": "/tmp",
            "part_path": "/tmp/a.bin.rbitpart",
            "final_path": "/tmp/a.bin",
            "total_bytes": 1024,
            "accept_ranges": true,
            "single_stream": false,
            "etag": null,
            "last_modified": null,
            "headers": {},
            "threads": 4,
            "segments": [{"index": 0, "start": 0, "end": 1023, "downloaded": 1024}],
            "status": "Completed",
            "error": null,
            "created_ts": 1
        }]"#;
        let recs: Vec<HttpTaskRecord> = serde_json::from_str(legacy).unwrap();
        assert_eq!(recs.len(), 1);
        assert!(recs[0].source.is_none());
    }
}
