//! Memory and disk-residency primitives for hybrid inference.
//!
//! This crate deliberately does not allocate GPU or NPU buffers. It provides
//! the host-side, bounded chunk cache and positional file reader that backend
//! adapters can build on. Accelerator allocation/import/export remains the
//! responsibility of the corresponding backend.

#![warn(missing_docs, clippy::all)]

pub mod cache;
pub mod disk;

pub use cache::{CacheError, CacheStats, ChunkCache};
pub use disk::{DiskChunkReader, DiskError, DiskFile};
