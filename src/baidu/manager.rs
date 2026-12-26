//! 百度网盘后台协调器：登录态、目录浏览、分享转存、并发排队调度与 HTTP 直链续签

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use eframe::egui;

use super::api::BaiduClient;
use super::model::{
    AccountInfo, QuotaInfo, RemoteEntry, SortField, normalize_remote_path, sort_entries,
};
use super::qr::{QrPoll, exchange_for_session, fetch_qr_code, poll_qr};
use super::share::{ShareSession, parse_share_text};
use super::session::{BaiduSession, SessionSource};
use crate::config::AppConfig;
use crate::http_dl::{
    HttpManager, HttpTaskSource, HttpTaskStatus, LinkRefresher, RefreshedLink, sanitize_filename,
};

#[derive(Debug, Clone, Default)]
pub struct ShareModalState {
    pub open: bool,
    pub request_seq: u64,
    pub link_input: String,
    pub pwd_input: String,
    pub loading: bool,
    pub transferring: bool,
    pub error: Option<String>,
    pub session: Option<ShareSession>,
    pub current_dir: Option<String>,
    pub dir_stack: Vec<String>,
    pub entries: Vec<RemoteEntry>,
}

#[derive(Debug, Clone)]
pub struct BaiduViewState {
    pub account: Option<AccountInfo>,
    pub quota: QuotaInfo,
    pub session_source: Option<SessionSource>,
    pub logging_in: bool,
    pub auth_error: Option<String>,
    pub extension_synced: bool,

    pub qr_loading: bool,
    pub qr_image_bytes: Option<Vec<u8>>,
    pub qr_image_seq: u64,
    pub qr_status: String,
    pub qr_expired: bool,

    pub current_dir: String,
    pub entries: Vec<RemoteEntry>,
    pub loading_dir: bool,
    pub is_search_view: bool,
    pub search_keyword: String,
    pub dir_error: Option<String>,
    pub sort_field: SortField,
    pub sort_desc: bool,

    pub share: ShareModalState,
}

impl Default for BaiduViewState {
    fn default() -> Self {
        Self {
            account: None,
            quota: QuotaInfo::default(),
            session_source: None,
            logging_in: false,
            auth_error: None,
            extension_synced: false,
            qr_loading: false,
            qr_image_bytes: None,
            qr_image_seq: 0,
            qr_status: String::new(),
            qr_expired: false,
            current_dir: "/".to_string(),
            entries: Vec::new(),
            loading_dir: false,
            is_search_view: false,
            search_keyword: String::new(),
            dir_error: None,
            sort_field: SortField::Name,
            sort_desc: false,
            share: ShareModalState::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum BaiduCommand {
    SyncSessionFromExtension {
        cookie_header: String,
    },
    LoginManual {
        cookie_text: String,
    },
    StartQrLogin,
    CancelQrLogin,
    Logout,
    RefreshAccount,
    ListDir {
        dir: String,
        sort: SortField,
        desc: bool,
    },
    Search {
        keyword: String,
        dir: String,
    },
    Download {
        entries: Vec<RemoteEntry>,
        local_dir: Option<PathBuf>,
    },
    ShareOpen {
        text: String,
        pwd: Option<String>,
        bdclnd: Option<String>,
        activate_window: bool,
    },
    ShareListDir {
        dir: Option<String>,
    },
    ShareTransfer {
        fs_ids: Vec<u64>,
        selected_entries: Vec<RemoteEntry>,
        dest_dir: String,
        then_download: bool,
        local_dir: Option<PathBuf>,
    },
    ShareClose,
}

#[derive(Clone)]
struct BaiduSettings {
    download_dir: PathBuf,
    threads: usize,
    max_active: usize,
    download_ua: String,
    sync_from_extension: bool,
}

impl BaiduSettings {
    fn from_config(cfg: &AppConfig) -> Self {
        Self {
            download_dir: cfg.download_dir.clone(),
            threads: cfg.baidu_threads.clamp(1, 16),
            max_active: cfg.baidu_max_active.clamp(1, 8),
            download_ua: cfg.baidu_download_ua.clone(),
            sync_from_extension: cfg.baidu_sync_from_extension,
        }
    }
}

pub type ToastFn = Arc<dyn Fn(bool, String) + Send + Sync>;

#[derive(Clone)]
pub struct BaiduManager {
    client: BaiduClient,
    http_mgr: HttpManager,
    state: Arc<RwLock<BaiduViewState>>,
    settings: Arc<RwLock<BaiduSettings>>,
    session_file: PathBuf,
    current_session: Arc<Mutex<Option<BaiduSession>>>,
    qr_stop: Arc<Mutex<Arc<AtomicBool>>>,
    download_queue: Arc<Mutex<VecDeque<u64>>>,
    repaint_ctx: Arc<RwLock<Option<egui::Context>>>,
    window_activator: Arc<RwLock<Option<Arc<dyn Fn() + Send + Sync>>>>,
    toast: ToastFn,
}

impl BaiduManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: &AppConfig,
        http_mgr: HttpManager,
        state: Arc<RwLock<BaiduViewState>>,
        repaint_ctx: Arc<RwLock<Option<egui::Context>>>,
        window_activator: Arc<RwLock<Option<Arc<dyn Fn() + Send + Sync>>>>,
        toast: ToastFn,
    ) -> Self {
        let client = BaiduClient::new();
        let settings = Arc::new(RwLock::new(BaiduSettings::from_config(config)));
        let session_file = AppConfig::baidu_session_file();

        let mgr = Self {
            client,
            http_mgr,
            state,
            settings,
            session_file,
            current_session: Arc::new(Mutex::new(None)),
            qr_stop: Arc::new(Mutex::new(Arc::new(AtomicBool::new(false)))),
            download_queue: Arc::new(Mutex::new(VecDeque::new())),
            repaint_ctx,
            window_activator,
            toast,
        };

        // 注册 HTTP 临时链接刷新器（网盘 dlink 过期或重启续传时自动解析新直链）
        mgr.http_mgr.set_link_refresher(mgr.build_link_refresher());

        // 若本地已有加密保存的会话，启动时自动静默校验登录
        if let Some(saved) = BaiduSession::load_encrypted(&mgr.session_file)
            && saved.is_plausible()
        {
            let mgr_clone = mgr.clone();
            tokio::spawn(async move {
                mgr_clone.apply_session_and_verify(saved, true).await;
            });
        }

        mgr
    }

    pub fn update_config(&self, cfg: &AppConfig) {
        if let Ok(mut g) = self.settings.write() {
            *g = BaiduSettings::from_config(cfg);
        }
    }

    pub fn is_logged_in(&self) -> bool {
        self.state.read().is_ok_and(|g| g.account.is_some())
    }

    /// 把暂停中的网盘任务重新放回并发排队队列（供「全部继续」使用，避免一次性并发拉满触发限流）
    pub fn requeue_paused_tasks(&self) {
        let states = self.http_mgr.sourced_task_states();
        if let Ok(mut q) = self.download_queue.lock() {
            for (id, st) in states {
                if matches!(st, HttpTaskStatus::Paused | HttpTaskStatus::Error)
                    && !q.contains(&id)
                {
                    q.push_back(id);
                }
            }
        }
        self.pump_queue();
    }

    /// 推动网盘并发队列：按 `baidu_max_active` 限制启动排队的网盘 HTTP 任务
    pub fn pump_queue(&self) {
        let max_active = self.settings.read().map(|g| g.max_active).unwrap_or(2);
        let states = self.http_mgr.sourced_task_states();
        let active = states
            .iter()
            .filter(|(_, st)| matches!(st, HttpTaskStatus::Downloading | HttpTaskStatus::Probing))
            .count();
        if active >= max_active {
            return;
        }
        let slots = max_active - active;
        let state_map: std::collections::HashMap<u64, HttpTaskStatus> =
            states.into_iter().collect();

        let mut to_start = Vec::new();
        if let Ok(mut q) = self.download_queue.lock() {
            while to_start.len() < slots {
                let Some(id) = q.pop_front() else {
                    break;
                };
                if state_map.get(&id) == Some(&HttpTaskStatus::Paused) {
                    to_start.push(id);
                }
            }
        }

        for id in to_start {
            let hmgr = self.http_mgr.clone();
            let toast = self.toast.clone();
            let rctx = self.repaint_ctx.clone();
            tokio::spawn(async move {
                if let Err(e) = hmgr.resume(id).await {
                    (toast)(true, format!("网盘任务启动失败：{e:#}"));
                }
                repaint(&rctx);
            });
        }
    }

    pub fn shutdown(&self) {
        self.stop_qr();
    }

    fn build_link_refresher(&self) -> LinkRefresher {
        let client = self.client.clone();
        let settings = self.settings.clone();
        Arc::new(move |source: HttpTaskSource| {
            let client = client.clone();
            let settings = settings.clone();
            Box::pin(async move {
                let HttpTaskSource::BaiduPan { path, fs_id } = source;
                if !client.has_cookie() {
                    anyhow::bail!("尚未登录百度网盘，无法刷新下载链接");
                }
                let ua = settings
                    .read()
                    .map(|g| g.download_ua.clone())
                    .unwrap_or_else(|_| crate::config::DEFAULT_BAIDU_DOWNLOAD_UA.to_string());
                let urls = client.resolve_download_urls(&path, fs_id, &ua).await?;
                let headers = client.download_headers(&ua);
                Ok(RefreshedLink { urls, headers })
            })
        })
    }

    pub fn handle_command(&self, cmd: BaiduCommand) {
        let mgr = self.clone();
        match cmd {
            BaiduCommand::SyncSessionFromExtension { cookie_header } => {
                if !self
                    .settings
                    .read()
                    .map(|g| g.sync_from_extension)
                    .unwrap_or(true)
                {
                    return;
                }
                let parsed = match BaiduSession::from_cookie_text(
                    &cookie_header,
                    SessionSource::Extension,
                ) {
                    Ok(s) if s.is_plausible() => s,
                    _ => return,
                };
                if let Ok(mut g) = self.state.write() {
                    g.extension_synced = true;
                }
                // 去重：凭证未变且已登录时不重复打接口
                let same_as_current = self
                    .current_session
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .is_some_and(|cur| cur.bduss == parsed.bduss && cur.stoken == parsed.stoken);
                if same_as_current && self.is_logged_in() {
                    self.request_repaint();
                    return;
                }
                tokio::spawn(async move {
                    mgr.apply_session_and_verify(parsed, false).await;
                });
            }
            BaiduCommand::LoginManual { cookie_text } => {
                match BaiduSession::from_cookie_text(&cookie_text, SessionSource::Manual) {
                    Ok(session) if session.is_plausible() => {
                        tokio::spawn(async move {
                            mgr.apply_session_and_verify(session, false).await;
                        });
                    }
                    Ok(_) => {
                        self.set_auth_error("BDUSS 长度异常，请复制完整的 Cookie");
                    }
                    Err(msg) => {
                        self.set_auth_error(msg);
                    }
                }
            }
            BaiduCommand::StartQrLogin => {
                self.start_qr_login();
            }
            BaiduCommand::CancelQrLogin => {
                self.stop_qr();
                if let Ok(mut g) = self.state.write() {
                    g.qr_loading = false;
                }
                self.request_repaint();
            }
            BaiduCommand::Logout => {
                self.stop_qr();
                self.client.clear();
                if let Ok(mut g) = self.current_session.lock() {
                    *g = None;
                }
                BaiduSession::delete_file(&self.session_file);
                if let Ok(mut g) = self.state.write() {
                    g.account = None;
                    g.quota = QuotaInfo::default();
                    g.session_source = None;
                    g.entries.clear();
                    g.current_dir = "/".to_string();
                    g.is_search_view = false;
                    g.dir_error = None;
                    g.auth_error = None;
                    g.qr_image_bytes = None;
                    g.qr_expired = false;
                }
                (self.toast)(false, "已退出百度网盘账号并清除本地加密会话".to_string());
                self.request_repaint();
            }
            BaiduCommand::RefreshAccount => {
                tokio::spawn(async move {
                    if let Ok((acc, quota)) = mgr.client.verify_and_init().await {
                        if let Ok(mut g) = mgr.state.write() {
                            g.account = Some(acc);
                            g.quota = quota;
                        }
                        mgr.request_repaint();
                    }
                });
            }
            BaiduCommand::ListDir { dir, sort, desc } => {
                tokio::spawn(async move {
                    mgr.do_list_dir(&dir, sort, desc).await;
                });
            }
            BaiduCommand::Search { keyword, dir } => {
                tokio::spawn(async move {
                    mgr.do_search(&keyword, &dir).await;
                });
            }
            BaiduCommand::Download { entries, local_dir } => {
                tokio::spawn(async move {
                    mgr.do_download(entries, local_dir).await;
                });
            }
            BaiduCommand::ShareOpen {
                text,
                pwd,
                bdclnd,
                activate_window,
            } => {
                if activate_window {
                    self.activate_window();
                }
                tokio::spawn(async move {
                    mgr.do_share_open(text, pwd, bdclnd).await;
                });
            }
            BaiduCommand::ShareListDir { dir } => {
                tokio::spawn(async move {
                    mgr.do_share_list_dir(dir).await;
                });
            }
            BaiduCommand::ShareTransfer {
                fs_ids,
                selected_entries,
                dest_dir,
                then_download,
                local_dir,
            } => {
                tokio::spawn(async move {
                    mgr.do_share_transfer(
                        fs_ids,
                        selected_entries,
                        dest_dir,
                        then_download,
                        local_dir,
                    )
                    .await;
                });
            }
            BaiduCommand::ShareClose => {
                if let Ok(mut g) = self.state.write() {
                    g.share.open = false;
                }
                self.request_repaint();
            }
        }
    }

    async fn apply_session_and_verify(&self, session: BaiduSession, silent: bool) {
        self.stop_qr();
        if let Ok(mut g) = self.state.write() {
            g.logging_in = true;
            g.auth_error = None;
        }
        self.request_repaint();

        self.client.set_cookie(session.cookie_header());
        match self.client.verify_and_init().await {
            Ok((acc, quota)) => {
                let source = session.source;
                if let Err(e) = session.save_encrypted(&self.session_file) {
                    tracing::warn!("保存百度网盘加密会话失败: {e:#}");
                }
                if let Ok(mut g) = self.current_session.lock() {
                    *g = Some(session);
                }
                let need_initial_list = {
                    let mut g = self.state.write().unwrap();
                    g.logging_in = false;
                    g.auth_error = None;
                    g.account = Some(acc.clone());
                    g.quota = quota;
                    g.session_source = Some(source);
                    g.qr_image_bytes = None;
                    g.qr_loading = false;
                    g.entries.is_empty()
                };
                if !silent {
                    (self.toast)(
                        false,
                        format!(
                            "百度网盘已登录：{}（{} · {}）",
                            acc.username,
                            acc.vip_label(),
                            source.label()
                        ),
                    );
                }
                self.request_repaint();
                if need_initial_list {
                    let (dir, sort, desc) = self
                        .state
                        .read()
                        .map(|g| (g.current_dir.clone(), g.sort_field, g.sort_desc))
                        .unwrap_or_else(|_| ("/".to_string(), SortField::Name, false));
                    self.do_list_dir(&dir, sort, desc).await;
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if let Ok(mut g) = self.state.write() {
                    g.logging_in = false;
                    g.account = None;
                    g.auth_error = Some(msg.clone());
                }
                if !silent {
                    (self.toast)(true, format!("百度网盘登录失败：{msg}"));
                }
                self.request_repaint();
            }
        }
    }

    fn stop_qr(&self) {
        if let Ok(mut g) = self.qr_stop.lock() {
            g.store(true, Ordering::Relaxed);
            *g = Arc::new(AtomicBool::new(false));
        }
    }

    fn start_qr_login(&self) {
        self.stop_qr();
        let stop = self
            .qr_stop
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| Arc::new(AtomicBool::new(false)));

        if let Ok(mut g) = self.state.write() {
            g.qr_loading = true;
            g.qr_image_bytes = None;
            g.qr_expired = false;
            g.qr_status = "正在获取百度登录二维码...".to_string();
            g.auth_error = None;
        }
        self.request_repaint();

        let mgr = self.clone();
        tokio::spawn(async move {
            match fetch_qr_code().await {
                Ok(qr) => {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    if let Ok(mut g) = mgr.state.write() {
                        g.qr_loading = false;
                        g.qr_image_bytes = Some(qr.image_bytes);
                        g.qr_image_seq = g.qr_image_seq.wrapping_add(1);
                        g.qr_status = "请使用手机「百度网盘」或「百度」App 扫码".to_string();
                    }
                    mgr.request_repaint();

                    while !stop.load(Ordering::Relaxed) {
                        match poll_qr(&qr.sign).await {
                            Ok(QrPoll::Waiting) => {}
                            Ok(QrPoll::Scanned) => {
                                if let Ok(mut g) = mgr.state.write() {
                                    g.qr_status = "已扫码，请在手机上点击「确认登录」...".to_string();
                                }
                                mgr.request_repaint();
                            }
                            Ok(QrPoll::Confirmed(temp)) => {
                                if let Ok(mut g) = mgr.state.write() {
                                    g.qr_status = "手机已确认，正在换取登录凭证...".to_string();
                                }
                                mgr.request_repaint();
                                match exchange_for_session(&temp).await {
                                    Ok(session) => {
                                        mgr.apply_session_and_verify(session, false).await;
                                    }
                                    Err(e) => {
                                        if let Ok(mut g) = mgr.state.write() {
                                            g.qr_expired = true;
                                            g.qr_status = "扫码换取凭证失败，请刷新重试或使用扩展同步".to_string();
                                            g.auth_error = Some(format!("{e:#}"));
                                        }
                                        mgr.request_repaint();
                                    }
                                }
                                break;
                            }
                            Ok(QrPoll::Expired(msg)) => {
                                if let Ok(mut g) = mgr.state.write() {
                                    g.qr_expired = true;
                                    g.qr_status = msg;
                                }
                                mgr.request_repaint();
                                break;
                            }
                            Err(e) => {
                                if let Ok(mut g) = mgr.state.write() {
                                    g.qr_expired = true;
                                    g.qr_status = format!("{e:#}");
                                }
                                mgr.request_repaint();
                                break;
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(600)).await;
                    }
                }
                Err(e) => {
                    if let Ok(mut g) = mgr.state.write() {
                        g.qr_loading = false;
                        g.qr_expired = true;
                        g.qr_status = format!("{e:#}");
                    }
                    mgr.request_repaint();
                }
            }
        });
    }

    async fn do_list_dir(&self, dir: &str, sort: SortField, desc: bool) {
        let norm = normalize_remote_path(dir);
        if let Ok(mut g) = self.state.write() {
            g.loading_dir = true;
            g.dir_error = None;
            g.sort_field = sort;
            g.sort_desc = desc;
        }
        self.request_repaint();

        match self.client.list_dir(&norm, sort, desc).await {
            Ok(entries) => {
                if let Ok(mut g) = self.state.write() {
                    g.loading_dir = false;
                    g.current_dir = norm;
                    g.entries = entries;
                    g.is_search_view = false;
                    g.search_keyword.clear();
                    g.dir_error = None;
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if let Ok(mut g) = self.state.write() {
                    g.loading_dir = false;
                    g.dir_error = Some(msg.clone());
                }
                (self.toast)(true, msg);
            }
        }
        self.request_repaint();
    }

    async fn do_search(&self, keyword: &str, dir: &str) {
        let kw = keyword.trim().to_string();
        if kw.is_empty() {
            let (cur, sort, desc) = self
                .state
                .read()
                .map(|g| (g.current_dir.clone(), g.sort_field, g.sort_desc))
                .unwrap_or_else(|_| ("/".to_string(), SortField::Name, false));
            self.do_list_dir(&cur, sort, desc).await;
            return;
        }
        if let Ok(mut g) = self.state.write() {
            g.loading_dir = true;
            g.dir_error = None;
        }
        self.request_repaint();

        match self.client.search(&kw, dir).await {
            Ok(mut entries) => {
                let (sort, desc) = self
                    .state
                    .read()
                    .map(|g| (g.sort_field, g.sort_desc))
                    .unwrap_or((SortField::Time, true));
                sort_entries(&mut entries, sort, desc);
                if let Ok(mut g) = self.state.write() {
                    g.loading_dir = false;
                    g.entries = entries;
                    g.is_search_view = true;
                    g.search_keyword = kw;
                    g.dir_error = None;
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if let Ok(mut g) = self.state.write() {
                    g.loading_dir = false;
                    g.dir_error = Some(msg.clone());
                }
                (self.toast)(true, msg);
            }
        }
        self.request_repaint();
    }

    async fn do_download(&self, entries: Vec<RemoteEntry>, local_dir: Option<PathBuf>) {
        if entries.is_empty() {
            return;
        }
        let cfg = match self.settings.read() {
            Ok(g) => g.clone(),
            Err(_) => return,
        };
        let base_dir = local_dir.unwrap_or(cfg.download_dir);
        let headers = self.client.download_headers(&cfg.download_ua);

        let mut queued_files: Vec<(RemoteEntry, PathBuf)> = Vec::new();
        for entry in entries {
            if entry.is_dir {
                (self.toast)(false, format!("正在扫描网盘目录「{}」...", entry.name));
                match self.client.list_files_recursive(&entry).await {
                    Ok(items) => {
                        for (file, rel_sub) in items {
                            let mut sub_dir = base_dir.clone();
                            for part in rel_sub.split('/').filter(|p| !p.is_empty()) {
                                sub_dir.push(sanitize_filename(part));
                            }
                            queued_files.push((file, sub_dir));
                        }
                    }
                    Err(e) => {
                        (self.toast)(true, format!("扫描目录「{}」失败：{e:#}", entry.name));
                    }
                }
            } else {
                queued_files.push((entry, base_dir.clone()));
            }
        }

        if queued_files.is_empty() {
            (self.toast)(false, "所选目录中没有可下载的文件".to_string());
            return;
        }

        let mut added_ids = Vec::new();
        for (file, folder) in queued_files {
            match self.http_mgr.add_deferred_sourced_task(
                &file.name,
                Some(file.size),
                folder,
                cfg.threads,
                headers.clone(),
                HttpTaskSource::BaiduPan {
                    path: file.path,
                    fs_id: file.fs_id,
                },
            ) {
                Ok(id) => added_ids.push(id),
                Err(e) => {
                    (self.toast)(true, format!("加入队列失败（{}）：{e:#}", file.name));
                }
            }
        }

        if !added_ids.is_empty() {
            let count = added_ids.len();
            if let Ok(mut q) = self.download_queue.lock() {
                q.extend(added_ids);
            }
            (self.toast)(
                false,
                format!("已添加 {count} 个网盘文件到下载队列（同时下载上限 {}）", cfg.max_active),
            );
            self.pump_queue();
            self.request_repaint();
        }
    }

    async fn do_share_open(&self, text: String, pwd: Option<String>, bdclnd: Option<String>) {
        let parsed = parse_share_text(&text);
        {
            let mut g = self.state.write().unwrap();
            g.share.open = true;
            g.share.request_seq = g.share.request_seq.wrapping_add(1);
            g.share.link_input = text.clone();
            if let Some(ref p) = pwd {
                g.share.pwd_input = p.clone();
            } else if let Some(ref link) = parsed
                && let Some(ref p) = link.pwd
            {
                g.share.pwd_input = p.clone();
            }
            g.share.error = None;
            g.share.entries.clear();
            g.share.session = None;
            g.share.current_dir = None;
            g.share.dir_stack.clear();
            g.share.loading = parsed.is_some();
        }
        self.request_repaint();

        let Some(mut link) = parsed else {
            if let Ok(mut g) = self.state.write() {
                g.share.loading = false;
                g.share.error = Some("未识别到有效的百度网盘分享链接（pan.baidu.com/s/...）".to_string());
            }
            self.request_repaint();
            return;
        };

        if let Some(p) = pwd.filter(|p| !p.trim().is_empty()) {
            link.pwd = Some(p.trim().to_string());
        }

        match self.client.share_open(&link, bdclnd).await {
            Ok((session, entries)) => {
                if let Ok(mut g) = self.state.write() {
                    g.share.loading = false;
                    g.share.error = None;
                    g.share.session = Some(session);
                    g.share.entries = entries;
                    g.share.current_dir = None;
                    g.share.dir_stack.clear();
                }
            }
            Err(e) => {
                if let Ok(mut g) = self.state.write() {
                    g.share.loading = false;
                    g.share.error = Some(format!("{e:#}"));
                }
            }
        }
        self.request_repaint();
    }

    async fn do_share_list_dir(&self, dir: Option<String>) {
        let session = self
            .state
            .read()
            .ok()
            .and_then(|g| g.share.session.clone());
        let Some(mut session) = session else {
            return;
        };

        if let Ok(mut g) = self.state.write() {
            g.share.loading = true;
            g.share.error = None;
        }
        self.request_repaint();

        let res = match dir.as_deref() {
            None => {
                let link = super::share::ShareLink {
                    surl: session.surl.clone(),
                    pwd: None,
                };
                self.client
                    .share_open(&link, Some(session.bdclnd.clone()))
                    .await
                    .map(|(s, list)| {
                        session = s;
                        list
                    })
            }
            Some(d) => self.client.share_list_dir(&session, d).await,
        };

        match res {
            Ok(entries) => {
                if let Ok(mut g) = self.state.write() {
                    g.share.loading = false;
                    g.share.session = Some(session);
                    g.share.entries = entries;
                    match &dir {
                        None => {
                            g.share.current_dir = None;
                            g.share.dir_stack.clear();
                        }
                        Some(target) => {
                            if let Some(pos) = g.share.dir_stack.iter().position(|x| x == target) {
                                g.share.dir_stack.truncate(pos + 1);
                            } else {
                                g.share.dir_stack.push(target.clone());
                            }
                            g.share.current_dir = Some(target.clone());
                        }
                    }
                }
            }
            Err(e) => {
                if let Ok(mut g) = self.state.write() {
                    g.share.loading = false;
                    g.share.error = Some(format!("{e:#}"));
                }
            }
        }
        self.request_repaint();
    }

    async fn do_share_transfer(
        &self,
        fs_ids: Vec<u64>,
        selected_entries: Vec<RemoteEntry>,
        dest_dir: String,
        then_download: bool,
        local_dir: Option<PathBuf>,
    ) {
        let session = self
            .state
            .read()
            .ok()
            .and_then(|g| g.share.session.clone());
        let Some(session) = session else {
            return;
        };

        if let Ok(mut g) = self.state.write() {
            g.share.transferring = true;
            g.share.error = None;
        }
        self.request_repaint();

        let norm_dest = normalize_remote_path(&dest_dir);
        match self.client.share_transfer(&session, &fs_ids, &norm_dest).await {
            Ok(to_paths) => {
                if let Ok(mut g) = self.state.write() {
                    g.share.transferring = false;
                    g.share.open = false;
                }
                (self.toast)(
                    false,
                    format!("已转存 {} 项到网盘「{norm_dest}」", fs_ids.len()),
                );
                self.request_repaint();

                if then_download {
                    // 列出目标目录，精准匹配刚转存的文件（支持 ondup=newcopy 自动重命名后的路径）
                    match self.client.list_dir(&norm_dest, SortField::Time, true).await {
                        Ok(dest_entries) => {
                            let matched = match_transferred_entries(
                                &dest_entries,
                                &to_paths,
                                &selected_entries,
                            );
                            if matched.is_empty() {
                                (self.toast)(
                                    true,
                                    format!("转存成功，但未在「{norm_dest}」中找到对应文件，请到网盘页手动下载"),
                                );
                            } else {
                                self.do_download(matched, local_dir).await;
                            }
                        }
                        Err(e) => {
                            (self.toast)(true, format!("转存成功，但拉取目标目录失败：{e:#}"));
                        }
                    }
                }
                // 若当前网盘页正好在目标目录，顺便刷新一次
                let cur_dir = self
                    .state
                    .read()
                    .map(|g| (g.current_dir.clone(), g.sort_field, g.sort_desc))
                    .ok();
                if let Some((cur, sort, desc)) = cur_dir
                    && cur == norm_dest
                {
                    self.do_list_dir(&cur, sort, desc).await;
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if let Ok(mut g) = self.state.write() {
                    g.share.transferring = false;
                    g.share.error = Some(msg.clone());
                }
                (self.toast)(true, msg);
                self.request_repaint();
            }
        }
    }

    fn set_auth_error(&self, msg: impl Into<String>) {
        let text = msg.into();
        if let Ok(mut g) = self.state.write() {
            g.auth_error = Some(text.clone());
        }
        (self.toast)(true, text);
        self.request_repaint();
    }

    fn request_repaint(&self) {
        repaint(&self.repaint_ctx);
    }

    fn activate_window(&self) {
        if let Ok(g) = self.window_activator.read()
            && let Some(cb) = g.as_ref()
        {
            cb();
        }
    }
}

fn repaint(ctx: &Arc<RwLock<Option<egui::Context>>>) {
    if let Ok(g) = ctx.read()
        && let Some(c) = g.as_ref()
    {
        c.request_repaint();
    }
}

/// 优先按转存接口返回的 `extra.list[].to` 匹配，兜底按原文件名匹配
fn match_transferred_entries(
    dest_entries: &[RemoteEntry],
    to_paths: &[String],
    selected: &[RemoteEntry],
) -> Vec<RemoteEntry> {
    if !to_paths.is_empty() {
        let path_set: HashSet<String> = to_paths
            .iter()
            .map(|p| normalize_remote_path(p))
            .collect();
        let exact: Vec<RemoteEntry> = dest_entries
            .iter()
            .filter(|e| path_set.contains(&normalize_remote_path(&e.path)))
            .cloned()
            .collect();
        if !exact.is_empty() {
            return exact;
        }
    }
    let names: HashSet<&str> = selected.iter().map(|e| e.name.as_str()).collect();
    dest_entries
        .iter()
        .filter(|e| names.contains(e.name.as_str()))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_match_transferred_prefers_to_paths() {
        let mk = |path: &str, name: &str| RemoteEntry {
            fs_id: 1,
            path: path.to_string(),
            name: name.to_string(),
            size: 100,
            is_dir: false,
            mtime: 0,
            category: 6,
        };
        let dest = vec![
            mk("/清流转存/a.zip", "a.zip"),
            mk("/清流转存/a(1).zip", "a(1).zip"),
        ];
        let selected = vec![mk("/share/a.zip", "a.zip")];
        let matched = match_transferred_entries(&dest, &["/清流转存/a(1).zip".to_string()], &selected);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].name, "a(1).zip");

        let fallback = match_transferred_entries(&dest, &[], &selected);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].name, "a.zip");
    }
}
