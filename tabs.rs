//! tabs.rs: tab model, wry webview construction, hibernation, and private-session wiping.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use raw_window_handle::HasWindowHandle;
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::groups::GroupId;

pub type TabId = u64;

// ───────────────────────── events (webview thread → app) ─────────────────────────

pub enum AppEvent {
    Title(TabId, String),
    Navigated(TabId, String),
    Started(TabId, String),
    Loaded(TabId, String),
    Scroll(TabId, f64, String),
    Shortcut(TabId, String),
    NewWindow(TabId, String),
    /// A page started a plain http(s) download; the download manager takes it over.
    DownloadRequest { tab: TabId, url: String, suggested: String },
    /// The webview is saving this file itself (blob:, data:, or handed back to the browser).
    DownloadStarted { url: String, path: PathBuf },
    DownloadDone { url: String, path: Option<PathBuf>, success: bool },
}

#[derive(Clone)]
pub struct EventSink {
    tx: Sender<AppEvent>,
    ctx: egui::Context,
    /// URLs the webview should download natively (once) instead of the download manager.
    pub bypass: Arc<Mutex<HashSet<String>>>,
}

impl EventSink {
    pub fn new(tx: Sender<AppEvent>, ctx: egui::Context) -> Self {
        Self { tx, ctx, bypass: Arc::new(Mutex::new(HashSet::new())) }
    }
    pub fn send(&self, ev: AppEvent) {
        let _ = self.tx.send(ev);
        self.ctx.request_repaint(); // wake egui so the event is handled promptly
    }
}

// ───────────────────────── private session (RAM only, zeroized) ─────────────────────────

const PRIVATE_CAP: usize = 2000;

/// Everything a private tab logs lives here and nowhere else.
/// Dropping it (tab close) overwrites every string and the vectors.
#[derive(Default, Zeroize, ZeroizeOnDrop)]
pub struct PrivateSession {
    visited: Vec<String>,
    searches: Vec<String>,
    nav: Vec<String>,
}

fn push_capped(v: &mut Vec<String>, s: String) {
    if v.len() >= PRIVATE_CAP {
        let mut old = v.remove(0);
        old.zeroize();
    }
    v.push(s);
}

impl PrivateSession {
    pub fn record_visit(&mut self, url: &str) {
        push_capped(&mut self.visited, url.to_string());
    }
    pub fn record_search(&mut self, q: String) {
        push_capped(&mut self.searches, q);
    }
    pub fn record_nav(&mut self, url: String) {
        push_capped(&mut self.nav, url);
    }
    pub fn len(&self) -> usize {
        self.visited.len() + self.searches.len() + self.nav.len()
    }
}

/// Per-tab isolated WebContext backed by a throw-away directory.
struct PrivateRuntime {
    ctx: WebContext,
    dir: PathBuf,
}

impl PrivateRuntime {
    fn new(id: TabId) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "lumen-private-{}-{}-{}",
            std::process::id(),
            id,
            nanos
        ));
        let _ = fs::create_dir_all(&dir);
        Self { ctx: WebContext::new(Some(dir.clone())), dir }
    }
}

impl Drop for PrivateRuntime {
    fn drop(&mut self) {
        // WebView2's browser process can keep files locked for a moment after the
        // webview is gone, so a failed wipe is queued and retried (see below).
        wipe_dir(&self.dir);
        if self.dir.exists() {
            PENDING_WIPES.lock().unwrap_or_else(|e| e.into_inner()).push(self.dir.clone());
        }
    }
}

static PENDING_WIPES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Called periodically by the app: retry directories that were still locked.
pub fn retry_pending_wipes() {
    let mut g = PENDING_WIPES.lock().unwrap_or_else(|e| e.into_inner());
    g.retain(|d| {
        wipe_dir(d);
        d.exists()
    });
}

/// Called on shutdown: block briefly until every private directory is gone.
pub fn final_wipe() {
    for _ in 0..12 {
        retry_pending_wipes();
        if PENDING_WIPES.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Best-effort: overwrite file contents with zeros, then delete the tree.
fn wipe_dir(dir: &Path) {
    fn walk(p: &Path) {
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                let path = e.path();
                if path.is_dir() {
                    walk(&path);
                } else if let Ok(meta) = fs::metadata(&path) {
                    if let Ok(mut f) = fs::OpenOptions::new().write(true).open(&path) {
                        let zeros = [0u8; 8192];
                        let mut left = meta.len();
                        while left > 0 {
                            let n = left.min(zeros.len() as u64) as usize;
                            if f.write_all(&zeros[..n]).is_err() {
                                break;
                            }
                            left -= n as u64;
                        }
                        let _ = f.sync_all();
                    }
                }
            }
        }
    }
    walk(dir);
    let _ = fs::remove_dir_all(dir);
}

// ───────────────────────── tab ─────────────────────────

pub struct Tab {
    pub id: TabId,
    pub url: String,
    pub title: String,
    pub pinned: bool,
    pub group: Option<GroupId>,
    pub loading: bool,
    pub zoom: f64,
    pub scroll_y: f64,
    pub pending_scroll: Option<f64>,
    pub last_active: Instant,
    // NOTE: field order matters. Rust drops fields top to bottom, so the webview
    // dies first, then its private WebContext/dir, then the logged session.
    pub webview: Option<WebView>,
    runtime: Option<PrivateRuntime>,
    pub session: Option<PrivateSession>,
}

impl Tab {
    pub fn new(id: TabId, url: String, private: bool) -> Self {
        Self {
            id,
            url,
            title: String::new(),
            pinned: false,
            group: None,
            loading: false,
            zoom: 1.0,
            scroll_y: 0.0,
            pending_scroll: None,
            last_active: Instant::now(),
            webview: None,
            runtime: None,
            session: if private { Some(PrivateSession::default()) } else { None },
        }
    }

    pub fn is_private(&self) -> bool {
        self.session.is_some()
    }

    pub fn is_hibernated(&self) -> bool {
        self.webview.is_none()
    }

    pub fn display_title(&self) -> String {
        if !self.title.is_empty() {
            self.title.clone()
        } else if self.url.is_empty() {
            "New Tab".into()
        } else {
            self.url.clone()
        }
    }

    /// Create the webview if it doesn't exist (first show, or restore from hibernation).
    pub fn ensure_webview(
        &mut self,
        window: &impl HasWindowHandle,
        shared_ctx: &mut WebContext,
        sink: &EventSink,
        bounds: egui::Rect,
        download_dir: &Path,
    ) -> wry::Result<()> {
        if self.webview.is_some() {
            return Ok(());
        }
        let private = self.session.is_some();
        if private && self.runtime.is_none() {
            self.runtime = Some(PrivateRuntime::new(self.id));
        }
        let ctx: &mut WebContext = match self.runtime.as_mut() {
            Some(rt) => &mut rt.ctx,
            None => shared_ctx,
        };
        let wv = build_webview(window, ctx, self.id, &self.url, private, sink, bounds, download_dir)?;
        self.webview = Some(wv);
        if self.pending_scroll.is_none() && self.scroll_y > 1.0 {
            self.pending_scroll = Some(self.scroll_y);
        }
        Ok(())
    }

    /// Unload the webview, keeping URL / title / scroll in memory. Private tabs never
    /// hibernate: dropping their webview would silently destroy the live session.
    pub fn maybe_hibernate(&mut self, limit: Duration) -> bool {
        if self.is_private() || self.webview.is_none() {
            return false;
        }
        if self.last_active.elapsed() >= limit {
            self.pending_scroll = Some(self.scroll_y);
            self.webview = None;
            self.loading = false;
            return true;
        }
        false
    }

    /// Unload the webview right now (used by "hibernate group"). Private tabs are exempt.
    pub fn force_hibernate(&mut self) -> bool {
        if self.is_private() || self.webview.is_none() {
            return false;
        }
        self.pending_scroll = Some(self.scroll_y);
        self.webview = None;
        self.loading = false;
        true
    }

    pub fn eval(&self, js: &str) {
        if let Some(w) = &self.webview {
            let _ = w.evaluate_script(js);
        }
    }

    pub fn navigate(&mut self, url: &str) {
        self.url = url.to_string();
        self.scroll_y = 0.0;
        self.pending_scroll = None;
        self.loading = true;
        if let Some(w) = &self.webview {
            let _ = w.load_url(url);
        }
    }

    pub fn apply_zoom(&self) {
        if let Some(w) = &self.webview {
            let _ = w.zoom(self.zoom);
        }
    }

    /// Destroy everything. For private tabs this is the "wipe" step.
    pub fn shutdown(&mut self) {
        self.webview.take();
        self.runtime.take(); // removes the ephemeral data dir
        if self.session.is_some() {
            self.url.zeroize();
            self.title.zeroize();
        }
        self.session.take(); // ZeroizeOnDrop
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ───────────────────────── webview construction ─────────────────────────

pub fn to_rect(r: egui::Rect) -> Rect {
    Rect {
        position: LogicalPosition::new(r.min.x as f64, r.min.y as f64).into(),
        size: LogicalSize::new(r.width().max(1.0) as f64, r.height().max(1.0) as f64).into(),
    }
}

const START_HTML: &str = r#"<!doctype html><meta charset=utf-8><title>New Tab</title>
<body style="margin:0;height:100vh;display:flex;align-items:center;justify-content:center;background:#16161a;color:#9a9aa8;font:16px system-ui,sans-serif">
<div style="text-align:center"><div style="font-size:42px;color:#e6e6ee">Lumen</div><p>Type a URL or search in the address bar.</p></div>"#;

const PRIVATE_HTML: &str = r#"<!doctype html><meta charset=utf-8><title>Private Tab</title>
<body style="margin:0;height:100vh;display:flex;align-items:center;justify-content:center;background:#1c1030;color:#b9a2e6;font:16px system-ui,sans-serif">
<div style="text-align:center;max-width:520px"><div style="font-size:38px;color:#e2d4ff">Private tab</div>
<p>History, searches, cookies and cache for this tab live only in memory/temp storage and are wiped the instant you close it.</p></div>"#;

/// Injected into every page: throttled scroll/URL reporting and shortcut forwarding
/// (native webviews swallow key events, so egui would never see them otherwise).
const INIT_JS: &str = r#"
(function () {
  if (window.__lumen) return; window.__lumen = true;
  var timer = null;
  function report() {
    timer = null;
    try { window.ipc.postMessage('scroll:' + window.scrollY + '|' + location.href); } catch (e) {}
  }
  window.addEventListener('scroll', function () { if (!timer) timer = setTimeout(report, 400); }, { passive: true });
  window.addEventListener('keydown', function (e) {
    var c = e.ctrlKey || e.metaKey, k = e.key, kl = (k || '').toLowerCase(), cmd = null;
    if (e.shiftKey && k === 'F1') cmd = 'private';
    else if (c && k === 'Tab') cmd = e.shiftKey ? 'prevtab' : 'nexttab';
    else if (c && (k === '=' || k === '+')) cmd = 'zoomin';
    else if (c && k === '-') cmd = 'zoomout';
    else if (c && k === '0') cmd = 'zoomreset';
    else if (c && e.shiftKey && !e.altKey) {
      if (kl === 'e') cmd = 'vtabs';
      else if (kl === 'g') cmd = 'newgroup';
    }
    else if (c && !e.shiftKey && !e.altKey) {
      if (kl === 't') cmd = 'newtab';
      else if (kl === 'w') cmd = 'closetab';
      else if (kl === 'l') cmd = 'focusurl';
      else if (kl === 'd') cmd = 'bookmark';
      else if (kl === 'f') cmd = 'find';
      else if (kl === 'r') cmd = 'reload';
      else if (kl === 'j') cmd = 'downloads';
      else if (kl === 'h') cmd = 'history';
    }
    if (cmd) { e.preventDefault(); e.stopPropagation(); window.ipc.postMessage('key:' + cmd); }
  }, true);
})();
"#;

#[allow(clippy::too_many_arguments)]
fn build_webview(
    window: &impl HasWindowHandle,
    ctx: &mut WebContext,
    id: TabId,
    url: &str,
    private: bool,
    sink: &EventSink,
    bounds: egui::Rect,
    download_dir: &Path,
) -> wry::Result<WebView> {
    let s_ipc = sink.clone();
    let s_title = sink.clone();
    let s_load = sink.clone();
    let s_nav = sink.clone();
    let s_win = sink.clone();
    let s_dl = sink.clone();
    let s_done = sink.clone();
    let bypass = sink.bypass.clone();
    let dl_dir = download_dir.to_path_buf();

    let builder = WebViewBuilder::with_web_context(ctx)
        .with_bounds(to_rect(bounds))
        .with_initialization_script(INIT_JS)
        .with_incognito(private)
        .with_ipc_handler(move |req: wry::http::Request<String>| {
            let body = req.body();
            if let Some(rest) = body.strip_prefix("scroll:") {
                if let Some((y, href)) = rest.split_once('|') {
                    if let Ok(y) = y.parse::<f64>() {
                        s_ipc.send(AppEvent::Scroll(id, y, href.to_string()));
                    }
                }
            } else if let Some(cmd) = body.strip_prefix("key:") {
                s_ipc.send(AppEvent::Shortcut(id, cmd.to_string()));
            }
        })
        .with_document_title_changed_handler(move |title| {
            s_title.send(AppEvent::Title(id, title));
        })
        .with_on_page_load_handler(move |event, url| match event {
            PageLoadEvent::Started => s_load.send(AppEvent::Started(id, url)),
            PageLoadEvent::Finished => s_load.send(AppEvent::Loaded(id, url)),
        })
        .with_navigation_handler(move |url: String| {
            s_nav.send(AppEvent::Navigated(id, url));
            true
        })
        .with_new_window_req_handler(move |url: String| {
            s_win.send(AppEvent::NewWindow(id, url));
            false
        })
        // Private tabs refuse downloads: saving a file would leave a disk trace.
        // Plain http(s) downloads are cancelled here and re-done by the download manager
        // (progress, pause/resume, retry). Everything else, or a URL the user sent back to
        // the browser (sign-in required), is saved by the webview itself.
        .with_download_started_handler(move |url: String, path: &mut PathBuf| {
            if private {
                return false;
            }
            let name = path
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_else(|| "download".into());
            let forced_native = bypass.lock().unwrap_or_else(|e| e.into_inner()).remove(&url);
            if !forced_native && (url.starts_with("http://") || url.starts_with("https://")) {
                s_dl.send(AppEvent::DownloadRequest {
                    tab: id,
                    url,
                    suggested: name.to_string_lossy().into_owned(),
                });
                return false;
            }
            *path = dl_dir.join(name);
            s_dl.send(AppEvent::DownloadStarted { url, path: path.clone() });
            true
        })
        .with_download_completed_handler(move |url: String, path: Option<PathBuf>, success: bool| {
            s_done.send(AppEvent::DownloadDone { url, path, success });
        });

    let builder = if url.is_empty() {
        builder.with_html(if private { PRIVATE_HTML } else { START_HTML })
    } else {
        builder.with_url(url)
    };
    builder.build_as_child(window)
}

// ───────────────────────── omnibox resolution ─────────────────────────

pub enum Resolved {
    Url(String),
    Search { query: String, url: String },
}

pub fn is_navigable(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://") || url.starts_with("file://")
}

/// Auto-HTTPS + search fallback. `template` is e.g. "https://duckduckgo.com/?q=".
pub fn resolve(input: &str, template: &str) -> Option<Resolved> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    for scheme in ["http://", "https://", "file://", "about:"] {
        if lower.starts_with(scheme) {
            return Some(Resolved::Url(s.to_string()));
        }
    }
    if !s.contains(char::is_whitespace) {
        if let Some(scheme) = host_scheme(s) {
            return Some(Resolved::Url(format!("{scheme}{s}")));
        }
    }
    let q: String = url::form_urlencoded::byte_serialize(s.as_bytes()).collect();
    Some(Resolved::Search { query: s.to_string(), url: format!("{template}{q}") })
}

fn host_scheme(s: &str) -> Option<&'static str> {
    let host = s.split(['/', '?', '#']).next().unwrap_or(s);
    let host = match host.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => h,
        _ => host,
    };
    if host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok() {
        return Some("http://");
    }
    let ok = host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '.');
    if ok {
        Some("https://")
    } else {
        None
    }
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omnibox() {
        let t = "https://duckduckgo.com/?q=";
        assert!(matches!(resolve("example.com/x", t), Some(Resolved::Url(u)) if u == "https://example.com/x"));
        assert!(matches!(resolve("localhost:3000", t), Some(Resolved::Url(u)) if u == "http://localhost:3000"));
        assert!(matches!(resolve("rust lang", t), Some(Resolved::Search { .. })));
        assert!(matches!(resolve("rust", t), Some(Resolved::Search { .. })));
    }

    #[test]
    fn private_session_wipes() {
        let mut s = PrivateSession::default();
        s.record_visit("https://a.test");
        s.record_search("secret".into());
        assert_eq!(s.len(), 2);
        s.zeroize();
        assert_eq!(s.len(), 0);
    }
}
