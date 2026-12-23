# Installation, Shell Setup & Uninstall

## Requirements

- **OS & Architecture:** Modern macOS (27+, `arm64` or `x64`) or modern Linux (`x64` or `arm64`).
  - Windows is intentionally unsupported and rejected at compile time (`compile_error!` in `src/lib.rs`).
- **Build from source:** Rust `1.100+` (edition `2024`).

## Install `nbox`

### Option 1: Prebuilt Binary (GitHub Releases)

Prebuilt archives are published for `darwin-arm64`, `linux-x64`, and `linux-arm64` along with `SHA256SUMS.txt`:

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

### Option 2: Build from Source

```sh
git clone https://github.com/lednhatkhanh/nbox.git
cd nbox
cargo build --release
./target/release/nbox init
```

### What `nbox init` Does

`nbox init` prepares `$NBOX_HOME` (default: `$HOME/.nbox`):

1. Creates `$NBOX_HOME/bin`, `$NBOX_HOME/shims`, and `$NBOX_HOME/versions`.
2. Atomically copies the current `nbox` executable to `$NBOX_HOME/bin/nbox` (`0755`), unless it is already running from that exact path.
3. Creates relative symlinks:
   - `$NBOX_HOME/shims/node -> ../bin/nbox`
   - `$NBOX_HOME/shims/npm  -> ../bin/nbox`
   - `$NBOX_HOME/shims/npx  -> ../bin/nbox`
4. Prints the `PATH` export line for `$NBOX_HOME/shims` using the syntax detected from `$SHELL` (or `--shell bash|zsh|fish`).

Add **both** `$HOME/.nbox/shims` and `$HOME/.nbox/bin` to `PATH`, with `shims` first so `node`, `npm`, and `npx` resolve before system or Homebrew binaries and the `nbox` CLI itself is directly invocable.

## Shell Setup

`nbox` needs no shell hooks, no `eval`, and no plugin. One static `PATH` entry works identically across interactive terminals, scripts, and non-interactive subshells (`sh -c`).

### Bash

Add to `~/.bashrc` (and ensure `~/.bash_profile` sources `~/.bashrc` on macOS login shells):

```sh
export PATH="$HOME/.nbox/shims:$HOME/.nbox/bin:$PATH"
```

### Zsh & Oh My Zsh

`nbox` requires **no Oh My Zsh plugin, no `eval`, and no `chpwd` hook**—it adds zero shell startup overhead.

1. Remove competing Node.js version manager plugins (`nvm`, `fnm`, `asdf`, `mise`, `volta`) from `plugins=(...)` and remove their init lines from `~/.zshrc` so they do not override `PATH`.
   - Oh My Zsh's `node` and `npm` utility/completion plugins remain compatible.
2. Add `nbox`'s `PATH` line **near the bottom of `~/.zshrc`**, *after* Homebrew and `source "$ZSH/oh-my-zsh.sh"`:

```zsh
# Homebrew (if installed)
eval "$(/opt/homebrew/bin/brew shellenv)"

plugins=(git node npm)
source "$ZSH/oh-my-zsh.sh"

# nbox (must come after Homebrew and Oh My Zsh so shims win on PATH)
export PATH="$HOME/.nbox/shims:$HOME/.nbox/bin:$PATH"
```

3. Restart Zsh (`exec zsh`) and verify precedence:

```zsh
nbox doctor
sh -c 'command -v node'
```

### Fish

Add to `~/.config/fish/config.fish`:

```fish
set -gx PATH "$HOME/.nbox/shims" "$HOME/.nbox/bin" $PATH
```

### First Node.js Install

Open a new shell (or reload your shell config), install your first Node.js version (automatically set as `default`), and verify:

```sh
nbox install lts/*
nbox doctor
node -v
```

## Try It in an Isolated Temp Directory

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

## Upgrade `nbox`

Re-running `init` atomically replaces `$NBOX_HOME/bin/nbox` while preserving installed versions, `default`, and `lts-cache.json`.

From a prebuilt release, download and verify the new archive as shown above, then run `./nbox init`.

From source:

```sh
git pull
cargo build --release
./target/release/nbox init
```

## Cleanup & Uninstall

### Remove Unused Node.js Versions

List installed versions and delete any you no longer need:

```sh
nbox ls
nbox rm 20.18.2
```

`nbox rm` requires a strict canonical `X.Y.Z` version (never deletes by partial match). If the version is currently configured as `default`, switch first:

```sh
nbox default 22
nbox rm 20.18.2
```

### Uninstall `nbox` Completely

`nbox` stores everything inside `$NBOX_HOME` (default `$HOME/.nbox`) and writes no files, hooks, or caches anywhere else.

1. Remove the `export PATH="$HOME/.nbox/shims:$HOME/.nbox/bin:$PATH"` line (or Fish `set -gx PATH ...` line) from your shell config (`~/.bashrc`, `~/.zshrc`, or `~/.config/fish/config.fish`).
2. Delete `$NBOX_HOME`:

```sh
rm -rf "${NBOX_HOME:-$HOME/.nbox}"
```

If you made `$NBOX_HOME` read-only for sandbox testing, restore write permission before deleting:

```sh
chmod -R u+w "${NBOX_HOME:-$HOME/.nbox}" && rm -rf "${NBOX_HOME:-$HOME/.nbox}"
```
