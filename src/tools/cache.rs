//! In-memory cache shared across the server: each entry has a time to live, and the least
//! recently used entries go first once the cache is over its size budget. Plugins reach it
//! through host functions (see `docs/PLUGINS.md`); server code can use it directly.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

pub struct MemoryCache {
    inner: Mutex<CacheInner>,
    max_bytes: usize,
    max_value_bytes: usize,
    max_ttl: Duration,
}

#[derive(Default)]
struct CacheInner {
    entries: HashMap<String, CacheEntry>,
    bytes: usize,
    tick: u64,
}

struct CacheEntry {
    value: String,
    expires: Instant,
    last_used: u64,
}

impl CacheEntry {
    fn size(key: &str, value: &str) -> usize {
        key.len() + value.len()
    }
}

impl CacheInner {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn remove(&mut self, key: &str) -> bool {
        match self.entries.remove(key) {
            Some(entry) => {
                self.bytes -= CacheEntry::size(key, &entry.value);
                true
            }
            None => false,
        }
    }

    fn sweep_expired(&mut self, now: Instant) {
        let expired = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.expires <= now)
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in expired {
            self.remove(&key);
        }
    }

    fn evict_least_recently_used(&mut self) {
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone());
        if let Some(key) = oldest {
            self.remove(&key);
        }
    }
}

impl MemoryCache {
    /// `max_bytes` bounds keys and values together; a value over `max_value_bytes` is not
    /// stored, and a time to live is capped at `max_ttl`.
    pub fn new(max_bytes: usize, max_value_bytes: usize, max_ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(CacheInner::default()),
            max_bytes,
            max_value_bytes,
            max_ttl,
        }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.get_at(key, Instant::now())
    }

    /// Stores `value` for `ttl` (at most the cache's `max_ttl`). Returns false, storing
    /// nothing, when the value is too large or the time to live is zero.
    pub fn set(&self, key: String, value: String, ttl: Duration) -> bool {
        self.set_at(key, value, ttl, Instant::now())
    }

    pub fn remove(&self, key: &str) -> bool {
        self.lock().remove(key)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CacheInner> {
        // The cache holds no invariant a panic could break halfway: keep using it.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn get_at(&self, key: &str, now: Instant) -> Option<String> {
        let mut inner = self.lock();
        let tick = inner.next_tick();
        let entry = inner.entries.get_mut(key)?;
        if entry.expires <= now {
            inner.remove(key);
            return None;
        }
        entry.last_used = tick;
        Some(entry.value.clone())
    }

    fn set_at(&self, key: String, value: String, ttl: Duration, now: Instant) -> bool {
        let size = CacheEntry::size(&key, &value);
        if ttl.is_zero() || value.len() > self.max_value_bytes || size > self.max_bytes {
            return false;
        }
        let mut inner = self.lock();
        inner.remove(&key);
        if inner.bytes + size > self.max_bytes {
            inner.sweep_expired(now);
        }
        while inner.bytes + size > self.max_bytes {
            inner.evict_least_recently_used();
        }
        let last_used = inner.next_tick();
        inner.bytes += size;
        inner.entries.insert(
            key,
            CacheEntry {
                value,
                expires: now + ttl.min(self.max_ttl),
                last_used,
            },
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(max_bytes: usize) -> MemoryCache {
        MemoryCache::new(max_bytes, 8, Duration::from_secs(60))
    }

    #[test]
    fn entries_expire_and_time_to_live_is_capped() {
        let cache = cache(100);
        let now = Instant::now();
        assert!(cache.set_at("a".into(), "1".into(), Duration::from_secs(10), now));
        assert_eq!(Some("1".to_string()), cache.get_at("a", now));
        assert_eq!(None, cache.get_at("a", now + Duration::from_secs(10)));

        assert!(cache.set_at("b".into(), "2".into(), Duration::from_secs(3600), now));
        assert_eq!(None, cache.get_at("b", now + Duration::from_secs(60)));
    }

    #[test]
    fn least_recently_used_entries_go_first_past_the_budget() {
        // Each entry is 2 bytes: 3 fit.
        let cache = cache(6);
        let now = Instant::now();
        let ttl = Duration::from_secs(10);
        for key in ["a", "b", "c"] {
            assert!(cache.set_at(key.into(), "1".into(), ttl, now));
        }
        assert!(cache.get_at("a", now).is_some());
        assert!(cache.set_at("d".into(), "1".into(), ttl, now));
        assert!(cache.get_at("a", now).is_some());
        assert!(cache.get_at("b", now).is_none());
        assert!(cache.get_at("c", now).is_some());
        assert!(cache.get_at("d", now).is_some());
    }

    #[test]
    fn expired_entries_make_room_before_live_ones() {
        let cache = cache(4);
        let now = Instant::now();
        assert!(cache.set_at("a".into(), "1".into(), Duration::from_secs(1), now));
        assert!(cache.set_at("b".into(), "1".into(), Duration::from_secs(10), now));
        let later = now + Duration::from_secs(2);
        assert!(cache.get_at("b", later).is_some());
        assert!(cache.set_at("c".into(), "1".into(), Duration::from_secs(10), later));
        assert!(cache.get_at("b", later).is_some());
        assert!(cache.get_at("c", later).is_some());
    }

    #[test]
    fn values_too_large_or_without_time_to_live_are_not_stored() {
        let cache = cache(100);
        assert!(!cache.set("a".into(), "123456789".into(), Duration::from_secs(10)));
        assert!(!cache.set("a".into(), "1".into(), Duration::ZERO));
        assert!(cache.get("a").is_none());

        assert!(cache.set("a".into(), "1".into(), Duration::from_secs(10)));
        assert!(cache.set("a".into(), "22".into(), Duration::from_secs(10)));
        assert_eq!(Some("22".to_string()), cache.get("a"));
        assert!(cache.remove("a"));
        assert!(!cache.remove("a"));
        assert_eq!(0, cache.lock().bytes);
    }
}
