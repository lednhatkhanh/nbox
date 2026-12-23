# Version Resolution, Project Files & Environment Variables

## Directory Layout

All state lives inside `$NBOX_HOME` (defaults to `$HOME/.nbox`):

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

## Version Resolution Precedence

Starting at the current working directory (`cwd`), `nbox` walks upward toward `/` (stopping inclusively at `NBOX_STOP_DIR` if it is set and is an ancestor of `cwd`). The first match wins:

| Priority | Source | Format & Behavior |
| --- | --- | --- |
| 1 | `NBOX_VERSION` env var | Highest-priority override (trimmed; empty ignored). |
| 2 | `.node-version` | Single first non-empty trimmed line (UTF-8 BOM stripped). |
| 3 | `.nvmrc` | Single first non-empty trimmed line (UTF-8 BOM stripped; blank lines and `#` comments ignored). |
| 4 | `package.json` | `engines.node` npm semver range (UTF-8 BOM stripped; skipped if missing or empty; errors on malformed JSON). |
| 5 | `$NBOX_HOME/default` | Plain version string. |

If both `.node-version` and `.nvmrc` exist in the same directory, `.node-version` takes precedence. If neither specifies a version (e.g., blank or comments only), `nbox` falls through to the next source in the same directory, then continues upward.

## Supported Version Formats

| Format | Examples | Notes |
| --- | --- | --- |
| Exact | `22.15.1`, `v22.15.1`, `V22.15.1` | O(1) fast-path check for `versions/<X.Y.Z>/bin/node`. |
| Partial major | `22`, `v22` | Picks highest installed version with matching major. |
| Partial minor | `22.15`, `v22.15` | Picks highest installed version with matching major and minor. |
| Latest LTS | `lts/*` | Case-insensitive. Consults `lts-cache.json`; if absent, matches highest installed **even** major version. |
| Named LTS | `lts/jod`, `lts/iron` | Case-insensitive codename (ASCII alphanumeric and `-`). Consults `lts-cache.json`. |
| npm semver range | `>=20`, `^22.12.0`, `20.x \|\| 22.x` | Parsed and matched via `node-semver`. |

## Project Files

### `.node-version`

Place a single version selector in your repo root or any package directory in a monorepo:

```text
22.15.1
```

Inside a project with `.node-version` (or `.nvmrc` / `package.json#engines.node`), running `nbox install` with no argument installs the version required by the project:

```sh
nbox install
nbox which
```

### `.nvmrc`

Same formats as `.node-version`, with blank lines and `#` comments ignored:

```text
# Match Node 22 LTS
lts/jod
```

### `package.json#engines.node`

```json
{
  "engines": {
    "node": ">=22.12.0"
  }
}
```

### `.npmrc`

`.npmrc` configures `npm` itself (registries, scopes, auth tokens, cache paths, `engine-strict=true`)—it does **not** select the Node.js version.

`nbox` works transparently with both project-level `.npmrc` and `~/.npmrc`: invoking `npm` or `npx` through `$NBOX_HOME/shims` replaces the process directly via `execve` into the resolved version's `bin/npm` or `bin/npx` with your original working directory, arguments, and environment untouched.

```ini
# .npmrc
engine-strict=true
```

Run `nbox which` to confirm which file or env var selected Node, and `npm config list` to verify `npm` picked up your `.npmrc`.

## Local Matching Rules

1. **Exact-pin fast path:** When the request is an exact `X.Y.Z` and `$NBOX_HOME/versions/<X.Y.Z>/bin/node` exists as a file, `nbox` returns it immediately without scanning `$NBOX_HOME/versions`.
2. **Descending semver scan:** Otherwise, `nbox` enumerates canonical `X.Y.Z` subdirectories in `$NBOX_HOME/versions`, ignores incomplete directories missing `bin/node`, and sorts descending by semver.
3. **LTS lookup:** For `lts/*` or `lts/<codename>`, `nbox` reads `$NBOX_HOME/lts-cache.json`. Corrupt JSON fails explicitly rather than silently falling back. When `lts-cache.json` does not exist yet (for example, offline before any install), `lts/*` matches the highest installed even major version.

## Offline & Fallback Policies

### Offline Mode (`NBOX_OFFLINE`)

Setting `NBOX_OFFLINE=1` or `NBOX_OFFLINE=true` (case-insensitive) strictly forbids all network access in both shim mode and CLI commands (`nbox install`, `nbox ls --remote`). It also overrides and disables `NBOX_AUTO_INSTALL=1`.

### Fallback Policy (`NBOX_FALLBACK`)

Controls what happens when no installed version directly satisfies the requested spec:

| Value | Behavior |
| --- | --- |
| `strict` (default) | Fail immediately with exit code `127`. |
| `minor` | For exact `X.Y.Z`: try highest installed `X.Y.*`, then `X.*`. For partial `X.Y`: try highest installed `X.*`. |
| `major` | For exact `X.Y.Z` or partial `X.Y`: try highest installed `X.*`. |
| `any` | Fall back to `$NBOX_HOME/default` (if installed), otherwise the highest installed version. |

When a fallback is used, `nbox which` reports `source: <origin> (fallback=<policy>)`.

> Note: `minor` and `major` fallbacks only apply to exact and partial-minor specs; partial-major, LTS, and semver-range specs return no match unless satisfied directly or `NBOX_FALLBACK=any`.

### Opt-In Auto-Install (`NBOX_AUTO_INSTALL`)

When `NBOX_AUTO_INSTALL=1` and `NBOX_OFFLINE` is **not** `1`/`true`, shims (`node`, `npm`, `npx`) automatically download and install a missing requested version on demand. This requires write access to `$NBOX_HOME` and network access.

### Opt-In Diagnostic Logging (`NBOX_LOG_FILE`)

Logging is **disabled by default** (zero filesystem activity or allocations on the hot path). Set `NBOX_LOG_FILE` to append one structured JSON Lines (`.jsonl`) record per shim or CLI invocation:

```sh
export NBOX_LOG_FILE="$HOME/.nbox/nbox.jsonl"
```

Each line records schema version (`v`), timestamp (`ts_ms`), `pid`, `nbox_version`, `mode` (`shim` / `cli`), `command`, `outcome` (`ok` / `error`), `exit_code`, `duration_us`, `tty`, `cwd`, and resolution details (`requested`, `source`, `resolved`, `fast_path`, `fallback_used`, `auto_installed`, `offline`, `fallback_policy`, `error`). Command arguments and environment variables are never logged.

- **Fail-open:** I/O errors (for example, inside a read-only sandbox that inherited `NBOX_LOG_FILE`) are silently ignored and never affect `node`, `npm`, `npx`, or `stderr`.
- **Automatic rotation:** When the log file reaches 10 MiB, `nbox` rotates it to `<path>.1` (single-generation) before appending.

## Environment Variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `NBOX_HOME` | `$HOME/.nbox` | Root directory for `bin/nbox`, `shims/`, `versions/`, `default`, and `lts-cache.json`. |
| `NBOX_VERSION` | unset | Highest-priority version selector override. |
| `NBOX_OFFLINE` | unset | When set to `1` or `true` (case-insensitive), strictly forbids all network access in shim and CLI modes (overrides `NBOX_AUTO_INSTALL`). |
| `NBOX_FALLBACK` | `strict` | Missing-version fallback policy: `strict`, `minor`, `major`, or `any`. |
| `NBOX_AUTO_INSTALL` | unset | When set to `1` and `NBOX_OFFLINE` is not active, shims install missing versions on demand. |
| `NBOX_STOP_DIR` | unset | Optional ancestor directory where the upward project-file walk stops (inclusive). Ignored if not an ancestor of `cwd`. |
| `NBOX_DIST_URL` | `https://nodejs.org/dist` | Override base URL for `index.json`, tarballs, and `SHASUMS256.txt` (mirrors or local tests). Only `http://` and `https://` are allowed. |
| `NBOX_LOG_FILE` | unset | Opt-in path for append-only JSONL diagnostic logs (fail-open; rotates at 10 MiB to `<path>.1`). |

Non-UTF-8 values in `NBOX_VERSION`, `NBOX_OFFLINE`, `NBOX_FALLBACK`, or `NBOX_AUTO_INSTALL`, or unrecognized values in `NBOX_FALLBACK`, fail explicitly with exit code `1`.
