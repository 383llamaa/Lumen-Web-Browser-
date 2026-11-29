//! ui.rs: all egui chrome (tab bar, toolbar, bookmarks bar, find bar, side panels).
//! Drawing never mutates browser state directly; it emits `Action`s for app.rs.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Align2, Color32, FontId, Key, RichText, Sense};

use crate::app::{SearchEngine, Settings};
use crate::bookmarks::Bookmarks;
use crate::downloads::{fmt_bytes, fmt_eta, DlId, DlState, Download, DownloadManager};
use crate::groups::{Group, GroupId, PALETTE};
use crate::history::{unix_now, History};
use crate::tabs::{truncate, Tab, TabId};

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
    /// Link opened from a page: lands next to its opener and inherits its group.
    OpenLink { url: String, private: bool, opener: TabId },
    CloseTab(usize),
    CloseOthers(usize),
    ClosePrivateTabs,
    SwitchTab(usize),
    NextTab,
    PrevTab,
    TogglePin(usize),
    Duplicate(usize),
    // tab groups
    NewGroup(usize),
    AddToGroup(usize, GroupId),
    RemoveFromGroup(usize),
    ToggleGroup(GroupId),
    RenameGroup(GroupId, String),
    SetGroupColor(GroupId, usize),
    Ungroup(GroupId),
    CloseGroup(GroupId),
    NewTabInGroup(GroupId),
    HibernateGroup(GroupId),
    ToggleVerticalTabs,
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
    DlPause(DlId),
    DlResume(DlId),
    DlCancel(DlId),
    DlRetry(DlId),
    DlRemove(DlId, bool),
    DlPauseAll,
    DlResumeAll,
    /// Re-trigger the download inside the page so the browser saves it with its own session.
    DlViaBrowser(DlId),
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
    pub rename_group: Option<(GroupId, String)>,
    pub focus_rename: bool,
    pub dl_filter: DlFilter,
    pub dl_search: String,
}

#[derive(Default, Clone, Copy, PartialEq)]
pub enum DlFilter {
    #[default]
    All,
    Active,
    Done,
    Failed,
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
    groups: &[Group],
    downloads: &DownloadManager,
    settings: &mut Settings,
    actions: &mut Vec<Action>,
) -> egui::Rect {
    let private = tabs.get(active).map_or(false, |t| t.is_private());

    if settings.vertical_tabs {
        vertical_tabs(ctx, st, tabs, groups, active, actions);
    } else {
        tab_bar(ctx, st, tabs, groups, active, actions);
    }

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

    toolbar(ctx, st, tabs.get(active), bookmarks, private, downloads.active_count(), actions);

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

    status_bar(ctx, st, tabs, downloads);

    if let Some(panel) = st.panel {
        egui::SidePanel::right("side_panel")
            .resizable(true)
            .default_width(340.0)
            .show(ctx, |ui| match panel {
                Panel::History => history_panel(ui, st, history, actions),
                Panel::Bookmarks => bookmarks_panel(ui, st, bookmarks, actions),
                Panel::Downloads => downloads_panel(ui, st, downloads, actions),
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

// ───────────────────────── tab bar (horizontal) ─────────────────────────

const GROUP_TEXT: Color32 = Color32::from_rgb(20, 20, 28);

fn find_group(groups: &[Group], id: Option<GroupId>) -> Option<&Group> {
    id.and_then(|id| groups.iter().find(|g| g.id == id))
}

fn tab_label(t: &Tab, compact: bool) -> String {
    let mut label = String::new();
    if t.is_hibernated() {
        label.push_str("💤 ");
    }
    if t.pinned {
        label.push_str("📌 ");
        if compact {
            label.push_str(&truncate(&t.display_title(), 6));
        }
    }
    if !(t.pinned && compact) {
        label.push_str(&t.display_title());
    }
    label
}

fn tab_context_menu(ui: &mut egui::Ui, i: usize, t: &Tab, groups: &[Group], actions: &mut Vec<Action>) {
    if ui.button(if t.pinned { "Unpin tab" } else { "Pin tab" }).clicked() {
        actions.push(Action::TogglePin(i));
        ui.close_menu();
    }
    if !t.pinned {
        ui.menu_button("Add to group", |ui| {
            if ui.button("➕ New group").clicked() {
                actions.push(Action::NewGroup(i));
                ui.close_menu();
            }
            for g in groups.iter().filter(|g| Some(g.id) != t.group) {
                if ui.button(RichText::new(format!("● {}", g.label())).color(g.color32())).clicked() {
                    actions.push(Action::AddToGroup(i, g.id));
                    ui.close_menu();
                }
            }
        });
        if t.group.is_some() && ui.button("Remove from group").clicked() {
            actions.push(Action::RemoveFromGroup(i));
            ui.close_menu();
        }
    }
    ui.separator();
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
}

fn group_menu(ui: &mut egui::Ui, st: &mut UiState, g: &Group, actions: &mut Vec<Action>) {
    if ui.button("Rename group").clicked() {
        st.rename_group = Some((g.id, g.name.clone()));
        st.focus_rename = true;
        ui.close_menu();
    }
    ui.horizontal(|ui| {
        for (ci, (name, color)) in PALETTE.iter().enumerate() {
            let mark = if ci == g.color % PALETTE.len() { "◉" } else { "●" };
            if ui.add(egui::Button::new(RichText::new(mark).color(*color)).frame(false)).on_hover_text(*name).clicked() {
                actions.push(Action::SetGroupColor(g.id, ci));
                ui.close_menu();
            }
        }
    });
    ui.separator();
    if ui.button("New tab in group").clicked() {
        actions.push(Action::NewTabInGroup(g.id));
        ui.close_menu();
    }
    if ui.button("Hibernate group").on_hover_text("Unload the pages of this group's background tabs").clicked() {
        actions.push(Action::HibernateGroup(g.id));
        ui.close_menu();
    }
    ui.separator();
    if ui.button("Ungroup").clicked() {
        actions.push(Action::Ungroup(g.id));
        ui.close_menu();
    }
    if ui.button("Close group").clicked() {
        actions.push(Action::CloseGroup(g.id));
        ui.close_menu();
    }
}

/// Group header: click folds/unfolds, right-click for the group menu, inline rename.
fn group_header(
    ui: &mut egui::Ui,
    st: &mut UiState,
    g: &Group,
    count: usize,
    full_width: bool,
    actions: &mut Vec<Action>,
) {
    let renaming = matches!(&st.rename_group, Some((rid, _)) if *rid == g.id);
    if renaming {
        let mut commit = false;
        if let Some((_, buf)) = st.rename_group.as_mut() {
            let width = if full_width { ui.available_width() } else { 110.0 };
            let r = ui.add(egui::TextEdit::singleline(buf).hint_text("Group name").desired_width(width));
            if st.focus_rename {
                st.focus_rename = false;
                r.request_focus();
            }
            commit = r.lost_focus();
        }
        if commit {
            if let Some((id, name)) = st.rename_group.take() {
                actions.push(Action::RenameGroup(id, name));
            }
        }
        return;
    }
    let arrow = if g.collapsed { "▸" } else { "▾" };
    let text = if g.collapsed {
        format!("{arrow} {} ({count})", truncate(g.label(), 18))
    } else {
        format!("{arrow} {}", truncate(g.label(), 18))
    };
    let btn = egui::Button::new(RichText::new(text).color(GROUP_TEXT).strong()).fill(g.color32());
    let resp = if full_width {
        ui.add_sized([ui.available_width(), 22.0], btn)
    } else {
        ui.add(btn)
    };
    if resp.clicked() {
        actions.push(Action::ToggleGroup(g.id));
    }
    resp.on_hover_text("Click to collapse/expand · right-click for options")
        .context_menu(|ui| group_menu(ui, st, g, actions));
}

/// Shared walk over the tab list: emits a header at the start of each group, hides the
/// members of collapsed groups (the active tab stays visible), and calls `row` per tab.
fn for_each_visible_tab<'a>(
    ui: &mut egui::Ui,
    st: &mut UiState,
    tabs: &'a [Tab],
    groups: &[Group],
    active: usize,
    full_width: bool,
    actions: &mut Vec<Action>,
    mut row: impl FnMut(&mut egui::Ui, &mut UiState, usize, &'a Tab, Option<&Group>, &mut Vec<Action>),
) {
    let mut prev: Option<GroupId> = None;
    for (i, t) in tabs.iter().enumerate() {
        let g = find_group(groups, t.group);
        if let Some(g) = g {
            if prev != Some(g.id) {
                let count = tabs.iter().filter(|x| x.group == Some(g.id)).count();
                group_header(ui, st, g, count, full_width, actions);
            }
        }
        prev = g.map(|g| g.id);
        if g.map_or(false, |g| g.collapsed) && i != active {
            continue;
        }
        row(ui, st, i, t, g, actions);
    }
}

fn tab_bar(ctx: &egui::Context, st: &mut UiState, tabs: &[Tab], groups: &[Group], active: usize, actions: &mut Vec<Action>) {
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
            if ui.button("⇥").on_hover_text("Vertical tabs (Ctrl+Shift+E)").clicked() {
                actions.push(Action::ToggleVerticalTabs);
            }
            ui.separator();
            egui::ScrollArea::horizontal().id_salt("tab_scroll").show(ui, |ui| {
                ui.horizontal(|ui| {
                    for_each_visible_tab(ui, st, tabs, groups, active, false, actions, |ui, _st, i, t, g, actions| {
                        let mut text = RichText::new(truncate(&tab_label(t, true), 26));
                        if t.is_private() {
                            text = text.color(PURPLE);
                        }
                        let resp = ui.selectable_label(i == active, text).on_hover_text(t.display_title());
                        if let Some(g) = g {
                            let r = resp.rect;
                            ui.painter().line_segment(
                                [r.left_bottom(), r.right_bottom()],
                                egui::Stroke::new(2.5_f32, g.color32()),
                            );
                        }
                        if resp.clicked() {
                            actions.push(Action::SwitchTab(i));
                        }
                        if resp.middle_clicked() {
                            actions.push(Action::CloseTab(i));
                        }
                        resp.context_menu(|ui| tab_context_menu(ui, i, t, groups, actions));
                        if !t.pinned && ui.small_button("✕").on_hover_text("Close (Ctrl+W)").clicked() {
                            actions.push(Action::CloseTab(i));
                        }
                        ui.add_space(4.0);
                    });
                });
            });
        });
    });
}

// ───────────────────────── tab sidebar (vertical) ─────────────────────────

fn vertical_tabs(ctx: &egui::Context, st: &mut UiState, tabs: &[Tab], groups: &[Group], active: usize, actions: &mut Vec<Action>) {
    egui::SidePanel::left("vtabs")
        .resizable(true)
        .default_width(230.0)
        .width_range(140.0..=420.0)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("＋ Tab").on_hover_text("New tab (Ctrl+T)").clicked() {
                    actions.push(Action::NewTab);
                }
                if ui.button(RichText::new("Private").color(PURPLE)).on_hover_text("New private tab (Shift+F1)").clicked() {
                    actions.push(Action::NewPrivateTab);
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("⇤").on_hover_text("Horizontal tabs (Ctrl+Shift+E)").clicked() {
                        actions.push(Action::ToggleVerticalTabs);
                    }
                });
            });
            ui.separator();
            egui::ScrollArea::vertical().id_salt("vtab_scroll").auto_shrink([false, false]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for_each_visible_tab(ui, st, tabs, groups, active, true, actions, |ui, _st, i, t, g, actions| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        let close_w = if t.pinned { 0.0 } else { 24.0 };
                        let w = (ui.available_width() - close_w - 2.0).max(60.0);
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 26.0), Sense::click());
                        let selected = i == active;
                        if selected {
                            ui.painter().rect_filled(rect, 4.0, ui.visuals().selection.bg_fill.linear_multiply(0.55));
                        } else if resp.hovered() {
                            ui.painter().rect_filled(rect, 4.0, ui.visuals().widgets.hovered.weak_bg_fill);
                        }
                        if let Some(g) = g {
                            ui.painter().rect_filled(
                                egui::Rect::from_min_size(rect.left_top(), egui::vec2(4.0, rect.height())),
                                2.0,
                                g.color32(),
                            );
                        }
                        let color = if t.is_private() {
                            PURPLE
                        } else if t.is_hibernated() {
                            ui.visuals().weak_text_color()
                        } else {
                            ui.visuals().text_color()
                        };
                        let max_chars = (((w - 18.0) / 7.0) as usize).max(4);
                        ui.painter().text(
                            rect.left_center() + egui::vec2(10.0, 0.0),
                            Align2::LEFT_CENTER,
                            truncate(&tab_label(t, false), max_chars),
                            FontId::proportional(13.0),
                            color,
                        );
                        let resp = resp.on_hover_text(t.display_title());
                        if resp.clicked() {
                            actions.push(Action::SwitchTab(i));
                        }
                        if resp.middle_clicked() {
                            actions.push(Action::CloseTab(i));
                        }
                        resp.context_menu(|ui| tab_context_menu(ui, i, t, groups, actions));
                        if !t.pinned && ui.small_button("✕").on_hover_text("Close (Ctrl+W)").clicked() {
                            actions.push(Action::CloseTab(i));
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
    dl_active: usize,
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
                let dl_label = if dl_active > 0 { format!("⬇ {dl_active}") } else { "⬇".to_string() };
                panel_button(ui, st, Panel::Downloads, &dl_label, "Downloads (Ctrl+J)", actions);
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

fn status_bar(ctx: &egui::Context, st: &mut UiState, tabs: &[Tab], downloads: &DownloadManager) {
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
                if downloads.active_count() > 0 {
                    ui.separator();
                    ui.small(format!(
                        "⬇ {} · {}/s",
                        downloads.active_count(),
                        fmt_bytes(downloads.total_speed() as u64)
                    ));
                }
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

fn dl_matches(d: &Download, filter: DlFilter, needle: &str) -> bool {
    let by_state = match filter {
        DlFilter::All => true,
        DlFilter::Active => matches!(d.state, DlState::Queued | DlState::Downloading | DlState::Paused),
        DlFilter::Done => d.state == DlState::Done,
        DlFilter::Failed => matches!(d.state, DlState::Failed(_) | DlState::Cancelled),
    };
    by_state && (needle.is_empty() || d.name().to_lowercase().contains(needle) || d.url.to_lowercase().contains(needle))
}

fn download_card(ui: &mut egui::Ui, d: &Download, actions: &mut Vec<Action>) {
    ui.group(|ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(RichText::new(truncate(&d.name(), 34)).strong()).on_hover_text(&d.url);
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let (text, color) = match &d.state {
                    DlState::Queued => ("Queued", Color32::GRAY),
                    DlState::Downloading => ("Downloading", Color32::from_rgb(90, 160, 240)),
                    DlState::Paused => ("Paused", Color32::from_rgb(230, 190, 70)),
                    DlState::Done => ("Complete", Color32::from_rgb(90, 200, 120)),
                    DlState::Failed(_) => ("Failed", Color32::from_rgb(230, 90, 90)),
                    DlState::Cancelled => ("Cancelled", Color32::GRAY),
                };
                ui.label(RichText::new(text).small().color(color));
            });
        });

        // progress
        match (&d.state, d.fraction()) {
            (DlState::Done, _) | (DlState::Cancelled, _) => {}
            (_, Some(f)) => {
                ui.add(egui::ProgressBar::new(f).show_percentage());
            }
            (DlState::Downloading, None) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.small("Size unknown");
                });
            }
            _ => {}
        }

        // details
        let mut bits: Vec<String> = Vec::new();
        match (&d.state, d.total) {
            (DlState::Done, Some(t)) => bits.push(fmt_bytes(t)),
            (DlState::Done, None) => {
                if d.received > 0 {
                    bits.push(fmt_bytes(d.received));
                }
            }
            (_, Some(t)) => bits.push(format!("{} / {}", fmt_bytes(d.received), fmt_bytes(t))),
            (_, None) if d.received > 0 => bits.push(fmt_bytes(d.received)),
            _ => {}
        }
        if d.state == DlState::Downloading && d.speed >= 1.0 {
            bits.push(format!("{}/s", fmt_bytes(d.speed as u64)));
        }
        if let Some(eta) = d.eta_secs() {
            bits.push(format!("{} left", fmt_eta(eta)));
        }
        if d.state == DlState::Paused && !d.resumable && d.received > 0 {
            bits.push("restarts from 0 on resume".into());
        }
        if d.is_finished() {
            bits.push(age(d.added));
        }
        if let DlState::Failed(msg) = &d.state {
            ui.small(RichText::new(truncate(msg, 60)).color(Color32::from_rgb(230, 120, 120)));
        }
        if !bits.is_empty() {
            ui.small(bits.join(" · "));
        }

        // buttons
        ui.horizontal_wrapped(|ui| match &d.state {
            DlState::Downloading | DlState::Queued if d.native => {}
            DlState::Downloading => {
                if ui.small_button("⏸ Pause").clicked() {
                    actions.push(Action::DlPause(d.id));
                }
                if ui.small_button("✕ Cancel").clicked() {
                    actions.push(Action::DlCancel(d.id));
                }
            }
            DlState::Queued => {
                if ui.small_button("✕ Cancel").clicked() {
                    actions.push(Action::DlCancel(d.id));
                }
            }
            DlState::Paused => {
                if ui.small_button("▶ Resume").clicked() {
                    actions.push(Action::DlResume(d.id));
                }
                if ui.small_button("✕ Cancel").clicked() {
                    actions.push(Action::DlCancel(d.id));
                }
            }
            DlState::Done => {
                if ui.small_button("Open").clicked() {
                    actions.push(Action::OpenPath(d.path.clone()));
                }
                if ui.small_button("Show folder").clicked() {
                    if let Some(p) = d.path.parent() {
                        actions.push(Action::OpenPath(p.to_path_buf()));
                    }
                }
                if ui.small_button("Copy link").clicked() {
                    ui.ctx().copy_text(d.url.clone());
                }
                if ui.small_button("Delete file").on_hover_text("Remove from the list and delete from disk").clicked() {
                    actions.push(Action::DlRemove(d.id, true));
                }
                if ui.small_button("Remove").on_hover_text("Remove from the list, keep the file").clicked() {
                    actions.push(Action::DlRemove(d.id, false));
                }
            }
            DlState::Failed(_) | DlState::Cancelled => {
                if !d.native && ui.small_button("↻ Retry").clicked() {
                    actions.push(Action::DlRetry(d.id));
                }
                if !d.native && d.source_tab.is_some() && ui.small_button("Download in browser").on_hover_text("Let the page download it with your sign-in").clicked() {
                    actions.push(Action::DlViaBrowser(d.id));
                }
                if ui.small_button("Copy link").clicked() {
                    ui.ctx().copy_text(d.url.clone());
                }
                if ui.small_button("Remove").clicked() {
                    actions.push(Action::DlRemove(d.id, false));
                }
            }
        });
    });
}

fn downloads_panel(ui: &mut egui::Ui, st: &mut UiState, dm: &DownloadManager, actions: &mut Vec<Action>) {
    ui.heading("Downloads");
    let active = dm.active_count();
    ui.small(if active > 0 {
        format!("{active} active · {}/s total", fmt_bytes(dm.total_speed() as u64))
    } else {
        "No active downloads".to_string()
    });
    ui.horizontal_wrapped(|ui| {
        if ui.small_button("⏸ Pause all").clicked() {
            actions.push(Action::DlPauseAll);
        }
        if ui.small_button("▶ Resume all").clicked() {
            actions.push(Action::DlResumeAll);
        }
        if ui.small_button("Clear finished").clicked() {
            actions.push(Action::ClearDownloads);
        }
        if ui.small_button("Open folder").clicked() {
            actions.push(Action::OpenPath(dm.dir().to_path_buf()));
        }
    });
    ui.horizontal(|ui| {
        for (f, label) in [
            (DlFilter::All, "All"),
            (DlFilter::Active, "Active"),
            (DlFilter::Done, "Done"),
            (DlFilter::Failed, "Failed"),
        ] {
            ui.selectable_value(&mut st.dl_filter, f, label);
        }
    });
    ui.add(egui::TextEdit::singleline(&mut st.dl_search).hint_text("Search downloads").desired_width(f32::INFINITY));
    ui.separator();
    let needle = st.dl_search.to_lowercase();
    let mut shown = 0;
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        for d in dm.items.iter().rev().filter(|d| dl_matches(d, st.dl_filter, &needle)) {
            shown += 1;
            download_card(ui, d, actions);
        }
        if shown == 0 {
            ui.add_space(8.0);
            ui.label(RichText::new("Nothing here yet").weak());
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
    changed |= ui.checkbox(&mut s.vertical_tabs, "Vertical tabs (Ctrl+Shift+E)").changed();

    ui.add_space(12.0);
    ui.heading("Downloads");
    ui.label("Save to (empty = default downloads folder):");
    let r = ui.text_edit_singleline(&mut s.download_dir);
    if r.lost_focus() {
        changed = true;
    }
    ui.add_space(4.0);
    ui.label("Simultaneous downloads:");
    changed |= ui.add(egui::Slider::new(&mut s.max_downloads, 1..=8)).changed();
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("Speed limit:");
        changed |= ui
            .add(egui::DragValue::new(&mut s.speed_limit_kbps).range(0..=1_000_000).speed(10.0).suffix(" KB/s"))
            .on_hover_text("Shared by all running downloads. 0 = unlimited")
            .changed();
    });
    if changed {
        actions.push(Action::SettingsChanged);
    }
}
