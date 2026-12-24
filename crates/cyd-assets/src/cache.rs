//! Bounded in-memory host-side LRU cache for transcoded LVGL assets.
//!
//! Keyed by `(source_hash, TranscodeOptions)` so repeated scene syncs and layout refreshes
//! avoid re-decoding or re-rasterizing icons and album art.

use std::collections::HashMap;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::{AssetError, EncodedAsset, TranscodeOptions};

/// Default maximum number of cached assets if callers use [`AssetCache::default`].
pub const DEFAULT_CACHE_MAX_ENTRIES: usize = 256;

/// Default maximum total encoded asset payload bytes (`16 MiB`) for [`AssetCache::default`].
pub const DEFAULT_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Compute the 32-byte SHA-256 hash of raw source bytes (PNG/JPEG/WebP/SVG) for cache keying.
#[must_use]
pub fn hash_source_bytes(source: &[u8]) -> [u8; 32] {
    Sha256::digest(source).into()
}

/// Cache key uniquely identifying a transcoded output from its source bytes and options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AssetCacheKey {
    /// SHA-256 digest of the raw input image or SVG bytes.
    pub source_hash: [u8; 32],
    /// Exact transcoding parameters (dimensions, format, target, resize mode, stride alignment).
    pub options: TranscodeOptions,
}

impl AssetCacheKey {
    /// Construct a key from a precomputed source SHA-256 hash and [`TranscodeOptions`].
    #[must_use]
    pub const fn new(source_hash: [u8; 32], options: TranscodeOptions) -> Self {
        Self {
            source_hash,
            options,
        }
    }

    /// Hash raw source bytes and pair them with [`TranscodeOptions`].
    #[must_use]
    pub fn from_source(source: &[u8], options: TranscodeOptions) -> Self {
        Self {
            source_hash: hash_source_bytes(source),
            options,
        }
    }
}

#[derive(Debug)]
struct EntryNode {
    key: AssetCacheKey,
    value: Arc<EncodedAsset>,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Bounded O(1) LRU cache storing transcoded [`EncodedAsset`] values by
/// `(source_hash, TranscodeOptions)`.
///
/// Enforces both an entry-count limit (`max_entries`) and an encoded-byte budget (`max_bytes`).
#[derive(Debug)]
pub struct AssetCache {
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
    index: HashMap<AssetCacheKey, usize>,
    slots: Vec<Option<EntryNode>>,
    free_slots: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl Default for AssetCache {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_MAX_ENTRIES, DEFAULT_CACHE_MAX_BYTES)
    }
}

impl AssetCache {
    /// Create a new bounded LRU cache enforcing `max_entries` and `max_bytes`.
    ///
    /// Passing `0` for either limit creates a disabled no-op cache that never retains entries.
    #[must_use]
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            total_bytes: 0,
            index: HashMap::new(),
            slots: Vec::new(),
            free_slots: Vec::new(),
            head: None,
            tail: None,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// Number of assets currently stored in the cache.
    #[must_use]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// Returns `true` if no assets are currently cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Current sum of `asset.data.len()` across all cached entries.
    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Configured maximum entry count.
    #[must_use]
    pub const fn max_entries(&self) -> usize {
        self.max_entries
    }

    /// Configured maximum encoded byte budget.
    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Cumulative cache hit count.
    #[must_use]
    pub const fn hits(&self) -> u64 {
        self.hits
    }

    /// Cumulative cache miss count.
    #[must_use]
    pub const fn misses(&self) -> u64 {
        self.misses
    }

    /// Cumulative LRU eviction count.
    #[must_use]
    pub const fn evictions(&self) -> u64 {
        self.evictions
    }

    /// Look up `key`, promoting it to most-recently-used on hit.
    pub fn get(&mut self, key: &AssetCacheKey) -> Option<Arc<EncodedAsset>> {
        if let Some(&idx) = self.index.get(key) {
            self.hits += 1;
            self.promote(idx);
            self.slots[idx].as_ref().map(|node| Arc::clone(&node.value))
        } else {
            self.misses += 1;
            None
        }
    }

    /// Look up `key` without modifying recency order or hit/miss counters.
    #[must_use]
    pub fn peek(&self, key: &AssetCacheKey) -> Option<Arc<EncodedAsset>> {
        let &idx = self.index.get(key)?;
        self.slots[idx].as_ref().map(|node| Arc::clone(&node.value))
    }

    /// Insert `value` under `key`, evicting least-recently-used entries as needed to stay within
    /// `max_entries` and `max_bytes`.
    ///
    /// Returns `true` if stored, or `false` if the cache is disabled or `value.data.len()` exceeds
    /// `max_bytes` (existing entries are preserved when an oversized item cannot fit).
    pub fn insert(&mut self, key: AssetCacheKey, value: Arc<EncodedAsset>) -> bool {
        let item_bytes = value.data.len();

        if self.max_entries == 0 || self.max_bytes == 0 || item_bytes > self.max_bytes {
            let _ = self.remove(&key);
            return false;
        }

        if let Some(&idx) = self.index.get(&key) {
            if let Some(node) = self.slots[idx].as_mut() {
                self.total_bytes = self.total_bytes - node.bytes + item_bytes;
                node.value = value;
                node.bytes = item_bytes;
            }
            self.promote(idx);
            while self.total_bytes > self.max_bytes {
                if !self.evict_lru() {
                    break;
                }
            }
            return true;
        }

        while self.index.len() >= self.max_entries
            || self.total_bytes.saturating_add(item_bytes) > self.max_bytes
        {
            if !self.evict_lru() {
                break;
            }
        }

        let node = EntryNode {
            key,
            value,
            bytes: item_bytes,
            prev: None,
            next: None,
        };

        let idx = if let Some(free_idx) = self.free_slots.pop() {
            self.slots[free_idx] = Some(node);
            free_idx
        } else {
            self.slots.push(Some(node));
            self.slots.len() - 1
        };

        self.index.insert(key, idx);
        self.total_bytes += item_bytes;
        self.push_front(idx);
        true
    }

    /// Return the cached asset for `key`, or compute it with `producer` on a miss and insert it.
    pub fn get_or_try_insert_with<F>(
        &mut self,
        key: AssetCacheKey,
        producer: F,
    ) -> Result<Arc<EncodedAsset>, AssetError>
    where
        F: FnOnce() -> Result<EncodedAsset, AssetError>,
    {
        if let Some(hit) = self.get(&key) {
            return Ok(hit);
        }
        let asset = Arc::new(producer()?);
        let _ = self.insert(key, Arc::clone(&asset));
        Ok(asset)
    }

    /// Remove an entry by key, returning its value if present.
    pub fn remove(&mut self, key: &AssetCacheKey) -> Option<Arc<EncodedAsset>> {
        let idx = self.index.remove(key)?;
        self.detach(idx);
        let node = self.slots[idx].take()?;
        self.free_slots.push(idx);
        self.total_bytes -= node.bytes;
        Some(node.value)
    }

    /// Remove all entries from the cache (preserves cumulative statistics).
    pub fn clear(&mut self) {
        self.index.clear();
        self.slots.clear();
        self.free_slots.clear();
        self.head = None;
        self.tail = None;
        self.total_bytes = 0;
    }

    fn promote(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.detach(idx);
        self.push_front(idx);
    }

    fn detach(&mut self, idx: usize) {
        let (prev, next) = match self.slots[idx].as_mut() {
            Some(node) => {
                let p = node.prev.take();
                let n = node.next.take();
                (p, n)
            }
            None => return,
        };

        if let Some(p) = prev {
            if let Some(p_node) = self.slots[p].as_mut() {
                p_node.next = next;
            }
        } else {
            self.head = next;
        }

        if let Some(n) = next {
            if let Some(n_node) = self.slots[n].as_mut() {
                n_node.prev = prev;
            }
        } else {
            self.tail = prev;
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        if let Some(node) = self.slots[idx].as_mut() {
            node.prev = None;
            node.next = old_head;
        }

        if let Some(h) = old_head {
            if let Some(h_node) = self.slots[h].as_mut() {
                h_node.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }

        self.head = Some(idx);
    }

    fn evict_lru(&mut self) -> bool {
        let Some(lru_idx) = self.tail else {
            return false;
        };
        self.detach(lru_idx);
        let Some(node) = self.slots[lru_idx].take() else {
            return false;
        };
        self.free_slots.push(lru_idx);
        self.index.remove(&node.key);
        self.total_bytes -= node.bytes;
        self.evictions += 1;
        true
    }
}
