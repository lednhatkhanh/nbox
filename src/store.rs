//! `$NBOX_HOME` directory layout, installed version discovery, and persistent metadata.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use node_semver::Version;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Environment variable overriding the default `$HOME/.nbox` root directory.
pub const NBOX_HOME_ENV: &str = "NBOX_HOME";

const DEFAULT_HOME_DIR: &str = ".nbox";
const BIN_DIR: &str = "bin";
const NBOX_BIN: &str = "nbox";
const SHIMS_DIR: &str = "shims";
const VERSIONS_DIR: &str = "versions";
const DEFAULT_FILE: &str = "default";
const LTS_CACHE_FILE: &str = "lts-cache.json";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Errors produced when inspecting or updating the `$NBOX_HOME` store.
#[derive(Debug, Error)]
pub enum StoreError {
    /// Neither `NBOX_HOME` nor `HOME` is set to a non-empty value.
    #[error("cannot determine nbox home directory: neither NBOX_HOME nor HOME is set")]
    HomeNotFound,

    /// A version directory or argument is not a canonical `X.Y.Z` semver string.
    #[error("invalid canonical version `{version}` (expected X.Y.Z)")]
    InvalidVersion {
        /// Raw version string that failed validation.
        version: String,
    },

    /// Attempted to set `default` to a version that is not installed locally.
    #[error("version {version} is not installed")]
    VersionNotInstalled {
        /// Requested version that was missing from `$NBOX_HOME/versions`.
        version: Version,
    },

    /// Failed to parse `lts-cache.json`.
    #[error("failed to parse lts cache at {}: {source}", path.display())]
    InvalidLtsCache {
        /// Path to the malformed cache file.
        path: PathBuf,
        /// Underlying JSON decoding error.
        #[source]
        source: serde_json::Error,
    },

    /// Filesystem I/O failure on a specific path.
    #[error("filesystem error at {}: {source}", path.display())]
    Io {
        /// Path being accessed when the error occurred.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: io::Error,
    },
}

/// Shimmed executable names handled by multicall `argv[0]` dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShimTool {
    /// `node` runtime binary.
    Node,
    /// `npm` package manager CLI.
    Npm,
    /// `npx` package runner CLI.
    Npx,
}

impl ShimTool {
    /// All shim tools created by `nbox init`.
    pub const ALL: [Self; 3] = [Self::Node, Self::Npm, Self::Npx];

    /// Detects whether `argv[0]` refers to a shimmed tool (`node`, `npm`, or `npx`).
    #[must_use]
    pub fn from_argv0(argv0: &OsStr) -> Option<Self> {
        let name = Path::new(argv0).file_name()?.to_str()?;
        match name {
            "node" => Some(Self::Node),
            "npm" => Some(Self::Npm),
            "npx" => Some(Self::Npx),
            _ => None,
        }
    }

    /// Returns the executable file name for this tool.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Npm => "npm",
            Self::Npx => "npx",
        }
    }
}

impl fmt::Display for ShimTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Cached mapping from lowercase LTS codename (e.g. `"jod"`) to major version (e.g. `22`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LtsCache {
    codenames: BTreeMap<String, u64>,
}

impl LtsCache {
    /// Creates an empty LTS codename cache.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            codenames: BTreeMap::new(),
        }
    }

    /// Builds a cache from an existing codename-to-major map, normalizing keys to lowercase.
    #[must_use]
    pub fn from_map(map: BTreeMap<String, u64>) -> Self {
        let codenames = map
            .into_iter()
            .map(|(name, major)| (name.to_ascii_lowercase(), major))
            .collect();
        Self { codenames }
    }

    /// Records a codename -> major mapping (lowercased).
    pub fn insert(&mut self, codename: &str, major: u64) {
        self.codenames.insert(codename.to_ascii_lowercase(), major);
    }

    /// Looks up the major version for an LTS codename (case-insensitive).
    #[must_use]
    pub fn major_for_codename(&self, codename: &str) -> Option<u64> {
        self.codenames.get(&codename.to_ascii_lowercase()).copied()
    }

    /// Returns the highest cached LTS major version, if the cache is non-empty.
    #[must_use]
    pub fn latest_lts_major(&self) -> Option<u64> {
        self.codenames.values().copied().max()
    }

    /// Returns the underlying normalized map.
    #[must_use]
    pub const fn as_map(&self) -> &BTreeMap<String, u64> {
        &self.codenames
    }
}

/// Handle to an `$NBOX_HOME` directory tree.
///
/// Read operations never create directories, write files, or acquire locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// Creates a store rooted at `root` without touching the filesystem.
    #[must_use]
    pub const fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Resolves `$NBOX_HOME` (or `$HOME/.nbox` when unset/empty) from the process environment.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::HomeNotFound`] if neither `NBOX_HOME` nor `HOME` is set to a
    /// non-empty value.
    pub fn from_env() -> Result<Self, StoreError> {
        if let Some(val) = env::var_os(NBOX_HOME_ENV)
            && !val.is_empty()
        {
            return Ok(Self::new(PathBuf::from(val)));
        }
        if let Some(home) = env::var_os("HOME")
            && !home.is_empty()
        {
            return Ok(Self::new(PathBuf::from(home).join(DEFAULT_HOME_DIR)));
        }
        Err(StoreError::HomeNotFound)
    }

    /// Returns the `$NBOX_HOME` root path.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns `$NBOX_HOME/bin`.
    #[must_use]
    pub fn bin_dir(&self) -> PathBuf {
        self.root.join(BIN_DIR)
    }

    /// Returns `$NBOX_HOME/bin/nbox`.
    #[must_use]
    pub fn nbox_bin(&self) -> PathBuf {
        self.bin_dir().join(NBOX_BIN)
    }

    /// Returns `$NBOX_HOME/shims`.
    #[must_use]
    pub fn shims_dir(&self) -> PathBuf {
        self.root.join(SHIMS_DIR)
    }

    /// Returns `$NBOX_HOME/shims/<tool>`.
    #[must_use]
    pub fn shim_path(&self, tool: ShimTool) -> PathBuf {
        self.shims_dir().join(tool.as_str())
    }

    /// Returns `$NBOX_HOME/versions`.
    #[must_use]
    pub fn versions_dir(&self) -> PathBuf {
        self.root.join(VERSIONS_DIR)
    }

    /// Returns `$NBOX_HOME/versions/<version>`.
    #[must_use]
    pub fn version_dir(&self, version: &Version) -> PathBuf {
        self.versions_dir().join(format_version(version))
    }

    /// Returns `$NBOX_HOME/versions/<version>/bin`.
    #[must_use]
    pub fn version_bin_dir(&self, version: &Version) -> PathBuf {
        self.version_dir(version).join(BIN_DIR)
    }

    /// Returns `$NBOX_HOME/versions/<version>/bin/<tool>`.
    #[must_use]
    pub fn tool_bin(&self, version: &Version, tool: ShimTool) -> PathBuf {
        self.version_bin_dir(version).join(tool.as_str())
    }

    /// Returns `$NBOX_HOME/default`.
    #[must_use]
    pub fn default_file(&self) -> PathBuf {
        self.root.join(DEFAULT_FILE)
    }

    /// Returns `$NBOX_HOME/lts-cache.json`.
    #[must_use]
    pub fn lts_cache_file(&self) -> PathBuf {
        self.root.join(LTS_CACHE_FILE)
    }

    /// Enumerates installed Node.js versions sorted descending by semver.
    ///
    /// Returns an empty list if `$NBOX_HOME/versions` does not exist. Dot-prefixed temp
    /// directories and non-version entries are ignored.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] if `$NBOX_HOME/versions` exists but cannot be read.
    pub fn installed_versions(&self) -> Result<Vec<Version>, StoreError> {
        let versions_dir = self.versions_dir();
        let entries = match fs::read_dir(&versions_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(StoreError::Io {
                    path: versions_dir,
                    source,
                });
            }
        };

        let mut versions = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| StoreError::Io {
                path: versions_dir.clone(),
                source,
            })?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with('.') {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let is_dir = file_type.is_dir() || (file_type.is_symlink() && entry.path().is_dir());
            if !is_dir {
                continue;
            }
            if let Ok(version) = parse_canonical_version(name_str)
                && self.is_installed(&version)
            {
                versions.push(version);
            }
        }

        versions.sort_unstable_by(|a, b| b.cmp(a));
        Ok(versions)
    }

    /// Checks whether `version` has a `bin/node` file installed locally.
    #[must_use]
    pub fn is_installed(&self, version: &Version) -> bool {
        self.tool_bin(version, ShimTool::Node).is_file()
    }

    /// Reads `$NBOX_HOME/default`, returning `Ok(None)` if missing or blank.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] if the file exists and cannot be read.
    pub fn read_default(&self) -> Result<Option<String>, StoreError> {
        let path = self.default_file();
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(StoreError::Io { path, source }),
        };
        let trimmed = content.strip_prefix('\u{feff}').unwrap_or(&content).trim();
        if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(trimmed.to_owned()))
        }
    }

    /// Validates that `version` is installed and writes it atomically to `$NBOX_HOME/default`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::VersionNotInstalled`] if `version` is missing, or [`StoreError::Io`]
    /// on filesystem failure.
    pub fn write_default(&self, version: &Version) -> Result<(), StoreError> {
        if !self.is_installed(version) {
            return Err(StoreError::VersionNotInstalled {
                version: version.clone(),
            });
        }
        fs::create_dir_all(&self.root).map_err(|source| StoreError::Io {
            path: self.root.clone(),
            source,
        })?;
        let content = format!("{}\n", format_version(version));
        write_atomic(&self.default_file(), content.as_bytes())
    }

    /// Reads `$NBOX_HOME/lts-cache.json`, returning `Ok(None)` if missing.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidLtsCache`] if the file is malformed JSON, or
    /// [`StoreError::Io`] if reading fails.
    pub fn read_lts_cache(&self) -> Result<Option<LtsCache>, StoreError> {
        let path = self.lts_cache_file();
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(StoreError::Io { path, source }),
        };
        let cache: LtsCache = serde_json::from_str(&content)
            .map_err(|source| StoreError::InvalidLtsCache { path, source })?;
        Ok(Some(cache))
    }

    /// Atomically writes `cache` to `$NBOX_HOME/lts-cache.json`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] on filesystem failure.
    pub fn write_lts_cache(&self, cache: &LtsCache) -> Result<(), StoreError> {
        fs::create_dir_all(&self.root).map_err(|source| StoreError::Io {
            path: self.root.clone(),
            source,
        })?;
        let mut bytes = serde_json::to_vec_pretty(cache).map_err(|err| StoreError::Io {
            path: self.lts_cache_file(),
            source: io::Error::new(io::ErrorKind::InvalidData, err),
        })?;
        bytes.push(b'\n');
        write_atomic(&self.lts_cache_file(), &bytes)
    }

    /// Removes `$NBOX_HOME/versions/<version>`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::VersionNotInstalled`] if the directory does not exist, or
    /// [`StoreError::Io`] if removal fails.
    pub fn remove_version(&self, version: &Version) -> Result<(), StoreError> {
        let dir = self.version_dir(version);
        if !dir.exists() {
            return Err(StoreError::VersionNotInstalled {
                version: version.clone(),
            });
        }
        fs::remove_dir_all(&dir).map_err(|source| StoreError::Io { path: dir, source })
    }
}

/// Formats a [`Version`] as a canonical string (e.g. `22.15.1`).
#[must_use]
pub fn format_version(version: &Version) -> String {
    version.to_string()
}

/// Parses a strict canonical `X.Y.Z` version string (no `v` prefix, no prerelease, no path chars).
///
/// # Errors
///
/// Returns [`StoreError::InvalidVersion`] if `raw` is not strictly three dot-separated ASCII
/// numeric components without leading zeros (other than `"0"`).
pub fn parse_canonical_version(raw: &str) -> Result<Version, StoreError> {
    let invalid = || StoreError::InvalidVersion {
        version: raw.to_owned(),
    };
    let mut parts = raw.split('.');
    let Some(major) = parts.next() else {
        return Err(invalid());
    };
    let Some(minor) = parts.next() else {
        return Err(invalid());
    };
    let Some(patch) = parts.next() else {
        return Err(invalid());
    };
    if parts.next().is_some() {
        return Err(invalid());
    }
    if !is_canonical_uint(major) || !is_canonical_uint(minor) || !is_canonical_uint(patch) {
        return Err(invalid());
    }
    Version::parse(raw).map_err(|_| invalid())
}

fn is_canonical_uint(segment: &str) -> bool {
    !segment.is_empty()
        && segment.bytes().all(|b| b.is_ascii_digit())
        && (segment == "0" || !segment.starts_with('0'))
}

/// Generates a unique temporary sibling path within `parent`.
#[must_use]
pub fn temp_sibling_path(parent: &Path, label: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".tmp-{label}-{pid}-{seq}"))
}

/// Atomically writes `bytes` to `target` via a sibling temp file and rename.
///
/// # Errors
///
/// Returns [`StoreError::Io`] if creating, writing, syncing, or renaming fails.
pub fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target.file_name().and_then(OsStr::to_str).unwrap_or("file");
    let tmp_path = temp_sibling_path(parent, name);
    let mut guard = TempFileGuard::new(tmp_path);

    let mut file = File::create(guard.path()).map_err(|source| StoreError::Io {
        path: guard.path().to_path_buf(),
        source,
    })?;
    file.write_all(bytes).map_err(|source| StoreError::Io {
        path: guard.path().to_path_buf(),
        source,
    })?;
    file.sync_all().map_err(|source| StoreError::Io {
        path: guard.path().to_path_buf(),
        source,
    })?;
    drop(file);

    fs::rename(guard.path(), target).map_err(|source| StoreError::Io {
        path: target.to_path_buf(),
        source,
    })?;
    guard.disarm();
    Ok(())
}

/// Best-effort RAII cleanup guard for a temporary file.
#[derive(Debug)]
pub struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    /// Creates an armed guard that removes `path` on drop unless disarmed.
    #[must_use]
    pub const fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    /// Returns the guarded path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Prevents removal on drop.
    pub const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}
