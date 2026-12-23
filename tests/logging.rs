//! Integration tests for opt-in JSONL logging via `NBOX_LOG_FILE`.

mod common;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use nbox::diag::OutputMode;
use nbox::log::{LOG_SCHEMA_VERSION, LogEvent, LogMode, LogOutcome, Logger};
use tempfile::TempDir;

fn write_stub(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn build_fixture() -> (TempDir, TempDir) {
    let nbox_home = TempDir::new().unwrap();
    let project = TempDir::new().unwrap();

    let bin_dir = nbox_home.path().join("bin");
    let shims_dir = nbox_home.path().join("shims");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&shims_dir).unwrap();

    symlink(env!("CARGO_BIN_EXE_nbox"), bin_dir.join("nbox")).unwrap();
    for tool in ["node", "npm", "npx"] {
        symlink("../bin/nbox", shims_dir.join(tool)).unwrap();
    }

    for ver in ["22.15.1", "24.1.0"] {
        let vbin = nbox_home.path().join("versions").join(ver).join("bin");
        fs::create_dir_all(&vbin).unwrap();
        write_stub(
            &vbin.join("node"),
            &format!("#!/bin/sh\nprintf 'node:{ver}\\n'\n"),
        );
    }

    fs::write(nbox_home.path().join("default"), "22.15.1\n").unwrap();
    (nbox_home, project)
}

fn parse_jsonl(path: &Path) -> Vec<LogEvent> {
    let content = fs::read_to_string(path).unwrap();
    content
        .lines()
        .map(|line| serde_json::from_str::<LogEvent>(line).unwrap())
        .collect()
}

#[test]
fn logging_is_disabled_by_default_and_when_empty() {
    let (nbox_home, project) = build_fixture();
    let log_dir = TempDir::new().unwrap();
    let default_candidate = log_dir.path().join("nbox.jsonl");

    let out_unset = common::run_output(
        Command::new(nbox_home.path().join("shims/node"))
            .arg("-v")
            .current_dir(project.path())
            .env("NBOX_HOME", nbox_home.path())
            .env_remove("NBOX_LOG_FILE")
            .env_remove("NBOX_VERSION"),
    );
    assert!(out_unset.status.success());

    let out_empty = common::run_output(
        Command::new(nbox_home.path().join("shims/node"))
            .arg("-v")
            .current_dir(project.path())
            .env("NBOX_HOME", nbox_home.path())
            .env("NBOX_LOG_FILE", "")
            .env_remove("NBOX_VERSION"),
    );
    assert!(out_empty.status.success());
    assert!(!default_candidate.exists());
}

#[test]
fn shim_logs_fast_path_scan_path_fallback_and_omits_command_args() {
    let (nbox_home, project) = build_fixture();
    let log_dir = TempDir::new().unwrap();
    let log_file = log_dir.path().join("nested").join("nbox.jsonl");
    let secret = "SUPER_SECRET_TOKEN_DO_NOT_LOG";

    // 1. Exact pin -> fast_path = true
    let out1 = common::run_output(
        Command::new(nbox_home.path().join("shims/node"))
            .args(["-e", secret])
            .current_dir(project.path())
            .env("NBOX_HOME", nbox_home.path())
            .env("NBOX_LOG_FILE", &log_file)
            .env("NBOX_VERSION", "22.15.1")
            .env("NBOX_OFFLINE", "1"),
    );
    assert!(out1.status.success());

    // 2. Partial pin -> fast_path = false
    let out2 = common::run_output(
        Command::new(nbox_home.path().join("shims/node"))
            .arg("-v")
            .current_dir(project.path())
            .env("NBOX_HOME", nbox_home.path())
            .env("NBOX_LOG_FILE", &log_file)
            .env("NBOX_VERSION", "24"),
    );
    assert!(out2.status.success());

    // 3. Fallback policy triggered -> fallback_used = "minor"
    let out3 = common::run_output(
        Command::new(nbox_home.path().join("shims/node"))
            .arg("-v")
            .current_dir(project.path())
            .env("NBOX_HOME", nbox_home.path())
            .env("NBOX_LOG_FILE", &log_file)
            .env("NBOX_VERSION", "22.14.0")
            .env("NBOX_FALLBACK", "minor"),
    );
    assert!(out3.status.success());

    // 4. Missing version -> error, exit_code = 127
    let out4 = common::run_output(
        Command::new(nbox_home.path().join("shims/node"))
            .arg("-v")
            .current_dir(project.path())
            .env("NBOX_HOME", nbox_home.path())
            .env("NBOX_LOG_FILE", &log_file)
            .env("NBOX_VERSION", "18.0.0")
            .env("NBOX_FALLBACK", "strict"),
    );
    assert_eq!(out4.status.code(), Some(127));

    let raw = fs::read_to_string(&log_file).unwrap();
    assert!(!raw.contains(secret), "log file must never contain args");

    let events = parse_jsonl(&log_file);
    assert_eq!(events.len(), 4);
    let e0 = events.first().unwrap();
    let e1 = events.get(1).unwrap();
    let e2 = events.get(2).unwrap();
    let e3 = events.get(3).unwrap();

    assert_eq!(e0.v, LOG_SCHEMA_VERSION);
    assert_eq!(e0.mode, LogMode::Shim);
    assert_eq!(e0.command, "node");
    assert_eq!(e0.outcome, LogOutcome::Ok);
    assert_eq!(e0.exit_code, 0);
    assert_eq!(e0.requested.as_deref(), Some("22.15.1"));
    assert_eq!(e0.resolved.as_deref(), Some("22.15.1"));
    assert_eq!(e0.fast_path, Some(true));
    assert_eq!(e0.offline, Some(true));
    assert_eq!(e0.fallback_used, None);

    assert_eq!(e1.resolved.as_deref(), Some("24.1.0"));
    assert_eq!(e1.fast_path, Some(false));

    assert_eq!(e2.requested.as_deref(), Some("22.14.0"));
    assert_eq!(e2.resolved.as_deref(), Some("22.15.1"));
    assert_eq!(e2.fallback_used.as_deref(), Some("minor"));

    assert_eq!(e3.outcome, LogOutcome::Error);
    assert_eq!(e3.exit_code, 127);
    assert_eq!(e3.requested.as_deref(), Some("18.0.0"));
    assert!(e3.error.is_some());
}

#[test]
fn cli_commands_log_structured_events() {
    let (nbox_home, project) = build_fixture();
    let log_dir = TempDir::new().unwrap();
    let log_file = log_dir.path().join("cli.jsonl");

    let which_out = common::run_output(
        Command::new(env!("CARGO_BIN_EXE_nbox"))
            .arg("which")
            .current_dir(project.path())
            .env("NBOX_HOME", nbox_home.path())
            .env("NBOX_LOG_FILE", &log_file)
            .env_remove("NBOX_VERSION"),
    );
    assert!(which_out.status.success());

    let exec_out = common::run_output(
        Command::new(env!("CARGO_BIN_EXE_nbox"))
            .args(["exec", "24.1.0", "--", "node", "-v"])
            .current_dir(project.path())
            .env("NBOX_HOME", nbox_home.path())
            .env("NBOX_LOG_FILE", &log_file),
    );
    assert!(exec_out.status.success());

    let bad_out = common::run_output(
        Command::new(env!("CARGO_BIN_EXE_nbox"))
            .arg("--definitely-not-a-flag")
            .current_dir(project.path())
            .env("NBOX_HOME", nbox_home.path())
            .env("NBOX_LOG_FILE", &log_file),
    );
    assert_eq!(bad_out.status.code(), Some(2));

    let events = parse_jsonl(&log_file);
    assert_eq!(events.len(), 3);
    let e0 = events.first().unwrap();
    let e1 = events.get(1).unwrap();
    let e2 = events.get(2).unwrap();

    assert_eq!(e0.mode, LogMode::Cli);
    assert_eq!(e0.command, "which");
    assert_eq!(e0.outcome, LogOutcome::Ok);
    assert_eq!(e0.resolved.as_deref(), Some("22.15.1"));

    assert_eq!(e1.mode, LogMode::Cli);
    assert_eq!(e1.command, "exec");
    assert_eq!(e1.outcome, LogOutcome::Ok);
    assert_eq!(e1.resolved.as_deref(), Some("24.1.0"));

    assert_eq!(e2.mode, LogMode::Cli);
    assert_eq!(e2.command, "cli");
    assert_eq!(e2.outcome, LogOutcome::Error);
    assert_eq!(e2.exit_code, 2);
}

#[test]
fn logging_fails_open_when_log_path_is_unwritable() {
    let (nbox_home, project) = build_fixture();
    let ro_dir = TempDir::new().unwrap();
    fs::set_permissions(ro_dir.path(), fs::Permissions::from_mode(0o555)).unwrap();

    let log_file = ro_dir.path().join("nbox.jsonl");
    let out = common::run_output(
        Command::new(nbox_home.path().join("shims/node"))
            .arg("-v")
            .current_dir(project.path())
            .env("NBOX_HOME", nbox_home.path())
            .env("NBOX_LOG_FILE", &log_file)
            .env_remove("NBOX_VERSION"),
    );

    fs::set_permissions(ro_dir.path(), fs::Permissions::from_mode(0o755)).unwrap();

    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "node:22.15.1\n");
    assert!(
        out.stderr.is_empty(),
        "fail-open logging must not pollute stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn logger_rotates_file_when_exceeding_max_bytes() {
    let dir = TempDir::new().unwrap();
    let log_path = dir.path().join("nbox.jsonl");
    let rotated_path = dir.path().join("nbox.jsonl.1");

    let logger = Logger::new(log_path.clone()).with_max_bytes(200);
    for _ in 0..5 {
        logger.emit(|| LogEvent::base(LogMode::Shim, "node", OutputMode::Plain, Instant::now()));
    }

    assert!(log_path.is_file(), "active log file should exist");
    assert!(rotated_path.is_file(), "rotated .1 file should exist");
    assert_ne!(parse_jsonl(&log_path).len(), 0);
    assert_ne!(parse_jsonl(&rotated_path).len(), 0);
}
