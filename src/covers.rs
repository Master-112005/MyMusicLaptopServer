//! In-memory cache of the covers that have been served recently.
//!
//! Extracting a cover means parsing the audio file, and shrinking it means
//! decoding a large image. Both are worth doing once. Entries are keyed by the
//! file's size and modification time, so an edited file is read again.

use crate::library::CoverData;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;
use tokio::sync::Semaphore;

/// Upper bound for the cached image bytes.
const BUDGET_BYTES: usize = 16 * 1024 * 1024;
/// Very large originals are never cached, so they cannot flush everything else.
const MAX_ENTRY_BYTES: usize = 512 * 1024;
/// Covers decoded at the same time. A 3000 x 3000 image needs about 27 MB
/// while it is being resized, so this bounds the peak memory use.
const CONCURRENT_DECODES: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CoverKey {
    pub path: PathBuf,
    pub file_len: u64,
    pub modified: Option<SystemTime>,
    /// Requested thumbnail size, or 0 for the original picture.
    pub size: u32,
}

#[derive(Default)]
struct Cached {
    covers: HashMap<CoverKey, Arc<CoverData>>,
    /// Least recently used first.
    order: VecDeque<CoverKey>,
    bytes: usize,
}

pub struct CoverCache {
    cached: Mutex<Cached>,
    pub decoders: Arc<Semaphore>,
}

impl Default for CoverCache {
    fn default() -> Self {
        Self {
            cached: Mutex::default(),
            decoders: Arc::new(Semaphore::new(CONCURRENT_DECODES)),
        }
    }
}

impl CoverCache {
    fn cached(&self) -> std::sync::MutexGuard<'_, Cached> {
        self.cached.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(&self, key: &CoverKey) -> Option<Arc<CoverData>> {
        let mut cached = self.cached();
        let cover = cached.covers.get(key)?.clone();
        if let Some(position) = cached.order.iter().position(|other| other == key) {
            if let Some(used) = cached.order.remove(position) {
                cached.order.push_back(used);
            }
        }
        Some(cover)
    }

    pub fn insert(&self, key: CoverKey, cover: Arc<CoverData>) {
        if cover.data.len() > MAX_ENTRY_BYTES {
            return;
        }
        let mut cached = self.cached();
        if cached.covers.contains_key(&key) {
            return;
        }
        cached.bytes += cover.data.len();
        cached.order.push_back(key.clone());
        cached.covers.insert(key, cover);
        while cached.bytes > BUDGET_BYTES {
            let Some(oldest) = cached.order.pop_front() else {
                break;
            };
            if let Some(removed) = cached.covers.remove(&oldest) {
                cached.bytes -= removed.data.len();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> CoverKey {
        CoverKey {
            path: name.into(),
            file_len: 1,
            modified: None,
            size: 512,
        }
    }

    fn cover(bytes: usize) -> Arc<CoverData> {
        Arc::new(CoverData {
            mime: "image/jpeg".to_owned(),
            data: vec![0; bytes],
        })
    }

    #[test]
    fn evicts_least_recently_used_and_skips_huge_covers() {
        let cache = CoverCache::default();
        let count = BUDGET_BYTES / MAX_ENTRY_BYTES;
        for index in 0..count {
            cache.insert(key(&index.to_string()), cover(MAX_ENTRY_BYTES));
        }
        assert!(cache.get(&key("0")).is_some(), "touch the oldest entry");
        cache.insert(key("new"), cover(MAX_ENTRY_BYTES));
        assert!(cache.get(&key("0")).is_some());
        assert!(cache.get(&key("1")).is_none());

        cache.insert(key("huge"), cover(MAX_ENTRY_BYTES + 1));
        assert!(cache.get(&key("huge")).is_none());
    }
}
