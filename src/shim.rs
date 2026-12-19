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

use crate::diag::{
    EXIT_GENERAL_ERROR, EXIT_NOT_FOUND, OutputMode, emit_stderr, exit_code_for_resolve_error,
    format_general_error, format_missing_tool_binary, format_resolve_error,
};
use crate::install::{InstallConfig, install_spec};
use crate::resolve::{AutoInstall, ResolveEnv, ResolveError, resolve_local};
use crate::store::{ShimTool, Store};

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

/// Executes the shim hot path for `tool` with original `args`.
///
/// On success, replaces the current process via `execve` and does not return.
pub fn run(tool: ShimTool, args: &[OsString]) -> ExitCode {
    let mode = OutputMode::from_stderr();

    let store = match Store::from_env() {
        Ok(store) => store,
        Err(err) => {
            emit_stderr(&format_general_error(&err.to_string(), mode));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };

    let resolve_env = match ResolveEnv::from_process_env() {
        Ok(env) => env,
        Err(err) => {
            emit_stderr(&format_resolve_error(&err, mode));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };

    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => {
            emit_stderr(&format_general_error(
                &format!("failed to determine current directory: {err}"),
                mode,
            ));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };

    let resolved_version = match resolve_local(&store, &cwd, &resolve_env) {
        Ok(resolved) => resolved.version,
        Err(err) => {
            if let ResolveError::VersionNotInstalled { request, .. } = &err
                && resolve_env.auto_install == AutoInstall::Enabled
                && !resolve_env.offline.is_offline()
            {
                match try_auto_install(&store, &request.spec, &resolve_env) {
                    Ok(version) => version,
                    Err(install_err) => {
                        emit_stderr(&format_general_error(&install_err.to_string(), mode));
                        return ExitCode::from(EXIT_GENERAL_ERROR);
                    }
                }
            } else {
                emit_stderr(&format_resolve_error(&err, mode));
                return ExitCode::from(exit_code_for_resolve_error(&err));
            }
        }
    };

    let version_bin_dir = store.version_bin_dir(&resolved_version);
    let tool_bin = store.tool_bin(&resolved_version, tool);
    if !tool_bin.is_file() {
        emit_stderr(&format_missing_tool_binary(
            tool,
            &resolved_version,
            &tool_bin,
            mode,
        ));
        return ExitCode::from(EXIT_NOT_FOUND);
    }

    let current_path = env::var_os("PATH");
    let new_path = match prepend_path(&version_bin_dir, current_path.as_ref()) {
        Ok(path) => path,
        Err(err) => {
            emit_stderr(&format_general_error(
                &format!("failed to construct PATH: {err}"),
                mode,
            ));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };

    let exec_err = Command::new(&tool_bin)
        .args(args)
        .env("PATH", new_path)
        .exec();

    emit_stderr(&format_general_error(
        &format!("failed to execute {}: {exec_err}", tool_bin.display()),
        mode,
    ));
    ExitCode::from(EXIT_NOT_FOUND)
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
