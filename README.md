# nbox

A sandbox-first, single-binary, zero-hook Node.js version manager written in Rust for modern macOS (27+, `arm64`/`x64`) and modern Linux (`x64`/`arm64`).

`nbox` is built for non-interactive shells, parallel git worktrees, CI runners, and read-only / offline AI coding agent sandboxes. When invoked as `node`, `npm`, or `npx`, it skips CLI parsing entirely, resolves the version using read-only filesystem operations, prepends the resolved version's `bin/` directory to `PATH` to avoid recursive shim hops, and replaces itself directly via POSIX `execve`.

- Zero `unsafe` code (`unsafe_code = "forbid"`)
- Zero shell hooks (`cd` overrides, `eval "$(nbox env)"`, or per-session multishell temp dirs)
- Zero async runtime (`tokio`), OpenSSL, or `liblzma` C dependencies
- Pure-Rust `.tar.gz` decompression + streaming SHA-256 verification + atomic rename
- Structured, ANSI-free non-TTY error diagnostics for coding agents and CI

## Non-Goals

By design, `nbox` does **not**:

- Manage `pnpm`, `yarn`, `bun`, or `packageManager` fields (use standalone `pnpm`).
- Install shell hooks or per-session temp directories.
- Provide plugins, polyglot runtimes, or a task runner.
- Support Windows at all (rejected at compile time; POSIX/Unix `execve` only).

## Requirements

- Modern macOS (27+, `arm64` or `x64`) or modern Linux (`x64` or `arm64`)
- Rust `1.100+` (edition `2024`) to build from source

## Install & Upgrade

### Option 1: Download Prebuilt Binary (GitHub Releases)

Prebuilt archives are published for `darwin-arm64`, `linux-x64`, and `linux-arm64` along with `SHA256SUMS.txt`:

```sh
VERSION="v0.1.0"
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

### Option 2: Build from Source

```sh
git clone https://github.com/lednhatkhanh/nbox.git
cd nbox
cargo build --release
./target/release/nbox init
```

`nbox init` creates `$NBOX_HOME/{bin,shims,versions}`, atomically copies the binary to `$NBOX_HOME/bin/nbox`, creates relative symlinks for `shims/{node,npm,npx} -> ../bin/nbox`, and prints the `PATH` export line for your shell.

Add both `$HOME/.nbox/shims` and `$HOME/.nbox/bin` to `PATH` (putting `shims` first so `node`, `npm`, and `npx` resolve before system/Homebrew binaries):

```sh
# Bash / Zsh (auto-detected from $SHELL, or pass --shell bash|zsh)
export PATH="$HOME/.nbox/shims:$HOME/.nbox/bin:$PATH"

# Fish (--shell fish)
set -gx PATH "$HOME/.nbox/shims" "$HOME/.nbox/bin" $PATH
```

Open a new shell, install your first Node.js version (automatically set as `default`), and verify:

```sh
nbox install lts/*
nbox doctor
```

### Try It in an Isolated Temp Directory

To test `nbox` without touching `$HOME/.nbox` or your shell config:

```sh
export NBOX_HOME="$(mktemp -d)"
./target/release/nbox init
export PATH="$NBOX_HOME/shims:$NBOX_HOME/bin:$PATH"
nbox install lts/*
nbox which
nbox doctor
node -v
```

### Upgrade `nbox`

Re-running `init` atomically replaces `$NBOX_HOME/bin/nbox` while preserving installed versions, `default`, and `lts-cache.json`:

```sh
git pull
cargo build --release
./target/release/nbox init
```

## Using with Zsh & Oh My Zsh

`nbox` requires **no Oh My Zsh plugin, no `eval`, and no `chpwd` hook**—it adds zero shell startup overhead and behaves identically in interactive terminals, scripts, and non-interactive AI agent subshells.

1. Remove any competing Node.js version manager plugins (`nvm`, `fnm`, `asdf`, `mise`, `volta`) from `plugins=(...)` and remove their shell init lines from `~/.zshrc` so they do not override `PATH`.
   - Oh My Zsh's `node` and `npm` utility/completion plugins remain compatible.
2. Put `nbox`'s `PATH` line **near the bottom of `~/.zshrc`**, *after* Homebrew and `source $ZSH/oh-my-zsh.sh`:

```zsh
# Homebrew (if installed)
eval "$(/opt/homebrew/bin/brew shellenv)"

plugins=(git node npm)
source "$ZSH/oh-my-zsh.sh"

# nbox (must come after Homebrew and Oh My Zsh so shims win on PATH)
export PATH="$HOME/.nbox/shims:$HOME/.nbox/bin:$PATH"
```

3. Restart Zsh (or run `exec zsh`) and verify precedence:

```zsh
nbox doctor
sh -c 'command -v node'
```

## Using with `.node-version`, `.nvmrc`, and `.npmrc`

### `.node-version`

Place a single version selector in your repo root (or any package directory in a monorepo). `nbox` walks upward from `cwd` and picks the closest match:

```text
22.15.1
```

Supported formats: exact (`22.15.1`), partial (`22`, `22.15`), `v`-prefixed (`v22.15.1`), LTS (`lts/*`, `lts/jod`), or an npm semver range (`>=20`, `^22.12.0`).

Inside a repo with `.node-version` (or `.nvmrc` / `package.json#engines.node`), run `nbox install` with no argument to install the version required by the project:

```sh
nbox install
nbox which
```

### `.nvmrc`

Same formats as `.node-version`, with blank lines and `#` comments ignored (handy for teams sharing repos with `nvm` users):

```text
# Match Node 22 LTS
lts/jod
```

If both `.node-version` and `.nvmrc` exist in the same directory, `.node-version` takes precedence.

### `.npmrc`

`.npmrc` configures `npm` itself (registries, scopes, auth tokens, cache paths, `engine-strict=true`)—it does **not** select the Node.js version.

`nbox` works transparently with both project-level `.npmrc` and `~/.npmrc`: invoking `npm` or `npx` through `$NBOX_HOME/shims` replaces the process directly via `execve` into the resolved version's `bin/npm` or `bin/npx` with your original working directory, arguments, and environment untouched.

Example combining `.node-version`, `package.json`, and `.npmrc`:

```ini
# .npmrc
engine-strict=true
```

```json
{
  "engines": {
    "node": ">=22.12.0"
  }
}
```

- Run `nbox which` to see which file or env var selected the active version.
- Run `npm config list` to verify `npm` picked up your `.npmrc` settings under the resolved Node version.

## Cleanup & Uninstall

### Remove Unused Node.js Versions

List installed versions and delete any you no longer need:

```sh
nbox ls
nbox rm 20.18.2
```

`nbox rm` requires a strict canonical `X.Y.Z` version (never deletes by partial match). If you remove the version currently set as `default`, switch first:

```sh
nbox default 22
nbox rm 20.18.2
```

### Uninstall `nbox` Completely

`nbox` stores everything inside `$NBOX_HOME` (default `$HOME/.nbox`) and writes no files, hooks, or caches anywhere else.

1. Remove the `export PATH="$HOME/.nbox/shims:$HOME/.nbox/bin:$PATH"` line (or Fish `set -gx PATH ...` line) from `~/.zshrc`, `~/.bashrc`, or `~/.config/fish/config.fish`.
2. Delete `$NBOX_HOME`:

```sh
rm -rf "${NBOX_HOME:-$HOME/.nbox}"
```

If you made `$NBOX_HOME` read-only for sandbox testing, restore write permission before deleting:

```sh
chmod -R u+w "${NBOX_HOME:-$HOME/.nbox}" && rm -rf "${NBOX_HOME:-$HOME/.nbox}"
```

## Directory Layout & Read-Only Contract

Root directory defaults to `$HOME/.nbox` and can be overridden with `NBOX_HOME`.

```text
$NBOX_HOME/
  bin/
    nbox                # Single Rust binary
  shims/
    node -> ../bin/nbox # Symlink (put $NBOX_HOME/shims first on PATH)
    npm  -> ../bin/nbox # Symlink
    npx  -> ../bin/nbox # Symlink
  versions/
    22.15.1/            # Immutable extracted official Node.js tarball
      bin/node
      bin/npm
      bin/npx
    24.1.0/
  default               # Plain text canonical version string (e.g. "22.15.1")
  lts-cache.json        # Optional codename -> major map refreshed on install
```

**Read-only hot path:** When invoked via `shims/{node,npm,npx}`, `nbox` never creates directories, writes files, acquires locks, modifies symlinks, or makes network requests (unless you explicitly opt in with `NBOX_AUTO_INSTALL=1` while `NBOX_OFFLINE` is unset). Mounting `$NBOX_HOME` strictly read-only into macOS Seatbelt, Linux `bwrap`, Docker (`:ro`), or a `chmod 555` directory works with zero errors.

## Version Resolution

Starting at the current working directory, `nbox` walks upward toward `/` (stopping inclusively at `NBOX_STOP_DIR` if set and an ancestor of `cwd`). The first match wins:

| Priority | Source | Formats Supported |
| --- | --- | --- |
| 1 | `NBOX_VERSION` env var | Exact (`22.15.1`), partial (`22`, `22.15`), `v`-prefixed, `lts/*`, `lts/jod`, npm semver ranges |
| 2 | `.node-version` | Single trimmed line (same formats) |
| 3 | `.nvmrc` | Single trimmed line (same formats; blank lines and `#` comments ignored) |
| 4 | `package.json` | `engines.node` npm semver range (e.g. `>=20`, `^22.12.0`, `20.x \|\| 22.x`); skipped if missing or empty |
| 5 | `$NBOX_HOME/default` | Plain version string |

### Local Matching Rules

Installed directories in `$NBOX_HOME/versions` are sorted descending by semver:

- **Exact** (`22.15.1`): matches exact version first.
- **Partial** (`22`, `22.15`) or **range** (`>=20`): picks the highest installed version satisfying the constraint.
- **`lts/*`**: consults `$NBOX_HOME/lts-cache.json` if present; if missing (e.g. offline before any install refresh), matches the highest installed **even** major version.
- **`lts/<codename>`** (case-insensitive, e.g. `lts/jod`): consults `$NBOX_HOME/lts-cache.json`.

## Environment Variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `NBOX_HOME` | `$HOME/.nbox` | Root directory for binary, shims, installed versions, `default`, and `lts-cache.json`. |
| `NBOX_VERSION` | unset | Highest-priority version selector override. |
| `NBOX_OFFLINE` | unset | When set to `1` or `true`, strictly forbids all network access in both shim mode and CLI (overrides `NBOX_AUTO_INSTALL`). |
| `NBOX_FALLBACK` | `strict` | Behavior when a requested version is not installed locally: `strict` (fail), `minor` (exact `22.14.0` → `22.14.x` → `22.x`), `major` (`22.x`), or `any` (`$NBOX_HOME/default`, then highest installed). |
| `NBOX_AUTO_INSTALL` | unset | When set to `1` and `NBOX_OFFLINE` is not `1`, shims automatically install missing versions on demand. |
| `NBOX_STOP_DIR` | unset | Optional ancestor directory where the upward project-file walk stops (inclusive). |
| `NBOX_DIST_URL` | `https://nodejs.org/dist` | Override base URL for `index.json`, tarballs, and `SHASUMS256.txt` (mirrors / local testing). |

## CLI Reference

Only parsed when `argv[0]` is not `node`, `npm`, or `npx`:

| Command | Description |
| --- | --- |
| `nbox init [--shell <bash\|zsh\|fish>]` | Create `$NBOX_HOME/{bin,shims,versions}`, install `$NBOX_HOME/bin/nbox`, link `shims/{node,npm,npx}`, and print the `PATH` export line. |
| `nbox install [SPEC]` | Resolve `SPEC` (or project version file / default if omitted) against `index.json`, download `.tar.gz`, verify SHA-256 against `SHASUMS256.txt`, extract atomically, refresh `lts-cache.json`, and set as `default` when no default exists yet. Respects `NBOX_OFFLINE=1`. |
| `nbox ls [--remote [--lts]] [--limit <N>]` | List installed versions marking `(active)` and `(default)`. With `--remote`, list recent remote releases (default limit: `20`), optionally filtered to `--lts`, marking locally installed ones with `[installed]`. |
| `nbox rm <VERSION>` | Remove `$NBOX_HOME/versions/<VERSION>` (validates strict canonical `X.Y.Z`, warns if still set as `default`). |
| `nbox default [SPEC]` | Print or atomically set `$NBOX_HOME/default` to the highest locally installed version matching `SPEC` (exact, partial like `22`, `lts/*`, `lts/jod`, or range). |
| `nbox which` | Print resolved `node` path, version, and source rule (including `fallback=<policy>` when a fallback was used). |
| `nbox doctor` | Check `$NBOX_HOME` permissions (read-only is accepted for shims), `bin/nbox`, shim symlinks, `PATH` precedence before `/opt/homebrew/bin` and `/usr/local/bin` (and any other `node` on `PATH`), clean `sh -c 'command -v node'` resolution, installed versions, and `default` validity. |
| `nbox exec <VERSION> -- <CMD>...` | Run `<CMD>` with `NBOX_VERSION=<VERSION>` and the resolved version's `bin/` prepended to `PATH`, without mutating any state. |

## Agent-Friendly Diagnostics

`nbox` inspects `stderr.is_terminal()`:

- **TTY:** concise, human-readable message.
- **Non-TTY (coding agents / CI / subshells):** zero ANSI escape codes, no spinners, single structured block:

```text
nbox: error: node version not installed
requested: 22.14.0 (from /path/to/repo/.node-version)
installed: 24.1.0, 22.15.1
policy: offline=true fallback=strict
hint: run `nbox install 22.14.0` on host or set NBOX_FALLBACK=minor
```

**Exit codes:** `127` for missing Node.js version or binary; `1` for general CLI, configuration, or `doctor` errors; `2` for invalid CLI arguments.

## Installer Security & Atomicity

- Always downloads official `.tar.gz` archives (`node-vX.Y.Z-{darwin,linux}-{arm64,x64}.tar.gz`) using `ureq` (`rustls`) and pure-Rust `flate2`.
- Streams the archive directly to a sibling `.tmp-*` file while computing SHA-256 incrementally (no large in-memory buffer limit).
- Fetches `SHASUMS256.txt` and enforces an exact lowercase hex match **before** extraction begins.
- Extracts into a temporary directory while stripping the top-level archive folder, rejecting `..` traversal, absolute paths, unsupported entry types, and symlinks/hardlinks that escape the extraction root.
- Moves the verified directory into `$NBOX_HOME/versions/<VERSION>` via atomic `rename`. Concurrent installs racing to the same version clean up their temp directory and succeed cleanly.
- RAII `Drop` guards remove temp tarballs and extraction directories on any error.

## Development & Verification

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
NO_PROXY=127.0.0.1,localhost cargo test
cargo deny check   # requires cargo-deny; enforces deny.toml
```

> Note: `tests/installer.rs` and parts of `tests/cli.rs` spin up a local loopback HTTP mock server; `NO_PROXY=127.0.0.1,localhost` prevents HTTP proxy environment variables from intercepting `127.0.0.1`.

### Cutting a Release

Bump `version` in `Cargo.toml` (and commit it), then push a matching `v*` tag:

```sh
git tag v0.1.0
git push origin v0.1.0
```

`.github/workflows/release.yml` verifies the tag matches `Cargo.toml`, runs `cargo-deny` and full tests, builds and smoke-tests stripped release binaries for `darwin-arm64`, `linux-x64`, and `linux-arm64`, and publishes the `.tar.gz` archives plus `SHA256SUMS.txt` to GitHub Releases.

See [SPEC.md](SPEC.md) for the original design specification.

## License

MIT
