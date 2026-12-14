//! Per-pane caches that a closed pane or popup cannot write into again
//! (handoff 4 task 17; audit L-11 and evidence item 9, code review PANE-9).
//!
//! CEF's UI thread fills a pane's or popup's caches (the next paint to draw,
//! the selected text) through its handlers, and the GTK main thread empties
//! them when the pane or popup closes. CEF can still deliver a paint or a
//! selection change after that close, until the browser is really gone, and
//! pane keys are reused per provider, so a late write would be shown or copied
//! in the next pane opened under that key, possibly for the next account.
//!
//! Every handler is handed a generation number when it is built, and a close
//! retires the generation of what it closed: from then on that handler's
//! writes are dropped, while a handler built after it (a newer popup, or the
//! pane reopened) still writes. Plain data behind a mutex, no CEF types, so it
//! is tested on its own.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use super::{lock_recover, PaneKey};

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// A fresh generation for a handler being built. Never 0, never reused.
pub fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
}

struct Inner<V> {
    values: HashMap<PaneKey, V>,
    /// Writes for a key from a generation below this are dropped.
    retired_below: HashMap<PaneKey, u64>,
}

/// One cache, keyed by pane key, that closed handlers cannot write into.
pub struct GatedCache<V> {
    inner: Mutex<Inner<V>>,
}

impl<V> Default for GatedCache<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> GatedCache<V> {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                values: HashMap::new(),
                retired_below: HashMap::new(),
            }),
        }
    }

    /// Store `value` for `key` from the handler of `generation`. Returns false,
    /// and drops the value, when that handler's pane or popup has been closed.
    pub fn put(&self, key: &PaneKey, generation: u64, value: V) -> bool {
        let mut inner = lock_recover(&self.inner);
        if inner
            .retired_below
            .get(key)
            .is_some_and(|below| generation < *below)
        {
            return false;
        }
        inner.values.insert(key.clone(), value);
        true
    }

    /// The handler of `generation` under `key` is closed: drop what is cached
    /// for `key` and refuse its later writes. A handler built after it keeps
    /// writing.
    pub fn retire(&self, key: &PaneKey, generation: u64) {
        let mut inner = lock_recover(&self.inner);
        inner.values.remove(key);
        let below = inner.retired_below.entry(key.clone()).or_insert(0);
        *below = (*below).max(generation.saturating_add(1));
    }

    /// Drop every cached value (sign-out and app exit). Retired generations
    /// stay retired.
    pub fn clear_all(&self) {
        lock_recover(&self.inner).values.clear();
    }

    /// Take every cached value, leaving the cache empty.
    pub fn take_all(&self) -> Vec<(PaneKey, V)> {
        lock_recover(&self.inner).values.drain().collect()
    }

    #[cfg(test)]
    pub fn contains(&self, key: &PaneKey) -> bool {
        lock_recover(&self.inner).values.contains_key(key)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        lock_recover(&self.inner).values.is_empty()
    }
}

impl<V: Clone> GatedCache<V> {
    pub fn get(&self, key: &PaneKey) -> Option<V> {
        lock_recover(&self.inner).values.get(key).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: &str) -> PaneKey {
        k.to_string()
    }

    #[test]
    fn a_closed_handlers_late_write_is_dropped() {
        let cache = GatedCache::new();
        let old = next_generation();
        assert!(cache.put(&key("p"), old, "selected on the old page"));
        cache.retire(&key("p"), old);
        assert_eq!(
            cache.get(&key("p")),
            None,
            "the close left the value behind"
        );
        assert!(!cache.put(&key("p"), old, "arrived after the close"));
        assert_eq!(cache.get(&key("p")), None, "a late write came back");
    }

    #[test]
    fn a_handler_built_after_the_close_still_writes() {
        let cache = GatedCache::new();
        let old = next_generation();
        let new = next_generation();
        // The replacement popup was built (on CEF's UI thread) before the old
        // one's close was handled on the main thread.
        cache.retire(&key("p"), old);
        assert!(cache.put(&key("p"), new, "new popup"));
        assert_eq!(cache.get(&key("p")), Some("new popup"));
        // Retiring the old generation again does not reach the newer one's
        // later writes, but it still clears the slot.
        cache.retire(&key("p"), old);
        assert!(cache.put(&key("p"), new, "new popup, again"));
    }

    #[test]
    fn retiring_never_lowers_the_bar() {
        let cache = GatedCache::new();
        let a = next_generation();
        let b = next_generation();
        cache.retire(&key("p"), b);
        cache.retire(&key("p"), a);
        assert!(!cache.put(&key("p"), b, "b is closed"));
    }

    #[test]
    fn other_keys_are_untouched() {
        let cache = GatedCache::new();
        let g = next_generation();
        assert!(cache.put(&key("a"), g, 1));
        assert!(cache.put(&key("b"), g, 2));
        cache.retire(&key("a"), g);
        assert_eq!(cache.get(&key("b")), Some(2));
        assert!(cache.contains(&key("b")));
    }

    #[test]
    fn clear_all_empties_every_key_and_keeps_retirements() {
        let cache = GatedCache::new();
        let g = next_generation();
        cache.put(&key("a"), g, 1);
        cache.put(&key("b"), g, 2);
        cache.retire(&key("a"), g);
        cache.clear_all();
        assert!(cache.is_empty());
        assert!(!cache.put(&key("a"), g, 3));
        assert!(cache.put(&key("b"), g, 4));
    }

    #[test]
    fn take_all_drains() {
        let cache = GatedCache::new();
        let g = next_generation();
        cache.put(&key("a"), g, 1);
        let mut taken = cache.take_all();
        taken.sort();
        assert_eq!(taken, vec![(key("a"), 1)]);
        assert!(cache.is_empty());
    }

    #[test]
    fn generations_are_unique_and_never_zero() {
        let a = next_generation();
        let b = next_generation();
        assert!(a > 0 && b > a);
    }
}
