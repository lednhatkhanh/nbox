//! Integration tests for version resolution, precedence, ranges, LTS, and fallback policies.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use nbox::diag::{OutputMode, format_resolve_error};
use nbox::resolve::{
    FallbackPolicy, OfflineMode, ResolutionSource, ResolveEnv, ResolveError, VersionSpec,
    resolve_local,
};
use nbox::store::{LtsCache, Store, parse_canonical_version};
use tempfile::TempDir;

fn setup_store(
    versions: &[&str],
    default: Option<&str>,
    lts: Option<&[(&str, u64)]>,
) -> (TempDir, Store) {
    let dir = TempDir::new().unwrap();
    let store = Store::new(dir.path().to_path_buf());
    for ver in versions {
        let parsed = parse_canonical_version(ver).unwrap();
        let bin_dir = store.version_bin_dir(&parsed);
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("node"), "#!/bin/sh\necho ok\n").unwrap();
    }
    if let Some(def) = default {
        let parsed = parse_canonical_version(def).unwrap();
        store.write_default(&parsed).unwrap();
    }
    if let Some(entries) = lts {
        let map: BTreeMap<String, u64> =
            entries.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect();
        store.write_lts_cache(&LtsCache::from_map(map)).unwrap();
    }
    (dir, store)
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn installed_versions_sorted_descending_and_ignores_dot_dirs() {
    let (_tmp, store) = setup_store(&["18.20.4", "22.15.1", "20.11.0", "24.1.0"], None, None);
    fs::create_dir_all(store.versions_dir().join(".tmp-22.9.9-123")).unwrap();
    fs::create_dir_all(store.versions_dir().join("not-a-version")).unwrap();
    fs::write(store.versions_dir().join("22.9.9"), "file-not-dir").unwrap();

    let got: Vec<String> = store
        .installed_versions()
        .unwrap()
        .into_iter()
        .map(|v| v.to_string())
        .collect();
    assert_eq!(got, vec!["24.1.0", "22.15.1", "20.11.0", "18.20.4"]);
}

#[test]
fn precedence_env_over_node_version_over_nvmrc_over_package_json_over_default() {
    let (_store_tmp, store) = setup_store(
        &["18.20.0", "20.18.0", "22.15.1", "24.1.0"],
        Some("18.20.0"),
        None,
    );
    let proj = TempDir::new().unwrap();
    let sub = proj.path().join("packages/app");
    fs::create_dir_all(&sub).unwrap();

    // Only default applies.
    let res = resolve_local(&store, &sub, &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "18.20.0");
    assert_eq!(
        res.request.source,
        ResolutionSource::DefaultFile(store.default_file())
    );

    // package.json beats default.
    write_file(
        &proj.path().join("package.json"),
        r#"{ "name": "root", "engines": { "node": "20.x" } }"#,
    );
    let res = resolve_local(&store, &sub, &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "20.18.0");
    assert_eq!(
        res.request.source,
        ResolutionSource::PackageJson(proj.path().join("package.json"))
    );

    // .nvmrc beats package.json (ignoring comments and blank lines).
    write_file(&proj.path().join(".nvmrc"), "\n# project pin\n\nv22.15.1\n");
    let res = resolve_local(&store, &sub, &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "22.15.1");
    assert_eq!(
        res.request.source,
        ResolutionSource::NvmrcFile(proj.path().join(".nvmrc"))
    );

    // .node-version beats .nvmrc.
    write_file(&proj.path().join(".node-version"), "24.1.0\n");
    let res = resolve_local(&store, &sub, &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "24.1.0");
    assert_eq!(
        res.request.source,
        ResolutionSource::NodeVersionFile(proj.path().join(".node-version"))
    );

    // NBOX_VERSION beats everything.
    let env = ResolveEnv {
        nbox_version: Some("20".to_owned()),
        ..ResolveEnv::default()
    };
    let res = resolve_local(&store, &sub, &env).unwrap();
    assert_eq!(res.version.to_string(), "20.18.0");
    assert_eq!(res.request.source, ResolutionSource::EnvVar("NBOX_VERSION"));
}

#[test]
fn upward_walk_skips_package_json_without_engines_node() {
    let (_store_tmp, store) = setup_store(&["20.18.0", "22.15.1"], None, None);
    let proj = TempDir::new().unwrap();
    let sub = proj.path().join("apps/web");

    write_file(
        &proj.path().join("package.json"),
        r#"{ "engines": { "node": "^22.12.0" } }"#,
    );
    write_file(&sub.join("package.json"), r#"{ "name": "web" }"#);

    let res = resolve_local(&store, &sub, &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "22.15.1");
    assert_eq!(
        res.request.source,
        ResolutionSource::PackageJson(proj.path().join("package.json"))
    );
}

#[test]
fn upward_walk_respects_stop_dir() {
    let (_store_tmp, store) = setup_store(&["20.18.0", "22.15.1"], Some("20.18.0"), None);
    let outer = TempDir::new().unwrap();
    let inner = outer.path().join("repo");
    let sub = inner.join("src");
    fs::create_dir_all(&sub).unwrap();

    write_file(&outer.path().join(".node-version"), "22.15.1\n");

    let env = ResolveEnv {
        stop_dir: Some(inner),
        ..ResolveEnv::default()
    };
    let res = resolve_local(&store, &sub, &env).unwrap();
    assert_eq!(res.version.to_string(), "20.18.0");
    assert_eq!(
        res.request.source,
        ResolutionSource::DefaultFile(store.default_file())
    );
}

#[test]
fn engines_node_ranges_match_highest_satisfying() {
    let (_store_tmp, store) = setup_store(
        &[
            "18.20.4", "20.11.0", "20.18.2", "22.12.0", "22.15.1", "24.1.0",
        ],
        None,
        None,
    );
    let proj = TempDir::new().unwrap();

    let cases = [
        (">=20", "24.1.0"),
        ("^22.12.0", "22.15.1"),
        ("20.x || 22.x", "22.15.1"),
        ("20.x", "20.18.2"),
        (">=18 <22", "20.18.2"),
    ];

    for (range, expected) in cases {
        write_file(
            &proj.path().join("package.json"),
            &format!(r#"{{ "engines": {{ "node": "{range}" }} }}"#),
        );
        let res = resolve_local(&store, proj.path(), &ResolveEnv::default()).unwrap();
        assert_eq!(res.version.to_string(), expected, "range {range:?}");
    }
}

#[test]
fn lts_resolution_with_cache_and_offline_even_major_fallback() {
    let proj = TempDir::new().unwrap();

    // Without cache, lts/* picks highest installed even major (22.15.1, NOT 25.0.0).
    let (_tmp_no_cache, store_no_cache) =
        setup_store(&["20.18.0", "22.15.1", "25.0.0"], None, None);
    write_file(&proj.path().join(".nvmrc"), "lts/*\n");
    let res = resolve_local(&store_no_cache, proj.path(), &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "22.15.1");

    // Without cache, lts/jod cannot match and fails under strict policy.
    write_file(&proj.path().join(".nvmrc"), "lts/jod\n");
    let err = resolve_local(&store_no_cache, proj.path(), &ResolveEnv::default()).unwrap_err();
    assert!(matches!(err, ResolveError::VersionNotInstalled { .. }));

    // With cache, lts/iron -> 20, lts/jod -> 22, lts/* -> 22.
    let (_tmp_cache, store_cache) = setup_store(
        &["20.18.0", "22.15.1", "24.1.0"],
        None,
        Some(&[("iron", 20), ("jod", 22)]),
    );
    write_file(&proj.path().join(".nvmrc"), "lts/iron\n");
    let res = resolve_local(&store_cache, proj.path(), &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "20.18.0");

    write_file(&proj.path().join(".nvmrc"), "LTS/Jod\n");
    let res = resolve_local(&store_cache, proj.path(), &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "22.15.1");

    write_file(&proj.path().join(".nvmrc"), "lts/*\n");
    let res = resolve_local(&store_cache, proj.path(), &ResolveEnv::default()).unwrap();
    assert_eq!(res.version.to_string(), "22.15.1");
}

#[test]
fn fallback_policies_strict_minor_major_any() {
    let (_store_tmp, store) = setup_store(
        &["20.18.0", "22.14.2", "22.15.1", "24.1.0"],
        Some("20.18.0"),
        None,
    );
    let proj = TempDir::new().unwrap();

    // Missing exact 22.14.0 with 22.14.2 and 22.15.1 installed.
    write_file(&proj.path().join(".node-version"), "22.14.0\n");

    let strict_err = resolve_local(
        &store,
        proj.path(),
        &ResolveEnv {
            fallback: FallbackPolicy::Strict,
            ..ResolveEnv::default()
        },
    )
    .unwrap_err();
    assert!(matches!(
        strict_err,
        ResolveError::VersionNotInstalled { .. }
    ));

    // minor prefers 22.14.x (22.14.2) over 22.15.1.
    let minor_res = resolve_local(
        &store,
        proj.path(),
        &ResolveEnv {
            fallback: FallbackPolicy::Minor,
            ..ResolveEnv::default()
        },
    )
    .unwrap();
    assert_eq!(minor_res.version.to_string(), "22.14.2");
    assert_eq!(minor_res.fallback_used, Some(FallbackPolicy::Minor));

    // major picks highest 22.x (22.15.1).
    let major_res = resolve_local(
        &store,
        proj.path(),
        &ResolveEnv {
            fallback: FallbackPolicy::Major,
            ..ResolveEnv::default()
        },
    )
    .unwrap();
    assert_eq!(major_res.version.to_string(), "22.15.1");
    assert_eq!(major_res.fallback_used, Some(FallbackPolicy::Major));

    // minor falls back to 22.x when 22.13.x is missing.
    write_file(&proj.path().join(".node-version"), "22.13.0\n");
    let minor_to_major = resolve_local(
        &store,
        proj.path(),
        &ResolveEnv {
            fallback: FallbackPolicy::Minor,
            ..ResolveEnv::default()
        },
    )
    .unwrap();
    assert_eq!(minor_to_major.version.to_string(), "22.15.1");

    // any falls back to default (20.18.0) when 18.0.0 is missing.
    write_file(&proj.path().join(".node-version"), "18.0.0\n");
    let any_res = resolve_local(
        &store,
        proj.path(),
        &ResolveEnv {
            fallback: FallbackPolicy::Any,
            ..ResolveEnv::default()
        },
    )
    .unwrap();
    assert_eq!(any_res.version.to_string(), "20.18.0");
    assert_eq!(any_res.fallback_used, Some(FallbackPolicy::Any));
}

#[test]
fn non_tty_diagnostic_block_is_structured_and_ansi_free() {
    let (_store_tmp, store) = setup_store(&["22.15.1", "24.1.0"], None, None);
    let proj = TempDir::new().unwrap();
    let version_file = proj.path().join(".node-version");
    write_file(&version_file, "22.14.0\n");

    let env = ResolveEnv {
        offline: OfflineMode::Offline,
        fallback: FallbackPolicy::Strict,
        ..ResolveEnv::default()
    };
    let err = resolve_local(&store, proj.path(), &env).unwrap_err();
    let formatted = format_resolve_error(&err, OutputMode::Plain);

    assert!(
        !formatted.contains('\x1b'),
        "must contain zero ANSI escapes: {formatted:?}"
    );
    let expected = format!(
        "nbox: error: node version not installed\n\
         requested: 22.14.0 (from {})\n\
         installed: 24.1.0, 22.15.1\n\
         policy: offline=true fallback=strict\n\
         hint: run `nbox install 22.14.0` on host or set NBOX_FALLBACK=minor",
        version_file.display()
    );
    assert_eq!(formatted, expected);
}

#[test]
fn version_spec_parses_all_supported_formats() {
    assert!(matches!(
        VersionSpec::parse("22.15.1"),
        Ok(VersionSpec::Exact(_))
    ));
    assert!(matches!(
        VersionSpec::parse("v22.15.1"),
        Ok(VersionSpec::Exact(_))
    ));
    assert!(matches!(
        VersionSpec::parse("22"),
        Ok(VersionSpec::PartialMajor(22))
    ));
    assert!(matches!(
        VersionSpec::parse("v22"),
        Ok(VersionSpec::PartialMajor(22))
    ));
    assert!(matches!(
        VersionSpec::parse("22.15"),
        Ok(VersionSpec::PartialMinor {
            major: 22,
            minor: 15
        })
    ));
    assert!(matches!(
        VersionSpec::parse("lts/*"),
        Ok(VersionSpec::LtsLatest)
    ));
    assert!(matches!(
        VersionSpec::parse("LTS/Jod"),
        Ok(VersionSpec::LtsCodename(ref s)) if s == "jod"
    ));
    assert!(matches!(
        VersionSpec::parse(">=20"),
        Ok(VersionSpec::Range(_))
    ));
    assert!(matches!(
        VersionSpec::parse("20.x || 22.x"),
        Ok(VersionSpec::Range(_))
    ));
    assert!(VersionSpec::parse("").is_err());
    assert!(VersionSpec::parse("lts/").is_err());
}
