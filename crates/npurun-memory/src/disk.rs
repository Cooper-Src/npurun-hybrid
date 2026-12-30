//! Positional disk reads and bounded chunked access to large model files.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;

use thiserror::Error;

use crate::cache::{CacheError, CacheStats, ChunkCache};

/// Errors returned by disk-backed model readers.
#[derive(Debug, Error)]
pub enum DiskError {
    /// Opening a model file or reading its metadata failed.
    #[error("model file I/O failed: {0}")]
    Io(#[from] io::Error),
    /// The requested range is outside the opened file.
    #[error("file range [{offset}, {end}) is outside a {file_size}-byte file")]
    RangeOutOfBounds {
        /// Starting byte offset.
        offset: u64,
        /// Exclusive end offset.
        end: u64,
        /// Size of the file.
        file_size: u64,
    },
    /// An offset or length could not be represented safely.
    #[error("file offset arithmetic overflowed")]
    OffsetOverflow,
    /// A chunk size of zero is invalid.
    #[error("chunk size must be greater than zero")]
    InvalidChunkSize,
    /// The configured cache cannot hold at least one full chunk.
    #[error("cache capacity ({capacity_bytes}) is smaller than chunk size ({chunk_size_bytes})")]
    CacheSmallerThanChunk {
        /// Configured cache capacity.
        capacity_bytes: u64,
        /// Configured chunk size.
        chunk_size_bytes: u64,
    },
    /// The requested chunk index does not refer to file data.
    #[error("chunk index {0} is outside the model file")]
    ChunkOutOfBounds(u64),
    /// The host cannot represent the requested chunk length as usize.
    #[error("chunk length {0} cannot fit in this process address space")]
    ChunkTooLarge(u64),
    /// The cache mutex was poisoned by a panic.
    #[error("disk chunk cache lock was poisoned")]
    CacheLockPoisoned,
    /// An asynchronous blocking read task failed before returning its result.
    #[error("disk read worker failed: {0}")]
    WorkerFailed(String),
    /// The bounded cache could not accept a newly-read chunk.
    #[error(transparent)]
    Cache(#[from] CacheError),
}

/// An opened, read-only model file supporting concurrent positional reads.
///
/// Positional reads do not mutate a shared file cursor, so independent
/// prefetch workers can read different ranges without seeking over one another.
pub struct DiskFile {
    file: File,
    len: u64,
}

impl DiskFile {
    /// Open a model file for read-only positional access.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DiskError> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }

    /// Return the size of the opened file in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Return whether the opened file is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Read exactly buffer.len() bytes beginning at offset.
    ///
    /// The method validates the complete range before touching the file and
    /// handles short OS reads. It never reads beyond the file boundary.
    pub fn read_exact_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), DiskError> {
        let length = u64::try_from(buffer.len()).map_err(|_| DiskError::OffsetOverflow)?;
        let end = offset
            .checked_add(length)
            .ok_or(DiskError::OffsetOverflow)?;
        if end > self.len {
            return Err(DiskError::RangeOutOfBounds {
                offset,
                end,
                file_size: self.len,
            });
        }

        let mut completed = 0usize;
        while completed < buffer.len() {
            let position = offset
                .checked_add(u64::try_from(completed).map_err(|_| DiskError::OffsetOverflow)?)
                .ok_or(DiskError::OffsetOverflow)?;

            #[cfg(windows)]
            let count = self.file.seek_read(&mut buffer[completed..], position)?;
            #[cfg(unix)]
            let count = self.file.read_at(&mut buffer[completed..], position)?;

            if count == 0 {
                return Err(DiskError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "model file ended during positional read",
                )));
            }
            completed += count;
        }

        Ok(())
    }

    /// Read a byte range and return it in an owned buffer.
    pub fn read_range(&self, offset: u64, length: usize) -> Result<Vec<u8>, DiskError> {
        let length_u64 = u64::try_from(length).map_err(|_| DiskError::OffsetOverflow)?;
        let end = offset
            .checked_add(length_u64)
            .ok_or(DiskError::OffsetOverflow)?;
        if end > self.len {
            return Err(DiskError::RangeOutOfBounds {
                offset,
                end,
                file_size: self.len,
            });
        }

        let mut bytes = vec![0; length];
        self.read_exact_at(offset, &mut bytes)?;
        Ok(bytes)
    }
}

/// A read-only model file exposed as fixed-size chunks with a byte-bounded LRU.
///
/// A chunk returned to a caller is pinned by its Arc. The cache may evict
/// other unpinned chunks, but returns CacheError::NoEvictableSpace rather
/// than invalidating a buffer that an inference backend may still be using.
pub struct DiskChunkReader {
    file: DiskFile,
    chunk_size: u64,
    cache: Mutex<ChunkCache<u64>>,
}

impl DiskChunkReader {
    /// Open a model file with the requested chunk and cache sizes.
    ///
    /// cache_bytes must be at least one full chunk_size. The final file
    /// chunk may be smaller.
    pub fn open(
        path: impl AsRef<Path>,
        chunk_size: usize,
        cache_bytes: usize,
    ) -> Result<Self, DiskError> {
        if chunk_size == 0 {
            return Err(DiskError::InvalidChunkSize);
        }

        let chunk_size_bytes = u64::try_from(chunk_size).map_err(|_| DiskError::OffsetOverflow)?;
        let capacity_bytes = u64::try_from(cache_bytes).map_err(|_| DiskError::OffsetOverflow)?;
        if capacity_bytes < chunk_size_bytes {
            return Err(DiskError::CacheSmallerThanChunk {
                capacity_bytes,
                chunk_size_bytes,
            });
        }

        Ok(Self {
            file: DiskFile::open(path)?,
            chunk_size: chunk_size_bytes,
            cache: Mutex::new(ChunkCache::new(capacity_bytes)),
        })
    }

    /// Return the total size of the model file.
    pub fn len(&self) -> u64 {
        self.file.len()
    }

    /// Return whether the model file is empty.
    pub fn is_empty(&self) -> bool {
        self.file.is_empty()
    }

    /// Return a pinned chunk, reading it from disk on a cache miss.
    pub fn read_chunk(&self, index: u64) -> Result<Arc<[u8]>, DiskError> {
        {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| DiskError::CacheLockPoisoned)?;
            if let Some(chunk) = cache.get(&index) {
                return Ok(chunk);
            }
        }

        let offset = index
            .checked_mul(self.chunk_size)
            .ok_or(DiskError::OffsetOverflow)?;
        if offset >= self.file.len() {
            return Err(DiskError::ChunkOutOfBounds(index));
        }

        let chunk_len = (self.file.len() - offset).min(self.chunk_size);
        let chunk_len_usize =
            usize::try_from(chunk_len).map_err(|_| DiskError::ChunkTooLarge(chunk_len))?;
        let bytes: Arc<[u8]> = Arc::from(self.file.read_range(offset, chunk_len_usize)?);

        // Another reader may have populated this chunk while this thread was
        // performing I/O. Prefer that resident copy instead of inserting twice.
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| DiskError::CacheLockPoisoned)?;
        if let Some(existing) = cache.get(&index) {
            return Ok(existing);
        }
        cache.insert(index, Arc::clone(&bytes))?;
        Ok(bytes)
    }

    /// Read a range spanning any number of chunks.
    pub fn read_range(&self, offset: u64, length: usize) -> Result<Vec<u8>, DiskError> {
        let length_u64 = u64::try_from(length).map_err(|_| DiskError::OffsetOverflow)?;
        let end = offset
            .checked_add(length_u64)
            .ok_or(DiskError::OffsetOverflow)?;
        if end > self.file.len() {
            return Err(DiskError::RangeOutOfBounds {
                offset,
                end,
                file_size: self.file.len(),
            });
        }

        let mut output = vec![0; length];
        let mut copied = 0usize;
        while copied < length {
            let position = offset
                .checked_add(u64::try_from(copied).map_err(|_| DiskError::OffsetOverflow)?)
                .ok_or(DiskError::OffsetOverflow)?;
            let chunk_index = position / self.chunk_size;
            let within_chunk = usize::try_from(position % self.chunk_size)
                .map_err(|_| DiskError::OffsetOverflow)?;
            let chunk = self.read_chunk(chunk_index)?;
            let available = chunk.len().saturating_sub(within_chunk);
            if available == 0 {
                return Err(DiskError::ChunkOutOfBounds(chunk_index));
            }
            let count = available.min(length - copied);
            output[copied..copied + count]
                .copy_from_slice(&chunk[within_chunk..within_chunk + count]);
            copied += count;
        }

        Ok(output)
    }

    /// Read a chunk on Tokio's blocking pool so file I/O does not block an async executor.
    pub async fn read_chunk_async(self: &Arc<Self>, index: u64) -> Result<Arc<[u8]>, DiskError> {
        let reader = Arc::clone(self);
        tokio::task::spawn_blocking(move || reader.read_chunk(index))
            .await
            .map_err(|error| DiskError::WorkerFailed(error.to_string()))?
    }

    /// Return current cache occupancy.
    pub fn cache_stats(&self) -> Result<CacheStats, DiskError> {
        let cache = self
            .cache
            .lock()
            .map_err(|_| DiskError::CacheLockPoisoned)?;
        Ok(cache.stats())
    }
}

#[cfg(test)]
mod tests {
    use super::{DiskChunkReader, DiskError, DiskFile};
    use std::fs;
    use std::io;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

    struct TempFile(PathBuf);

    impl TempFile {
        fn new(contents: &[u8]) -> Self {
            let id = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("npurun-memory-{}-{id}.bin", std::process::id()));
            fs::write(&path, contents).unwrap();
            Self(path)
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            match fs::remove_file(&self.0) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => {}
            }
        }
    }

    #[test]
    fn positional_read_returns_requested_bytes() {
        let file = TempFile::new(b"0123456789");
        let reader = DiskFile::open(&file.0).unwrap();
        assert_eq!(reader.read_range(3, 4).unwrap(), b"3456");
    }

    #[test]
    fn positional_read_rejects_out_of_bounds_ranges() {
        let file = TempFile::new(b"short");
        let reader = DiskFile::open(&file.0).unwrap();
        assert!(matches!(
            reader.read_range(4, 2),
            Err(DiskError::RangeOutOfBounds { .. })
        ));
    }

    #[test]
    fn chunk_reader_handles_ranges_crossing_chunk_boundaries() {
        let file = TempFile::new(b"abcdefghijkl");
        let reader = DiskChunkReader::open(&file.0, 4, 8).unwrap();

        assert_eq!(reader.read_range(2, 8).unwrap(), b"cdefghij");
        assert_eq!(reader.read_chunk(2).unwrap().as_ref(), b"ijkl");
        assert_eq!(reader.cache_stats().unwrap().resident_bytes, 8);
    }

    #[test]
    fn pinned_chunks_cannot_be_evicted() {
        let file = TempFile::new(b"abcdefghijkl");
        let reader = DiskChunkReader::open(&file.0, 4, 8).unwrap();
        let first = reader.read_chunk(0).unwrap();
        let second = reader.read_chunk(1).unwrap();

        assert!(matches!(
            reader.read_chunk(2),
            Err(DiskError::Cache(
                crate::cache::CacheError::NoEvictableSpace { .. }
            ))
        ));
        assert_eq!(first.as_ref(), b"abcd");
        assert_eq!(second.as_ref(), b"efgh");
    }

    #[tokio::test]
    async fn async_chunk_read_uses_same_cache() {
        let file = TempFile::new(b"abcdefgh");
        let reader = Arc::new(DiskChunkReader::open(&file.0, 4, 8).unwrap());

        let chunk = reader.read_chunk_async(1).await.unwrap();
        assert_eq!(chunk.as_ref(), b"efgh");
        assert_eq!(reader.cache_stats().unwrap().resident_chunks, 1);
    }
}
