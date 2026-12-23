//! Version specification parsing, upward directory resolution, and offline fallback policy.

use std::env;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use node_semver::{Range, Version};
use serde::Deserialize;
use thiserror::Error;

use crate::store::{LtsCache, Store, StoreError};

/// Environment variable specifying the highest-priority Node.js version override.
pub const NBOX_VERSION_ENV: &str = "NBOX_VERSION";
/// Environment variable strictly forbidding network access when set to `1`.
pub const NBOX_OFFLINE_ENV: &str = "NBOX_OFFLINE";
/// Environment variable selecting the fallback policy when a version is missing.
pub const NBOX_FALLBACK_ENV: &str = "NBOX_FALLBACK";
/// Environment variable opting into automatic download of missing versions (ignored offline).
pub const NBOX_AUTO_INSTALL_ENV: &str = "NBOX_AUTO_INSTALL";
/// Environment variable overriding the upward directory walk boundary.
pub const NBOX_STOP_DIR_ENV: &str = "NBOX_STOP_DIR";

/// Controls whether network access is permitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OfflineMode {
    /// Network requests are allowed when explicitly requested by a command or opt-in.
    #[default]
    Online,
    /// Strictly forbid all network requests.
    Offline,
}

impl OfflineMode {
    /// Returns `true` if offline mode is active.
    #[must_use]
    pub const fn is_offline(self) -> bool {
        matches!(self, Self::Offline)
    }
}

impl fmt::Display for OfflineMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Online => f.write_str("false"),
            Self::Offline => f.write_str("true"),
        }
    }
}

/// Controls whether a missing version triggers an automatic download in shim mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutoInstall {
    /// Never download in shim mode.
    #[default]
    Disabled,
    /// Automatically install missing versions when online.
    Enabled,
}

/// Controls how `nbox` behaves when the requested version is not installed locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FallbackPolicy {
    /// Fail if no installed version satisfies the requested specification.
    #[default]
    Strict,
    /// For exact pins, try matching `major.minor.x` and then `major.x`.
    Minor,
    /// Try matching `major.x`.
    Major,
    /// Fall back to `$NBOX_HOME/default`, then the highest installed version.
    Any,
}

impl FallbackPolicy {
    /// Returns the lowercase policy name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Minor => "minor",
            Self::Major => "major",
            Self::Any => "any",
        }
    }
}

impl fmt::Display for FallbackPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FallbackPolicy {
    type Err = ResolveError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "strict" => Ok(Self::Strict),
            "minor" => Ok(Self::Minor),
            "major" => Ok(Self::Major),
            "any" => Ok(Self::Any),
            other => Err(ResolveError::InvalidFallbackPolicy {
                value: other.to_owned(),
            }),
        }
    }
}

/// Environment settings governing version discovery and fallback behavior.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolveEnv {
    /// Optional explicit version override from `NBOX_VERSION`.
    pub nbox_version: Option<String>,
    /// Offline enforcement from `NBOX_OFFLINE`.
    pub offline: OfflineMode,
    /// Missing-version fallback behavior from `NBOX_FALLBACK`.
    pub fallback: FallbackPolicy,
    /// Auto-install opt-in from `NBOX_AUTO_INSTALL` (always disabled when offline).
    pub auto_install: AutoInstall,
    /// Optional ancestor directory where upward traversal stops (inclusive).
    pub stop_dir: Option<PathBuf>,
}

impl ResolveEnv {
    /// Reads resolution controls from the current process environment.
    ///
    /// # Errors
    ///
    /// Returns [`ResolveError::InvalidFallbackPolicy`] if `NBOX_FALLBACK` contains an
    /// unrecognized value.
    pub fn from_process_env() -> Result<Self, ResolveError> {
        let nbox_version = read_optional_env(NBOX_VERSION_ENV)?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let offline = if read_offline_flag(NBOX_OFFLINE_ENV)? {
            OfflineMode::Offline
        } else {
            OfflineMode::Online
        };

        let fallback = match read_optional_env(NBOX_FALLBACK_ENV)? {
            Some(val) if !val.trim().is_empty() => val.parse()?,
            _ => FallbackPolicy::Strict,
        };

        let auto_install = if offline.is_offline() || !read_bool_flag(NBOX_AUTO_INSTALL_ENV)? {
            AutoInstall::Disabled
        } else {
            AutoInstall::Enabled
        };

        let stop_dir = env::var_os(NBOX_STOP_DIR_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        Ok(Self {
            nbox_version,
            offline,
            fallback,
            auto_install,
            stop_dir,
        })
    }
}

fn read_optional_env(name: &'static str) -> Result<Option<String>, ResolveError> {
    match env::var(name) {
        Ok(val) => Ok(Some(val)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(ResolveError::InvalidEnvVar { name }),
    }
}

fn read_bool_flag(name: &'static str) -> Result<bool, ResolveError> {
    Ok(read_optional_env(name)?.is_some_and(|val| val.trim() == "1"))
}

fn read_offline_flag(name: &'static str) -> Result<bool, ResolveError> {
    Ok(read_optional_env(name)?
        .is_some_and(|val| matches!(val.trim().to_ascii_lowercase().as_str(), "1" | "true")))
}

/// Parsed representation of a Node.js version selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionSpec {
    /// Exact version such as `22.15.1` or `v22.15.1`.
    Exact(Version),
    /// Major-only pin such as `22` or `v22`.
    PartialMajor(u64),
    /// Major.minor pin such as `22.15` or `v22.15`.
    PartialMinor {
        /// Major version component.
        major: u64,
        /// Minor version component.
        minor: u64,
    },
    /// Latest LTS release (`lts/*`).
    LtsLatest,
    /// Named LTS release line (e.g. `lts/jod`), stored lowercase.
    LtsCodename(String),
    /// npm semver range (e.g. `>=20`, `^22.12.0`, `20.x || 22.x`).
    Range(Range),
}

impl VersionSpec {
    /// Parses a raw version specification string.
    ///
    /// # Errors
    ///
    /// Returns [`ResolveError::InvalidSpec`] if `raw` is empty or cannot be parsed as an exact
    /// version, partial version, LTS selector, or npm semver range.
    pub fn parse(raw: &str) -> Result<Self, ResolveError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ResolveError::InvalidSpec {
                spec: raw.to_owned(),
            });
        }

        let lower = trimmed.to_ascii_lowercase();
        if lower == "lts/*" {
            return Ok(Self::LtsLatest);
        }
        if let Some(codename) = lower.strip_prefix("lts/") {
            if codename.is_empty()
                || !codename
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(ResolveError::InvalidSpec {
                    spec: raw.to_owned(),
                });
            }
            return Ok(Self::LtsCodename(codename.to_owned()));
        }

        let stripped = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);

        if let Some(spec) = parse_exact_or_partial(stripped) {
            return Ok(spec);
        }

        Range::parse(trimmed)
            .map(Self::Range)
            .map_err(|_| ResolveError::InvalidSpec {
                spec: raw.to_owned(),
            })
    }

    /// Returns `true` if `candidate` directly satisfies this spec.
    #[must_use]
    pub fn matches(&self, candidate: &Version, lts_cache: Option<&LtsCache>) -> bool {
        match self {
            Self::Exact(target) => candidate == target,
            Self::PartialMajor(major) => candidate.major == *major,
            Self::PartialMinor { major, minor } => {
                candidate.major == *major && candidate.minor == *minor
            }
            Self::LtsLatest => lts_cache.and_then(LtsCache::latest_lts_major).map_or_else(
                || candidate.major.is_multiple_of(2),
                |major| candidate.major == major,
            ),
            Self::LtsCodename(codename) => lts_cache
                .and_then(|cache| cache.major_for_codename(codename))
                .is_some_and(|major| candidate.major == major),
            Self::Range(range) => range.satisfies(candidate),
        }
    }
}

fn parse_exact_or_partial(input: &str) -> Option<VersionSpec> {
    let parts: Vec<&str> = input.split('.').collect();
    if parts.is_empty()
        || parts.len() > 3
        || !parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }

    match parts.as_slice() {
        [major] => major.parse::<u64>().ok().map(VersionSpec::PartialMajor),
        [major, minor] => Some(VersionSpec::PartialMinor {
            major: major.parse::<u64>().ok()?,
            minor: minor.parse::<u64>().ok()?,
        }),
        [major, minor, patch] => Some(VersionSpec::Exact(Version {
            major: major.parse::<u64>().ok()?,
            minor: minor.parse::<u64>().ok()?,
            patch: patch.parse::<u64>().ok()?,
            build: Vec::new(),
            pre_release: Vec::new(),
        })),
        _ => None,
    }
}

/// Origin from which a [`VersionRequest`] was discovered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolutionSource {
    /// From an environment variable such as `NBOX_VERSION`.
    EnvVar(&'static str),
    /// From a `.node-version` file.
    NodeVersionFile(PathBuf),
    /// From a `.nvmrc` file.
    NvmrcFile(PathBuf),
    /// From `engines.node` inside a `package.json` file.
    PackageJson(PathBuf),
    /// From `$NBOX_HOME/default`.
    DefaultFile(PathBuf),
}

impl fmt::Display for ResolutionSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EnvVar(name) => write!(f, "env {name}"),
            Self::NodeVersionFile(path) | Self::NvmrcFile(path) | Self::DefaultFile(path) => {
                write!(f, "{}", path.display())
            }
            Self::PackageJson(path) => write!(f, "{}#engines.node", path.display()),
        }
    }
}

/// A discovered version specification paired with its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionRequest {
    /// Raw trimmed version string from the source.
    pub raw: String,
    /// Parsed specification.
    pub spec: VersionSpec,
    /// Source where the request was found.
    pub source: ResolutionSource,
}

/// Result of resolving a Node.js version locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedVersion {
    /// Concrete installed version selected.
    pub version: Version,
    /// Original request that led to this selection.
    pub request: VersionRequest,
    /// Set when a fallback policy (other than direct match) was used.
    pub fallback_used: Option<FallbackPolicy>,
    /// `true` when resolved via the O(1) exact-pin check without scanning `$NBOX_HOME/versions`.
    pub fast_path: bool,
}

/// Errors produced during version discovery or local matching.
#[derive(Debug, Error)]
pub enum ResolveError {
    /// Store access failed while enumerating versions or reading metadata.
    #[error(transparent)]
    Store(#[from] StoreError),

    /// An environment variable contained non-UTF-8 data.
    #[error("environment variable {name} is not valid UTF-8")]
    InvalidEnvVar {
        /// Environment variable name.
        name: &'static str,
    },

    /// `NBOX_FALLBACK` was set to an unrecognized policy name.
    #[error("invalid NBOX_FALLBACK value `{value}` (expected strict, minor, major, or any)")]
    InvalidFallbackPolicy {
        /// Invalid policy string supplied by the caller.
        value: String,
    },

    /// A version string from env/file could not be parsed.
    #[error("invalid node version spec `{spec}`")]
    InvalidSpec {
        /// Raw version string that failed to parse.
        spec: String,
    },

    /// Failed to parse a version string discovered from a specific source.
    #[error("invalid node version spec `{raw}` from {source_origin}: {reason}")]
    InvalidSourceSpec {
        /// Raw version text read from the source.
        raw: String,
        /// Origin file or env var.
        source_origin: ResolutionSource,
        /// Explanation of why parsing failed.
        reason: String,
    },

    /// Failed to read a project version file.
    #[error("failed to read {}: {source}", path.display())]
    ReadFile {
        /// Path of the unreadable file.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: io::Error,
    },

    /// Failed to parse `package.json`.
    #[error("failed to parse {}: {source}", path.display())]
    InvalidPackageJson {
        /// Path to the malformed `package.json`.
        path: PathBuf,
        /// Underlying JSON decoding error.
        #[source]
        source: serde_json::Error,
    },

    /// No version source matched anywhere in the search chain.
    #[error("no node version configured")]
    NoVersionConfigured {
        /// Locally installed versions (descending).
        installed: Vec<Version>,
        /// Active offline mode.
        offline: OfflineMode,
        /// Active fallback policy.
        fallback: FallbackPolicy,
    },

    /// A version request was found, but no installed version satisfied it under the policy.
    #[error("node version not installed")]
    VersionNotInstalled {
        /// Requested version and its source.
        request: Box<VersionRequest>,
        /// Locally installed versions (descending).
        installed: Vec<Version>,
        /// Active offline mode.
        offline: OfflineMode,
        /// Active fallback policy.
        fallback: FallbackPolicy,
    },
}

#[derive(Debug, Deserialize)]
struct PackageJson {
    #[serde(default)]
    engines: Option<Engines>,
}

#[derive(Debug, Deserialize)]
struct Engines {
    #[serde(default)]
    node: Option<String>,
}

/// Discovers the highest-priority [`VersionRequest`] for `cwd` without consulting installed dirs.
///
/// Priority order:
/// 1. `env.nbox_version` (`NBOX_VERSION`)
/// 2. Upward walk from `cwd` checking `.node-version`, `.nvmrc`, `package.json#engines.node`
/// 3. `$NBOX_HOME/default`
///
/// # Errors
///
/// Returns [`ResolveError`] if a matching source cannot be read or contains an invalid spec.
pub fn discover_request(
    store: &Store,
    cwd: &Path,
    env: &ResolveEnv,
) -> Result<Option<VersionRequest>, ResolveError> {
    if let Some(raw) = &env.nbox_version {
        let source = ResolutionSource::EnvVar(NBOX_VERSION_ENV);
        let spec = parse_for_source(raw, &source)?;
        return Ok(Some(VersionRequest {
            raw: raw.clone(),
            spec,
            source,
        }));
    }

    let effective_stop = env.stop_dir.as_deref().filter(|stop| cwd.starts_with(stop));

    for dir in cwd.ancestors() {
        if let Some(req) = check_dir(dir)? {
            return Ok(Some(req));
        }
        if effective_stop == Some(dir) {
            break;
        }
    }

    if let Some(raw) = store.read_default()? {
        let source = ResolutionSource::DefaultFile(store.default_file());
        let spec = parse_for_source(&raw, &source)?;
        return Ok(Some(VersionRequest { raw, spec, source }));
    }

    Ok(None)
}

/// Resolves the target Node.js version locally using only read-only store operations.
///
/// # Errors
///
/// Returns [`ResolveError::NoVersionConfigured`] if no version source was found,
/// [`ResolveError::VersionNotInstalled`] if no installed version matched under the configured
/// fallback policy, or another [`ResolveError`] variant on I/O or parse errors.
pub fn resolve_local(
    store: &Store,
    cwd: &Path,
    env: &ResolveEnv,
) -> Result<ResolvedVersion, ResolveError> {
    let Some(request) = discover_request(store, cwd, env)? else {
        let installed = store.installed_versions()?;
        return Err(ResolveError::NoVersionConfigured {
            installed,
            offline: env.offline,
            fallback: env.fallback,
        });
    };

    if let VersionSpec::Exact(target) = &request.spec
        && store.is_installed(target)
    {
        return Ok(ResolvedVersion {
            version: target.clone(),
            request,
            fallback_used: None,
            fast_path: true,
        });
    }

    let installed = store.installed_versions()?;
    let lts_cache = match &request.spec {
        VersionSpec::LtsLatest | VersionSpec::LtsCodename(_) => store.read_lts_cache()?,
        _ => None,
    };

    if let Some(version) = match_direct(&request.spec, &installed, lts_cache.as_ref()) {
        return Ok(ResolvedVersion {
            version,
            request,
            fallback_used: None,
            fast_path: false,
        });
    }

    if let Some(version) = apply_fallback(store, &request.spec, &installed, env.fallback)? {
        return Ok(ResolvedVersion {
            version,
            request,
            fallback_used: Some(env.fallback),
            fast_path: false,
        });
    }

    Err(ResolveError::VersionNotInstalled {
        request: Box::new(request),
        installed,
        offline: env.offline,
        fallback: env.fallback,
    })
}

fn check_dir(dir: &Path) -> Result<Option<VersionRequest>, ResolveError> {
    let node_version_path = dir.join(".node-version");
    if let Some(raw) = read_first_non_empty_line(&node_version_path, false)? {
        let source = ResolutionSource::NodeVersionFile(node_version_path);
        let spec = parse_for_source(&raw, &source)?;
        return Ok(Some(VersionRequest { raw, spec, source }));
    }

    let nvmrc_path = dir.join(".nvmrc");
    if let Some(raw) = read_first_non_empty_line(&nvmrc_path, true)? {
        let source = ResolutionSource::NvmrcFile(nvmrc_path);
        let spec = parse_for_source(&raw, &source)?;
        return Ok(Some(VersionRequest { raw, spec, source }));
    }

    let pkg_path = dir.join("package.json");
    if let Some(raw) = read_package_json_node_engine(&pkg_path)? {
        let source = ResolutionSource::PackageJson(pkg_path);
        let spec = parse_for_source(&raw, &source)?;
        return Ok(Some(VersionRequest { raw, spec, source }));
    }

    Ok(None)
}

fn read_first_non_empty_line(
    path: &Path,
    skip_comments: bool,
) -> Result<Option<String>, ResolveError> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ResolveError::ReadFile {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if skip_comments && trimmed.starts_with('#') {
            continue;
        }
        return Ok(Some(trimmed.to_owned()));
    }
    Ok(None)
}

fn read_package_json_node_engine(path: &Path) -> Result<Option<String>, ResolveError> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ResolveError::ReadFile {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
    let pkg: PackageJson =
        serde_json::from_str(content).map_err(|source| ResolveError::InvalidPackageJson {
            path: path.to_path_buf(),
            source,
        })?;

    Ok(pkg
        .engines
        .and_then(|e| e.node)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty()))
}

fn parse_for_source(raw: &str, source: &ResolutionSource) -> Result<VersionSpec, ResolveError> {
    VersionSpec::parse(raw).map_err(|err| ResolveError::InvalidSourceSpec {
        raw: raw.to_owned(),
        source_origin: source.clone(),
        reason: err.to_string(),
    })
}

fn match_direct(
    spec: &VersionSpec,
    installed_desc: &[Version],
    lts_cache: Option<&LtsCache>,
) -> Option<Version> {
    installed_desc
        .iter()
        .find(|candidate| spec.matches(candidate, lts_cache))
        .cloned()
}

fn apply_fallback(
    store: &Store,
    spec: &VersionSpec,
    installed: &[Version],
    policy: FallbackPolicy,
) -> Result<Option<Version>, ResolveError> {
    match policy {
        FallbackPolicy::Strict => Ok(None),
        FallbackPolicy::Minor => Ok(match_minor_fallback(spec, installed)),
        FallbackPolicy::Major => Ok(match_major_fallback(spec, installed)),
        FallbackPolicy::Any => match_any_fallback(store, installed),
    }
}

fn match_minor_fallback(spec: &VersionSpec, installed: &[Version]) -> Option<Version> {
    match spec {
        VersionSpec::Exact(target) => installed
            .iter()
            .find(|v| v.major == target.major && v.minor == target.minor)
            .or_else(|| installed.iter().find(|v| v.major == target.major))
            .cloned(),
        VersionSpec::PartialMinor { major, .. } => {
            installed.iter().find(|v| v.major == *major).cloned()
        }
        VersionSpec::PartialMajor(_)
        | VersionSpec::LtsLatest
        | VersionSpec::LtsCodename(_)
        | VersionSpec::Range(_) => None,
    }
}

fn match_major_fallback(spec: &VersionSpec, installed: &[Version]) -> Option<Version> {
    let major = match spec {
        VersionSpec::Exact(target) => target.major,
        VersionSpec::PartialMinor { major, .. } => *major,
        VersionSpec::PartialMajor(_)
        | VersionSpec::LtsLatest
        | VersionSpec::LtsCodename(_)
        | VersionSpec::Range(_) => return None,
    };
    installed.iter().find(|v| v.major == major).cloned()
}

fn match_any_fallback(
    store: &Store,
    installed: &[Version],
) -> Result<Option<Version>, ResolveError> {
    if let Some(raw_default) = store.read_default()?
        && let Ok(VersionSpec::Exact(default_ver)) = VersionSpec::parse(&raw_default)
        && let Some(found) = installed.iter().find(|v| *v == &default_ver)
    {
        return Ok(Some(found.clone()));
    }
    Ok(installed.first().cloned())
}
