//! Integration tests for atomic tarball installation, SHA-256 verification, and offline guards.

mod common;

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use nbox::install::{InstallConfig, InstallError, InstallOutcome, TargetPlatform, install_spec};
use nbox::resolve::{OfflineMode, VersionSpec};
use nbox::store::Store;
use sha2::{Digest, Sha256};
use tar::{Builder, EntryType, Header};
use tempfile::TempDir;

struct MockServer {
    base_url: String,
    request_count: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(routes: HashMap<String, (u16, String, Vec<u8>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let request_count = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let count_clone = Arc::clone(&request_count);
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
                        count_clone.fetch_add(1, Ordering::Relaxed);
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
            request_count,
            stop,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> usize {
        self.request_count.load(Ordering::Relaxed)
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

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn build_node_tarball(version: &str, platform: TargetPlatform) -> Vec<u8> {
    let top = format!("node-v{version}-{}-{}", platform.os, platform.arch);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut tar = Builder::new(&mut enc);

        append_file(
            &mut tar,
            &format!("{top}/bin/node"),
            format!("#!/bin/sh\nprintf 'installed:{version}:%s\\n' \"$*\"\n").as_bytes(),
            0o755,
        );
        append_file(
            &mut tar,
            &format!("{top}/bin/npm"),
            format!("#!/bin/sh\nprintf 'npm:{version}\\n'\n").as_bytes(),
            0o755,
        );
        append_file(
            &mut tar,
            &format!("{top}/lib/node_modules/npm/bin/npx-cli.js"),
            format!("#!/bin/sh\nprintf 'npx:{version}\\n'\n").as_bytes(),
            0o755,
        );
        append_symlink(
            &mut tar,
            &format!("{top}/bin/npx"),
            "../lib/node_modules/npm/bin/npx-cli.js",
        );

        tar.finish().unwrap();
    }
    enc.finish().unwrap()
}

fn build_traversal_tarball(version: &str, platform: TargetPlatform) -> Vec<u8> {
    let top = format!("node-v{version}-{}-{}", platform.os, platform.arch);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut tar = Builder::new(&mut enc);
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_size(4);
        header.set_mode(0o644);
        // Set raw path containing `..` directly in the GNU header.
        let mut path_buf = [0_u8; 100];
        let raw_name = format!("{top}/../escaped.txt");
        path_buf[..raw_name.len()].copy_from_slice(raw_name.as_bytes());
        header.as_gnu_mut().unwrap().name = path_buf;
        header.set_cksum();
        tar.append(&header, &b"evil"[..]).unwrap();
        tar.finish().unwrap();
    }
    enc.finish().unwrap()
}

fn build_escaping_symlink_tarball(version: &str, platform: TargetPlatform) -> Vec<u8> {
    let top = format!("node-v{version}-{}-{}", platform.os, platform.arch);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut tar = Builder::new(&mut enc);
        append_file(
            &mut tar,
            &format!("{top}/bin/node"),
            b"#!/bin/sh\necho ok\n",
            0o755,
        );
        append_symlink(&mut tar, &format!("{top}/bin/evil"), "../../etc/passwd");
        tar.finish().unwrap();
    }
    enc.finish().unwrap()
}

fn append_file<W: Write>(tar: &mut Builder<W>, path: &str, content: &[u8], mode: u32) {
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_size(content.len() as u64);
    header.set_mode(mode);
    header.set_cksum();
    tar.append_data(&mut header, path, content).unwrap();
}

fn append_symlink<W: Write>(tar: &mut Builder<W>, path: &str, target: &str) {
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    header.set_link_name(target).unwrap();
    header.set_cksum();
    tar.append_data(&mut header, path, std::io::empty())
        .unwrap();
}

fn assert_no_tmp_entries(store: &Store) {
    if !store.versions_dir().exists() {
        return;
    }
    for entry in fs::read_dir(store.versions_dir()).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".tmp-"), "leftover temp entry: {name}");
    }
}

fn sample_index_json() -> Vec<u8> {
    br#"[
  { "version": "v24.1.0", "lts": false },
  { "version": "v22.15.1", "lts": "Jod" },
  { "version": "v22.14.0", "lts": "Jod" },
  { "version": "v20.18.2", "lts": "Iron" }
]"#
    .to_vec()
}

#[test]
fn valid_install_verifies_checksum_extracts_atomically_and_updates_lts_cache() {
    let platform = TargetPlatform::current().unwrap();
    let tarball = build_node_tarball("22.15.1", platform);
    let tarball_name = format!("node-v22.15.1-{}-{}.tar.gz", platform.os, platform.arch);
    let shasums = format!("{}  {tarball_name}\n", sha256_hex(&tarball));

    let mut routes = HashMap::new();
    routes.insert(
        "/index.json".to_owned(),
        (200, "application/json".to_owned(), sample_index_json()),
    );
    routes.insert(
        format!("/v22.15.1/{tarball_name}"),
        (200, "application/gzip".to_owned(), tarball),
    );
    routes.insert(
        "/v22.15.1/SHASUMS256.txt".to_owned(),
        (200, "text/plain".to_owned(), shasums.into_bytes()),
    );
    let server = MockServer::start(routes);

    let tmp = TempDir::new().unwrap();
    let store = Store::new(tmp.path().to_path_buf());
    let config = InstallConfig::new(&server.base_url, platform, OfflineMode::Online);

    // Install via `lts/*` which resolves to 22.15.1 (Jod), NOT 24.1.0.
    let spec = VersionSpec::parse("lts/*").unwrap();
    let outcome = install_spec(&store, &spec, &config).unwrap();
    assert_eq!(outcome.version().to_string(), "22.15.1");
    assert!(matches!(outcome, InstallOutcome::Installed(_)));
    assert_no_tmp_entries(&store);

    // Verify LTS cache was persisted.
    let cache = store.read_lts_cache().unwrap().unwrap();
    assert_eq!(cache.major_for_codename("jod"), Some(22));
    assert_eq!(cache.major_for_codename("iron"), Some(20));
    assert_eq!(cache.latest_lts_major(), Some(22));

    // Verify installed binary and symlink execute cleanly via the nbox shim.
    let bin_dir = store.bin_dir();
    let shims_dir = store.shims_dir();
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&shims_dir).unwrap();
    symlink(env!("CARGO_BIN_EXE_nbox"), store.nbox_bin()).unwrap();
    symlink("../bin/nbox", shims_dir.join("node")).unwrap();
    symlink("../bin/nbox", shims_dir.join("npx")).unwrap();

    let node_out = common::run_output(
        Command::new(shims_dir.join("node"))
            .arg("--check")
            .env("NBOX_HOME", tmp.path())
            .env("NBOX_VERSION", "lts/jod")
            .env("NBOX_OFFLINE", "1"),
    );
    assert!(node_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&node_out.stdout),
        "installed:22.15.1:--check\n"
    );

    let npx_out = common::run_output(
        Command::new(shims_dir.join("npx"))
            .env("NBOX_HOME", tmp.path())
            .env("NBOX_VERSION", "22.15.1")
            .env("NBOX_OFFLINE", "1"),
    );
    assert!(npx_out.status.success());
    assert_eq!(String::from_utf8_lossy(&npx_out.stdout), "npx:22.15.1\n");

    // Re-installing the same version is idempotent and does not re-download.
    let requests_before = server.requests();
    let second = install_spec(&store, &VersionSpec::parse("22.15.1").unwrap(), &config).unwrap();
    assert!(matches!(second, InstallOutcome::AlreadyInstalled(_)));
    assert_eq!(server.requests(), requests_before + 1); // only index.json
}

#[test]
fn checksum_mismatch_rejects_install_and_cleans_temp_files() {
    let platform = TargetPlatform::current().unwrap();
    let tarball = build_node_tarball("22.15.1", platform);
    let tarball_name = format!("node-v22.15.1-{}-{}.tar.gz", platform.os, platform.arch);
    let wrong_hash = "0".repeat(64);
    let shasums = format!("{wrong_hash}  {tarball_name}\n");

    let mut routes = HashMap::new();
    routes.insert(
        "/index.json".to_owned(),
        (200, "application/json".to_owned(), sample_index_json()),
    );
    routes.insert(
        format!("/v22.15.1/{tarball_name}"),
        (200, "application/gzip".to_owned(), tarball),
    );
    routes.insert(
        "/v22.15.1/SHASUMS256.txt".to_owned(),
        (200, "text/plain".to_owned(), shasums.into_bytes()),
    );
    let server = MockServer::start(routes);

    let tmp = TempDir::new().unwrap();
    let store = Store::new(tmp.path().to_path_buf());
    let config = InstallConfig::new(&server.base_url, platform, OfflineMode::Online);

    let err = install_spec(&store, &VersionSpec::parse("22.15.1").unwrap(), &config).unwrap_err();
    assert!(
        matches!(err, InstallError::ChecksumMismatch { .. }),
        "unexpected error: {err}"
    );
    assert_eq!(store.installed_versions().unwrap(), Vec::new());
    assert_no_tmp_entries(&store);
}

#[test]
fn rejects_path_traversal_and_escaping_symlinks_and_cleans_up() {
    let platform = TargetPlatform::current().unwrap();
    let tarball_name = format!("node-v22.15.1-{}-{}.tar.gz", platform.os, platform.arch);

    for bad_tarball in [
        build_traversal_tarball("22.15.1", platform),
        build_escaping_symlink_tarball("22.15.1", platform),
    ] {
        let shasums = format!("{}  {tarball_name}\n", sha256_hex(&bad_tarball));
        let mut routes = HashMap::new();
        routes.insert(
            "/index.json".to_owned(),
            (200, "application/json".to_owned(), sample_index_json()),
        );
        routes.insert(
            format!("/v22.15.1/{tarball_name}"),
            (200, "application/gzip".to_owned(), bad_tarball),
        );
        routes.insert(
            "/v22.15.1/SHASUMS256.txt".to_owned(),
            (200, "text/plain".to_owned(), shasums.into_bytes()),
        );
        let server = MockServer::start(routes);

        let tmp = TempDir::new().unwrap();
        let store = Store::new(tmp.path().to_path_buf());
        let config = InstallConfig::new(&server.base_url, platform, OfflineMode::Online);

        let err =
            install_spec(&store, &VersionSpec::parse("22.15.1").unwrap(), &config).unwrap_err();
        assert!(
            matches!(err, InstallError::UnsafeArchiveEntry { .. }),
            "unexpected error: {err}"
        );
        assert!(!store.versions_dir().join("escaped.txt").exists());
        assert_eq!(store.installed_versions().unwrap(), Vec::new());
        assert_no_tmp_entries(&store);
    }
}

#[test]
fn offline_mode_forbids_all_network_requests() {
    let platform = TargetPlatform::current().unwrap();
    let server = MockServer::start(HashMap::new());
    let tmp = TempDir::new().unwrap();
    let store = Store::new(tmp.path().to_path_buf());
    let config = InstallConfig::new(&server.base_url, platform, OfflineMode::Offline);

    let err = install_spec(&store, &VersionSpec::parse("22.15.1").unwrap(), &config).unwrap_err();
    assert!(matches!(err, InstallError::Offline));
    assert_eq!(server.requests(), 0);
}
