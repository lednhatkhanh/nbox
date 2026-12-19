//! `clap`-based CLI surface (only parsed when `argv[0]` is not a shim).

use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::{Parser, Subcommand, ValueEnum};

use crate::diag::{
    EXIT_GENERAL_ERROR, EXIT_NOT_FOUND, OutputMode, emit_stderr, exit_code_for_resolve_error,
    format_general_error, format_resolve_error,
};
use crate::install::{InstallConfig, InstallOutcome, fetch_index, install_spec};
use crate::resolve::{ResolveEnv, VersionSpec, discover_request, resolve_local};
use crate::shim::prepend_path;
use crate::store::{
    ShimTool, Store, TempFileGuard, format_version, parse_canonical_version, temp_sibling_path,
};

const RELATIVE_NBOX_TARGET: &str = "../bin/nbox";
const DEFAULT_REMOTE_LIST_LIMIT: usize = 20;

#[derive(Debug, Parser)]
#[command(
    name = "nbox",
    version,
    about = "Sandbox-first, zero-hook Node.js version manager"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ShellKind {
    Bash,
    Zsh,
    Fish,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Initialize `$NBOX_HOME/{bin,shims,versions}` and print the PATH export line.
    Init {
        /// Target shell syntax for the printed PATH export line.
        #[arg(long, value_enum)]
        shell: Option<ShellKind>,
    },
    /// Download, verify, and atomically install a Node.js version.
    Install {
        /// Version spec (exact, partial, range, lts/*, lts/jod). Reads project files if omitted.
        spec: Option<String>,
    },
    /// List installed versions (or recent remote releases with `--remote`).
    Ls {
        /// Query remote releases from the configured distribution index.
        #[arg(long)]
        remote: bool,
        /// Filter remote releases to LTS versions only.
        #[arg(long, requires = "remote")]
        lts: bool,
        /// Maximum number of remote releases to display.
        #[arg(long, default_value_t = DEFAULT_REMOTE_LIST_LIMIT)]
        limit: usize,
    },
    /// Remove an installed Node.js version directory.
    Rm {
        /// Canonical version string (e.g. `22.15.1`).
        version: String,
    },
    /// Print or set the global default Node.js version.
    Default {
        /// Installed version to set as `$NBOX_HOME/default`.
        version: Option<String>,
    },
    /// Print the resolved `node` binary path, version, and source rule.
    Which,
    /// Verify `$NBOX_HOME` layout, symlink health, permissions, and PATH precedence.
    Doctor,
    /// Run a command with `NBOX_VERSION` set without mutating any state.
    Exec {
        /// Version spec to activate for the command.
        version: String,
        /// Command and arguments to execute (after `--`).
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
}

/// Runs the `nbox` CLI using process arguments.
pub fn run() -> ExitCode {
    let mode = OutputMode::from_stderr();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let mut stream = if err.use_stderr() {
                io::stderr().lock()
            } else {
                let mut stdout = io::stdout().lock();
                let _ = write!(stdout, "{err}");
                return ExitCode::SUCCESS;
            };
            let _ = write!(stream, "{err}");
            return ExitCode::from(u8::try_from(err.exit_code()).unwrap_or(2));
        }
    };

    let store = match Store::from_env() {
        Ok(store) => store,
        Err(err) => {
            emit_stderr(&format_general_error(&err.to_string(), mode));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };

    match cli.command {
        Commands::Init { shell } => cmd_init(&store, shell, mode),
        Commands::Install { spec } => cmd_install(&store, spec.as_deref(), mode),
        Commands::Ls { remote, lts, limit } => cmd_ls(&store, remote, lts, limit, mode),
        Commands::Rm { version } => cmd_rm(&store, &version, mode),
        Commands::Default { version } => cmd_default(&store, version.as_deref(), mode),
        Commands::Which => cmd_which(&store, mode),
        Commands::Doctor => cmd_doctor(&store),
        Commands::Exec { version, command } => cmd_exec(&store, &version, &command, mode),
    }
}

fn cmd_init(store: &Store, shell: Option<ShellKind>, mode: OutputMode) -> ExitCode {
    for dir in [store.bin_dir(), store.shims_dir(), store.versions_dir()] {
        if let Err(err) = fs::create_dir_all(&dir) {
            emit_stderr(&format_general_error(
                &format!("failed to create {}: {err}", dir.display()),
                mode,
            ));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    }

    if let Err(err) = install_self_binary(store) {
        emit_stderr(&format_general_error(&err, mode));
        return ExitCode::from(EXIT_GENERAL_ERROR);
    }

    for tool in ShimTool::ALL {
        if let Err(err) = ensure_shim_symlink(&store.shim_path(tool)) {
            emit_stderr(&format_general_error(&err, mode));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    }

    let shims_dir = store.shims_dir();
    let escaped = escape_double_quoted(&shims_dir.display().to_string());
    let export_line = match shell.unwrap_or_else(detect_shell) {
        ShellKind::Fish => format!("set -gx PATH \"{escaped}\" $PATH"),
        ShellKind::Bash | ShellKind::Zsh => format!("export PATH=\"{escaped}:$PATH\""),
    };
    println!("{export_line}");
    ExitCode::SUCCESS
}

fn install_self_binary(store: &Store) -> Result<(), String> {
    let current =
        env::current_exe().map_err(|err| format!("failed to locate current binary: {err}"))?;
    let target = store.nbox_bin();

    if target.exists() {
        let same_path = match (fs::canonicalize(&current), fs::canonicalize(&target)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        };
        if same_path {
            return Ok(());
        }
    }

    let parent = store.bin_dir();
    let tmp_path = temp_sibling_path(&parent, "nbox");
    let mut guard = TempFileGuard::new(tmp_path);

    let mut src = File::open(&current)
        .map_err(|err| format!("failed to open {}: {err}", current.display()))?;
    let mut dst = File::create(guard.path())
        .map_err(|err| format!("failed to create {}: {err}", guard.path().display()))?;
    io::copy(&mut src, &mut dst)
        .map_err(|err| format!("failed to copy binary to {}: {err}", guard.path().display()))?;
    dst.sync_all()
        .map_err(|err| format!("failed to sync {}: {err}", guard.path().display()))?;
    drop(dst);

    fs::set_permissions(guard.path(), fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("failed to chmod {}: {err}", guard.path().display()))?;
    fs::rename(guard.path(), &target)
        .map_err(|err| format!("failed to move binary into {}: {err}", target.display()))?;
    guard.disarm();
    Ok(())
}

fn ensure_shim_symlink(shim_path: &Path) -> Result<(), String> {
    let expected = Path::new(RELATIVE_NBOX_TARGET);
    if let Ok(meta) = fs::symlink_metadata(shim_path) {
        if meta.file_type().is_symlink()
            && fs::read_link(shim_path).ok().as_deref() == Some(expected)
        {
            return Ok(());
        }
        fs::remove_file(shim_path)
            .map_err(|err| format!("failed to replace {}: {err}", shim_path.display()))?;
    }
    symlink(expected, shim_path)
        .map_err(|err| format!("failed to create symlink {}: {err}", shim_path.display()))
}

fn detect_shell() -> ShellKind {
    let shell_env = env::var("SHELL").unwrap_or_default();
    let name = Path::new(&shell_env)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    match name {
        "fish" => ShellKind::Fish,
        "zsh" => ShellKind::Zsh,
        _ => ShellKind::Bash,
    }
}

fn cmd_install(store: &Store, raw_spec: Option<&str>, mode: OutputMode) -> ExitCode {
    let resolve_env = match ResolveEnv::from_process_env() {
        Ok(env) => env,
        Err(err) => {
            emit_stderr(&format_resolve_error(&err, mode));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };

    let spec = if let Some(raw) = raw_spec {
        match VersionSpec::parse(raw) {
            Ok(spec) => spec,
            Err(err) => {
                emit_stderr(&format_resolve_error(&err, mode));
                return ExitCode::from(EXIT_GENERAL_ERROR);
            }
        }
    } else {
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
        match discover_request(store, &cwd, &resolve_env) {
            Ok(Some(req)) => req.spec,
            Ok(None) => {
                emit_stderr(&format_general_error(
                    "no version spec provided and no project version file or default found",
                    mode,
                ));
                return ExitCode::from(EXIT_GENERAL_ERROR);
            }
            Err(err) => {
                emit_stderr(&format_resolve_error(&err, mode));
                return ExitCode::from(EXIT_GENERAL_ERROR);
            }
        }
    };

    let config = match InstallConfig::from_env(resolve_env.offline) {
        Ok(config) => config,
        Err(err) => {
            emit_stderr(&format_general_error(&err.to_string(), mode));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };

    match install_spec(store, &spec, &config) {
        Ok(InstallOutcome::Installed(version)) => match store.read_default() {
            Ok(None) => match store.write_default(&version) {
                Ok(()) => {
                    println!("installed v{} (set as default)", format_version(&version));
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    println!("installed v{}", format_version(&version));
                    emit_stderr(&format!(
                        "nbox: warning: failed to set default version: {err}"
                    ));
                    ExitCode::SUCCESS
                }
            },
            Ok(Some(_)) => {
                println!("installed v{}", format_version(&version));
                ExitCode::SUCCESS
            }
            Err(err) => {
                println!("installed v{}", format_version(&version));
                emit_stderr(&format!(
                    "nbox: warning: failed to read default file: {err}"
                ));
                ExitCode::SUCCESS
            }
        },
        Ok(InstallOutcome::AlreadyInstalled(version)) => {
            println!("v{} is already installed", format_version(&version));
            ExitCode::SUCCESS
        }
        Err(err) => {
            emit_stderr(&format_general_error(&err.to_string(), mode));
            ExitCode::from(EXIT_GENERAL_ERROR)
        }
    }
}

fn cmd_ls(store: &Store, remote: bool, lts_only: bool, limit: usize, mode: OutputMode) -> ExitCode {
    let resolve_env = match ResolveEnv::from_process_env() {
        Ok(env) => env,
        Err(err) => {
            emit_stderr(&format_resolve_error(&err, mode));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };

    if remote {
        let config = match InstallConfig::from_env(resolve_env.offline) {
            Ok(config) => config,
            Err(err) => {
                emit_stderr(&format_general_error(&err.to_string(), mode));
                return ExitCode::from(EXIT_GENERAL_ERROR);
            }
        };
        let releases = match fetch_index(&config) {
            Ok(releases) => releases,
            Err(err) => {
                emit_stderr(&format_general_error(&err.to_string(), mode));
                return ExitCode::from(EXIT_GENERAL_ERROR);
            }
        };
        let installed = match store.installed_versions() {
            Ok(versions) => versions,
            Err(err) => {
                emit_stderr(&format_general_error(&err.to_string(), mode));
                return ExitCode::from(EXIT_GENERAL_ERROR);
            }
        };
        let filtered = releases
            .iter()
            .filter(|r| !lts_only || r.lts.is_some())
            .take(limit);
        for release in filtered {
            let suffix = if installed.contains(&release.version) {
                " [installed]"
            } else {
                ""
            };
            match &release.lts {
                Some(name) => {
                    println!("{} (LTS: {name}){suffix}", format_version(&release.version));
                }
                None => println!("{}{suffix}", format_version(&release.version)),
            }
        }
        return ExitCode::SUCCESS;
    }

    let installed = match store.installed_versions() {
        Ok(versions) => versions,
        Err(err) => {
            emit_stderr(&format_general_error(&err.to_string(), mode));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };
    if installed.is_empty() {
        println!("(none installed)");
        return ExitCode::SUCCESS;
    }

    let active_version = env::current_dir()
        .ok()
        .and_then(|cwd| resolve_local(store, &cwd, &resolve_env).ok())
        .map(|resolved| resolved.version);
    let default_version = match store.read_default() {
        Ok(raw) => raw.and_then(|s| parse_canonical_version(strip_v(&s)).ok()),
        Err(err) => {
            emit_stderr(&format_general_error(&err.to_string(), mode));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };

    for ver in installed {
        let mut tags = Vec::new();
        if active_version.as_ref() == Some(&ver) {
            tags.push("active");
        }
        if default_version.as_ref() == Some(&ver) {
            tags.push("default");
        }
        if tags.is_empty() {
            println!("{}", format_version(&ver));
        } else {
            println!("{} ({})", format_version(&ver), tags.join(", "));
        }
    }
    ExitCode::SUCCESS
}

fn cmd_rm(store: &Store, raw_version: &str, mode: OutputMode) -> ExitCode {
    let version = match parse_canonical_version(strip_v(raw_version.trim())) {
        Ok(version) => version,
        Err(err) => {
            emit_stderr(&format_general_error(&err.to_string(), mode));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };

    let default_state = store.read_default();
    let was_default = matches!(
        &default_state,
        Ok(Some(raw)) if parse_canonical_version(strip_v(raw)).as_ref().ok() == Some(&version)
    );

    if let Err(err) = store.remove_version(&version) {
        emit_stderr(&format_general_error(&err.to_string(), mode));
        return ExitCode::from(EXIT_GENERAL_ERROR);
    }

    println!("removed v{}", format_version(&version));
    match default_state {
        Ok(_) if was_default => emit_stderr(&format!(
            "nbox: warning: removed version {} is still configured in {}",
            format_version(&version),
            store.default_file().display()
        )),
        Err(err) => emit_stderr(&format!(
            "nbox: warning: could not verify default file: {err}"
        )),
        Ok(_) => {}
    }
    ExitCode::SUCCESS
}

fn cmd_default(store: &Store, raw_version: Option<&str>, mode: OutputMode) -> ExitCode {
    if let Some(raw) = raw_version {
        let spec = match VersionSpec::parse(raw) {
            Ok(spec) => spec,
            Err(err) => {
                emit_stderr(&format_resolve_error(&err, mode));
                return ExitCode::from(EXIT_GENERAL_ERROR);
            }
        };
        let installed = match store.installed_versions() {
            Ok(versions) => versions,
            Err(err) => {
                emit_stderr(&format_general_error(&err.to_string(), mode));
                return ExitCode::from(EXIT_GENERAL_ERROR);
            }
        };
        let lts_cache = match &spec {
            VersionSpec::LtsLatest | VersionSpec::LtsCodename(_) => match store.read_lts_cache() {
                Ok(cache) => cache,
                Err(err) => {
                    emit_stderr(&format_general_error(&err.to_string(), mode));
                    return ExitCode::from(EXIT_GENERAL_ERROR);
                }
            },
            _ => None,
        };
        let Some(version) = installed
            .into_iter()
            .find(|candidate| spec.matches(candidate, lts_cache.as_ref()))
        else {
            emit_stderr(&format_general_error(
                &format!("no installed version matches `{}`", raw.trim()),
                mode,
            ));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        };
        if let Err(err) = store.write_default(&version) {
            emit_stderr(&format_general_error(&err.to_string(), mode));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
        println!("default set to {}", format_version(&version));
        return ExitCode::SUCCESS;
    }

    match store.read_default() {
        Ok(Some(ver)) => {
            println!("{ver}");
            ExitCode::SUCCESS
        }
        Ok(None) => {
            emit_stderr(&format_general_error("no default version set", mode));
            ExitCode::from(EXIT_GENERAL_ERROR)
        }
        Err(err) => {
            emit_stderr(&format_general_error(&err.to_string(), mode));
            ExitCode::from(EXIT_GENERAL_ERROR)
        }
    }
}

fn cmd_which(store: &Store, mode: OutputMode) -> ExitCode {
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

    let resolved = match resolve_local(store, &cwd, &resolve_env) {
        Ok(resolved) => resolved,
        Err(err) => {
            emit_stderr(&format_resolve_error(&err, mode));
            return ExitCode::from(exit_code_for_resolve_error(&err));
        }
    };

    let node_path = store.tool_bin(&resolved.version, ShimTool::Node);
    println!("{}", node_path.display());
    println!("version: {}", format_version(&resolved.version));
    match resolved.fallback_used {
        Some(policy) => println!("source: {} (fallback={policy})", resolved.request.source),
        None => println!("source: {}", resolved.request.source),
    }
    ExitCode::SUCCESS
}

fn cmd_doctor(store: &Store) -> ExitCode {
    let mut all_ok = true;

    println!("nbox_home: {}", store.root().display());
    all_ok &= check_home_permissions(store.root());
    all_ok &= check_nbox_binary(&store.nbox_bin());
    all_ok &= check_shims(store);
    all_ok &= check_path_precedence(&store.shims_dir());
    all_ok &= check_subshell_command_v(&store.shims_dir());
    all_ok &= check_installed_and_default(store);

    if all_ok {
        println!("status: ok");
        ExitCode::SUCCESS
    } else {
        println!("status: issues found");
        ExitCode::from(EXIT_GENERAL_ERROR)
    }
}

fn check_home_permissions(root: &Path) -> bool {
    match fs::metadata(root) {
        Ok(meta) if meta.is_dir() => {
            let mode = meta.permissions().mode() & 0o777;
            let readable = mode & 0o500 == 0o500;
            if !readable {
                println!("FAIL home_permissions: {mode:o} (needs read+traverse for shims)");
                return false;
            }
            let writable = mode & 0o200 != 0;
            if writable {
                println!("OK   home_permissions: {mode:o} (read-write)");
            } else {
                println!("OK   home_permissions: {mode:o} (read-only; valid for shims)");
            }
            true
        }
        Ok(_) => {
            println!(
                "FAIL home_permissions: {} is not a directory",
                root.display()
            );
            false
        }
        Err(err) => {
            println!("FAIL home_permissions: {}: {err}", root.display());
            false
        }
    }
}

fn check_nbox_binary(bin: &Path) -> bool {
    match fs::metadata(bin) {
        Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o111 != 0 => {
            println!("OK   nbox_bin: {}", bin.display());
            true
        }
        Ok(_) => {
            println!("FAIL nbox_bin: {} is not executable", bin.display());
            false
        }
        Err(err) => {
            println!("FAIL nbox_bin: {}: {err}", bin.display());
            false
        }
    }
}

fn check_shims(store: &Store) -> bool {
    let mut ok = true;
    for tool in ShimTool::ALL {
        let path = store.shim_path(tool);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&path).ok();
                if target.as_deref() == Some(Path::new(RELATIVE_NBOX_TARGET)) {
                    println!(
                        "OK   shim_{tool}: {} -> {RELATIVE_NBOX_TARGET}",
                        path.display()
                    );
                } else {
                    println!(
                        "FAIL shim_{tool}: {} points to {:?} (expected {RELATIVE_NBOX_TARGET})",
                        path.display(),
                        target
                    );
                    ok = false;
                }
            }
            Ok(_) => {
                println!("FAIL shim_{tool}: {} is not a symlink", path.display());
                ok = false;
            }
            Err(err) => {
                println!("FAIL shim_{tool}: {}: {err}", path.display());
                ok = false;
            }
        }
    }
    ok
}

fn check_path_precedence(shims_dir: &Path) -> bool {
    let path_var = env::var_os("PATH").unwrap_or_default();
    let entries: Vec<PathBuf> = env::split_paths(&path_var).collect();
    let canonical_shims = fs::canonicalize(shims_dir).ok();

    let shim_pos = entries.iter().position(|entry| {
        entry == shims_dir
            || (canonical_shims.is_some() && fs::canonicalize(entry).ok() == canonical_shims)
    });

    let Some(shim_idx) = shim_pos else {
        println!(
            "FAIL path_precedence: {} is not on PATH",
            shims_dir.display()
        );
        return false;
    };

    let competing_dirs = ["/opt/homebrew/bin", "/usr/local/bin"];
    for dir_str in competing_dirs {
        let competing = Path::new(dir_str);
        if let Some(comp_idx) = entries.iter().position(|e| e == competing)
            && comp_idx < shim_idx
            && is_executable_file(&competing.join("node"))
        {
            println!(
                "FAIL path_precedence: {dir_str}/node precedes {} on PATH",
                shims_dir.display()
            );
            return false;
        }
    }

    for (idx, entry) in entries.iter().enumerate() {
        if idx < shim_idx && is_executable_file(&entry.join("node")) {
            println!(
                "FAIL path_precedence: {} precedes {} on PATH",
                entry.join("node").display(),
                shims_dir.display()
            );
            return false;
        }
    }

    println!(
        "OK   path_precedence: {} at position {shim_idx}",
        shims_dir.display()
    );
    true
}

fn check_subshell_command_v(shims_dir: &Path) -> bool {
    let output = match Command::new("sh").args(["-c", "command -v node"]).output() {
        Ok(out) => out,
        Err(err) => {
            println!("FAIL subshell_command_v: failed to invoke sh: {err}");
            return false;
        }
    };
    if !output.status.success() {
        println!("FAIL subshell_command_v: `command -v node` returned non-zero");
        return false;
    }

    let resolved_str = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let expected = shims_dir.join(ShimTool::Node.as_str());
    let matches = Path::new(&resolved_str) == expected
        || matches!(
            (fs::canonicalize(&resolved_str), fs::canonicalize(&expected)),
            (Ok(a), Ok(b)) if a == b
        );

    if matches {
        println!("OK   subshell_command_v: {resolved_str}");
        true
    } else {
        println!(
            "FAIL subshell_command_v: resolved `{resolved_str}`, expected `{}`",
            expected.display()
        );
        false
    }
}

fn check_installed_and_default(store: &Store) -> bool {
    let installed = match store.installed_versions() {
        Ok(versions) => versions,
        Err(err) => {
            println!("FAIL installed_versions: {err}");
            return false;
        }
    };
    if installed.is_empty() {
        println!("WARN installed_versions: none");
    } else {
        let list = installed
            .iter()
            .map(format_version)
            .collect::<Vec<_>>()
            .join(", ");
        println!("OK   installed_versions: {list}");
    }

    match store.read_default() {
        Ok(Some(raw)) => match parse_canonical_version(strip_v(&raw)) {
            Ok(ver) if installed.contains(&ver) => {
                println!("OK   default: {}", format_version(&ver));
                true
            }
            Ok(ver) => {
                println!("FAIL default: {} is not installed", format_version(&ver));
                false
            }
            Err(err) => {
                println!("FAIL default: {err}");
                false
            }
        },
        Ok(None) => {
            println!("INFO default: not set");
            true
        }
        Err(err) => {
            println!("FAIL default: {err}");
            false
        }
    }
}

fn cmd_exec(store: &Store, raw_version: &str, command: &[OsString], mode: OutputMode) -> ExitCode {
    let mut resolve_env = match ResolveEnv::from_process_env() {
        Ok(env) => env,
        Err(err) => {
            emit_stderr(&format_resolve_error(&err, mode));
            return ExitCode::from(EXIT_GENERAL_ERROR);
        }
    };
    resolve_env.nbox_version = Some(raw_version.to_owned());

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

    let resolved = match resolve_local(store, &cwd, &resolve_env) {
        Ok(resolved) => resolved,
        Err(err) => {
            emit_stderr(&format_resolve_error(&err, mode));
            return ExitCode::from(exit_code_for_resolve_error(&err));
        }
    };

    let version_bin_dir = store.version_bin_dir(&resolved.version);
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

    let Some((program, rest)) = command.split_first() else {
        emit_stderr(&format_general_error("missing command after `--`", mode));
        return ExitCode::from(EXIT_GENERAL_ERROR);
    };

    let exec_err = Command::new(program)
        .args(rest)
        .env("NBOX_VERSION", raw_version)
        .env("PATH", new_path)
        .exec();

    emit_stderr(&format_general_error(
        &format!(
            "failed to execute {}: {exec_err}",
            Path::new(program).display()
        ),
        mode,
    ));
    ExitCode::from(EXIT_NOT_FOUND)
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn strip_v(raw: &str) -> &str {
    raw.strip_prefix('v')
        .or_else(|| raw.strip_prefix('V'))
        .unwrap_or(raw)
}

fn escape_double_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '"' | '$' | '`') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}
