//! End-to-end CLI tests covering `init`, `install`, `ls`, `default`, `which`, `exec`, `rm`, and `doctor`.

mod common;

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use nbox::install::TargetPlatform;
use sha2::{Digest, Sha256};
use tar::{Builder, EntryType, Header};
use tempfile::TempDir;

const NBOX_BIN: &str = env!("CARGO_BIN_EXE_nbox");

struct MockServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(routes: HashMap<String, (u16, String, Vec<u8>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0_u8; 4096];
                        let Ok(n) = stream.read(&mut buf) else {
                            continue;
                        };
                        if n == 0 {
                            continue;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let (status, content_type, body) =
                            routes.get(path).cloned().unwrap_or_else(|| {
                                (404, "text/plain".to_owned(), b"not found".to_vec())
                            });
                        let reason = match status {
                            200 => "OK",
                            404 => "Not Found",
                            _ => "Error",
                        };
                        let header = format!(
                            "HTTP/1.1 {status} {reason}\r\n\
                             Content-Type: {content_type}\r\n\
                             Content-Length: {}\r\n\
                             Connection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn build_stub_tarball(version: &str, platform: TargetPlatform) -> Vec<u8> {
    let top = format!("node-v{version}-{}-{}", platform.os, platform.arch);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut tar = Builder::new(&mut enc);
        for (rel, body) in [
            (
                "bin/node",
                format!("#!/bin/sh\nprintf 'node:{version}:%s\\n' \"$*\"\n"),
            ),
            ("bin/npm", format!("#!/bin/sh\nprintf 'npm:{version}\\n'\n")),
            ("bin/npx", format!("#!/bin/sh\nprintf 'npx:{version}\\n'\n")),
        ] {
            let bytes = body.into_bytes();
            let mut header = Header::new_gnu();
            header.set_entry_type(EntryType::Regular);
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, format!("{top}/{rel}"), bytes.as_slice())
                .unwrap();
        }
        tar.finish().unwrap();
    }
    enc.finish().unwrap()
}

fn write_exec_stub(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn mock_dist_server() -> MockServer {
    let platform = TargetPlatform::current().unwrap();
    let index = br#"[
  { "version": "v24.1.0", "lts": false },
  { "version": "v22.15.1", "lts": "Jod" },
  { "version": "v20.18.2", "lts": "Iron" }
]"#
    .to_vec();

    let mut routes = HashMap::new();
    routes.insert(
        "/index.json".to_owned(),
        (200, "application/json".to_owned(), index),
    );
    for ver in ["22.15.1", "24.1.0"] {
        let tarball = build_stub_tarball(ver, platform);
        let name = format!("node-v{ver}-{}-{}.tar.gz", platform.os, platform.arch);
        let shasums = format!("{}  {name}\n", hex::encode(Sha256::digest(&tarball)));
        routes.insert(
            format!("/v{ver}/{name}"),
            (200, "application/gzip".to_owned(), tarball),
        );
        routes.insert(
            format!("/v{ver}/SHASUMS256.txt"),
            (200, "text/plain".to_owned(), shasums.into_bytes()),
        );
    }
    MockServer::start(routes)
}

#[test]
fn init_which_and_doctor_end_to_end() {
    let home = TempDir::new().unwrap();
    let proj = TempDir::new().unwrap();
    let shims = home.path().join("shims");

    // `nbox init --shell fish`
    let fish_init = common::run_output(
        Command::new(NBOX_BIN)
            .args(["init", "--shell", "fish"])
            .env("NBOX_HOME", home.path()),
    );
    assert!(fish_init.status.success());
    assert_eq!(
        String::from_utf8_lossy(&fish_init.stdout).trim(),
        format!("set -gx PATH \"{}\" $PATH", shims.display())
    );

    // `nbox init --shell zsh` is idempotent.
    let zsh_init = common::run_output(
        Command::new(NBOX_BIN)
            .args(["init", "--shell", "zsh"])
            .env("NBOX_HOME", home.path()),
    );
    assert!(zsh_init.status.success());
    assert_eq!(
        String::from_utf8_lossy(&zsh_init.stdout).trim(),
        format!("export PATH=\"{}:$PATH\"", shims.display())
    );

    assert!(home.path().join("bin/nbox").is_file());
    for tool in ["node", "npm", "npx"] {
        assert_eq!(
            fs::read_link(shims.join(tool)).unwrap(),
            Path::new("../bin/nbox")
        );
    }

    // Install a stub version manually for offline doctor + which check.
    let vbin = home.path().join("versions/22.15.1/bin");
    fs::create_dir_all(&vbin).unwrap();
    write_exec_stub(&vbin.join("node"), "#!/bin/sh\necho 22.15.1\n");
    fs::write(home.path().join("default"), "22.15.1\n").unwrap();

    // `nbox which`
    let which_out = common::run_output(
        Command::new(home.path().join("bin/nbox"))
            .arg("which")
            .current_dir(proj.path())
            .env("NBOX_HOME", home.path())
            .env_remove("NBOX_VERSION"),
    );
    assert!(which_out.status.success());
    let which_stdout = String::from_utf8_lossy(&which_out.stdout);
    assert!(
        which_stdout.contains("version: 22.15.1"),
        "got: {which_stdout}"
    );
    assert!(
        which_stdout.contains(&format!(
            "source: {}",
            home.path().join("default").display()
        )),
        "got: {which_stdout}"
    );

    // `nbox doctor` passes when shims precede competing node.
    let fake_sys = TempDir::new().unwrap();
    write_exec_stub(&fake_sys.path().join("node"), "#!/bin/sh\necho system\n");
    let good_path = format!(
        "{}:{}:/usr/bin:/bin",
        shims.display(),
        fake_sys.path().display()
    );

    let doc_ok = common::run_output(
        Command::new(home.path().join("bin/nbox"))
            .arg("doctor")
            .env("NBOX_HOME", home.path())
            .env("PATH", &good_path),
    );
    assert!(
        doc_ok.status.success(),
        "doctor failed unexpectedly:\n{}",
        String::from_utf8_lossy(&doc_ok.stdout)
    );
    let doc_ok_stdout = String::from_utf8_lossy(&doc_ok.stdout);
    assert!(
        doc_ok_stdout.contains("OK   subshell_command_v:"),
        "got: {doc_ok_stdout}"
    );
    assert!(doc_ok_stdout.contains("status: ok"), "got: {doc_ok_stdout}");

    // `nbox doctor` fails when competing node precedes shims.
    let bad_path = format!(
        "{}:{}:/usr/bin:/bin",
        fake_sys.path().display(),
        shims.display()
    );
    let doc_bad = common::run_output(
        Command::new(home.path().join("bin/nbox"))
            .arg("doctor")
            .env("NBOX_HOME", home.path())
            .env("PATH", &bad_path),
    );
    assert_eq!(doc_bad.status.code(), Some(1));
    let doc_bad_stdout = String::from_utf8_lossy(&doc_bad.stdout);
    assert!(
        doc_bad_stdout.contains("FAIL path_precedence:"),
        "got: {doc_bad_stdout}"
    );
    assert!(
        doc_bad_stdout.contains("FAIL subshell_command_v:"),
        "got: {doc_bad_stdout}"
    );
}

fn run_nbox(bin: &Path, home: &Path, dist_url: &str, args: &[&str]) -> std::process::Output {
    common::run_output(
        Command::new(bin)
            .args(args)
            .env("NBOX_HOME", home)
            .env("NBOX_DIST_URL", dist_url)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env_remove("NBOX_OFFLINE"),
    )
}

#[test]
fn install_ls_default_exec_rm_workflow() {
    let server = mock_dist_server();
    let home = TempDir::new().unwrap();
    let proj = TempDir::new().unwrap();

    let init = common::run_output(
        Command::new(NBOX_BIN)
            .arg("init")
            .env("NBOX_HOME", home.path()),
    );
    assert!(init.status.success());

    let nbox = home.path().join("bin/nbox");

    // `nbox ls --remote --lts`
    let remote_lts = run_nbox(
        &nbox,
        home.path(),
        &server.base_url,
        &["ls", "--remote", "--lts"],
    );
    assert!(remote_lts.status.success());
    let remote_out = String::from_utf8_lossy(&remote_lts.stdout);
    assert!(
        remote_out.contains("22.15.1 (LTS: Jod)"),
        "got: {remote_out}"
    );
    assert!(
        remote_out.contains("20.18.2 (LTS: Iron)"),
        "got: {remote_out}"
    );
    assert!(!remote_out.contains("24.1.0"), "got: {remote_out}");

    // `nbox install` with omitted SPEC reads `.node-version` in cwd.
    fs::write(proj.path().join(".node-version"), "22.15.1\n").unwrap();
    let install_from_file = common::run_output(
        Command::new(&nbox)
            .arg("install")
            .current_dir(proj.path())
            .env("NBOX_HOME", home.path())
            .env("NBOX_DIST_URL", &server.base_url)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env_remove("NBOX_OFFLINE"),
    );
    assert!(
        install_from_file.status.success(),
        "install from .node-version failed: {}",
        String::from_utf8_lossy(&install_from_file.stderr)
    );
    assert!(home.path().join("versions/22.15.1/bin/node").is_file());
    fs::remove_file(proj.path().join(".node-version")).unwrap();

    // `nbox install 24`
    let out = run_nbox(&nbox, home.path(), &server.base_url, &["install", "24"]);
    assert!(
        out.status.success(),
        "install 24 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // `nbox default 22.15.1`
    let def_set = run_nbox(
        &nbox,
        home.path(),
        &server.base_url,
        &["default", "22.15.1"],
    );
    assert!(def_set.status.success());

    // `nbox ls` marks active and default.
    let ls_out = common::run_output(
        Command::new(&nbox)
            .arg("ls")
            .current_dir(proj.path())
            .env("NBOX_HOME", home.path())
            .env_remove("NBOX_VERSION"),
    );
    assert!(ls_out.status.success());
    let ls_stdout = String::from_utf8_lossy(&ls_out.stdout);
    assert!(ls_stdout.contains("24.1.0"), "got: {ls_stdout}");
    assert!(
        ls_stdout.contains("22.15.1 (active, default)"),
        "got: {ls_stdout}"
    );

    // `nbox exec 24 -- node --hello` runs 24.1.0 without mutating default.
    let exec_out = common::run_output(
        Command::new(&nbox)
            .args(["exec", "24", "--", "node", "--hello"])
            .current_dir(proj.path())
            .env("NBOX_HOME", home.path()),
    );
    assert!(exec_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&exec_out.stdout),
        "node:24.1.0:--hello\n"
    );

    let def_get = run_nbox(&nbox, home.path(), &server.base_url, &["default"]);
    assert_eq!(String::from_utf8_lossy(&def_get.stdout).trim(), "22.15.1");

    // `nbox rm 24.1.0`
    let rm_out = run_nbox(&nbox, home.path(), &server.base_url, &["rm", "24.1.0"]);
    assert!(rm_out.status.success());
    assert!(!home.path().join("versions/24.1.0").exists());

    // `nbox install 22.15.1` with NBOX_OFFLINE=1 fails.
    let offline_out = common::run_output(
        Command::new(&nbox)
            .args(["install", "22.15.1"])
            .env("NBOX_HOME", home.path())
            .env("NBOX_DIST_URL", &server.base_url)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("NBOX_OFFLINE", "1"),
    );
    assert_eq!(offline_out.status.code(), Some(1));
    let offline_err = String::from_utf8_lossy(&offline_out.stderr);
    assert!(offline_err.contains("NBOX_OFFLINE=1"), "got: {offline_err}");
}

#[test]
fn auto_install_shim_opt_in_and_offline_override() {
    let server = mock_dist_server();
    let home = TempDir::new().unwrap();
    let proj = TempDir::new().unwrap();

    let init = common::run_output(
        Command::new(NBOX_BIN)
            .arg("init")
            .env("NBOX_HOME", home.path()),
    );
    assert!(init.status.success());

    let node_shim = home.path().join("shims/node");

    // NBOX_AUTO_INSTALL=1 with NBOX_OFFLINE=1 MUST NOT download or install.
    let blocked = common::run_output(
        Command::new(&node_shim)
            .arg("--test")
            .current_dir(proj.path())
            .env("NBOX_HOME", home.path())
            .env("NBOX_DIST_URL", &server.base_url)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("NBOX_VERSION", "24.1.0")
            .env("NBOX_AUTO_INSTALL", "1")
            .env("NBOX_OFFLINE", "1"),
    );
    assert_eq!(blocked.status.code(), Some(127));
    assert!(!home.path().join("versions/24.1.0").exists());

    // NBOX_AUTO_INSTALL=1 when online downloads and executes the missing version.
    let installed = common::run_output(
        Command::new(&node_shim)
            .arg("--auto")
            .current_dir(proj.path())
            .env("NBOX_HOME", home.path())
            .env("NBOX_DIST_URL", &server.base_url)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("NBOX_VERSION", "24.1.0")
            .env("NBOX_AUTO_INSTALL", "1")
            .env_remove("NBOX_OFFLINE"),
    );
    assert!(
        installed.status.success(),
        "auto install failed: {}",
        String::from_utf8_lossy(&installed.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&installed.stdout),
        "node:24.1.0:--auto\n"
    );
    assert!(home.path().join("versions/24.1.0/bin/node").is_file());
}

#[test]
fn auto_default_remote_installed_marker_and_partial_default() {
    let server = mock_dist_server();
    let home = TempDir::new().unwrap();

    let init = common::run_output(
        Command::new(NBOX_BIN)
            .arg("init")
            .env("NBOX_HOME", home.path()),
    );
    assert!(init.status.success());

    let nbox = home.path().join("bin/nbox");

    // First install auto-sets default.
    let first = run_nbox(
        &nbox,
        home.path(),
        &server.base_url,
        &["install", "22.15.1"],
    );
    assert!(first.status.success());
    assert!(
        String::from_utf8_lossy(&first.stdout).contains("set as default"),
        "got: {}",
        String::from_utf8_lossy(&first.stdout)
    );
    assert_eq!(
        fs::read_to_string(home.path().join("default"))
            .unwrap()
            .trim(),
        "22.15.1"
    );

    // Second install must NOT overwrite existing default.
    let second = run_nbox(&nbox, home.path(), &server.base_url, &["install", "24"]);
    assert!(second.status.success());
    assert_eq!(
        fs::read_to_string(home.path().join("default"))
            .unwrap()
            .trim(),
        "22.15.1"
    );

    // `nbox ls --remote` marks locally installed releases with `[installed]`.
    let remote = run_nbox(&nbox, home.path(), &server.base_url, &["ls", "--remote"]);
    let remote_out = String::from_utf8_lossy(&remote.stdout);
    assert!(
        remote_out.contains("22.15.1 (LTS: Jod) [installed]"),
        "got: {remote_out}"
    );
    assert!(
        remote_out.contains("24.1.0 [installed]"),
        "got: {remote_out}"
    );
    assert!(
        remote_out.contains("20.18.2 (LTS: Iron)\n"),
        "got: {remote_out}"
    );

    // `nbox default 24` resolves partial spec to canonical installed version.
    let def_24 = run_nbox(&nbox, home.path(), &server.base_url, &["default", "24"]);
    assert!(def_24.status.success());
    assert_eq!(
        fs::read_to_string(home.path().join("default"))
            .unwrap()
            .trim(),
        "24.1.0"
    );

    // `nbox default` rejects partial spec with no matching installed version.
    let def_missing = run_nbox(&nbox, home.path(), &server.base_url, &["default", "22.14"]);
    assert_eq!(def_missing.status.code(), Some(1));
}
