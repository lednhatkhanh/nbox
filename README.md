# nbox

**A sandbox-first, single-binary, zero-hook Node.js version manager written in Rust.**

Built for non-interactive shells, parallel git worktrees, CI runners, and read-only / offline AI coding agent sandboxes on modern macOS (27+, `arm64`/`x64`) and Linux (`x64`/`arm64`).

[![CI](https://github.com/lednhatkhanh/nbox/actions/workflows/ci.yml/badge.svg)](https://github.com/lednhatkhanh/nbox/actions/workflows/ci.yml)
[![Live Smoke](https://github.com/lednhatkhanh/nbox/actions/workflows/live-smoke.yml/badge.svg)](https://github.com/lednhatkhanh/nbox/actions/workflows/live-smoke.yml)
[![Release](https://img.shields.io/github/v/release/lednhatkhanh/nbox)](https://github.com/lednhatkhanh/nbox/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.100+](https://img.shields.io/badge/rust-1.100%2B-orange.svg)](Cargo.toml)
[![Zero Unsafe](https://img.shields.io/badge/unsafe-forbidden-brightgreen.svg)](Cargo.toml)

---

## Why `nbox`?

Most Node.js version managers assume an interactive shell, a writable home directory, and live internet access. That breaks down fast in modern workflows:

- **AI coding agent sandboxes** (`bwrap`, macOS Seatbelt, Docker `:ro`) crash on managers that write lockfiles, caches, or multishell temp directories.
- **Non-interactive subshells** (`sh -c 'npm test'`, IDE tasks, scripts) never run `cd` hooks or `eval "$(...)"` shell initializers.
- **Parallel git worktrees** collide when managers mutate global symlinks or session state.
- **Zero-trust / offline CI** needs strict checksum verification, zero accidental network calls, and machine-readable failures.

`nbox` takes a minimal, deterministic approach: **one Rust binary, static `PATH` symlinks, a strictly read-only hot path, and direct POSIX `execve`.**

| Capability | `nbox` | Shell-hook managers (`nvm`, `fnm`) | Writable-store managers (`volta`, `mise`) |
| --- | --- | --- | --- |
| Shell hooks / `eval` required | **None** | Yes (`cd` hook / `eval` init) | Optional or shell activation |
| Works in `sh -c` non-interactive shells | **Yes (always)** | Only if manually activated | Depends on shim / `PATH` setup |
| Strictly read-only `$NBOX_HOME` (`:ro` / `0555`) | **Yes (zero writes or locks)** | Multishell / state dirs often needed | Often expects writable cache/state |
| Parallel git worktrees with zero lock contention | **Yes** | Per-shell env isolation | Shared shim/store state |
| Direct POSIX `execve` (no wrapper process) | **Yes (zero recursive shim hops)** | Varies | Wrapper / shim indirection |
| Structured, ANSI-free non-TTY errors | **Yes (single block, exit `127`)** | Human-oriented text | Human-oriented text |
| C deps (`OpenSSL`, `liblzma`) / async runtime | **None (pure Rust + `rustls`)** | Varies | Varies |

## How It Works

When invoked as `node`, `npm`, or `npx`, `nbox` skips `clap` completely, resolves the target version using read-only filesystem checks, prepends that version's `bin/` directory to `PATH` (preventing recursive shim hops), and replaces itself via POSIX `execve`:

```mermaid
flowchart LR
  A["sh / agent runs node, npm, or npx"] --> B["$NBOX_HOME/shims/{node,npm,npx}"]
  B --> C["multicall argv[0] dispatch (skips clap)"]
  C --> D["Read-only resolve (O(1) exact-pin fast path)"]
  D --> E["Deduplicated prepend versions/X.Y.Z/bin to PATH"]
  E --> F["POSIX execve into real Node binary"]
```

## Quick Start

### 1. Install `nbox`

Download a prebuilt binary from [GitHub Releases](https://github.com/lednhatkhanh/nbox/releases) (`darwin-arm64`, `linux-x64`, `linux-arm64`):

```sh
VERSION="v0.2.0"
PLATFORM="darwin-arm64" # or linux-x64 / linux-arm64
BASE="https://github.com/lednhatkhanh/nbox/releases/download/${VERSION}"
ARCHIVE="nbox-${VERSION}-${PLATFORM}.tar.gz"

curl -fsSLO "${BASE}/${ARCHIVE}"
curl -fsSLO "${BASE}/SHA256SUMS.txt"

# Verify checksum (macOS: shasum, Linux: sha256sum)
grep " ${ARCHIVE}\$" SHA256SUMS.txt | shasum -a 256 -c -
# grep " ${ARCHIVE}\$" SHA256SUMS.txt | sha256sum -c -

tar -xzf "${ARCHIVE}"
./nbox init
rm -f nbox "${ARCHIVE}" SHA256SUMS.txt
```

Or build from source with Rust `1.100+`:

```sh
git clone https://github.com/lednhatkhanh/nbox.git
cd nbox
cargo build --release
./target/release/nbox init
```

### 2. Add `shims` and `bin` to `PATH`

No plugin, no `eval`, no `chpwd` hook—just put `$HOME/.nbox/shims` ahead of Homebrew and system Node binaries:

```sh
# Bash / Zsh (near the bottom of ~/.bashrc or ~/.zshrc)
export PATH="$HOME/.nbox/shims:$HOME/.nbox/bin:$PATH"

# Fish (~/.config/fish/config.fish)
set -gx PATH "$HOME/.nbox/shims" "$HOME/.nbox/bin" $PATH
```

### 3. Install Node.js & Verify

```sh
nbox install lts/*
nbox doctor
node -v
```

See [docs/installation.md](docs/installation.md) for Oh My Zsh setup, isolated temp-dir testing, upgrading, and complete uninstall.

## Highlights

### Read-Only & Offline Sandboxes

Pre-install versions on the host, then mount `$NBOX_HOME` read-only (`:ro` or `chmod -R a-w`) inside Docker, macOS Seatbelt, or Linux `bwrap` with zero writes, locks, or network calls:

```sh
docker run --rm \
  -v "$HOME/.nbox:/nbox:ro" \
  -v "$PWD:/workspace" \
  -w /workspace \
  -e NBOX_HOME=/nbox \
  -e PATH="/nbox/shims:/nbox/bin:/usr/local/bin:/usr/bin:/bin" \
  -e NBOX_OFFLINE=1 \
  -e NBOX_FALLBACK=minor \
  -e NBOX_STOP_DIR=/workspace \
  your-image:latest \
  sh -c 'node -v && npm test'
```

More recipes: [docs/sandboxes.md](docs/sandboxes.md).

### Agent-Friendly Diagnostics

`nbox` inspects `stderr.is_terminal()`. When non-interactive (coding agents, CI, subshells), it emits zero ANSI escape codes and gives everything needed to diagnose and recover in one shot:

```text
nbox: error: node version not installed
requested: 22.14.0 (from /path/to/repo/.node-version)
installed: 24.1.0, 22.15.1
policy: offline=true fallback=strict
hint: run `nbox install 22.14.0` on host or set NBOX_FALLBACK=minor
```

Exit codes: `0` ok, `1` config/CLI/`doctor` error, `2` invalid arguments, `127` missing version or binary. Details: [docs/cli.md](docs/cli.md).

### Automatic Project Resolution

Walks upward from `cwd` (stopping inclusively at `NBOX_STOP_DIR` if set). First match wins:

`NBOX_VERSION` → `.node-version` → `.nvmrc` → `package.json#engines.node` → `$NBOX_HOME/default`

Supports exact (`22.15.1`), `v`-prefixed (`v22.15.1`), partial (`22`, `22.15`), LTS (`lts/*`, `lts/jod`), and npm semver ranges (`>=20`, `^22.12.0`). Full rules & env vars: [docs/configuration.md](docs/configuration.md).

### Hardened, Pure-Rust Installer

- **Zero `unsafe` code** (`unsafe_code = "forbid"`) and zero C dependencies (`rustls` + pure-Rust `flate2` + `tar` + `sha2`).
- **Fail-closed SHA-256 verification** against `SHASUMS256.txt` streamed during download *before* extraction starts.
- **Archive hardening**: rejects traversal, absolute paths, symlink ancestors, escaping symlinks/hardlinks, special entry types, and strips `0o7000` mode bits.
- **Atomic placement**: extracts into a sibling temp dir, verifies, and moves into `$NBOX_HOME/versions/<VERSION>` via atomic `rename` with concurrent-race handling and RAII cleanup.

Details: [docs/architecture.md](docs/architecture.md).

## Documentation

| Guide | Contents |
| --- | --- |
| [Installation & Shell Setup](docs/installation.md) | Prebuilt binaries, building from source, Bash / Zsh / Oh My Zsh / Fish, upgrading, uninstall |
| [Configuration & Resolution](docs/configuration.md) | Directory layout, resolution precedence, `.node-version` / `.nvmrc` / `.npmrc`, offline & fallback policies, env vars |
| [CLI Reference & Diagnostics](docs/cli.md) | Every subcommand (`init`, `install`, `ls`, `rm`, `default`, `which`, `doctor`, `exec`), TTY vs non-TTY output, exit codes |
| [Sandboxes, Docker & Worktrees](docs/sandboxes.md) | Read-only `:ro` Docker mounts, Seatbelt / `bwrap` agent policies, parallel worktrees, CI verification |
| [Architecture & Security](docs/architecture.md) | Multicall hot path, module map, installer bounds & hardening, `cargo-deny` policy, dev checks, releasing |
| [Original Design Spec](SPEC.md) | Initial project specification |

## Non-Goals

By design, `nbox` does **not**:

- Manage `pnpm`, `yarn`, `bun`, or `packageManager` fields (use standalone `pnpm`).
- Install shell hooks (`cd` overrides, `eval`) or per-session multishell temp directories.
- Provide plugins, polyglot runtimes, or a task runner.
- Support Windows (rejected at compile time; POSIX/Unix `execve` only).

## License

[MIT](LICENSE)
