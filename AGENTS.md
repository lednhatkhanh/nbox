# AGENTS.md

Engineering rules and invariants for coding agents working on `nbox`.

## Scope & Target Platforms

- Single-binary, zero-hook Node.js version manager in Rust (edition `2024`, MSRV `1.100`).
- Supported targets: modern macOS (27+, `arm64`/`x64`) and modern Linux (`x64`/`arm64`). Windows is rejected at compile time (`compile_error!` in `src/lib.rs`).
- Non-goals (do not add): `pnpm`/`yarn`/`bun`/`packageManager` management, shell hooks (`cd` overrides, `eval`, multishell temp dirs), plugins, polyglot runtimes, task runners, async runtimes (`tokio`), OpenSSL, or `liblzma`/`xz2`.

## Module Map

- `src/main.rs` — multicall `argv[0]` dispatch (`node`/`npm`/`npx` → `shim::run`, else `cli::run`) before `clap` initializes.
- `src/shim.rs` — read-only resolution, deduplicated `PATH` prepend, `execve` replacement, optional online-only `NBOX_AUTO_INSTALL=1`.
- `src/resolve.rs` — version spec parsing, upward directory walk (`NBOX_VERSION` → `.node-version` → `.nvmrc` → `package.json#engines.node` → `$NBOX_HOME/default`), O(1) exact-pin fast path, offline/fallback policies.
- `src/store.rs` — `$NBOX_HOME` layout, canonical `X.Y.Z` validation, descending installed version enumeration (ignores incomplete dirs missing `bin/node`), `LtsCache`, atomic file writes with `TempFileGuard`.
- `src/install.rs` — bounded `ureq` HTTP agent (`http://`/`https://` only, explicit timeouts), streaming SHA-256 verification against `SHASUMS256.txt` (fails closed on conflicting duplicates), zip-slip/symlink/hardlink/mode-bit hardening, atomic `rename` with concurrent-race handling.
- `src/cli.rs` — `clap` derive CLI using `Cli::try_parse()` (`init`, `install`, `ls`, `rm`, `default`, `which`, `doctor`, `exec`).
- `src/diag.rs` — TTY vs non-TTY diagnostic formatting (zero ANSI escapes on non-TTY, structured key-value lines).
- `src/log.rs` — opt-in, fail-open JSONL diagnostic logging (`NBOX_LOG_FILE`, disabled by default, 10 MiB single-generation rotation).
- `tests/` — `resolution.rs`, `readonly.rs`, `installer.rs`, `cli.rs`, `logging.rs`, `security.rs`, `agent_sandbox.rs`, shared `common/mod.rs`.

## Hard Invariants

1. **Read-only shim hot path:** `node`/`npm`/`npx` invocations must never create directories, write files, acquire locks, modify symlinks, or make network calls unless `NBOX_AUTO_INSTALL=1` and `NBOX_OFFLINE` is not `1`/`true`.
2. **Zero `unsafe`:** `unsafe_code = "forbid"` is enforced in `Cargo.toml`. Never call `std::env::set_var` or `std::env::remove_var`; pass `ResolveEnv` structs or `Command::env`/`env_remove`.
3. **Dependencies:** Keep dependencies minimal and synchronous. `deny.toml` enforces licenses, yanked crates, crates.io-only sources, and bans `openssl-sys`, `native-tls`, `tokio`, `async-std`, `lzma-sys`, `xz2`, `libz-sys`, and `xattr`.
4. **Installer security:** Always validate canonical `X.Y.Z` versions, verify SHA-256 before extraction, reject path traversal / absolute paths / symlink ancestors / escaping links / special tar entries, strip `0o7000` mode bits, enforce download/extraction size bounds, and clean up temp files via RAII `Drop` guards.
5. **Atomicity & escaping:** Use temp sibling + `sync_all` + `fs::rename` for persistent state writes. Escape `\`, `"`, `$`, and `` ` `` when emitting double-quoted shell lines. Never emit a trailing `:` in `PATH`.

## Error Handling Rules

- Strict clippy lints in `Cargo.toml` deny (under `-D warnings`): `unwrap_used`, `expect_used`, `panic`, `indexing_slicing`, `unreachable`, `exit`, `todo`, `unimplemented`, `dbg_macro`.
- In `src/`, return typed `thiserror` errors or explicit `ExitCode`s; use `.first()`, `.get()`, and `Cli::try_parse()` instead of indexing, panicking, or `std::process::exit`.
- Never silently swallow meaningful errors (e.g., non-UTF-8 env vars, corrupt `lts-cache.json`, unreadable `default` file). Report failures explicitly on `stderr`.
- Keep exit codes consistent: `127` for missing Node.js version/binary, `1` for general/config/corrupt-file errors, `2` for CLI argument parse errors (from `clap`).
- Keep non-TTY diagnostics single-shot, structured, and ANSI-free. Do not enable `clap`'s `color` feature.

## Comment Rules

- Do **not** write narrating or obvious comments explaining *what* the code does.
- Express intent through clear names, types, and named constants instead of comments.
- Only add a comment when the code cannot express the reason: a non-obvious invariant, concurrency race, security requirement, or OS/platform quirk (e.g., Linux `ETXTBSY`).
- Public items keep concise `///` doc comments (`missing_docs = "warn"`).

## Testing & Verification

- Use `common::run_output(&mut cmd)` in integration tests when spawning freshly written test executables to avoid Linux `ETXTBSY` races under parallel test threads.
- Symlink `bin/nbox` to `env!("CARGO_BIN_EXE_nbox")` in test fixtures when not specifically testing `nbox init`'s binary copy.
- Always set `NO_PROXY=127.0.0.1,localhost` when running tests that hit local mock HTTP servers.
- Run before pushing:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps
NO_PROXY=127.0.0.1,localhost cargo test --locked --all-targets
cargo deny check
```

## CI Notes

- `.github/workflows/ci.yml` runs `lint`, `test` (`ubuntu-latest` + `macos-latest`, including release build and smoke test), `msrv` (`1.100`), and `audit` (`cargo-deny`) with `Swatinem/rust-cache@v2` and `actions/checkout@v7`.
- `.github/workflows/release.yml` triggers on `v*` tags matching `Cargo.toml`, runs `cargo-deny` and tests, builds/smoke-tests `darwin-arm64`, `linux-x64`, and `linux-arm64` release binaries, and publishes `.tar.gz` archives + `SHA256SUMS.txt` to GitHub Releases via `gh release create`.
- `.github/workflows/live-smoke.yml` runs manually (`workflow_dispatch`) and weekly (Mondays 04:00 UTC) against real `https://nodejs.org/dist` on `macos-latest`, `ubuntu-latest`, and `ubuntu-24.04-arm`, including read-only (`chmod -R a-w`) + `NBOX_OFFLINE=1` verification.
- Release builds use `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "abort"`.
