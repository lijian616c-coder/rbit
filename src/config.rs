use std::path::PathBuf;

use anyhow::Context;
use serde::{Deserialize, Serialize};

/// 默认公共 Tracker 订阅源（多源并发聚合去重：国内 CDN + ngosang 全量/直连 IP + newTrackon + 动漫/中文高存活，约 430+ 条）
pub fn default_tracker_list_urls() -> Vec<String> {
    vec![
        "https://cf.trackerslist.com/all.txt".to_string(),
        "https://cdn.jsdelivr.net/gh/ngosang/trackerslist@master/trackers_all.txt".to_string(),
        "https://cdn.jsdelivr.net/gh/ngosang/trackerslist@master/trackers_all_ip.txt".to_string(),
        "https://newtrackon.com/api/all".to_string(),
        "https://cdn.jsdelivr.net/gh/DeSireFire/animeTrackerList@master/AT_best.txt".to_string(),
        "https://cdn.jsdelivr.net/gh/DeSireFire/animeTrackerList@master/AT_all_ip.txt".to_string(),
    ]
}

/// 极限全量公共 Tracker 订阅源（追加动漫全量与大型聚合源，约 1300+ 条，适合冷门老种）
pub fn extreme_tracker_list_urls() -> Vec<String> {
    let mut urls = default_tracker_list_urls();
    urls.push(
        "https://cdn.jsdelivr.net/gh/DeSireFire/animeTrackerList@master/AT_all.txt".to_string(),
    );
    urls.push("https://raw.githubusercontent.com/Tunglies/TrackersList/main/all.txt".to_string());
    urls
}

/// 百度网盘下载默认 UA（与官方客户端一致，大文件下载接口会校验）
pub const DEFAULT_BAIDU_DOWNLOAD_UA: &str =
    "netdisk;P2SP;3.0.0.8;netdisk;11.12.3;PC;PC-Windows;android-android;11.0;JSbridge4.4.0";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// 默认下载保存目录
    pub download_dir: PathBuf,
    /// HTTP/HTTPS 单文件默认并发分片线程数（1~32）
    pub http_threads: usize,
    /// 开启浏览器扩展本地桥接服务（仅监听 127.0.0.1，用于网页接管与右键下载）
    pub bridge_enabled: bool,
    /// 浏览器桥接服务本地端口
    pub bridge_port: u16,
    /// 智能穿透 HTML 二级页面自动提取原图（适用于画廊/图站/壁纸站缩略图链接）
    pub resolve_html_image: bool,
    /// 视频站点默认画质预设 ("best" | "1080p" | "720p" | "audio_mp3")
    pub video_quality: String,
    /// 手动粘贴视频链接时可选读取的浏览器 Cookie ("none" | "edge" | "chrome" | "firefox")
    pub video_cookies_browser: String,
    /// 微信视频号本地代理端口（默认 2023）
    pub wx_proxy_port: u16,
    /// 微信视频号本地管理面板端口（默认 2022）
    pub wx_api_port: u16,
    /// BT 监听端口（0 表示自动随机端口）
    pub listen_port: u16,
    /// 开启 UPnP 自动端口映射
    pub enable_upnp: bool,
    /// 开启 uTP (UDP) 传输支持
    pub enable_utp: bool,
    /// 开启 DHT 分布式网络
    pub enable_dht: bool,
    /// 仅使用 IPv4（默认 false，推荐双栈以获得 IPv6 加速）
    pub ipv4_only: bool,
    /// 磁力解析时优先查询公开 .torrent 元数据缓存（本地校验 SHA-1 与 info_hash 一致后秒开）
    pub enable_torrent_cache: bool,
    /// BT 引擎（TCP 节点与 HTTP Tracker）是否通过 SOCKS5 代理出站（默认关闭，重启生效）
    pub bt_proxy_enabled: bool,
    /// BT SOCKS5 代理地址（例如 socks5h://127.0.0.1:10808 或简写 127.0.0.1:10808）
    pub bt_proxy_url: String,
    /// 全局下载限速（KiB/s，0 = 不限速）
    pub download_limit_kib: u32,
    /// 全局上传限速（KiB/s，0 = 不限速）
    pub upload_limit_kib: u32,
    /// 单任务最大连接 Peer 数（0 = 使用引擎默认）
    pub peer_limit: usize,
    /// 启动时自动拉取最新公共 Tracker
    pub auto_update_trackers: bool,
    /// 添加任务时自动注入公共 + 自定义 Tracker
    pub auto_inject_trackers: bool,
    /// 公共 Tracker 订阅 URL 列表
    pub tracker_list_urls: Vec<String>,
    /// 用户自定义追加的 Tracker 列表
    pub custom_trackers: Vec<String>,
    /// 深色主题
    pub dark_mode: bool,
    /// 最小化窗口时自动缩小到右下角系统托盘
    pub minimize_to_tray: bool,
    /// 点击窗口关闭按钮 (X) 时弹出退出确认提示
    pub confirm_on_exit: bool,
    /// BT 任务下载完成后自动暂停做种（方便直接解压/移动/删除文件，避免文件被占用）
    pub bt_pause_on_complete: bool,
    /// 点击窗口关闭按钮 (X) 时直接最小化到系统托盘（仅托盘菜单「完全退出」可真正退出）
    pub close_to_tray: bool,
    /// 百度网盘任务默认分片线程数（非会员建议 ≤ 4，过高易触发限流）
    pub baidu_threads: usize,
    /// 百度网盘同时下载的最大文件数（其余自动排队）
    pub baidu_max_active: usize,
    /// 下载网盘文件时使用的 User-Agent（遇风控 403/31326 可切换）
    pub baidu_download_ua: String,
    /// 分享链接默认转存到的网盘目录
    pub baidu_transfer_dir: String,
    /// 允许浏览器扩展自动同步浏览器中的百度网盘登录态
    pub baidu_sync_from_extension: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        let download_dir = if let Some(portable_root) = Self::portable_root_dir() {
            portable_root.join("downloads")
        } else {
            dirs::download_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("rbit-downloads")
        };
        Self {
            download_dir,
            http_threads: 8,
            bridge_enabled: true,
            bridge_port: 16800,
            resolve_html_image: true,
            video_quality: "best".to_string(),
            video_cookies_browser: "none".to_string(),
            wx_proxy_port: 2023,
            wx_api_port: 2022,
            listen_port: 6881,
            enable_upnp: true,
            enable_utp: true,
            enable_dht: true,
            ipv4_only: false,
            enable_torrent_cache: true,
            bt_proxy_enabled: false,
            bt_proxy_url: String::new(),
            download_limit_kib: 0,
            upload_limit_kib: 0,
            peer_limit: 128,
            auto_update_trackers: true,
            auto_inject_trackers: true,
            tracker_list_urls: default_tracker_list_urls(),
            custom_trackers: Vec::new(),
            dark_mode: true,
            minimize_to_tray: true,
            confirm_on_exit: true,
            bt_pause_on_complete: false,
            close_to_tray: true,
            baidu_threads: 4,
            baidu_max_active: 2,
            baidu_download_ua: DEFAULT_BAIDU_DOWNLOAD_UA.to_string(),
            baidu_transfer_dir: "/清流转存".to_string(),
            baidu_sync_from_extension: true,
        }
    }
}

impl AppConfig {
    /// 检测绿色便携模式：若 exe 同级存在 `portable.flag` 或 `data` 目录，则全部数据留在软件目录内
    pub fn portable_root_dir() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        if dir.join("portable.flag").exists() || dir.join("data").is_dir() {
            Some(dir.to_path_buf())
        } else {
            None
        }
    }

    pub fn is_portable() -> bool {
        Self::portable_root_dir().is_some()
    }

    /// 配置目录（便携模式为 `<exe_dir>/data`，否则为 `%APPDATA%\rbit`）
    pub fn config_dir() -> PathBuf {
        if let Some(root) = Self::portable_root_dir() {
            root.join("data")
        } else {
            dirs::config_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("rbit")
        }
    }

    /// 本地数据目录（便携模式为 `<exe_dir>/data`，否则为 `%LOCALAPPDATA%\rbit`）
    pub fn data_dir() -> PathBuf {
        if let Some(root) = Self::portable_root_dir() {
            root.join("data")
        } else {
            dirs::data_local_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("rbit")
        }
    }

    pub fn config_file_path() -> PathBuf {
        Self::config_dir().join("config.json")
    }

    pub fn session_persistence_dir() -> PathBuf {
        Self::data_dir().join("session")
    }

    pub fn dht_persistence_file() -> PathBuf {
        Self::data_dir().join("dht.json")
    }

    pub fn trackers_cache_file() -> PathBuf {
        Self::data_dir().join("trackers_cache.txt")
    }

    pub fn http_tasks_file() -> PathBuf {
        Self::data_dir().join("http_tasks.json")
    }

    pub fn video_tasks_file() -> PathBuf {
        Self::data_dir().join("video_tasks.json")
    }

    pub fn bt_completed_file() -> PathBuf {
        Self::data_dir().join("bt_completed.json")
    }

    pub fn active_instance_file() -> PathBuf {
        Self::data_dir().join("active_instance.json")
    }

    /// 百度网盘登录态（Windows 下使用 DPAPI 加密，仅当前用户可解密）
    #[cfg_attr(not(feature = "baidu"), allow(dead_code))]
    pub fn baidu_session_file() -> PathBuf {
        Self::data_dir().join("baidu_session.bin")
    }

    pub fn tools_dir() -> PathBuf {
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            return dir.join("tools");
        }
        Self::data_dir().join("tools")
    }

    pub fn load_or_default() -> Self {
        let path = Self::config_file_path();
        if !path.exists() {
            let cfg = Self::default();
            let _ = cfg.save();
            return cfg;
        }
        match std::fs::read_to_string(&path)
            .with_context(|| format!("读取配置失败: {}", path.display()))
            .and_then(|s| serde_json::from_str::<Self>(&s).context("解析 config.json 失败"))
        {
            Ok(mut cfg) => {
                cfg.http_threads = cfg.http_threads.clamp(1, 32);
                cfg.baidu_threads = cfg.baidu_threads.clamp(1, 16);
                cfg.baidu_max_active = cfg.baidu_max_active.clamp(1, 8);
                cfg
            }
            Err(e) => {
                tracing::warn!("加载配置失败，回退默认配置: {e:#}");
                Self::default()
            }
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let dir = Self::config_dir();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("创建配置目录失败: {}", dir.display()))?;
        let path = Self::config_file_path();
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, json)
            .with_context(|| format!("写入配置文件失败: {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_old_config_json_defaults_tray_and_exit_confirm_enabled() {
        let legacy_json = r#"{"dark_mode": false, "http_threads": 12}"#;
        let cfg: AppConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(!cfg.dark_mode);
        assert_eq!(cfg.http_threads, 12);
        assert!(cfg.minimize_to_tray);
        assert!(cfg.confirm_on_exit);
    }

    #[test]
    fn test_old_config_json_defaults_close_to_tray_and_baidu_options() {
        let legacy_json = r#"{"dark_mode": true, "confirm_on_exit": true}"#;
        let cfg: AppConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(cfg.close_to_tray);
        assert!(cfg.enable_torrent_cache);
        assert!(!cfg.bt_proxy_enabled);
        assert!(cfg.bt_proxy_url.is_empty());
        assert_eq!(cfg.baidu_threads, 4);
        assert_eq!(cfg.baidu_max_active, 2);
        assert_eq!(cfg.baidu_transfer_dir, "/清流转存");
        assert!(cfg.baidu_sync_from_extension);
        assert_eq!(cfg.baidu_download_ua, DEFAULT_BAIDU_DOWNLOAD_UA);
    }
}
