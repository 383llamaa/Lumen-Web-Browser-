//! downloads.rs: download manager (queue, pause/resume, retry, speed limit, persistence).
//!
//! Plain `http(s)` downloads requested by a page are cancelled in the webview and re-done
//! here on worker threads, so Lumen owns progress, speed, ETA, pause/resume (HTTP Range),
//! automatic retry with resume, a concurrency limit and a bandwidth limit. Anything the
//! manager can't fetch itself (blob:, data:, or a URL it was told to hand back to the
//! browser) is tracked as a "native" download driven by the webview's own callbacks.
//!
//! This module is UI-free so it can be unit-tested without a window.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::history::{load_json, save_json, unix_now};

pub type DlId = u64;

const RUN: u8 = 0;
const PAUSE: u8 = 1;
const CANCEL: u8 = 2;

const MAX_RETRIES: u32 = 4;
const MAX_RESTARTS: u32 = 3;
const MAX_PERSISTED: usize = 500;
const USER_AGENT: &str = "Mozilla/5.0 (compatible; Lumen)";

// ───────────────────────── model ─────────────────────────

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub enum DlState {
    Queued,
    Downloading,
    Paused,
    Done,
    Failed(String),
    Cancelled,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Download {
    pub id: DlId,
    pub url: String,
    pub referrer: String,
    pub suggested: String,
    /// Final path. Empty until the server has answered and a file name was reserved.
    pub path: PathBuf,
    pub state: DlState,
    pub received: u64,
    pub total: Option<u64>,
    pub resumable: bool,
    /// Driven by the webview's own download machinery (no progress, no pause).
    pub native: bool,
    pub added: u64,
    pub source_tab: Option<u64>,
    #[serde(skip)]
    pub speed: f64,
    #[serde(skip)]
    ctl: Option<Arc<AtomicU8>>,
    #[serde(skip)]
    worker_alive: bool,
}

impl Download {
    pub fn name(&self) -> String {
        if let Some(n) = self.path.file_name() {
            return n.to_string_lossy().into_owned();
        }
        if !self.suggested.is_empty() {
            return self.suggested.clone();
        }
        name_from_url(&self.url).unwrap_or_else(|| "download".into())
    }

    pub fn is_active(&self) -> bool {
        matches!(self.state, DlState::Queued | DlState::Downloading)
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, DlState::Done | DlState::Failed(_) | DlState::Cancelled)
    }

    pub fn fraction(&self) -> Option<f32> {
        match (self.state == DlState::Done, self.total) {
            (true, _) => Some(1.0),
            (_, Some(t)) if t > 0 => Some((self.received as f64 / t as f64).clamp(0.0, 1.0) as f32),
            _ => None,
        }
    }

    pub fn eta_secs(&self) -> Option<u64> {
        let total = self.total?;
        if self.state != DlState::Downloading || self.speed < 1.0 {
            return None;
        }
        Some((total.saturating_sub(self.received) as f64 / self.speed) as u64)
    }
}

pub enum Notice {
    Completed(String),
    Failed(String, String),
}

enum Outcome {
    Done(PathBuf),
    Paused,
    Cancelled,
    Failed(String),
}

enum DlEvent {
    Meta { id: DlId, path: PathBuf, total: Option<u64>, resumable: bool },
    Progress { id: DlId, received: u64, speed: f64 },
    Finished { id: DlId, outcome: Outcome },
}

// ───────────────────────── manager ─────────────────────────

pub struct DownloadManager {
    pub items: Vec<Download>,
    next_id: DlId,
    tx: Sender<DlEvent>,
    rx: Receiver<DlEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
    max_concurrent: usize,
    dir: PathBuf,
    limit: Arc<AtomicU64>,
    active: Arc<AtomicUsize>,
    agent: ureq::Agent,
    persist: bool,
    dirty: bool,
}

impl DownloadManager {
    pub fn new(dir: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self::build(dir, wake, true)
    }

    fn build(dir: PathBuf, wake: Arc<dyn Fn() + Send + Sync>, persist: bool) -> Self {
        let (tx, rx) = mpsc::channel();
        let agent = ureq::AgentBuilder::new()
            .try_proxy_from_env(true)
            .timeout_connect(Duration::from_secs(15))
            .timeout_read(Duration::from_secs(30))
            .redirects(8)
            .build();
        let mut m = Self {
            items: Vec::new(),
            next_id: 1,
            tx,
            rx,
            wake,
            max_concurrent: 3,
            dir,
            limit: Arc::new(AtomicU64::new(0)),
            active: Arc::new(AtomicUsize::new(0)),
            agent,
            persist,
            dirty: false,
        };
        if persist {
            m.items = load_json("downloads.json");
            m.restore();
        }
        m
    }

    /// After a restart nothing is running: interrupted transfers become resumable pauses.
    fn restore(&mut self) {
        for d in &mut self.items {
            self.next_id = self.next_id.max(d.id + 1);
            match d.state {
                DlState::Queued | DlState::Downloading => {
                    d.state = if d.native {
                        DlState::Failed("Interrupted".into())
                    } else {
                        DlState::Paused
                    };
                }
                _ => {}
            }
            if d.state == DlState::Paused {
                d.received = if d.path.as_os_str().is_empty() {
                    0
                } else {
                    fs::metadata(part_path(&d.path)).map(|m| m.len()).unwrap_or(0)
                };
            }
        }
    }

    pub fn configure(&mut self, dir: PathBuf, max_concurrent: usize, limit_kbps: u64) {
        self.dir = dir;
        self.max_concurrent = max_concurrent.clamp(1, 16);
        self.limit.store(limit_kbps.saturating_mul(1024), Ordering::Relaxed);
        self.pump();
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    // ───────── adding ─────────

    pub fn add(&mut self, url: String, referrer: String, suggested: String, tab: Option<u64>) -> DlId {
        let id = self.alloc_id();
        self.items.push(Download {
            id,
            url,
            referrer,
            suggested,
            path: PathBuf::new(),
            state: DlState::Queued,
            received: 0,
            total: None,
            resumable: false,
            native: false,
            added: unix_now(),
            source_tab: tab,
            speed: 0.0,
            ctl: None,
            worker_alive: false,
        });
        self.dirty = true;
        self.pump();
        id
    }

    /// Track a download the webview is performing itself.
    pub fn add_native(&mut self, url: String, path: PathBuf) -> DlId {
        let id = self.alloc_id();
        self.items.push(Download {
            id,
            url,
            referrer: String::new(),
            suggested: String::new(),
            path,
            state: DlState::Downloading,
            received: 0,
            total: None,
            resumable: false,
            native: true,
            added: unix_now(),
            source_tab: None,
            speed: 0.0,
            ctl: None,
            worker_alive: false,
        });
        self.dirty = true;
        id
    }

    pub fn finish_native(&mut self, url: &str, path: Option<PathBuf>, success: bool) -> Option<Notice> {
        let d = self
            .items
            .iter_mut()
            .rev()
            .find(|d| d.native && d.url == url && d.state == DlState::Downloading)?;
        if let Some(p) = path {
            d.path = p;
        }
        self.dirty = true;
        if success {
            d.state = DlState::Done;
            Some(Notice::Completed(d.name()))
        } else {
            d.state = DlState::Failed("Download failed".into());
            Some(Notice::Failed(d.name(), "Download failed".into()))
        }
    }

    fn alloc_id(&mut self) -> DlId {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    // ───────── controls ─────────

    fn item(&mut self, id: DlId) -> Option<&mut Download> {
        self.items.iter_mut().find(|d| d.id == id)
    }

    pub fn pause(&mut self, id: DlId) {
        if let Some(d) = self.item(id) {
            if d.native || !d.is_active() {
                return;
            }
            if let Some(c) = &d.ctl {
                c.store(PAUSE, Ordering::Relaxed);
            }
            d.state = DlState::Paused;
            d.speed = 0.0;
            self.dirty = true;
        }
    }

    pub fn resume(&mut self, id: DlId) {
        if let Some(d) = self.item(id) {
            if d.native || d.state != DlState::Paused {
                return;
            }
            d.state = DlState::Queued;
            // The worker may not have noticed the pause yet; if so it simply carries on.
            if d.worker_alive {
                if let Some(c) = &d.ctl {
                    c.store(RUN, Ordering::Relaxed);
                }
                d.state = DlState::Downloading;
            }
            self.dirty = true;
        }
        self.pump();
    }

    pub fn cancel(&mut self, id: DlId) {
        if let Some(d) = self.item(id) {
            if d.native || d.is_finished() {
                return;
            }
            if let Some(c) = &d.ctl {
                c.store(CANCEL, Ordering::Relaxed);
            }
            let part = part_path(&d.path);
            if !d.worker_alive && !d.path.as_os_str().is_empty() {
                let _ = fs::remove_file(part);
            }
            d.state = DlState::Cancelled;
            d.speed = 0.0;
            self.dirty = true;
        }
        self.pump();
    }

    /// Start over (failed / cancelled) from byte zero.
    pub fn retry(&mut self, id: DlId) {
        if let Some(d) = self.item(id) {
            if d.native || !matches!(d.state, DlState::Failed(_) | DlState::Cancelled) {
                return;
            }
            if !d.worker_alive && !d.path.as_os_str().is_empty() {
                let _ = fs::remove_file(part_path(&d.path));
            }
            d.received = 0;
            d.total = None;
            d.state = DlState::Queued;
            self.dirty = true;
        }
        self.pump();
    }

    pub fn pause_all(&mut self) {
        let ids: Vec<DlId> = self.items.iter().filter(|d| d.is_active() && !d.native).map(|d| d.id).collect();
        for id in ids {
            self.pause(id);
        }
    }

    pub fn resume_all(&mut self) {
        let ids: Vec<DlId> = self.items.iter().filter(|d| d.state == DlState::Paused).map(|d| d.id).collect();
        for id in ids {
            self.resume(id);
        }
    }

    /// Drop an entry from the list; optionally delete its file from disk too.
    pub fn remove(&mut self, id: DlId, delete_file: bool) {
        self.cancel(id);
        if let Some(pos) = self.items.iter().position(|d| d.id == id) {
            let d = self.items.remove(pos);
            if delete_file && !d.path.as_os_str().is_empty() {
                let _ = fs::remove_file(&d.path);
                let _ = fs::remove_file(part_path(&d.path));
            }
            self.dirty = true;
        }
    }

    pub fn clear_finished(&mut self) {
        self.items.retain(|d| !d.is_finished());
        self.dirty = true;
    }

    // ───────── queries ─────────

    pub fn active_count(&self) -> usize {
        self.items.iter().filter(|d| d.is_active()).count()
    }

    pub fn total_speed(&self) -> f64 {
        self.items.iter().filter(|d| d.state == DlState::Downloading).map(|d| d.speed).sum()
    }

    // ───────── scheduling / events ─────────

    /// Start queued downloads while there is a free slot.
    pub fn pump(&mut self) {
        let mut running = self
            .items
            .iter()
            .filter(|d| !d.native && d.worker_alive && d.state == DlState::Downloading)
            .count();
        for i in 0..self.items.len() {
            if running >= self.max_concurrent {
                break;
            }
            let d = &mut self.items[i];
            if d.native || d.state != DlState::Queued || d.worker_alive {
                continue;
            }
            let ctl = Arc::new(AtomicU8::new(RUN));
            d.ctl = Some(ctl.clone());
            d.worker_alive = true;
            d.state = DlState::Downloading;
            self.active.fetch_add(1, Ordering::Relaxed);
            running += 1;
            let job = Job {
                id: d.id,
                url: d.url.clone(),
                referrer: d.referrer.clone(),
                suggested: d.suggested.clone(),
                path: d.path.clone(),
                total: d.total,
                resumable: d.resumable,
                dir: self.dir.clone(),
                ctl,
                limit: self.limit.clone(),
                active: self.active.clone(),
                tx: self.tx.clone(),
                wake: self.wake.clone(),
                agent: self.agent.clone(),
            };
            let spawned = std::thread::Builder::new()
                .name(format!("lumen-dl-{}", d.id))
                .spawn(move || worker(job));
            if spawned.is_err() {
                d.worker_alive = false;
                d.state = DlState::Failed("Could not start download thread".into());
                self.active.fetch_sub(1, Ordering::Relaxed);
            }
            self.dirty = true;
        }
    }

    /// Apply worker events. Returns toast-worthy notices.
    pub fn poll(&mut self) -> Vec<Notice> {
        let mut notices = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                DlEvent::Meta { id, path, total, resumable } => {
                    if let Some(d) = self.item(id) {
                        d.path = path;
                        d.total = total;
                        d.resumable = resumable;
                    }
                    self.dirty = true;
                }
                DlEvent::Progress { id, received, speed } => {
                    if let Some(d) = self.item(id) {
                        if d.state == DlState::Downloading {
                            d.received = received;
                            d.speed = speed;
                        }
                    }
                }
                DlEvent::Finished { id, outcome } => {
                    self.active.fetch_sub(1, Ordering::Relaxed);
                    self.dirty = true;
                    let Some(d) = self.item(id) else { continue };
                    d.worker_alive = false;
                    d.speed = 0.0;
                    match outcome {
                        Outcome::Done(p) => {
                            d.path = p;
                            d.state = DlState::Done;
                            if let Some(t) = d.total {
                                d.received = t;
                            }
                            notices.push(Notice::Completed(d.name()));
                        }
                        Outcome::Paused => {
                            // User already resumed before the worker stopped: run again.
                            if matches!(d.state, DlState::Downloading | DlState::Queued) {
                                d.state = DlState::Queued;
                            }
                            if let Ok(m) = fs::metadata(part_path(&d.path)) {
                                d.received = m.len();
                            }
                        }
                        Outcome::Cancelled => {}
                        Outcome::Failed(msg) => {
                            if d.state == DlState::Downloading {
                                d.state = DlState::Failed(msg.clone());
                                notices.push(Notice::Failed(d.name(), msg));
                            }
                        }
                    }
                }
            }
        }
        self.pump();
        notices
    }

    pub fn save(&mut self) {
        if !self.persist || !self.dirty {
            return;
        }
        self.dirty = false;
        let finished = self.items.iter().filter(|d| d.is_finished()).count();
        let mut skip = finished.saturating_sub(MAX_PERSISTED);
        let keep: Vec<&Download> = self
            .items
            .iter()
            .filter(|d| {
                if d.is_finished() && skip > 0 {
                    skip -= 1;
                    return false;
                }
                true
            })
            .collect();
        save_json("downloads.json", &keep);
    }
}

// ───────────────────────── worker ─────────────────────────

struct Job {
    id: DlId,
    url: String,
    referrer: String,
    suggested: String,
    path: PathBuf,
    total: Option<u64>,
    resumable: bool,
    dir: PathBuf,
    ctl: Arc<AtomicU8>,
    limit: Arc<AtomicU64>,
    active: Arc<AtomicUsize>,
    tx: Sender<DlEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
    agent: ureq::Agent,
}

impl Job {
    fn send(&self, ev: DlEvent) {
        let _ = self.tx.send(ev);
        (self.wake)();
    }
}

struct JobState {
    path: PathBuf,
    received: u64,
    total: Option<u64>,
    resumable: bool,
}

enum Step {
    Stop(Outcome),
    Restart,
    Fail { msg: String, retry: bool },
}

fn worker(job: Job) {
    let outcome = run(&job);
    if let Outcome::Cancelled = outcome {
        // Cancelled mid-flight: the partial file is useless.
        if !job.path.as_os_str().is_empty() {
            let _ = fs::remove_file(part_path(&job.path));
        }
    }
    job.send(DlEvent::Finished { id: job.id, outcome });
}

fn ctl_outcome(job: &Job) -> Option<Outcome> {
    match job.ctl.load(Ordering::Relaxed) {
        PAUSE => Some(Outcome::Paused),
        CANCEL => Some(Outcome::Cancelled),
        _ => None,
    }
}

fn run(job: &Job) -> Outcome {
    let mut st = JobState { path: job.path.clone(), received: 0, total: job.total, resumable: job.resumable };
    if !st.path.as_os_str().is_empty() && st.resumable {
        st.received = fs::metadata(part_path(&st.path)).map(|m| m.len()).unwrap_or(0);
    }
    let (mut attempt, mut restarts) = (0u32, 0u32);
    loop {
        let before = st.received;
        let step = match attempt_once(job, &mut st) {
            Ok(path) => return Outcome::Done(path),
            Err(s) => s,
        };
        if st.received > before {
            attempt = 0; // made progress, so flaky links keep going
        }
        match step {
            Step::Stop(o) => {
                if let Outcome::Cancelled = o {
                    // path may have been reserved during this run
                    if !st.path.as_os_str().is_empty() {
                        let _ = fs::remove_file(part_path(&st.path));
                    }
                }
                return o;
            }
            Step::Restart => {
                restarts += 1;
                if restarts > MAX_RESTARTS {
                    return Outcome::Failed("Server rejected resume".into());
                }
                st.received = 0;
            }
            Step::Fail { msg, retry } => {
                if !retry || attempt >= MAX_RETRIES {
                    return Outcome::Failed(msg);
                }
                attempt += 1;
                let wait = Duration::from_millis(500 * (1 << attempt.min(5)));
                let until = Instant::now() + wait;
                while Instant::now() < until {
                    if let Some(o) = ctl_outcome(job) {
                        return o;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
}

fn attempt_once(job: &Job, st: &mut JobState) -> Result<PathBuf, Step> {
    if let Some(o) = ctl_outcome(job) {
        return Err(Step::Stop(o));
    }
    let mut req = job
        .agent
        .get(&job.url)
        .set("User-Agent", USER_AGENT)
        .set("Accept", "*/*")
        .set("Accept-Encoding", "identity");
    if !job.referrer.is_empty() {
        req = req.set("Referer", &job.referrer);
    }
    if st.received > 0 {
        req = req.set("Range", &format!("bytes={}-", st.received));
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(416, _)) if st.received > 0 => {
            // Nothing left to fetch? Then the part file is the whole thing.
            if st.total == Some(st.received) {
                return finalize(st);
            }
            return Err(Step::Restart);
        }
        Err(ureq::Error::Status(code, _)) => {
            let hint = if code == 401 || code == 403 { " (sign-in needed? try \"Download in browser\")" } else { "" };
            return Err(Step::Fail {
                msg: format!("HTTP {code}{hint}"),
                retry: code >= 500 || code == 429 || code == 408,
            });
        }
        Err(ureq::Error::Transport(t)) => return Err(Step::Fail { msg: t.to_string(), retry: true }),
    };

    let content_len = resp.header("Content-Length").and_then(|v| v.trim().parse::<u64>().ok());
    if resp.status() == 206 {
        let (start, total) = parse_content_range(resp.header("Content-Range").unwrap_or(""));
        if start != Some(st.received) {
            return Err(Step::Restart);
        }
        st.total = total.or(content_len.map(|l| l + st.received));
        st.resumable = true;
    } else {
        st.received = 0; // server ignored (or never got) a Range header
        st.total = content_len;
        st.resumable = resp.header("Accept-Ranges").map_or(false, |v| v.trim().eq_ignore_ascii_case("bytes"));
    }

    if st.path.as_os_str().is_empty() {
        let name = pick_name(resp.header("Content-Disposition"), &job.url, &job.suggested);
        st.path = reserve(&job.dir, &name)
            .map_err(|e| Step::Fail { msg: format!("Cannot create file: {e}"), retry: false })?;
    }
    job.send(DlEvent::Meta { id: job.id, path: st.path.clone(), total: st.total, resumable: st.resumable });

    let part = part_path(&st.path);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .open(&part)
        .map_err(|e| Step::Fail { msg: format!("Cannot open file: {e}"), retry: false })?;
    let io_fail = |e: std::io::Error| Step::Fail { msg: format!("Disk error: {e}"), retry: false };
    file.set_len(st.received).map_err(io_fail)?;
    file.seek(SeekFrom::Start(st.received)).map_err(io_fail)?;

    let mut reader = resp.into_reader();
    let mut buf = vec![0u8; 64 * 1024];
    let mut speed = 0.0f64;
    let (mut tick, mut tick_bytes) = (Instant::now(), 0u64);
    let (mut win, mut win_bytes) = (Instant::now(), 0u64);

    loop {
        if let Some(o) = ctl_outcome(job) {
            let _ = file.flush();
            return Err(Step::Stop(o));
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                let _ = file.flush();
                return Err(Step::Fail { msg: format!("Connection lost: {e}"), retry: true });
            }
        };
        file.write_all(&buf[..n]).map_err(io_fail)?;
        st.received += n as u64;
        tick_bytes += n as u64;
        win_bytes += n as u64;

        // Bandwidth limit: the global budget is split between running downloads.
        let limit = job.limit.load(Ordering::Relaxed);
        if limit > 0 {
            let share = (limit / job.active.load(Ordering::Relaxed).max(1) as u64).max(1024);
            let allowed = win_bytes as f64 / share as f64;
            let elapsed = win.elapsed().as_secs_f64();
            if allowed > elapsed {
                std::thread::sleep(Duration::from_secs_f64((allowed - elapsed).min(0.25)));
            }
            if win.elapsed() >= Duration::from_secs(1) {
                win = Instant::now();
                win_bytes = 0;
            }
        }

        let dt = tick.elapsed();
        if dt >= Duration::from_millis(200) {
            let inst = tick_bytes as f64 / dt.as_secs_f64();
            speed = if speed == 0.0 { inst } else { speed * 0.6 + inst * 0.4 };
            job.send(DlEvent::Progress { id: job.id, received: st.received, speed });
            tick = Instant::now();
            tick_bytes = 0;
        }
    }
    file.flush().map_err(io_fail)?;
    drop(file);

    if let Some(t) = st.total {
        if st.received < t {
            return Err(Step::Fail { msg: "Connection closed early".into(), retry: true });
        }
    }
    finalize(st)
}

fn finalize(st: &JobState) -> Result<PathBuf, Step> {
    let part = part_path(&st.path);
    let mut dest = st.path.clone();
    if dest.exists() {
        // Something else took the name while we were downloading.
        let dir = dest.parent().map(Path::to_path_buf).unwrap_or_default();
        let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        dest = (1..)
            .map(|n| dir.join(numbered(&name, n)))
            .find(|p| !p.exists())
            .unwrap_or(dest);
    }
    fs::rename(&part, &dest).map_err(|e| Step::Fail { msg: format!("Cannot finalize file: {e}"), retry: false })?;
    Ok(dest)
}

// ───────────────────────── file naming ─────────────────────────

pub fn part_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".lumenpart");
    PathBuf::from(s)
}

fn numbered(name: &str, n: u32) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => format!("{} ({}){}", &name[..i], n, &name[i..]),
        _ => format!("{name} ({n})"),
    }
}

/// Atomically claim a free file name in `dir` by creating its (empty) part file.
fn reserve(dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    for n in 0..10_000u32 {
        let candidate = if n == 0 { name.to_string() } else { numbered(name, n) };
        let path = dir.join(&candidate);
        if path.exists() {
            continue;
        }
        match OpenOptions::new().write(true).create_new(true).open(part_path(&path)) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(ErrorKind::AlreadyExists, "too many files with the same name"))
}

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { '_' } else { c })
        .collect();
    let mut s = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace()).to_string();
    if s.chars().count() > 200 {
        // keep the extension when shortening
        let ext: String = match s.rfind('.') {
            Some(i) if s.len() - i <= 12 => s[i..].to_string(),
            _ => String::new(),
        };
        let stem: String = s.chars().take(200 - ext.chars().count()).collect();
        s = format!("{stem}{ext}");
    }
    if s.is_empty() {
        return "download".into();
    }
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        s.insert(0, '_');
    }
    s
}

fn pick_name(disposition: Option<&str>, url: &str, suggested: &str) -> String {
    let raw = disposition
        .and_then(filename_from_disposition)
        .or_else(|| name_from_url(url))
        .or_else(|| (!suggested.is_empty()).then(|| suggested.to_string()))
        .unwrap_or_default();
    sanitize_filename(&raw)
}

fn name_from_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let last = parsed.path_segments()?.filter(|s| !s.is_empty()).last()?.to_string();
    Some(percent_decode(&last))
}

fn filename_from_disposition(h: &str) -> Option<String> {
    let lower = h.to_ascii_lowercase();
    if let Some(i) = lower.find("filename*=") {
        let v = h[i + 10..].split(';').next()?.trim().trim_matches('"');
        let v = v.rsplit("''").next().unwrap_or(v);
        let name = percent_decode(v);
        if !name.is_empty() {
            return Some(name);
        }
    }
    if let Some(i) = lower.find("filename=") {
        let v = h[i + 9..].split(';').next()?.trim().trim_matches('"');
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = ((b[i + 1] as char).to_digit(16), (b[i + 2] as char).to_digit(16)) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// "bytes 100-199/1000" → (Some(100), Some(1000)); "*" total → None.
fn parse_content_range(v: &str) -> (Option<u64>, Option<u64>) {
    let Some(rest) = v.trim().strip_prefix("bytes") else { return (None, None) };
    let rest = rest.trim();
    let (range, total) = rest.split_once('/').unwrap_or((rest, "*"));
    let start = range.split('-').next().and_then(|s| s.trim().parse().ok());
    (start, total.trim().parse().ok())
}

// ───────────────────────── formatting helpers (UI) ─────────────────────────

pub fn fmt_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

pub fn fmt_eta(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3600, (secs % 3600) / 60),
    }
}

// ───────────────────────── tests ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    #[test]
    fn names() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(sanitize_filename(".."), "download");
        assert_eq!(sanitize_filename("a:b*c?.txt"), "a_b_c_.txt");
        assert_eq!(sanitize_filename("con.txt"), "_con.txt");
        assert_eq!(sanitize_filename("COM1"), "_COM1");
        assert_eq!(sanitize_filename("   "), "download");
        let long = format!("{}.zip", "a".repeat(300));
        let s = sanitize_filename(&long);
        assert_eq!(s.chars().count(), 200);
        assert!(s.ends_with(".zip"));
        assert_eq!(numbered("a.tar.gz", 2), "a.tar (2).gz");
        assert_eq!(numbered("README", 1), "README (1)");
        assert_eq!(numbered(".bashrc", 1), ".bashrc (1)");
    }

    #[test]
    fn headers() {
        assert_eq!(
            filename_from_disposition("attachment; filename=\"a b.zip\"").as_deref(),
            Some("a b.zip")
        );
        assert_eq!(
            filename_from_disposition("attachment; filename=x.zip; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf").as_deref(),
            Some("résumé.pdf")
        );
        assert_eq!(name_from_url("https://e.com/dir/file%20one.iso?x=1").as_deref(), Some("file one.iso"));
        assert_eq!(name_from_url("https://e.com/"), None);
        assert_eq!(parse_content_range("bytes 100-199/1000"), (Some(100), Some(1000)));
        assert_eq!(parse_content_range("bytes 5-9/*"), (Some(5), None));
        assert_eq!(parse_content_range("garbage"), (None, None));
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%4"), "%4");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    // ── tiny HTTP server: /data (Range-aware, slow), /named, /missing ──

    fn body() -> Vec<u8> {
        (0..400_000u32).map(|i| (i % 251) as u8).collect()
    }

    fn serve(chunk_delay_ms: u64) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut stream = stream;
                    let mut line = String::new();
                    reader.read_line(&mut line).ok();
                    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let mut range: Option<u64> = None;
                    loop {
                        let mut h = String::new();
                        if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                            break;
                        }
                        let hl = h.to_ascii_lowercase();
                        if let Some(r) = hl.strip_prefix("range: bytes=") {
                            range = r.trim().trim_end_matches('-').parse().ok();
                        }
                    }
                    if path.starts_with("/missing") {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        return;
                    }
                    let data = body();
                    let (status, start) = match range {
                        Some(s) if (s as usize) < data.len() => ("206 Partial Content", s as usize),
                        _ => ("200 OK", 0),
                    };
                    let mut head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n",
                        data.len() - start
                    );
                    if start > 0 {
                        head += &format!("Content-Range: bytes {}-{}/{}\r\n", start, data.len() - 1, data.len());
                    }
                    if path.starts_with("/named") {
                        head += "Content-Disposition: attachment; filename=\"pic.bin\"\r\n";
                    }
                    head += "\r\n";
                    if stream.write_all(head.as_bytes()).is_err() {
                        return;
                    }
                    for c in data[start..].chunks(16 * 1024) {
                        if stream.write_all(c).is_err() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(chunk_delay_ms));
                    }
                });
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    fn manager(tag: &str) -> (DownloadManager, PathBuf) {
        let dir = std::env::temp_dir().join(format!("lumen-dl-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut m = DownloadManager::build(dir.clone(), Arc::new(|| {}), false);
        m.configure(dir.clone(), 3, 0);
        (m, dir)
    }

    fn wait_for(m: &mut DownloadManager, id: DlId, f: impl Fn(&Download) -> bool) -> Download {
        let t = Instant::now();
        loop {
            m.poll();
            let d = m.items.iter().find(|d| d.id == id).unwrap().clone();
            if f(&d) {
                return d;
            }
            assert!(t.elapsed() < Duration::from_secs(20), "timeout; state {:?} {}", d.state, d.received);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn downloads_and_dedupes_names() {
        let base = serve(0);
        let (mut m, dir) = manager("basic");
        let a = m.add(format!("{base}/data/file.bin"), String::new(), String::new(), None);
        let b = m.add(format!("{base}/data/file.bin"), String::new(), String::new(), None);
        let c = m.add(format!("{base}/named"), String::new(), String::new(), None);
        let da = wait_for(&mut m, a, |d| d.state == DlState::Done);
        let db = wait_for(&mut m, b, |d| d.state == DlState::Done);
        let dc = wait_for(&mut m, c, |d| d.state == DlState::Done);
        assert_ne!(da.path, db.path);
        let names: Vec<String> = [&da, &db].iter().map(|d| d.name()).collect();
        assert!(names.contains(&"file.bin".to_string()) && names.contains(&"file (1).bin".to_string()), "{names:?}");
        assert_eq!(dc.name(), "pic.bin");
        assert_eq!(fs::read(&da.path).unwrap(), body());
        assert_eq!(fs::read(&dc.path).unwrap(), body());
        assert_eq!(da.total, Some(400_000));
        assert!(!part_path(&da.path).exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn pause_then_resume_is_byte_exact() {
        let base = serve(15);
        let (mut m, dir) = manager("resume");
        let id = m.add(format!("{base}/data/big.bin"), String::new(), String::new(), None);
        wait_for(&mut m, id, |d| d.received > 50_000);
        m.pause(id);
        let paused = wait_for(&mut m, id, |d| d.state == DlState::Paused && !d.worker_alive);
        assert!(paused.received > 0 && paused.received < 400_000, "received {}", paused.received);
        assert!(part_path(&paused.path).exists());
        let mid = fs::metadata(part_path(&paused.path)).unwrap().len();
        assert_eq!(mid, paused.received);
        m.resume(id);
        let done = wait_for(&mut m, id, |d| d.state == DlState::Done);
        assert_eq!(fs::read(&done.path).unwrap(), body());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn quick_pause_resume_does_not_corrupt() {
        let base = serve(10);
        let (mut m, dir) = manager("flap");
        let id = m.add(format!("{base}/data/flap.bin"), String::new(), String::new(), None);
        wait_for(&mut m, id, |d| d.received > 20_000);
        for _ in 0..5 {
            m.pause(id);
            m.resume(id);
            std::thread::sleep(Duration::from_millis(30));
            m.poll();
        }
        let done = wait_for(&mut m, id, |d| d.state == DlState::Done);
        assert_eq!(fs::read(&done.path).unwrap(), body());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cancel_removes_partial_and_retry_works() {
        let base = serve(15);
        let (mut m, dir) = manager("cancel");
        let id = m.add(format!("{base}/data/c.bin"), String::new(), String::new(), None);
        let d = wait_for(&mut m, id, |d| d.received > 30_000);
        m.cancel(id);
        wait_for(&mut m, id, |d| d.state == DlState::Cancelled && !d.worker_alive);
        assert!(!part_path(&d.path).exists());
        m.retry(id);
        let done = wait_for(&mut m, id, |d| d.state == DlState::Done);
        assert_eq!(fs::read(&done.path).unwrap(), body());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn http_errors_fail_without_retry_storm() {
        let base = serve(0);
        let (mut m, dir) = manager("err");
        let id = m.add(format!("{base}/missing"), String::new(), String::new(), None);
        let d = wait_for(&mut m, id, |d| matches!(d.state, DlState::Failed(_)));
        assert!(matches!(&d.state, DlState::Failed(msg) if msg.contains("404")));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn queue_respects_concurrency_limit() {
        let base = serve(10);
        let (mut m, dir) = manager("queue");
        m.configure(dir.clone(), 1, 0);
        let a = m.add(format!("{base}/data/q1.bin"), String::new(), String::new(), None);
        let b = m.add(format!("{base}/data/q2.bin"), String::new(), String::new(), None);
        assert_eq!(m.items.iter().find(|d| d.id == b).unwrap().state, DlState::Queued);
        wait_for(&mut m, a, |d| d.state == DlState::Done);
        wait_for(&mut m, b, |d| d.state == DlState::Done);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn speed_limit_slows_transfer() {
        let base = serve(0);
        let (mut m, dir) = manager("limit");
        m.configure(dir.clone(), 3, 200); // 200 KB/s → 400 KB takes ~2s
        let t = Instant::now();
        let id = m.add(format!("{base}/data/l.bin"), String::new(), String::new(), None);
        wait_for(&mut m, id, |d| d.state == DlState::Done);
        assert!(t.elapsed() >= Duration::from_millis(1500), "finished in {:?}", t.elapsed());
        let _ = fs::remove_dir_all(dir);
    }
}
