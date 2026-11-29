//! history.rs: persistent browsing history (normal tabs only) + tiny JSON storage helpers.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

const MAX_ENTRIES: usize = 3000; // hard cap keeps RAM + disk small

pub fn app_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("lumen")
}

pub fn load_json<T: DeserializeOwned + Default>(file: &str) -> T {
    fs::read_to_string(app_dir().join(file))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_json<T: Serialize>(file: &str, value: &T) {
    let dir = app_dir();
    let _ = fs::create_dir_all(&dir);
    if let Ok(text) = serde_json::to_string(value) {
        let tmp = dir.join(format!("{file}.tmp"));
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, dir.join(file));
        }
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub visited: u64,
    pub visits: u32,
}

pub struct History {
    pub entries: Vec<HistoryEntry>, // newest first
    dirty: bool,
}

impl History {
    pub fn load() -> Self {
        Self { entries: load_json("history.json"), dirty: false }
    }

    pub fn record(&mut self, url: &str, title: &str) {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return;
        }
        let now = unix_now();
        self.dirty = true;
        if let Some(pos) = self.entries.iter().position(|e| e.url == url) {
            let mut e = self.entries.remove(pos);
            e.visits += 1;
            e.visited = now;
            if !title.is_empty() {
                e.title = title.to_string();
            }
            self.entries.insert(0, e);
        } else {
            self.entries.insert(
                0,
                HistoryEntry { url: url.into(), title: title.into(), visited: now, visits: 1 },
            );
            self.entries.truncate(MAX_ENTRIES);
        }
    }

    pub fn set_title(&mut self, url: &str, title: &str) {
        if title.is_empty() {
            return;
        }
        if let Some(e) = self.entries.iter_mut().take(20).find(|e| e.url == url) {
            if e.title != title {
                e.title = title.to_string();
                self.dirty = true;
            }
        }
    }

    pub fn remove_url(&mut self, url: &str) {
        self.entries.retain(|e| e.url != url);
        self.dirty = true;
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.dirty = true;
    }

    pub fn save_if_dirty(&mut self) {
        if self.dirty {
            save_json("history.json", &self.entries);
            self.dirty = false;
        }
    }
}
