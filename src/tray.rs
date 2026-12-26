use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;
use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::engine::EngineCommand;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    Quit,
}

pub struct TrayController {
    tray_icon: TrayIcon,
    action_tx: UnboundedSender<TrayAction>,
    action_rx: UnboundedReceiver<TrayAction>,
    hwnd: Option<isize>,
    hidden_to_tray: Arc<AtomicBool>,
    force_quit: Arc<AtomicBool>,
    last_tooltip: String,
}

impl TrayController {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        engine_tx: UnboundedSender<EngineCommand>,
    ) -> anyhow::Result<Self> {
        let (rgba, width, height) = crate::build_app_icon_rgba();
        let icon = Icon::from_rgba(rgba, width, height).context("构建系统托盘图标失败")?;

        let menu = Menu::new();
        let show_item = MenuItem::with_id("rbit_tray_show", "显示主窗口", true, None);
        let resume_item = MenuItem::with_id("rbit_tray_resume_all", "全部继续", true, None);
        let pause_item = MenuItem::with_id("rbit_tray_pause_all", "全部暂停", true, None);
        let quit_item = MenuItem::with_id("rbit_tray_quit", "退出 rbit", true, None);

        let show_id = show_item.id().clone();
        let resume_id = resume_item.id().clone();
        let pause_id = pause_item.id().clone();
        let quit_id = quit_item.id().clone();

        menu.append(&show_item).context("添加托盘菜单项失败")?;
        menu.append(&PredefinedMenuItem::separator())
            .context("添加托盘分隔线失败")?;
        menu.append(&resume_item).context("添加托盘菜单项失败")?;
        menu.append(&pause_item).context("添加托盘菜单项失败")?;
        menu.append(&PredefinedMenuItem::separator())
            .context("添加托盘分隔线失败")?;
        menu.append(&quit_item).context("添加托盘菜单项失败")?;

        let initial_tooltip = "rbit — 纯净 Rust 下载器".to_string();
        let tray_icon = TrayIconBuilder::new()
            .with_tooltip(&initial_tooltip)
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .context("创建系统托盘图标失败")?;

        let hwnd = extract_native_hwnd(cc);
        let (action_tx, action_rx) = mpsc::unbounded_channel::<TrayAction>();
        let hidden_to_tray = Arc::new(AtomicBool::new(false));
        let force_quit = Arc::new(AtomicBool::new(false));

        // 左键单击或双击托盘图标：立刻恢复并前置主窗口（即使窗口已隐藏也能绕过暂停渲染唤醒）
        {
            let tx = action_tx.clone();
            let ctx = cc.egui_ctx.clone();
            let hidden = hidden_to_tray.clone();
            TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
                let trigger_show = matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    }
                );
                if trigger_show {
                    hidden.store(false, Ordering::SeqCst);
                    restore_native_window(hwnd);
                    let _ = tx.send(TrayAction::ShowWindow);
                    ctx.request_repaint();
                }
            }));
        }

        // 右键菜单事件：全部继续/暂停直接操作后台引擎，显示/退出立即唤醒主窗口
        {
            let tx = action_tx.clone();
            let ctx = cc.egui_ctx.clone();
            let hidden = hidden_to_tray.clone();
            let quit = force_quit.clone();
            MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
                if event.id == show_id {
                    hidden.store(false, Ordering::SeqCst);
                    restore_native_window(hwnd);
                    let _ = tx.send(TrayAction::ShowWindow);
                    ctx.request_repaint();
                } else if event.id == resume_id {
                    let _ = engine_tx.send(EngineCommand::ResumeAll);
                    ctx.request_repaint();
                } else if event.id == pause_id {
                    let _ = engine_tx.send(EngineCommand::PauseAll);
                    ctx.request_repaint();
                } else if event.id == quit_id {
                    quit.store(true, Ordering::SeqCst);
                    hidden.store(false, Ordering::SeqCst);
                    let _ = tx.send(TrayAction::Quit);
                    post_native_close(hwnd);
                    ctx.request_repaint();
                }
            })));
        }

        Ok(Self {
            tray_icon,
            action_tx,
            action_rx,
            hwnd,
            hidden_to_tray,
            force_quit,
            last_tooltip: initial_tooltip,
        })
    }

    pub fn native_hwnd(&self) -> Option<isize> {
        self.hwnd
    }

    /// 供单实例唤醒监听器调用：与单击托盘图标完全一致地从托盘恢复并置顶主窗口
    pub fn activation_callback(&self, ctx: egui::Context) -> Arc<dyn Fn() + Send + Sync> {
        let tx = self.action_tx.clone();
        let hidden = self.hidden_to_tray.clone();
        let hwnd = self.hwnd;
        Arc::new(move || {
            hidden.store(false, Ordering::SeqCst);
            restore_native_window(hwnd);
            let _ = tx.send(TrayAction::ShowWindow);
            ctx.request_repaint();
        })
    }

    pub fn hide_to_tray(&self, ctx: &egui::Context) {
        self.hidden_to_tray.store(true, Ordering::SeqCst);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    pub fn show_window(&self, ctx: &egui::Context) {
        self.hidden_to_tray.store(false, Ordering::SeqCst);
        restore_native_window(self.hwnd);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden_to_tray.load(Ordering::SeqCst)
    }

    pub fn should_force_quit(&self) -> bool {
        self.force_quit.load(Ordering::SeqCst)
    }

    pub fn drain_actions(&mut self) -> Vec<TrayAction> {
        let mut out = Vec::new();
        while let Ok(act) = self.action_rx.try_recv() {
            out.push(act);
        }
        out
    }

    pub fn update_tooltip(&mut self, text: &str) {
        if self.last_tooltip != text {
            let _ = self.tray_icon.set_tooltip(Some(text));
            self.last_tooltip = text.to_string();
        }
    }
}

pub fn extract_native_hwnd(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    #[cfg(target_os = "windows")]
    {
        if let Ok(wh) = cc.window_handle()
            && let RawWindowHandle::Win32(h) = wh.as_raw()
        {
            return Some(h.hwnd.get());
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = cc;
    None
}

pub fn restore_native_window(hwnd: Option<isize>) {
    #[cfg(target_os = "windows")]
    if let Some(raw) = hwnd {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
        };
        let handle = raw as HWND;
        unsafe {
            ShowWindow(handle, SW_SHOW);
            if IsIconic(handle) != 0 {
                ShowWindow(handle, SW_RESTORE);
            }
            SetForegroundWindow(handle);
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = hwnd;
}

fn post_native_close(hwnd: Option<isize>) {
    #[cfg(target_os = "windows")]
    if let Some(raw) = hwnd {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        let handle = raw as HWND;
        unsafe {
            PostMessageW(handle, WM_CLOSE, 0, 0);
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = hwnd;
}
