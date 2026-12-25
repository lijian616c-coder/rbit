use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Color32, Layout, RichText, Sense, Vec2};
use egui_extras::{Column, TableBuilder};

use crate::config::{AppConfig, default_tracker_list_urls, extreme_tracker_list_urls};
use crate::engine::{
    AddLinkMode, EngineCommand, EngineHandle, EngineSnapshot, SelectedDetailView, TaskKey,
    TaskProtocol, TaskRowView, TaskStatusKind, TorrentDetailView,
};
use crate::format::{format_bytes, format_eta, format_ratio, format_speed};
use crate::http_dl::{HttpRequestHeaders, HttpTaskSnapshot};
use crate::trackers::parse_tracker_lines;
use crate::tray::{TrayAction, TrayController};
use crate::video_dl::VideoTaskSnapshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CategoryFilter {
    All,
    Downloading,
    Seeding,
    Completed,
    Paused,
    Errored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtocolFilter {
    All,
    BtOnly,
    HttpOnly,
    VideoOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BtDetailTab {
    General,
    Files,
    Peers,
    Trackers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpDetailTab {
    General,
    Segments,
}

struct AddLinkDialog {
    open: bool,
    links_text: String,
    mode: AddLinkMode,
    custom_dir: String,
    http_threads: usize,
    resolve_html_image: bool,
    video_quality: String,
    start_paused: bool,
}

impl AddLinkDialog {
    fn new(default_threads: usize, default_resolve_html: bool, default_quality: String) -> Self {
        Self {
            open: false,
            links_text: String::new(),
            mode: AddLinkMode::Auto,
            custom_dir: String::new(),
            http_threads: default_threads.clamp(1, 32),
            resolve_html_image: default_resolve_html,
            video_quality: default_quality,
            start_paused: false,
        }
    }
}

struct DeleteConfirmDialog {
    key: TaskKey,
    task_name: String,
    delete_files: bool,
}

struct DeleteBatchConfirmDialog {
    group_title: String,
    keys: Vec<TaskKey>,
    delete_files: bool,
}

struct SettingsDialog {
    open: bool,
    draft: AppConfig,
    tracker_urls_text: String,
    custom_trackers_text: String,
    download_dir_text: String,
}

pub struct RbitApp {
    config: AppConfig,
    engine: EngineHandle,
    filter: CategoryFilter,
    protocol_filter: ProtocolFilter,
    search_query: String,
    selected_task: Option<TaskKey>,
    bt_detail_tab: BtDetailTab,
    http_detail_tab: HttpDetailTab,
    /// 文件勾选草稿：`(torrent_id, selected_indices, dirty)`
    file_selection_draft: Option<(usize, HashSet<usize>, bool)>,
    add_dialog: AddLinkDialog,
    delete_dialog: Option<DeleteConfirmDialog>,
    delete_batch_dialog: Option<DeleteBatchConfirmDialog>,
    settings_dialog: SettingsDialog,
    wechat_dialog_open: bool,
    tray: Option<TrayController>,
    was_minimized: bool,
    restore_grace_until: Option<Instant>,
    exit_confirm_open: bool,
    allow_close: bool,
    active_group_expanded: bool,
    completed_group_expanded: bool,
    last_tray_tooltip_update: Instant,
}

impl RbitApp {
    pub fn new(cc: &eframe::CreationContext<'_>, config: AppConfig, engine: EngineHandle) -> Self {
        apply_theme(&cc.egui_ctx, config.dark_mode);
        let default_threads = config.http_threads;
        let default_resolve_html = config.resolve_html_image;
        let default_quality = config.video_quality.clone();
        let settings_dialog = SettingsDialog {
            open: false,
            tracker_urls_text: config.tracker_list_urls.join("\n"),
            custom_trackers_text: config.custom_trackers.join("\n"),
            download_dir_text: config.download_dir.to_string_lossy().into_owned(),
            draft: config.clone(),
        };

        let tray = match TrayController::new(cc, engine.sender()) {
            Ok(t) => Some(t),
            Err(e) => {
                tracing::warn!("初始化系统托盘失败，将退回普通窗口模式: {e:#}");
                None
            }
        };

        Self {
            config,
            engine,
            filter: CategoryFilter::All,
            protocol_filter: ProtocolFilter::All,
            search_query: String::new(),
            selected_task: None,
            bt_detail_tab: BtDetailTab::General,
            http_detail_tab: HttpDetailTab::Segments,
            file_selection_draft: None,
            add_dialog: AddLinkDialog::new(default_threads, default_resolve_html, default_quality),
            delete_dialog: None,
            delete_batch_dialog: None,
            settings_dialog,
            wechat_dialog_open: false,
            tray,
            was_minimized: false,
            restore_grace_until: None,
            exit_confirm_open: false,
            allow_close: false,
            active_group_expanded: true,
            completed_group_expanded: false,
            last_tray_tooltip_update: Instant::now(),
        }
    }

    fn handle_window_and_tray(&mut self, ctx: &egui::Context, snap: &EngineSnapshot) {
        // 1. 先消费托盘事件（左键恢复主窗口 / 右键退出）
        let actions = self
            .tray
            .as_mut()
            .map(|t| t.drain_actions())
            .unwrap_or_default();
        let mut restored_this_frame = false;
        for act in actions {
            match act {
                TrayAction::ShowWindow => {
                    if let Some(tray) = &self.tray {
                        tray.show_window(ctx);
                    }
                    self.was_minimized = false;
                    self.restore_grace_until = Some(Instant::now() + Duration::from_millis(500));
                    restored_this_frame = true;
                }
                TrayAction::Quit => {
                    self.allow_close = true;
                    self.exit_confirm_open = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        // 2. 拦截点击窗口关闭按钮 (X)，弹出退出确认提示
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        let tray_force_quit = self.tray.as_ref().is_some_and(|t| t.should_force_quit());
        if close_requested && !self.allow_close && !tray_force_quit && self.config.confirm_on_exit {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.exit_confirm_open = true;
            if let Some(tray) = &self.tray
                && tray.is_hidden()
            {
                tray.show_window(ctx);
                self.restore_grace_until = Some(Instant::now() + Duration::from_millis(500));
                restored_this_frame = true;
            }
        }

        // 3. 检测窗口最小化并自动缩小到右下角系统托盘
        let is_minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let in_restore_grace = self
            .restore_grace_until
            .is_some_and(|until| Instant::now() < until);
        if !restored_this_frame
            && !in_restore_grace
            && is_minimized
            && !self.was_minimized
            && self.config.minimize_to_tray
            && let Some(tray) = &self.tray
            && !tray.is_hidden()
        {
            tray.hide_to_tray(ctx);
        }
        self.was_minimized = is_minimized;

        // 4. 定期刷新托盘鼠标悬停提示（显示活跃下载数与实时速率）
        if self.last_tray_tooltip_update.elapsed() >= Duration::from_secs(1) {
            self.last_tray_tooltip_update = Instant::now();
            if let Some(tray) = &mut self.tray {
                let active_cnt = snap
                    .tasks
                    .iter()
                    .filter(|t| {
                        matches!(
                            t.status,
                            TaskStatusKind::Downloading
                                | TaskStatusKind::Initializing
                                | TaskStatusKind::Merging
                        )
                    })
                    .count();
                let tip = if active_cnt > 0 {
                    format!(
                        "rbit — 正在下载 ({active_cnt}) ↓ {}",
                        format_speed(snap.global.download_speed_bps)
                    )
                } else {
                    "rbit — 纯净 Rust 下载器（左键恢复主窗口）".to_string()
                };
                tray.update_tooltip(&tip);
            }
        }
    }

    fn open_settings_dialog(&mut self) {
        self.settings_dialog.draft = self.config.clone();
        self.settings_dialog.tracker_urls_text = self.config.tracker_list_urls.join("\n");
        self.settings_dialog.custom_trackers_text = self.config.custom_trackers.join("\n");
        self.settings_dialog.download_dir_text =
            self.config.download_dir.to_string_lossy().into_owned();
        self.settings_dialog.open = true;
    }

    fn select_task(&mut self, key: Option<TaskKey>) {
        if self.selected_task != key {
            self.selected_task = key;
            self.file_selection_draft = None;
            self.engine.send(EngineCommand::SelectTask(key));
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        for file in dropped {
            let path = file.path();
            let is_torrent = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("torrent"));
            if is_torrent
                && let Ok(bytes) = std::fs::read(path)
            {
                let filename = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown.torrent")
                    .to_string();
                self.engine.send(EngineCommand::AddTorrentFile {
                    filename,
                    bytes,
                    output_folder: None,
                    paused: false,
                });
            }
        }
    }

    fn pick_and_add_torrent_files(&mut self) {
        if let Some(paths) = rfd::FileDialog::new()
            .add_filter("BitTorrent 种子", &["torrent"])
            .pick_files()
        {
            for path in paths {
                if let Ok(bytes) = std::fs::read(&path) {
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown.torrent")
                        .to_string();
                    self.engine.send(EngineCommand::AddTorrentFile {
                        filename,
                        bytes,
                        output_folder: None,
                        paused: false,
                    });
                }
            }
        }
    }

    fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context, snap: &EngineSnapshot) {
        // 弹窗打开或正在文本框输入时不触发主列表快捷键
        if self.add_dialog.open
            || self.settings_dialog.open
            || self.wechat_dialog_open
            || self.exit_confirm_open
            || self.delete_dialog.is_some()
            || self.delete_batch_dialog.is_some()
            || ctx.egui_wants_keyboard_input()
        {
            return;
        }

        let Some(sel_key) = self.selected_task else {
            return;
        };

        let (del_pressed, shift_held, space_pressed) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Delete),
                i.modifiers.shift,
                i.key_pressed(egui::Key::Space),
            )
        });

        if del_pressed {
            let visible = self.visible_task_keys(snap);
            let pos = visible.iter().position(|k| *k == sel_key);

            if shift_held {
                // Shift + Delete：弹出确认框并默认勾选连同磁盘文件一并删除
                if let Some(row) = snap.tasks.iter().find(|t| t.key == sel_key) {
                    self.delete_dialog = Some(DeleteConfirmDialog {
                        key: sel_key,
                        task_name: row.name.clone(),
                        delete_files: true,
                    });
                }
            } else {
                // Delete：直接从列表秒删任务（保留硬盘文件），并自动把焦点顺移到下一条方便连按
                self.engine.send(EngineCommand::Delete {
                    key: sel_key,
                    delete_files: false,
                });
                let next_sel = pos.and_then(|idx| {
                    if idx + 1 < visible.len() {
                        Some(visible[idx + 1])
                    } else if idx > 0 {
                        Some(visible[idx - 1])
                    } else {
                        None
                    }
                });
                self.select_task(next_sel);
            }
        } else if space_pressed
            && let Some(row) = snap.tasks.iter().find(|t| t.key == sel_key)
        {
            if matches!(row.status, TaskStatusKind::Paused | TaskStatusKind::Error) {
                self.engine.send(EngineCommand::Resume(sel_key));
            } else if row.status != TaskStatusKind::Completed {
                self.engine.send(EngineCommand::Pause(sel_key));
            }
        }
    }

    fn use_grouped_view(&self) -> bool {
        self.filter == CategoryFilter::All && self.search_query.trim().is_empty()
    }

    fn visible_task_keys(&self, snap: &EngineSnapshot) -> Vec<TaskKey> {
        let rows = self.filtered_tasks(snap);
        if !self.use_grouped_view() {
            return rows.iter().map(|t| t.key).collect();
        }
        let mut out = Vec::with_capacity(rows.len());
        if self.active_group_expanded {
            out.extend(rows.iter().filter(|t| !t.finished).map(|t| t.key));
        }
        if self.completed_group_expanded {
            out.extend(rows.iter().filter(|t| t.finished).map(|t| t.key));
        }
        out
    }

    fn filtered_tasks<'a>(&self, snap: &'a EngineSnapshot) -> Vec<&'a TaskRowView> {
        let q = self.search_query.trim().to_ascii_lowercase();
        snap.tasks
            .iter()
            .filter(|t| match self.protocol_filter {
                ProtocolFilter::All => true,
                ProtocolFilter::BtOnly => t.protocol == TaskProtocol::Bt,
                ProtocolFilter::HttpOnly => t.protocol == TaskProtocol::Http,
                ProtocolFilter::VideoOnly => t.protocol == TaskProtocol::Video,
            })
            .filter(|t| match self.filter {
                CategoryFilter::All => true,
                CategoryFilter::Downloading => matches!(
                    t.status,
                    TaskStatusKind::Downloading
                        | TaskStatusKind::Initializing
                        | TaskStatusKind::Merging
                ),
                CategoryFilter::Seeding => t.status == TaskStatusKind::Seeding,
                CategoryFilter::Completed => t.finished,
                CategoryFilter::Paused => t.status == TaskStatusKind::Paused,
                CategoryFilter::Errored => t.status == TaskStatusKind::Error,
            })
            .filter(|t| {
                if q.is_empty() {
                    true
                } else {
                    t.name.to_ascii_lowercase().contains(&q)
                        || t.source_id.to_ascii_lowercase().contains(&q)
                }
            })
            .collect()
    }

    fn render_toolbar(&mut self, ui: &mut egui::Ui, snap: &EngineSnapshot) {
        let selected_row = self
            .selected_task
            .and_then(|key| snap.tasks.iter().find(|t| t.key == key));

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;

            if ui
                .button(RichText::new("+ 添加任务 (磁力/HTTP/视频)").strong())
                .on_hover_text("粘贴 B站/抖音/YouTube 视频链接、HTTP 直链、magnet:? 磁力链或种子 URL")
                .clicked()
            {
                self.add_dialog.http_threads = self.config.http_threads;
                self.add_dialog.resolve_html_image = self.config.resolve_html_image;
                self.add_dialog.video_quality = self.config.video_quality.clone();
                self.add_dialog.open = true;
            }

            if ui
                .button("打开 .torrent")
                .on_hover_text("从本地选择一个或多个 .torrent 种子文件（也支持直接拖拽进窗口）")
                .clicked()
            {
                self.pick_and_add_torrent_files();
            }

            ui.separator();

            let has_sel = selected_row.is_some();
            if ui
                .add_enabled(has_sel, egui::Button::new("继续"))
                .clicked()
                && let Some(row) = selected_row
            {
                self.engine.send(EngineCommand::Resume(row.key));
            }
            if ui
                .add_enabled(has_sel, egui::Button::new("暂停"))
                .clicked()
                && let Some(row) = selected_row
            {
                self.engine.send(EngineCommand::Pause(row.key));
            }
            if ui
                .add_enabled(has_sel, egui::Button::new("删除"))
                .on_hover_text("快捷键：按 Delete 直接从列表移除（保留本地文件）；Shift+Delete 确认删除本地文件")
                .clicked()
                && let Some(row) = selected_row
            {
                self.delete_dialog = Some(DeleteConfirmDialog {
                    key: row.key,
                    task_name: row.name.clone(),
                    delete_files: false,
                });
            }

            ui.separator();

            if ui.button("全部继续").clicked() {
                self.engine.send(EngineCommand::ResumeAll);
            }
            if ui.button("全部暂停").clicked() {
                self.engine.send(EngineCommand::PauseAll);
            }

            ui.separator();

            let sync_label = if snap.trackers.syncing {
                "Tracker 同步中..."
            } else {
                "更新公共 Tracker"
            };
            if ui
                .add_enabled(!snap.trackers.syncing, egui::Button::new(sync_label))
                .on_hover_text(&snap.trackers.last_status)
                .clicked()
            {
                self.engine.send(EngineCommand::RefreshTrackers);
            }

            if ui
                .button("下载目录")
                .on_hover_text(format!("打开 {}", self.config.download_dir.display()))
                .clicked()
            {
                open_folder_in_os(&self.config.download_dir);
            }

            let wx_btn_text = if snap.wechat.running {
                RichText::new("● 微信视频号嗅探中")
                    .strong()
                    .color(Color32::from_rgb(75, 225, 145))
            } else {
                RichText::new("微信视频号")
            };
            if ui
                .button(wx_btn_text)
                .on_hover_text("打开微信视频号按需嗅探与解密下载面板（自动备份并串联原系统代理）")
                .clicked()
            {
                self.wechat_dialog_open = !self.wechat_dialog_open;
            }

            if ui.button("设置").clicked() {
                self.open_settings_dialog();
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let theme_btn = if self.config.dark_mode {
                    "浅色"
                } else {
                    "深色"
                };
                if ui.button(theme_btn).clicked() {
                    self.config.dark_mode = !self.config.dark_mode;
                    apply_theme(ui.ctx(), self.config.dark_mode);
                    let _ = self.config.save();
                }

                ui.add(
                    egui::TextEdit::singleline(&mut self.search_query)
                        .desired_width(170.0)
                        .hint_text("搜索名称/链接/Hash..."),
                );
            });
        });
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui, snap: &EngineSnapshot) {
        let total = snap.tasks.len();
        let downloading = snap
            .tasks
            .iter()
            .filter(|t| {
                matches!(
                    t.status,
                    TaskStatusKind::Downloading
                        | TaskStatusKind::Initializing
                        | TaskStatusKind::Merging
                )
            })
            .count();
        let seeding = snap
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatusKind::Seeding)
            .count();
        let completed = snap.tasks.iter().filter(|t| t.finished).count();
        let paused = snap
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatusKind::Paused)
            .count();
        let errored = snap
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatusKind::Error)
            .count();

        let bt_count = snap
            .tasks
            .iter()
            .filter(|t| t.protocol == TaskProtocol::Bt)
            .count();
        let http_count = snap
            .tasks
            .iter()
            .filter(|t| t.protocol == TaskProtocol::Http)
            .count();
        let video_count = snap
            .tasks
            .iter()
            .filter(|t| t.protocol == TaskProtocol::Video)
            .count();

        ui.add_space(4.0);
        ui.label(RichText::new("任务状态").strong());
        ui.add_space(4.0);

        let items = [
            (CategoryFilter::All, format!("全部 ({total})")),
            (CategoryFilter::Downloading, format!("正在下载 ({downloading})")),
            (CategoryFilter::Completed, format!("已完成 ({completed})")),
            (CategoryFilter::Seeding, format!("做种中 ({seeding})")),
            (CategoryFilter::Paused, format!("已暂停 ({paused})")),
            (CategoryFilter::Errored, format!("出错 ({errored})")),
        ];

        for (cat, label) in items {
            if ui.selectable_label(self.filter == cat, label).clicked() {
                self.filter = cat;
            }
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);

        ui.label(RichText::new("协议筛选").strong());
        ui.add_space(4.0);
        for (pf, label) in [
            (ProtocolFilter::All, format!("全部协议 ({total})")),
            (ProtocolFilter::BtOnly, format!("BT / 磁力 ({bt_count})")),
            (ProtocolFilter::HttpOnly, format!("HTTP 直链 ({http_count})")),
            (ProtocolFilter::VideoOnly, format!("视频站点 ({video_count})")),
        ] {
            if ui
                .selectable_label(self.protocol_filter == pf, label)
                .clicked()
            {
                self.protocol_filter = pf;
            }
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);

        ui.label(RichText::new("公共 Tracker").strong());
        ui.add_space(3.0);
        ui.label(format!("当前生效：{} 条", snap.trackers.active_count));
        ui.label(RichText::new(&snap.trackers.last_status).small().weak());

        if AppConfig::is_portable() {
            ui.add_space(8.0);
            ui.colored_label(
                Color32::from_rgb(80, 200, 120),
                RichText::new("● 绿色便携模式").small(),
            )
            .on_hover_text("配置、会话与断点均保存在程序所在目录的 data 文件夹内，不污染系统盘");
        }

        if !snap.pending_adds.is_empty() {
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(6.0);
            ui.label(
                RichText::new("正在解析磁力元数据")
                    .strong()
                    .color(Color32::from_rgb(90, 175, 255)),
            );
            for pending in &snap.pending_adds {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(&pending.label).small());
                });
            }
        }
    }

    fn render_task_table(&mut self, ui: &mut egui::Ui, snap: &EngineSnapshot) {
        if let Some(err) = &snap.init_error {
            ui.centered_and_justified(|ui| {
                ui.colored_label(Color32::LIGHT_RED, err);
            });
            return;
        }

        if !snap.ready {
            ui.centered_and_justified(|ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("正在初始化下载引擎（BT / HTTP 断点恢复 / 监听端口）...");
                });
            });
            return;
        }

        let rows = self.filtered_tasks(snap);
        if rows.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(40.0);
                    ui.label(RichText::new("暂无下载任务").size(18.0).weak());
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(
                            "点击左上角「+ 添加链接 (磁力/HTTP)」粘贴直链或磁力，或直接拖拽 .torrent 文件到此窗口",
                        )
                        .weak(),
                    );
                });
            });
            return;
        }

        let mut next_selected = self.selected_task;
        let mut ctx_action: Option<RowContextAction> = None;
        let use_groups = self.use_grouped_view();
        let mut toggle_active_group = false;
        let mut toggle_completed_group = false;
        let mut group_batch_delete: Option<(String, Vec<TaskKey>)> = None;
        let mut group_batch_resume: Vec<TaskKey> = Vec::new();
        let mut group_batch_pause: Vec<TaskKey> = Vec::new();

        let active_rows: Vec<&TaskRowView> = if use_groups {
            rows.iter().copied().filter(|t| !t.finished).collect()
        } else {
            Vec::new()
        };
        let completed_rows: Vec<&TaskRowView> = if use_groups {
            rows.iter().copied().filter(|t| t.finished).collect()
        } else {
            Vec::new()
        };

        // 禁用任务表格内文本选择，避免鼠标悬停标题等文字时变成「工」字光标并吞掉整行选中/右键点击（截断标题的悬停完整提示仍正常保留）
        ui.scope(|ui| {
            ui.style_mut().interaction.selectable_labels = false;

            TableBuilder::new(ui)
            .id_salt("rbit_main_task_table")
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::exact(48.0))
            .column(Column::initial(260.0).at_least(140.0))
            .column(Column::initial(85.0).at_least(65.0))
            .column(Column::initial(130.0).at_least(95.0))
            .column(Column::initial(75.0).at_least(60.0))
            .column(Column::initial(95.0).at_least(75.0))
            .column(Column::initial(90.0).at_least(70.0))
            .column(Column::initial(85.0).at_least(65.0))
            .column(Column::initial(78.0).at_least(60.0))
            .column(Column::remainder().at_least(50.0))
            .header(24.0, |mut header| {
                for title in [
                    "协议",
                    "名称",
                    "大小",
                    "进度",
                    "状态",
                    "下载速度",
                    "上传速度",
                    "节点/线程",
                    "剩余时间",
                    "分享率",
                ] {
                    header.col(|ui| {
                        ui.strong(title);
                    });
                }
            })
            .body(|mut body| {
                if use_groups {
                    // 分组 1：正在下载（含排队/解析/暂停/出错等未完成任务，默认展开）
                    let active_total_bytes: u64 = active_rows.iter().map(|r| r.total_bytes).sum();
                    let active_speed_bps: u64 =
                        active_rows.iter().map(|r| r.download_speed_bps).sum();
                    let active_expanded = self.active_group_expanded;
                    body.row(28.0, |mut row| {
                        row.col(|ui| {
                            let arrow = if active_expanded { "▼" } else { "▶" };
                            ui.colored_label(
                                Color32::from_rgb(80, 175, 255),
                                RichText::new(arrow).strong(),
                            );
                        });
                        row.col(|ui| {
                            let hint = if active_expanded { "点击折叠" } else { "点击展开" };
                            ui.horizontal(|ui| {
                                ui.colored_label(
                                    Color32::from_rgb(80, 175, 255),
                                    RichText::new(format!("正在下载 ({})", active_rows.len()))
                                        .strong(),
                                );
                                ui.label(RichText::new(format!("· {hint}")).small().weak());
                            });
                        });
                        row.col(|ui| {
                            if active_total_bytes > 0 {
                                ui.label(RichText::new(format_bytes(active_total_bytes)).weak());
                            } else {
                                ui.label(RichText::new("-").weak());
                            }
                        });
                        row.col(|ui| {
                            if active_rows.is_empty() {
                                ui.label(RichText::new("暂无进行中任务").small().weak());
                            } else {
                                ui.label(
                                    RichText::new(format!("{} 项未完成", active_rows.len()))
                                        .small()
                                        .weak(),
                                );
                            }
                        });
                        row.col(|ui| {
                            let st = if active_rows.is_empty() {
                                "空闲"
                            } else if active_expanded {
                                "已展开"
                            } else {
                                "已折叠"
                            };
                            ui.label(RichText::new(st).small().weak());
                        });
                        row.col(|ui| {
                            if active_speed_bps > 0 {
                                ui.colored_label(
                                    Color32::from_rgb(80, 200, 120),
                                    RichText::new(format_speed(active_speed_bps)).strong(),
                                );
                            } else {
                                ui.label(RichText::new("-").weak());
                            }
                        });
                        for _ in 0..4 {
                            row.col(|ui| {
                                ui.label(RichText::new("-").weak());
                            });
                        }
                        let resp = row
                            .response()
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if resp.clicked() {
                            toggle_active_group = true;
                        }
                        resp.context_menu(|ui| {
                            let toggle_label = if active_expanded {
                                "折叠「正在下载」"
                            } else {
                                "展开「正在下载」"
                            };
                            if ui.button(toggle_label).clicked() {
                                toggle_active_group = true;
                                ui.close();
                            }
                            if !active_rows.is_empty() {
                                ui.separator();
                                if ui.button("全部继续（本组）").clicked() {
                                    group_batch_resume =
                                        active_rows.iter().map(|r| r.key).collect();
                                    ui.close();
                                }
                                if ui.button("全部暂停（本组）").clicked() {
                                    group_batch_pause =
                                        active_rows.iter().map(|r| r.key).collect();
                                    ui.close();
                                }
                                ui.separator();
                                if ui
                                    .button(
                                        RichText::new(format!(
                                            "删除所有（正在下载 · {} 项）...",
                                            active_rows.len()
                                        ))
                                        .color(Color32::LIGHT_RED),
                                    )
                                    .clicked()
                                {
                                    group_batch_delete = Some((
                                        "正在下载".to_string(),
                                        active_rows.iter().map(|r| r.key).collect(),
                                    ));
                                    ui.close();
                                }
                            }
                        });
                    });

                    if active_expanded {
                        for row_data in &active_rows {
                            render_single_task_row(
                                &mut body,
                                row_data,
                                self.selected_task,
                                &mut next_selected,
                                &mut ctx_action,
                            );
                        }
                    }

                    // 分组 2：已完成（默认直接折叠，点击整行即可展开/收起）
                    let completed_total_bytes: u64 =
                        completed_rows.iter().map(|r| r.total_bytes).sum();
                    let completed_expanded = self.completed_group_expanded;
                    body.row(28.0, |mut row| {
                        row.col(|ui| {
                            let arrow = if completed_expanded { "▼" } else { "▶" };
                            ui.colored_label(
                                Color32::from_rgb(80, 200, 120),
                                RichText::new(arrow).strong(),
                            );
                        });
                        row.col(|ui| {
                            let hint = if completed_expanded { "点击折叠" } else { "点击展开" };
                            ui.horizontal(|ui| {
                                ui.colored_label(
                                    Color32::from_rgb(80, 200, 120),
                                    RichText::new(format!("已完成 ({})", completed_rows.len()))
                                        .strong(),
                                );
                                ui.label(RichText::new(format!("· {hint}")).small().weak());
                            });
                        });
                        row.col(|ui| {
                            if completed_total_bytes > 0 {
                                ui.label(RichText::new(format_bytes(completed_total_bytes)).weak());
                            } else {
                                ui.label(RichText::new("-").weak());
                            }
                        });
                        row.col(|ui| {
                            if completed_rows.is_empty() {
                                ui.label(RichText::new("暂无已完成任务").small().weak());
                            } else {
                                ui.label(
                                    RichText::new(format!("共 {} 项已就绪", completed_rows.len()))
                                        .small()
                                        .weak(),
                                );
                            }
                        });
                        row.col(|ui| {
                            let st = if completed_expanded { "已展开" } else { "已折叠" };
                            ui.label(RichText::new(st).small().weak());
                        });
                        for _ in 0..5 {
                            row.col(|ui| {
                                ui.label(RichText::new("-").weak());
                            });
                        }
                        let resp = row
                            .response()
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if resp.clicked() {
                            toggle_completed_group = true;
                        }
                        resp.context_menu(|ui| {
                            let toggle_label = if completed_expanded {
                                "折叠「已完成」"
                            } else {
                                "展开「已完成」"
                            };
                            if ui.button(toggle_label).clicked() {
                                toggle_completed_group = true;
                                ui.close();
                            }
                            if !completed_rows.is_empty() {
                                ui.separator();
                                if ui
                                    .button(
                                        RichText::new(format!(
                                            "删除所有（已完成 · {} 项）...",
                                            completed_rows.len()
                                        ))
                                        .color(Color32::LIGHT_RED),
                                    )
                                    .clicked()
                                {
                                    group_batch_delete = Some((
                                        "已完成".to_string(),
                                        completed_rows.iter().map(|r| r.key).collect(),
                                    ));
                                    ui.close();
                                }
                            }
                        });
                    });

                    if completed_expanded {
                        for row_data in &completed_rows {
                            render_single_task_row(
                                &mut body,
                                row_data,
                                self.selected_task,
                                &mut next_selected,
                                &mut ctx_action,
                            );
                        }
                    }
                } else {
                    for row_data in rows {
                        render_single_task_row(
                            &mut body,
                            row_data,
                            self.selected_task,
                            &mut next_selected,
                            &mut ctx_action,
                        );
                    }
                }
            });
        });

        if toggle_active_group {
            self.active_group_expanded = !self.active_group_expanded;
        }
        if toggle_completed_group {
            self.completed_group_expanded = !self.completed_group_expanded;
        }
        for key in group_batch_resume {
            self.engine.send(EngineCommand::Resume(key));
        }
        for key in group_batch_pause {
            self.engine.send(EngineCommand::Pause(key));
        }
        if let Some((group_title, keys)) = group_batch_delete {
            self.delete_batch_dialog = Some(DeleteBatchConfirmDialog {
                group_title,
                keys,
                delete_files: false,
            });
        }

        if next_selected != self.selected_task {
            self.select_task(next_selected);
        }

        if let Some(action) = ctx_action {
            match action {
                RowContextAction::Resume(key) => self.engine.send(EngineCommand::Resume(key)),
                RowContextAction::Pause(key) => self.engine.send(EngineCommand::Pause(key)),
                RowContextAction::OpenFolder(folder) => open_folder_in_os(Path::new(&folder)),
                RowContextAction::CopyMagnet(hash, name) => {
                    let magnet = format!(
                        "magnet:?xt=urn:btih:{hash}&dn={}",
                        url::form_urlencoded::byte_serialize(name.as_bytes()).collect::<String>()
                    );
                    ui.ctx().copy_text(magnet);
                }
                RowContextAction::CopyText(txt) => {
                    ui.ctx().copy_text(txt);
                }
                RowContextAction::AskDelete(key, name) => {
                    self.delete_dialog = Some(DeleteConfirmDialog {
                        key,
                        task_name: name,
                        delete_files: false,
                    });
                }
            }
        }
    }

    fn render_detail_panel(&mut self, ui: &mut egui::Ui, snap: &EngineSnapshot) {
        let Some(sel_key) = self.selected_task else {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new(
                        "点击上方任意任务以查看详情（BT 支持文件勾选/节点监控，HTTP 支持多线程分片进度）",
                    )
                    .weak(),
                );
            });
            return;
        };

        let Some(row) = snap.tasks.iter().find(|t| t.key == sel_key) else {
            ui.label(RichText::new("任务已被移除").weak());
            return;
        };

        match sel_key {
            TaskKey::Bt(bt_id) => {
                let detail = match &snap.selected_detail {
                    Some(SelectedDetailView::Bt(d)) if d.id == bt_id => Some(d),
                    _ => None,
                };
                self.render_bt_detail(ui, snap, row, detail);
            }
            TaskKey::Http(http_id) => {
                let detail = match &snap.selected_detail {
                    Some(SelectedDetailView::Http(d)) if d.id == http_id => Some(d),
                    _ => None,
                };
                self.render_http_detail(ui, row, detail);
            }
            TaskKey::Video(video_id) => {
                let detail = match &snap.selected_detail {
                    Some(SelectedDetailView::Video(d)) if d.id == video_id => Some(d),
                    _ => None,
                };
                self.render_video_detail(ui, row, detail);
            }
        }
    }

    fn render_video_detail(
        &mut self,
        ui: &mut egui::Ui,
        row: &TaskRowView,
        detail: Option<&VideoTaskSnapshot>,
    ) {
        let Some(detail) = detail else {
            ui.label("正在加载视频任务详情...");
            return;
        };

        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("video_detail_grid")
                .num_columns(2)
                .spacing([14.0, 5.0])
                .show(ui, |ui| {
                    ui.strong("视频标题：");
                    ui.label(&detail.title);
                    ui.end_row();

                    ui.strong("来源链接：");
                    ui.horizontal(|ui| {
                        ui.add(egui::Label::new(RichText::new(&detail.url).monospace()).truncate());
                        if ui.small_button("复制").clicked() {
                            ui.ctx().copy_text(detail.url.clone());
                        }
                    });
                    ui.end_row();

                    ui.strong("输出位置：");
                    ui.horizontal(|ui| {
                        let p_str = detail
                            .final_path
                            .as_deref()
                            .unwrap_or(&detail.output_folder);
                        ui.label(p_str);
                        if ui.small_button("打开目录").clicked() {
                            open_folder_in_os(Path::new(&detail.output_folder));
                        }
                    });
                    ui.end_row();

                    ui.strong("画质与进度：");
                    ui.label(format!(
                        "画质预设: {}  |  已下载 {} / {}  |  速率 {}",
                        detail.quality,
                        format_bytes(row.progress_bytes),
                        if row.total_bytes > 0 {
                            format_bytes(row.total_bytes)
                        } else {
                            "估算中".to_string()
                        },
                        format_speed(row.download_speed_bps),
                    ));
                    ui.end_row();

                    if let Some(err) = &detail.error {
                        ui.strong("错误信息：");
                        ui.colored_label(Color32::LIGHT_RED, err);
                        ui.end_row();
                    }
                });

            if !detail.recent_logs.is_empty() {
                ui.add_space(6.0);
                ui.separator();
                ui.label(RichText::new("视频引擎实时日志 (yt-dlp)：").small().weak());
                for line in detail.recent_logs.iter().rev().take(12).rev() {
                    ui.label(RichText::new(line).monospace().small().weak());
                }
            }
        });
    }

    fn render_http_detail(
        &mut self,
        ui: &mut egui::Ui,
        row: &TaskRowView,
        detail: Option<&HttpTaskSnapshot>,
    ) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.http_detail_tab, HttpDetailTab::Segments, "多线程分片与断点");
            ui.selectable_value(&mut self.http_detail_tab, HttpDetailTab::General, "常规与直链信息");
        });
        ui.separator();

        let Some(detail) = detail else {
            ui.label("正在加载 HTTP 任务详情...");
            return;
        };

        match self.http_detail_tab {
            HttpDetailTab::General => {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    egui::Grid::new("http_general_detail_grid")
                        .num_columns(2)
                        .spacing([14.0, 6.0])
                        .show(ui, |ui| {
                            ui.strong("文件名：");
                            ui.label(&detail.filename);
                            ui.end_row();

                            ui.strong("原始链接：");
                            ui.horizontal(|ui| {
                                ui.add(egui::Label::new(RichText::new(&detail.url).monospace()).truncate());
                                if ui.small_button("复制").clicked() {
                                    ui.ctx().copy_text(detail.url.clone());
                                }
                            });
                            ui.end_row();

                            if detail.final_url != detail.url {
                                ui.strong("重定向地址：");
                                ui.add(
                                    egui::Label::new(RichText::new(&detail.final_url).monospace())
                                        .truncate(),
                                );
                                ui.end_row();
                            }

                            ui.strong("保存路径：");
                            ui.horizontal(|ui| {
                                ui.label(&detail.final_path);
                                if ui.small_button("打开目录").clicked() {
                                    open_folder_in_os(Path::new(&detail.output_folder));
                                }
                            });
                            ui.end_row();

                            ui.strong("断点续传能力：");
                            if detail.accept_ranges {
                                ui.colored_label(
                                    Color32::from_rgb(80, 200, 120),
                                    format!(
                                        "支持 HTTP Range 多线程分片与断点续传（共 {} 分片，当前活跃 {} 线程）",
                                        detail.segments.len(),
                                        detail.active_threads
                                    ),
                                );
                            } else {
                                ui.colored_label(
                                    Color32::from_rgb(230, 180, 70),
                                    "源站未声明支持 Range，已自动降级单连接流式下载",
                                );
                            }
                            ui.end_row();

                            ui.strong("传输进度：");
                            ui.label(format!(
                                "{} / {}（当前速率 {}）",
                                format_bytes(row.progress_bytes),
                                if row.total_bytes > 0 {
                                    format_bytes(row.total_bytes)
                                } else {
                                    "未知".to_string()
                                },
                                format_speed(row.download_speed_bps),
                            ));
                            ui.end_row();

                            if let Some(err) = &detail.error {
                                ui.strong("错误信息：");
                                ui.colored_label(Color32::LIGHT_RED, err);
                                ui.end_row();
                            }
                        });
                });
            }
            HttpDetailTab::Segments => {
                if let Some(err) = &detail.error {
                    ui.colored_label(Color32::LIGHT_RED, format!("错误：{err}"));
                    ui.add_space(4.0);
                }
                ui.horizontal(|ui| {
                    let badge = if detail.accept_ranges {
                        RichText::new("● 支持断点续传").color(Color32::from_rgb(80, 200, 120))
                    } else {
                        RichText::new("● 单流模式（源站不支持 Range）")
                            .color(Color32::from_rgb(230, 180, 70))
                    };
                    ui.label(badge);
                    ui.separator();
                    ui.label(format!(
                        "总进度：{} / {}  |  活跃线程：{}",
                        format_bytes(detail.progress_bytes),
                        if detail.total_bytes > 0 {
                            format_bytes(detail.total_bytes)
                        } else {
                            "未知".to_string()
                        },
                        detail.active_threads
                    ));
                });
                ui.add_space(4.0);

                egui::ScrollArea::vertical().show(ui, |ui| {
                    for seg in &detail.segments {
                        ui.horizontal(|ui| {
                            ui.monospace(format!("分片 #{:02}", seg.index + 1));
                            let frac = if seg.total == 0 {
                                if row.finished { 1.0 } else { 0.0 }
                            } else {
                                (seg.downloaded as f64 / seg.total as f64).clamp(0.0, 1.0) as f32
                            };
                            let text = if seg.total == 0 {
                                format!("已下载 {}", format_bytes(seg.downloaded))
                            } else {
                                format!(
                                    "{:.1}% ({} / {})",
                                    frac * 100.0,
                                    format_bytes(seg.downloaded),
                                    format_bytes(seg.total)
                                )
                            };
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .text(text)
                                    .desired_width(340.0)
                                    .desired_height(15.0),
                            );
                            if seg.total > 0 {
                                ui.label(
                                    RichText::new(format!(
                                        "区间 {} - {}",
                                        format_bytes(seg.start),
                                        format_bytes(seg.end)
                                    ))
                                    .small()
                                    .weak(),
                                );
                            }
                        });
                    }
                });
            }
        }
    }

    fn render_bt_detail(
        &mut self,
        ui: &mut egui::Ui,
        snap: &EngineSnapshot,
        row: &TaskRowView,
        detail: Option<&TorrentDetailView>,
    ) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.bt_detail_tab, BtDetailTab::General, "常规");
            ui.selectable_value(&mut self.bt_detail_tab, BtDetailTab::Files, "文件选择");
            ui.selectable_value(&mut self.bt_detail_tab, BtDetailTab::Peers, "节点 (Peers)");
            ui.selectable_value(&mut self.bt_detail_tab, BtDetailTab::Trackers, "Trackers");
        });
        ui.separator();

        match self.bt_detail_tab {
            BtDetailTab::General => {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    egui::Grid::new("general_detail_grid")
                        .num_columns(2)
                        .spacing([14.0, 6.0])
                        .show(ui, |ui| {
                            ui.strong("任务名称：");
                            ui.label(&row.name);
                            ui.end_row();

                            ui.strong("InfoHash：");
                            ui.horizontal(|ui| {
                                ui.monospace(&row.source_id);
                                if ui.small_button("复制").clicked() {
                                    ui.ctx().copy_text(row.source_id.clone());
                                }
                            });
                            ui.end_row();

                            ui.strong("保存路径：");
                            ui.horizontal(|ui| {
                                ui.label(&row.output_folder);
                                if ui.small_button("打开目录").clicked() {
                                    open_folder_in_os(Path::new(&row.output_folder));
                                }
                            });
                            ui.end_row();

                            ui.strong("传输进度：");
                            ui.label(format!(
                                "{} / {}（已上传 {}，分享率 {}）",
                                format_bytes(row.progress_bytes),
                                format_bytes(row.total_bytes),
                                format_bytes(row.uploaded_bytes),
                                format_ratio(row.uploaded_bytes, row.progress_bytes),
                            ));
                            ui.end_row();

                            ui.strong("分片与节点：");
                            ui.label(format!(
                                "分片 {} / {}  |  活跃连接 {}（做种 {}，已发现 {}）",
                                row.downloaded_pieces,
                                row.total_pieces,
                                row.live_peers,
                                row.live_seeders,
                                row.seen_peers
                            ));
                            ui.end_row();

                            if let Some(err) = &row.error {
                                ui.strong("错误信息：");
                                ui.colored_label(Color32::LIGHT_RED, err);
                                ui.end_row();
                            }
                        });
                });
            }
            BtDetailTab::Files => {
                let Some(detail) = detail else {
                    ui.label("正在加载文件列表...");
                    return;
                };
                self.render_files_tab(ui, detail);
            }
            BtDetailTab::Peers => {
                let Some(detail) = detail else {
                    ui.label("正在加载节点信息...");
                    return;
                };
                if detail.peers.is_empty() {
                    ui.label(
                        RichText::new("当前无活跃 Peer 连接（等待 Tracker / DHT 返回节点或任务已暂停）")
                            .weak(),
                    );
                    return;
                }
                TableBuilder::new(ui)
                    .id_salt("detail_peers_table")
                    .striped(true)
                    .resizable(true)
                    .column(Column::initial(175.0))
                    .column(Column::initial(155.0))
                    .column(Column::initial(65.0))
                    .column(Column::initial(75.0))
                    .column(Column::initial(95.0))
                    .column(Column::initial(95.0))
                    .column(Column::initial(75.0))
                    .column(Column::remainder())
                    .header(22.0, |mut h| {
                        for title in [
                            "IP:端口",
                            "客户端",
                            "协议",
                            "状态",
                            "已下载",
                            "已上传",
                            "已校验片",
                            "错误次数",
                        ] {
                            h.col(|ui| {
                                ui.strong(title);
                            });
                        }
                    })
                    .body(|mut body| {
                        for p in &detail.peers {
                            body.row(22.0, |mut r| {
                                r.col(|ui| {
                                    ui.monospace(&p.addr);
                                });
                                r.col(|ui| {
                                    ui.add(egui::Label::new(&p.client_name).truncate());
                                });
                                r.col(|ui| {
                                    ui.label(&p.conn_kind);
                                });
                                r.col(|ui| {
                                    ui.label(&p.state);
                                });
                                r.col(|ui| {
                                    ui.label(format_bytes(p.fetched_bytes));
                                });
                                r.col(|ui| {
                                    ui.label(format_bytes(p.uploaded_bytes));
                                });
                                r.col(|ui| {
                                    ui.label(p.checked_pieces.to_string());
                                });
                                r.col(|ui| {
                                    ui.label(p.errors.to_string());
                                });
                            });
                        }
                    });
            }
            BtDetailTab::Trackers => {
                let Some(detail) = detail else {
                    ui.label("正在加载 Tracker 信息...");
                    return;
                };
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "任务自有 Tracker：{} 条（会话全局公共 Tracker 亦会自动参与调度）",
                            detail.trackers.len()
                        ))
                        .small()
                        .weak(),
                    );
                    ui.add_space(4.0);
                    for tr in &detail.trackers {
                        ui.monospace(tr);
                    }
                    if detail.trackers.is_empty() {
                        ui.label(
                            RichText::new(
                                "该任务未内嵌独立 Tracker，当前主要依赖全局公共 Tracker 与 DHT 网络。",
                            )
                            .weak(),
                        );
                    }
                    ui.add_space(8.0);
                    egui::CollapsingHeader::new(format!(
                        "查看当前已同步的全局公共 Tracker（{} 条）",
                        snap.trackers.public_trackers.len()
                    ))
                    .show(ui, |ui| {
                        for tr in &snap.trackers.public_trackers {
                            ui.monospace(tr);
                        }
                    });
                });
            }
        }
    }

    fn render_files_tab(&mut self, ui: &mut egui::Ui, detail: &TorrentDetailView) {
        let need_init = match &self.file_selection_draft {
            Some((tid, _, _)) => *tid != detail.id,
            None => true,
        };
        if need_init {
            let set: HashSet<usize> = detail
                .files
                .iter()
                .filter(|f| f.included)
                .map(|f| f.index)
                .collect();
            self.file_selection_draft = Some((detail.id, set, false));
        }

        let Some((_, selected_set, dirty)) = &mut self.file_selection_draft else {
            return;
        };

        let mut apply_clicked = false;
        ui.horizontal(|ui| {
            if ui.small_button("全选").clicked() {
                *selected_set = detail.files.iter().map(|f| f.index).collect();
                *dirty = true;
            }
            if ui.small_button("全不选").clicked() {
                selected_set.clear();
                *dirty = true;
            }
            let apply_btn = if *dirty {
                egui::Button::new(RichText::new("应用文件选择 *").strong())
            } else {
                egui::Button::new("应用文件选择")
            };
            if ui
                .add_enabled(*dirty && !selected_set.is_empty(), apply_btn)
                .clicked()
            {
                apply_clicked = true;
            }
            ui.label(
                RichText::new(format!(
                    "已勾选 {} / {} 个文件",
                    selected_set.len(),
                    detail.files.len()
                ))
                .small()
                .weak(),
            );
        });
        ui.add_space(4.0);

        TableBuilder::new(ui)
            .id_salt("detail_files_table")
            .striped(true)
            .resizable(true)
            .column(Column::exact(36.0))
            .column(Column::initial(420.0).at_least(160.0))
            .column(Column::initial(95.0))
            .column(Column::remainder())
            .header(22.0, |mut h| {
                h.col(|ui| {
                    ui.strong("下载");
                });
                h.col(|ui| {
                    ui.strong("文件路径");
                });
                h.col(|ui| {
                    ui.strong("大小");
                });
                h.col(|ui| {
                    ui.strong("进度");
                });
            })
            .body(|mut body| {
                for f in &detail.files {
                    body.row(22.0, |mut r| {
                        r.col(|ui| {
                            let mut checked = selected_set.contains(&f.index);
                            if ui.checkbox(&mut checked, "").changed() {
                                if checked {
                                    selected_set.insert(f.index);
                                } else {
                                    selected_set.remove(&f.index);
                                }
                                *dirty = true;
                            }
                        });
                        r.col(|ui| {
                            ui.add(egui::Label::new(&f.name).truncate());
                        });
                        r.col(|ui| {
                            ui.label(format_bytes(f.length));
                        });
                        r.col(|ui| {
                            let frac = if f.length == 0 {
                                1.0
                            } else {
                                (f.progress_bytes as f64 / f.length as f64).clamp(0.0, 1.0) as f32
                            };
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .text(format!("{:.1}%", frac * 100.0))
                                    .desired_height(15.0),
                            );
                        });
                    });
                }
            });

        if apply_clicked {
            let indices = selected_set.clone();
            *dirty = false;
            self.engine.send(EngineCommand::UpdateOnlyFiles {
                id: detail.id,
                file_indices: indices,
            });
        }
    }

    fn render_status_bar(&mut self, ui: &mut egui::Ui, snap: &EngineSnapshot) {
        ui.horizontal(|ui| {
            let dht_text = match snap.global.dht_nodes {
                Some(n) => format!("DHT: {n} 节点"),
                None => "DHT: 已关闭".to_string(),
            };
            ui.label(dht_text);
            ui.separator();
            ui.label(format!("监听: {}", snap.global.listen_addr))
                .on_hover_text(format!(
                    "会话已运行：{}",
                    format_eta(Some(snap.global.uptime_seconds))
                ));
            ui.separator();
            ui.label(format!(
                "BT连接: TCP {} / uTP {} (做种 {})",
                snap.global.live_tcp, snap.global.live_utp, snap.global.live_seeders
            ));
            if let Some(bridge) = &snap.global.bridge_addr {
                ui.separator();
                if ui
                    .small_button(
                        RichText::new(format!("浏览器桥接: {bridge}"))
                            .color(Color32::from_rgb(65, 205, 170)),
                    )
                    .on_hover_text("已就绪！点击打开浏览器扩展文件夹，可在 Chrome/Edge 扩展页「加载已解压的扩展程序」")
                    .clicked()
                {
                    open_extension_folder();
                }
            }
            ui.separator();
            let (vid_label, vid_color, vid_tip) = match (
                snap.global.video_yt_dlp_ready,
                snap.global.video_ffmpeg_ready,
            ) {
                (true, true) => (
                    "视频引擎: 就绪",
                    Color32::from_rgb(245, 155, 85),
                    "yt-dlp + ffmpeg 已就绪，支持 B站 / 抖音 / YouTube / m3u8 等 1000+ 站点",
                ),
                (true, false) => (
                    "视频引擎: 缺 ffmpeg",
                    Color32::from_rgb(230, 190, 75),
                    "已检测到 yt-dlp，建议放入 ffmpeg.exe 到 tools 目录以支持 1080P/4K 音视频合并",
                ),
                _ => (
                    "视频引擎: 未安装",
                    Color32::GRAY,
                    "点击打开设置一键下载 yt-dlp 视频引擎",
                ),
            };
            if ui
                .small_button(RichText::new(vid_label).color(vid_color))
                .on_hover_text(vid_tip)
                .clicked()
            {
                self.open_settings_dialog();
            }
            if snap.wechat.running {
                ui.separator();
                if ui
                    .small_button(
                        RichText::new(format!("● 视频号代理: {}", snap.wechat.proxy_addr))
                            .color(Color32::from_rgb(75, 225, 145)),
                    )
                    .on_hover_text("微信视频号嗅探运行中（关闭 rbit 会自动还原原系统代理），点击管理")
                    .clicked()
                {
                    self.wechat_dialog_open = true;
                }
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.colored_label(
                    Color32::from_rgb(95, 175, 255),
                    format!(
                        "↑ {} ({})",
                        format_speed(snap.global.upload_speed_bps),
                        format_bytes(snap.global.uploaded_bytes)
                    ),
                );
                ui.separator();
                ui.colored_label(
                    Color32::from_rgb(80, 200, 120),
                    format!(
                        "↓ {} ({})",
                        format_speed(snap.global.download_speed_bps),
                        format_bytes(snap.global.fetched_bytes)
                    ),
                );

                let lim_label = if self.config.download_limit_kib > 0
                    || self.config.upload_limit_kib > 0
                {
                    format!(
                        "限速 ↓{} / ↑{} KiB/s",
                        if self.config.download_limit_kib == 0 {
                            "∞".to_string()
                        } else {
                            self.config.download_limit_kib.to_string()
                        },
                        if self.config.upload_limit_kib == 0 {
                            "∞".to_string()
                        } else {
                            self.config.upload_limit_kib.to_string()
                        }
                    )
                } else {
                    "限速: 不限".to_string()
                };

                ui.separator();
                ui.menu_button(lim_label, |ui| {
                    if ui.button("解除所有限速").clicked() {
                        self.config.download_limit_kib = 0;
                        self.config.upload_limit_kib = 0;
                        self.engine.send(EngineCommand::ApplyRateLimits {
                            download_kib: 0,
                            upload_kib: 0,
                        });
                        ui.close();
                    }
                    if ui.button("上传限速 512 KiB/s（下载不限）").clicked() {
                        self.config.download_limit_kib = 0;
                        self.config.upload_limit_kib = 512;
                        self.engine.send(EngineCommand::ApplyRateLimits {
                            download_kib: 0,
                            upload_kib: 512,
                        });
                        ui.close();
                    }
                    if ui.button("上传限速 2 MiB/s（下载不限）").clicked() {
                        self.config.download_limit_kib = 0;
                        self.config.upload_limit_kib = 2048;
                        self.engine.send(EngineCommand::ApplyRateLimits {
                            download_kib: 0,
                            upload_kib: 2048,
                        });
                        ui.close();
                    }
                    if ui.button("下载 10 MiB/s + 上传 1 MiB/s").clicked() {
                        self.config.download_limit_kib = 10240;
                        self.config.upload_limit_kib = 1024;
                        self.engine.send(EngineCommand::ApplyRateLimits {
                            download_kib: 10240,
                            upload_kib: 1024,
                        });
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("自定义限速...").clicked() {
                        self.open_settings_dialog();
                        ui.close();
                    }
                });
            });
        });
    }

    fn render_dialogs(&mut self, ctx: &egui::Context, snap: &EngineSnapshot) {
        // 1. 添加磁力 / HTTP 直链对话框
        if self.add_dialog.open {
            let mut open = self.add_dialog.open;
            let mut submit = false;
            egui::Window::new("添加下载任务（BT 磁力 / HTTP 直链 / 视频站点）")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(600.0)
                .show(ctx, |ui| {
                    ui.label("支持 B站 / 抖音(含APP分享口令) / YouTube / 小红书 / m3u8、HTTP 多线程直链、magnet:? 磁力链（每行一条可批量添加）：");
                    ui.add_space(4.0);
                    ui.add(
                        egui::TextEdit::multiline(&mut self.add_dialog.links_text)
                            .desired_rows(5)
                            .desired_width(f32::INFINITY)
                            .hint_text("https://www.bilibili.com/video/BV...\nhttps://www.youtube.com/watch?v=...\nhttps://v.douyin.com/...\nmagnet:?xt=urn:btih:..."),
                    );
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("协议模式：");
                        ui.radio_value(&mut self.add_dialog.mode, AddLinkMode::Auto, "自动识别");
                        ui.radio_value(&mut self.add_dialog.mode, AddLinkMode::Video, "视频站点");
                        ui.radio_value(&mut self.add_dialog.mode, AddLinkMode::Http, "HTTP 直链");
                        ui.radio_value(&mut self.add_dialog.mode, AddLinkMode::Bt, "BT 种子/磁力");
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("视频画质：");
                        for (val, label) in [
                            ("best", "最高画质"),
                            ("1080p", "1080P"),
                            ("720p", "720P"),
                            ("audio_mp3", "仅 MP3"),
                        ] {
                            ui.radio_value(&mut self.add_dialog.video_quality, val.to_string(), label);
                        }
                        ui.add_space(10.0);
                        ui.label("HTTP 线程：");
                        ui.add(
                            egui::DragValue::new(&mut self.add_dialog.http_threads)
                                .range(1..=32),
                        );
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label("保存目录（留空用默认）：");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.add_dialog.custom_dir)
                                .desired_width(290.0)
                                .hint_text(self.config.download_dir.to_string_lossy()),
                        );
                        if ui.button("浏览...").clicked()
                            && let Some(dir) = rfd::FileDialog::new().pick_folder()
                        {
                            self.add_dialog.custom_dir = dir.to_string_lossy().into_owned();
                        }
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.add_dialog.start_paused, "添加后先保持暂停");
                        ui.checkbox(
                            &mut self.add_dialog.resolve_html_image,
                            "自动穿透网页链接提取高清原图（画廊/图站）",
                        );
                    });
                    if self.config.auto_inject_trackers {
                        ui.label(
                            RichText::new(format!(
                                "BT 任务自动注入 {} 条公共 Tracker；HTTP 直链自动探测 Range 并发分片与断点续传",
                                snap.trackers.active_count
                            ))
                            .small()
                            .weak(),
                        );
                    }
                    ui.add_space(10.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button(RichText::new("开始下载").strong()).clicked() {
                            submit = true;
                        }
                        if ui.button("取消").clicked() {
                            self.add_dialog.open = false;
                        }
                    });
                });

            if !open {
                self.add_dialog.open = false;
            }
            if submit {
                let dir_opt = {
                    let s = self.add_dialog.custom_dir.trim();
                    if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    }
                };
                for line in self.add_dialog.links_text.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        self.engine.send(EngineCommand::AddLink {
                            url: trimmed.to_string(),
                            mode: self.add_dialog.mode,
                            output_folder: dir_opt.clone(),
                            paused: self.add_dialog.start_paused,
                            http_threads: Some(self.add_dialog.http_threads),
                            headers: HttpRequestHeaders::default(),
                            suggested_filename: None,
                            resolve_html_image: Some(self.add_dialog.resolve_html_image),
                            video_quality: Some(self.add_dialog.video_quality.clone()),
                            cookies_txt: None,
                        });
                    }
                }
                self.add_dialog.links_text.clear();
                self.add_dialog.open = false;
            }
        }

        // 2. 删除确认对话框
        if let Some(mut dlg) = self.delete_dialog.take() {
            let mut keep_open = true;
            let mut confirmed = false;

            egui::Window::new("确认移除任务")
                .collapsible(false)
                .resizable(false)
                .default_width(420.0)
                .show(ctx, |ui| {
                    ui.label(format!("确定要移除任务「{}」吗？", dlg.task_name));
                    ui.add_space(8.0);
                    ui.checkbox(
                        &mut dlg.delete_files,
                        RichText::new("同时永久删除硬盘上的已下载/临时文件")
                            .color(Color32::LIGHT_RED),
                    );
                    ui.add_space(12.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button(RichText::new("确认移除 (Enter)").strong()).clicked()
                            || ui.ctx().input(|i| i.key_pressed(egui::Key::Enter))
                        {
                            confirmed = true;
                            keep_open = false;
                        }
                        if ui.button("取消 (Esc)").clicked()
                            || ui.ctx().input(|i| i.key_pressed(egui::Key::Escape))
                        {
                            keep_open = false;
                        }
                    });
                });

            if confirmed {
                self.engine.send(EngineCommand::Delete {
                    key: dlg.key,
                    delete_files: dlg.delete_files,
                });
            } else if keep_open {
                self.delete_dialog = Some(dlg);
            }
        }

        // 2b. 分组批量删除确认对话框（右键「正在下载」/「已完成」-> 删除所有）
        if let Some(mut dlg) = self.delete_batch_dialog.take() {
            let mut keep_open = true;
            let mut confirmed = false;

            egui::Window::new("确认批量移除任务")
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .collapsible(false)
                .resizable(false)
                .default_width(440.0)
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "确定要删除「{}」中的全部 {} 个任务吗？",
                            dlg.group_title,
                            dlg.keys.len()
                        ))
                        .strong(),
                    );
                    ui.add_space(8.0);
                    ui.checkbox(
                        &mut dlg.delete_files,
                        RichText::new("同时永久删除硬盘上的已下载 / 未完成临时文件")
                            .color(Color32::LIGHT_RED),
                    );
                    ui.add_space(12.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .button(
                                RichText::new("确认删除全部 (Enter)")
                                    .strong()
                                    .color(Color32::from_rgb(255, 115, 115)),
                            )
                            .clicked()
                            || ui.ctx().input(|i| i.key_pressed(egui::Key::Enter))
                        {
                            confirmed = true;
                            keep_open = false;
                        }
                        if ui.button("取消 (Esc)").clicked()
                            || ui.ctx().input(|i| i.key_pressed(egui::Key::Escape))
                        {
                            keep_open = false;
                        }
                    });
                });

            if confirmed {
                self.engine.send(EngineCommand::DeleteBatch {
                    keys: dlg.keys,
                    delete_files: dlg.delete_files,
                });
            } else if keep_open {
                self.delete_batch_dialog = Some(dlg);
            }
        }

        // 3. 偏好设置对话框
        if self.settings_dialog.open {
            let mut open = self.settings_dialog.open;
            let mut save_clicked = false;

            egui::Window::new("偏好设置")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(580.0)
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(470.0)
                        .show(ui, |ui| {
                            ui.heading("下载与网络");
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label("默认下载目录：");
                                ui.add(
                                    egui::TextEdit::singleline(
                                        &mut self.settings_dialog.download_dir_text,
                                    )
                                    .desired_width(340.0),
                                );
                                if ui.button("浏览...").clicked()
                                    && let Some(dir) = rfd::FileDialog::new().pick_folder()
                                {
                                    self.settings_dialog.download_dir_text =
                                        dir.to_string_lossy().into_owned();
                                }
                            });

                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label("HTTP 默认并发线程：");
                                ui.add(
                                    egui::DragValue::new(
                                        &mut self.settings_dialog.draft.http_threads,
                                    )
                                    .range(1..=32),
                                );
                                ui.add_space(12.0);
                                ui.label("BT 监听端口（0=随机）：");
                                ui.add(
                                    egui::DragValue::new(
                                        &mut self.settings_dialog.draft.listen_port,
                                    )
                                    .range(0..=65535),
                                );
                                ui.add_space(12.0);
                                ui.label("单任务 Peer 上限：");
                                ui.add(
                                    egui::DragValue::new(
                                        &mut self.settings_dialog.draft.peer_limit,
                                    )
                                    .range(0..=1000),
                                );
                            });

                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut self.settings_dialog.draft.enable_upnp,
                                    "开启 UPnP 端口映射",
                                );
                                ui.checkbox(
                                    &mut self.settings_dialog.draft.enable_utp,
                                    "开启 uTP (UDP)",
                                );
                                ui.checkbox(
                                    &mut self.settings_dialog.draft.enable_dht,
                                    "开启 DHT",
                                );
                                ui.checkbox(
                                    &mut self.settings_dialog.draft.ipv4_only,
                                    "仅 IPv4（不推荐）",
                                );
                            });

                            ui.add_space(6.0);
                            ui.checkbox(
                                &mut self.settings_dialog.draft.resolve_html_image,
                                "智能解析网页内原图（遇到画廊/图站预览页链接时自动提取内部高清大图，并按 Content-Type 补全后缀）",
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut self.settings_dialog.draft.bridge_enabled,
                                    "开启浏览器扩展桥接（网页接管 / 右键下载）",
                                );
                                ui.label("本地端口：");
                                ui.add(
                                    egui::DragValue::new(
                                        &mut self.settings_dialog.draft.bridge_port,
                                    )
                                    .range(1024..=65535),
                                );
                                if ui.small_button("打开扩展目录").clicked() {
                                    open_extension_folder();
                                }
                            });

                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut self.settings_dialog.draft.minimize_to_tray,
                                    "最小化时自动缩小到右下角系统托盘",
                                );
                                ui.checkbox(
                                    &mut self.settings_dialog.draft.confirm_on_exit,
                                    "点击关闭按钮 (X) 时弹出退出确认提示",
                                );
                            });

                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(6.0);
                            ui.heading("视频站点引擎（B站 / 抖音 / YouTube / 小红书 / m3u8）");
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                let status_str = format!(
                                    "yt-dlp: {}   |   ffmpeg: {}",
                                    if snap.global.video_yt_dlp_ready { "已就绪" } else { "未找到" },
                                    if snap.global.video_ffmpeg_ready { "已就绪" } else { "未找到" }
                                );
                                ui.label(status_str);
                                if ui.small_button("一键下载/更新 yt-dlp").clicked() {
                                    self.engine.send(EngineCommand::UpdateYtDlp);
                                }
                                if ui.small_button("打开 tools 目录").clicked() {
                                    let td = AppConfig::tools_dir();
                                    let _ = std::fs::create_dir_all(&td);
                                    open_folder_in_os(&td);
                                }
                            });
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label("默认画质：");
                                for (val, label) in [
                                    ("best", "最高画质 MP4"),
                                    ("1080p", "最高 1080P"),
                                    ("720p", "最高 720P"),
                                    ("audio_mp3", "仅音频 MP3"),
                                ] {
                                    ui.radio_value(
                                        &mut self.settings_dialog.draft.video_quality,
                                        val.to_string(),
                                        label,
                                    );
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.label("手动粘贴时读取浏览器 Cookie：");
                                for (val, label) in [
                                    ("none", "不读取（推荐用浏览器扩展点下载）"),
                                    ("edge", "Edge"),
                                    ("chrome", "Chrome"),
                                    ("firefox", "Firefox"),
                                ] {
                                    ui.radio_value(
                                        &mut self.settings_dialog.draft.video_cookies_browser,
                                        val.to_string(),
                                        label,
                                    );
                                }
                            });

                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(6.0);
                            ui.heading("全局限速（即时生效，同时作用于 BT / HTTP / 视频，0 = 不限速）");
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label("最大下载速度 (KiB/s)：");
                                ui.add(
                                    egui::DragValue::new(
                                        &mut self.settings_dialog.draft.download_limit_kib,
                                    )
                                    .speed(64.0)
                                    .range(0..=1_048_576),
                                );
                                ui.add_space(14.0);
                                ui.label("最大上传速度 (KiB/s)：");
                                ui.add(
                                    egui::DragValue::new(
                                        &mut self.settings_dialog.draft.upload_limit_kib,
                                    )
                                    .speed(64.0)
                                    .range(0..=1_048_576),
                                );
                            });

                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(6.0);
                            ui.heading("公共 Tracker 自动订阅（用于 BT / 磁力）");
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut self.settings_dialog.draft.auto_update_trackers,
                                    "启动时自动更新公共 Tracker",
                                );
                                ui.checkbox(
                                    &mut self.settings_dialog.draft.auto_inject_trackers,
                                    "添加任务时自动注入 Tracker",
                                );
                            });
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label("订阅源 URL（并发拉取并合并去重）：");
                                if ui
                                    .small_button("推荐高存活 (~430条)")
                                    .on_hover_text("XIU2 全量 + ngosang 全量/直连IP + newTrackon + 动漫中文高存活")
                                    .clicked()
                                {
                                    self.settings_dialog.tracker_urls_text =
                                        default_tracker_list_urls().join("\n");
                                }
                                if ui
                                    .small_button("极限全量 (~1300条)")
                                    .on_hover_text("追加大型聚合与动漫全量源，适合抢救冷门老种")
                                    .clicked()
                                {
                                    self.settings_dialog.tracker_urls_text =
                                        extreme_tracker_list_urls().join("\n");
                                }
                            });
                            ui.add(
                                egui::TextEdit::multiline(
                                    &mut self.settings_dialog.tracker_urls_text,
                                )
                                .desired_rows(5)
                                .desired_width(f32::INFINITY),
                            );

                            ui.add_space(6.0);
                            ui.label("自定义追加 Tracker（每行一个 udp:// 或 https://）：");
                            ui.add(
                                egui::TextEdit::multiline(
                                    &mut self.settings_dialog.custom_trackers_text,
                                )
                                .desired_rows(3)
                                .desired_width(f32::INFINITY),
                            );
                        });

                    ui.add_space(10.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button(RichText::new("保存设置").strong()).clicked() {
                            save_clicked = true;
                        }
                        if ui.button("取消").clicked() {
                            self.settings_dialog.open = false;
                        }
                    });
                });

            if !open {
                self.settings_dialog.open = false;
            }

            if save_clicked {
                let mut new_cfg = self.settings_dialog.draft.clone();
                new_cfg.http_threads = new_cfg.http_threads.clamp(1, 32);
                let dir_trimmed = self.settings_dialog.download_dir_text.trim();
                if !dir_trimmed.is_empty() {
                    new_cfg.download_dir = dir_trimmed.into();
                }
                new_cfg.tracker_list_urls = self
                    .settings_dialog
                    .tracker_urls_text
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
                new_cfg.custom_trackers =
                    parse_tracker_lines(&self.settings_dialog.custom_trackers_text);

                self.config = new_cfg.clone();
                self.engine.send(EngineCommand::UpdateConfig(new_cfg));
                self.settings_dialog.open = false;
            }
        }

        // 4. 微信视频号按需嗅探与解密下载面板
        if self.wechat_dialog_open {
            let mut open = self.wechat_dialog_open;
            let wx = &snap.wechat;
            egui::Window::new("微信视频号下载助手（按需嗅探 · 自动解密 MP4）")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(660.0)
                .default_height(500.0)
                .show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if wx.running {
                            if ui
                                .button(
                                    RichText::new("■ 停止嗅探并恢复原系统代理")
                                        .strong()
                                        .color(Color32::from_rgb(255, 130, 130)),
                                )
                                .clicked()
                            {
                                self.engine.send(EngineCommand::StopWeChatSniffer);
                            }
                        } else {
                            let start_btn = egui::Button::new(
                                RichText::new("▶ 开启微信视频号嗅探")
                                    .strong()
                                    .color(Color32::from_rgb(80, 230, 150)),
                            );
                            if ui.add_enabled(wx.engine_ready, start_btn).clicked() {
                                self.engine.send(EngineCommand::StartWeChatSniffer);
                            }
                        }

                        if ui.button("打开视频号下载目录").clicked() {
                            let p = Path::new(&wx.download_dir);
                            let _ = std::fs::create_dir_all(p);
                            open_folder_in_os(p);
                        }

                        if ui
                            .add_enabled(wx.running, egui::Button::new("打开视频号网页控制台"))
                            .on_hover_text(&wx.api_url)
                            .clicked()
                        {
                            open_url_in_browser(&wx.api_url);
                        }

                        if ui
                            .button("强制恢复原代理")
                            .on_hover_text("保险按钮：立刻从备份恢复你原有的 Windows 系统代理设置")
                            .clicked()
                        {
                            self.engine.send(EngineCommand::RestoreSystemProxy);
                        }
                    });

                    ui.add_space(6.0);
                    if !wx.engine_ready {
                        ui.colored_label(
                            Color32::LIGHT_RED,
                            "未检测到 tools\\wx_channels.exe，请确保便携包 tools 目录完整。",
                        );
                    } else if wx.running {
                        let proxy_msg = match &wx.upstream_proxy {
                            Some(up) => format!(
                                "● 嗅探运行中（本地代理 {}，已自动串联你原有的上游代理 {}，科学上网不断网；关闭窗口会自动还原）",
                                wx.proxy_addr, up
                            ),
                            None => format!(
                                "● 嗅探运行中（本地代理 {}，停止或退出 rbit 时将自动恢复直连）",
                                wx.proxy_addr
                            ),
                        };
                        ui.colored_label(Color32::from_rgb(80, 220, 140), proxy_msg);
                    } else {
                        ui.label(
                            RichText::new(
                                "● 当前已关闭（未改动系统代理）。点击「开启」前会自动备份原系统代理，如有梯子会自动串联。",
                            )
                            .weak(),
                        );
                    }

                    if let Some(err) = &wx.last_error {
                        ui.add_space(4.0);
                        ui.colored_label(Color32::LIGHT_RED, err);
                    }

                    ui.add_space(6.0);
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.strong("3 步上手说明：");
                        ui.label("1. 点击上方「开启微信视频号嗅探」（首次运行会自动初始化并信任本地证书）。");
                        ui.label("2. 切回 PC 微信播放视频号（若已停留在某视频上，滑到下一条再滑回来触发注入），画面下方或侧边会出现「下载」按钮（可选画质），也可直接把视频号转发给「文件传输助手」自动下载。");
                        ui.label(format!(
                            "3. 自动解密后的标准 .mp4 将保存到：{}（用完点停止或直接关闭 rbit 即恢复原代理）。",
                            wx.download_dir
                        ));
                    });

                    ui.add_space(8.0);
                    ui.strong(format!(
                        "已保存的视频号文件（{} 个）：",
                        wx.downloaded_files.len()
                    ));
                    ui.add_space(4.0);

                    egui::ScrollArea::vertical()
                        .id_salt("wx_downloaded_files_scroll")
                        .max_height(155.0)
                        .show(ui, |ui| {
                            if wx.downloaded_files.is_empty() {
                                ui.label(
                                    RichText::new("暂无已下载文件（在 PC 微信里点击视频号下载按钮后会立刻出现在这里）")
                                        .weak(),
                                );
                            } else {
                                for f in &wx.downloaded_files {
                                    ui.horizontal(|ui| {
                                        ui.add(egui::Label::new(&f.name).truncate());
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if ui.small_button("打开播放").clicked() {
                                                open_folder_in_os(Path::new(&f.path));
                                            }
                                            ui.label(
                                                RichText::new(format_bytes(f.size)).small().weak(),
                                            );
                                        });
                                    });
                                }
                            }
                        });

                    if !wx.recent_logs.is_empty() {
                        ui.add_space(8.0);
                        ui.separator();
                        ui.label(RichText::new("视频号嗅探实时日志：").small().weak());
                        egui::ScrollArea::vertical()
                            .id_salt("wx_logs_scroll")
                            .max_height(110.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in &wx.recent_logs {
                                    ui.label(RichText::new(line).monospace().small().weak());
                                }
                            });
                    }
                });
            self.wechat_dialog_open = open;
        }

        // 5. 点击关闭按钮 (X) 退出确认对话框
        if self.exit_confirm_open {
            let active_cnt = snap
                .tasks
                .iter()
                .filter(|t| {
                    matches!(
                        t.status,
                        TaskStatusKind::Downloading
                            | TaskStatusKind::Initializing
                            | TaskStatusKind::Merging
                    )
                })
                .count();
            let wx_running = snap.wechat.running;
            let has_tray = self.tray.is_some();

            let mut do_hide = false;
            let mut do_quit = false;
            let mut do_cancel = false;

            egui::Window::new("退出提示")
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .collapsible(false)
                .resizable(false)
                .default_width(430.0)
                .show(ctx, |ui| {
                    if active_cnt > 0 {
                        ui.colored_label(
                            Color32::from_rgb(245, 190, 75),
                            RichText::new(format!(
                                "当前仍有 {active_cnt} 个任务正在下载/处理中，确定要退出 rbit 吗？"
                            ))
                            .strong(),
                        );
                    } else {
                        ui.label(RichText::new("确定要退出 rbit 下载器吗？").strong());
                    }

                    if wx_running {
                        ui.add_space(4.0);
                        ui.colored_label(
                            Color32::from_rgb(245, 165, 85),
                            "提示：微信视频号嗅探正在运行，退出时会自动停止并恢复原系统代理。",
                        );
                    }

                    if has_tray {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(
                                "若选择「缩小到托盘」，程序会在右下角后台继续下载，并保持浏览器右键接管在线。",
                            )
                            .small()
                            .weak(),
                        );
                    }

                    ui.add_space(14.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .button(
                                RichText::new("确认退出")
                                    .strong()
                                    .color(Color32::from_rgb(255, 115, 115)),
                            )
                            .clicked()
                        {
                            do_quit = true;
                        }
                        if has_tray
                            && ui
                                .button(RichText::new("缩小到托盘").strong())
                                .clicked()
                        {
                            do_hide = true;
                        }
                        if ui.button("取消 (Esc)").clicked()
                            || ui.ctx().input(|i| i.key_pressed(egui::Key::Escape))
                        {
                            do_cancel = true;
                        }
                    });
                });

            if do_quit {
                self.exit_confirm_open = false;
                self.allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if do_hide {
                self.exit_confirm_open = false;
                if let Some(tray) = &self.tray {
                    tray.hide_to_tray(ctx);
                }
            } else if do_cancel {
                self.exit_confirm_open = false;
            }
        }
    }

    fn render_toasts(&self, ctx: &egui::Context, snap: &EngineSnapshot) {
        if snap.toasts.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::unique("rbit_toasts_area"))
            .anchor(egui::Align2::RIGHT_BOTTOM, Vec2::new(-14.0, -34.0))
            .interactable(false)
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    for toast in &snap.toasts {
                        let bg = if toast.is_error {
                            Color32::from_rgba_unmultiplied(150, 35, 35, 235)
                        } else {
                            Color32::from_rgba_unmultiplied(35, 115, 70, 235)
                        };
                        egui::Frame::NONE
                            .fill(bg)
                            .corner_radius(6.0)
                            .inner_margin(egui::Margin::symmetric(12, 7))
                            .show(ui, |ui| {
                                ui.colored_label(Color32::WHITE, &toast.text);
                            });
                        ui.add_space(4.0);
                    }
                });
            });
    }
}

fn render_single_task_row(
    body: &mut egui_extras::TableBody<'_>,
    row_data: &TaskRowView,
    selected_task: Option<TaskKey>,
    next_selected: &mut Option<TaskKey>,
    ctx_action: &mut Option<RowContextAction>,
) {
    let is_selected = selected_task == Some(row_data.key);
    body.row(26.0, |mut row| {
        row.set_selected(is_selected);

        row.col(|ui| {
            let badge_color = match row_data.protocol {
                TaskProtocol::Bt => Color32::from_rgb(95, 165, 255),
                TaskProtocol::Http => Color32::from_rgb(65, 205, 170),
                TaskProtocol::Video => Color32::from_rgb(245, 130, 75),
            };
            ui.colored_label(
                badge_color,
                RichText::new(row_data.protocol.label()).strong().small(),
            );
        });
        row.col(|ui| {
            ui.add(egui::Label::new(&row_data.name).truncate());
        });
        row.col(|ui| {
            if row_data.total_bytes == 0 && !row_data.finished {
                ui.label(RichText::new("未知").weak());
            } else {
                ui.label(format_bytes(row_data.total_bytes));
            }
        });
        row.col(|ui| {
            let frac = row_data.progress_fraction();
            let pct_text = format!("{:.1}%", frac * 100.0);
            ui.add(
                egui::ProgressBar::new(frac)
                    .text(pct_text)
                    .desired_height(16.0),
            );
        });
        row.col(|ui| {
            let color = status_color(row_data.status);
            ui.colored_label(color, row_data.status.label_zh());
        });
        row.col(|ui| {
            let text = format_speed(row_data.download_speed_bps);
            if row_data.download_speed_bps > 0 {
                ui.colored_label(Color32::from_rgb(80, 200, 120), text);
            } else {
                ui.label(RichText::new(text).weak());
            }
        });
        row.col(|ui| {
            if row_data.protocol != TaskProtocol::Bt {
                ui.label(RichText::new("-").weak());
            } else {
                let text = format_speed(row_data.upload_speed_bps);
                if row_data.upload_speed_bps > 0 {
                    ui.colored_label(Color32::from_rgb(95, 175, 255), text);
                } else {
                    ui.label(RichText::new(text).weak());
                }
            }
        });
        row.col(|ui| {
            ui.label(&row_data.conn_summary);
        });
        row.col(|ui| {
            if row_data.finished {
                ui.label(RichText::new("已完成").weak());
            } else {
                ui.label(format_eta(row_data.eta_secs));
            }
        });
        row.col(|ui| {
            if row_data.protocol != TaskProtocol::Bt {
                ui.label(RichText::new("-").weak());
            } else {
                ui.label(format_ratio(
                    row_data.uploaded_bytes,
                    row_data.progress_bytes,
                ));
            }
        });

        let resp = row.response();
        if resp.clicked() || resp.secondary_clicked() {
            *next_selected = Some(row_data.key);
        }
        resp.context_menu(|ui| {
            if matches!(
                row_data.status,
                TaskStatusKind::Paused | TaskStatusKind::Error
            ) {
                let label = if row_data.protocol != TaskProtocol::Bt {
                    "继续下载 (断点续传)"
                } else {
                    "继续任务"
                };
                if ui.button(label).clicked() {
                    *ctx_action = Some(RowContextAction::Resume(row_data.key));
                    ui.close();
                }
            } else if row_data.status != TaskStatusKind::Completed
                && ui.button("暂停任务").clicked()
            {
                *ctx_action = Some(RowContextAction::Pause(row_data.key));
                ui.close();
            }

            if ui.button("打开保存目录").clicked() {
                *ctx_action = Some(RowContextAction::OpenFolder(
                    row_data.output_folder.clone(),
                ));
                ui.close();
            }

            match row_data.protocol {
                TaskProtocol::Bt => {
                    if ui.button("复制磁力链接").clicked() {
                        *ctx_action = Some(RowContextAction::CopyMagnet(
                            row_data.source_id.clone(),
                            row_data.name.clone(),
                        ));
                        ui.close();
                    }
                    if ui.button("复制 InfoHash").clicked() {
                        *ctx_action = Some(RowContextAction::CopyText(
                            row_data.source_id.clone(),
                        ));
                        ui.close();
                    }
                }
                TaskProtocol::Http | TaskProtocol::Video => {
                    if ui.button("复制源链接").clicked() {
                        *ctx_action = Some(RowContextAction::CopyText(
                            row_data.source_id.clone(),
                        ));
                        ui.close();
                    }
                }
            }

            ui.separator();

            if ui.button("删除任务...").clicked() {
                *ctx_action = Some(RowContextAction::AskDelete(
                    row_data.key,
                    row_data.name.clone(),
                ));
                ui.close();
            }
        });
    });
}

enum RowContextAction {
    Resume(TaskKey),
    Pause(TaskKey),
    OpenFolder(String),
    CopyMagnet(String, String),
    CopyText(String),
    AskDelete(TaskKey, String),
}

impl eframe::App for RbitApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let snap = self.engine.snapshot();
        self.handle_window_and_tray(ctx, &snap);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_dropped_files(&ctx);

        let snap = self.engine.snapshot();
        self.handle_keyboard_shortcuts(&ctx, &snap);

        // 顶部工具栏
        egui::Panel::top("rbit_top_toolbar")
            .exact_size(38.0)
            .show(ui, |ui| {
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    self.render_toolbar(ui, &snap);
                });
            });

        // 最底部状态栏
        egui::Panel::bottom("rbit_status_bar")
            .exact_size(26.0)
            .show(ui, |ui| {
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    self.render_status_bar(ui, &snap);
                });
            });

        // 左侧任务分类栏
        egui::Panel::left("rbit_left_sidebar")
            .resizable(true)
            .default_size(180.0)
            .size_range(145.0..=280.0)
            .show(ui, |ui| {
                self.render_sidebar(ui, &snap);
            });

        // 底部详情区（位于主内容区下方，类似 qBittorrent）
        egui::Panel::bottom("rbit_detail_panel")
            .resizable(true)
            .default_size(225.0)
            .size_range(120.0..=460.0)
            .show(ui, |ui| {
                self.render_detail_panel(ui, &snap);
            });

        // 中央任务表格
        egui::CentralPanel::default().show(ui, |ui| {
            self.render_task_table(ui, &snap);
        });

        // 模态弹窗 & Toast 通知
        self.render_dialogs(&ctx, &snap);
        self.render_toasts(&ctx, &snap);
    }

    fn on_exit(&mut self) {
        // 先释放系统托盘，避免 Windows 通知区域残留幽灵图标
        self.tray = None;
        self.engine.shutdown();
    }
}

fn apply_theme(ctx: &egui::Context, dark_mode: bool) {
    if dark_mode {
        ctx.set_visuals(egui::Visuals::dark());
    } else {
        ctx.set_visuals(egui::Visuals::light());
    }
}

fn status_color(status: TaskStatusKind) -> Color32 {
    match status {
        TaskStatusKind::Initializing => Color32::from_rgb(230, 180, 70),
        TaskStatusKind::Downloading => Color32::from_rgb(80, 175, 255),
        TaskStatusKind::Merging => Color32::from_rgb(175, 130, 255),
        TaskStatusKind::Seeding | TaskStatusKind::Completed => Color32::from_rgb(80, 200, 120),
        TaskStatusKind::Paused => Color32::GRAY,
        TaskStatusKind::Error => Color32::LIGHT_RED,
    }
}

fn open_extension_folder() {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let ext_dir = dir.join("browser-extension");
        if ext_dir.exists() {
            open_folder_in_os(&ext_dir);
            return;
        }
        // 开发模式下回退项目源码目录的 browser-extension
        if let Some(root) = dir.parent().and_then(|p| p.parent()) {
            let dev_ext = root.join("browser-extension");
            if dev_ext.exists() {
                open_folder_in_os(&dev_ext);
                return;
            }
        }
        open_folder_in_os(dir);
    }
}

fn open_url_in_browser(url: &str) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .creation_flags(0x0800_0000)
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn open_folder_in_os(path: &Path) {
    let target = if path.exists() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(target).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(target).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
}
