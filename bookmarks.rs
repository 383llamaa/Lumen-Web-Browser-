//! bookmarks.rs: persistent bookmarks (never used by private tabs).

use serde::{Deserialize, Serialize};

use crate::history::{load_json, save_json};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Bookmark {
    pub title: String,
    pub url: String,
}

pub struct Bookmarks {
    pub items: Vec<Bookmark>,
}

impl Bookmarks {
    pub fn load() -> Self {
        Self { items: load_json("bookmarks.json") }
    }

    pub fn save(&self) {
        save_json("bookmarks.json", &self.items);
    }

    pub fn contains(&self, url: &str) -> bool {
        self.items.iter().any(|b| b.url == url)
    }

    /// Returns true if the page is now bookmarked.
    pub fn toggle(&mut self, url: &str, title: &str) -> bool {
        let added = if let Some(pos) = self.items.iter().position(|b| b.url == url) {
            self.items.remove(pos);
            false
        } else {
            let title = if title.is_empty() { url } else { title };
            self.items.push(Bookmark { title: title.into(), url: url.into() });
            true
        };
        self.save();
        added
    }

    pub fn remove(&mut self, idx: usize) {
        if idx < self.items.len() {
            self.items.remove(idx);
            self.save();
        }
    }

    pub fn move_by(&mut self, idx: usize, delta: i32) {
        let new = idx as i32 + delta;
        if idx < self.items.len() && new >= 0 && (new as usize) < self.items.len() {
            self.items.swap(idx, new as usize);
            self.save();
        }
    }

    pub fn rename(&mut self, idx: usize, title: String) {
        if let Some(b) = self.items.get_mut(idx) {
            if !title.trim().is_empty() {
                b.title = title;
                self.save();
            }
        }
    }
}
