//! Read-only multicall shim hot path (`node`, `npm`, `npx`).
//!
//! Never creates directories, writes files, acquires locks, modifies symlinks, or makes network
//! requests unless `NBOX_AUTO_INSTALL=1` is set and `NBOX_OFFLINE` is not `1`.

use std::env;
use std::ffi::OsString;
use std::iter;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::Instant;

use crate::diag::{
    EXIT_GENERAL_ERROR, EXIT_NOT_FOUND, OutputMode, emit_stderr, exit_code_for_resolve_error,
    format_general_error, format_missing_tool_binary, format_resolve_error,
};
use crate::install::{InstallConfig, install_spec};
use crate::log::{LogEvent, LogMode, LogOutcome, Logger};
use crate::resolve::{AutoInstall, ResolveEnv, ResolveError, resolve_local};
use crate::store::{ShimTool, Store, format_version};

/// Prepends `bin_dir` to an existing `PATH` value.
///
/// # Errors
///
/// Returns an error if `std::env::join_paths` rejects a path entry.
pub fn prepend_path(
    bin_dir: &Path,
    existing_path: Option<&OsString>,
) -> Result<OsString, env::JoinPathsError> {
    if let Some(existing) = existing_path
        && !existing.is_empty()
    {
        let mut entries = env::split_paths(existing);
        if entries.next().as_deref() == Some(bin_dir) {
            return Ok(existing.clone());
        }
        let all = iter::once(bin_dir.to_path_buf()).chain(env::split_paths(existing));
        return env::join_paths(all);
    }
    env::join_paths(iter::once(bin_dir.to_path_buf()))
}

struct ShimLog {
    logger: Logger,
    tool: ShimTool,
    mode: OutputMode,
    started: Instant,
    cwd: Option<String>,
    requested: Option<String>,
    source: Option<String>,
    resolved: Option<String>,
    fast_path: Option<bool>,
    fallback_used: Option<String>,
    auto_installed: Option<bool>,
    offline: Option<bool>,
    fallback_policy: Option<String>,
}

impl ShimLog {
    fn new(tool: ShimTool, mode: OutputMode) -> Self {
        Self {
            logger: Logger::from_env(),
            tool,
            mode,
            started: Instant::now(),
            cwd: None,
            requested: None,
            source: None,
            resolved: None,
            fast_path: None,
            fallback_used: None,
            auto_installed: None,
            offline: None,
            fallback_policy: None,
        }
    }

    const fn is_enabled(&self) -> bool {
        self.logger.is_enabled()
    }

    fn set_env(&mut self, resolve_env: &ResolveEnv) {
        if self.is_enabled() {
            self.offline = Some(resolve_env.offline.is_offline());
            self.fallback_policy = Some(resolve_env.fallback.as_str().to_owned());
        }
    }

    fn emit_ok(&self) {
        self.emit(LogOutcome::Ok, 0, None);
    }

    fn emit_error(&self, exit_code: u8, error: String) {
        self.emit(LogOutcome::Error, exit_code, Some(error));
    }

    fn emit(&self, outcome: LogOutcome, exit_code: u8, error: Option<String>) {
        self.logger.emit(|| {
            let mut ev = LogEvent::base(LogMode::Shim, self.tool.as_str(), self.mode, self.started);
            ev.outcome = outcome;
            ev.exit_code = exit_code;
            ev.cwd.clone_from(&self.cwd);
            ev.requested.clone_from(&self.requested);
            ev.source.clone_from(&self.source);
            ev.resolved.clone_from(&self.resolved);
            ev.fast_path = self.fast_path;
            ev.fallback_used.clone_from(&self.fallback_used);
            ev.auto_installed = self.auto_installed;
            ev.offline = self.offline;
            ev.fallback_policy.clone_from(&self.fallback_policy);
            ev.error = error;
            ev
        });
    }
}

/// Executes the shim hot path for `tool` with original `args`.
///
/// On success, replaces the current process via `execve` and does not return.
pub fn run(tool: ShimTool, args: &[OsString]) -> ExitCode {
    let mode = OutputMode::from_stderr();
    let mut log = ShimLog::new(tool, mode);

    let store = match Store::from_env() {
        Ok(store) => store,
        Err(err) => {
            let msg = err.to_string();
            emit_stderr(&format_general_error(&msg, mode));
            log.emit_error(EXIT_GENERAL_ERROR, msg);
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };

    let resolve_env = match ResolveEnv::from_process_env() {
        Ok(env) => env,
        Err(err) => {
            let msg = err.to_string();
            emit_stderr(&format_resolve_error(&err, mode));
            log.emit_error(EXIT_GENERAL_ERROR, msg);
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };
    log.set_env(&resolve_env);

    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => {
            let msg = format!("failed to determine current directory: {err}");
            emit_stderr(&format_general_error(&msg, mode));
            log.emit_error(EXIT_GENERAL_ERROR, msg);
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };
    if log.is_enabled() {
        log.cwd = Some(cwd.display().to_string());
    }

    let resolved_version = match resolve_or_auto_install(&store, &cwd, &resolve_env, mode, &mut log)
    {
        Ok(version) => version,
        Err((code, msg)) => {
            log.emit_error(code, msg);
            return ExitCode::from(code);
        }
    };

    if log.is_enabled() {
        log.resolved = Some(format_version(&resolved_version));
    }

    let version_bin_dir = store.version_bin_dir(&resolved_version);
    let tool_bin = store.tool_bin(&resolved_version, tool);
    if !tool_bin.is_file() {
        emit_stderr(&format_missing_tool_binary(
            tool,
            &resolved_version,
            &tool_bin,
            mode,
        ));
        log.emit_error(
            EXIT_NOT_FOUND,
            format!("tool binary not found: {}", tool_bin.display()),
        );
        return ExitCode::from(EXIT_NOT_FOUND);
    }

    let current_path = env::var_os("PATH");
    let new_path = match prepend_path(&version_bin_dir, current_path.as_ref()) {
        Ok(path) => path,
        Err(err) => {
            let msg = format!("failed to construct PATH: {err}");
            emit_stderr(&format_general_error(&msg, mode));
            log.emit_error(EXIT_GENERAL_ERROR, msg);
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };

    // Emit before `execve` because a successful `exec` replaces this process and never returns.
    log.emit_ok();

    let exec_err = Command::new(&tool_bin)
        .args(args)
        .env("PATH", new_path)
        .exec();

    let msg = format!("failed to execute {}: {exec_err}", tool_bin.display());
    emit_stderr(&format_general_error(&msg, mode));
    log.emit_error(EXIT_NOT_FOUND, msg);
    ExitCode::from(EXIT_NOT_FOUND)
}

fn resolve_or_auto_install(
    store: &Store,
    cwd: &Path,
    resolve_env: &ResolveEnv,
    mode: OutputMode,
    log: &mut ShimLog,
) -> Result<node_semver::Version, (u8, String)> {
    match resolve_local(store, cwd, resolve_env) {
        Ok(resolved) => {
            if log.is_enabled() {
                log.requested = Some(resolved.request.raw);
                log.source = Some(resolved.request.source.to_string());
                log.fast_path = Some(resolved.fast_path);
                log.fallback_used = resolved.fallback_used.map(|p| p.as_str().to_owned());
            }
            Ok(resolved.version)
        }
        Err(err) => {
            if let ResolveError::VersionNotInstalled { request, .. } = &err
                && resolve_env.auto_install == AutoInstall::Enabled
                && !resolve_env.offline.is_offline()
            {
                if log.is_enabled() {
                    log.requested = Some(request.raw.clone());
                    log.source = Some(request.source.to_string());
                }
                match try_auto_install(store, &request.spec, resolve_env) {
                    Ok(version) => {
                        if log.is_enabled() {
                            log.fast_path = Some(false);
                            log.auto_installed = Some(true);
                        }
                        Ok(version)
                    }
                    Err(install_err) => {
                        let msg = install_err.to_string();
                        emit_stderr(&format_general_error(&msg, mode));
                        Err((EXIT_GENERAL_ERROR, msg))
                    }
                }
            } else {
                let code = exit_code_for_resolve_error(&err);
                emit_stderr(&format_resolve_error(&err, mode));
                if log.is_enabled()
                    && let ResolveError::VersionNotInstalled { request, .. } = &err
                {
                    log.requested = Some(request.raw.clone());
                    log.source = Some(request.source.to_string());
                }
                Err((code, err.to_string()))
            }
        }
    }
}

fn try_auto_install(
    store: &Store,
    spec: &crate::resolve::VersionSpec,
    resolve_env: &ResolveEnv,
) -> Result<node_semver::Version, crate::install::InstallError> {
    let config = InstallConfig::from_env(resolve_env.offline)?;
    let outcome = install_spec(store, spec, &config)?;
    Ok(outcome.version().clone())
}
