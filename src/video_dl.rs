use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use url::Url;

use crate::config::AppConfig;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoTaskStatus {
    Preparing,
    Downloading,
    Merging,
    Paused,
    Completed,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoTaskRecord {
    pub id: u64,
    pub url: String,
    pub title: String,
    pub output_folder: PathBuf,
    pub final_path: Option<PathBuf>,
    pub quality: String,
    pub progress_bytes: u64,
    pub total_bytes: u64,
    pub status: VideoTaskStatus,
    pub error: Option<String>,
    pub created_ts: u64,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub cookies_browser: Option<String>,
}

#[derive(Debug, Clone)]
pub struct VideoTaskSnapshot {
    pub id: u64,
    pub url: String,
    pub title: String,
    pub output_folder: String,
    pub final_path: Option<String>,
    pub quality: String,
    pub status: VideoTaskStatus,
    pub error: Option<String>,
    pub progress_bytes: u64,
    pub total_bytes: u64,
    pub download_speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub recent_logs: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct VideoToolsStatus {
    pub yt_dlp_path: Option<PathBuf>,
    pub ffmpeg_path: Option<PathBuf>,
}

impl VideoToolsStatus {
    pub fn detect() -> Self {
        Self {
            yt_dlp_path: locate_binary("yt-dlp"),
            ffmpeg_path: locate_binary("ffmpeg"),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.yt_dlp_path.is_some()
    }
}

fn locate_binary(base_name: &str) -> Option<PathBuf> {
    let exe_name = if cfg!(target_os = "windows") {
        format!("{base_name}.exe")
    } else {
        base_name.to_string()
    };

    // 1. 优先程序同级 tools/ 目录
    let tools_candidate = AppConfig::tools_dir().join(&exe_name);
    if tools_candidate.is_file() {
        return Some(tools_candidate);
    }

    // 2. 其次程序同级目录或开发项目目录的 tools/
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(&exe_name);
        if sibling.is_file() {
            return Some(sibling);
        }
        if let Some(dev_root) = dir.parent().and_then(|p| p.parent()) {
            let dev_tool = dev_root.join("tools").join(&exe_name);
            if dev_tool.is_file() {
                return Some(dev_tool);
            }
        }
    }

    // 3. 系统 PATH
    if let Ok(path_var) = std::env::var("PATH") {
        for entry in std::env::split_paths(&path_var) {
            let cand = entry.join(&exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// 从抖音/小红书/B站 APP 分享口令中智能提取第一个 `http(s)://...` 链接
pub fn extract_url_from_share_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        // 去掉紧跟在 URL 后面的中文标点或空白
        let end = trimmed
            .find(|c: char| c.is_whitespace() || matches!(c, '，' | '。' | '！' | '；' | '"' | '\'' | '<' | '>'))
            .unwrap_or(trimmed.len());
        return trimmed[..end].to_string();
    }

    for scheme in ["https://", "http://"] {
        if let Some(pos) = trimmed.find(scheme) {
            let rest = &trimmed[pos..];
            let end = rest
                .find(|c: char| {
                    c.is_whitespace()
                        || !c.is_ascii()
                        || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '}')
                })
                .unwrap_or(rest.len());
            if end > scheme.len() {
                return rest[..end].to_string();
            }
        }
    }

    trimmed.to_string()
}

/// 判断链接是否属于主流视频平台或 HLS/DASH 流（自动路由至 yt-dlp 视频引擎）
pub fn is_probable_video_site_url(raw: &str) -> bool {
    let cleaned = extract_url_from_share_text(raw);
    let Ok(parsed) = Url::parse(&cleaned) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }

    let path_lower = parsed.path().to_ascii_lowercase();
    if path_lower.ends_with(".m3u8") || path_lower.ends_with(".mpd") {
        return true;
    }

    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };

    const VIDEO_DOMAINS: &[&str] = &[
        "youtube.com",
        "youtu.be",
        "bilibili.com",
        "b23.tv",
        "douyin.com",
        "iesdouyin.com",
        "tiktok.com",
        "xiaohongshu.com",
        "xhslink.com",
        "weibo.com",
        "weibo.cn",
        "kuaishou.com",
        "ixigua.com",
        "acfun.cn",
        "x.com",
        "twitter.com",
        "instagram.com",
        "twitch.tv",
        "vimeo.com",
        "dailymotion.com",
        "nicovideo.jp",
        "v.redd.it",
        "mp.weixin.qq.com",
    ];

    VIDEO_DOMAINS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

struct RunningVideo {
    cancel_tx: watch::Sender<bool>,
    speed_bps: Arc<AtomicU64>,
    eta_secs: Arc<AtomicU64>, // u64::MAX 表示未知
}

struct VideoManagerInner {
    next_id: u64,
    tasks: HashMap<u64, VideoTaskRecord>,
    running: HashMap<u64, RunningVideo>,
    logs: HashMap<u64, VecDeque<String>>,
    /// 运行期临时持有的浏览器 Netscape Cookie（仅内存，用完即删，不落盘持久化）
    ephemeral_cookies: HashMap<u64, String>,
    session_fetched_bytes: u64,
}

#[derive(Clone)]
pub struct VideoManager {
    inner: Arc<RwLock<VideoManagerInner>>,
    state_file: PathBuf,
    download_limit_kib: Arc<AtomicU64>,
}

impl VideoManager {
    pub fn load_or_new(state_file: PathBuf, download_limit_kib: u32) -> Self {
        let mut tasks = HashMap::new();
        let mut next_id = 1u64;

        if let Ok(raw) = std::fs::read_to_string(&state_file)
            && let Ok(list) = serde_json::from_str::<Vec<VideoTaskRecord>>(&raw)
        {
            for mut rec in list {
                if matches!(
                    rec.status,
                    VideoTaskStatus::Preparing | VideoTaskStatus::Downloading | VideoTaskStatus::Merging
                ) {
                    rec.status = VideoTaskStatus::Paused;
                }
                next_id = next_id.max(rec.id + 1);
                tasks.insert(rec.id, rec);
            }
        }

        Self {
            inner: Arc::new(RwLock::new(VideoManagerInner {
                next_id,
                tasks,
                running: HashMap::new(),
                logs: HashMap::new(),
                ephemeral_cookies: HashMap::new(),
                session_fetched_bytes: 0,
            })),
            state_file,
            download_limit_kib: Arc::new(AtomicU64::new(u64::from(download_limit_kib))),
        }
    }

    pub fn set_download_limit_kib(&self, kib: u32) {
        self.download_limit_kib
            .store(u64::from(kib), Ordering::Relaxed);
    }

    pub fn session_fetched_bytes(&self) -> u64 {
        self.inner
            .read()
            .map(|g| g.session_fetched_bytes)
            .unwrap_or(0)
    }

    pub fn save_state(&self) {
        let records: Vec<VideoTaskRecord> = {
            let Ok(g) = self.inner.read() else {
                return;
            };
            let mut list: Vec<VideoTaskRecord> = g.tasks.values().cloned().collect();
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

    pub fn snapshot(&self) -> (Vec<VideoTaskSnapshot>, u64) {
        let Ok(g) = self.inner.read() else {
            return (Vec::new(), 0);
        };
        let mut ids: Vec<u64> = g.tasks.keys().copied().collect();
        ids.sort_unstable();

        let mut total_bps = 0u64;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(rec) = g.tasks.get(&id) else {
                continue;
            };
            let (dl_bps, eta_secs) = if let Some(run) = g.running.get(&id) {
                let spd = run.speed_bps.load(Ordering::Relaxed);
                let eta_raw = run.eta_secs.load(Ordering::Relaxed);
                let eta = if eta_raw == u64::MAX {
                    None
                } else {
                    Some(eta_raw)
                };
                (spd, eta)
            } else {
                (
                    0,
                    if rec.status == VideoTaskStatus::Completed {
                        Some(0)
                    } else {
                        None
                    },
                )
            };
            total_bps = total_bps.saturating_add(dl_bps);

            let recent_logs = g
                .logs
                .get(&id)
                .map(|dq| dq.iter().cloned().collect())
                .unwrap_or_default();

            out.push(VideoTaskSnapshot {
                id: rec.id,
                url: rec.url.clone(),
                title: rec.title.clone(),
                output_folder: rec.output_folder.to_string_lossy().into_owned(),
                final_path: rec
                    .final_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                quality: rec.quality.clone(),
                status: rec.status,
                error: rec.error.clone(),
                progress_bytes: rec.progress_bytes,
                total_bytes: rec.total_bytes,
                download_speed_bps: dl_bps,
                eta_secs,
                recent_logs,
            });
        }
        (out, total_bps)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn add_task(
        &self,
        raw_input: String,
        output_folder: PathBuf,
        quality: String,
        paused: bool,
        referer: Option<String>,
        cookies_txt: Option<String>,
        cookies_browser: Option<String>,
        title_hint: Option<String>,
    ) -> anyhow::Result<(u64, String)> {
        let url = extract_url_from_share_text(&raw_input);
        let parsed = Url::parse(&url).context("无法从输入内容中识别有效的视频页面链接")?;
        if !matches!(parsed.scheme(), "http" | "https") {
            bail!("视频下载仅支持 http:// 或 https:// 链接");
        }
        std::fs::create_dir_all(&output_folder)
            .with_context(|| format!("创建下载目录失败: {}", output_folder.display()))?;

        let tools = VideoToolsStatus::detect();
        if !tools.is_ready() {
            bail!(
                "未找到 yt-dlp.exe，请先在「设置」中点击「一键下载/更新视频引擎」，或将 yt-dlp.exe 放到 tools 目录"
            );
        }

        let initial_title = title_hint
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| format!("解析中: {}", url));

        let id = {
            let mut g = self.inner.write().unwrap();
            let id = g.next_id;
            g.next_id += 1;
            let rec = VideoTaskRecord {
                id,
                url,
                title: initial_title.clone(),
                output_folder,
                final_path: None,
                quality,
                progress_bytes: 0,
                total_bytes: 0,
                status: if paused {
                    VideoTaskStatus::Paused
                } else {
                    VideoTaskStatus::Preparing
                },
                error: None,
                created_ts: now_unix_secs(),
                referer,
                cookies_browser: cookies_browser.filter(|b| b != "none" && !b.is_empty()),
            };
            g.tasks.insert(id, rec);
            if let Some(ck) = cookies_txt.filter(|s| !s.trim().is_empty()) {
                g.ephemeral_cookies.insert(id, ck);
            }
            id
        };
        self.save_state();

        if !paused {
            self.start_worker(id)?;
        }

        Ok((id, initial_title))
    }

    pub fn resume(&self, id: u64) -> anyhow::Result<()> {
        {
            let mut g = self.inner.write().unwrap();
            if g.running.contains_key(&id) {
                return Ok(());
            }
            let Some(rec) = g.tasks.get_mut(&id) else {
                bail!("视频任务 {id} 不存在");
            };
            if rec.status == VideoTaskStatus::Completed {
                return Ok(());
            }
            rec.status = VideoTaskStatus::Preparing;
            rec.error = None;
        }
        self.save_state();
        self.start_worker(id)
    }

    pub fn pause(&self, id: u64) {
        {
            let mut g = self.inner.write().unwrap();
            if let Some(run) = g.running.remove(&id) {
                let _ = run.cancel_tx.send(true);
            }
            if let Some(rec) = g.tasks.get_mut(&id)
                && matches!(
                    rec.status,
                    VideoTaskStatus::Preparing
                        | VideoTaskStatus::Downloading
                        | VideoTaskStatus::Merging
                )
            {
                rec.status = VideoTaskStatus::Paused;
            }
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

    pub fn resume_all(&self) {
        let ids: Vec<u64> = self
            .inner
            .read()
            .map(|g| {
                g.tasks
                    .values()
                    .filter(|r| matches!(r.status, VideoTaskStatus::Paused | VideoTaskStatus::Error))
                    .map(|r| r.id)
                    .collect()
            })
            .unwrap_or_default();
        for id in ids {
            let _ = self.resume(id);
        }
    }

    pub fn delete(&self, id: u64, delete_files: bool) {
        self.pause(id);
        let removed = {
            let mut g = self.inner.write().unwrap();
            g.logs.remove(&id);
            g.ephemeral_cookies.remove(&id);
            g.tasks.remove(&id)
        };
        if delete_files
            && let Some(rec) = removed
            && let Some(fp) = rec.final_path
        {
            let _ = std::fs::remove_file(fp);
        }
        self.save_state();
    }

    pub fn shutdown(&self) {
        self.pause_all();
        self.save_state();
    }

    fn append_log(&self, id: u64, line: String) {
        if let Ok(mut g) = self.inner.write() {
            let dq = g.logs.entry(id).or_default();
            dq.push_back(line);
            while dq.len() > 40 {
                dq.pop_front();
            }
        }
    }

    fn start_worker(&self, id: u64) -> anyhow::Result<()> {
        let tools = VideoToolsStatus::detect();
        let yt_dlp = tools
            .yt_dlp_path
            .context("未找到 yt-dlp.exe，请先下载/安装视频引擎")?;
        let ffmpeg_dir = tools
            .ffmpeg_path
            .as_ref()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()));

        let (rec, cookies_txt) = {
            let g = self.inner.read().unwrap();
            let rec = g.tasks.get(&id).cloned().context("视频任务不存在")?;
            let ck = g.ephemeral_cookies.get(&id).cloned();
            (rec, ck)
        };

        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let speed_bps = Arc::new(AtomicU64::new(0));
        let eta_secs = Arc::new(AtomicU64::new(u64::MAX));

        {
            let mut g = self.inner.write().unwrap();
            g.running.insert(
                id,
                RunningVideo {
                    cancel_tx,
                    speed_bps: speed_bps.clone(),
                    eta_secs: eta_secs.clone(),
                },
            );
        }

        let mgr = self.clone();
        let limit_kib = self.download_limit_kib.load(Ordering::Relaxed);

        tokio::spawn(async move {
            let _ = std::fs::create_dir_all(&rec.output_folder);

            // 若浏览器扩展传来了 Netscape Cookie，落成临时文件供 yt-dlp 读取，任务结束后立刻删除
            let tmp_cookie_file = if let Some(ck_content) = cookies_txt {
                let p = AppConfig::data_dir().join(format!("tmp_cookies_{id}.txt"));
                let _ = std::fs::create_dir_all(AppConfig::data_dir());
                if std::fs::write(&p, ck_content).is_ok() {
                    Some(p)
                } else {
                    None
                }
            } else {
                None
            };

            let mut cmd = Command::new(&yt_dlp);
            #[cfg(target_os = "windows")]
            cmd.creation_flags(CREATE_NO_WINDOW);

            cmd.env("PYTHONUTF8", "1")
                .env("PYTHONIOENCODING", "utf-8")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            cmd.arg("--newline")
                .arg("--continue")
                .arg("--no-playlist")
                .arg("--windows-filenames")
                .arg("--encoding")
                .arg("utf-8")
                .arg("--concurrent-fragments")
                .arg("4")
                .arg("--no-colors")
                .arg("--print")
                .arg("before_dl:RBIT_TITLE:%(title)s")
                .arg("--print")
                .arg("after_move:RBIT_FINAL:%(filepath)s")
                .arg("--progress-template")
                .arg("download:RBIT_PROG|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s")
                .arg("-P")
                .arg(&rec.output_folder)
                .arg("-o")
                .arg("%(title).120s [%(id)s].%(ext)s");

            if let Some(ff_dir) = &ffmpeg_dir {
                cmd.arg("--ffmpeg-location").arg(ff_dir);
            }

            if limit_kib > 0 {
                cmd.arg("--limit-rate").arg(format!("{limit_kib}K"));
            }

            if let Some(ref rf) = rec.referer
                && !rf.trim().is_empty()
            {
                cmd.arg("--referer").arg(rf.trim());
            }

            if let Some(ref ck_path) = tmp_cookie_file {
                cmd.arg("--cookies").arg(ck_path);
            } else if let Some(ref browser) = rec.cookies_browser {
                cmd.arg("--cookies-from-browser").arg(browser);
            }

            // 画质预设
            match rec.quality.as_str() {
                "1080p" => {
                    cmd.arg("-f")
                        .arg("bv*[height<=1080][ext=mp4]+ba[ext=m4a]/bv*[height<=1080]+ba/b[height<=1080]/b")
                        .arg("--merge-output-format")
                        .arg("mp4");
                }
                "720p" => {
                    cmd.arg("-f")
                        .arg("bv*[height<=720][ext=mp4]+ba[ext=m4a]/bv*[height<=720]+ba/b[height<=720]/b")
                        .arg("--merge-output-format")
                        .arg("mp4");
                }
                "audio_mp3" => {
                    cmd.arg("-x")
                        .arg("--audio-format")
                        .arg("mp3")
                        .arg("--audio-quality")
                        .arg("0");
                }
                _ => {
                    cmd.arg("-f")
                        .arg("bv*[ext=mp4]+ba[ext=m4a]/b[ext=mp4]/bv*+ba/b")
                        .arg("--merge-output-format")
                        .arg("mp4");
                }
            }

            cmd.arg(&rec.url);

            mgr.append_log(id, format!("启动 yt-dlp 解析并下载: {}", rec.url));

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    if let Some(p) = tmp_cookie_file {
                        let _ = std::fs::remove_file(p);
                    }
                    let mut g = mgr.inner.write().unwrap();
                    g.running.remove(&id);
                    if let Some(t) = g.tasks.get_mut(&id) {
                        t.status = VideoTaskStatus::Error;
                        t.error = Some(format!("启动 yt-dlp 失败: {e}"));
                    }
                    mgr.save_state();
                    return;
                }
            };

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            let last_stderr = Arc::new(RwLock::new(String::new()));

            let stderr_task = stderr.map(|se| {
                let mgr_e = mgr.clone();
                let last_e = last_stderr.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(se).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let trimmed = line.trim().to_string();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if trimmed.contains("ERROR:")
                            && let Ok(mut le) = last_e.write()
                        {
                            *le = trimmed.clone();
                        }
                        mgr_e.append_log(id, trimmed);
                    }
                })
            });

            let stdout_task = stdout.map(|so| {
                let mgr_o = mgr.clone();
                let spd_ref = speed_bps.clone();
                let eta_ref = eta_secs.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(so).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }

                        if let Some(title) = trimmed.strip_prefix("RBIT_TITLE:") {
                            let clean_title = title.trim();
                            if !clean_title.is_empty()
                                && let Ok(mut g) = mgr_o.inner.write()
                                && let Some(t) = g.tasks.get_mut(&id)
                            {
                                t.title = clean_title.to_string();
                                t.status = VideoTaskStatus::Downloading;
                            }
                            continue;
                        }

                        if let Some(final_path) = trimmed.strip_prefix("RBIT_FINAL:") {
                            let fp = final_path.trim();
                            if !fp.is_empty()
                                && let Ok(mut g) = mgr_o.inner.write()
                                && let Some(t) = g.tasks.get_mut(&id)
                            {
                                t.final_path = Some(PathBuf::from(fp));
                            }
                            continue;
                        }

                        if let Some(rest) = trimmed.strip_prefix("RBIT_PROG|") {
                            let parts: Vec<&str> = rest.split('|').collect();
                            if parts.len() >= 5 {
                                let dl = parse_opt_u64(parts[0]).unwrap_or(0);
                                let total = parse_opt_u64(parts[1])
                                    .or_else(|| parse_opt_u64(parts[2]))
                                    .unwrap_or(0);
                                let spd = parse_opt_u64(parts[3]).unwrap_or(0);
                                let eta = parse_opt_u64(parts[4]).unwrap_or(u64::MAX);

                                spd_ref.store(spd, Ordering::Relaxed);
                                eta_ref.store(eta, Ordering::Relaxed);

                                if let Ok(mut g) = mgr_o.inner.write() {
                                    let mut delta = 0u64;
                                    if let Some(t) = g.tasks.get_mut(&id) {
                                        if dl > t.progress_bytes {
                                            delta = dl - t.progress_bytes;
                                        }
                                        t.progress_bytes = dl;
                                        if total > 0 {
                                            t.total_bytes = total;
                                        }
                                        t.status = VideoTaskStatus::Downloading;
                                    }
                                    if delta > 0 {
                                        g.session_fetched_bytes =
                                            g.session_fetched_bytes.saturating_add(delta);
                                    }
                                }
                            }
                            continue;
                        }

                        if trimmed.contains("[Merger]")
                            || trimmed.contains("Merging formats")
                            || trimmed.contains("[ExtractAudio]")
                        {
                            spd_ref.store(0, Ordering::Relaxed);
                            if let Ok(mut g) = mgr_o.inner.write()
                                && let Some(t) = g.tasks.get_mut(&id)
                            {
                                t.status = VideoTaskStatus::Merging;
                            }
                        }
                        mgr_o.append_log(id, trimmed.to_string());
                    }
                })
            });

            let exit_status = tokio::select! {
                res = child.wait() => Some(res),
                _ = cancel_rx.changed() => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    None
                }
            };

            if let Some(t) = stdout_task {
                let _ = t.await;
            }
            if let Some(t) = stderr_task {
                let _ = t.await;
            }
            if let Some(p) = tmp_cookie_file {
                let _ = std::fs::remove_file(p);
            }

            if *cancel_rx.borrow() {
                mgr.save_state();
                return;
            }

            {
                let mut g = mgr.inner.write().unwrap();
                g.running.remove(&id);
                if let Some(t) = g.tasks.get_mut(&id) {
                    match exit_status {
                        Some(Ok(st)) if st.success() => {
                            if let Some(ref fp) = t.final_path
                                && let Ok(meta) = std::fs::metadata(fp)
                            {
                                t.total_bytes = meta.len();
                                t.progress_bytes = meta.len();
                            } else if t.total_bytes > 0 {
                                t.progress_bytes = t.total_bytes;
                            }
                            t.status = VideoTaskStatus::Completed;
                            t.error = None;
                        }
                        Some(Ok(st)) => {
                            let err_detail = last_stderr
                                .read()
                                .ok()
                                .filter(|s| !s.is_empty())
                                .map(|s| s.clone())
                                .unwrap_or_else(|| format!("yt-dlp 退出码: {st}"));
                            t.status = VideoTaskStatus::Error;
                            t.error = Some(err_detail);
                        }
                        Some(Err(e)) => {
                            t.status = VideoTaskStatus::Error;
                            t.error = Some(format!("等待 yt-dlp 进程失败: {e}"));
                        }
                        None => {
                            t.status = VideoTaskStatus::Paused;
                        }
                    }
                }
            }
            mgr.save_state();
        });

        Ok(())
    }
}

/// 从 GitHub 官方发布源下载最新版 yt-dlp.exe 到 `tools\yt-dlp.exe`
pub async fn download_or_update_yt_dlp(client: &reqwest::Client) -> anyhow::Result<PathBuf> {
    let tools_dir = AppConfig::tools_dir();
    std::fs::create_dir_all(&tools_dir)
        .with_context(|| format!("创建 tools 目录失败: {}", tools_dir.display()))?;

    let target = tools_dir.join(if cfg!(target_os = "windows") {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    });
    let tmp = tools_dir.join("yt-dlp.downloading");

    let urls = [
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
        "https://gh-proxy.com/https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
    ];

    let mut last_err = String::new();
    for url in urls {
        match client
            .get(url)
            .timeout(std::time::Duration::from_secs(120))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let bytes = resp.bytes().await.context("读取 yt-dlp 响应数据失败")?;
                if bytes.len() > 2 * 1024 * 1024 {
                    std::fs::write(&tmp, &bytes).context("写入临时 yt-dlp 文件失败")?;
                    std::fs::rename(&tmp, &target).context("替换 yt-dlp.exe 失败")?;
                    return Ok(target);
                }
                last_err = format!("{url}: 下载文件异常偏小 ({} bytes)", bytes.len());
            }
            Ok(resp) => {
                last_err = format!("{url}: HTTP {}", resp.status());
            }
            Err(e) => {
                last_err = format!("{url}: {e}");
            }
        }
    }

    bail!("下载 yt-dlp 失败（可检查网络或手动放入 tools\\yt-dlp.exe）: {last_err}")
}

fn parse_opt_u64(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("na") || trimmed.eq_ignore_ascii_case("none")
    {
        return None;
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v as u64)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_url_from_douyin_share_text() {
        let share = "6.12 复制打开抖音，看看【某某的作品】 https://v.douyin.com/iRNBho6u/ 复制此链接，打开Dou音搜索";
        assert_eq!(
            extract_url_from_share_text(share),
            "https://v.douyin.com/iRNBho6u/"
        );
    }

    #[test]
    fn test_is_probable_video_site_url() {
        assert!(is_probable_video_site_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(is_probable_video_site_url("https://www.bilibili.com/video/BV1xx411c7mD"));
        assert!(is_probable_video_site_url("https://v.douyin.com/iRNBho6u/"));
        assert!(is_probable_video_site_url("https://cdn.example.com/live/stream.m3u8?token=1"));
        assert!(!is_probable_video_site_url("https://releases.ubuntu.com/24.04/ubuntu.iso"));
    }
}
