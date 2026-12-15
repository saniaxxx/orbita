//! A small in-memory TTL cache for search results.
//!
//! Only successful responses are cached; errors are never stored. The cache
//! is intentionally minimal: one `Mutex`, a `HashMap` and an insertion-order
//! queue for eviction. A search service is low-traffic and the whole point is
//! to spare DuckDuckGo repeated identical requests, not to be a general cache.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::clock::Clock;
use crate::engine::RawResult;

struct Entry {
    stored_millis: u64,
    results: Vec<RawResult>,
}

struct Inner {
    entries: HashMap<String, Entry>,
    order: VecDeque<String>,
}

pub struct TtlCache {
    inner: Mutex<Inner>,
    ttl_millis: u64,
    max_entries: usize,
    clock: Arc<dyn Clock>,
}

impl TtlCache {
    pub fn new(ttl: Duration, max_entries: usize, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                entries: HashMap::new(),
                order: VecDeque::new(),
            }),
            ttl_millis: ttl.as_millis() as u64,
            max_entries: max_entries.max(1),
            clock,
        }
    }

    /// A live entry, if any. Expired entries are dropped on the way.
    pub fn get(&self, key: &str) -> Option<Vec<RawResult>> {
        let mut inner = self.inner.lock().expect("cache mutex poisoned");
        let now = self.clock.now_millis();
        match inner.entries.get(key) {
            Some(entry) if now.saturating_sub(entry.stored_millis) < self.ttl_millis => {
                Some(entry.results.clone())
            }
            Some(_) => {
                inner.entries.remove(key);
                inner.order.retain(|queued| queued != key);
                None
            }
            None => None,
        }
    }

    /// Store `results` under `key`, evicting the oldest entries beyond the
    /// configured maximum. Re-inserting an existing key refreshes its value
    /// and TTL without changing its place in the eviction order.
    pub fn insert(&self, key: &str, results: Vec<RawResult>) {
        let mut inner = self.inner.lock().expect("cache mutex poisoned");
        let now = self.clock.now_millis();
        if let Some(entry) = inner.entries.get_mut(key) {
            entry.stored_millis = now;
            entry.results = results;
            return;
        }
        inner.entries.insert(
            key.to_owned(),
            Entry {
                stored_millis: now,
                results,
            },
        );
        inner.order.push_back(key.to_owned());
        while inner.entries.len() > self.max_entries {
            let Some(oldest) = inner.order.pop_front() else {
                break;
            };
            inner.entries.remove(&oldest);
        }
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .expect("cache mutex poisoned")
            .entries
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::MockClock;

    fn result(url: &str) -> RawResult {
        RawResult {
            title: "t".to_owned(),
            url: url.to_owned(),
            content: "c".to_owned(),
        }
    }

    #[test]
    fn returns_a_stored_entry_until_the_ttl_expires() {
        let clock = Arc::new(MockClock::new(1_000));
        let cache = TtlCache::new(Duration::from_secs(60), 8, clock.clone());
        cache.insert("q", vec![result("https://a.example")]);

        clock.advance(59_000);
        assert_eq!(
            cache.get("q"),
            Some(vec![result("https://a.example")]),
            "still inside the TTL"
        );

        clock.advance(1_000);
        assert_eq!(cache.get("q"), None, "TTL expired");
        assert!(cache.is_empty(), "expired entry is dropped on read");
    }

    #[test]
    fn reinserting_after_expiry_does_not_duplicate_the_eviction_order() {
        let clock = Arc::new(MockClock::new(0));
        let cache = TtlCache::new(Duration::from_secs(60), 2, clock.clone());
        cache.insert("a", vec![result("u1")]);
        clock.advance(40_000);
        cache.insert("b", vec![result("u2")]);
        clock.advance(21_000);
        // `a` expired at 60s; reading it drops the key from the order too.
        assert_eq!(cache.get("a"), None);
        cache.insert("a", vec![result("u3")]);
        cache.insert("c", vec![result("u4")]);

        // `b` is the oldest live entry; the reinserted `a` must survive.
        assert_eq!(cache.get("b"), None, "oldest live entry is evicted");
        assert!(cache.get("a").is_some());
        assert!(cache.get("c").is_some());
    }

    #[test]
    fn evicts_the_oldest_entry_beyond_the_maximum() {
        let clock = Arc::new(MockClock::new(0));
        let cache = TtlCache::new(Duration::from_secs(60), 2, clock);
        cache.insert("a", vec![result("u1")]);
        cache.insert("b", vec![result("u2")]);
        cache.insert("c", vec![result("u3")]);

        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("a"), None, "oldest was evicted");
        assert!(cache.get("b").is_some());
        assert!(cache.get("c").is_some());
    }

    #[test]
    fn reinserting_refreshes_value_and_ttl() {
        let clock = Arc::new(MockClock::new(0));
        let cache = TtlCache::new(Duration::from_secs(60), 8, clock.clone());
        cache.insert("q", vec![result("u1")]);
        clock.advance(50_000);
        cache.insert("q", vec![result("u2")]);
        clock.advance(50_000);
        assert_eq!(
            cache.get("q"),
            Some(vec![result("u2")]),
            "refreshed at t=50s, so still live at t=100s"
        );
    }
}
