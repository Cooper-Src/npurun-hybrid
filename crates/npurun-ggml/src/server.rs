//! Configuration and lifecycle management for llama-server.

use std::ffi::OsString;
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::str::FromStr;

use thiserror::Error;
use tokio::process::{Child, Command};

/// llama.cpp model file loading strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadMode {
    /// Let llama.cpp choose the load path for the active devices.
    Auto,
    /// Use its standard non-mmap tensor loading path.
    None,
    /// Memory-map model files.
    Mmap,
    /// Lock mapped model pages in RAM where supported.
    Mlock,
    /// Memory-map and lock model pages in RAM where supported.
    MmapMlock,
    /// Request direct I/O where supported.
    DirectIo,
}

impl LoadMode {
    fn as_arg(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
            Self::Mmap => "mmap",
            Self::Mlock => "mlock",
            Self::MmapMlock => "mmap+mlock",
            Self::DirectIo => "dio",
        }
    }
}

/// On-demand tensor row loading strategy.
///
/// This is llama.cpp's architecture-marked lazy tensor path, not a promise
/// that every dense model weight will be streamed. It currently requires mmap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LazyMode {
    /// Always load tensors eagerly.
    Off,
    /// Enable lazy reads only for tensors selected by llama.cpp's architecture
    /// rules and larger than its automatic threshold.
    Auto,
    /// Enable lazy reads for all tensors marked by the model architecture.
    On,
}

impl LazyMode {
    fn as_arg(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::On => "on",
        }
    }
}

/// Controls whether the chat template should enable model reasoning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningMode {
    /// Let llama.cpp infer the setting from the chat template.
    Auto,
    /// Explicitly enable reasoning where the template supports it.
    On,
    /// Explicitly disable reasoning where the template supports it.
    Off,
}

impl ReasoningMode {
    fn as_arg(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

/// Configuration for launching a llama-server process.
#[derive(Debug, Clone)]
pub struct GgmlServerConfig {
    /// Path or PATH-resolved executable name for llama-server.
    pub executable: PathBuf,
    /// Path to a GGUF model file.
    pub model: PathBuf,
    /// Bind host for llama-server.
    pub host: String,
    /// TCP port for llama-server.
    pub port: u16,
    /// Requested number of layers to offload. -1 asks llama.cpp to auto-fit;
    /// -2 requests all layers; non-negative values request an exact count.
    pub gpu_layers: i32,
    /// Optional comma-separated llama.cpp backend device names from the
    /// device-list command. Omit to let llama.cpp choose its defaults.
    pub device: Option<String>,
    /// Optional CPU thread count.
    pub threads: Option<usize>,
    /// Optional prompt context size.
    pub context_size: Option<u32>,
    /// Optional logical batch size.
    pub batch_size: Option<u32>,
    /// Optional physical micro-batch size.
    pub micro_batch_size: Option<u32>,
    /// Model file loading mode.
    pub load_mode: LoadMode,
    /// Architecture-marked lazy tensor loading mode.
    pub lazy_mode: LazyMode,
    /// Chat-template reasoning mode.
    pub reasoning: ReasoningMode,
    /// llama.cpp log verbosity (0 through 5; 3 is info, 5 is debug).
    pub log_verbosity: u8,
    /// Optional K-cache format, for example q8_0 or q4_0.
    pub cache_type_k: Option<String>,
    /// Optional V-cache format, for example q8_0 or q4_0.
    pub cache_type_v: Option<String>,
}

impl GgmlServerConfig {
    /// Create a server configuration with conservative local defaults.
    pub fn new(executable: impl Into<PathBuf>, model: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            model: model.into(),
            host: "127.0.0.1".to_string(),
            port: 11436,
            gpu_layers: -1,
            device: None,
            threads: None,
            context_size: None,
            batch_size: None,
            micro_batch_size: None,
            load_mode: LoadMode::Mmap,
            lazy_mode: LazyMode::Auto,
            reasoning: ReasoningMode::Auto,
            log_verbosity: 3,
            cache_type_k: None,
            cache_type_v: None,
        }
    }

    /// Return the HTTP base URL that llama-server will listen on.
    pub fn base_url(&self) -> String {
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("http://{host}:{}", self.port)
    }

    /// Build the exact process arguments without invoking a shell.
    ///
    /// Passing arguments as separate OS strings keeps paths with spaces safe
    /// and avoids shell interpretation on Windows and Unix.
    pub fn build_args(&self) -> Result<Vec<OsString>, GgmlError> {
        self.validate()?;

        let mut args = vec![
            OsString::from("--model"),
            self.model.as_os_str().to_os_string(),
            OsString::from("--host"),
            OsString::from(&self.host),
            OsString::from("--port"),
            OsString::from(self.port.to_string()),
            OsString::from("--gpu-layers"),
            OsString::from(self.gpu_layers.to_string()),
            OsString::from("--load-mode"),
            OsString::from(self.load_mode.as_arg()),
            OsString::from("--lazy-mode"),
            OsString::from(self.lazy_mode.as_arg()),
            OsString::from("--reasoning"),
            OsString::from(self.reasoning.as_arg()),
            OsString::from("--log-verbosity"),
            OsString::from(self.log_verbosity.to_string()),
        ];

        if let Some(device) = self.device.as_deref() {
            args.push("--device".into());
            args.push(device.into());
        }
        if let Some(threads) = self.threads {
            args.push("--threads".into());
            args.push(threads.to_string().into());
        }
        if let Some(context_size) = self.context_size {
            args.push("--ctx-size".into());
            args.push(context_size.to_string().into());
        }
        if let Some(batch_size) = self.batch_size {
            args.push("--batch-size".into());
            args.push(batch_size.to_string().into());
        }
        if let Some(micro_batch_size) = self.micro_batch_size {
            args.push("--ubatch-size".into());
            args.push(micro_batch_size.to_string().into());
        }
        if let Some(cache_type_k) = self.cache_type_k.as_deref() {
            args.push("--cache-type-k".into());
            args.push(cache_type_k.into());
        }
        if let Some(cache_type_v) = self.cache_type_v.as_deref() {
            args.push("--cache-type-v".into());
            args.push(cache_type_v.into());
        }

        Ok(args)
    }

    fn validate(&self) -> Result<(), GgmlError> {
        if !self.model.is_file() {
            return Err(GgmlError::ModelNotFound(self.model.clone()));
        }
        if self.host.trim().is_empty() {
            return Err(GgmlError::InvalidConfiguration(
                "host must not be empty".to_string(),
            ));
        }
        if !is_loopback_host(&self.host) {
            let has_api_key = std::env::var("LLAMA_API_KEY")
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false);
            if !has_api_key {
                return Err(GgmlError::InvalidConfiguration(
                    "non-loopback binds require LLAMA_API_KEY to be set".to_string(),
                ));
            }
        }
        if self.port == 0 {
            return Err(GgmlError::InvalidConfiguration(
                "port must be between 1 and 65535".to_string(),
            ));
        }
        if self.gpu_layers < -2 {
            return Err(GgmlError::InvalidConfiguration(
                "gpu_layers must be -2, -1, or a non-negative layer count".to_string(),
            ));
        }
        if self.log_verbosity > 5 {
            return Err(GgmlError::InvalidConfiguration(
                "log_verbosity must be between 0 and 5".to_string(),
            ));
        }
        if self.context_size == Some(0) {
            return Err(GgmlError::InvalidConfiguration(
                "context_size must be greater than zero".to_string(),
            ));
        }
        if self.threads == Some(0) {
            return Err(GgmlError::InvalidConfiguration(
                "threads must be greater than zero".to_string(),
            ));
        }
        if self.batch_size == Some(0) || self.micro_batch_size == Some(0) {
            return Err(GgmlError::InvalidConfiguration(
                "batch sizes must be greater than zero".to_string(),
            ));
        }
        if self
            .device
            .as_deref()
            .is_some_and(|value| value.trim().is_empty())
        {
            return Err(GgmlError::InvalidConfiguration(
                "device must not be empty when specified".to_string(),
            ));
        }

        Ok(())
    }
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let normalized = host.trim_start_matches('[').trim_end_matches(']');
    IpAddr::from_str(normalized)
        .map(|address| address.is_loopback())
        .unwrap_or(false)
}

/// Errors returned by the GGML process adapter.
#[derive(Debug, Error)]
pub enum GgmlError {
    /// The GGUF model file does not exist.
    #[error("GGUF model file not found: {0}")]
    ModelNotFound(PathBuf),
    /// A configuration value is invalid.
    #[error("invalid llama-server configuration: {0}")]
    InvalidConfiguration(String),
    /// Spawning llama-server failed.
    #[error("could not start llama-server at {executable}: {source}")]
    Spawn {
        /// Configured executable path.
        executable: PathBuf,
        /// Operating-system process error.
        #[source]
        source: io::Error,
    },
    /// Waiting for llama-server failed.
    #[error("failed while waiting for llama-server: {0}")]
    Wait(#[from] io::Error),
    /// llama-server's device listing command failed.
    #[error("llama-server --list-devices failed ({status}): {output}")]
    DeviceProbeFailed {
        /// Process exit status.
        status: String,
        /// Captured stdout and stderr.
        output: String,
    },
}

/// A running llama-server child process.
///
/// The child is configured to be killed if this handle is dropped. Call
/// shutdown for an explicit wait/reap path when stopping it normally.
pub struct GgmlServer {
    child: Child,
    base_url: String,
}

impl GgmlServer {
    /// Start llama-server using the provided configuration.
    pub async fn start(config: GgmlServerConfig) -> Result<Self, GgmlError> {
        let args = config.build_args()?;
        let mut command = Command::new(&config.executable);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);

        let child = command.spawn().map_err(|source| GgmlError::Spawn {
            executable: config.executable.clone(),
            source,
        })?;

        Ok(Self {
            child,
            base_url: config.base_url(),
        })
    }

    /// Return the server's HTTP base URL.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Return the operating-system process identifier, when available.
    pub fn process_id(&self) -> Option<u32> {
        self.child.id()
    }

    /// Wait until llama-server exits.
    pub async fn wait(&mut self) -> Result<ExitStatus, GgmlError> {
        Ok(self.child.wait().await?)
    }

    /// Stop llama-server and wait for the child process to be reaped.
    pub async fn shutdown(&mut self) -> Result<ExitStatus, GgmlError> {
        if self.child.try_wait()?.is_none() {
            self.child.start_kill()?;
        }
        Ok(self.child.wait().await?)
    }
}

/// Run llama-server's device enumeration command and return its output.
///
/// Both stdout and stderr are included because backend discovery messages may
/// be emitted on either stream by different llama.cpp builds.
pub async fn list_devices(executable: impl Into<PathBuf>) -> Result<String, GgmlError> {
    let executable = executable.into();
    let output = Command::new(&executable)
        .arg("--list-devices")
        .output()
        .await
        .map_err(|source| GgmlError::Spawn {
            executable: executable.clone(),
            source,
        })?;

    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&stderr);
    }

    if !output.status.success() {
        return Err(GgmlError::DeviceProbeFailed {
            status: output.status.to_string(),
            output: text.trim().to_string(),
        });
    }

    if text.trim().is_empty() {
        text = "(llama-server reported no device information)".to_string();
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::{GgmlServerConfig, LazyMode, LoadMode, ReasoningMode};

    #[test]
    fn builds_args_without_splitting_model_paths() {
        let path = std::env::temp_dir().join(format!(
            "npurun-ggml-Local Model-{}.gguf",
            std::process::id()
        ));
        std::fs::write(&path, b"test").unwrap();

        let mut config = GgmlServerConfig::new("llama-server", path.clone());
        config.device = Some("GPUOpenCL".to_string());
        config.context_size = Some(4096);
        config.threads = Some(8);
        config.cache_type_k = Some("q8_0".to_string());
        config.load_mode = LoadMode::Mmap;
        config.lazy_mode = LazyMode::On;
        config.reasoning = ReasoningMode::Off;
        config.log_verbosity = 5;

        let args = config
            .build_args()
            .unwrap()
            .into_iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        let expected_model_path = path.to_string_lossy().into_owned();
        assert!(args
            .windows(2)
            .any(|pair| { pair[0] == "--model" && pair[1] == expected_model_path }));
        assert!(args
            .windows(2)
            .any(|pair| { pair[0] == "--device" && pair[1] == "GPUOpenCL" }));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--ctx-size" && pair[1] == "4096"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--load-mode" && pair[1] == "mmap"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--lazy-mode" && pair[1] == "on"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--reasoning" && pair[1] == "off"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--log-verbosity" && pair[1] == "5"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_invalid_gpu_layer_count() {
        let path = std::env::temp_dir().join(format!("npurun-ggml-{}.gguf", std::process::id()));
        std::fs::write(&path, b"test").unwrap();

        let mut config = GgmlServerConfig::new("llama-server", path.clone());
        config.gpu_layers = -3;
        assert!(config.build_args().is_err());

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_invalid_log_verbosity() {
        let path = std::env::temp_dir().join(format!(
            "npurun-ggml-verbosity-{}.gguf",
            std::process::id()
        ));
        std::fs::write(&path, b"test").unwrap();

        let mut config = GgmlServerConfig::new("llama-server", path.clone());
        config.log_verbosity = 6;
        assert!(config.build_args().is_err());

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn builds_ipv6_base_url_with_brackets() {
        let mut config = GgmlServerConfig::new("llama-server", "model.gguf");
        config.host = "::1".to_string();

        assert_eq!(config.base_url(), "http://[::1]:11436");
    }
}
