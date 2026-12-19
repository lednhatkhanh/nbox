//! Tests verifying AI coding agent compatibility, strict read-only sandbox operation,
//! parallel git worktrees, diagnostic contracts, encoding edge cases, and install races.

mod common;

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use nbox::install::{InstallConfig, InstallOutcome, TargetPlatform, install_spec};
use nbox::resolve::{FallbackPolicy, OfflineMode, ResolveEnv, VersionSpec, resolve_local};
use nbox::store::{Store, parse_canonical_version};
use sha2::{Digest, Sha256};
use tar::{Builder, EntryType, Header};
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
        let mode = meta.permissions().mode() & !0o222;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    } else {
        let mode = meta.permissions().mode() | 0o200;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
}

fn write_exec(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn setup_multi_version_home(versions: &[&str], default: Option<&str>) -> TempDir {
    let home = TempDir::new().unwrap();
    let bin = home.path().join("bin");
    let shims = home.path().join("shims");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&shims).unwrap();

    let nbox_bin = bin.join("nbox");
    symlink(env!("CARGO_BIN_EXE_nbox"), &nbox_bin).unwrap();

    for tool in ["node", "npm", "npx"] {
        symlink("../bin/nbox", shims.join(tool)).unwrap();
    }

    for ver in versions {
        let vbin = home.path().join("versions").join(ver).join("bin");
        fs::create_dir_all(&vbin).unwrap();
        write_exec(
            &vbin.join("node"),
            &format!(
                "#!/bin/sh\nprintf 'node:{ver}\\n'\nfor a in \"$@\"; do printf '[%s]\\n' \"$a\"; done\n"
            ),
        );
        write_exec(
            &vbin.join("npm"),
            &format!("#!/bin/sh\nprintf 'npm:{ver}\\n'\n"),
        );
        write_exec(
            &vbin.join("npx"),
            &format!("#!/bin/sh\nprintf 'npx:{ver}\\n'\n"),
        );
    }

    if let Some(def) = default {
        fs::write(home.path().join("default"), format!("{def}\n")).unwrap();
    }
    home
}

#[test]
fn all_read_only_commands_succeed_under_chmod_555() {
    let home = setup_multi_version_home(&["20.18.2", "22.15.1", "24.1.0"], Some("22.15.1"));
    let proj = TempDir::new().unwrap();
    let _ro = ReadOnlyGuard::lock(home.path());

    let nbox = home.path().join("bin/nbox");
    let shims = home.path().join("shims");
    let path_env = format!("{}:/usr/bin:/bin", shims.display());

    for (args, expected_substr) in [
        (vec!["which"], "version: 22.15.1"),
        (vec!["ls"], "22.15.1 (active, default)"),
        (vec!["default"], "22.15.1"),
        (vec!["doctor"], "read-only; valid for shims"),
        (vec!["exec", "24", "--", "node"], "node:24.1.0"),
    ] {
        let out = common::run_output(
            Command::new(&nbox)
                .args(&args)
                .current_dir(proj.path())
                .env("NBOX_HOME", home.path())
                .env("PATH", &path_env)
                .env("NBOX_OFFLINE", "1")
                .env_remove("NBOX_VERSION")
                .stdin(Stdio::null()),
        );
        assert!(
            out.status.success(),
            "nbox {args:?} failed under read-only home:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(expected_substr),
            "args={args:?}, stdout={stdout}"
        );
    }
}

#[test]
fn parallel_git_worktrees_resolve_distinct_versions_concurrently() {
    let home = setup_multi_version_home(&["20.18.2", "22.15.1", "24.1.0"], Some("20.18.2"));
    let worktrees_root = TempDir::new().unwrap();

    let mut worktrees = Vec::new();
    for i in 0..12 {
        let wt = worktrees_root.path().join(format!("wt-{i}"));
        let nested = wt.join("packages/service");
        fs::create_dir_all(&nested).unwrap();
        let expected = match i % 3 {
            0 => {
                fs::write(wt.join(".node-version"), "20.18.2\n").unwrap();
                "20.18.2"
            }
            1 => {
                fs::write(wt.join(".nvmrc"), "# worktree pin\nv22.15.1\n").unwrap();
                "22.15.1"
            }
            _ => {
                fs::write(
                    wt.join("package.json"),
                    r#"{ "engines": { "node": ">=24" } }"#,
                )
                .unwrap();
                "24.1.0"
            }
        };
        worktrees.push((nested, expected));
    }

    let _ro = ReadOnlyGuard::lock(home.path());
    let home_path = home.path().to_path_buf();

    thread::scope(|scope| {
        for (dir, expected) in &worktrees {
            let home_path = &home_path;
            scope.spawn(move || {
                let out = common::run_output(
                    Command::new(home_path.join("shims/node"))
                        .current_dir(dir)
                        .env("NBOX_HOME", home_path)
                        .env("NBOX_OFFLINE", "1")
                        .env_remove("NBOX_VERSION")
                        .stdin(Stdio::null()),
                );
                assert!(
                    out.status.success(),
                    "stderr={}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    format!("node:{expected}\n")
                );
            });
        }
    });
}

#[test]
fn shim_works_in_stripped_env_clear_and_preserves_hostile_args() {
    let home = setup_multi_version_home(&["22.15.1"], Some("22.15.1"));
    let proj = TempDir::new().unwrap();
    let _ro = ReadOnlyGuard::lock(home.path());

    let out = common::run_output(
        Command::new(home.path().join("shims/node"))
            .env_clear()
            .env("NBOX_HOME", home.path())
            .args(["--help", "--version", "-v", "--", "", "a b", "line1\nline2"])
            .current_dir(proj.path())
            .stdin(Stdio::null()),
    );

    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected = "node:22.15.1\n[--help]\n[--version]\n[-v]\n[--]\n[]\n[a b]\n[line1\nline2]\n";
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn non_tty_diagnostics_have_zero_ansi_and_correct_exit_codes() {
    let home = setup_multi_version_home(&["22.15.1"], None);
    let proj = TempDir::new().unwrap();
    let node_shim = home.path().join("shims/node");

    let no_ver = common::run_output(
        Command::new(&node_shim)
            .current_dir(proj.path())
            .env("NBOX_HOME", home.path())
            .env("NBOX_OFFLINE", "true")
            .env_remove("NBOX_VERSION")
            .stdin(Stdio::null()),
    );
    assert_eq!(no_ver.status.code(), Some(127));
    let s1 = String::from_utf8_lossy(&no_ver.stderr);
    assert!(!s1.contains('\x1b'));
    assert!(s1.contains("no node version configured"), "got: {s1}");
    assert!(
        s1.contains("policy: offline=true fallback=strict"),
        "got: {s1}"
    );

    fs::remove_file(home.path().join("versions/22.15.1/bin/npx")).unwrap();
    let missing_tool = common::run_output(
        Command::new(home.path().join("shims/npx"))
            .current_dir(proj.path())
            .env("NBOX_HOME", home.path())
            .env("NBOX_VERSION", "22.15.1")
            .stdin(Stdio::null()),
    );
    assert_eq!(missing_tool.status.code(), Some(127));
    let s2 = String::from_utf8_lossy(&missing_tool.stderr);
    assert!(!s2.contains('\x1b'));
    assert!(s2.contains("tool binary not found"), "got: {s2}");

    let bad_fb = common::run_output(
        Command::new(&node_shim)
            .current_dir(proj.path())
            .env("NBOX_HOME", home.path())
            .env("NBOX_FALLBACK", "yolo")
            .stdin(Stdio::null()),
    );
    assert_eq!(bad_fb.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&bad_fb.stderr).contains('\x1b'));

    fs::write(proj.path().join("package.json"), "{ invalid json").unwrap();
    let bad_pkg = common::run_output(
        Command::new(&node_shim)
            .current_dir(proj.path())
            .env("NBOX_HOME", home.path())
            .env_remove("NBOX_VERSION")
            .stdin(Stdio::null()),
    );
    assert_eq!(bad_pkg.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&bad_pkg.stderr).contains('\x1b'));
    fs::remove_file(proj.path().join("package.json")).unwrap();

    fs::write(proj.path().join(".node-version"), "$(touch /tmp/nope)\n").unwrap();
    let bad_nv = common::run_output(
        Command::new(&node_shim)
            .current_dir(proj.path())
            .env("NBOX_HOME", home.path())
            .env_remove("NBOX_VERSION")
            .stdin(Stdio::null()),
    );
    assert_eq!(bad_nv.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&bad_nv.stderr).contains('\x1b'));
    fs::remove_file(proj.path().join(".node-version")).unwrap();

    fs::write(home.path().join("lts-cache.json"), "{bad").unwrap();
    let bad_cache = common::run_output(
        Command::new(&node_shim)
            .current_dir(proj.path())
            .env("NBOX_HOME", home.path())
            .env("NBOX_VERSION", "lts/*")
            .stdin(Stdio::null()),
    );
    assert_eq!(bad_cache.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&bad_cache.stderr).contains('\x1b'));
}

#[test]
fn cli_reports_corrupt_cache_invalid_utf8_env_and_bad_flags_cleanly() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let home = setup_multi_version_home(&["22.15.1"], Some("22.15.1"));
    let nbox = home.path().join("bin/nbox");
    let node_shim = home.path().join("shims/node");

    fs::write(home.path().join("lts-cache.json"), "{corrupt").unwrap();
    let bad_default = common::run_output(
        Command::new(&nbox)
            .args(["default", "lts/*"])
            .env("NBOX_HOME", home.path())
            .stdin(Stdio::null()),
    );
    assert_eq!(bad_default.status.code(), Some(1));
    let def_err = String::from_utf8_lossy(&bad_default.stderr);
    assert!(!def_err.contains('\x1b'));
    assert!(
        def_err.contains("failed to parse lts cache"),
        "got: {def_err}"
    );

    let non_utf8 = OsStr::from_bytes(b"\xff\xfe");
    for var in ["NBOX_FALLBACK", "NBOX_OFFLINE"] {
        let out = common::run_output(
            Command::new(&node_shim)
                .env("NBOX_HOME", home.path())
                .env(var, non_utf8)
                .stdin(Stdio::null()),
        );
        assert_eq!(out.status.code(), Some(1), "var={var}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains('\x1b'));
        assert!(err.contains("not valid UTF-8"), "var={var}, got: {err}");
    }

    let bad_flag = common::run_output(
        Command::new(&nbox)
            .arg("--definitely-unknown-flag")
            .env("NBOX_HOME", home.path())
            .stdin(Stdio::null()),
    );
    assert_eq!(bad_flag.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&bad_flag.stderr).contains('\x1b'));
}

#[test]
fn handles_utf8_bom_crlf_and_skips_incomplete_version_dirs() {
    let home = setup_multi_version_home(&["22.15.1", "24.1.0"], None);
    let store = Store::new(home.path().to_path_buf());
    let proj = TempDir::new().unwrap();

    fs::create_dir_all(home.path().join("versions/24.9.9/bin")).unwrap();
    let installed: Vec<String> = store
        .installed_versions()
        .unwrap()
        .into_iter()
        .map(|v| v.to_string())
        .collect();
    assert_eq!(installed, vec!["24.1.0", "22.15.1"]);

    fs::write(home.path().join("default"), "\u{feff}22.15.1\r\n").unwrap();
    let res = resolve_local(&store, proj.path(), &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "22.15.1");

    fs::write(
        proj.path().join("package.json"),
        "\u{feff}{ \"engines\": { \"node\": \">=24\" } }\r\n",
    )
    .unwrap();
    let res = resolve_local(&store, proj.path(), &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "24.1.0");

    fs::write(
        proj.path().join(".nvmrc"),
        "\u{feff}# comment\r\n22.15.1\r\n",
    )
    .unwrap();
    let res = resolve_local(&store, proj.path(), &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "22.15.1");

    fs::write(proj.path().join(".node-version"), "\u{feff}v24.1.0\r\n").unwrap();
    let res = resolve_local(&store, proj.path(), &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "24.1.0");

    fs::write(proj.path().join(".node-version"), "20.10.0\n").unwrap();
    let minor_err = resolve_local(
        &store,
        proj.path(),
        &ResolveEnv {
            fallback: FallbackPolicy::Minor,
            ..ResolveEnv::default()
        },
    )
    .unwrap_err();
    assert!(minor_err.to_string().contains("not installed"));

    fs::write(home.path().join("default"), "18.0.0\n").unwrap();
    let any_res = resolve_local(
        &store,
        proj.path(),
        &ResolveEnv {
            fallback: FallbackPolicy::Any,
            ..ResolveEnv::default()
        },
    )
    .unwrap();
    assert_eq!(any_res.version.to_string(), "24.1.0");
    assert_eq!(any_res.fallback_used, Some(FallbackPolicy::Any));
}

#[test]
fn offline_true_overrides_auto_install_and_blocks_network() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let hits_clone = Arc::clone(&hits);
    let stop_clone = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        while !stop_clone.load(Ordering::Relaxed) {
            if let Ok((_s, _)) = listener.accept() {
                hits_clone.fetch_add(1, Ordering::Relaxed);
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        }
    });

    let home = setup_multi_version_home(&["22.15.1"], None);
    let out = common::run_output(
        Command::new(home.path().join("shims/node"))
            .env("NBOX_HOME", home.path())
            .env("NBOX_DIST_URL", format!("http://{addr}"))
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("NBOX_VERSION", "24.1.0")
            .env("NBOX_AUTO_INSTALL", "1")
            .env("NBOX_OFFLINE", "true")
            .stdin(Stdio::null()),
    );

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();

    assert_eq!(out.status.code(), Some(127));
    assert_eq!(hits.load(Ordering::Relaxed), 0);
}

fn start_race_server(
    routes: HashMap<String, (u16, String, Vec<u8>)>,
) -> (String, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);
    let server = thread::spawn(move || {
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
                    let (status, ct, body) = routes
                        .get(path)
                        .cloned()
                        .unwrap_or_else(|| (404, "text/plain".to_owned(), b"not found".to_vec()));
                    let header = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&body);
                    let _ = stream.flush();
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://{addr}"), stop, server)
}

#[test]
fn concurrent_installs_for_same_version_race_safely() {
    let platform = TargetPlatform::current().unwrap();
    let top = format!("node-v22.15.1-{}-{}", platform.os, platform.arch);
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut tar = Builder::new(&mut enc);
        let bytes = b"#!/bin/sh\necho 22.15.1\n";
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, format!("{top}/bin/node"), &bytes[..])
            .unwrap();
        tar.finish().unwrap();
    }
    let tarball = enc.finish().unwrap();
    let name = format!("node-v22.15.1-{}-{}.tar.gz", platform.os, platform.arch);
    let shasums = format!("{}  {name}\n", hex::encode(Sha256::digest(&tarball)));
    let index = br#"[{ "version": "v22.15.1", "lts": "Jod" }]"#.to_vec();

    let mut routes = HashMap::new();
    routes.insert(
        "/index.json".to_owned(),
        (200, "application/json".to_owned(), index),
    );
    routes.insert(
        format!("/v22.15.1/{name}"),
        (200, "application/gzip".to_owned(), tarball),
    );
    routes.insert(
        "/v22.15.1/SHASUMS256.txt".to_owned(),
        (200, "text/plain".to_owned(), shasums.into_bytes()),
    );

    let (base_url, stop, server) = start_race_server(routes);
    let tmp = TempDir::new().unwrap();
    let store = Store::new(tmp.path().to_path_buf());

    let outcomes: Vec<InstallOutcome> = thread::scope(|scope| {
        #[expect(
            clippy::needless_collect,
            reason = "spawn all threads before joining so they execute concurrently"
        )]
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let store = &store;
                let base_url = &base_url;
                scope.spawn(move || {
                    let config = InstallConfig::new(base_url, platform, OfflineMode::Online);
                    install_spec(store, &VersionSpec::parse("22.15.1").unwrap(), &config).unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();

    assert_eq!(outcomes.len(), 6);
    assert!(
        outcomes
            .iter()
            .all(|o| o.version().to_string() == "22.15.1")
    );
    assert!(store.is_installed(&parse_canonical_version("22.15.1").unwrap()));
    for entry in fs::read_dir(store.versions_dir()).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".tmp-"), "leftover temp entry: {name}");
    }
}
