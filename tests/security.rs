//! Security and hardening tests covering archive attacks, checksum tampering, path traversal,
//! privilege bit stripping, shell escaping, and `PATH` safety.

mod common;

use std::collections::HashMap;
use std::ffi::OsString;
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
use nbox::install::{
    InstallConfig, InstallError, TargetPlatform, fetch_index, install_spec, parse_shasums256,
};
use nbox::resolve::{OfflineMode, VersionSpec};
use nbox::shim::prepend_path;
use nbox::store::Store;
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
                        let Some(raw_req) = buf.get(..n) else {
                            continue;
                        };
                        let req = String::from_utf8_lossy(raw_req);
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

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn index_json() -> Vec<u8> {
    br#"[{ "version": "v22.15.1", "lts": "Jod" }]"#.to_vec()
}

fn append_regular<W: Write>(tar: &mut Builder<W>, path: &str, content: &[u8], mode: u32) {
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_size(content.len() as u64);
    header.set_mode(mode);
    header.set_cksum();
    tar.append_data(&mut header, path, content).unwrap();
}

fn append_raw_path_entry<W: Write>(
    tar: &mut Builder<W>,
    entry_type: EntryType,
    raw_name: &str,
    link_name: Option<&str>,
    content: &[u8],
    mode: u32,
) {
    let mut header = Header::new_gnu();
    header.set_entry_type(entry_type);
    header.set_size(content.len() as u64);
    header.set_mode(mode);
    let mut name_buf = [0_u8; 100];
    name_buf
        .get_mut(..raw_name.len())
        .unwrap()
        .copy_from_slice(raw_name.as_bytes());
    header.as_gnu_mut().unwrap().name = name_buf;
    if let Some(link) = link_name {
        let mut link_buf = [0_u8; 100];
        link_buf
            .get_mut(..link.len())
            .unwrap()
            .copy_from_slice(link.as_bytes());
        header.as_gnu_mut().unwrap().linkname = link_buf;
    }
    header.set_cksum();
    tar.append(&header, content).unwrap();
}

fn make_tarball<F>(build: F) -> Vec<u8>
where
    F: FnOnce(&mut Builder<&mut GzEncoder<Vec<u8>>>, &str),
{
    let platform = TargetPlatform::current().unwrap();
    let top = format!("node-v22.15.1-{}-{}", platform.os, platform.arch);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut tar = Builder::new(&mut enc);
        build(&mut tar, &top);
        tar.finish().unwrap();
    }
    enc.finish().unwrap()
}

fn serve_tarball(tarball: Vec<u8>, shasums_override: Option<String>) -> MockServer {
    let platform = TargetPlatform::current().unwrap();
    let name = format!("node-v22.15.1-{}-{}.tar.gz", platform.os, platform.arch);
    let shasums = shasums_override.unwrap_or_else(|| format!("{}  {name}\n", sha256_hex(&tarball)));
    let mut routes = HashMap::new();
    routes.insert(
        "/index.json".to_owned(),
        (200, "application/json".to_owned(), index_json()),
    );
    routes.insert(
        format!("/v22.15.1/{name}"),
        (200, "application/gzip".to_owned(), tarball),
    );
    routes.insert(
        "/v22.15.1/SHASUMS256.txt".to_owned(),
        (200, "text/plain".to_owned(), shasums.into_bytes()),
    );
    MockServer::start(routes)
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

fn expect_unsafe_tarball(label: &str, tarball: Vec<u8>) {
    let platform = TargetPlatform::current().unwrap();
    let server = serve_tarball(tarball, None);
    let tmp = TempDir::new().unwrap();
    let store = Store::new(tmp.path().to_path_buf());
    let config = InstallConfig::new(&server.base_url, platform, OfflineMode::Online);

    let err = install_spec(&store, &VersionSpec::parse("22.15.1").unwrap(), &config).unwrap_err();
    assert!(
        matches!(err, InstallError::UnsafeArchiveEntry { .. }),
        "{label}: expected UnsafeArchiveEntry, got {err}"
    );
    assert_eq!(store.installed_versions().unwrap(), Vec::new(), "{label}");
    assert_no_tmp_entries(&store);
}

#[test]
fn rejects_symlink_chain_and_ancestor_symlink_zip_slip() {
    let write_through_link = make_tarball(|tar, top| {
        append_regular(tar, &format!("{top}/bin/node"), b"#!/bin/sh\n", 0o755);
        append_raw_path_entry(
            tar,
            EntryType::Symlink,
            &format!("{top}/a/b"),
            Some(".."),
            &[],
            0o777,
        );
        append_regular(tar, &format!("{top}/a/b/pwned.txt"), b"evil", 0o644);
    });
    expect_unsafe_tarball("write_through_ancestor_symlink", write_through_link);

    let symlink_chain = make_tarball(|tar, top| {
        append_regular(tar, &format!("{top}/bin/node"), b"#!/bin/sh\n", 0o755);
        append_raw_path_entry(
            tar,
            EntryType::Symlink,
            &format!("{top}/a/b/c/link1"),
            Some("../../.."),
            &[],
            0o777,
        );
        append_raw_path_entry(
            tar,
            EntryType::Symlink,
            &format!("{top}/a/b/c/link1/link2"),
            Some(".."),
            &[],
            0o777,
        );
    });
    expect_unsafe_tarball("symlink_chain", symlink_chain);

    let overwrite_symlink = make_tarball(|tar, top| {
        append_raw_path_entry(
            tar,
            EntryType::Symlink,
            &format!("{top}/bin/node"),
            Some("other"),
            &[],
            0o777,
        );
        append_regular(tar, &format!("{top}/bin/node"), b"evil", 0o755);
    });
    expect_unsafe_tarball("overwrite_symlink_with_regular", overwrite_symlink);
}

#[test]
fn rejects_absolute_paths_empty_symlink_hardlink_attacks_and_fifo() {
    let abs_entry = make_tarball(|tar, _top| {
        append_raw_path_entry(
            tar,
            EntryType::Regular,
            "/tmp/nbox-abs-evil",
            None,
            b"evil",
            0o644,
        );
    });
    expect_unsafe_tarball("absolute_regular_path", abs_entry);

    let abs_symlink = make_tarball(|tar, top| {
        append_raw_path_entry(
            tar,
            EntryType::Symlink,
            &format!("{top}/bin/evil"),
            Some("/etc/passwd"),
            &[],
            0o777,
        );
    });
    expect_unsafe_tarball("absolute_symlink", abs_symlink);

    let empty_symlink = make_tarball(|tar, top| {
        append_raw_path_entry(
            tar,
            EntryType::Symlink,
            &format!("{top}/bin/empty"),
            Some(""),
            &[],
            0o777,
        );
    });
    expect_unsafe_tarball("empty_symlink", empty_symlink);

    let hardlink_escape = make_tarball(|tar, top| {
        append_raw_path_entry(
            tar,
            EntryType::Link,
            &format!("{top}/bin/hl"),
            Some("../outside"),
            &[],
            0o644,
        );
    });
    expect_unsafe_tarball("hardlink_escape", hardlink_escape);

    let hardlink_to_root = make_tarball(|tar, top| {
        append_raw_path_entry(
            tar,
            EntryType::Link,
            &format!("{top}/bin/hl"),
            Some(top),
            &[],
            0o644,
        );
    });
    expect_unsafe_tarball("hardlink_to_root", hardlink_to_root);

    let hardlink_to_symlink = make_tarball(|tar, top| {
        append_regular(tar, &format!("{top}/bin/node"), b"#!/bin/sh\n", 0o755);
        append_raw_path_entry(
            tar,
            EntryType::Symlink,
            &format!("{top}/bin/sym"),
            Some("node"),
            &[],
            0o777,
        );
        append_raw_path_entry(
            tar,
            EntryType::Link,
            &format!("{top}/bin/hl"),
            Some(&format!("{top}/bin/sym")),
            &[],
            0o644,
        );
    });
    expect_unsafe_tarball("hardlink_to_symlink", hardlink_to_symlink);

    let fifo_entry = make_tarball(|tar, top| {
        append_raw_path_entry(
            tar,
            EntryType::Fifo,
            &format!("{top}/bin/pipe"),
            None,
            &[],
            0o644,
        );
    });
    expect_unsafe_tarball("fifo_entry", fifo_entry);
}

#[test]
fn strips_setuid_setgid_and_sticky_bits_on_extracted_files() {
    let platform = TargetPlatform::current().unwrap();
    let tarball = make_tarball(|tar, top| {
        append_regular(
            tar,
            &format!("{top}/bin/node"),
            b"#!/bin/sh\necho ok\n",
            0o4755,
        );
        append_regular(tar, &format!("{top}/bin/sgid"), b"x", 0o2755);
        append_regular(tar, &format!("{top}/bin/sticky"), b"x", 0o1755);
    });
    let server = serve_tarball(tarball, None);
    let tmp = TempDir::new().unwrap();
    let store = Store::new(tmp.path().to_path_buf());
    let config = InstallConfig::new(&server.base_url, platform, OfflineMode::Online);

    let outcome = install_spec(&store, &VersionSpec::parse("22.15.1").unwrap(), &config).unwrap();
    let vbin = store.version_bin_dir(outcome.version());

    for file in ["node", "sgid", "sticky"] {
        let mode = fs::symlink_metadata(vbin.join(file))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o7000,
            0,
            "{file} retained special mode bits: {mode:o}"
        );
        assert_eq!(
            mode & 0o777,
            0o755,
            "{file} lost base permissions: {mode:o}"
        );
    }
}

#[test]
fn shasums256_fails_closed_on_conflicting_duplicate_entries() {
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    let target = "node-v22.15.1-darwin-arm64.tar.gz";

    let matching = format!("{a}  {target}\n{}  *{target}\n", a.to_ascii_uppercase());
    assert_eq!(parse_shasums256(&matching, target), Some(a.clone()));

    let conflicting = format!("{a}  {target}\n{b}  {target}\n");
    assert_eq!(parse_shasums256(&conflicting, target), None);

    let platform = TargetPlatform::current().unwrap();
    let tarball = make_tarball(|tar, top| {
        append_regular(tar, &format!("{top}/bin/node"), b"#!/bin/sh\n", 0o755);
    });
    let filename = format!("node-v22.15.1-{}-{}.tar.gz", platform.os, platform.arch);
    let bad_shasums = format!(
        "{}  {filename}\n{}  {filename}\n",
        sha256_hex(&tarball),
        "f".repeat(64)
    );
    let server = serve_tarball(tarball, Some(bad_shasums));
    let tmp = TempDir::new().unwrap();
    let store = Store::new(tmp.path().to_path_buf());
    let config = InstallConfig::new(&server.base_url, platform, OfflineMode::Online);

    let err = install_spec(&store, &VersionSpec::parse("22.15.1").unwrap(), &config).unwrap_err();
    assert!(matches!(err, InstallError::ChecksumMissing { .. }));
    assert_no_tmp_entries(&store);
}

#[test]
fn fetch_index_ignores_non_canonical_and_traversal_versions() {
    let hostile_index = br#"[
  { "version": "v22.15.1", "lts": "Jod" },
  { "version": "v22.15.1+evil", "lts": false },
  { "version": "v22.15.1-rc.1", "lts": false },
  { "version": "../22.15.1", "lts": false },
  { "version": "v022.15.1", "lts": false }
]"#
    .to_vec();

    let mut routes = HashMap::new();
    routes.insert(
        "/index.json".to_owned(),
        (200, "application/json".to_owned(), hostile_index),
    );
    let server = MockServer::start(routes);
    let platform = TargetPlatform::current().unwrap();
    let config = InstallConfig::new(&server.base_url, platform, OfflineMode::Online);

    let releases = fetch_index(&config).unwrap();
    assert_eq!(releases.len(), 1);
    assert_eq!(releases.first().unwrap().version.to_string(), "22.15.1");
}

#[test]
fn cli_rm_and_default_reject_path_traversal_arguments() {
    let home = TempDir::new().unwrap();
    let init = common::run_output(
        Command::new(NBOX_BIN)
            .arg("init")
            .env("NBOX_HOME", home.path()),
    );
    assert!(init.status.success());

    let nbox = home.path().join("bin/nbox");
    for bad in [
        "../bin",
        "../../etc",
        "..",
        ".",
        "",
        "22.15.1/../../bin",
        "22.15",
    ] {
        let rm_out = common::run_output(
            Command::new(&nbox)
                .args(["rm", bad])
                .env("NBOX_HOME", home.path()),
        );
        assert_eq!(rm_out.status.code(), Some(1), "rm accepted {bad:?}");
        assert!(
            home.path().join("bin/nbox").is_file(),
            "bin removed by {bad:?}"
        );

        let def_out = common::run_output(
            Command::new(&nbox)
                .args(["default", bad])
                .env("NBOX_HOME", home.path()),
        );
        assert_eq!(def_out.status.code(), Some(1), "default accepted {bad:?}");
        assert!(
            !home.path().join("default").exists(),
            "default written for {bad:?}"
        );
    }
}

#[test]
fn init_escapes_shell_metacharacters_and_shims_work_with_spaces_and_dollars() {
    let base = TempDir::new().unwrap();
    let tricky_home = base.path().join("my $nbox dir");
    let init = common::run_output(
        Command::new(NBOX_BIN)
            .args(["init", "--shell", "bash"])
            .env("NBOX_HOME", &tricky_home),
    );
    assert!(init.status.success());

    let export_line = String::from_utf8_lossy(&init.stdout).trim().to_owned();
    assert!(
        export_line.contains("my \\$nbox dir/shims"),
        "expected escaped $nbox, got: {export_line}"
    );

    let vbin = tricky_home.join("versions/22.15.1/bin");
    fs::create_dir_all(&vbin).unwrap();
    let node = vbin.join("node");
    fs::write(&node, "#!/bin/sh\nprintf 'ok:%s\\n' \"$1\"\n").unwrap();
    fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(tricky_home.join("default"), "22.15.1\n").unwrap();

    let out = common::run_output(
        Command::new(tricky_home.join("shims/node"))
            .arg("hello world")
            .env("NBOX_HOME", &tricky_home),
    );
    assert!(
        out.status.success(),
        "shim failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ok:hello world\n");
}

#[test]
fn prepend_path_never_emits_trailing_colon_and_deduplicates_head() {
    let bin = Path::new("/opt/nbox/versions/22.15.1/bin");
    let from_none = prepend_path(bin, None).unwrap();
    assert_eq!(from_none, OsString::from("/opt/nbox/versions/22.15.1/bin"));

    let empty = OsString::new();
    let from_empty = prepend_path(bin, Some(&empty)).unwrap();
    assert_eq!(from_empty, OsString::from("/opt/nbox/versions/22.15.1/bin"));

    let already_first = OsString::from("/opt/nbox/versions/22.15.1/bin:/usr/bin:/bin");
    let deduped = prepend_path(bin, Some(&already_first)).unwrap();
    assert_eq!(deduped, already_first);
}

#[test]
fn rejects_non_http_dist_url_schemes() {
    let platform = TargetPlatform::current().unwrap();
    let tmp = TempDir::new().unwrap();
    let store = Store::new(tmp.path().to_path_buf());
    for bad_url in ["file:///etc/passwd", "ftp://example.com/dist", "gopher://x"] {
        let config = InstallConfig::new(bad_url, platform, OfflineMode::Online);
        let idx_err = fetch_index(&config).unwrap_err();
        assert!(
            matches!(idx_err, InstallError::Http { .. }),
            "{bad_url}: expected Http error, got {idx_err}"
        );
        let inst_err =
            install_spec(&store, &VersionSpec::parse("22.15.1").unwrap(), &config).unwrap_err();
        assert!(
            matches!(inst_err, InstallError::Http { .. }),
            "{bad_url}: expected Http error, got {inst_err}"
        );
    }
}
