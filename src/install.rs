//! Atomic, pure-Rust Node.js tarball installer with SHA-256 verification.

use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use flate2::read::GzDecoder;
use node_semver::Version;
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};
use tar::{Archive, EntryType};
use thiserror::Error;

use crate::resolve::{OfflineMode, VersionSpec};
use crate::store::{
    LtsCache, ShimTool, Store, StoreError, TempFileGuard, format_version, parse_canonical_version,
    temp_sibling_path,
};

/// Official Node.js distribution base URL.
pub const DEFAULT_DIST_URL: &str = "https://nodejs.org/dist";

/// Environment variable overriding [`DEFAULT_DIST_URL`] (e.g. for mirrors or tests).
pub const NBOX_DIST_URL_ENV: &str = "NBOX_DIST_URL";

const DOWNLOAD_BUF_SIZE: usize = 64 * 1024;
const MAX_TEXT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TARBALL_BYTES: u64 = 512 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 100_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const GLOBAL_TIMEOUT: Duration = Duration::from_secs(300);
const USER_AGENT: &str = concat!("nbox/", env!("CARGO_PKG_VERSION"));
const SPECIAL_MODE_BITS: u32 = 0o7000;
const PERMISSION_MODE_BITS: u32 = 0o777;

/// Supported operating system / CPU architecture pair for official Node.js tarballs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetPlatform {
    /// Tarball OS segment (`"darwin"` or `"linux"`).
    pub os: &'static str,
    /// Tarball CPU architecture segment (`"arm64"` or `"x64"`).
    pub arch: &'static str,
}

impl TargetPlatform {
    /// Detects the current host platform.
    ///
    /// # Errors
    ///
    /// Returns [`InstallError::UnsupportedPlatform`] if the OS or architecture is unsupported.
    pub fn current() -> Result<Self, InstallError> {
        let os = match env::consts::OS {
            "macos" => "darwin",
            "linux" => "linux",
            other => {
                return Err(InstallError::UnsupportedPlatform {
                    os: other.to_owned(),
                    arch: env::consts::ARCH.to_owned(),
                });
            }
        };
        let arch = match env::consts::ARCH {
            "aarch64" => "arm64",
            "x86_64" => "x64",
            other => {
                return Err(InstallError::UnsupportedPlatform {
                    os: os.to_owned(),
                    arch: other.to_owned(),
                });
            }
        };
        Ok(Self { os, arch })
    }

    /// Returns the official `.tar.gz` filename for `version` on this platform.
    #[must_use]
    pub fn tarball_name(self, version: &Version) -> String {
        format!(
            "node-v{}-{}-{}.tar.gz",
            format_version(version),
            self.os,
            self.arch
        )
    }
}

/// Configuration for remote index fetches and tarball installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallConfig {
    /// Base URL without trailing slash (defaults to [`DEFAULT_DIST_URL`]).
    pub dist_url: String,
    /// Target OS/architecture for tarball selection.
    pub platform: TargetPlatform,
    /// Offline guard checked before every network request.
    pub offline: OfflineMode,
}

impl InstallConfig {
    /// Creates an installer configuration with an explicit base URL and platform.
    #[must_use]
    pub fn new(dist_url: &str, platform: TargetPlatform, offline: OfflineMode) -> Self {
        Self {
            dist_url: dist_url.trim_end_matches('/').to_owned(),
            platform,
            offline,
        }
    }

    /// Builds configuration from the current platform and optional `NBOX_DIST_URL`.
    ///
    /// # Errors
    ///
    /// Returns [`InstallError::UnsupportedPlatform`] if the host platform is unsupported.
    pub fn from_env(offline: OfflineMode) -> Result<Self, InstallError> {
        let dist_url = env::var(NBOX_DIST_URL_ENV)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_DIST_URL.to_owned());
        Ok(Self::new(&dist_url, TargetPlatform::current()?, offline))
    }
}

/// Release entry returned by `index.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRelease {
    /// Concrete Node.js semver version.
    pub version: Version,
    /// Optional LTS codename (e.g. `"Jod"`). `None` when `lts` is `false`.
    pub lts: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawRelease {
    version: String,
    #[serde(deserialize_with = "deserialize_lts")]
    lts: Option<String>,
}

fn deserialize_lts<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum LtsField {
        Bool(bool),
        Name(String),
    }

    match LtsField::deserialize(deserializer)? {
        LtsField::Bool(false) => Ok(None),
        LtsField::Bool(true) => Err(serde::de::Error::custom(
            "unexpected boolean `true` for lts field",
        )),
        LtsField::Name(name) if name.trim().is_empty() => Ok(None),
        LtsField::Name(name) => Ok(Some(name)),
    }
}

/// Outcome of an [`install_spec`] operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    /// The version was downloaded, verified, extracted, and moved into place.
    Installed(Version),
    /// The version was already present locally (or installed concurrently by another process).
    AlreadyInstalled(Version),
}

impl InstallOutcome {
    /// Returns the concrete Node.js version.
    #[must_use]
    pub const fn version(&self) -> &Version {
        match self {
            Self::Installed(v) | Self::AlreadyInstalled(v) => v,
        }
    }
}

/// Errors produced by remote index lookup, verification, or atomic extraction.
#[derive(Debug, Error)]
pub enum InstallError {
    /// Operation required network access while `NBOX_OFFLINE=1` was set.
    #[error("network access forbidden while NBOX_OFFLINE=1")]
    Offline,

    /// Host OS or CPU architecture has no supported official tarball.
    #[error("unsupported platform: {os}-{arch}")]
    UnsupportedPlatform {
        /// Operating system identifier.
        os: String,
        /// CPU architecture identifier.
        arch: String,
    },

    /// Store metadata or filesystem error.
    #[error(transparent)]
    Store(#[from] StoreError),

    /// HTTP request failed.
    #[error("http request to {url} failed: {message}")]
    Http {
        /// Request URL that failed.
        url: String,
        /// Human-readable transport or status error.
        message: String,
    },

    /// Failed to parse `index.json`.
    #[error("failed to parse release index from {url}: {message}")]
    InvalidIndex {
        /// URL of the malformed index document.
        url: String,
        /// Explanation of the parse failure.
        message: String,
    },

    /// No remote release matched the requested specification.
    #[error("no remote Node.js release matches `{spec}`")]
    NoMatchingRelease {
        /// Raw debug description or selector string that matched nothing.
        spec: String,
    },

    /// Expected checksum entry was not listed in `SHASUMS256.txt`.
    #[error("checksum for `{filename}` not found in SHASUMS256.txt")]
    ChecksumMissing {
        /// Tarball filename missing from `SHASUMS256.txt`.
        filename: String,
    },

    /// Computed tarball SHA-256 did not match `SHASUMS256.txt`.
    #[error("SHA-256 checksum mismatch for `{filename}`: expected {expected}, got {actual}")]
    ChecksumMismatch {
        /// Tarball filename that failed verification.
        filename: String,
        /// Expected lowercase hex digest from `SHASUMS256.txt`.
        expected: String,
        /// Actual lowercase hex digest computed while streaming.
        actual: String,
    },

    /// Archive contained a path traversal attempt, escaping symlink, or unsupported entry.
    #[error("unsafe archive entry `{entry}`: {reason}")]
    UnsafeArchiveEntry {
        /// Entry path inside the archive.
        entry: String,
        /// Reason the entry was rejected.
        reason: String,
    },

    /// Extracted archive did not contain `bin/node`.
    #[error("extracted archive for v{version} is missing bin/node")]
    MissingNodeBinary {
        /// Version whose archive lacked `bin/node`.
        version: Version,
    },

    /// Filesystem I/O failure during download, extraction, or atomic rename.
    #[error("filesystem error at {}: {source}", path.display())]
    Io {
        /// Path being accessed when the error occurred.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: io::Error,
    },
}

/// Fetches and parses `{dist_url}/index.json`, sorted descending by semver.
///
/// # Errors
///
/// Returns [`InstallError::Offline`] when `config.offline` is [`OfflineMode::Offline`], or
/// [`InstallError::Http`] / [`InstallError::InvalidIndex`] on transport or parse failures.
pub fn fetch_index(config: &InstallConfig) -> Result<Vec<RemoteRelease>, InstallError> {
    ensure_online(config)?;
    validate_dist_url(&config.dist_url)?;
    let url = format!("{}/index.json", config.dist_url);
    let agent = http_agent();
    let body = fetch_text(&agent, &url)?;
    let raw_releases: Vec<RawRelease> =
        serde_json::from_str(&body).map_err(|err| InstallError::InvalidIndex {
            url: url.clone(),
            message: err.to_string(),
        })?;

    let mut releases = Vec::with_capacity(raw_releases.len());
    for raw in raw_releases {
        let stripped = raw
            .version
            .strip_prefix('v')
            .or_else(|| raw.version.strip_prefix('V'))
            .unwrap_or(&raw.version);
        if let Ok(version) = parse_canonical_version(stripped) {
            releases.push(RemoteRelease {
                version,
                lts: raw.lts,
            });
        }
    }
    releases.sort_unstable_by(|a, b| b.version.cmp(&a.version));
    Ok(releases)
}

/// Builds a normalized [`LtsCache`] mapping lowercase codename to major version.
#[must_use]
pub fn build_lts_cache(releases: &[RemoteRelease]) -> LtsCache {
    let mut cache = LtsCache::new();
    for release in releases {
        if let Some(name) = &release.lts {
            let entry_major = cache.major_for_codename(name);
            if entry_major.is_none_or(|existing| release.version.major > existing) {
                cache.insert(name, release.version.major);
            }
        }
    }
    cache
}

/// Resolves `spec` against remote `releases` (expects `releases` sorted descending by semver).
///
/// # Errors
///
/// Returns [`InstallError::NoMatchingRelease`] if no release satisfies `spec`.
pub fn resolve_remote_spec(
    spec: &VersionSpec,
    releases: &[RemoteRelease],
) -> Result<Version, InstallError> {
    let found = match spec {
        VersionSpec::Exact(target) => releases.iter().find(|r| &r.version == target),
        VersionSpec::PartialMajor(major) => releases.iter().find(|r| r.version.major == *major),
        VersionSpec::PartialMinor { major, minor } => releases
            .iter()
            .find(|r| r.version.major == *major && r.version.minor == *minor),
        VersionSpec::LtsLatest => releases.iter().find(|r| r.lts.is_some()),
        VersionSpec::LtsCodename(codename) => releases.iter().find(|r| {
            r.lts
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(codename))
        }),
        VersionSpec::Range(range) => releases.iter().find(|r| range.satisfies(&r.version)),
    };

    found
        .map(|release| release.version.clone())
        .ok_or_else(|| InstallError::NoMatchingRelease {
            spec: format!("{spec:?}"),
        })
}

/// Downloads, SHA-256 verifies, extracts, and atomically installs `spec` into `store`.
///
/// Also refreshes `$NBOX_HOME/lts-cache.json` atomically.
///
/// # Errors
///
/// Returns [`InstallError::Offline`] when `NBOX_OFFLINE=1` is active,
/// [`InstallError::ChecksumMismatch`] if the tarball hash fails verification,
/// [`InstallError::UnsafeArchiveEntry`] on path traversal or escaping links, or other
/// [`InstallError`] variants on network/filesystem errors.
pub fn install_spec(
    store: &Store,
    spec: &VersionSpec,
    config: &InstallConfig,
) -> Result<InstallOutcome, InstallError> {
    ensure_online(config)?;
    validate_dist_url(&config.dist_url)?;

    let releases = fetch_index(config)?;
    let version = resolve_remote_spec(spec, &releases)?;
    let lts_cache = build_lts_cache(&releases);

    let versions_dir = store.versions_dir();
    fs::create_dir_all(&versions_dir).map_err(|source| InstallError::Io {
        path: versions_dir.clone(),
        source,
    })?;

    if store.is_installed(&version) {
        store.write_lts_cache(&lts_cache)?;
        return Ok(InstallOutcome::AlreadyInstalled(version));
    }

    let ver_str = format_version(&version);
    let tarball_name = config.platform.tarball_name(&version);
    let tarball_url = format!("{}/v{ver_str}/{tarball_name}", config.dist_url);
    let shasums_url = format!("{}/v{ver_str}/SHASUMS256.txt", config.dist_url);

    let tmp_tarball = temp_sibling_path(&versions_dir, &format!("{ver_str}.tar.gz"));
    let tarball_guard = TempFileGuard::new(tmp_tarball);

    let agent = http_agent();
    let actual_sha256 = download_and_hash(&agent, &tarball_url, tarball_guard.path())?;
    let shasums_text = fetch_text(&agent, &shasums_url)?;
    let expected_sha256 = parse_shasums256(&shasums_text, &tarball_name).ok_or_else(|| {
        InstallError::ChecksumMissing {
            filename: tarball_name.clone(),
        }
    })?;

    if actual_sha256 != expected_sha256 {
        return Err(InstallError::ChecksumMismatch {
            filename: tarball_name,
            expected: expected_sha256,
            actual: actual_sha256,
        });
    }

    let tmp_extract = temp_sibling_path(&versions_dir, &ver_str);
    fs::create_dir(&tmp_extract).map_err(|source| InstallError::Io {
        path: tmp_extract.clone(),
        source,
    })?;
    let mut extract_guard = TempDirGuard::new(tmp_extract);

    extract_tar_gz(tarball_guard.path(), extract_guard.path())?;
    drop(tarball_guard);

    let node_bin = extract_guard
        .path()
        .join("bin")
        .join(ShimTool::Node.as_str());
    if !node_bin.is_file() {
        return Err(InstallError::MissingNodeBinary { version });
    }

    let target_dir = store.version_dir(&version);
    match fs::rename(extract_guard.path(), &target_dir) {
        Ok(()) => {
            extract_guard.disarm();
            store.write_lts_cache(&lts_cache)?;
            Ok(InstallOutcome::Installed(version))
        }
        Err(source) => {
            // Concurrent install race: target directory appeared between check and rename.
            if store.is_installed(&version) {
                drop(extract_guard);
                store.write_lts_cache(&lts_cache)?;
                return Ok(InstallOutcome::AlreadyInstalled(version));
            }
            Err(InstallError::Io {
                path: target_dir,
                source,
            })
        }
    }
}

/// Parses the expected lowercase SHA-256 hex digest for `filename` from `SHASUMS256.txt`.
///
/// Fails closed (returns `None`) if `filename` is absent or appears multiple times with
/// conflicting hashes.
#[must_use]
pub fn parse_shasums256(shasums: &str, filename: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for line in shasums.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        let normalized_name = name.strip_prefix('*').unwrap_or(name);
        if normalized_name != filename {
            continue;
        }
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let lower = hash.to_ascii_lowercase();
        if let Some(existing) = &found {
            if existing != &lower {
                return None;
            }
        } else {
            found = Some(lower);
        }
    }
    found
}

const fn ensure_online(config: &InstallConfig) -> Result<(), InstallError> {
    if config.offline.is_offline() {
        Err(InstallError::Offline)
    } else {
        Ok(())
    }
}

fn http_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_recv_response(Some(RESPONSE_TIMEOUT))
        .timeout_global(Some(GLOBAL_TIMEOUT))
        .user_agent(USER_AGENT)
        .build();
    config.new_agent()
}

fn validate_dist_url(dist_url: &str) -> Result<(), InstallError> {
    let lower = dist_url.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        Ok(())
    } else {
        Err(InstallError::Http {
            url: dist_url.to_owned(),
            message: "NBOX_DIST_URL must use http:// or https://".to_owned(),
        })
    }
}

fn fetch_text(agent: &ureq::Agent, url: &str) -> Result<String, InstallError> {
    let mut response = agent.get(url).call().map_err(|err| InstallError::Http {
        url: url.to_owned(),
        message: err.to_string(),
    })?;
    let mut body = String::new();
    let bytes_read = response
        .body_mut()
        .as_reader()
        .take(MAX_TEXT_BYTES + 1)
        .read_to_string(&mut body)
        .map_err(|err| InstallError::Http {
            url: url.to_owned(),
            message: err.to_string(),
        })?;
    if bytes_read as u64 > MAX_TEXT_BYTES {
        return Err(InstallError::Http {
            url: url.to_owned(),
            message: format!("response exceeded {MAX_TEXT_BYTES} byte limit"),
        });
    }
    Ok(body)
}

fn download_and_hash(agent: &ureq::Agent, url: &str, dest: &Path) -> Result<String, InstallError> {
    let mut response = agent.get(url).call().map_err(|err| InstallError::Http {
        url: url.to_owned(),
        message: err.to_string(),
    })?;
    let mut reader = response.body_mut().as_reader();
    let mut file = File::create(dest).map_err(|source| InstallError::Io {
        path: dest.to_path_buf(),
        source,
    })?;

    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; DOWNLOAD_BUF_SIZE];
    let mut total_written: u64 = 0;
    loop {
        let read = reader.read(&mut buf).map_err(|err| InstallError::Http {
            url: url.to_owned(),
            message: err.to_string(),
        })?;
        if read == 0 {
            break;
        }
        total_written = total_written.saturating_add(read as u64);
        if total_written > MAX_TARBALL_BYTES {
            return Err(InstallError::Http {
                url: url.to_owned(),
                message: format!("tarball exceeded {MAX_TARBALL_BYTES} byte limit"),
            });
        }
        let Some(chunk) = buf.get(..read) else {
            return Err(InstallError::Http {
                url: url.to_owned(),
                message: "read count exceeded download buffer".to_owned(),
            });
        };
        hasher.update(chunk);
        file.write_all(chunk).map_err(|source| InstallError::Io {
            path: dest.to_path_buf(),
            source,
        })?;
    }
    file.sync_all().map_err(|source| InstallError::Io {
        path: dest.to_path_buf(),
        source,
    })?;

    Ok(hex::encode(hasher.finalize()))
}

fn extract_tar_gz(tarball_path: &Path, dest_dir: &Path) -> Result<(), InstallError> {
    let file = File::open(tarball_path).map_err(|source| InstallError::Io {
        path: tarball_path.to_path_buf(),
        source,
    })?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);

    let entries = archive.entries().map_err(|source| InstallError::Io {
        path: tarball_path.to_path_buf(),
        source,
    })?;

    let mut entry_count: usize = 0;
    let mut extracted_bytes: u64 = 0;
    for entry in entries {
        entry_count += 1;
        if entry_count > MAX_ARCHIVE_ENTRIES {
            return Err(InstallError::UnsafeArchiveEntry {
                entry: tarball_path.display().to_string(),
                reason: format!("archive exceeds {MAX_ARCHIVE_ENTRIES} entry limit"),
            });
        }
        let entry = entry.map_err(|source| InstallError::Io {
            path: tarball_path.to_path_buf(),
            source,
        })?;
        extracted_bytes = extract_entry(entry, tarball_path, dest_dir, extracted_bytes)?;
    }

    Ok(())
}

fn extract_entry<R: Read>(
    mut entry: tar::Entry<'_, R>,
    tarball_path: &Path,
    dest_dir: &Path,
    extracted_bytes: u64,
) -> Result<u64, InstallError> {
    let raw_path = entry
        .path()
        .map_err(|source| InstallError::Io {
            path: tarball_path.to_path_buf(),
            source,
        })?
        .into_owned();
    let entry_type = entry.header().entry_type();

    let Some(rel_path) = strip_top_component(&raw_path)? else {
        return Ok(extracted_bytes);
    };
    ensure_no_symlink_ancestors(dest_dir, &rel_path, &raw_path)?;
    let target_path = dest_dir.join(&rel_path);

    match entry_type {
        EntryType::Directory => {
            if fs::symlink_metadata(&target_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return Err(InstallError::UnsafeArchiveEntry {
                    entry: raw_path.display().to_string(),
                    reason: "directory entry targets an existing symlink".to_owned(),
                });
            }
            fs::create_dir_all(&target_path).map_err(|source| InstallError::Io {
                path: target_path,
                source,
            })?;
            Ok(extracted_bytes)
        }
        EntryType::Regular | EntryType::Continuous => {
            if fs::symlink_metadata(&target_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return Err(InstallError::UnsafeArchiveEntry {
                    entry: raw_path.display().to_string(),
                    reason: "file entry targets an existing symlink".to_owned(),
                });
            }
            let size = entry.size();
            let new_total = extracted_bytes.saturating_add(size);
            if new_total > MAX_EXTRACTED_BYTES {
                return Err(InstallError::UnsafeArchiveEntry {
                    entry: raw_path.display().to_string(),
                    reason: format!("archive exceeds {MAX_EXTRACTED_BYTES} byte extraction limit"),
                });
            }
            ensure_parent_dir(&target_path)?;
            entry
                .unpack(&target_path)
                .map_err(|source| InstallError::Io {
                    path: target_path.clone(),
                    source,
                })?;
            let meta = fs::symlink_metadata(&target_path).map_err(|source| InstallError::Io {
                path: target_path.clone(),
                source,
            })?;
            let mode = meta.permissions().mode();
            if mode & SPECIAL_MODE_BITS != 0 {
                fs::set_permissions(
                    &target_path,
                    fs::Permissions::from_mode(mode & PERMISSION_MODE_BITS),
                )
                .map_err(|source| InstallError::Io {
                    path: target_path,
                    source,
                })?;
            }
            Ok(new_total)
        }
        EntryType::Symlink => {
            let link_target = entry
                .link_name()
                .map_err(|source| InstallError::Io {
                    path: tarball_path.to_path_buf(),
                    source,
                })?
                .ok_or_else(|| InstallError::UnsafeArchiveEntry {
                    entry: raw_path.display().to_string(),
                    reason: "symlink entry missing link target".to_owned(),
                })?
                .into_owned();
            validate_link_target(&raw_path, &rel_path, &link_target)?;
            ensure_parent_dir(&target_path)?;
            replace_existing_file(&target_path)?;
            symlink(&link_target, &target_path).map_err(|source| InstallError::Io {
                path: target_path,
                source,
            })?;
            Ok(extracted_bytes)
        }
        EntryType::Link => {
            extract_hardlink(&entry, tarball_path, dest_dir, &raw_path, &target_path)?;
            Ok(extracted_bytes)
        }
        EntryType::XHeader
        | EntryType::XGlobalHeader
        | EntryType::GNULongName
        | EntryType::GNULongLink => Ok(extracted_bytes),
        other => Err(InstallError::UnsafeArchiveEntry {
            entry: raw_path.display().to_string(),
            reason: format!("unsupported tar entry type {other:?}"),
        }),
    }
}

fn extract_hardlink<R: Read>(
    entry: &tar::Entry<'_, R>,
    tarball_path: &Path,
    dest_dir: &Path,
    raw_path: &Path,
    target_path: &Path,
) -> Result<(), InstallError> {
    let link_target = entry
        .link_name()
        .map_err(|source| InstallError::Io {
            path: tarball_path.to_path_buf(),
            source,
        })?
        .ok_or_else(|| InstallError::UnsafeArchiveEntry {
            entry: raw_path.display().to_string(),
            reason: "hardlink entry missing link target".to_owned(),
        })?
        .into_owned();
    let Some(stripped_target) = strip_top_component(&link_target)? else {
        return Err(InstallError::UnsafeArchiveEntry {
            entry: raw_path.display().to_string(),
            reason: "hardlink points to archive root".to_owned(),
        });
    };
    ensure_no_symlink_ancestors(dest_dir, &stripped_target, raw_path)?;
    let existing = dest_dir.join(&stripped_target);
    let existing_meta =
        fs::symlink_metadata(&existing).map_err(|_| InstallError::UnsafeArchiveEntry {
            entry: raw_path.display().to_string(),
            reason: "hardlink target does not exist inside archive".to_owned(),
        })?;
    if !existing_meta.file_type().is_file() {
        return Err(InstallError::UnsafeArchiveEntry {
            entry: raw_path.display().to_string(),
            reason: "hardlink target must be a regular file".to_owned(),
        });
    }
    ensure_parent_dir(target_path)?;
    replace_existing_file(target_path)?;
    fs::hard_link(&existing, target_path).map_err(|source| InstallError::Io {
        path: target_path.to_path_buf(),
        source,
    })
}

fn ensure_no_symlink_ancestors(
    dest_dir: &Path,
    rel_path: &Path,
    raw_path: &Path,
) -> Result<(), InstallError> {
    let Some(parent) = rel_path.parent() else {
        return Ok(());
    };
    let mut cursor = dest_dir.to_path_buf();
    for component in parent.components() {
        if let Component::Normal(part) = component {
            cursor.push(part);
            if let Ok(meta) = fs::symlink_metadata(&cursor)
                && meta.file_type().is_symlink()
            {
                return Err(InstallError::UnsafeArchiveEntry {
                    entry: raw_path.display().to_string(),
                    reason: format!("ancestor path `{}` is a symlink", cursor.display()),
                });
            }
        }
    }
    Ok(())
}

fn replace_existing_file(path: &Path) -> Result<(), InstallError> {
    if path.symlink_metadata().is_ok() {
        fs::remove_file(path).map_err(|source| InstallError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn ensure_parent_dir(path: &Path) -> Result<(), InstallError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| InstallError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn strip_top_component(raw_path: &Path) -> Result<Option<PathBuf>, InstallError> {
    let mut normal_components = Vec::new();
    for component in raw_path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => normal_components.push(part),
            Component::ParentDir => {
                return Err(InstallError::UnsafeArchiveEntry {
                    entry: raw_path.display().to_string(),
                    reason: "path contains parent traversal `..`".to_owned(),
                });
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(InstallError::UnsafeArchiveEntry {
                    entry: raw_path.display().to_string(),
                    reason: "path must be relative".to_owned(),
                });
            }
        }
    }
    if normal_components.len() <= 1 {
        return Ok(None);
    }
    let mut out = PathBuf::new();
    for part in normal_components.into_iter().skip(1) {
        out.push(part);
    }
    Ok(Some(out))
}

fn validate_link_target(
    raw_entry: &Path,
    entry_rel_path: &Path,
    link_target: &Path,
) -> Result<(), InstallError> {
    if link_target.as_os_str().is_empty() {
        return Err(InstallError::UnsafeArchiveEntry {
            entry: raw_entry.display().to_string(),
            reason: "symlink target is empty".to_owned(),
        });
    }
    if link_target.is_absolute() {
        return Err(InstallError::UnsafeArchiveEntry {
            entry: raw_entry.display().to_string(),
            reason: format!("symlink target `{}` is absolute", link_target.display()),
        });
    }

    let mut depth: isize = 0;
    if let Some(parent) = entry_rel_path.parent() {
        for component in parent.components() {
            if matches!(component, Component::Normal(_)) {
                depth += 1;
            }
        }
    }

    for component in link_target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(InstallError::UnsafeArchiveEntry {
                        entry: raw_entry.display().to_string(),
                        reason: format!(
                            "symlink target `{}` escapes extraction root",
                            link_target.display()
                        ),
                    });
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(InstallError::UnsafeArchiveEntry {
                    entry: raw_entry.display().to_string(),
                    reason: format!("symlink target `{}` is absolute", link_target.display()),
                });
            }
        }
    }
    Ok(())
}

/// Best-effort RAII cleanup guard for a temporary extraction directory.
#[derive(Debug)]
struct TempDirGuard {
    path: PathBuf,
    armed: bool,
}

impl TempDirGuard {
    const fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}
