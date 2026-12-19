//! TTY-aware, agent-friendly error diagnostic formatting.

use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};

use node_semver::Version;

use crate::resolve::{FallbackPolicy, OfflineMode, ResolveError, VersionRequest};
use crate::store::{ShimTool, format_version};

/// Process exit code for missing Node.js versions or binaries.
pub const EXIT_NOT_FOUND: u8 = 127;

/// Process exit code for general CLI and configuration errors.
pub const EXIT_GENERAL_ERROR: u8 = 1;

/// Output mode chosen from whether `stderr` is attached to an interactive terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    /// Interactive terminal output (clean, concise human-readable text).
    Tty,
    /// Non-interactive output for coding agents, CI, and subshells (zero ANSI escapes).
    Plain,
}

impl OutputMode {
    /// Detects the output mode from `std::io::stderr().is_terminal()`.
    #[must_use]
    pub fn from_stderr() -> Self {
        if io::stderr().is_terminal() {
            Self::Tty
        } else {
            Self::Plain
        }
    }
}

/// Formats a [`ResolveError`] according to `mode`.
#[must_use]
pub fn format_resolve_error(err: &ResolveError, mode: OutputMode) -> String {
    match err {
        ResolveError::VersionNotInstalled {
            request,
            installed,
            offline,
            fallback,
        } => format_version_not_installed(request, installed, *offline, *fallback, mode),
        ResolveError::NoVersionConfigured {
            installed,
            offline,
            fallback,
        } => format_no_version_configured(installed, *offline, *fallback, mode),
        other => format_general_error(&other.to_string(), mode),
    }
}

/// Formats a missing tool binary inside an otherwise installed Node.js version directory.
#[must_use]
pub fn format_missing_tool_binary(
    tool: ShimTool,
    version: &Version,
    expected_path: &std::path::Path,
    mode: OutputMode,
) -> String {
    let ver_str = format_version(version);
    match mode {
        OutputMode::Tty => format!(
            "nbox: error: `{tool}` binary missing for node {ver_str} (expected {})",
            expected_path.display()
        ),
        OutputMode::Plain => format!(
            "nbox: error: tool binary not found\n\
             tool: {tool}\n\
             version: {ver_str}\n\
             expected: {}\n\
             hint: reinstall with `nbox rm {ver_str} && nbox install {ver_str}`",
            expected_path.display()
        ),
    }
}

/// Formats a general error message with zero ANSI escape codes.
#[must_use]
pub fn format_general_error(message: &str, mode: OutputMode) -> String {
    match mode {
        OutputMode::Tty | OutputMode::Plain => format!("nbox: error: {message}"),
    }
}

/// Writes a preformatted diagnostic line/block to `stderr`, ignoring write errors.
pub fn emit_stderr(message: &str) {
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "{message}");
}

fn format_version_not_installed(
    request: &VersionRequest,
    installed: &[Version],
    offline: OfflineMode,
    fallback: FallbackPolicy,
    mode: OutputMode,
) -> String {
    let installed_list = format_installed_list(installed);
    let hint = format!(
        "run `nbox install {}` on host or set NBOX_FALLBACK=minor",
        request.raw
    );
    match mode {
        OutputMode::Tty => format!(
            "nbox: node {} (from {}) is not installed (installed: {installed_list}). {hint}",
            request.raw, request.source
        ),
        OutputMode::Plain => {
            let mut out = String::new();
            let _ = writeln!(out, "nbox: error: node version not installed");
            let _ = writeln!(out, "requested: {} (from {})", request.raw, request.source);
            let _ = writeln!(out, "installed: {installed_list}");
            let _ = writeln!(out, "policy: offline={offline} fallback={fallback}");
            let _ = write!(out, "hint: {hint}");
            out
        }
    }
}

fn format_no_version_configured(
    installed: &[Version],
    offline: OfflineMode,
    fallback: FallbackPolicy,
    mode: OutputMode,
) -> String {
    let installed_list = format_installed_list(installed);
    let hint = if installed.is_empty() {
        "run `nbox install lts/*` on host to install a Node.js version".to_owned()
    } else {
        format!(
            "run `nbox default {}` or set NBOX_VERSION",
            format_version(&installed[0])
        )
    };
    match mode {
        OutputMode::Tty => {
            format!("nbox: no node version configured (installed: {installed_list}). {hint}")
        }
        OutputMode::Plain => {
            let mut out = String::new();
            let _ = writeln!(out, "nbox: error: no node version configured");
            let _ = writeln!(out, "installed: {installed_list}");
            let _ = writeln!(out, "policy: offline={offline} fallback={fallback}");
            let _ = write!(out, "hint: {hint}");
            out
        }
    }
}

fn format_installed_list(installed: &[Version]) -> String {
    if installed.is_empty() {
        return "none".to_owned();
    }
    installed
        .iter()
        .map(format_version)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Returns the appropriate exit code for a [`ResolveError`].
#[must_use]
pub const fn exit_code_for_resolve_error(err: &ResolveError) -> u8 {
    match err {
        ResolveError::VersionNotInstalled { .. } | ResolveError::NoVersionConfigured { .. } => {
            EXIT_NOT_FOUND
        }
        ResolveError::Store(_)
        | ResolveError::InvalidFallbackPolicy { .. }
        | ResolveError::InvalidSpec { .. }
        | ResolveError::InvalidSourceSpec { .. }
        | ResolveError::ReadFile { .. }
        | ResolveError::InvalidPackageJson { .. } => EXIT_GENERAL_ERROR,
    }
}
