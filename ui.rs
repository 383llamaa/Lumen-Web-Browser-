//! ui.rs: all egui chrome (tab bar, toolbar, bookmarks bar, find bar, side panels).
//! Drawing never mutates browser state directly; it emits `Action`s for app.rs.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Key, RichText};

use crate::app::{Download, DlState, SearchEngine, Settings};
use crate::bookmarks::Bookmarks;
use crate::history::{unix_now, History};
use crate::tabs::{truncate, Tab};

const PURPLE: Color32 = Color32::from_rgb(200, 160, 255);

#[derive(Clone, Copy, PartialEq)]
pub enum Panel {
    History,
    Bookmarks,
    Downloads,
    Settings,
}

pub enum Action {
    NewTab,
    NewPrivateTab,
    NewTabUrl(String, bool),
    CloseTab(usize),
    CloseOthers(usize),
    ClosePrivateTabs,
    SwitchTab(usize),
    NextTab,
    PrevTab,
    TogglePin(usize),
    Duplicate(usize),
    Navigate(String),
    Back,
    Forward,
    Reload,
    Stop,
    ToggleBookmark,
    DeleteBookmark(usize),
    MoveBookmark(usize, i32),
    RenameBookmark(usize, String),
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Find { text: String, backwards: bool },
    ClearFind,
    ClearHistory,
    DeleteHistory(String),
    ClearDownloads,
    OpenPath(PathBuf),
    FocusAddress,
    ToggleFind,
    TogglePanel(Panel),
    SettingsChanged,
}

#[derive(Default)]
pub struct UiState {
    pub address: String,
    pub focus_address: bool,
    pub find_open: bool,
    pub find_text: String,
    pub focus_find: bool,
    pub panel: Option<Panel>,
    pub history_filter: String,
    pub editing: Option<(usize, String)>,
    pub status: Option<(String, Instant)>,
}

impl UiState {
    pub fn toast(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), Instant::now()));
    }
}

pub fn private_visuals() -> egui::Visuals {
    let mut v = egui::Visuals::dark();
    let bg = Color32::from_rgb(28, 16, 48);
    v.panel_fill = bg;
    v.window_fill = bg;
    v.extreme_bg_color = Color32::from_rgb(18, 8, 34);
    v.faint_bg_color = Color32::from_rgb(40, 24, 66);
    v.widgets.noninteractive.bg_fill = bg;
    v.widgets.inactive.bg_fill = Color32::from_rgb(54, 32, 88);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(54, 32, 88);
    v.widgets.hovered.bg_fill = Color32::from_rgb(84, 48, 130);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(84, 48, 130);
    v.widgets.active.bg_fill = Color32::from_rgb(110, 60, 170);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(110, 60, 170);
    v.selection.bg_fill = Color32::from_rgb(123, 64, 196);
    v.hyperlink_color = PURPLE;
    v
}

/// Draws everything; returns the rect left over for the native webview.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    ctx: &egui::Context,
    st: &mut UiState,
    tabs: &[Tab],
    active: usize,
    bookmarks: &Bookmarks,
    history: &History,
    downloads: &[Download],
    settings: &mut Settings,
    actions: &mut Vec<Action>,
) -> egui::Rect {
    let private = tabs.get(active).map_or(false, |t| t.is_private());

    tab_bar(ctx, tabs, active, actions);

    if private {
        let frame = egui::Frame::none()
            .fill(Color32::from_rgb(76, 34, 130))
            .inner_margin(egui::Margin::symmetric(8.0, 3.0));
        egui::TopBottomPanel::top("private_banner").frame(frame).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("PRIVATE TAB: nothing is saved; history, searches, cookies and cache are wiped when this tab closes")
                        .color(Color32::from_rgb(235, 220, 255))
                        .small(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Wipe all private tabs").clicked() {
                        actions.push(Action::ClosePrivateTabs);
                    }
                });
            });
        });
    }

    toolbar(ctx, st, tabs.get(active), bookmarks, private, actions);

    if settings.show_bookmarks_bar && !bookmarks.items.is_empty() {
        egui::TopBottomPanel::top("bookmarks_bar").show(ctx, |ui| {
            egui::ScrollArea::horizontal().id_salt("bm_scroll").show(ui, |ui| {
                ui.horizontal(|ui| {
                    for b in &bookmarks.items {
                        let r = ui.button(truncate(&b.title, 20)).on_hover_text(&b.url);
                        if r.clicked() {
                            actions.push(Action::Navigate(b.url.clone()));
                        }
                        if r.middle_clicked() {
                            actions.push(Action::NewTabUrl(b.url.clone(), false));
                        }
                    }
                });
            });
        });
    }

    if st.find_open {
        find_bar(ctx, st, actions);
    }

    status_bar(ctx, st, tabs);

    if let Some(panel) = st.panel {
        egui::SidePanel::right("side_panel")
            .resizable(true)
            .default_width(320.0)
            .show(ctx, |ui| match panel {
                Panel::History => history_panel(ui, st, history, actions),
                Panel::Bookmarks => bookmarks_panel(ui, st, bookmarks, actions),
                Panel::Downloads => downloads_panel(ui, downloads, actions),
                Panel::Settings => settings_panel(ui, settings, actions),
            });
    }

    egui::CentralPanel::default()
        .frame(egui::Frame::none())
        .show(ctx, |ui| {
            let r = ui.max_rect();
            if tabs.get(active).map_or(false, |t| t.webview.is_none()) {
                ui.centered_and_justified(|ui| {
                    ui.label("Restoring tab…");
                });
            }
            r
        })
        .inner
}

// ───────────────────────── tab bar ─────────────────────────

fn tab_bar(ctx: &egui::Context, tabs: &[Tab], active: usize, actions: &mut Vec<Action>) {
    egui::TopBottomPanel::top("tab_bar").show(ctx, |ui| {
        ui.horizontal(|ui| {
            if ui.button("＋").on_hover_text("New tab (Ctrl+T)").clicked() {
                actions.push(Action::NewTab);
            }
            if ui
                .button(RichText::new("Private").color(PURPLE))
                .on_hover_text("New private tab (Shift+F1)")
                .clicked()
            {
                actions.push(Action::NewPrivateTab);
            }
            ui.separator();
            egui::ScrollArea::horizontal().id_salt("tab_scroll").show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (i, t) in tabs.iter().enumerate() {
                        let mut label = String::new();
                        if t.is_hibernated() {
                            label.push_str("💤 ");
                        }
                        if t.pinned {
                            label.push_str("📌 ");
                            label.push_str(&truncate(&t.display_title(), 6));
                        } else {
                            label.push_str(&truncate(&t.display_title(), 20));
                        }
                        let mut text = RichText::new(label);
                        if t.is_private() {
                            text = text.color(PURPLE);
                        }
                        let resp = ui.selectable_label(i == active, text).on_hover_text(t.display_title());
                        if resp.clicked() {
                            actions.push(Action::SwitchTab(i));
                        }
                        if resp.middle_clicked() {
                            actions.push(Action::CloseTab(i));
                        }
                        resp.context_menu(|ui| {
                            if ui.button(if t.pinned { "Unpin tab" } else { "Pin tab" }).clicked() {
                                actions.push(Action::TogglePin(i));
                                ui.close_menu();
                            }
                            if ui.button("Duplicate tab").clicked() {
                                actions.push(Action::Duplicate(i));
                                ui.close_menu();
                            }
                            if ui.button("Close other tabs").clicked() {
                                actions.push(Action::CloseOthers(i));
                                ui.close_menu();
                            }
                            if ui.button("Close tab").clicked() {
                                actions.push(Action::CloseTab(i));
                                ui.close_menu();
                            }
                        });
                        if !t.pinned && ui.small_button("✕").on_hover_text("Close (Ctrl+W)").clicked() {
                            actions.push(Action::CloseTab(i));
                        }
                        ui.add_space(4.0);
                    }
                });
            });
        });
    });
}

// ───────────────────────── toolbar + omnibox ─────────────────────────

fn panel_button(ui: &mut egui::Ui, st: &UiState, panel: Panel, label: &str, tip: &str, actions: &mut Vec<Action>) {
    if ui.selectable_label(st.panel == Some(panel), label).on_hover_text(tip).clicked() {
        actions.push(Action::TogglePanel(panel));
    }
}

fn toolbar(
    ctx: &egui::Context,
    st: &mut UiState,
    tab: Option<&Tab>,
    bookmarks: &Bookmarks,
    private: bool,
    actions: &mut Vec<Action>,
) {
    egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
        ui.horizontal(|ui| {
            if ui.button("◀").on_hover_text("Back (Alt+←)").clicked() {
                actions.push(Action::Back);
            }
            if ui.button("▶").on_hover_text("Forward (Alt+→)").clicked() {
                actions.push(Action::Forward);
            }
            if tab.map_or(false, |t| t.loading) {
                if ui.button("■").on_hover_text("Stop (Esc)").clicked() {
                    actions.push(Action::Stop);
                }
            } else if ui.button("↻").on_hover_text("Reload (Ctrl+R / F5)").clicked() {
                actions.push(Action::Reload);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                panel_button(ui, st, Panel::Settings, "⚙", "Settings", actions);
                panel_button(ui, st, Panel::Downloads, "⬇", "Downloads", actions);
                panel_button(ui, st, Panel::History, "🕒", "History (Ctrl+H)", actions);
                panel_button(ui, st, Panel::Bookmarks, "📚", "Bookmark manager", actions);
                if ui.button("🔍").on_hover_text("Find in page (Ctrl+F)").clicked() {
                    actions.push(Action::ToggleFind);
                }
                if let Some(t) = tab {
                    if (t.zoom - 1.0).abs() > 0.01 {
                        if ui
                            .small_button(format!("{}%", (t.zoom * 100.0).round()))
                            .on_hover_text("Reset zoom (Ctrl+0)")
                            .clicked()
                        {
                            actions.push(Action::ZoomReset);
                        }
                    }
                }
                if ui.small_button("＋").on_hover_text("Zoom in (Ctrl++)").clicked() {
                    actions.push(Action::ZoomIn);
                }
                if ui.small_button("－").on_hover_text("Zoom out (Ctrl+-)").clicked() {
                    actions.push(Action::ZoomOut);
                }
                let marked = tab.map_or(false, |t| bookmarks.contains(&t.url));
                let star = ui.add_enabled(!private, egui::Button::new(if marked { "★" } else { "☆" }));
                if star.on_hover_text("Bookmark (Ctrl+D)").clicked() {
                    actions.push(Action::ToggleBookmark);
                }

                // Omnibox fills the remaining width.
                let id = egui::Id::new("omnibox");
                let focused = ctx.memory(|m| m.has_focus(id));
                if !focused {
                    if let Some(t) = tab {
                        if st.address != t.url {
                            st.address.clone_from(&t.url);
                        }
                    }
                }
                let hint = if private { "Private search or address" } else { "Search or enter address" };
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut st.address)
                        .id(id)
                        .hint_text(hint)
                        .desired_width(f32::INFINITY),
                );
                if st.focus_address {
                    st.focus_address = false;
                    resp.request_focus();
                    if let Some(mut state) = egui::TextEdit::load_state(ctx, id) {
                        let n = st.address.chars().count();
                        state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                            egui::text::CCursor::new(0),
                            egui::text::CCursor::new(n),
                        )));
                        state.store(ctx, id);
                    }
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    actions.push(Action::Navigate(st.address.clone()));
                }
            });
        });
    });
}

// ───────────────────────── find bar / status bar ─────────────────────────

fn find_bar(ctx: &egui::Context, st: &mut UiState, actions: &mut Vec<Action>) {
    egui::TopBottomPanel::top("find_bar").show(ctx, |ui| {
        ui.horizontal(|ui| {
            ui.label("Find:");
            let id = egui::Id::new("findbox");
            let r = ui.add(egui::TextEdit::singleline(&mut st.find_text).id(id).desired_width(240.0));
            if st.focus_find {
                st.focus_find = false;
                r.request_focus();
            }
            let shift = ui.input(|i| i.modifiers.shift);
            if r.changed() {
                actions.push(Action::Find { text: st.find_text.clone(), backwards: false });
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                actions.push(Action::Find { text: st.find_text.clone(), backwards: shift });
                r.request_focus();
            }
            if ui.button("▲").on_hover_text("Previous").clicked() {
                actions.push(Action::Find { text: st.find_text.clone(), backwards: true });
            }
            if ui.button("▼").on_hover_text("Next").clicked() {
                actions.push(Action::Find { text: st.find_text.clone(), backwards: false });
            }
            if ui.button("✕").clicked() {
                actions.push(Action::ClearFind);
            }
        });
    });
}

fn status_bar(ctx: &egui::Context, st: &mut UiState, tabs: &[Tab]) {
    let expired = st
        .status
        .as_ref()
        .map_or(false, |(_, t)| t.elapsed() > Duration::from_secs(4));
    if expired {
        st.status = None;
    }
    let hibernated = tabs.iter().filter(|t| t.is_hibernated()).count();
    egui::TopBottomPanel::bottom("status_bar").show(ctx, |ui| {
        ui.horizontal(|ui| {
            match &st.status {
                Some((m, _)) => ui.small(m),
                None => ui.small("Ready"),
            };
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.small(format!("{} tabs · {} hibernated", tabs.len(), hibernated));
            });
        });
    });
}

// ───────────────────────── side panels ─────────────────────────

fn age(ts: u64) -> String {
    let d = unix_now().saturating_sub(ts);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86399 => format!("{} h ago", d / 3600),
        _ => format!("{} d ago", d / 86400),
    }
}

fn history_panel(ui: &mut egui::Ui, st: &mut UiState, history: &History, actions: &mut Vec<Action>) {
    ui.heading("History");
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(&mut st.history_filter).hint_text("Search history"));
        if ui.button("Clear all").clicked() {
            actions.push(Action::ClearHistory);
        }
    });
    ui.separator();
    let f = st.history_filter.to_lowercase();
    egui::ScrollArea::vertical().show(ui, |ui| {
        for e in history
            .entries
            .iter()
            .filter(|e| f.is_empty() || e.url.to_lowercase().contains(&f) || e.title.to_lowercase().contains(&f))
            .take(300)
        {
            ui.horizontal(|ui| {
                if ui.small_button("✕").clicked() {
                    actions.push(Action::DeleteHistory(e.url.clone()));
                }
                let name = if e.title.is_empty() { &e.url } else { &e.title };
                let r = ui
                    .link(truncate(name, 38))
                    .on_hover_text(format!("{}\n{} · {} visits", e.url, age(e.visited), e.visits));
                if r.clicked() {
                    actions.push(Action::Navigate(e.url.clone()));
                }
            });
        }
    });
}

fn bookmarks_panel(ui: &mut egui::Ui, st: &mut UiState, bookmarks: &Bookmarks, actions: &mut Vec<Action>) {
    ui.heading("Bookmarks");
    if ui.button("Bookmark current page").clicked() {
        actions.push(Action::ToggleBookmark);
    }
    ui.separator();
    egui::ScrollArea::vertical().show(ui, |ui| {
        for (i, b) in bookmarks.items.iter().enumerate() {
            let editing_this = matches!(&st.editing, Some((ei, _)) if *ei == i);
            ui.horizontal(|ui| {
                if editing_this {
                    let mut done = false;
                    if let Some((_, buf)) = st.editing.as_mut() {
                        let r = ui.text_edit_singleline(buf);
                        if r.lost_focus() && ui.input(|inp| inp.key_pressed(Key::Enter)) {
                            done = true;
                        }
                        if ui.small_button("OK").clicked() {
                            done = true;
                        }
                    }
                    if done {
                        if let Some((_, buf)) = st.editing.take() {
                            actions.push(Action::RenameBookmark(i, buf));
                        }
                    }
                } else {
                    if ui.link(truncate(&b.title, 26)).on_hover_text(&b.url).clicked() {
                        actions.push(Action::Navigate(b.url.clone()));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("✕").clicked() {
                            actions.push(Action::DeleteBookmark(i));
                        }
                        if ui.small_button("▼").clicked() {
                            actions.push(Action::MoveBookmark(i, 1));
                        }
                        if ui.small_button("▲").clicked() {
                            actions.push(Action::MoveBookmark(i, -1));
                        }
                        if ui.small_button("✎").clicked() {
                            st.editing = Some((i, b.title.clone()));
                        }
                    });
                }
            });
        }
    });
}

fn downloads_panel(ui: &mut egui::Ui, downloads: &[Download], actions: &mut Vec<Action>) {
    ui.heading("Downloads");
    if ui.button("Clear list").clicked() {
        actions.push(Action::ClearDownloads);
    }
    ui.separator();
    egui::ScrollArea::vertical().show(ui, |ui| {
        for d in downloads.iter().rev() {
            let name = d
                .path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| d.url.clone());
            ui.group(|ui| {
                ui.label(truncate(&name, 40));
                ui.small(match d.state {
                    DlState::InProgress => "Downloading…",
                    DlState::Done => "Complete",
                    DlState::Failed => "Failed",
                });
                if d.state == DlState::Done {
                    ui.horizontal(|ui| {
                        if ui.small_button("Open").clicked() {
                            actions.push(Action::OpenPath(d.path.clone()));
                        }
                        if ui.small_button("Show folder").clicked() {
                            if let Some(p) = d.path.parent() {
                                actions.push(Action::OpenPath(p.to_path_buf()));
                            }
                        }
                    });
                }
            });
        }
    });
}

fn settings_panel(ui: &mut egui::Ui, s: &mut Settings, actions: &mut Vec<Action>) {
    ui.heading("Settings");
    let mut changed = false;
    ui.label("Hibernate background tabs after (seconds, 0 = never):");
    changed |= ui.add(egui::Slider::new(&mut s.hibernate_secs, 0..=3600)).changed();
    ui.add_space(8.0);
    egui::ComboBox::from_label("Search engine")
        .selected_text(s.search_engine.name())
        .show_ui(ui, |ui| {
            for e in SearchEngine::ALL {
                changed |= ui.selectable_value(&mut s.search_engine, e, e.name()).changed();
            }
        });
    ui.add_space(8.0);
    changed |= ui.checkbox(&mut s.show_bookmarks_bar, "Show bookmarks bar").changed();
    if changed {
        actions.push(Action::SettingsChanged);
    }
}
