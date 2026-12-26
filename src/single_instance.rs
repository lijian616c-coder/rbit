use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::AppConfig;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActiveInstanceInfo {
    pid: u32,
    hwnd: Option<isize>,
    activate_port: u16,
}

/// 单实例生命周期守卫：持有操作系统级互斥锁，进程退出（或异常崩溃）时自动释放
pub struct InstanceGuard {
    info_file: PathBuf,
    #[cfg(target_os = "windows")]
    mutex_handle: isize,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.info_file);
        #[cfg(target_os = "windows")]
        if self.mutex_handle != 0 {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(
                    self.mutex_handle as windows_sys::Win32::Foundation::HANDLE,
                );
            }
        }
    }
}

/// 启动时尝试抢占单实例互斥锁：
/// - 若尚未运行：返回 `Some(InstanceGuard)`，继续正常启动主程序；
/// - 若已有实例在运行（即使最小化隐藏在右下角系统托盘）：通知已有实例立刻弹出并置顶窗口，然后返回 `None` 让本次重复启动静默退出。
pub fn acquire_or_activate_existing() -> Option<InstanceGuard> {
    let info_file = AppConfig::active_instance_file();

    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
        use windows_sys::Win32::System::Threading::CreateMutexW;

        let name: Vec<u16> = "Local\\rbit_downloader_single_instance_v1\0"
            .encode_utf16()
            .collect();
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        let last_err = unsafe { GetLastError() };

        if !handle.is_null() && last_err == ERROR_ALREADY_EXISTS {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(handle);
            }
            activate_existing_with_retry(&info_file);
            return None;
        }

        Some(InstanceGuard {
            info_file,
            mutex_handle: handle as isize,
        })
    }

    #[cfg(not(target_os = "windows"))]
    {
        if signal_instance_file(&info_file) {
            return None;
        }
        Some(InstanceGuard { info_file })
    }
}

/// 主实例创建窗口后调用：绑定本地随机回环端口并写入 `active_instance.json`，接收后续启动的呼出信号
pub fn start_activation_listener(hwnd: Option<isize>, on_activate: Arc<dyn Fn() + Send + Sync>) {
    let info_file = AppConfig::active_instance_file();
    start_activation_listener_at(info_file, hwnd, on_activate);
}

fn start_activation_listener_at(
    info_file: PathBuf,
    hwnd: Option<isize>,
    on_activate: Arc<dyn Fn() + Send + Sync>,
) {
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("绑定单实例唤醒监听端口失败: {e:#}");
            return;
        }
    };
    let port = match listener.local_addr() {
        Ok(a) => a.port(),
        Err(_) => return,
    };

    let info = ActiveInstanceInfo {
        pid: std::process::id(),
        hwnd,
        activate_port: port,
    };
    if let Some(parent) = info_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string(&info) {
        let tmp = info_file.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &info_file);
        }
    }

    let _ = std::thread::Builder::new()
        .name("rbit-activate".to_string())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut sock = stream;
                let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = sock.set_write_timeout(Some(Duration::from_millis(500)));
                let mut buf = [0u8; 32];
                if let Ok(n) = sock.read(&mut buf)
                    && n > 0
                    && buf[..n].starts_with(b"SHOW")
                {
                    on_activate();
                    let _ = sock.write_all(b"OK\n");
                }
            }
        });
}

fn activate_existing_with_retry(info_file: &Path) {
    // 兼容用户极快双击启动两次时，主实例可能正处于建窗前几十毫秒的短暂间隙
    for _ in 0..6 {
        if signal_instance_file(info_file) {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn signal_instance_file(info_file: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(info_file) else {
        return false;
    };
    let Ok(info) = serde_json::from_str::<ActiveInstanceInfo>(&raw) else {
        return false;
    };

    // 将新启动进程的前台激活权限转交给已有实例，避免 Windows 只闪任务栏不置顶
    #[cfg(target_os = "windows")]
    unsafe {
        let _ = windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(info.pid);
    }

    let addr = SocketAddr::from(([127, 0, 0, 1], info.activate_port));
    if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(400)) {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
        if stream.write_all(b"SHOW\n").is_ok() {
            let mut reply = [0u8; 8];
            let _ = stream.read(&mut reply);
            // 额外兜底把原 HWND 提到前台（新进程本身拥有用户点击的前台焦点权限）
            crate::tray::restore_native_window(info.hwnd);
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn test_activation_listener_triggers_callback() {
        let tmp = std::env::temp_dir().join(format!(
            "rbit_activate_test_{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);

        let triggered = Arc::new(AtomicBool::new(false));
        let flag = triggered.clone();
        start_activation_listener_at(
            tmp.clone(),
            None,
            Arc::new(move || {
                flag.store(true, Ordering::SeqCst);
            }),
        );

        assert!(signal_instance_file(&tmp));
        assert!(triggered.load(Ordering::SeqCst));

        let _ = std::fs::remove_file(&tmp);
    }
}
