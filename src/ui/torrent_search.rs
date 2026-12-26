use std::collections::{BTreeSet, HashMap};

use anyhow::Result;
use eframe::egui::{self, Align, Layout, Ui};
use egui_extras::{Column, TableBuilder};
use librqbit_core::hash_id::Id20;
use tokio::sync::oneshot::{Receiver, error::TryRecvError};

use crate::engine::{AddLinkMode, EngineCommand, EngineHandle};
use crate::format::format_bytes;
use crate::torrent_search::{Counts, Hit, Keyword, Page, Request, Source};

#[derive(PartialEq)]
enum Fetch {
    First,
    More,
    Retry,
}

struct Index {
    source: Source,
    enabled: bool,
    next: Option<u64>,
    pending: Option<Receiver<Result<Page>>>,
    failure: Option<String>,
}

struct Row {
    hit: Hit,
    sources: BTreeSet<Source>,
}

#[derive(Default)]
struct Results {
    rows: Vec<Row>,
    positions: HashMap<Id20, usize>,
    merged: usize,
}

impl Results {
    fn add(&mut self, source: Source, hits: Vec<Hit>) {
        for hit in hits {
            match self.positions.entry(hit.infohash) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(self.rows.len());
                    self.rows.push(Row {
                        hit,
                        sources: BTreeSet::from([source]),
                    });
                }
                std::collections::hash_map::Entry::Occupied(slot) => {
                    let row = &mut self.rows[*slot.get()];
                    // 同一个种子只取一份完整记录，避免累计重复的做种和下载人数。
                    if source < *row.sources.first().unwrap() {
                        row.hit = hit;
                    }
                    row.sources.insert(source);
                    self.merged += 1;
                }
            }
        }
    }
}

pub(super) struct SearchWindow {
    pub open: bool,
    keyword: String,
    indexes: [Index; Source::ALL.len()],
    results: Results,
    status: String,
    tracker: String,
    input: String,
    checking: Option<Receiver<Result<Counts>>>,
    activity: String,
}

impl Default for SearchWindow {
    fn default() -> Self {
        Self {
            open: false,
            keyword: String::new(),
            indexes: Source::ALL.map(|source| Index {
                source,
                enabled: true,
                next: None,
                pending: None,
                failure: None,
            }),
            results: Results::default(),
            status: String::new(),
            tracker: String::new(),
            input: String::new(),
            checking: None,
            activity: String::new(),
        }
    }
}

fn poll<T>(slot: &mut Option<Receiver<Result<T>>>) -> Option<Result<T>> {
    let result = match slot.as_mut()?.try_recv() {
        Ok(value) => value,
        Err(TryRecvError::Empty) => return None,
        Err(TryRecvError::Closed) => Err(anyhow::anyhow!("查询任务已终止")),
    };
    *slot = None;
    Some(result)
}

impl SearchWindow {
    fn reset_results(&mut self) {
        self.results = Results::default();
        self.status.clear();
        for index in &mut self.indexes {
            index.pending = None;
            index.failure = None;
            index.next = None;
        }
    }

    fn cancel(&mut self) {
        for index in &mut self.indexes {
            index.pending = None;
        }
    }

    fn search(&mut self, engine: &EngineHandle, mode: Fetch) {
        if mode == Fetch::First {
            self.reset_results();
        }
        let keyword = match Keyword::parse(&self.keyword) {
            Ok(value) => value,
            Err(error) => {
                self.status = error.to_string();
                return;
            }
        };
        self.status.clear();
        for index in self.indexes.iter_mut().filter(|i| i.enabled) {
            let include = match mode {
                Fetch::First => true,
                Fetch::More => index.next.is_some() && index.failure.is_none(),
                Fetch::Retry => index.failure.is_some(),
            };
            if include {
                let (reply, rx) = tokio::sync::oneshot::channel();
                index.pending = Some(rx);
                index.failure = None;
                engine.send(EngineCommand::TorrentSearch(Request::Search {
                    source: index.source,
                    keyword: keyword.clone(),
                    after: index.next,
                    reply,
                }));
            }
        }
    }

    fn check(&mut self, engine: &EngineHandle) {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.checking = Some(rx);
        self.activity.clear();
        engine.send(EngineCommand::TorrentSearch(Request::Scrape {
            tracker: self.tracker.clone(),
            input: self.input.clone(),
            reply,
        }));
    }

    fn update(&mut self) {
        for index in &mut self.indexes {
            if let Some(result) = poll(&mut index.pending) {
                match result {
                    Ok(page) => {
                        index.next = page.next;
                        self.results.add(index.source, page.torrents);
                        self.status = if self.results.rows.is_empty() {
                            "当前没有匹配的磁力链接".into()
                        } else {
                            String::new()
                        };
                    }
                    Err(error) => {
                        index.failure = Some(format!("{} · {error:#}", index.source.name()))
                    }
                }
            }
        }
        if let Some(result) = poll(&mut self.checking) {
            self.activity = match result {
                Ok(counts) => format!(
                    "实时查询    做种 {}    下载中 {}",
                    counts.complete, counts.incomplete
                ),
                Err(e) => format!("查询失败 · {e:#}"),
            };
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, engine: &EngineHandle, trackers: &[String]) {
        if !self.open {
            return;
        }
        self.update();
        let mut open = true;
        egui::Window::new("种子搜索")
            .open(&mut open)
            .collapsible(false)
            .default_size([860.0, 480.0])
            .min_size([740.0, 330.0])
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                self.keyword_bar(ui, engine);
                ui.separator();
                self.tracker_bar(ui, engine, trackers);
                ui.separator();
                self.table(ui, engine);
            });
        self.open = open;
        if !open {
            self.cancel();
            self.checking = None;
        }
    }

    fn keyword_bar(&mut self, ui: &mut Ui, engine: &EngineHandle) {
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.strong("搜索源");
            for index in &mut self.indexes {
                changed |= ui
                    .checkbox(&mut index.enabled, index.source.name())
                    .changed();
            }
            ui.weak("关键词仅发给勾选的来源");
        });
        if changed {
            self.reset_results();
        }
        let enabled = self.indexes.iter().any(|i| i.enabled);
        let pending = self.indexes.iter().filter(|i| i.pending.is_some()).count();
        let failures: Vec<_> = self
            .indexes
            .iter()
            .filter_map(|i| i.failure.clone())
            .collect();
        let more = self
            .indexes
            .iter()
            .any(|i| i.next.is_some() && i.failure.is_none());
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.keyword)
                    .hint_text("输入种子名称，如 Ubuntu")
                    .desired_width(ui.available_width() - 180.0),
            );
            if edit.changed() {
                self.reset_results();
            }
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if pending > 0 && !edit.changed() {
                ui.spinner();
                ui.label(format!("{pending} 源查询中"));
                if ui.button("取消搜索").clicked() {
                    self.cancel();
                    self.status = "已取消未完成的请求".into();
                }
            } else {
                let ready = enabled && !self.keyword.trim().is_empty();
                if ui.add_enabled(ready, egui::Button::new("搜索")).clicked() || (ready && enter)
                {
                    self.search(engine, Fetch::First);
                } else if more && !edit.changed() && ui.button("加载更多").clicked() {
                    self.search(engine, Fetch::More);
                }
                if !enabled {
                    ui.weak("请勾选搜索源");
                }
            }
        });
        if !failures.is_empty() {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(pending == 0, egui::Button::new("重试失败源"))
                    .clicked()
                {
                    self.search(engine, Fetch::Retry);
                }
                let detail = failures.join("  /  ");
                ui.add(
                    egui::Label::new(format!("{} 个源失败 · {detail}", failures.len())).truncate(),
                )
                .on_hover_text(failures.join("\n"));
            });
        }
    }

    fn tracker_bar(&mut self, ui: &mut Ui, engine: &EngineHandle, trackers: &[String]) {
        ui.horizontal(|ui| {
            ui.strong("公共 Tracker");
            ui.weak("只向所选服务器查询哈希，不加入下载。");
        });
        if !self.tracker.is_empty() && !trackers.contains(&self.tracker) {
            self.tracker.clear();
            self.activity.clear();
            self.checking = None;
        }
        ui.horizontal(|ui| {
            let selected = if self.tracker.is_empty() {
                "选择公共 Tracker"
            } else {
                &self.tracker
            };
            let mut changed = false;
            egui::ComboBox::from_id_salt("scrape_tracker")
                .width(240.0)
                .truncate()
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    for tr in trackers.iter().filter(|tr| {
                        tr.starts_with("udp:")
                            || tr.starts_with("http:")
                            || tr.starts_with("https:")
                    }) {
                        if ui.selectable_label(self.tracker == *tr, tr).clicked() {
                            self.tracker.clone_from(tr);
                            changed = true;
                        }
                    }
                });
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.input)
                    .hint_text("磁力链接或 InfoHash")
                    .desired_width(ui.available_width() - 100.0),
            );
            if changed || edit.changed() {
                self.checking = None;
                self.activity.clear();
            }
            let ready = !self.input.trim().is_empty() && !self.tracker.is_empty();
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if self.checking.is_some() {
                ui.spinner();
                if ui.button("取消").clicked() {
                    self.checking = None;
                }
            } else if ui.add_enabled(ready, egui::Button::new("查人数")).clicked()
                || (ready && enter)
            {
                self.check(engine);
            }
        });
        if !self.activity.is_empty() {
            ui.add(egui::Label::new(&self.activity).truncate())
                .on_hover_text(&self.activity);
        }
    }

    fn table(&mut self, ui: &mut Ui, engine: &EngineHandle) {
        ui.horizontal(|ui| {
            ui.strong(format!("搜索结果  {} 项", self.results.rows.len()));
            ui.weak(format!("已合并 {} 条重复记录", self.results.merged));
            ui.add(egui::Label::new(&self.status).truncate())
                .on_hover_text(&self.status);
        });
        let mut check = None;
        TableBuilder::new(ui)
            .id_salt("torrent_search_results")
            .min_scrolled_height(80.0)
            .auto_shrink([false, false])
            .striped(true)
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::remainder().clip(true))
            .column(Column::exact(104.0))
            .column(Column::exact(90.0))
            .column(Column::exact(54.0))
            .column(Column::exact(58.0))
            .column(Column::exact(222.0))
            .header(23.0, |mut header| {
                for title in ["名称", "来源", "大小", "做种", "下载中", "操作"] {
                    header.col(|ui| {
                        ui.strong(title);
                    });
                }
            })
            .body(|body| {
                body.rows(28.0, self.results.rows.len(), |mut row| {
                    let entry = &self.results.rows[row.index()];
                    let hit = &entry.hit;
                    row.col(|ui| {
                        ui.add(egui::Label::new(&hit.name).truncate())
                            .on_hover_text(format!("{}\n{}", hit.name, hit.infohash.as_string()));
                    });
                    row.col(|ui| {
                        let primary = entry.sources.first().unwrap().name();
                        let label = if entry.sources.len() > 1 {
                            format!("{primary} +{}", entry.sources.len() - 1)
                        } else {
                            primary.to_owned()
                        };
                        let all = entry
                            .sources
                            .iter()
                            .map(|s| s.name())
                            .collect::<Vec<_>>()
                            .join("、");
                        ui.add(egui::Label::new(label).truncate())
                            .on_hover_text(format!(
                                "来源：{all}\n名称、大小和人数取自 {primary} 的索引记录"
                            ));
                    });
                    row.col(|ui| {
                        ui.label(format_bytes(hit.size_bytes));
                    });
                    row.col(|ui| {
                        ui.label(hit.seeders.to_string());
                    });
                    row.col(|ui| {
                        ui.label(hit.leechers.to_string());
                    });
                    row.col(|ui| {
                        if ui
                            .button("查人数")
                            .on_hover_text("按此哈希查询上方选定的公共 Tracker")
                            .clicked()
                        {
                            check = Some(hit.infohash);
                        }
                        if ui.button("复制磁力").clicked() {
                            ui.ctx().copy_text(hit.magnet());
                            self.status = "已复制磁力链接".into();
                        }
                        if ui
                            .button("添加下载")
                            .on_hover_text("使用默认下载目录和当前 Tracker 设置")
                            .clicked()
                        {
                            engine.send(EngineCommand::AddLink {
                                url: hit.magnet(),
                                mode: AddLinkMode::Bt,
                                output_folder: None,
                                paused: false,
                                http_threads: None,
                                headers: Default::default(),
                                suggested_filename: None,
                                resolve_html_image: None,
                                video_quality: None,
                                cookies_txt: None,
                            });
                            self.status = "已提交至下载引擎".into();
                        }
                    });
                });
            });
        if let Some(hash) = check {
            self.input = hash.as_string();
            if self.tracker.is_empty() {
                self.activity = "请先选择公共 Tracker，再点击上方「查人数」".into();
            } else {
                self.check(engine);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton, RawInput, Rect, Shape, pos2, vec2};

    fn hit(id: u8, seeders: u64) -> Hit {
        Hit {
            infohash: Id20::new([id; 20]),
            name: "Ubuntu.iso".into(),
            size_bytes: 100,
            seeders,
            leechers: seeders + 1,
        }
    }

    #[test]
    fn dedup_is_stable_across_sources_pages_and_arrival_order() {
        for order in [
            [Source::Knaben, Source::TorrentsCsv],
            [Source::TorrentsCsv, Source::Knaben],
        ] {
            let mut results = Results::default();
            for source in order {
                let n = if source == Source::Knaben { 20 } else { 7 };
                results.add(source, vec![hit(1, n)]);
            }
            results.add(Source::Knaben, vec![hit(1, 22), hit(2, 3)]);
            assert_eq!(results.rows.len(), 2);
            assert_eq!(results.merged, 2);
            let first = &results.rows[0];
            assert_eq!(
                first.sources,
                BTreeSet::from([Source::TorrentsCsv, Source::Knaben])
            );
            assert_eq!((first.hit.seeders, first.hit.leechers), (7, 8));
        }
    }

    #[test]
    fn partial_failure_retry_and_cancel_are_isolated() {
        let (engine, mut commands) = EngineHandle::test_channel();
        let mut window = SearchWindow {
            keyword: "ubuntu".into(),
            ..Default::default()
        };
        for index in &mut window.indexes {
            index.enabled = matches!(index.source, Source::TorrentsCsv | Source::Bitsearch);
        }
        let mut receive = |expected, cursor| {
            let EngineCommand::TorrentSearch(Request::Search {
                source,
                after,
                reply,
                ..
            }) = commands.try_recv().unwrap()
            else {
                panic!()
            };
            assert_eq!(source, expected);
            assert_eq!(after, cursor);
            reply
        };
        window.search(&engine, Fetch::First);
        let csv = receive(Source::TorrentsCsv, None);
        let bit = receive(Source::Bitsearch, None);
        bit.send(Ok(Page {
            torrents: vec![hit(1, 2)],
            next: Some(2),
        }))
        .unwrap();
        window.update();
        assert_eq!(window.results.rows.len(), 1);
        csv.send(Err(anyhow::anyhow!("offline"))).unwrap();
        window.update();
        window.search(&engine, Fetch::More);
        receive(Source::Bitsearch, Some(2))
            .send(Ok(Page {
                torrents: vec![hit(2, 1)],
                next: None,
            }))
            .unwrap();
        window.update();
        window.search(&engine, Fetch::Retry);
        receive(Source::TorrentsCsv, None)
            .send(Ok(Page {
                torrents: vec![hit(1, 3)],
                next: Some(88),
            }))
            .unwrap();
        window.update();
        assert_eq!(window.results.rows.len(), 2);
        assert_eq!(window.results.merged, 1);
        assert_eq!(window.results.rows[0].hit.seeders, 3);
        assert!(window.indexes.iter().all(|i| i.failure.is_none()));
        window.search(&engine, Fetch::More);
        let old = receive(Source::TorrentsCsv, Some(88));
        window.reset_results();
        assert!(old.is_closed());
        assert!(window.results.rows.is_empty());
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn search_window_actions() {
        let (engine, mut commands) = EngineHandle::test_channel();
        let ctx = egui::Context::default();
        crate::setup_cjk_fonts(&ctx);
        let tracker = "udp://tracker.example:1234/announce".to_string();
        let mut window = SearchWindow {
            open: true,
            keyword: "Ubuntu".into(),
            tracker: tracker.clone(),
            ..Default::default()
        };
        let mut frame = |events| {
            let mut output = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(920., 560.))),
                    events,
                    ..Default::default()
                },
                |ui| window.show(ui.ctx(), &engine, std::slice::from_ref(&tracker)),
            );
            output.textures_delta.clear();
            output
        };
        let mut click = |label: &str| {
            frame(vec![]);
            let output = frame(vec![]);
            let button = output
                .shapes
                .iter()
                .rev()
                .find_map(|s| match &s.shape {
                    Shape::Text(text) if text.galley.text() == label => {
                        let rect = text.visual_bounding_rect();
                        assert!(
                            s.clip_rect.expand(1.).contains_rect(rect),
                            "{label}: {rect:?} clipped by {:?}",
                            s.clip_rect
                        );
                        Some(rect.center())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {label}"));
            for pressed in [true, false] {
                frame(vec![
                    Event::PointerMoved(button),
                    Event::PointerButton {
                        pos: button,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ]);
            }
        };
        click("搜索");
        let EngineCommand::TorrentSearch(Request::Search {
            source,
            keyword,
            after,
            reply,
        }) = commands.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(source, Source::TorrentsCsv);
        assert_eq!(keyword.text(), "Ubuntu");
        assert_eq!(after, None);
        // 所有请求须在首个响应之前发出。
        for expected in [Source::Bitsearch, Source::Knaben, Source::ApiBay] {
            let EngineCommand::TorrentSearch(Request::Search {
                source,
                keyword,
                after,
                reply,
            }) = commands.try_recv().unwrap()
            else {
                panic!()
            };
            assert_eq!(source, expected);
            assert_eq!(keyword.text(), "Ubuntu");
            assert_eq!(after, None);
            reply
                .send(Ok(Page {
                    torrents: vec![],
                    next: None,
                }))
                .unwrap();
        }
        let infohash = Id20::new([5; 20]);
        let hit = Hit {
            infohash,
            name: "Ubuntu 中文版.iso".into(),
            size_bytes: 100,
            seeders: 5,
            leechers: 2,
        };
        let magnet = hit.magnet();
        reply
            .send(Ok(Page {
                torrents: vec![hit],
                next: Some(20),
            }))
            .unwrap();
        click("查人数");
        let EngineCommand::TorrentSearch(Request::Scrape {
            tracker: target,
            input,
            reply,
        }) = commands.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(target, tracker);
        assert_eq!(input, infohash.as_string());
        reply
            .send(Ok(Counts {
                complete: 0,
                incomplete: 2,
            }))
            .unwrap();
        click("复制磁力");
        click("添加下载");
        let EngineCommand::AddLink {
            url,
            mode: AddLinkMode::Bt,
            ..
        } = commands.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(url, magnet);
        click("加载更多");
        let EngineCommand::TorrentSearch(Request::Search { after, reply, .. }) =
            commands.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(after, Some(20));
        click("取消搜索");
        assert!(reply.is_closed());
        assert!(window.activity.contains("做种 0"));
    }
}
