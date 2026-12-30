//! Memory and disk-residency primitives for hybrid inference.
//!
//! This crate provides a shared-memory accounting ledger and a bounded,
//! disk-backed chunk cache for backend adapters. It deliberately does not
//! allocate GPU or NPU buffers; accelerator allocation/import/export remains
//! the responsibility of the corresponding backend.

#![warn(missing_docs, clippy::all)]

pub mod budget;
pub mod cache;
pub mod disk;

pub use budget::{
    BudgetError, MemoryAllocation, MemoryBudget, MemoryKind, MemoryLimits, MemoryStats,
    MemoryTarget,
};
pub use cache::{CacheError, CacheStats, ChunkCache};
pub use disk::{DiskChunkReader, DiskError, DiskFile};
