<img src=".github/header.webp" alt="npm-mount. One node_modules for every worktree." width="100%">

# npm-mount

Virtual `node_modules` filesystem for macOS over localhost NFSv3. No kernel extensions, no macFUSE, no root.

Spawning 10–50 parallel agent git worktrees with `npm`, `pnpm`, or `bun` creates hundreds of thousands of APFS directory entries and inodes across worktrees. `npm-mount` runs a single shared localhost NFSv3 daemon backed by an append-only mmap'd packfile (`store.pack` + `store.idx` — 2 files on APFS) or a live mirror of your primary checkout, and mounts each worktree's `node_modules/` directly at `<worktree>/node_modules` with an isolated per-worktree Copy-on-Write overlay.

## Install

### npm / npx (prebuilt macOS arm64 & x64 binaries)

```bash
npm install -g npm-mount
# or run without installing:
npx npm-mount status
```

### Shell installer (GitHub Releases + SHA-256 verification)

```bash
curl -fsSL https://raw.githubusercontent.com/cristicretu/npm-mount/main/scripts/install.sh | sh
```

### From source (Rust)

```bash
cargo install --git https://github.com/cristicretu/npm-mount
```

### Agent Skill

Install the skill for coding agents (Claude Code, Codex, Cursor, etc.):

```bash
npx skills add cristicretu/npm-mount
```

## How it works

1. **Multi-lockfile & monorepo parser**: Reads `package-lock.json` (v2/v3), `pnpm-lock.yaml` (v6/v9 across all workspace importers), and `bun.lock` (JSONC), filtering optional platform packages (`os`/`cpu`) to the current host. Synthesizes relative symlinks for monorepo workspace packages (`link: true`, `workspace:*`, `link:...`) pointing back into each worktree's own editable source tree.
2. **Packed CAS (`~/.npm-mount/cas`) & primary-checkout auto-mirror**: Stores deduplicated file bytes across all cached packages in two files (`store.pack` + `store.idx`), read via zero-copy `mmap` slices. Hydrates from local `~/.bun/install/cache` and `~/.npm/_cacache` before fetching missing tarballs over HTTP/2 (with `.npmrc` scoped registry and `_authToken` support, SHA-512 SRI verification, and tar hardlink handling). For git worktrees whose primary checkout already has a matching `node_modules/`, `npm-mount up` automatically mirrors it with zero extra disk usage and synthesizes subpackage symlinks via virtual `.nm-sub/`.
3. **One shared daemon, N worktrees**: A single NFSv3 server exports `/ws/<id>` per attached worktree. Worktrees with the same lockfile hash share one immutable `Arc<PackageTree>` in memory (flat array indexed by local node ID; lock-free reads when unmodified) while maintaining separate Copy-on-Write overlays for writes (`node_modules/.vite`, `.cache`, etc.).
4. **Live hot-swap on lockfile changes**: Each non-root `fileid3` encodes an 8-bit tree generation while the mountpoint root handle remains fixed. A background watcher polls attached worktrees (default 500 ms) so `git checkout`, `git pull`, or `npm-mount add`/`remove` hydrates only new packages and swaps the worktree's tree in place without unmounting (returning `NFS3ERR_STALE` for superseded child handles while preserving root CoW caches like `.vite/`).
5. **Direct `mount_nfs` vs `--symlink`**: Defaults to mounting `127.0.0.1:/ws/<id>` directly onto `<worktree>/node_modules` so `realpath` and monorepo workspace symlinks resolve inside each worktree. Passing `--symlink` mounts one shared NFS root and symlinks each worktree.
6. **`.bin/` executables & Spotlight suppression**: Synthesizes `node_modules/.bin/*` symlinks (top-level packages take priority over nested ones) with `0755` permissions on target files, and serves a hidden 0-byte `.metadata_never_index` marker to keep macOS Spotlight off the mounts.

## Usage

Mount a single project in the foreground (`Ctrl+C` unmounts cleanly):

```bash
npm-mount mount ./my-app
```

Manage parallel agent git worktrees with one shared daemon:

```bash
# Pre-warm the packed CAS once (optional; `up` also warms automatically)
npm-mount warm ./wt-0

# Attach 1..50 worktrees simultaneously (auto-starts shared daemon + lockfile watcher)
npm-mount up ./wt-0 ./wt-1 ./wt-2 ... ./wt-49

# Add or remove a package in one worktree (lockfile-only update + instant hot-swap)
npm-mount add zod --project ./wt-1
npm-mount add -D vitest --project ./wt-1
npm-mount remove zod --project ./wt-1

# Manually trigger hot-swap sync (background watcher also does this automatically)
npm-mount sync ./wt-1

# Clear a worktree's Copy-on-Write overlay back to a clean base tree
npm-mount reset-overlay ./wt-1

# Inspect active daemon, pack size, shared trees, tree generations, and overlay memory
npm-mount status

# Unmount deleted worktrees, detach specific worktrees, or stop the daemon
npm-mount prune
npm-mount detach ./wt-0 ./wt-1
npm-mount detach --all
npm-mount stop

# Recover from a killed daemon by unmounting orphaned 127.0.0.1:/ws/* mounts
npm-mount clean
```

### pnpm patches

CAS mode reads `patchedDependencies` from `pnpm-workspace.yaml` and `pnpm.patchedDependencies` from the root `package.json`. An exact selector such as `@scope/lib@1.2.3` takes precedence over a name-only selector such as `@scope/lib`. Git must be on the daemon’s PATH for the first application of a patch.

Patched projects use pnpm’s `.pnpm` snapshot directories and peer links. The CAS keeps the original package and each patched version separately. After editing a patch, run `npm-mount up --no-mirror .` again to refresh the mount even if the lockfile hasn’t changed. Missing patches and patches that fail to apply stop the attach and identify the package.

### Daily-driver workflow commands

```bash
# Install background macOS LaunchAgent (daemon starts automatically at login)
npm-mount service install

# Auto-attach npm-mount on every new git worktree in a repo
npm-mount hook install /path/to/repo

# Or wrap git worktree directly
npm-mount wt add ../agent-1 -b feat/my-branch
npm-mount wt rm ../agent-1
```

## macOS permission note

macOS classifies localhost NFS mounts as Network Volumes. The first time a terminal or host app reads files inside a mounted `node_modules`, macOS requires **System Settings -> Privacy & Security -> Files & Folders -> \<App\> -> Network Volumes**.

## Measured worktree scaling (Apple Silicon, macOS)

Fixture: React 19 + TypeScript 5.9 + Vite 6 + Zod + Lucide-React (`bench/fixture`, 72 resolved darwin-arm64 packages, 6,563 files, 13 `.bin` shims). All competitors run with warm local caches (`npm ci --prefer-offline`, `pnpm install --offline --frozen-lockfile`, `bun install --frozen-lockfile`, 8-way parallel workers). Reproduce with `node bench/worktree-bench.mjs`.

Cold CAS hydration (one-time per machine):
- Local cache ingest (`~/.bun/install/cache` + `~/.npm/_cacache`): **166 ms** (`store.pack` = 90.5 MiB, `store.idx` = 1.0 MiB — 2 files on APFS)
- Fresh HTTP/2 npm registry download (72 tarballs): **4,095 ms**

Live single-worktree package mutation (measured on mounted `wt-1` while `wt-2` stays untouched):
- `npm-mount add tiny-invariant`: **672 ms** (lockfile-only resolve + delta pack + hot-swap to `gen=2`)
- `npm-mount remove tiny-invariant`: **173 ms** (lockfile-only update + hot-swap to `gen=3`)

Parallel worktree provisioning (warm):

| Worktrees | Tool | Wall-clock | APFS `node_modules` entries | Apparent `du -sk` |
| ---: | :--- | ---: | ---: | ---: |
| 1 | `npm ci --prefer-offline` | 812 ms | 6,845 | 111 MB |
| 1 | `pnpm install --offline` | 702 ms | 7,266 | 111 MB |
| 1 | `bun install` | 313 ms | 6,844 | 111 MB |
| 1 | `npm-mount` (direct `mount_nfs`) | **17 ms** | **1** (+2 CAS files) | 0 B/wt (91 MB shared) |
| 1 | `npm-mount --symlink` | **16 ms** | **1** (+2 CAS files) | 0 B/wt (91 MB shared) |
| 10 | `npm ci --prefer-offline` | 8,889 ms | 68,450 | 1,128 MB |
| 10 | `pnpm install --offline` | 5,017 ms | 72,660 | 1,112 MB |
| 10 | `bun install` | 964 ms | 68,440 | 1,110 MB |
| 10 | `npm-mount` (direct `mount_nfs`) | **23 ms** | **10** (+2 CAS files) | 0 B/wt (91 MB shared) |
| 10 | `npm-mount --symlink` | **4 ms** | **10** (+2 CAS files) | 0 B/wt (91 MB shared) |
| 25 | `npm ci --prefer-offline` | 25,675 ms | 171,125 | 2,836 MB |
| 25 | `pnpm install --offline` | 12,810 ms | 181,650 | 2,780 MB |
| 25 | `bun install` | 2,143 ms | 171,100 | 2,775 MB |
| 25 | `npm-mount` (direct `mount_nfs`) | **40 ms** | **25** (+2 CAS files) | 0 B/wt (91 MB shared) |
| 25 | `npm-mount --symlink` | **5 ms** | **25** (+2 CAS files) | 0 B/wt (91 MB shared) |
| 50 | `npm-mount` (direct `mount_nfs`) | **80 ms** | **50** (+2 CAS files) | 0 B/wt (91 MB shared) |
| 50 | `npm-mount --symlink` | **8 ms** | **50** (+2 CAS files) | 0 B/wt (91 MB shared) |

Notes:
- On APFS, `pnpm` and `bun` use `clonefile(2)` so physical data extents are shared across worktrees even though `du -sk` reports apparent size; they still allocate 171,100–181,650 distinct APFS inodes across 25 worktrees. `npm ci` writes full copies.

## Measured large monorepo scaling (3,494 `.pnpm` pkgs, 242,794 files, 4.15 GB/wt, 65 workspace subpackages)

Head-to-head on detached `git worktree`s against `pnpm 12.4.1 --offline --frozen-lockfile --ignore-scripts` (4-way parallel) vs `npm-mount up` (auto-mirror from primary checkout + virtual `.nm-sub` subpackage symlinks). Reproduce on your own pnpm monorepo with `node bench/monorepo-bench.mjs --repo /path/to/monorepo`.

- One-time cold mirror scan of primary checkout (289,821 entries): **1,937 ms** (cached in daemon RAM; 0 MB extra disk)

| Worktrees | Tool | Provision | Teardown | APFS inodes created | Extra disk |
| ---: | :--- | ---: | ---: | ---: | ---: |
| 1 | `pnpm install --offline` | 14,537 ms | 16,117 ms | 292,446 | 4,153 MB apparent |
| 1 | `npm-mount` (auto-mirror) | **24 ms** (**605× faster**) | **12 ms** detach | **66** (1 root + 65 symlinks) | **0 MB** |
| 5 | `pnpm install --offline` | 65,548 ms | 90,018 ms | 1,462,230 | 20,765 MB apparent |
| 5 | `npm-mount` (auto-mirror) | **51 ms** (**1,285× faster**) | **31 ms** detach | **330** (**99.98% fewer**) | **0 MB** |
| 10 | `pnpm install --offline` | 109,985 ms | 200,568 ms | 2,924,460 | 41,530 MB apparent |
| 10 | `npm-mount` (auto-mirror) | **87 ms** (**1,264× faster**) | **59 ms** detach | **660** (**99.98% fewer**) | **0 MB** |
| 25 | `npm-mount` (auto-mirror) | **168 ms** | **162 ms** detach | **1,650** (vs ~7.3M) | **0 MB** |

### Live runtime speed: APFS vs `npm-mount` NFSv3

Interleaved N=5 warm runs + cold runs on Apple Silicon macOS (`actimeo=3600`, `rsize=1048576`, 16-shard 256 MB shared in-RAM `MirrorFile` cache):

**React 19 + TypeScript 5.9 + Vite 6 + Zod + Lucide-React** (`node bench/e2e-verify.mjs` — `node`, `bun`, `tsc --noEmit`, `vite build`, and CoW isolation all pass with bit-exact SHA-256 build output across `package-lock.json`, `pnpm-lock.yaml`, `bun.lock`, and `--symlink` mode):

| Workload | Native APFS (p50 / p95) | `npm-mount` NFSv3 (p50 / p95) | Ratio |
| :--- | ---: | ---: | ---: |
| `tsc --noEmit` (warm, N=5) | 387–459 ms / 422–673 ms | **375–445 ms** / 448–505 ms | **0.97×–1.05×** |
| `vite build` (warm, N=5) | 727–787 ms / 740–1,404 ms | **762–835 ms** / 802–1,022 ms | **1.05×–1.07×** |

**Production TypeScript monorepo** (3,494 `.pnpm` packages, 242,794 files, 4.15 GB):

| Workload | APFS cold / warm p50 | `npm-mount` cold / warm p50 | Warm ratio |
| :--- | ---: | ---: | ---: |
| `oxlint` (workspace package lint) | 2,480 ms / 45 ms | **279 ms / 45 ms** | **1.00×** |
| `vitest` (workspace package unit tests) | 15,010 ms / 13,163 ms | **14,040 ms / 13,213 ms** | **1.00×** |
| `tsrs --noEmit` (workspace typecheck) | 1,019 ms / 132 ms | **984 ms / 145 ms** | **1.10×** |

## Tests

```bash
cargo test --release
```

## Curly Stack

npm-mount is one of the five small dev tools in [Curly Stack](https://stack.cretu.dev). These are the others:

<a href="https://github.com/cristicretu/wt-host"><img src="https://raw.githubusercontent.com/cristicretu/wt-host/main/.github/figure.webp" alt="wt-host" width="150"></a>
<a href="https://github.com/cristicretu/gh-mount"><img src="https://raw.githubusercontent.com/cristicretu/gh-mount/main/.github/figure.webp" alt="gh-mount" width="150"></a>
<a href="https://github.com/cristicretu/tab-fs"><img src="https://raw.githubusercontent.com/cristicretu/tab-fs/main/.github/figure.webp" alt="tab-fs" width="150"></a>
<a href="https://github.com/cristicretu/p2p-localhost"><img src="https://raw.githubusercontent.com/cristicretu/p2p-localhost/main/.github/figure.webp" alt="p2p-localhost" width="150"></a>

To install all five:

```bash
curl -fsSL https://stack.cretu.dev/install.sh | sh
```

## License

MIT
