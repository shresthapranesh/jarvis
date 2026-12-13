//! The extracted full text of the pages read lately, by URL, so a longer or
//! later window of one (`max_chars` / `offset`) costs no fetch. In memory:
//! one server reads for every command, so there is one cache. Small on
//! purpose — 15 minutes, 32 entries, 16 M characters — and only for what a
//! read got whole: failures and the one-line notes about a binary aren't
//! kept, and an explicit browser read takes only text the browser made.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const TTL: Duration = Duration::from_secs(15 * 60);
pub const ENTRIES: usize = 32;
pub const CHARS: usize = 16_000_000;

struct Entry {
    text: std::sync::Arc<str>,
    /// When it was read: it expires `ttl` after.
    stamp: Instant,
    /// Last used — the oldest goes first past the caps.
    used: Instant,
    browser: bool,
    chars: usize,
}

pub struct Cache {
    entries: Mutex<HashMap<String, Entry>>,
    ttl: Duration,
    max_entries: usize,
    max_chars: usize,
}

impl Default for Cache {
    fn default() -> Self {
        Cache::new(TTL, ENTRIES, CHARS)
    }
}

impl Cache {
    pub fn new(ttl: Duration, max_entries: usize, max_chars: usize) -> Self {
        Cache { entries: Default::default(), ttl, max_entries, max_chars }
    }

    /// Fresh text for `url`; with `browser`, only text the browser made —
    /// asking for it means the plain fetch wasn't good enough.
    pub fn get(&self, url: &str, browser: bool) -> Option<std::sync::Arc<str>> {
        let mut entries = self.entries.lock().expect("cache lock");
        let entry = entries.get_mut(url)?;
        if entry.stamp.elapsed() > self.ttl {
            entries.remove(url);
            return None;
        }
        if browser && !entry.browser {
            return None;
        }
        entry.used = Instant::now();
        Some(entry.text.clone())
    }

    pub fn put(&self, url: &str, text: &str, browser: bool) {
        let chars = text.chars().count();
        let mut entries = self.entries.lock().expect("cache lock");
        if chars > self.max_chars {
            entries.remove(url);
            return;
        }
        let now = Instant::now();
        entries.insert(url.to_string(), Entry { text: text.into(), stamp: now, used: now, browser, chars });
        // Expired entries first, then the least recently used past the caps.
        entries.retain(|_, e| e.stamp.elapsed() <= self.ttl);
        let mut total: usize = entries.values().map(|e| e.chars).sum();
        while entries.len() > self.max_entries || total > self.max_chars {
            let Some(oldest) = entries.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| k.clone()) else { break };
            if let Some(gone) = entries.remove(&oldest) {
                total -= gone.chars;
            }
        }
    }

    /// (entries, characters) held.
    #[cfg(test)]
    pub fn usage(&self) -> (usize, usize) {
        let entries = self.entries.lock().expect("cache lock");
        (entries.len(), entries.values().map(|e| e.chars).sum())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_entry_goes_first() {
        let cache = Cache::new(TTL, 2, CHARS);
        cache.put("a", "x", false);
        cache.put("b", "y", false);
        cache.get("a", false);
        cache.put("c", "z", false);
        assert!(cache.get("a", false).is_some());
        assert!(cache.get("b", false).is_none());
        assert_eq!(cache.usage(), (2, 2));
    }

    #[test]
    fn it_is_bounded_in_characters_and_time() {
        let cache = Cache::new(TTL, 32, 50);
        cache.put("a", &"x".repeat(30), false);
        cache.put("b", &"y".repeat(30), false);
        assert!(cache.get("a", false).is_none());
        assert!(cache.usage().1 <= 50);
        cache.put("big", &"z".repeat(51), false);
        assert!(cache.get("big", false).is_none());
        let expired = Cache::new(Duration::ZERO, 32, CHARS);
        expired.put("a", "x", false);
        std::thread::sleep(Duration::from_millis(2));
        assert!(expired.get("a", false).is_none());
    }

    #[test]
    fn a_browser_read_takes_only_browser_text() {
        let cache = Cache::default();
        cache.put("a", "plain", false);
        assert!(cache.get("a", true).is_none());
        assert_eq!(cache.get("a", false).as_deref(), Some("plain"));
        cache.put("a", "rendered", true);
        assert_eq!(cache.get("a", true).as_deref(), Some("rendered"));
        assert_eq!(cache.get("a", false).as_deref(), Some("rendered"));
    }
}
