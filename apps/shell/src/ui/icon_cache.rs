//! Decoded application icons, bounded in number.
//!
//! A full cache forgets the icon drawn or asked for longest ago, but never one the caller lists
//! as in use: nothing asks again for the icon of an idle tray item or window, so forgetting it
//! would leave the fallback on screen. The cache exceeds its capacity only when the icons in use
//! alone do.
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    sync::Arc,
};
use thornyui::Image;

/// An icon's [`floaters_desktop::icons::key`] and its size in physical pixels.
pub(crate) type IconKey = (String, u32);

struct Entry {
    image: Arc<Image>,
    /// [`IconCache::clock`] at the last use.
    used: Cell<u64>,
}

pub(crate) struct IconCache {
    entries: HashMap<IconKey, Entry>,
    capacity: usize,
    /// Counts uses, to order entries by age.
    clock: Cell<u64>,
}

impl IconCache {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            capacity,
            clock: Cell::new(0),
        }
    }

    /// The icon under `key`, which counts as a use.
    pub(crate) fn get(&self, key: &IconKey) -> Option<&Arc<Image>> {
        let entry = self.entries.get(key)?;
        entry.used.set(self.tick());
        Some(&entry.image)
    }

    /// Whether storing `count` more icons may forget others.
    pub(crate) fn overflows(&self, count: usize) -> bool {
        self.entries.len().saturating_add(count) > self.capacity
    }

    /// Stores `image`, forgetting the least recently used icon outside `in_use` when full.
    pub(crate) fn insert(&mut self, key: IconKey, image: Arc<Image>, in_use: &HashSet<IconKey>) {
        if self.entries.len() >= self.capacity && !self.entries.contains_key(&key) {
            let oldest = self
                .entries
                .iter()
                .filter(|(key, _)| !in_use.contains(*key))
                .min_by_key(|(_, entry)| entry.used.get())
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                self.entries.remove(&oldest);
            }
        }
        let used = Cell::new(self.tick());
        self.entries.insert(key, Entry { image, used });
    }

    fn tick(&self) -> u64 {
        let now = self.clock.get().saturating_add(1);
        self.clock.set(now);
        now
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> IconKey {
        (name.to_owned(), 16)
    }

    fn insert(cache: &mut IconCache, name: &str, in_use: &HashSet<IconKey>) {
        cache.insert(key(name), thornyui::images::fallback_icon(), in_use);
    }

    #[test]
    fn a_flood_of_new_icons_never_evicts_one_in_use() {
        let mut cache = IconCache::new(4);
        let in_use = HashSet::from([key("idle")]);
        insert(&mut cache, "idle", &in_use);
        for index in 0..20 {
            insert(&mut cache, &format!("status_{index}"), &in_use);
        }
        assert!(cache.get(&key("idle")).is_some());
        assert!(cache.get(&key("status_19")).is_some());
        assert_eq!(cache.entries.len(), 4);
    }

    #[test]
    fn a_full_cache_forgets_only_the_least_recently_used_icon() {
        let mut cache = IconCache::new(3);
        let in_use = HashSet::new();
        for name in ["a", "b", "c"] {
            insert(&mut cache, name, &in_use);
        }
        assert!(!cache.overflows(0) && cache.overflows(1));
        cache.get(&key("a"));
        insert(&mut cache, "d", &in_use);
        assert!(cache.get(&key("b")).is_none());
        for name in ["a", "c", "d"] {
            assert!(cache.get(&key(name)).is_some(), "{name}");
        }
    }

    #[test]
    fn icons_in_use_may_exceed_the_capacity() {
        let mut cache = IconCache::new(1);
        let in_use = HashSet::from([key("a"), key("b")]);
        insert(&mut cache, "a", &in_use);
        insert(&mut cache, "b", &in_use);
        assert!(cache.get(&key("a")).is_some() && cache.get(&key("b")).is_some());
    }
}
