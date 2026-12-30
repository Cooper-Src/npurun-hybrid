//! Process adapter for a separately-built llama.cpp server.
//!
//! The adapter uses llama-server's command-line and OpenAI-compatible HTTP
//! boundary instead of linking C++ GGML internals into the Rust workspace.
//! This keeps the native CMake/Qualcomm SDK build isolated and the existing
//! Genie path independent.

#![warn(missing_docs, clippy::all)]

mod server;

pub use server::{
    list_devices, GgmlError, GgmlServer, GgmlServerConfig, LazyMode, LoadMode, ReasoningMode,
};
