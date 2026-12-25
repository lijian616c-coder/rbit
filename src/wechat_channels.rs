use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::UNIX_EPOCH;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;

use crate::config::AppConfig;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemProxyBackup {
    pub proxy_enable: u32,
    pub proxy_server: Option<String>,
    pub proxy_override: Option<String>,
    pub our_proxy_addr: String,
}

#[derive(Debug, Clone)]
pub struct WeChatVideoFileItem {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub modified_ts: u64,
}

#[derive(Debug, Clone, Default)]
pub struct WeChatChannelsSnapshot {
    pub engine_ready: bool,
    pub running: bool,
    pub proxy_addr: String,
    pub api_url: String,
    pub upstream_proxy: Option<String>,
    pub download_dir: String,
    pub last_error: Option<String>,
    pub recent_logs: Vec<String>,
    pub downloaded_files: Vec<WeChatVideoFileItem>,
}

struct WeChatInner {
    running: bool,
    cancel_tx: Option<watch::Sender<bool>>,
    proxy_port: u16,
    api_port: u16,
    upstream_proxy: Option<String>,
    download_dir: PathBuf,
    last_error: Option<String>,
    logs: VecDeque<String>,
}

/// 微信视频号按需嗅探控制器（默认关闭；启动前备份并串联原系统代理，停止/退出自动精准还原）
#[derive(Clone)]
pub struct WeChatChannelsManager {
    inner: Arc<RwLock<WeChatInner>>,
}

impl WeChatChannelsManager {
    pub fn new(download_root: &Path, proxy_port: u16, api_port: u16) -> Self {
        // 启动自愈：若上次异常崩溃遗留了指向自身的系统代理，启动时立即自动恢复原代理
        if let Some(msg) = recover_stale_proxy_if_needed() {
            tracing::warn!("{msg}");
        }

        let dl_dir = download_root.join("微信视频号");
        Self {
            inner: Arc::new(RwLock::new(WeChatInner {
                running: false,
                cancel_tx: None,
                proxy_port,
                api_port,
                upstream_proxy: None,
                download_dir: dl_dir,
                last_error: None,
                logs: VecDeque::new(),
            })),
        }
    }

    pub fn update_config(&self, download_root: &Path, proxy_port: u16, api_port: u16) {
        if let Ok(mut g) = self.inner.write() {
            g.download_dir = download_root.join("微信视频号");
            if !g.running {
                g.proxy_port = proxy_port;
                g.api_port = api_port;
            }
        }
    }

    pub fn snapshot(&self) -> WeChatChannelsSnapshot {
        let engine_ready = locate_wx_channels_bin().is_some();
        let Ok(g) = self.inner.read() else {
            return WeChatChannelsSnapshot::default();
        };

        let downloaded_files = scan_downloaded_videos(&g.download_dir);

        WeChatChannelsSnapshot {
            engine_ready,
            running: g.running,
            proxy_addr: format!("127.0.0.1:{}", g.proxy_port),
            api_url: format!("http://127.0.0.1:{}", g.api_port),
            upstream_proxy: g.upstream_proxy.clone(),
            download_dir: g.download_dir.to_string_lossy().into_owned(),
            last_error: g.last_error.clone(),
            recent_logs: g.logs.iter().cloned().collect(),
            downloaded_files,
        }
    }

    fn append_log(&self, raw_line: &str) {
        let clean = strip_ansi_codes(raw_line).trim().to_string();
        if clean.is_empty() {
            return;
        }
        if let Ok(mut g) = self.inner.write() {
            g.logs.push_back(clean);
            while g.logs.len() > 60 {
                g.logs.pop_front();
            }
        }
    }

    /// 启动微信视频号按需嗅探代理（自动备份并串联现有梯子/系统代理）
    pub fn start(&self) -> anyhow::Result<Option<String>> {
        let bin = locate_wx_channels_bin().context(
            "未找到 tools\\wx_channels.exe，请先确保便携包 tools 目录完整或点击更新",
        )?;

        let (proxy_port, api_port, dl_dir) = {
            let g = self.inner.read().unwrap();
            if g.running {
                return Ok(g.upstream_proxy.clone());
            }
            (g.proxy_port, g.api_port, g.download_dir.clone())
        };

        std::fs::create_dir_all(&dl_dir)
            .with_context(|| format!("创建视频号下载目录失败: {}", dl_dir.display()))?;
        let workdir = AppConfig::data_dir().join("wx_channels");
        std::fs::create_dir_all(&workdir)
            .with_context(|| format!("创建视频号工作目录失败: {}", workdir.display()))?;

        // 1. 备份当前系统代理并提取上游代理（防止覆盖用户原有科学上网代理）
        let our_addr = format!("127.0.0.1:{proxy_port}");
        let cur_proxy = read_windows_system_proxy();
        let upstream = if cur_proxy.proxy_enable == 1 {
            cur_proxy
                .proxy_server
                .as_deref()
                .and_then(|s| normalize_upstream_proxy(s, &our_addr))
        } else {
            None
        };

        // 仅当还没有未恢复的备份时写入备份（避免重复覆盖原始配置）
        let backup_path = proxy_backup_file();
        if !backup_path.exists() {
            let backup = SystemProxyBackup {
                proxy_enable: cur_proxy.proxy_enable,
                proxy_server: cur_proxy.proxy_server.clone(),
                proxy_override: cur_proxy.proxy_override.clone(),
                our_proxy_addr: our_addr.clone(),
            };
            save_proxy_backup(&backup)?;
        }

        // 2. 写入干净的隔离配置文件
        let config_yaml_path = workdir.join("config.yaml");
        let yaml = build_wx_config_yaml(
            &workdir,
            &dl_dir,
            proxy_port,
            api_port,
            upstream.as_deref(),
        );
        std::fs::write(&config_yaml_path, yaml).context("写入视频号引擎 config.yaml 失败")?;

        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        {
            let mut g = self.inner.write().unwrap();
            g.running = true;
            g.cancel_tx = Some(cancel_tx);
            g.upstream_proxy = upstream.clone();
            g.last_error = None;
            g.logs.clear();
        }

        if let Some(ref up) = upstream {
            self.append_log(&format!("已备份原系统代理并自动串联上游代理: {up}"));
        } else {
            self.append_log("已备份原系统代理（直连模式），启动本地视频号嗅探代理...");
        }
        self.append_log(&format!(
            "下载目录: {} | 本地代理: 127.0.0.1:{proxy_port}",
            dl_dir.display()
        ));

        let mgr = self.clone();
        tokio::spawn(async move {
            let mut cmd = Command::new(&bin);
            #[cfg(target_os = "windows")]
            cmd.creation_flags(CREATE_NO_WINDOW);

            cmd.current_dir(&workdir)
                .arg("-c")
                .arg(&config_yaml_path)
                .arg("--workdir")
                .arg(&workdir)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    let _ = restore_proxy_from_backup();
                    if let Ok(mut g) = mgr.inner.write() {
                        g.running = false;
                        g.cancel_tx = None;
                        g.last_error = Some(format!("启动 wx_channels.exe 失败: {e}"));
                    }
                    return;
                }
            };

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            let out_task = stdout.map(|so| {
                let m = mgr.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(so).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        m.append_log(&line);
                    }
                })
            });

            let err_task = stderr.map(|se| {
                let m = mgr.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(se).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        m.append_log(&line);
                    }
                })
            });

            let exit_res = tokio::select! {
                res = child.wait() => Some(res),
                _ = cancel_rx.changed() => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    None
                }
            };

            if let Some(t) = out_task {
                let _ = t.await;
            }
            if let Some(t) = err_task {
                let _ = t.await;
            }

            // 无论主动停止还是子进程意外退出，立即从备份精准还原系统原代理
            match restore_proxy_from_backup() {
                Ok(true) => mgr.append_log("已自动恢复你原有的 Windows 系统代理设置"),
                Ok(false) => {}
                Err(e) => mgr.append_log(&format!("恢复系统代理警告: {e:#}")),
            }

            if let Ok(mut g) = mgr.inner.write() {
                g.running = false;
                g.cancel_tx = None;
                if let Some(res) = exit_res
                    && !*cancel_rx.borrow()
                {
                    match res {
                        Ok(st) if !st.success() => {
                            g.last_error = Some(format!(
                                "视频号嗅探服务异常退出 ({st})，已自动还原系统代理。若首次运行提示权限不足，请以管理员身份运行 rbit"
                            ));
                        }
                        Err(e) => {
                            g.last_error = Some(format!("等待视频号进程失败: {e}"));
                        }
                        _ => {}
                    }
                }
            }
        });

        Ok(upstream)
    }

    pub fn stop(&self) {
        let cancel = {
            let mut g = self.inner.write().unwrap();
            g.running = false;
            g.cancel_tx.take()
        };
        if let Some(tx) = cancel {
            let _ = tx.send(true);
        }
        // 同步兜底立刻还原系统代理，防止退出程序时异步任务来不及收尾
        let _ = restore_proxy_from_backup();
    }

    /// 手动触发一次安全还原系统代理（保险按钮）
    pub fn force_restore_proxy(&self) -> anyhow::Result<bool> {
        self.stop();
        restore_proxy_from_backup()
    }

    pub fn shutdown(&self) {
        self.stop();
    }
}

pub fn locate_wx_channels_bin() -> Option<PathBuf> {
    let exe_name = if cfg!(target_os = "windows") {
        "wx_channels.exe"
    } else {
        "wx_channels"
    };

    let in_tools = AppConfig::tools_dir().join(exe_name);
    if in_tools.is_file() {
        return Some(in_tools);
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            return Some(sibling);
        }
        if let Some(dev_root) = dir.parent().and_then(|p| p.parent()) {
            let dev_tool = dev_root.join("tools").join(exe_name);
            if dev_tool.is_file() {
                return Some(dev_tool);
            }
        }
    }
    None
}

fn yaml_escape_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"")
}

fn build_wx_config_yaml(
    workdir: &Path,
    download_dir: &Path,
    proxy_port: u16,
    api_port: u16,
    upstream_proxy: Option<&str>,
) -> String {
    let upstream_val = upstream_proxy.unwrap_or("");
    format!(
        r#"workdir: "{}"
proxy:
  enabled: true
  system: true
  hostname: "127.0.0.1"
  port: {}
  upstreamProxy: "{}"
download:
  dir: "{}"
  playDoneAudio: false
api:
  protocol: "http"
  hostname: "127.0.0.1"
  port: {}
filehelper:
  enabled: true
debug:
  error: false
log:
  enabled: false
"#,
        yaml_escape_path(workdir),
        proxy_port,
        upstream_val.replace('"', "\\\""),
        yaml_escape_path(download_dir),
        api_port,
    )
}

fn scan_downloaded_videos(dir: &Path) -> Vec<WeChatVideoFileItem> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_media = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "mp4" | "mkv" | "mov" | "flv" | "mp3" | "m4a" | "jpg" | "png"
                )
            });
        if !is_media {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let modified_ts = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("video.mp4")
            .to_string();
        items.push(WeChatVideoFileItem {
            name,
            path: path.to_string_lossy().into_owned(),
            size: meta.len(),
            modified_ts,
        });
    }
    items.sort_by(|a, b| b.modified_ts.cmp(&a.modified_ts));
    items
}

fn proxy_backup_file() -> PathBuf {
    AppConfig::data_dir().join("proxy_backup.json")
}

fn save_proxy_backup(backup: &SystemProxyBackup) -> anyhow::Result<()> {
    let path = proxy_backup_file();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(backup)?;
    std::fs::write(path, json)?;
    Ok(())
}

/// 将 Windows 注册表中的 ProxyServer 字符串规整为上游代理 URL（跳过指向自身的地址避免死循环）
pub fn normalize_upstream_proxy(raw: &str, our_proxy_addr: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(our_proxy_addr) {
        return None;
    }

    // 处理形如 "http=127.0.0.1:7890;https=127.0.0.1:7890" 的分协议格式
    if trimmed.contains('=') {
        let mut fallback_socks = None;
        for part in trimmed.split(';') {
            let p = part.trim();
            if let Some(rest) = p.strip_prefix("https=").or_else(|| p.strip_prefix("http=")) {
                let host = rest.trim();
                if !host.is_empty() && !host.contains(our_proxy_addr) {
                    return Some(if host.contains("://") {
                        host.to_string()
                    } else {
                        format!("http://{host}")
                    });
                }
            } else if let Some(rest) = p.strip_prefix("socks=") {
                let host = rest.trim();
                if !host.is_empty() && !host.contains(our_proxy_addr) {
                    fallback_socks = Some(format!("socks5://{host}"));
                }
            }
        }
        return fallback_socks;
    }

    if trimmed.contains("://") {
        Some(trimmed.to_string())
    } else {
        Some(format!("http://{trimmed}"))
    }
}

/// 去除终端输出的 ANSI 颜色转义序列
pub fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for nc in chars.by_ref() {
                if nc.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[derive(Debug, Default)]
struct RawWindowsProxy {
    proxy_enable: u32,
    proxy_server: Option<String>,
    proxy_override: Option<String>,
}

#[cfg(target_os = "windows")]
fn read_reg_value(value_name: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let output = std::process::Command::new("reg")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
            "/v",
            value_name,
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.to_ascii_lowercase().starts_with(&value_name.to_ascii_lowercase()) {
            let parts: Vec<&str> = trimmed.splitn(3, "    ").collect();
            if parts.len() == 3 {
                return Some(parts[2].trim().to_string());
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn read_windows_system_proxy() -> RawWindowsProxy {
    let enable = read_reg_value("ProxyEnable")
        .and_then(|v| {
            let hex = v.trim().strip_prefix("0x").or_else(|| v.trim().strip_prefix("0X"));
            if let Some(h) = hex {
                u32::from_str_radix(h, 16).ok()
            } else {
                v.trim().parse::<u32>().ok()
            }
        })
        .unwrap_or(0);
    let server = read_reg_value("ProxyServer").filter(|s| !s.is_empty());
    let override_val = read_reg_value("ProxyOverride").filter(|s| !s.is_empty());
    RawWindowsProxy {
        proxy_enable: enable,
        proxy_server: server,
        proxy_override: override_val,
    }
}

#[cfg(not(target_os = "windows"))]
fn read_windows_system_proxy() -> RawWindowsProxy {
    RawWindowsProxy::default()
}

#[cfg(target_os = "windows")]
fn apply_windows_system_proxy(backup: &SystemProxyBackup) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";

    let status = std::process::Command::new("reg")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "add",
            KEY,
            "/v",
            "ProxyEnable",
            "/t",
            "REG_DWORD",
            "/d",
            &backup.proxy_enable.to_string(),
            "/f",
        ])
        .status()?;
    if !status.success() {
        bail!("恢复 ProxyEnable 失败");
    }

    if let Some(ref srv) = backup.proxy_server {
        let _ = std::process::Command::new("reg")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["add", KEY, "/v", "ProxyServer", "/t", "REG_SZ", "/d", srv, "/f"])
            .status();
    } else {
        let _ = std::process::Command::new("reg")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["delete", KEY, "/v", "ProxyServer", "/f"])
            .status();
    }

    if let Some(ref ov) = backup.proxy_override {
        let _ = std::process::Command::new("reg")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["add", KEY, "/v", "ProxyOverride", "/t", "REG_SZ", "/d", ov, "/f"])
            .status();
    }

    notify_wininet_proxy_changed();
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn apply_windows_system_proxy(_backup: &SystemProxyBackup) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(target_os = "windows")]
fn notify_wininet_proxy_changed() {
    #[link(name = "wininet")]
    unsafe extern "system" {
        fn InternetSetOptionW(
            h_internet: *mut core::ffi::c_void,
            dw_option: u32,
            lp_buffer: *mut core::ffi::c_void,
            dw_buffer_length: u32,
        ) -> i32;
    }
    const INTERNET_OPTION_REFRESH: u32 = 37;
    const INTERNET_OPTION_SETTINGS_CHANGED: u32 = 39;
    unsafe {
        let _ = InternetSetOptionW(core::ptr::null_mut(), INTERNET_OPTION_SETTINGS_CHANGED, core::ptr::null_mut(), 0);
        let _ = InternetSetOptionW(core::ptr::null_mut(), INTERNET_OPTION_REFRESH, core::ptr::null_mut(), 0);
    }
}

pub fn restore_proxy_from_backup() -> anyhow::Result<bool> {
    let path = proxy_backup_file();
    if !path.exists() {
        return Ok(false);
    }
    let raw = std::fs::read_to_string(&path)?;
    let backup: SystemProxyBackup = serde_json::from_str(&raw)?;
    apply_windows_system_proxy(&backup)?;
    let _ = std::fs::remove_file(&path);
    Ok(true)
}

fn recover_stale_proxy_if_needed() -> Option<String> {
    let path = proxy_backup_file();
    if !path.exists() {
        return None;
    }
    let raw = std::fs::read_to_string(&path).ok()?;
    let backup: SystemProxyBackup = serde_json::from_str(&raw).ok()?;
    let cur = read_windows_system_proxy();
    let still_pointing_to_us = cur.proxy_enable == 1
        && cur
            .proxy_server
            .as_deref()
            .is_some_and(|s| s.contains(&backup.our_proxy_addr));
    if still_pointing_to_us {
        let _ = apply_windows_system_proxy(&backup);
        let _ = std::fs::remove_file(&path);
        return Some(format!(
            "检测到上次异常退出残留的视频号代理 ({})，已自动恢复原系统代理",
            backup.our_proxy_addr
        ));
    }
    let _ = std::fs::remove_file(&path);
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_upstream_proxy() {
        assert_eq!(
            normalize_upstream_proxy("127.0.0.1:7890", "127.0.0.1:2023"),
            Some("http://127.0.0.1:7890".to_string())
        );
        assert_eq!(
            normalize_upstream_proxy("http=127.0.0.1:10809;https=127.0.0.1:10809", "127.0.0.1:2023"),
            Some("http://127.0.0.1:10809".to_string())
        );
        // 避免回环指向自己
        assert_eq!(
            normalize_upstream_proxy("127.0.0.1:2023", "127.0.0.1:2023"),
            None
        );
    }

    #[test]
    fn test_strip_ansi_codes() {
        assert_eq!(
            strip_ansi_codes("\x1b[32m代理服务启动成功\x1b[0m"),
            "代理服务启动成功"
        );
    }
}
