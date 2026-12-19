# CLI Reference, Diagnostics & Exit Codes

The `clap`-based CLI is only initialized when `argv[0]` is **not** `node`, `npm`, or `npx`. Invoking `node`, `npm`, or `npx` through `$NBOX_HOME/shims` bypasses CLI parsing completely and enters the read-only shim hot path.

## Commands

### `nbox init [--shell <bash|zsh|fish>]`

Initialize `$NBOX_HOME/{bin,shims,versions}`, atomically copy the current binary to `$NBOX_HOME/bin/nbox`, create relative symlinks `shims/{node,npm,npx} -> ../bin/nbox`, and print the shell `PATH` export line.

- Auto-detects shell syntax from `$SHELL` (`fish`, `zsh`, otherwise `bash`).
- Safely escapes `\`, `"`, `$`, and `` ` `` in double-quoted `PATH` output.
- Re-running `nbox init` upgrades `$NBOX_HOME/bin/nbox` without touching `versions/`, `default`, or `lts-cache.json`.

```sh
nbox init
nbox init --shell fish
```

### `nbox install [SPEC]`

Download, verify SHA-256, and atomically install a Node.js version from `$NBOX_DIST_URL` (default `https://nodejs.org/dist`).

- If `SPEC` is omitted, discovers the requested spec using the [resolution chain](configuration.md#version-resolution-precedence) (`.node-version`, `.nvmrc`, `package.json#engines.node`, or `$NBOX_HOME/default`).
- Refreshes `$NBOX_HOME/lts-cache.json` after resolving the remote index.
- Automatically sets `$NBOX_HOME/default` when no default exists yet.
- Fails immediately if `NBOX_OFFLINE=1` (or `true`).

```sh
nbox install lts/*
nbox install 22.15.1
nbox install lts/jod
nbox install ">=20 <23"
nbox install              # uses project file / default
```

### `nbox ls [--remote [--lts]] [--limit <N>]`

List locally installed versions (descending by semver), marking `(active)` for the current directory and `(default)` for `$NBOX_HOME/default`.

- `--remote`: fetch and list recent releases from `$NBOX_DIST_URL/index.json`, marking locally installed releases with `[installed]`. Respects `NBOX_OFFLINE`.
- `--lts`: filter remote output to LTS releases only (requires `--remote`).
- `--limit <N>`: maximum number of remote releases to display (default: `20`).

```sh
nbox ls
nbox ls --remote
nbox ls --remote --lts --limit 10
```

### `nbox rm <VERSION>`

Remove `$NBOX_HOME/versions/<VERSION>`.

- Requires a strict canonical `X.Y.Z` version (leading `v`/`V` is stripped; partial matches like `22` are rejected).
- Prints a warning to `stderr` if the removed version is still configured in `$NBOX_HOME/default`.

```sh
nbox rm 20.18.2
```

### `nbox default [SPEC]`

Print or atomically update `$NBOX_HOME/default`.

- With no argument: prints the current default version string (exits `1` if unset).
- With `SPEC`: resolves `SPEC` (exact, partial like `22`, `lts/*`, `lts/jod`, or semver range) against locally installed versions and atomically writes the highest matching canonical version.

```sh
nbox default
nbox default 22
nbox default lts/*
```

### `nbox which`

Print the resolved `node` binary path, concrete version, and source rule. When a fallback policy was used, appends `(fallback=<policy>)`.

```text
/Users/you/.nbox/versions/22.15.1/bin/node
version: 22.15.1
source: /path/to/repo/.node-version
```

With fallback active:

```text
/Users/you/.nbox/versions/22.15.1/bin/node
version: 22.15.1
source: /path/to/repo/.node-version (fallback=minor)
```

### `nbox doctor`

Run a read-only diagnostic check of the local installation and `PATH` configuration:

| Check | What It Verifies |
| --- | --- |
| `home_permissions` | `$NBOX_HOME` is a directory with read + traverse (`0500`). Read-only (`0555`) is explicitly reported as `OK` for shims. |
| `nbox_bin` | `$NBOX_HOME/bin/nbox` exists and is executable. |
| `shim_node`, `shim_npm`, `shim_npx` | Each shim is a symlink pointing to `../bin/nbox`. |
| `path_precedence` | `$NBOX_HOME/shims` is on `PATH` ahead of `/opt/homebrew/bin/node`, `/usr/local/bin/node`, and any other executable `node` on `PATH`. |
| `subshell_command_v` | `sh -c 'command -v node'` resolves to `$NBOX_HOME/shims/node`. |
| `installed_versions` & `default` | Lists installed versions (warns if none) and verifies `$NBOX_HOME/default`, if set, points to a valid installed canonical version. |

### `nbox exec <VERSION> -- <CMD>...`

Resolve `<VERSION>` locally, set `NBOX_VERSION=<VERSION>`, prepend the resolved version's `bin/` directory to `PATH`, and replace the process with `<CMD>` via `execve` without mutating any files or state.

```sh
nbox exec 20 -- node -v
nbox exec lts/jod -- npm test
```

## Diagnostics (TTY vs Non-TTY)

`nbox` inspects `std::io::stderr().is_terminal()` and never emits ANSI escape codes, spinners, or ASCII art on non-TTY streams. `clap`'s `color` feature is disabled.

### Interactive TTY

Concise single-line messages on `stderr`:

```text
nbox: node 22.14.0 (from /path/to/repo/.node-version) is not installed (installed: 24.1.0, 22.15.1). run `nbox install 22.14.0` on host or set NBOX_FALLBACK=minor
```

### Non-TTY (Coding Agents, CI & Subshells)

Single structured key-value block with everything needed to diagnose and recover in one shot:

**Version not installed (exit `127`):**

```text
nbox: error: node version not installed
requested: 22.14.0 (from /path/to/repo/.node-version)
installed: 24.1.0, 22.15.1
policy: offline=true fallback=strict
hint: run `nbox install 22.14.0` on host or set NBOX_FALLBACK=minor
```

**No version configured (exit `127`):**

```text
nbox: error: no node version configured
installed: 24.1.0, 22.15.1
policy: offline=true fallback=strict
hint: run `nbox default 24.1.0` or set NBOX_VERSION
```

**Tool binary missing inside an installed version directory (exit `127`):**

```text
nbox: error: tool binary not found
tool: npm
version: 22.15.1
expected: /path/to/.nbox/versions/22.15.1/bin/npm
hint: reinstall with `nbox rm 22.15.1 && nbox install 22.15.1`
```

## Exit Codes

| Code | Meaning |
| --- | --- |
| `0` | Success. |
| `1` | General CLI, I/O, network, corrupt-file, config validation, or `doctor` error. |
| `2` | Invalid CLI arguments (returned by `clap`). |
| `127` | Missing Node.js version, no version configured, missing tool binary, or failed `execve`. |
