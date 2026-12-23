//! Opt-in, fail-open JSONL logging for shim and CLI diagnostics.
//!
//! Disabled by default. Activated only when `NBOX_LOG_FILE` is set to a non-empty path.
//! Logging errors are silently ignored so read-only sandboxes never fail.

use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::diag::OutputMode;

/// Environment variable enabling opt-in JSONL logging to a file path.
pub const NBOX_LOG_FILE_ENV: &str = "NBOX_LOG_FILE";

/// Schema version embedded in each JSONL log entry.
pub const LOG_SCHEMA_VERSION: u8 = 1;

/// Default maximum log file size in bytes before rotating to `<path>.1` (10 MiB).
pub const DEFAULT_MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

/// Invocation mode recorded in a [`LogEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogMode {
    /// Invoked via a `node`, `npm`, or `npx` multicall shim.
    Shim,
    /// Invoked via the `nbox` CLI.
    Cli,
}

/// Outcome recorded in a [`LogEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogOutcome {
    /// Operation succeeded (or handed off via `execve`).
    Ok,
    /// Operation failed with a non-zero exit code.
    Error,
}

/// Structured JSONL event written when `NBOX_LOG_FILE` is enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEvent {
    /// Schema version ([`LOG_SCHEMA_VERSION`]).
    pub v: u8,
    /// Unix epoch timestamp in milliseconds.
    pub ts_ms: u64,
    /// Process ID of the `nbox` invocation.
    pub pid: u32,
    /// Version of `nbox` that emitted this event.
    pub nbox_version: String,
    /// Whether this invocation ran in shim or CLI mode.
    pub mode: LogMode,
    /// Tool name (`node`, `npm`, `npx`) or CLI subcommand (`install`, `which`, etc.).
    pub command: String,
    /// Whether the invocation succeeded or failed.
    pub outcome: LogOutcome,
    /// Exit code (`0` for success/pre-`execve`, non-zero on failure).
    pub exit_code: u8,
    /// Elapsed time in microseconds spent inside `nbox`.
    pub duration_us: u64,
    /// Whether `stderr` was attached to an interactive terminal.
    pub tty: bool,
    /// Working directory of the invocation, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Raw requested Node.js version spec, if resolved or attempted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested: Option<String>,
    /// Origin of the version request (env var, `.node-version`, `.nvmrc`, `package.json`, `default`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Canonical resolved Node.js version (`X.Y.Z`), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved: Option<String>,
    /// Whether the O(1) exact-pin fast path was used during local resolution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast_path: Option<bool>,
    /// Fallback policy that satisfied the request, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_used: Option<String>,
    /// Whether `NBOX_AUTO_INSTALL=1` installed a missing version during a shim run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_installed: Option<bool>,
    /// Active offline mode flag (`NBOX_OFFLINE`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline: Option<bool>,
    /// Configured fallback policy (`NBOX_FALLBACK`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_policy: Option<String>,
    /// Error summary when `outcome` is [`LogOutcome::Error`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl LogEvent {
    /// Creates a baseline [`LogEvent`] populated with timing, version, and process metadata.
    #[must_use]
    pub fn base(mode: LogMode, command: &str, output_mode: OutputMode, started: Instant) -> Self {
        Self {
            v: LOG_SCHEMA_VERSION,
            ts_ms: unix_timestamp_ms(),
            pid: std::process::id(),
            nbox_version: env!("CARGO_PKG_VERSION").to_owned(),
            mode,
            command: command.to_owned(),
            outcome: LogOutcome::Ok,
            exit_code: 0,
            duration_us: elapsed_us(started),
            tty: output_mode == OutputMode::Tty,
            cwd: None,
            requested: None,
            source: None,
            resolved: None,
            fast_path: None,
            fallback_used: None,
            auto_installed: None,
            offline: None,
            fallback_policy: None,
            error: None,
        }
    }
}

/// Optional append-only JSONL logger.
///
/// When disabled, performs zero filesystem operations and zero allocations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Logger {
    path: Option<PathBuf>,
    max_bytes: u64,
}

impl Logger {
    /// Creates a logger from the `NBOX_LOG_FILE` environment variable.
    ///
    /// Returns a disabled logger if `NBOX_LOG_FILE` is unset or empty.
    #[must_use]
    pub fn from_env() -> Self {
        let path = env::var_os(NBOX_LOG_FILE_ENV)
            .filter(|val| !val.is_empty())
            .map(PathBuf::from);
        Self {
            path,
            max_bytes: DEFAULT_MAX_LOG_BYTES,
        }
    }

    /// Creates an enabled logger targeting `path` with [`DEFAULT_MAX_LOG_BYTES`] rotation.
    #[must_use]
    pub const fn new(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            max_bytes: DEFAULT_MAX_LOG_BYTES,
        }
    }

    /// Creates a disabled logger that never touches the filesystem.
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            path: None,
            max_bytes: DEFAULT_MAX_LOG_BYTES,
        }
    }

    /// Overrides the maximum file size in bytes before single-generation rotation.
    #[must_use]
    pub const fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Returns `true` if logging is enabled.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.path.is_some()
    }

    /// Returns the configured log file path, if enabled.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Lazily constructs and appends a [`LogEvent`] if logging is enabled.
    ///
    /// All I/O and serialization errors are silently ignored so logging never breaks execution.
    pub fn emit(&self, build: impl FnOnce() -> LogEvent) {
        let Some(path) = &self.path else {
            return;
        };
        let event = build();
        write_event_best_effort(path, self.max_bytes, &event);
    }
}

/// Computes elapsed microseconds since `started`, saturating at `u64::MAX`.
#[must_use]
pub fn elapsed_us(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn unix_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(".1");
    PathBuf::from(os)
}

fn write_event_best_effort(path: &Path, max_bytes: u64, event: &LogEvent) {
    let Ok(mut payload) = serde_json::to_vec(event) else {
        return;
    };
    payload.push(b'\n');

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }

    if max_bytes > 0
        && let Ok(meta) = fs::metadata(path)
        && meta.len() >= max_bytes
    {
        let _ = fs::rename(path, rotated_path(path));
    }

    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(&payload);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_logger_does_not_invoke_builder() {
        let logger = Logger::disabled();
        assert!(!logger.is_enabled());
        let mut called = false;
        logger.emit(|| {
            called = true;
            LogEvent::base(LogMode::Shim, "node", OutputMode::Plain, Instant::now())
        });
        assert!(!called);
    }

    #[test]
    fn rotated_path_appends_suffix_without_replacing_extension() {
        assert_eq!(
            rotated_path(Path::new("/tmp/nbox.jsonl")),
            PathBuf::from("/tmp/nbox.jsonl.1")
        );
    }
}
