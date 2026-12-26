#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(feature = "baidu")]
mod baidu;
mod bridge;
mod bt_history;
mod config;
mod engine;
mod format;
mod html_media;
mod http_dl;
mod magnet_boost;
mod single_instance;
mod torrent_search;
mod trackers;
mod tray;
mod ui;
mod video_dl;
mod wechat_channels;

use std::sync::Arc;

use eframe::egui;
use tracing_subscriber::EnvFilter;

use crate::config::AppConfig;
use crate::engine::EngineHandle;
use crate::ui::RbitApp;

fn init_logging() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("rbit=info,librqbit=warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

/// 生成 32x32 现代蓝青渐变圆角下载图标 RGBA 像素（同时复用于窗口标题栏与右下角系统托盘）
pub fn build_app_icon_rgba() -> (Vec<u8>, u32, u32) {
    let size: u32 = 32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let idx = ((y * size + x) * 4) as usize;
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;

            // 圆角矩形蒙版（半径 7px）
            let r = 7.0f32;
            let cx = (fx - 16.0).abs() - (16.0 - r);
            let cy = (fy - 16.0).abs() - (16.0 - r);
            let dist = cx.max(0.0).hypot(cy.max(0.0)) + cx.max(cy).min(0.0) - r;
            if dist > 0.5 {
                continue;
            }
            let alpha = ((0.5 - dist).clamp(0.0, 1.0) * 255.0) as u8;

            // 蓝青渐变背景
            let t = (fx + fy) / 64.0;
            let mut cr = (24.0 + t * 22.0) as u8;
            let mut cg = (112.0 + t * 88.0) as u8;
            let mut cb = (232.0 - t * 38.0) as u8;

            // 白色下载箭头 + 底座横线
            let in_shaft = (13.0..=19.0).contains(&fx) && (6.5..=17.5).contains(&fy);
            let in_head = (15.5..=22.5).contains(&fy) && (fx - 16.0).abs() <= (22.5 - fy) * 1.15;
            let in_bar = (8.5..=23.5).contains(&fx) && (24.0..=26.6).contains(&fy);

            if in_shaft || in_head || in_bar {
                cr = 250;
                cg = 253;
                cb = 255;
            }

            rgba[idx] = cr;
            rgba[idx + 1] = cg;
            rgba[idx + 2] = cb;
            rgba[idx + 3] = alpha;
        }
    }
    (rgba, size, size)
}

fn build_app_icon() -> egui::IconData {
    let (rgba, width, height) = build_app_icon_rgba();
    egui::IconData {
        rgba,
        width,
        height,
    }
}

/// 尝试加载系统自带中文字体作为首选 CJK 回退字体，避免中文种子名/界面显示方块
fn setup_cjk_fonts(ctx: &egui::Context) {
    let candidates: &[&str] = if cfg!(target_os = "windows") {
        &[
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\msyh.ttf",
            r"C:\Windows\Fonts\simhei.ttf",
            r"C:\Windows\Fonts\simsun.ttc",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/STHeiti Medium.ttc",
        ]
    } else {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        ]
    };

    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "system_cjk".to_owned(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "system_cjk".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("system_cjk".to_owned());
            ctx.set_fonts(fonts);
            tracing::info!("已加载系统中文字体: {path}");
            return;
        }
    }
    tracing::warn!("未找到常见系统中文字体，将依赖系统默认字体回退");
}

fn main() -> eframe::Result<()> {
    init_logging();

    // 单实例保护：若后台（包括缩小在托盘中）已有 rbit 运行，直接将其呼出并置顶，本次重复启动立即退出
    let Some(_instance_guard) = single_instance::acquire_or_activate_existing() else {
        return Ok(());
    };

    let config = AppConfig::load_or_default();
    let engine = EngineHandle::start(config.clone()).expect("启动下载引擎失败");

    let title = if AppConfig::is_portable() {
        "rbit — 纯净 Rust 下载器 (BT / HTTP 便携版)"
    } else {
        "rbit — 纯净 Rust 下载器 (BT / HTTP)"
    };

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_icon(Arc::new(build_app_icon()))
            .with_inner_size([1320.0, 800.0])
            .with_min_inner_size([960.0, 580.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };

    eframe::run_native(
        "rbit",
        native_options,
        Box::new(move |cc| {
            setup_cjk_fonts(&cc.egui_ctx);
            engine.set_egui_ctx(cc.egui_ctx.clone());
            Ok(Box::new(RbitApp::new(cc, config, engine)))
        }),
    )
}
