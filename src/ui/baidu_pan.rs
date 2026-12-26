//! 百度网盘视图与分享链接转存弹窗（复用 RBIT 主题与组件）

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use eframe::egui::{
    self, Align, Color32, CornerRadius, Key, Layout, Margin, RichText, Sense, Stroke,
    TextureHandle, Ui, Vec2,
};
use egui_extras::{Column, TableBuilder};

use super::{
    ThemePalette, modal_card_frame, open_extension_folder, open_url_in_browser, render_progress_bar,
};
use crate::baidu::model::{
    FileKind, RemoteEntry, SortField, breadcrumb_segments, format_timestamp, parent_remote_path,
};
use crate::baidu::{BaiduCommand, BaiduViewState};
use crate::config::AppConfig;
use crate::engine::{EngineCommand, EngineHandle, EngineSnapshot};
use crate::format::format_bytes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginTab {
    Extension,
    QrCode,
    Manual,
}

pub(super) struct BaiduPanUi {
    login_tab: LoginTab,
    manual_cookie_input: String,
    qr_texture: Option<(u64, TextureHandle)>,
    history_back: Vec<String>,
    selected_paths: HashSet<String>,
    search_input: String,
    local_filter: String,

    // 分享弹窗本地编辑状态
    share_open_local: bool,
    last_share_seq: u64,
    share_link_input: String,
    share_pwd_input: String,
    share_dest_dir: String,
    share_selected_ids: HashSet<u64>,
}

impl BaiduPanUi {
    pub fn new(default_transfer_dir: String) -> Self {
        Self {
            login_tab: LoginTab::Extension,
            manual_cookie_input: String::new(),
            qr_texture: None,
            history_back: Vec::new(),
            selected_paths: HashSet::new(),
            search_input: String::new(),
            local_filter: String::new(),
            share_open_local: false,
            last_share_seq: 0,
            share_link_input: String::new(),
            share_pwd_input: String::new(),
            share_dest_dir: default_transfer_dir,
            share_selected_ids: HashSet::new(),
        }
    }

    pub fn open_share_modal(&mut self, default_transfer_dir: &str) {
        self.share_open_local = true;
        if self.share_dest_dir.trim().is_empty() {
            self.share_dest_dir = default_transfer_dir.to_string();
        }
    }

    pub fn update_default_transfer_dir(&mut self, dir: &str) {
        self.share_dest_dir = dir.to_string();
    }

    pub fn is_modal_open(&self, state: &Arc<RwLock<BaiduViewState>>) -> bool {
        self.share_open_local || state.read().is_ok_and(|g| g.share.open)
    }

    /// 渲染主内容区（未登录显示登录页，已登录显示网盘文件浏览器）
    pub fn render_main(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        engine: &EngineHandle,
        snap: &EngineSnapshot,
        config: &AppConfig,
        pal: &ThemePalette,
    ) {
        let state_arc = engine.baidu_state();
        let state = state_arc.read().map(|g| g.clone()).unwrap_or_default();

        if state.account.is_none() {
            self.render_login_view(ui, ctx, engine, snap, &state, pal);
        } else {
            self.render_browser_view(ui, ctx, engine, config, &state, pal);
        }
    }

    fn render_login_view(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        engine: &EngineHandle,
        snap: &EngineSnapshot,
        state: &BaiduViewState,
        pal: &ThemePalette,
    ) {
        // 同步二维码纹理（仅当新图片到达时解码一次）
        if let Some(bytes) = &state.qr_image_bytes {
            let need_upload = self
                .qr_texture
                .as_ref()
                .is_none_or(|(seq, _)| *seq != state.qr_image_seq);
            if need_upload && let Ok(img) = image::load_from_memory(bytes) {
                let rgba = img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                let color_img = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                let tex = ctx.load_texture(
                    "rbit_baidu_qr",
                    color_img,
                    egui::TextureOptions::NEAREST,
                );
                self.qr_texture = Some((state.qr_image_seq, tex));
            }
        } else {
            self.qr_texture = None;
        }

        egui::ScrollArea::vertical()
            .id_salt("rbit_baidu_login_scroll")
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(28.0);
                    ui.label(
                        RichText::new("百度网盘 · 清流集成版")
                            .size(22.0)
                            .strong()
                            .color(pal.text_primary),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(
                            "网盘浏览、分享链接转存与 RBIT 多线程断点续传共用同一任务列表（凭证经 Windows DPAPI 加密保存）",
                        )
                        .color(pal.text_muted),
                    );
                    ui.add_space(20.0);
                });

                let card_w = 600.0_f32.min(ui.available_width() - 32.0);
                ui.vertical_centered(|ui| {
                    egui::Frame::NONE
                        .fill(pal.surface_card)
                        .stroke(Stroke::new(1.0, pal.border_subtle))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::same(22))
                        .show(ui, |ui| {
                            ui.set_width(card_w);

                            let prev = self.login_tab;
                            ui.horizontal(|ui| {
                                ui.selectable_value(
                                    &mut self.login_tab,
                                    LoginTab::Extension,
                                    "浏览器扩展自动同步（推荐）",
                                );
                                ui.selectable_value(
                                    &mut self.login_tab,
                                    LoginTab::QrCode,
                                    "手机扫码登录",
                                );
                                ui.selectable_value(
                                    &mut self.login_tab,
                                    LoginTab::Manual,
                                    "手动粘贴 Cookie",
                                );
                            });

                            if prev != self.login_tab {
                                if self.login_tab == LoginTab::QrCode {
                                    engine.send(EngineCommand::Baidu(BaiduCommand::StartQrLogin));
                                } else if prev == LoginTab::QrCode {
                                    engine.send(EngineCommand::Baidu(BaiduCommand::CancelQrLogin));
                                }
                            }

                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(12.0);

                            match self.login_tab {
                                LoginTab::Extension => {
                                    let bridge_ok = snap.global.bridge_addr.is_some();
                                    ui.horizontal(|ui| {
                                        let (dot_col, txt) = if bridge_ok {
                                            (
                                                pal.green,
                                                format!(
                                                    "● 本地桥接在线（{}）",
                                                    snap.global
                                                        .bridge_addr
                                                        .as_deref()
                                                        .unwrap_or("")
                                                ),
                                            )
                                        } else {
                                            (pal.red, "● 本地桥接未开启，请在设置中启用".to_string())
                                        };
                                        ui.colored_label(dot_col, RichText::new(txt).strong());
                                        if state.extension_synced {
                                            ui.colored_label(
                                                pal.teal,
                                                RichText::new("  ·  已检测到扩展同步").small(),
                                            );
                                        }
                                    });
                                    ui.add_space(10.0);
                                    ui.label(
                                        RichText::new(
                                            "1. 在 Chrome / Edge 中加载清流浏览器扩展（v0.3.0+）；\n2. 在浏览器打开并登录 pan.baidu.com，扩展会自动把登录态同步给清流下载；\n3. 之后在任意百度网盘分享页点击右下角「用清流下载」即可一键转存并下载。",
                                        )
                                        .color(pal.text_muted),
                                    );
                                    ui.add_space(14.0);
                                    ui.horizontal(|ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new("打开百度网盘网页版 ↗")
                                                        .strong()
                                                        .color(Color32::WHITE),
                                                )
                                                .fill(pal.primary_btn_bg)
                                                .stroke(Stroke::NONE)
                                                .corner_radius(CornerRadius::same(6))
                                                .min_size(Vec2::new(160.0, 32.0)),
                                            )
                                            .clicked()
                                        {
                                            open_url_in_browser("https://pan.baidu.com/");
                                        }
                                        if ui
                                            .add(
                                                egui::Button::new("打开扩展目录")
                                                    .corner_radius(CornerRadius::same(6))
                                                    .min_size(Vec2::new(112.0, 32.0)),
                                            )
                                            .clicked()
                                        {
                                            open_extension_folder();
                                        }
                                    });
                                }
                                LoginTab::QrCode => {
                                    ui.vertical_centered(|ui| {
                                        egui::Frame::NONE
                                            .fill(Color32::WHITE)
                                            .stroke(Stroke::new(1.0, pal.border_subtle))
                                            .corner_radius(CornerRadius::same(10))
                                            .inner_margin(Margin::same(10))
                                            .show(ui, |ui| {
                                                ui.set_min_size(Vec2::splat(186.0));
                                                if let Some((_, tex)) = &self.qr_texture {
                                                    ui.add(
                                                        egui::Image::new(tex)
                                                            .fit_to_exact_size(Vec2::splat(186.0)),
                                                    );
                                                } else if state.qr_loading {
                                                    ui.add_space(74.0);
                                                    ui.spinner();
                                                } else {
                                                    ui.add_space(74.0);
                                                    ui.label(
                                                        RichText::new("点击下方刷新二维码")
                                                            .color(Color32::DARK_GRAY),
                                                    );
                                                }
                                            });
                                        ui.add_space(10.0);
                                        let col = if state.qr_expired {
                                            pal.red
                                        } else {
                                            pal.text_primary
                                        };
                                        ui.colored_label(col, &state.qr_status);
                                        ui.add_space(8.0);
                                        if ui
                                            .add_enabled(
                                                !state.qr_loading && !state.logging_in,
                                                egui::Button::new("刷新二维码")
                                                    .min_size(Vec2::new(110.0, 30.0)),
                                            )
                                            .clicked()
                                        {
                                            engine.send(EngineCommand::Baidu(
                                                BaiduCommand::StartQrLogin,
                                            ));
                                        }
                                    });
                                }
                                LoginTab::Manual => {
                                    ui.label(
                                        RichText::new(
                                            "支持整段 Cookie、F12 右键「复制为 cURL」或裸 BDUSS：",
                                        )
                                        .color(pal.text_muted),
                                    );
                                    ui.add_space(6.0);
                                    ui.add(
                                        egui::TextEdit::multiline(&mut self.manual_cookie_input)
                                            .desired_rows(4)
                                            .desired_width(f32::INFINITY)
                                            .hint_text(
                                                "例如：BAIDUID=...; BDUSS=...; STOKEN=... 或整段 curl 命令",
                                            ),
                                    );
                                    ui.add_space(10.0);
                                    ui.horizontal(|ui| {
                                        if ui
                                            .add_enabled(
                                                !state.logging_in,
                                                egui::Button::new(
                                                    RichText::new("验证并登录")
                                                        .strong()
                                                        .color(Color32::WHITE),
                                                )
                                                .fill(pal.primary_btn_bg)
                                                .stroke(Stroke::NONE)
                                                .corner_radius(CornerRadius::same(6))
                                                .min_size(Vec2::new(116.0, 32.0)),
                                            )
                                            .clicked()
                                        {
                                            engine.send(EngineCommand::Baidu(
                                                BaiduCommand::LoginManual {
                                                    cookie_text: self.manual_cookie_input.clone(),
                                                },
                                            ));
                                        }
                                        if state.logging_in {
                                            ui.spinner();
                                            ui.label("正在验证...");
                                        }
                                    });
                                }
                            }

                            if let Some(err) = &state.auth_error {
                                ui.add_space(10.0);
                                ui.colored_label(pal.red, err);
                            }
                        });
                });
            });
    }

    fn render_browser_view(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        engine: &EngineHandle,
        config: &AppConfig,
        state: &BaiduViewState,
        pal: &ThemePalette,
    ) {
        let Some(acc) = &state.account else { return };

        // 1. 顶部账号与容量条
        egui::Frame::NONE
            .fill(pal.surface_card)
            .stroke(Stroke::new(1.0, pal.border_subtle))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&acc.username)
                            .strong()
                            .size(14.5)
                            .color(pal.text_primary),
                    );
                    let vip_col = if acc.vip_type >= 2 {
                        pal.orange
                    } else if acc.vip_type == 1 {
                        pal.blue
                    } else {
                        pal.text_muted
                    };
                    render_micro_pill(ui, acc.vip_label(), vip_col);
                    if let Some(src) = state.session_source {
                        ui.label(RichText::new(src.label()).small().color(pal.text_muted));
                    }

                    if state.quota.total > 0 {
                        ui.separator();
                        let ratio = state.quota.ratio();
                        let bar_col = if ratio > 0.95 {
                            pal.red
                        } else if ratio > 0.80 {
                            pal.orange
                        } else {
                            pal.teal
                        };
                        let quota_label = format!(
                            "{} / {}",
                            format_bytes(state.quota.used),
                            format_bytes(state.quota.total)
                        );
                        ui.allocate_ui(Vec2::new(190.0, 20.0), |ui| {
                            render_progress_bar(ui, ratio, &quota_label, bar_col, pal);
                        });
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .button(RichText::new("退出账号").color(pal.red))
                            .clicked()
                        {
                            self.selected_paths.clear();
                            self.history_back.clear();
                            engine.send(EngineCommand::Baidu(BaiduCommand::Logout));
                        }
                        if ui.button("刷新").clicked() {
                            engine.send(EngineCommand::Baidu(BaiduCommand::RefreshAccount));
                            engine.send(EngineCommand::Baidu(BaiduCommand::ListDir {
                                dir: state.current_dir.clone(),
                                sort: state.sort_field,
                                desc: state.sort_desc,
                            }));
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("＋ 分享链接转存")
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(pal.primary_btn_bg)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(6)),
                            )
                            .clicked()
                        {
                            self.open_share_modal(&config.baidu_transfer_dir);
                        }
                    });
                });
            });

        ui.add_space(8.0);

        // 2. 面包屑导航与云端搜索条
        ui.horizontal(|ui| {
            let can_back = !self.history_back.is_empty();
            if ui
                .add_enabled(can_back, egui::Button::new("← 后退"))
                .clicked()
                && let Some(prev) = self.history_back.pop()
            {
                self.selected_paths.clear();
                self.local_filter.clear();
                engine.send(EngineCommand::Baidu(BaiduCommand::ListDir {
                    dir: prev,
                    sort: state.sort_field,
                    desc: state.sort_desc,
                }));
            }

            let can_up = state.current_dir != "/";
            if ui.add_enabled(can_up, egui::Button::new("↑ 上级")).clicked() {
                let parent = parent_remote_path(&state.current_dir);
                self.push_history(&state.current_dir);
                self.selected_paths.clear();
                self.local_filter.clear();
                engine.send(EngineCommand::Baidu(BaiduCommand::ListDir {
                    dir: parent,
                    sort: state.sort_field,
                    desc: state.sort_desc,
                }));
            }

            ui.separator();

            let crumbs = breadcrumb_segments(&state.current_dir);
            let mut jump_to: Option<String> = None;
            egui::ScrollArea::horizontal()
                .id_salt("rbit_baidu_crumb_scroll")
                .max_width((ui.available_width() - 360.0).max(140.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (idx, (label, path)) in crumbs.iter().enumerate() {
                            if idx > 0 {
                                ui.label(RichText::new("›").color(pal.text_muted));
                            }
                            let is_last = idx + 1 == crumbs.len() && !state.is_search_view;
                            let rt = if is_last {
                                RichText::new(label).strong().color(pal.text_primary)
                            } else {
                                RichText::new(label).color(pal.text_muted)
                            };
                            if ui
                                .selectable_label(false, rt)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                jump_to = Some(path.clone());
                            }
                        }
                        if state.is_search_view {
                            ui.label(RichText::new("›").color(pal.text_muted));
                            render_micro_pill(
                                ui,
                                &format!("搜索: {}", state.search_keyword),
                                pal.blue,
                            );
                        }
                    });
                });
            if let Some(dir) = jump_to {
                self.push_history(&state.current_dir);
                self.selected_paths.clear();
                self.local_filter.clear();
                engine.send(EngineCommand::Baidu(BaiduCommand::ListDir {
                    dir,
                    sort: state.sort_field,
                    desc: state.sort_desc,
                }));
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if state.is_search_view && ui.button("返回目录").clicked() {
                    self.search_input.clear();
                    engine.send(EngineCommand::Baidu(BaiduCommand::ListDir {
                        dir: state.current_dir.clone(),
                        sort: state.sort_field,
                        desc: state.sort_desc,
                    }));
                }
                if ui.button("搜索").clicked() {
                    engine.send(EngineCommand::Baidu(BaiduCommand::Search {
                        keyword: self.search_input.clone(),
                        dir: state.current_dir.clone(),
                    }));
                }
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.search_input)
                        .desired_width(160.0)
                        .hint_text("云端递归搜索..."),
                );
                if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    engine.send(EngineCommand::Baidu(BaiduCommand::Search {
                        keyword: self.search_input.clone(),
                        dir: state.current_dir.clone(),
                    }));
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.local_filter)
                        .desired_width(120.0)
                        .hint_text("当前过滤..."),
                );
            });
        });

        // 3. 选中多项时的批量下载条
        let sel_count = self.selected_paths.len();
        if sel_count > 0 {
            ui.add_space(6.0);
            egui::Frame::NONE
                .fill(pal.nav_active_bg)
                .stroke(Stroke::new(1.0, pal.blue.gamma_multiply(0.5)))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(Margin::symmetric(10, 5))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.colored_label(
                            pal.blue,
                            RichText::new(format!("已选中 {sel_count} 项")).strong(),
                        );
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("下载选中（走 RBIT 引擎）")
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(pal.primary_btn_bg)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(6)),
                            )
                            .clicked()
                        {
                            let picked = self.selected_entries(&state.entries);
                            engine.send(EngineCommand::Baidu(BaiduCommand::Download {
                                entries: picked,
                                local_dir: None,
                            }));
                            self.selected_paths.clear();
                        }
                        if ui.button("下载到指定目录...").clicked()
                            && let Some(dir) = rfd::FileDialog::new()
                                .set_directory(&config.download_dir)
                                .pick_folder()
                        {
                            let picked = self.selected_entries(&state.entries);
                            engine.send(EngineCommand::Baidu(BaiduCommand::Download {
                                entries: picked,
                                local_dir: Some(dir),
                            }));
                            self.selected_paths.clear();
                        }
                        if ui.small_button("取消选择").clicked() {
                            self.selected_paths.clear();
                        }
                    });
                });
        }

        ui.add_space(6.0);

        // 4. 文件列表（禁用表格文本选中，整格小手指针）
        let filter_lc = self.local_filter.trim().to_lowercase();
        let visible_indices: Vec<usize> = state
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| filter_lc.is_empty() || e.name.to_lowercase().contains(&filter_lc))
            .map(|(i, _)| i)
            .collect();

        if state.loading_dir && state.entries.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("正在加载网盘目录...");
                });
            });
            return;
        }

        if let Some(err) = &state.dir_error
            && state.entries.is_empty()
        {
            ui.centered_and_justified(|ui| {
                ui.colored_label(pal.red, err);
            });
            return;
        }

        if visible_indices.is_empty() {
            ui.centered_and_justified(|ui| {
                let msg = if state.entries.is_empty() {
                    "当前目录为空"
                } else {
                    "没有匹配过滤条件的文件"
                };
                ui.label(RichText::new(msg).color(pal.text_muted));
            });
            return;
        }

        let all_selected = !visible_indices.is_empty()
            && visible_indices
                .iter()
                .all(|&i| self.selected_paths.contains(&state.entries[i].path));

        let mut open_dir: Option<String> = None;
        let mut download_one: Option<(RemoteEntry, Option<PathBuf>)> = None;
        let mut copy_path: Option<String> = None;
        let mut sort_clicked: Option<SortField> = None;

        ui.scope(|ui| {
            ui.style_mut().interaction.selectable_labels = false;

            TableBuilder::new(ui)
                .id_salt("rbit_baidu_file_table")
                .striped(true)
                .resizable(true)
                .cell_layout(Layout::left_to_right(Align::Center))
                .column(Column::exact(30.0))
                .column(Column::remainder().at_least(260.0))
                .column(Column::initial(105.0).at_least(80.0))
                .column(Column::initial(150.0).at_least(120.0))
                .column(Column::exact(96.0))
                .header(30.0, |mut header| {
                    header.col(|ui| {
                        let mut chk = all_selected;
                        if ui.checkbox(&mut chk, "").changed() {
                            if chk {
                                for &idx in &visible_indices {
                                    self.selected_paths.insert(state.entries[idx].path.clone());
                                }
                            } else {
                                for &idx in &visible_indices {
                                    self.selected_paths.remove(&state.entries[idx].path);
                                }
                            }
                        }
                    });
                    for (field, label) in [
                        (SortField::Name, "名称"),
                        (SortField::Size, "大小"),
                        (SortField::Time, "修改时间"),
                    ] {
                        header.col(|ui| {
                            let arrow = sort_arrow(state.sort_field, field, state.sort_desc);
                            if ui
                                .selectable_label(
                                    false,
                                    RichText::new(format!("{label}{arrow}"))
                                        .small()
                                        .strong()
                                        .color(pal.text_muted),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                sort_clicked = Some(field);
                            }
                        });
                    }
                    header.col(|ui| {
                        ui.label(RichText::new("操作").small().strong().color(pal.text_muted));
                    });
                })
                .body(|body| {
                    body.rows(34.0, visible_indices.len(), |mut row| {
                        let entry = &state.entries[visible_indices[row.index()]];
                        let is_selected = self.selected_paths.contains(&entry.path);
                        let kind = entry.kind();
                        row.set_selected(is_selected);

                        row.col(|ui| {
                            let mut chk = is_selected;
                            if ui.checkbox(&mut chk, "").changed() {
                                if chk {
                                    self.selected_paths.insert(entry.path.clone());
                                } else {
                                    self.selected_paths.remove(&entry.path);
                                }
                            }
                        });

                        row.col(|ui| {
                            let cell_rect = ui.available_rect_before_wrap();
                            let cell_resp = ui
                                .interact(
                                    cell_rect,
                                    ui.scope_id().with(("bd_row", &entry.path)),
                                    Sense::click(),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand);

                            if cell_resp.hovered() {
                                ui.painter().rect_filled(
                                    cell_rect,
                                    CornerRadius::same(6),
                                    pal.nav_hover_bg,
                                );
                            }

                            render_micro_pill(ui, kind.label(), kind_color(kind, pal));
                            ui.add_space(4.0);

                            let display_name = if state.is_search_view {
                                &entry.path
                            } else {
                                &entry.name
                            };
                            let color = if cell_resp.hovered() {
                                pal.blue
                            } else {
                                pal.text_primary
                            };
                            let mut rt = RichText::new(display_name).color(color);
                            if entry.is_dir {
                                rt = rt.strong();
                            }
                            ui.add(egui::Label::new(rt).truncate().selectable(false));

                            if cell_resp.double_clicked() {
                                if entry.is_dir {
                                    open_dir = Some(entry.path.clone());
                                } else {
                                    download_one = Some((entry.clone(), None));
                                }
                            } else if cell_resp.clicked() {
                                if entry.is_dir && ui.input(|i| !i.modifiers.ctrl) {
                                    open_dir = Some(entry.path.clone());
                                } else if is_selected {
                                    self.selected_paths.remove(&entry.path);
                                } else {
                                    self.selected_paths.insert(entry.path.clone());
                                }
                            }

                            cell_resp.context_menu(|ui| {
                                if entry.is_dir {
                                    if ui.button("打开目录").clicked() {
                                        open_dir = Some(entry.path.clone());
                                        ui.close();
                                    }
                                    if ui.button("下载整个目录").clicked() {
                                        download_one = Some((entry.clone(), None));
                                        ui.close();
                                    }
                                } else if ui.button("下载（走 RBIT 引擎）").clicked() {
                                    download_one = Some((entry.clone(), None));
                                    ui.close();
                                }
                                if ui.button("下载到指定目录...").clicked() {
                                    if let Some(dir) = rfd::FileDialog::new()
                                        .set_directory(&config.download_dir)
                                        .pick_folder()
                                    {
                                        download_one = Some((entry.clone(), Some(dir)));
                                    }
                                    ui.close();
                                }
                                ui.separator();
                                if ui.button("复制云端路径").clicked() {
                                    copy_path = Some(entry.path.clone());
                                    ui.close();
                                }
                            });
                        });

                        row.col(|ui| {
                            let sz = if entry.is_dir {
                                "—".to_string()
                            } else {
                                format_bytes(entry.size)
                            };
                            ui.label(RichText::new(sz).color(pal.text_muted));
                        });

                        row.col(|ui| {
                            ui.label(
                                RichText::new(format_timestamp(entry.mtime))
                                    .color(pal.text_muted),
                            );
                        });

                        row.col(|ui| {
                            if ui.small_button("下载").clicked() {
                                download_one = Some((entry.clone(), None));
                            }
                        });
                    });
                });
        });

        if let Some(field) = sort_clicked {
            let desc = if state.sort_field == field {
                !state.sort_desc
            } else {
                matches!(field, SortField::Time | SortField::Size)
            };
            engine.send(EngineCommand::Baidu(BaiduCommand::ListDir {
                dir: state.current_dir.clone(),
                sort: field,
                desc,
            }));
        }
        if let Some(dir) = open_dir {
            self.push_history(&state.current_dir);
            self.selected_paths.clear();
            self.local_filter.clear();
            engine.send(EngineCommand::Baidu(BaiduCommand::ListDir {
                dir,
                sort: state.sort_field,
                desc: state.sort_desc,
            }));
        }
        if let Some((entry, local_dir)) = download_one {
            engine.send(EngineCommand::Baidu(BaiduCommand::Download {
                entries: vec![entry],
                local_dir,
            }));
        }
        if let Some(path) = copy_path {
            ctx.copy_text(path.clone());
            engine.send(EngineCommand::Notify {
                is_error: false,
                text: format!("已复制云端路径：{path}"),
            });
        }
    }

    /// 分享链接转存下载弹窗（全局渲染：无论在任务页还是网盘页，扩展或添加链接都能直接唤起）
    pub fn render_share_dialog(
        &mut self,
        ctx: &egui::Context,
        engine: &EngineHandle,
        config: &AppConfig,
        pal: &ThemePalette,
    ) {
        let state = engine
            .baidu_state()
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();

        // 若后台收到扩展/添加链接的新分享请求，自动同步输入框并打开弹窗
        if state.share.request_seq != self.last_share_seq {
            self.last_share_seq = state.share.request_seq;
            self.share_link_input = state.share.link_input.clone();
            self.share_pwd_input = state.share.pwd_input.clone();
            self.share_selected_ids.clear();
            if self.share_dest_dir.trim().is_empty() {
                self.share_dest_dir = config.baidu_transfer_dir.clone();
            }
            if state.share.open {
                self.share_open_local = true;
            }
        }

        if !self.share_open_local && !state.share.open {
            return;
        }

        let mut open = true;
        let mut close_clicked = false;
        let mut parse_clicked = false;
        let mut enter_dir: Option<Option<String>> = None;
        let mut transfer_action: Option<(bool, Option<PathBuf>)> = None;

        let logged_in = state.account.is_some();

        egui::Window::new("百度网盘分享链接 · 转存并下载")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(680.0)
            .frame(modal_card_frame(pal))
            .show(ctx, |ui| {
                // 链接与提取码输入
                ui.horizontal(|ui| {
                    ui.label("分享链接：");
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.share_link_input)
                            .desired_width(350.0)
                            .hint_text("粘贴 https://pan.baidu.com/s/... 或整段含提取码的分享文本"),
                    );
                    ui.label("提取码：");
                    let pwd_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.share_pwd_input)
                            .desired_width(64.0)
                            .hint_text("选填"),
                    );
                    if ui
                        .add_enabled(
                            !state.share.loading && !state.share.transferring,
                            egui::Button::new("解析链接"),
                        )
                        .clicked()
                        || ((resp.lost_focus() || pwd_resp.lost_focus())
                            && ui.input(|i| i.key_pressed(Key::Enter)))
                    {
                        parse_clicked = true;
                    }
                });

                if !logged_in {
                    ui.add_space(6.0);
                    ui.colored_label(
                        pal.amber,
                        "提示：当前尚未登录百度网盘账号（可先预览文件，转存需先在「百度网盘」页登录）",
                    );
                }

                if let Some(err) = &state.share.error {
                    ui.add_space(6.0);
                    ui.colored_label(pal.red, err);
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                // 分享目录标题与返回上级
                if let Some(sess) = &state.share.session {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("分享内容：{}", sess.title))
                                .strong()
                                .color(pal.text_primary),
                        );
                        if state.share.current_dir.is_some() {
                            if ui.small_button("← 返回上一级").clicked() {
                                let prev = if state.share.dir_stack.len() >= 2 {
                                    Some(
                                        state.share.dir_stack[state.share.dir_stack.len() - 2]
                                            .clone(),
                                    )
                                } else {
                                    None
                                };
                                enter_dir = Some(prev);
                            }
                            if ui.small_button("回到根目录").clicked() {
                                enter_dir = Some(None);
                            }
                        }
                        if state.share.loading {
                            ui.spinner();
                        }
                    });
                    ui.add_space(6.0);
                }

                // 文件勾选列表
                if state.share.loading && state.share.entries.is_empty() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("正在解析分享文件列表...");
                    });
                } else if !state.share.entries.is_empty() {
                    let all_ids: Vec<u64> = state.share.entries.iter().map(|e| e.fs_id).collect();
                    let all_checked = !all_ids.is_empty()
                        && all_ids.iter().all(|id| self.share_selected_ids.contains(id));

                    ui.scope(|ui| {
                        ui.style_mut().interaction.selectable_labels = false;
                        TableBuilder::new(ui)
                            .id_salt("rbit_baidu_share_table")
                            .striped(true)
                            .max_scroll_height(260.0)
                            .cell_layout(Layout::left_to_right(Align::Center))
                            .column(Column::exact(30.0))
                            .column(Column::remainder().at_least(260.0))
                            .column(Column::exact(96.0))
                            .header(26.0, |mut h| {
                                h.col(|ui| {
                                    let mut chk = all_checked;
                                    if ui.checkbox(&mut chk, "").changed() {
                                        if chk {
                                            for id in &all_ids {
                                                self.share_selected_ids.insert(*id);
                                            }
                                        } else {
                                            self.share_selected_ids.clear();
                                        }
                                    }
                                });
                                h.col(|ui| {
                                    ui.label(
                                        RichText::new("文件名（双击目录可进入查看）")
                                            .small()
                                            .strong()
                                            .color(pal.text_muted),
                                    );
                                });
                                h.col(|ui| {
                                    ui.label(
                                        RichText::new("大小")
                                            .small()
                                            .strong()
                                            .color(pal.text_muted),
                                    );
                                });
                            })
                            .body(|body| {
                                body.rows(30.0, state.share.entries.len(), |mut row| {
                                    let entry = &state.share.entries[row.index()];
                                    let checked = self.share_selected_ids.contains(&entry.fs_id);
                                    row.set_selected(checked);
                                    row.col(|ui| {
                                        let mut c = checked;
                                        if ui.checkbox(&mut c, "").changed() {
                                            if c {
                                                self.share_selected_ids.insert(entry.fs_id);
                                            } else {
                                                self.share_selected_ids.remove(&entry.fs_id);
                                            }
                                        }
                                    });
                                    row.col(|ui| {
                                        let rect = ui.available_rect_before_wrap();
                                        let resp = ui
                                            .interact(
                                                rect,
                                                ui.scope_id().with(("sh_row", entry.fs_id)),
                                                Sense::click(),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                                        render_micro_pill(
                                            ui,
                                            entry.kind().label(),
                                            kind_color(entry.kind(), pal),
                                        );
                                        ui.add_space(4.0);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&entry.name)
                                                    .color(pal.text_primary),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        );
                                        if resp.double_clicked() && entry.is_dir {
                                            enter_dir = Some(Some(entry.path.clone()));
                                        } else if resp.clicked() {
                                            if checked {
                                                self.share_selected_ids.remove(&entry.fs_id);
                                            } else {
                                                self.share_selected_ids.insert(entry.fs_id);
                                            }
                                        }
                                    });
                                    row.col(|ui| {
                                        let sz = if entry.is_dir {
                                            "—".to_string()
                                        } else {
                                            format_bytes(entry.size)
                                        };
                                        ui.label(RichText::new(sz).color(pal.text_muted));
                                    });
                                });
                            });
                    });
                } else {
                    ui.label(
                        RichText::new("粘贴分享链接并点击「解析链接」后即可选择文件转存并下载")
                            .color(pal.text_muted),
                    );
                }

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);

                // 目标云端目录与操作按钮
                ui.horizontal(|ui| {
                    ui.label("转存到我的网盘目录：");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.share_dest_dir)
                            .desired_width(240.0)
                            .hint_text("/清流转存"),
                    );
                    if state.share.transferring {
                        ui.spinner();
                        ui.label("正在转存...");
                    }
                });

                ui.add_space(10.0);
                let has_entries = !state.share.entries.is_empty();
                let can_transfer = logged_in && has_entries && !state.share.transferring;
                let selected_label = if self.share_selected_ids.is_empty() {
                    format!("全部 {} 项", state.share.entries.len())
                } else {
                    format!("已选 {} 项", self.share_selected_ids.len())
                };

                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            can_transfer,
                            egui::Button::new(
                                RichText::new(format!("转存并下载（{selected_label}）"))
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(pal.primary_btn_bg)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(6))
                            .min_size(Vec2::new(170.0, 32.0)),
                        )
                        .clicked()
                    {
                        transfer_action = Some((true, None));
                    }
                    if ui
                        .add_enabled(can_transfer, egui::Button::new("转存并下载到..."))
                        .clicked()
                        && let Some(dir) = rfd::FileDialog::new()
                            .set_directory(&config.download_dir)
                            .pick_folder()
                    {
                        transfer_action = Some((true, Some(dir)));
                    }
                    if ui
                        .add_enabled(can_transfer, egui::Button::new("仅转存到网盘"))
                        .clicked()
                    {
                        transfer_action = Some((false, None));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("关闭").clicked() {
                            close_clicked = true;
                        }
                    });
                });
            });

        if !open || close_clicked {
            self.share_open_local = false;
            engine.send(EngineCommand::Baidu(BaiduCommand::ShareClose));
            return;
        }
        if parse_clicked {
            self.share_selected_ids.clear();
            let pwd = self.share_pwd_input.trim().to_string();
            engine.send(EngineCommand::Baidu(BaiduCommand::ShareOpen {
                text: self.share_link_input.clone(),
                pwd: (!pwd.is_empty()).then_some(pwd),
                bdclnd: None,
                activate_window: false,
            }));
        }
        if let Some(dir) = enter_dir {
            self.share_selected_ids.clear();
            engine.send(EngineCommand::Baidu(BaiduCommand::ShareListDir { dir }));
        }
        if let Some((then_download, local_dir)) = transfer_action {
            let picked: Vec<RemoteEntry> = if self.share_selected_ids.is_empty() {
                state.share.entries.clone()
            } else {
                state
                    .share
                    .entries
                    .iter()
                    .filter(|e| self.share_selected_ids.contains(&e.fs_id))
                    .cloned()
                    .collect()
            };
            let fs_ids: Vec<u64> = picked.iter().map(|e| e.fs_id).collect();
            let dest = if self.share_dest_dir.trim().is_empty() {
                config.baidu_transfer_dir.clone()
            } else {
                self.share_dest_dir.clone()
            };
            engine.send(EngineCommand::Baidu(BaiduCommand::ShareTransfer {
                fs_ids,
                selected_entries: picked,
                dest_dir: dest,
                then_download,
                local_dir,
            }));
            self.share_open_local = false;
        }
    }

    fn push_history(&mut self, dir: &str) {
        if self.history_back.last().map(String::as_str) != Some(dir) {
            self.history_back.push(dir.to_string());
            if self.history_back.len() > 50 {
                self.history_back.remove(0);
            }
        }
    }

    fn selected_entries(&self, all: &[RemoteEntry]) -> Vec<RemoteEntry> {
        all.iter()
            .filter(|e| self.selected_paths.contains(&e.path))
            .cloned()
            .collect()
    }
}

fn sort_arrow(active: SortField, this: SortField, desc: bool) -> &'static str {
    if active != this {
        ""
    } else if desc {
        " ↓"
    } else {
        " ↑"
    }
}

fn render_micro_pill(ui: &mut Ui, label: &str, color: Color32) {
    let bg = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 32);
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(label).small().strong().color(color))
                    .selectable(false),
            );
        });
}

fn kind_color(kind: FileKind, pal: &ThemePalette) -> Color32 {
    match kind {
        FileKind::Folder => pal.amber,
        FileKind::Video => pal.purple,
        FileKind::Audio => pal.orange,
        FileKind::Image => pal.green,
        FileKind::Archive => pal.orange,
        FileKind::Document => pal.blue,
        FileKind::Code => pal.teal,
        FileKind::App => pal.red,
        FileKind::Other => pal.text_muted,
    }
}
