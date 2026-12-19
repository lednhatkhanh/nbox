# Project Spec: nbox — Sandbox-First Node.js Version Manager in Rust

## 1. Goal & Non-Goals

**Goal:** Build a single-binary, zero-hook Node.js version manager in Rust designed for modern macOS (27+, `arm64`/`x64`) and modern Linux (`x64`/`arm64`), built with Rust `1.100+`, prioritizing reliability inside non-interactive shells, parallel git worktrees, and read-only / offline AI coding agent sandboxes.

**Explicit Non-Goals (Do Not Implement):**

- No pnpm, yarn, bun, or `packageManager` field management (user runs standalone pnpm).
- No shell hooks (`cd` overrides, `eval "$(nbox env)"`, or per-session multishell temp directories).
- No plugin system, polyglot runtimes, or task runner.
- No Windows support at all (compile-time rejected via `compile_error!`; POSIX/Unix `execve` only on modern macOS 27+ and Linux).
- No async runtime (`tokio`) or OpenSSL C dependencies.

## 2. Directory Layout & Read-Only Contract

Root directory defaults to `$HOME/.nbox`, overridable via `NBOX_HOME`.

```text
$NBOX_HOME/
  bin/
    nbox                # Single static Rust binary
  shims/
    node -> ../bin/nbox # Symlink (add $NBOX_HOME/shims first on PATH)
    npm  -> ../bin/nbox # Symlink
    npx  -> ../bin/nbox # Symlink
  versions/
    22.15.1/            # Extracted official Node.js tarball (immutable after install)
      bin/node
      bin/npm
      bin/npx
    24.1.0/
  default               # Plain text file containing one version string, e.g. "22.15.1"
  lts-cache.json        # Optional cached LTS codename -> major version map (updated on install)
```

**Hard Invariant (Read-Only Hot Path):**
When invoked as a shim (`node`, `npm`, or `npx`), `nbox` must never create directories, write files, acquire file locks, modify symlinks, or make network requests (unless explicitly opted in via `NBOX_AUTO_INSTALL=1` and `NBOX_OFFLINE` is unset). Mounting `$NBOX_HOME` strictly read-only into macOS Seatbelt, Linux `bwrap`, or Docker must work with zero errors.

## 3. Hot Path: Multicall `argv[0]` Shim

On startup in `main()`, inspect `std::env::args_os().next()` filename before initializing `clap`:

1. If filename is `node`, `npm`, or `npx`, enter shim mode immediately.
2. Resolve the target Node version (Section 4).
3. Locate `$NBOX_HOME/versions/RESOLVED_VERSION/bin/TOOL`.
4. Prepend `$NBOX_HOME/versions/RESOLVED_VERSION/bin` to `PATH` (prevents recursive shim re-entry and ensures child scripts run the same Node binary without extra shim hops).
5. Replace the current process directly using `std::os::unix::process::CommandExt::exec` with all original arguments preserved untouched.

## 4. Version Resolution & Offline Fallback

Walk upward from `std::env::current_dir()` to filesystem root (stopping at `$HOME` or `/` if configured). First match wins:

| Priority | Source | Format Supported |
| --- | --- | --- |
| 1 | `NBOX_VERSION` env var | Exact (`22.15.1`), partial (`22`, `22.15`), `v`-prefixed, `lts/*`, `lts/jod` |
| 2 | `.node-version` | Single trimmed line (same formats as above) |
| 3 | `.nvmrc` | Single trimmed line (same formats as above; ignore comment lines starting with `#`) |
| 4 | `package.json` | `engines.node` npm semver range (e.g. `>=20`, `^22.12.0`, `20.x \|\| 22.x`) |
| 5 | `$NBOX_HOME/default` | Plain version string |

**Local Matching Rules (against installed dirs in `$NBOX_HOME/versions`):**

- Sort installed versions descending by semver.
- For exact (`22.15.1`): match exact first.
- For partial (`22` or `22.15`) or range (`>=20`): pick the highest installed version satisfying the constraint.
- For `lts/*` or `lts/CODENAME`: consult `$NBOX_HOME/lts-cache.json` if present; if offline and cache is missing, `lts/*` matches the highest installed even major version.

**Sandbox Environment Controls:**

- `NBOX_OFFLINE=1` — strictly forbids all network access (both in shim mode and CLI).
- `NBOX_FALLBACK` — controls behavior when an exact/pinned version is not installed locally:
  - `strict` (default): fail if no installed version satisfies the spec.
  - `minor`: if exact `22.14.0` is missing, match highest installed `22.14.x`, then `22.x`.
  - `major`: if `22.x` is missing, match highest installed `22.x` (same as minor for major pins).
  - `any`: fall back to `$NBOX_HOME/default`, then highest installed version.
- `NBOX_AUTO_INSTALL=1` — optional opt-in for non-sandboxed shells to auto-download missing versions (ignored if `NBOX_OFFLINE=1`).

## 5. Agent-Friendly Error Diagnostics

Detect whether `stderr` is a TTY (`std::io::IsTerminal`).

- **Interactive TTY:** Clean, concise human-readable message.
- **Non-TTY (coding agents / CI / subshells):** Zero ANSI escape codes, no spinners, no multi-line ASCII art. Emit a single structured diagnostic block with everything an agent needs in one shot:

```text
nbox: error: node version not installed
requested: 22.14.0 (from /path/to/repo/.node-version)
installed: 22.15.1, 24.1.0
policy: offline=true fallback=strict
hint: run `nbox install 22.14.0` on host or set NBOX_FALLBACK=minor
```

Exit code: `127` for missing binary/version, `1` for general CLI errors.

## 6. CLI Surface

Only parsed when `argv[0]` is `nbox` (not a shim):

| Command | Behavior |
| --- | --- |
| `nbox init` | Creates `$NBOX_HOME/{bin,shims,versions}`, copies or symlinks current binary if needed, creates `shims/{node,npm,npx}` symlinks, prints the single `PATH` export line for Fish/Zsh/Bash. |
| `nbox install [SPEC]` | Resolves `SPEC` (or reads project version file if omitted) against https://nodejs.org/dist/index.json, downloads `.tar.gz`, verifies SHA-256 against `SHASUMS256.txt`, extracts atomically, and refreshes `lts-cache.json`. Respects `NBOX_OFFLINE=1`. |
| `nbox ls` | Lists installed versions (marks active version for cwd and global default). Add `--remote [--lts]` to list recent remote releases. |
| `nbox rm VERSION` | Removes `$NBOX_HOME/versions/VERSION`. |
| `nbox default [VERSION]` | Prints or sets `$NBOX_HOME/default` (validates version is installed). |
| `nbox which` | Prints the resolved `node` path, resolved version, and exact source rule (env var, file path, or default). |
| `nbox doctor` | Checks `PATH` precedence, verifies shims resolve before `/opt/homebrew/bin/node` or `/usr/local/bin/node` in a clean `sh -c 'command -v node'` subshell, and checks `$NBOX_HOME` permissions. |
| `nbox exec VERSION -- CMD...` | Runs `CMD` with `NBOX_VERSION=VERSION` without mutating any state. |

## 7. Atomic, Pure-Rust Installer

- Always fetch official `.tar.gz` archives (`node-vX.Y.Z-darwin-arm64.tar.gz`, `node-vX.Y.Z-linux-x64.tar.gz`, etc.)—pure Rust decompression, zero `liblzma` C build issues.
- Download tarball to `$NBOX_HOME/versions/.tmp-VERSION-PID.tar.gz` and stream-compute SHA-256 while downloading.
- Fetch https://nodejs.org/dist/vX.Y.Z/SHASUMS256.txt and verify exact hash match before extracting.
- Extract into `$NBOX_HOME/versions/.tmp-VERSION-PID/` (strip the leading archive directory component).
- Atomically move into place via `std::fs::rename` to `$NBOX_HOME/versions/VERSION`. If the target already exists due to a concurrent install race, clean up temp dir and succeed.
- Clean up temp files on any error.

## 8. Rust Tech Stack & Module Layout

Keep dependencies minimal and synchronous:

- `clap` (derive) — CLI parsing (only invoked in non-shim mode)
- `ureq` (with `rustls` + `json`) — sync HTTP client, fast compile, no OpenSSL
- `flate2` + `tar` — `.tar.gz` extraction
- `sha2` + `hex` — SHA-256 verification
- `serde` + `serde_json` — `package.json`, `index.json`, `lts-cache.json`
- `node-semver` — exact npm semver and `engines.node` range matching
- `thiserror` — typed internal errors

```text
src/
  main.rs        # argv[0] multicall dispatch (fast path vs CLI)
  shim.rs        # read-only resolution + PATH prepend + execve
  resolve.rs     # upward directory walk, file parsers, fallback policy
  store.rs       # $NBOX_HOME layout, installed version enumeration, default file
  install.rs     # nodejs.org index fetch, SHA-256 verify, atomic extract + rename
  cli.rs         # clap commands (init, install, ls, rm, default, which, doctor, exec)
  diag.rs        # TTY vs non-TTY agent-friendly error formatting
tests/
  resolution.rs  # precedence, engines.node ranges, .nvmrc comments, fallback policies
  readonly.rs    # chmod 555 on $NBOX_HOME + parallel shim invocations
  installer.rs   # local mock HTTP server verifying SHA-256 mismatch rejection & atomic rename
```

## 9. Implementation & Verification Plan

1. **Phase 1 — Core Resolver & Read-Only Shim:** Implement `store.rs`, `resolve.rs`, `diag.rs`, `shim.rs`, and `main.rs` multicall dispatch. Verify with `tests/resolution.rs` and `tests/readonly.rs` (creating fake executable stub `node` scripts inside a `chmod 555` temp `$NBOX_HOME`, invoking the shim concurrently from multiple threads and via `sh -c`).
2. **Phase 2 — Atomic Installer & Remote Index:** Implement `install.rs` with platform detection (`darwin`/`linux`, `arm64`/`x64`), `SHASUMS256.txt` verification, and atomic rename. Verify with `tests/installer.rs` using a local mock TCP/HTTP server (test valid install, corrupted checksum rejection, and `NBOX_OFFLINE=1` rejection).
3. **Phase 3 — CLI Commands & Doctor:** Implement `cli.rs` (`init`, `install`, `ls`, `rm`, `default`, `which`, `doctor`, `exec`), run `cargo clippy -- -D warnings`, and verify `nbox init` + `nbox which` + `nbox doctor` end-to-end in a fresh temp directory.
