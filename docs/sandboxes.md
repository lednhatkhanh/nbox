# AI Agent Sandboxes, Docker, Worktrees & CI

Traditional Node.js version managers break in predictable ways inside automated environments:

- **Shell hooks** (`cd` overrides, `chpwd`, `eval "$(...)"`) never run in non-interactive subshells like `sh -c 'npm test'`.
- **Writable stores & locks** fail with `EROFS` or `EACCES` when mounted read-only inside Docker, macOS Seatbelt, or Linux `bwrap`.
- **Per-session multishell temp dirs** leak state or fail when temp paths are restricted or shared across parallel processes.
- **Unbounded auto-downloads** hang or fail unpredictably in offline sandboxes.

`nbox` eliminates all four failure modes by design.

## The Read-Only Hot Path Contract

When invoked via `shims/{node,npm,npx}`, `nbox`:

- **Never** creates directories.
- **Never** writes files or caches.
- **Never** acquires file locks.
- **Never** modifies symlinks.
- **Never** makes network requests (unless you explicitly opt in with `NBOX_AUTO_INSTALL=1` while `NBOX_OFFLINE` is not `1`/`true`).

Mounting `$NBOX_HOME` strictly read-only (`:ro` or `chmod -R a-w` / `0555`) works with zero errors under parallel invocations.

## Recipes

### Docker / OCI Containers (`:ro` Bind Mount)

Pre-install Node.js versions once on the host (or in a builder image layer), then mount `$NBOX_HOME` read-only into runtime or agent containers:

```sh
# On the host
nbox install 22.15.1
nbox install 20.19.0
nbox default 22.15.1

# Inside container (read-only + offline + safe minor fallback)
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

> Make sure the mounted `bin/nbox` and `versions/*/bin/node` match the container's OS and architecture (e.g., `linux-arm64` or `linux-x64`).

### AI Coding Agent Sandboxes (Seatbelt / `bwrap`)

Recommended sandbox policy for coding agents (macOS Seatbelt or Linux bubblewrap):

1. Grant **read-only + execute** access to `$NBOX_HOME`.
2. Prepend `$NBOX_HOME/shims:$NBOX_HOME/bin` to the agent's `PATH`.
3. Set:
   - `NBOX_OFFLINE=1` — guarantees zero network calls even if a script or tool tries to trigger an install.
   - `NBOX_STOP_DIR=/path/to/repo` — prevents walking above the sandboxed workspace into host dotfiles.
   - `NBOX_FALLBACK=strict` (default) for exact reproducibility, or `NBOX_FALLBACK=minor` if the repo pins patch versions that may lag behind the pre-installed patch on the host.

When a requested version is missing, the agent gets an ANSI-free, single-shot diagnostic on `stderr` with exit code `127`:

```text
nbox: error: node version not installed
requested: 22.14.0 (from /path/to/repo/.node-version)
installed: 24.1.0, 22.15.1
policy: offline=true fallback=strict
hint: run `nbox install 22.14.0` on host or set NBOX_FALLBACK=minor
```

### Parallel Git Worktrees

Because shims hold no global mutable state, lockfiles, or per-shell symlinks, multiple git worktrees pinned to different Node.js versions can share one `$NBOX_HOME` concurrently without interfering with each other:

```sh
# Terminal / agent A (worktree pinned to 20.19.0)
cd ../repo-wt-a && node -v   # -> v20.19.0

# Terminal / agent B (worktree pinned to 22.15.1)
cd ../repo-wt-b && node -v   # -> v22.15.1
```

Each invocation reads its own `cwd` upward, prepends its resolved `versions/<X.Y.Z>/bin` to `PATH` for child processes only, and `execve`s directly into the target binary.

### CI Runners & Read-Only Verification

Verify a project behaves cleanly under a locked-down, offline store (the same pattern used in `.github/workflows/live-smoke.yml`):

```sh
chmod -R a-w "$NBOX_HOME"
NBOX_OFFLINE=1 node -v
NBOX_OFFLINE=1 npm --version
```

Run a matrix command against a specific installed version without mutating `$NBOX_HOME/default`:

```sh
NBOX_OFFLINE=1 nbox exec 20 -- npm test
NBOX_OFFLINE=1 nbox exec 22 -- npm test
```

When tearing down a read-only test store in CI, restore write permissions first:

```sh
chmod -R u+w "$NBOX_HOME" && rm -rf "$NBOX_HOME"
```
