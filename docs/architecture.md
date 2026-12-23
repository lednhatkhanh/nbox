# Architecture, Security Model & Development

## Multicall `argv[0]` Hot Path

`nbox` compiles to a single binary invoked under two roles:

1. **Shim mode** (`argv[0]` filename is `node`, `npm`, or `npx`): handled in `src/main.rs` *before* `clap` is initialized.
2. **CLI mode** (any other `argv[0]`): parses subcommands via `Cli::try_parse()`.

In shim mode, `src/shim.rs`:

1. Reads `NBOX_HOME`, `NBOX_VERSION`, `NBOX_OFFLINE`, `NBOX_FALLBACK`, `NBOX_AUTO_INSTALL`, and `NBOX_STOP_DIR` (failing explicitly on invalid values or non-UTF-8).
2. Resolves the target canonical version read-only (O(1) exact-pin check when `versions/<X.Y.Z>/bin/node` exists).
3. Verifies `$NBOX_HOME/versions/<X.Y.Z>/bin/<tool>` exists.
4. Prepends `$NBOX_HOME/versions/<X.Y.Z>/bin` to `PATH` (deduplicated if already first, never leaving a trailing `:`), preventing recursive shim re-entry and ensuring spawned child processes invoke the same Node.js binary directly.
5. Replaces the current process via POSIX `execve` (`CommandExt::exec`) with original arguments, `cwd`, and environment intact—zero wrapper process left behind.

## Module Map

| Path | Responsibility |
| --- | --- |
| `src/lib.rs` | Crate root; rejects non-macOS/non-Linux targets at compile time. |
| `src/main.rs` | Multicall `argv[0]` dispatch before `clap` initializes. |
| `src/shim.rs` | Read-only resolution, deduplicated `PATH` prepend, `execve`, optional online-only `NBOX_AUTO_INSTALL=1`. |
| `src/resolve.rs` | Version spec parsing, upward directory walk, O(1) exact-pin fast path, offline/fallback policies. |
| `src/store.rs` | `$NBOX_HOME` layout, canonical `X.Y.Z` validation, descending installed version enumeration, `LtsCache`, atomic file writes with `TempFileGuard`. |
| `src/install.rs` | Bounded `ureq` HTTP client, streaming SHA-256 verification, hardened pure-Rust `.tar.gz` extraction, atomic `rename`. |
| `src/cli.rs` | `clap` derive CLI (`init`, `install`, `ls`, `rm`, `default`, `which`, `doctor`, `exec`). |
| `src/diag.rs` | TTY vs non-TTY diagnostic formatting and exit code mapping. |
| `src/log.rs` | Opt-in, fail-open JSONL logger (`NBOX_LOG_FILE`) with 10 MiB rotation. |
| `tests/resolution.rs` | Precedence, `engines.node` ranges, `.nvmrc` comments, fallback policies. |
| `tests/readonly.rs` | `chmod 555` `$NBOX_HOME` and parallel shim invocations. |
| `tests/installer.rs` | Local mock HTTP server verifying install, SHA-256 mismatch rejection, concurrent race, and offline rejection. |
| `tests/cli.rs` | End-to-end CLI command tests. |
| `tests/logging.rs` | Opt-in JSONL logging, fast-path/fallback fields, fail-open read-only behavior, and rotation. |
| `tests/security.rs` | Path traversal, symlink/hardlink escape, mode-bit stripping, conflicting `SHASUMS256.txt`, size-bound tests. |
| `tests/agent_sandbox.rs` | Non-TTY diagnostic structure, zero ANSI escapes, exit codes, sandboxed env tests. |
| `tests/common/mod.rs` | Shared test fixtures and `run_output` helper (handles Linux `ETXTBSY` under parallel threads). |

## Installer Security & Atomicity

`nbox` installs official `.tar.gz` archives (`node-vX.Y.Z-{darwin,linux}-{arm64,x64}.tar.gz`) using pure-Rust crates (`ureq` with `rustls`, `flate2`, `tar`, `sha2`, `hex`). No OpenSSL, `liblzma`, or async runtime is linked.

### Transport & Resource Bounds

- **Allowed schemes:** `http://` and `https://` only.
- **Explicit timeouts:** `15s` connect, `30s` response, `300s` global.
- **Size & entry caps:**
  - `64 MiB` max for `index.json` and `SHASUMS256.txt`
  - `512 MiB` max compressed `.tar.gz` download
  - `1 GiB` max total extracted bytes
  - `100,000` max archive entries

### Verification & Archive Hardening

- Streams downloads directly to a sibling temp file while computing SHA-256 incrementally.
- Fetches `SHASUMS256.txt` and enforces an exact lowercase hex match **before** extraction begins. Fails closed if `SHASUMS256.txt` contains conflicting duplicate entries for the same archive.
- Validates canonical `X.Y.Z` versions before touching the filesystem.
- Strips the top-level archive directory component and rejects:
  - `..` path traversal and absolute paths
  - Symlink ancestor components
  - Symlinks and hardlinks that escape the extraction root
  - Special tar entry types (devices, FIFOs, etc.)
- Strips special mode bits (`0o7000`, setuid/setgid/sticky) on extracted entries.

### Atomic Placement & Cleanup

- Extracts into a sibling temporary directory under `$NBOX_HOME/versions/` and moves into `$NBOX_HOME/versions/<VERSION>` via atomic `fs::rename`.
- If a concurrent install already placed `<VERSION>`, cleans up the temporary directory and succeeds.
- Persistent metadata writes (`default`, `lts-cache.json`) and `nbox init` binary copies use temp sibling + `sync_all` + `fs::rename`.
- RAII `TempFileGuard` / temp directory guards remove incomplete artifacts on any error.

## Code & Dependency Guardrails

- **Zero `unsafe`:** `unsafe_code = "forbid"` in `Cargo.toml`. Process environment is never mutated (`std::env::set_var`/`remove_var` are never called).
- **Strict Clippy lints:** `all`, `pedantic`, `nursery`, plus `unwrap_used`, `expect_used`, `panic`, `indexing_slicing`, `unreachable`, `exit`, `todo`, `unimplemented`, and `dbg_macro` denied in CI via `-D warnings`.
- **Dependency policy (`deny.toml`):** Enforces approved permissive licenses, denies yanked crates and wildcard versions, restricts sources to crates.io, and bans:
  - `openssl-sys`, `native-tls`
  - `tokio`, `async-std`
  - `lzma-sys`, `xz2`, `libz-sys`, `xattr`
- **Release profile:** `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "abort"`.

## Development & Verification

Run the full check suite before opening a PR or pushing:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
NO_PROXY=127.0.0.1,localhost cargo test --locked --all-targets
cargo deny check   # requires cargo-deny; enforces deny.toml
```

> `NO_PROXY=127.0.0.1,localhost` prevents HTTP proxy environment variables from intercepting the local loopback mock server used in `tests/installer.rs` and `tests/cli.rs`.

## CI & Releases

- **CI (`.github/workflows/ci.yml`):** Runs `Format, Clippy & Docs`, `Test (ubuntu-latest)` and `Test (macos-latest)` (including release build + smoke test), `MSRV Check (1.100)`, and `Dependency Audit (cargo-deny)`.
- **Live Smoke (`.github/workflows/live-smoke.yml`):** Runs manually (`workflow_dispatch`) and weekly (Mondays 04:00 UTC) against real `https://nodejs.org/dist` on `macos-latest`, `ubuntu-latest`, and `ubuntu-24.04-arm`, including read-only (`chmod -R a-w`) + `NBOX_OFFLINE=1` verification.
- **Release (`.github/workflows/release.yml`):** Triggered by pushing a `v*` tag matching `Cargo.toml`:
  1. Verifies the tag matches `Cargo.toml` and runs `cargo-deny`.
  2. Runs tests, builds, and smoke-tests stripped release binaries for `darwin-arm64`, `linux-x64`, and `linux-arm64`.
  3. Generates `SHA256SUMS.txt` and publishes the release via `gh release create`.

### Cutting a Release

Bump `version` in `Cargo.toml`, commit it via PR to `main`, then push the matching tag:

```sh
git tag v0.2.0
git push origin v0.2.0
```
