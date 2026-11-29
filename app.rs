//! app.rs: application state, event loop, hibernation, private-mode lifecycle.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use serde::{Deserialize, Serialize};
use wry::WebContext;
use zeroize::Zeroize;

use crate::bookmarks::Bookmarks;
use crate::downloads::{DownloadManager, Notice};
use crate::groups::{self, Group, GroupId, PALETTE};
use crate::history::{app_dir, save_json, load_json, History};
use crate::tabs::{self, is_navigable, AppEvent, EventSink, Resolved, Tab};
use crate::ui::{self, Action, Panel, UiState};

// ───────────────────────── settings / downloads ─────────────────────────

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
pub enum SearchEngine {
    DuckDuckGo,
    Google,
    Bing,
    Brave,
}

impl SearchEngine {
    pub const ALL: [SearchEngine; 4] =
        [SearchEngine::DuckDuckGo, SearchEngine::Google, SearchEngine::Bing, SearchEngine::Brave];

    pub fn name(&self) -> &'static str {
        match self {
            Self::DuckDuckGo => "DuckDuckGo",
            Self::Google => "Google",
            Self::Bing => "Bing",
            Self::Brave => "Brave Search",
        }
    }

    pub fn template(&self) -> &'static str {
        match self {
            Self::DuckDuckGo => "https://duckduckgo.com/?q=",
            Self::Google => "https://www.google.com/search?q=",
            Self::Bing => "https://www.bing.com/search?q=",
            Self::Brave => "https://search.brave.com/search?q=",
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Settings {
    pub hibernate_secs: u64,
    pub search_engine: SearchEngine,
    pub show_bookmarks_bar: bool,
    pub vertical_tabs: bool,
    /// Empty = the system downloads folder.
    pub download_dir: String,
    pub max_downloads: usize,
    /// Shared bandwidth cap across running downloads, KB/s. 0 = unlimited.
    pub speed_limit_kbps: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hibernate_secs: 300,
            search_engine: SearchEngine::DuckDuckGo,
            show_bookmarks_bar: true,
            vertical_tabs: false,
            download_dir: String::new(),
            max_downloads: 3,
            speed_limit_kbps: 0,
        }
    }
}

fn resolve_download_dir(settings: &Settings) -> PathBuf {
    let dir = if settings.download_dir.trim().is_empty() {
        dirs::download_dir().unwrap_or_else(|| app_dir().join("downloads"))
    } else {
        PathBuf::from(settings.download_dir.trim())
    };
    let _ = fs::create_dir_all(&dir);
    dir
}

// ───────────────────────── app ─────────────────────────

pub struct BrowserApp {
    // Declaration order = drop order: tabs (webviews) must die before shared_ctx.
    tabs: Vec<Tab>,
    groups: Vec<Group>,
    next_group: GroupId,
    active: usize,
    next_id: u64,
    rx: Receiver<AppEvent>,
    sink: EventSink,
    history: History,
    bookmarks: Bookmarks,
    settings: Settings,
    ui: UiState,
    downloads: DownloadManager,
    download_dir: PathBuf, // used by webview-native downloads (blob:/data:)
    content_rect: egui::Rect,
    applied_rect: Option<egui::Rect>,
    webview_visible: bool,
    theme_private: Option<bool>,
    last_flush: Instant,
    shared_ctx: WebContext,
}

#[cfg(target_os = "linux")]
fn pump_gtk() {
    while gtk::events_pending() {
        gtk::main_iteration_do(false);
    }
}
#[cfg(not(target_os = "linux"))]
fn pump_gtk() {}

#[cfg(target_os = "linux")]
const REPAINT: Duration = Duration::from_millis(33); // WebKitGTK needs the GTK loop pumped
#[cfg(not(target_os = "linux"))]
const REPAINT: Duration = Duration::from_millis(500);

fn open_path(p: &Path) {
    #[cfg(target_os = "windows")]
    let cmd = "explorer";
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = "xdg-open";
    let _ = std::process::Command::new(cmd).arg(p).spawn();
}

impl BrowserApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (tx, rx) = mpsc::channel();
        let sink = EventSink::new(tx, cc.egui_ctx.clone());
        let dir = app_dir();
        let webdata = dir.join("webdata");
        let _ = fs::create_dir_all(&webdata);
        let settings: Settings = load_json("settings.json");
        let download_dir = resolve_download_dir(&settings);
        let wake_ctx = cc.egui_ctx.clone();
        let mut downloads = DownloadManager::new(download_dir.clone(), Arc::new(move || wake_ctx.request_repaint()));
        downloads.configure(download_dir.clone(), settings.max_downloads, settings.speed_limit_kbps);
        cc.egui_ctx.set_visuals(egui::Visuals::dark());

        Self {
            tabs: Vec::new(),
            groups: Vec::new(),
            next_group: 1,
            active: 0,
            next_id: 1,
            rx,
            sink,
            history: History::load(),
            bookmarks: Bookmarks::load(),
            settings,
            ui: UiState::default(),
            downloads,
            download_dir,
            content_rect: egui::Rect::from_min_size(egui::pos2(0.0, 110.0), egui::vec2(800.0, 500.0)),
            applied_rect: None,
            webview_visible: true,
            theme_private: None,
            last_flush: Instant::now(),
            shared_ctx: WebContext::new(Some(webdata)),
        }
    }

    // ───────── tab management ─────────

    fn add_tab(&mut self, frame: &eframe::Frame, url: String, private: bool, at: Option<usize>) {
        self.add_tab_in(frame, url, private, at, None);
    }

    fn add_tab_in(&mut self, frame: &eframe::Frame, url: String, private: bool, at: Option<usize>, group: Option<GroupId>) {
        let id = self.next_id;
        self.next_id += 1;
        let blank = url.is_empty();
        let idx = at.unwrap_or(self.tabs.len()).min(self.tabs.len());
        let mut tab = Tab::new(id, url, private);
        tab.group = group;
        self.tabs.insert(idx, tab);
        self.switch_to(frame, idx);
        if blank {
            self.ui.focus_address = true;
        }
    }

    /// Show tab `idx`, hide the rest, and (re)create its webview if it was hibernated.
    fn switch_to(&mut self, frame: &eframe::Frame, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        if let Some(old) = self.tabs.get_mut(self.active) {
            old.last_active = Instant::now();
        }
        for (i, t) in self.tabs.iter().enumerate() {
            if i != idx {
                if let Some(w) = &t.webview {
                    let _ = w.set_visible(false);
                }
            }
        }
        self.active = idx;
        let rect = self.content_rect;
        let tab = &mut self.tabs[idx];
        tab.last_active = Instant::now();
        match tab.ensure_webview(frame, &mut self.shared_ctx, &self.sink, rect, &self.download_dir) {
            Ok(()) => {
                if let Some(w) = &tab.webview {
                    let _ = w.set_bounds(tabs::to_rect(rect));
                    let _ = w.set_visible(true);
                }
                tab.apply_zoom();
                self.webview_visible = true;
            }
            Err(e) => self.ui.toast(format!("Could not create webview: {e}")),
        }
        self.ui.find_open = false;
    }

    fn close_tab(&mut self, frame: &eframe::Frame, ctx: &egui::Context, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        let was_private = self.tabs[idx].is_private();
        let was_active = idx == self.active;
        let closed = self.tabs.remove(idx);
        drop(closed); // Tab::drop → webview, ephemeral context dir, zeroized session
        self.gc_groups();
        if was_private {
            self.scrub_private_ui(ctx);
            self.ui.toast("Private tab closed: session wiped");
        }
        if self.tabs.is_empty() {
            return; // update() opens a fresh blank tab
        }
        if idx < self.active {
            self.active -= 1;
        } else if was_active {
            let n = idx.min(self.tabs.len() - 1);
            self.switch_to(frame, n);
        }
    }

    /// Remove traces of private typing from UI state (address, find box, egui undo history).
    fn scrub_private_ui(&mut self, ctx: &egui::Context) {
        self.ui.address.zeroize();
        self.ui.find_text.zeroize();
        if let Some((_, buf)) = self.ui.editing.as_mut() {
            buf.zeroize();
        }
        ctx.data_mut(|d| {
            d.remove::<egui::text_edit::TextEditState>(egui::Id::new("omnibox"));
            d.remove::<egui::text_edit::TextEditState>(egui::Id::new("findbox"));
        });
    }

    /// Drop groups that no longer have any tab.
    fn gc_groups(&mut self) {
        let tabs = &self.tabs;
        self.groups.retain(|g| tabs.iter().any(|t| t.group == Some(g.id)));
    }

    /// Keep pinned tabs first and group members contiguous, without losing the active tab.
    fn regroup(&mut self) {
        let active_id = self.tabs.get(self.active).map(|t| t.id);
        groups::normalize(&mut self.tabs, |t| t.pinned, |t| t.group);
        if let Some(id) = active_id {
            if let Some(p) = self.tabs.iter().position(|t| t.id == id) {
                self.active = p;
            }
        }
        self.gc_groups();
    }

    fn apply_download_settings(&mut self) {
        self.download_dir = resolve_download_dir(&self.settings);
        self.downloads.configure(
            self.download_dir.clone(),
            self.settings.max_downloads,
            self.settings.speed_limit_kbps,
        );
    }

    fn hibernate_idle(&mut self) {
        let secs = self.settings.hibernate_secs;
        if secs == 0 {
            return;
        }
        let limit = Duration::from_secs(secs);
        let active = self.active;
        for (i, t) in self.tabs.iter_mut().enumerate() {
            if i != active {
                t.maybe_hibernate(limit);
            }
        }
    }

    fn eval(&self, js: &str) {
        if let Some(t) = self.tabs.get(self.active) {
            t.eval(js);
        }
    }

    fn zoom(&mut self, delta: Option<f64>) {
        if let Some(t) = self.tabs.get_mut(self.active) {
            t.zoom = match delta {
                Some(d) => (((t.zoom + d) * 100.0).round() / 100.0).clamp(0.25, 5.0),
                None => 1.0,
            };
            t.apply_zoom();
        }
    }

    // ───────── events from webviews ─────────

    fn drain_events(&mut self) -> Vec<Action> {
        let mut actions = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                AppEvent::Title(id, title) => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
                        if !t.is_private() {
                            self.history.set_title(&t.url, &title);
                        }
                        t.title = title;
                    }
                }
                AppEvent::Navigated(id, url) => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
                        if is_navigable(&url) {
                            if let Some(s) = t.session.as_mut() {
                                s.record_nav(url.clone());
                            }
                            t.url = url;
                        }
                    }
                }
                AppEvent::Started(id, _) => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
                        t.loading = true;
                    }
                }
                AppEvent::Loaded(id, url) => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
                        t.loading = false;
                        if is_navigable(&url) {
                            t.url = url.clone();
                            match t.session.as_mut() {
                                Some(s) => s.record_visit(&url),
                                None => self.history.record(&url, &t.title),
                            }
                        }
                        if let Some(y) = t.pending_scroll.take() {
                            t.eval(&format!("window.scrollTo(0,{y});"));
                        }
                        if (t.zoom - 1.0).abs() > f64::EPSILON {
                            t.apply_zoom();
                        }
                    }
                }
                AppEvent::Scroll(id, y, href) => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
                        t.scroll_y = y;
                        if is_navigable(&href) {
                            t.url = href;
                        }
                    }
                }
                AppEvent::Shortcut(id, cmd) => {
                    if self.tabs.get(self.active).map_or(false, |t| t.id == id) {
                        match cmd.as_str() {
                            "newtab" => actions.push(Action::NewTab),
                            "closetab" => actions.push(Action::CloseTab(self.active)),
                            "focusurl" => actions.push(Action::FocusAddress),
                            "bookmark" => actions.push(Action::ToggleBookmark),
                            "find" => actions.push(Action::ToggleFind),
                            "reload" => actions.push(Action::Reload),
                            "nexttab" => actions.push(Action::NextTab),
                            "prevtab" => actions.push(Action::PrevTab),
                            "zoomin" => actions.push(Action::ZoomIn),
                            "zoomout" => actions.push(Action::ZoomOut),
                            "zoomreset" => actions.push(Action::ZoomReset),
                            "private" => actions.push(Action::NewPrivateTab),
                            "vtabs" => actions.push(Action::ToggleVerticalTabs),
                            "newgroup" => actions.push(Action::NewGroup(self.active)),
                            "downloads" => actions.push(Action::TogglePanel(Panel::Downloads)),
                            "history" => actions.push(Action::TogglePanel(Panel::History)),
                            _ => {}
                        }
                    }
                }
                AppEvent::NewWindow(id, url) => {
                    let private = self.tabs.iter().find(|t| t.id == id).map_or(false, |t| t.is_private());
                    actions.push(Action::OpenLink { url, private, opener: id });
                }
                AppEvent::DownloadRequest { tab, url, suggested } => {
                    let referrer = self
                        .tabs
                        .iter()
                        .find(|t| t.id == tab)
                        .filter(|t| is_navigable(&t.url))
                        .map(|t| t.url.clone())
                        .unwrap_or_default();
                    self.ui.toast(format!("Downloading {}", tabs::truncate(&suggested, 40)));
                    self.downloads.add(url, referrer, suggested, Some(tab));
                }
                AppEvent::DownloadStarted { url, path } => {
                    self.ui.toast("Download started");
                    self.downloads.add_native(url, path);
                }
                AppEvent::DownloadDone { url, path, success } => {
                    if let Some(n) = self.downloads.finish_native(&url, path, success) {
                        self.notify(n);
                    }
                }
            }
        }
        actions
    }

    // ───────── keyboard (when the egui chrome has focus) ─────────

    fn keyboard(&self, ctx: &egui::Context) -> Vec<Action> {
        use egui::{Key, Modifiers as M};
        let mut a = Vec::new();
        let find_open = self.ui.find_open;
        ctx.input_mut(|i| {
            // Shift-modified shortcuts first so the plain variants below can't swallow them.
            if i.consume_key(M { shift: true, ..M::COMMAND }, Key::E) {
                a.push(Action::ToggleVerticalTabs);
            }
            if i.consume_key(M { shift: true, ..M::COMMAND }, Key::G) {
                a.push(Action::NewGroup(self.active));
            }
            if i.consume_key(M::SHIFT, Key::F1) {
                a.push(Action::NewPrivateTab);
            }
            if i.consume_key(M::COMMAND, Key::T) {
                a.push(Action::NewTab);
            }
            if i.consume_key(M::COMMAND, Key::W) {
                a.push(Action::CloseTab(self.active));
            }
            if i.consume_key(M { shift: true, ..M::CTRL }, Key::Tab) {
                a.push(Action::PrevTab);
            } else if i.consume_key(M::CTRL, Key::Tab) {
                a.push(Action::NextTab);
            }
            if i.consume_key(M::COMMAND, Key::L) {
                a.push(Action::FocusAddress);
            }
            if i.consume_key(M::COMMAND, Key::D) {
                a.push(Action::ToggleBookmark);
            }
            if i.consume_key(M::COMMAND, Key::F) {
                a.push(Action::ToggleFind);
            }
            if i.consume_key(M::COMMAND, Key::R) || i.consume_key(M::NONE, Key::F5) {
                a.push(Action::Reload);
            }
            if i.consume_key(M::COMMAND, Key::H) {
                a.push(Action::TogglePanel(Panel::History));
            }
            if i.consume_key(M::COMMAND, Key::J) {
                a.push(Action::TogglePanel(Panel::Downloads));
            }
            if i.consume_key(M::COMMAND, Key::Equals) || i.consume_key(M::COMMAND, Key::Plus) {
                a.push(Action::ZoomIn);
            }
            if i.consume_key(M::COMMAND, Key::Minus) {
                a.push(Action::ZoomOut);
            }
            if i.consume_key(M::COMMAND, Key::Num0) {
                a.push(Action::ZoomReset);
            }
            if i.consume_key(M::ALT, Key::ArrowLeft) {
                a.push(Action::Back);
            }
            if i.consume_key(M::ALT, Key::ArrowRight) {
                a.push(Action::Forward);
            }
            if i.consume_key(M::NONE, Key::Escape) {
                a.push(if find_open { Action::ClearFind } else { Action::Stop });
            }
        });
        a
    }

    fn notify(&mut self, n: Notice) {
        match n {
            Notice::Completed(name) => self.ui.toast(format!("Downloaded {}", tabs::truncate(&name, 40))),
            Notice::Failed(name, why) => {
                self.ui.toast(format!("Download failed: {} ({})", tabs::truncate(&name, 30), why))
            }
        }
    }

    // ───────── action dispatch ─────────

    fn apply(&mut self, ctx: &egui::Context, frame: &eframe::Frame, action: Action) {
        match action {
            Action::NewTab => self.add_tab(frame, String::new(), false, None),
            Action::NewPrivateTab => self.add_tab(frame, String::new(), true, None),
            Action::NewTabUrl(url, private) => self.add_tab(frame, url, private, None),
            Action::OpenLink { url, private, opener } => {
                // Next to the opener, in the opener's group (if any).
                let from = self.tabs.iter().position(|t| t.id == opener);
                let group = from.and_then(|i| self.tabs[i].group);
                self.add_tab_in(frame, url, private, from.map(|i| i + 1), group);
            }
            Action::CloseTab(i) => self.close_tab(frame, ctx, i),
            Action::CloseOthers(keep) => {
                let keep_id = self.tabs.get(keep).map(|t| t.id);
                let ids: Vec<u64> = self
                    .tabs
                    .iter()
                    .filter(|t| Some(t.id) != keep_id && !t.pinned)
                    .map(|t| t.id)
                    .collect();
                for id in ids {
                    if let Some(p) = self.tabs.iter().position(|t| t.id == id) {
                        self.close_tab(frame, ctx, p);
                    }
                }
            }
            Action::ClosePrivateTabs => {
                while let Some(p) = self.tabs.iter().rposition(|t| t.is_private()) {
                    self.close_tab(frame, ctx, p);
                }
            }
            Action::SwitchTab(i) => {
                if i != self.active {
                    self.switch_to(frame, i);
                }
            }
            Action::NextTab => {
                if !self.tabs.is_empty() {
                    let n = (self.active + 1) % self.tabs.len();
                    self.switch_to(frame, n);
                }
            }
            Action::PrevTab => {
                if !self.tabs.is_empty() {
                    let n = (self.active + self.tabs.len() - 1) % self.tabs.len();
                    self.switch_to(frame, n);
                }
            }
            Action::TogglePin(i) => {
                if let Some(t) = self.tabs.get_mut(i) {
                    t.pinned = !t.pinned;
                    if t.pinned {
                        t.group = None; // pinned tabs live outside groups
                    }
                }
                self.regroup(); // pinned tabs go first
            }
            Action::NewGroup(i) => {
                if self.tabs.get(i).map_or(false, |t| !t.pinned) {
                    let id = self.next_group;
                    self.next_group += 1;
                    self.groups.push(Group {
                        id,
                        name: String::new(),
                        color: (id as usize - 1) % PALETTE.len(),
                        collapsed: false,
                    });
                    self.tabs[i].group = Some(id);
                    self.regroup();
                    self.ui.rename_group = Some((id, String::new()));
                    self.ui.focus_rename = true;
                } else {
                    self.ui.toast("Pinned tabs can't be grouped");
                }
            }
            Action::AddToGroup(i, gid) => {
                if self.groups.iter().any(|g| g.id == gid) {
                    if let Some(t) = self.tabs.get_mut(i).filter(|t| !t.pinned) {
                        t.group = Some(gid);
                        self.regroup();
                    }
                }
            }
            Action::RemoveFromGroup(i) => {
                if let Some(t) = self.tabs.get_mut(i) {
                    t.group = None;
                    self.regroup();
                }
            }
            Action::ToggleGroup(gid) => {
                if let Some(g) = self.groups.iter_mut().find(|g| g.id == gid) {
                    g.collapsed = !g.collapsed;
                }
            }
            Action::RenameGroup(gid, name) => {
                if let Some(g) = self.groups.iter_mut().find(|g| g.id == gid) {
                    g.name = name.trim().to_string();
                }
            }
            Action::SetGroupColor(gid, c) => {
                if let Some(g) = self.groups.iter_mut().find(|g| g.id == gid) {
                    g.color = c % PALETTE.len();
                }
            }
            Action::Ungroup(gid) => {
                for t in self.tabs.iter_mut().filter(|t| t.group == Some(gid)) {
                    t.group = None;
                }
                self.gc_groups();
            }
            Action::CloseGroup(gid) => {
                let ids: Vec<u64> = self.tabs.iter().filter(|t| t.group == Some(gid)).map(|t| t.id).collect();
                for id in ids {
                    if let Some(p) = self.tabs.iter().position(|t| t.id == id) {
                        self.close_tab(frame, ctx, p);
                    }
                }
            }
            Action::NewTabInGroup(gid) => {
                if let Some(last) = self.tabs.iter().rposition(|t| t.group == Some(gid)) {
                    self.add_tab_in(frame, String::new(), false, Some(last + 1), Some(gid));
                }
            }
            Action::HibernateGroup(gid) => {
                let active = self.active;
                let mut n = 0;
                for (i, t) in self.tabs.iter_mut().enumerate() {
                    if i != active && t.group == Some(gid) && t.force_hibernate() {
                        n += 1;
                    }
                }
                self.ui.toast(format!("Hibernated {n} tab{}", if n == 1 { "" } else { "s" }));
            }
            Action::ToggleVerticalTabs => {
                self.settings.vertical_tabs = !self.settings.vertical_tabs;
                save_json("settings.json", &self.settings);
            }
            Action::Duplicate(i) => {
                if let Some(t) = self.tabs.get(i) {
                    let (url, private) = (t.url.clone(), t.is_private());
                    self.add_tab(frame, url, private, Some(i + 1));
                }
            }
            Action::Navigate(text) => {
                let template = self.settings.search_engine.template();
                if let Some(res) = tabs::resolve(&text, template) {
                    let (url, query) = match res {
                        Resolved::Url(u) => (u, None),
                        Resolved::Search { query, url } => (url, Some(query)),
                    };
                    if let Some(t) = self.tabs.get_mut(self.active) {
                        if let (Some(q), Some(s)) = (query, t.session.as_mut()) {
                            s.record_search(q); // private searches: RAM only
                        }
                        t.navigate(&url);
                    }
                }
            }
            Action::Back => self.eval("history.back()"),
            Action::Forward => self.eval("history.forward()"),
            Action::Reload => self.eval("location.reload()"),
            Action::Stop => {
                self.eval("window.stop()");
                if let Some(t) = self.tabs.get_mut(self.active) {
                    t.loading = false;
                }
            }
            Action::ToggleBookmark => {
                let info = self
                    .tabs
                    .get(self.active)
                    .map(|t| (t.url.clone(), t.display_title(), t.is_private()));
                if let Some((url, title, private)) = info {
                    if private {
                        self.ui.toast("Bookmarks are disabled in private tabs");
                    } else if !url.is_empty() {
                        let added = self.bookmarks.toggle(&url, &title);
                        self.ui.toast(if added { "Bookmark added" } else { "Bookmark removed" });
                    }
                }
            }
            Action::DeleteBookmark(i) => self.bookmarks.remove(i),
            Action::MoveBookmark(i, d) => self.bookmarks.move_by(i, d),
            Action::RenameBookmark(i, t) => self.bookmarks.rename(i, t),
            Action::ZoomIn => self.zoom(Some(0.1)),
            Action::ZoomOut => self.zoom(Some(-0.1)),
            Action::ZoomReset => self.zoom(None),
            Action::Find { text, backwards } => {
                if !text.is_empty() {
                    let lit = serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".into());
                    self.eval(&format!("window.find({lit}, false, {backwards}, true, false, false, false);"));
                }
            }
            Action::ClearFind => {
                self.eval("window.getSelection().removeAllRanges();");
                self.ui.find_open = false;
                self.ui.find_text.zeroize();
            }
            Action::ClearHistory => self.history.clear(),
            Action::DeleteHistory(url) => self.history.remove_url(&url),
            Action::ClearDownloads => self.downloads.clear_finished(),
            Action::DlPause(id) => self.downloads.pause(id),
            Action::DlResume(id) => self.downloads.resume(id),
            Action::DlCancel(id) => self.downloads.cancel(id),
            Action::DlRetry(id) => self.downloads.retry(id),
            Action::DlRemove(id, delete_file) => self.downloads.remove(id, delete_file),
            Action::DlPauseAll => self.downloads.pause_all(),
            Action::DlResumeAll => self.downloads.resume_all(),
            Action::DlViaBrowser(id) => {
                let info = self.downloads.items.iter().find(|d| d.id == id).map(|d| (d.url.clone(), d.source_tab));
                if let Some((url, tab)) = info {
                    self.downloads.remove(id, false);
                    self.sink.bypass.lock().unwrap_or_else(|e| e.into_inner()).insert(url.clone());
                    let live = tab.and_then(|id| self.tabs.iter().find(|t| t.id == id && t.webview.is_some()));
                    match live {
                        Some(t) => {
                            let lit = serde_json::to_string(&url).unwrap_or_else(|_| "\"\"".into());
                            t.eval(&format!("location.assign({lit});"));
                        }
                        None => self.add_tab(frame, url, false, None),
                    }
                    self.ui.toast("Handing the download to the browser");
                }
            }
            Action::OpenPath(p) => open_path(&p),
            Action::FocusAddress => self.ui.focus_address = true,
            Action::ToggleFind => {
                self.ui.find_open = !self.ui.find_open;
                self.ui.focus_find = self.ui.find_open;
            }
            Action::TogglePanel(p) => {
                self.ui.panel = if self.ui.panel == Some(p) { None } else { Some(p) };
            }
            Action::SettingsChanged => {
                save_json("settings.json", &self.settings);
                self.apply_download_settings();
            }
        }
    }

    // ───────── per-frame housekeeping ─────────

    fn apply_theme(&mut self, ctx: &egui::Context) {
        let private = self.tabs.get(self.active).map_or(false, |t| t.is_private());
        if self.theme_private != Some(private) {
            ctx.set_visuals(if private { ui::private_visuals() } else { egui::Visuals::dark() });
            let title = if private { "Lumen (Private)" } else { "Lumen" };
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.into()));
            self.theme_private = Some(private);
        }
    }

    /// Keep the native webview glued to the central rect. Native views draw above egui,
    /// so while an egui popup/menu is open the page is hidden to avoid being covered.
    fn sync_webview(&mut self, ctx: &egui::Context) {
        let covered = ctx.memory(|m| m.any_popup_open());
        let rect = self.content_rect;
        let moved = self.applied_rect.map_or(true, |r| {
            (r.min - rect.min).length() > 0.5 || (r.size() - rect.size()).length() > 0.5
        });
        let want_visible = !covered;
        if let Some(w) = self.tabs.get(self.active).and_then(|t| t.webview.as_ref()) {
            if moved {
                let _ = w.set_bounds(tabs::to_rect(rect));
            }
            if want_visible != self.webview_visible {
                let _ = w.set_visible(want_visible);
                self.webview_visible = want_visible;
            }
        }
        if moved {
            self.applied_rect = Some(rect);
        }
    }

    fn flush(&mut self) {
        self.history.save_if_dirty();
        self.bookmarks.save();
        save_json("settings.json", &self.settings);
        self.downloads.pause_all(); // unfinished transfers come back as resumable pauses
        self.downloads.save();
    }
}

impl eframe::App for BrowserApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        pump_gtk();

        let mut actions = self.drain_events();
        for n in self.downloads.poll() {
            self.notify(n);
        }
        self.downloads.save();
        actions.extend(self.keyboard(ctx));
        self.apply_theme(ctx);

        let rect = ui::draw(
            ctx,
            &mut self.ui,
            &self.tabs,
            self.active,
            &self.bookmarks,
            &self.history,
            &self.groups,
            &self.downloads,
            &mut self.settings,
            &mut actions,
        );
        self.content_rect = rect;

        if self.tabs.is_empty() {
            actions.push(Action::NewTab);
        }
        for a in actions {
            self.apply(ctx, frame, a);
        }

        self.sync_webview(ctx);
        self.hibernate_idle();

        if self.last_flush.elapsed() > Duration::from_secs(30) {
            self.history.save_if_dirty();
            self.last_flush = Instant::now();
        }
        ctx.request_repaint_after(REPAINT);
    }
}

impl Drop for BrowserApp {
    fn drop(&mut self) {
        self.flush();
        self.tabs.clear(); // wipes every private tab still open
    }
}
