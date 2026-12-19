//! Integration tests verifying the read-only shim hot path under `chmod 555`.

mod common;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

use tempfile::TempDir;

struct ReadOnlyGuard {
    root: PathBuf,
}

impl ReadOnlyGuard {
    fn lock(root: &Path) -> Self {
        chmod_tree(root, 0o555);
        Self {
            root: root.to_path_buf(),
        }
    }
}

impl Drop for ReadOnlyGuard {
    fn drop(&mut self) {
        chmod_tree(&self.root, 0o755);
    }
}

fn chmod_tree(path: &Path, dir_mode: u32) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        if dir_mode & 0o700 == 0o700 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(dir_mode));
        }
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                chmod_tree(&entry.path(), dir_mode);
            }
        }
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(dir_mode));
    } else if dir_mode == 0o555 {
        let current = meta.permissions().mode();
        let readonly_mode = current & !0o222;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(readonly_mode));
    } else {
        let current = meta.permissions().mode();
        let writable_mode = current | 0o200;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(writable_mode));
    }
}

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

    let target_bin = bin_dir.join("nbox");
    symlink(env!("CARGO_BIN_EXE_nbox"), &target_bin).unwrap();

    for tool in ["node", "npm", "npx"] {
        symlink("../bin/nbox", shims_dir.join(tool)).unwrap();
    }

    for ver in ["22.15.1", "24.1.0"] {
        let vbin = nbox_home.path().join("versions").join(ver).join("bin");
        fs::create_dir_all(&vbin).unwrap();
        // node stub prints version + args so we can verify exact argument passthrough.
        write_stub(
            &vbin.join("node"),
            &format!("#!/bin/sh\nprintf 'node:{ver}:%s\\n' \"$*\"\n"),
        );
        // npm stub invokes `node` directly to prove PATH prepend prevents recursive shim re-entry.
        write_stub(
            &vbin.join("npm"),
            &format!("#!/bin/sh\nprintf 'npm:{ver}:%s\\n' \"$(node --inner)\"\n"),
        );
        write_stub(
            &vbin.join("npx"),
            &format!("#!/bin/sh\nprintf 'npx:{ver}:%s\\n' \"$*\"\n"),
        );
    }

    fs::write(nbox_home.path().join("default"), "22.15.1\n").unwrap();
    (nbox_home, project)
}

#[test]
fn shims_work_in_chmod_555_home_concurrently_and_via_sh() {
    let (nbox_home, project) = build_fixture();
    let _ro_guard = ReadOnlyGuard::lock(nbox_home.path());

    let shims_dir = nbox_home.path().join("shims");
    let path_env = format!("{}:/usr/bin:/bin", shims_dir.display());
    let home_path = nbox_home.path().to_path_buf();
    let proj_path = project.path().to_path_buf();

    thread::scope(|scope| {
        for i in 0..8 {
            let home_path = &home_path;
            let proj_path = &proj_path;
            let path_env = &path_env;
            scope.spawn(move || {
                let ver = if i % 2 == 0 { "22.15.1" } else { "24.1.0" };
                let out = common::run_output(
                    Command::new(home_path.join("shims/node"))
                        .args(["-e", &format!("task-{i}")])
                        .current_dir(proj_path)
                        .env("NBOX_HOME", home_path)
                        .env("NBOX_VERSION", ver)
                        .env("NBOX_OFFLINE", "1")
                        .env("PATH", path_env),
                );
                assert!(
                    out.status.success(),
                    "thread {i} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    format!("node:{ver}:-e task-{i}\n")
                );
            });
        }
    });

    // Verify via clean `sh -c` invocation and verify npm calling `node` hits the version bin directly.
    let npm_out = common::run_output(
        Command::new("sh")
            .args(["-c", "npm"])
            .current_dir(&proj_path)
            .env("NBOX_HOME", &home_path)
            .env_remove("NBOX_VERSION")
            .env("NBOX_OFFLINE", "1")
            .env("PATH", &path_env),
    );
    assert!(
        npm_out.status.success(),
        "npm via sh failed: {}",
        String::from_utf8_lossy(&npm_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&npm_out.stdout),
        "npm:22.15.1:node:22.15.1:--inner\n"
    );

    let runner_out = common::run_output(
        Command::new("sh")
            .args(["-c", "npx hello world"])
            .current_dir(&proj_path)
            .env("NBOX_HOME", &home_path)
            .env("NBOX_VERSION", "24")
            .env("NBOX_OFFLINE", "1")
            .env("PATH", &path_env),
    );
    assert!(runner_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&runner_out.stdout),
        "npx:24.1.0:hello world\n"
    );
}

#[test]
fn missing_version_offline_returns_127_with_structured_diagnostic() {
    let (nbox_home, project) = build_fixture();
    let version_file = project.path().join(".node-version");
    fs::write(&version_file, "22.14.0\n").unwrap();

    let _ro_guard = ReadOnlyGuard::lock(nbox_home.path());

    let out = common::run_output(
        Command::new(nbox_home.path().join("shims/node"))
            .arg("-v")
            .current_dir(project.path())
            .env("NBOX_HOME", nbox_home.path())
            .env_remove("NBOX_VERSION")
            .env("NBOX_OFFLINE", "1")
            .env("NBOX_FALLBACK", "strict"),
    );

    assert_eq!(out.status.code(), Some(127));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains('\x1b'));
    assert!(
        stderr.contains("nbox: error: node version not installed"),
        "got: {stderr}"
    );
    let canonical_version_file = fs::canonicalize(&version_file).unwrap();
    assert!(
        stderr.contains(&format!(
            "requested: 22.14.0 (from {})",
            canonical_version_file.display()
        )),
        "got: {stderr}"
    );
    assert!(
        stderr.contains("installed: 24.1.0, 22.15.1"),
        "got: {stderr}"
    );
    assert!(
        stderr.contains("policy: offline=true fallback=strict"),
        "got: {stderr}"
    );
    assert!(
        stderr.contains("hint: run `nbox install 22.14.0` on host or set NBOX_FALLBACK=minor"),
        "got: {stderr}"
    );
}
