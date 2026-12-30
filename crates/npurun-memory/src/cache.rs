//! A byte-bounded LRU cache for immutable weight chunks.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::Arc;

use thiserror::Error;

/// Errors returned when inserting a chunk into ChunkCache.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CacheError {
    /// The chunk itself is larger than the entire cache.
    #[error("chunk size ({size_bytes} bytes) exceeds cache capacity ({capacity_bytes} bytes)")]
    EntryTooLarge {
        /// Size of the incoming chunk.
        size_bytes: u64,
        /// Total cache capacity.
        capacity_bytes: u64,
    },
    /// Empty chunks would let cache metadata grow without using the byte budget.
    #[error("empty chunks cannot be cached")]
    EmptyChunk,
    /// The key is already resident. Existing entries are never silently replaced.
    #[error("chunk key is already present in the cache")]
    KeyAlreadyPresent,
    /// All resident chunks that could make room are currently held by callers.
    #[error(
        "cannot cache {requested_bytes} bytes: {resident_bytes} bytes resident, \
         {capacity_bytes} bytes capacity, and no unpinned entry can be evicted"
    )]
    NoEvictableSpace {
        /// Size of the incoming chunk.
        requested_bytes: u64,
        /// Bytes currently resident.
        resident_bytes: u64,
        /// Total cache capacity.
        capacity_bytes: u64,
    },
}

/// A snapshot of cache occupancy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    /// Number of resident chunks.
    pub resident_chunks: usize,
    /// Bytes occupied by resident chunks.
    pub resident_bytes: u64,
    /// Maximum bytes this cache may retain.
    pub capacity_bytes: u64,
}

/// A least-recently-used cache bounded by payload bytes.
///
/// Values are immutable Arc byte buffers. A returned Arc pins its chunk:
/// the cache will not evict that buffer until every caller drops its handle.
/// This gives inference code a simple lifetime rule for DMA staging and
/// accelerator upload: retain the handle while the bytes are in use.
///
/// This cache is not internally synchronized. DiskChunkReader wraps it in a
/// mutex; other users should choose a lock appropriate to their workload.
pub struct ChunkCache<K> {
    capacity_bytes: u64,
    resident_bytes: u64,
    entries: HashMap<K, Arc<[u8]>>,
    lru: VecDeque<K>,
}

impl<K> ChunkCache<K>
where
    K: Eq + Hash + Clone,
{
    /// Create an empty cache with a byte capacity.
    pub fn new(capacity_bytes: u64) -> Self {
        Self {
            capacity_bytes,
            resident_bytes: 0,
            entries: HashMap::new(),
            lru: VecDeque::new(),
        }
    }

    /// Return a pinned handle to a cached chunk and mark it most-recently used.
    pub fn get(&mut self, key: &K) -> Option<Arc<[u8]>> {
        let value = self.entries.get(key)?.clone();
        if let Some(position) = self.lru.iter().position(|candidate| candidate == key) {
            self.lru.remove(position);
        }
        self.lru.push_back(key.clone());
        Some(value)
    }

    /// Insert a chunk, evicting least-recently-used unpinned chunks as needed.
    ///
    /// Duplicate keys are rejected so a failed insertion cannot destroy a
    /// previously valid cached value.
    pub fn insert(&mut self, key: K, bytes: Arc<[u8]>) -> Result<(), CacheError> {
        if self.entries.contains_key(&key) {
            return Err(CacheError::KeyAlreadyPresent);
        }

        let size_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size_bytes == 0 {
            return Err(CacheError::EmptyChunk);
        }
        if size_bytes > self.capacity_bytes {
            return Err(CacheError::EntryTooLarge {
                size_bytes,
                capacity_bytes: self.capacity_bytes,
            });
        }

        let available_bytes = self.capacity_bytes - self.resident_bytes;
        let bytes_to_free = size_bytes.saturating_sub(available_bytes);
        if bytes_to_free > 0 {
            self.evict_for(bytes_to_free, size_bytes)?;
        }

        self.resident_bytes += size_bytes;
        self.entries.insert(key.clone(), bytes);
        self.lru.push_back(key);
        Ok(())
    }

    /// Return current cache occupancy.
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            resident_chunks: self.entries.len(),
            resident_bytes: self.resident_bytes,
            capacity_bytes: self.capacity_bytes,
        }
    }

    /// Evict enough unpinned entries to satisfy a request, or leave the cache unchanged.
    ///
    /// Candidate selection is completed before any entry is removed. A failed
    /// insertion therefore cannot flush useful cold entries when the remaining
    /// resident buffers are pinned by active readers.
    fn evict_for(
        &mut self,
        required_bytes: u64,
        requested_bytes: u64,
    ) -> Result<(), CacheError> {
        let mut candidates = Vec::new();
        let mut bytes_selected = 0u64;

        for key in &self.lru {
            let Some(value) = self.entries.get(key) else {
                continue;
            };
            if Arc::strong_count(value) != 1 {
                continue;
            }

            candidates.push(key.clone());
            bytes_selected = bytes_selected
                .saturating_add(u64::try_from(value.len()).unwrap_or(u64::MAX));
            if bytes_selected >= required_bytes {
                break;
            }
        }

        if bytes_selected < required_bytes {
            return Err(CacheError::NoEvictableSpace {
                requested_bytes,
                resident_bytes: self.resident_bytes,
                capacity_bytes: self.capacity_bytes,
            });
        }

        for key in candidates {
            if let Some(value) = self.entries.remove(&key) {
                if let Some(position) = self.lru.iter().position(|candidate| candidate == &key) {
                    self.lru.remove(position);
                }
                self.resident_bytes -=
                    u64::try_from(value.len()).unwrap_or(u64::MAX);
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{CacheError, ChunkCache};
    use std::sync::Arc;

    #[test]
    fn evicts_least_recently_used_unpinned_chunk() {
        let mut cache = ChunkCache::new(8);
        cache.insert("a", Arc::from(&b"aaaa"[..])).unwrap();
        cache.insert("b", Arc::from(&b"bbbb"[..])).unwrap();

        let a = cache.get(&"a").unwrap();
        drop(a);
        cache.insert("c", Arc::from(&b"cccc"[..])).unwrap();

        assert!(cache.get(&"a").is_some());
        assert!(cache.get(&"b").is_none());
        assert!(cache.get(&"c").is_some());
        assert_eq!(cache.stats().resident_bytes, 8);
    }

    #[test]
    fn pinned_chunks_are_never_evicted() {
        let mut cache = ChunkCache::new(8);
        cache.insert("a", Arc::from(&b"aaaa"[..])).unwrap();
        cache.insert("b", Arc::from(&b"bbbb"[..])).unwrap();

        let a = cache.get(&"a").unwrap();
        let b = cache.get(&"b").unwrap();
        let error = cache.insert("c", Arc::from(&b"cccc"[..])).unwrap_err();

        assert!(matches!(error, CacheError::NoEvictableSpace { .. }));
        assert_eq!(cache.stats().resident_chunks, 2);
        drop((a, b));
    }

    #[test]
    fn rejects_a_chunk_larger_than_capacity() {
        let mut cache = ChunkCache::new(3);
        let error = cache.insert("large", Arc::from(&b"four"[..])).unwrap_err();
        assert!(matches!(error, CacheError::EntryTooLarge { .. }));
        assert_eq!(cache.stats().resident_bytes, 0);
    }

    #[test]
    fn rejects_empty_chunks_without_growing_metadata() {
        let mut cache = ChunkCache::new(8);
        let error = cache.insert("empty", Arc::from(&b""[..])).unwrap_err();

        assert_eq!(error, CacheError::EmptyChunk);
        assert_eq!(cache.stats().resident_chunks, 0);
        assert_eq!(cache.stats().resident_bytes, 0);
    }

    #[test]
    fn failed_insert_does_not_evict_unpinned_entries() {
        let mut cache = ChunkCache::new(8);
        cache.insert("cold", Arc::from(&b"cc"[..])).unwrap();
        cache.insert("pinned", Arc::from(&b"pppppp"[..])).unwrap();
        let pin = cache.get(&"pinned").unwrap();

        assert!(matches!(
            cache.insert("incoming", Arc::from(&b"1234567"[..])),
            Err(CacheError::NoEvictableSpace { .. })
        ));
        assert!(cache.get(&"cold").is_some());
        assert_eq!(cache.stats().resident_bytes, 8);
        drop(pin);
    }

    #[test]
    fn duplicate_insert_does_not_replace_existing_value() {
        let mut cache = ChunkCache::new(8);
        cache.insert("same", Arc::from(&b"first"[..])).unwrap();

        assert_eq!(
            cache.insert("same", Arc::from(&b"other"[..])).unwrap_err(),
            CacheError::KeyAlreadyPresent
        );
        assert_eq!(&*cache.get(&"same").unwrap(), b"first");
    }
}
