---
name: npm-mount
description: Mount virtual node_modules over localhost NFSv3 across parallel git worktrees on macOS without running npm/pnpm/bun install per worktree.
---

# npm-mount Agent Skill

Use `npm-mount` on macOS whenever creating or working in parallel git worktrees for JavaScript or TypeScript repositories. Instead of running `npm ci`, `pnpm install`, or `bun install` in each worktree, `npm-mount` attaches a shared read-only package tree with an isolated Copy-on-Write overlay at `<worktree>/node_modules`.

## Create or Remove a Worktree With Mounted Dependencies

```bash
# Create a git worktree and immediately mount node_modules
npm-mount wt add ../my-worktree -b feat/my-branch

# Cleanly detach node_modules and remove the git worktree
npm-mount wt rm ../my-worktree
```

## Attach to Existing Worktrees

```bash
# Attach one or many worktrees (auto-starts the shared daemon and lockfile watcher)
npm-mount up ./wt-1 ./wt-2 ./wt-3

# Single shared NFS mount with symlinks instead of per-worktree mount_nfs
npm-mount up --symlink ./wt-1 ./wt-2

# Force packed CAS hydration from lockfile instead of mirroring the primary checkout
npm-mount up --no-mirror ./wt-1
```

If the worktree belongs to a repository whose primary checkout already has `node_modules` matching the lockfile (including pnpm monorepos with workspace subpackages), `npm-mount up` automatically mirrors it with zero extra disk usage and synthesizes subpackage `node_modules` symlinks. Otherwise it hydrates from `package-lock.json`, `pnpm-lock.yaml`, or `bun.lock` into `~/.npm-mount/cas`.

## Mutate Dependencies Inside a Mounted Worktree

Because `<worktree>/node_modules` is a virtual mount with a per-worktree Copy-on-Write overlay, do not run raw `npm install` or `pnpm install` directly over the mounted directory. Use `npm-mount` commands instead:

```bash
# Add or remove dependencies (lockfile-only update + in-place generational hot-swap)
npm-mount add zod --project ./wt-1
npm-mount add -D vitest --project ./wt-1
npm-mount remove zod --project ./wt-1

# Manually sync after editing a lockfile or switching branches (watcher also auto-syncs every 500 ms)
npm-mount sync ./wt-1

# Reset a worktree's Copy-on-Write overlay (.vite, .cache, etc.) back to a clean base tree
npm-mount reset-overlay ./wt-1
```

## Inspect, Detach, and Recover

```bash
# Check daemon status, mounted worktrees, tree generations, overlay size, and CAS stats
npm-mount status

# Unmount deleted worktrees whose directories were removed on disk
npm-mount prune

# Detach specific worktrees or all mounted worktrees
npm-mount detach ./wt-1
npm-mount detach --all

# Stop the shared daemon cleanly (detaches all mounts first)
npm-mount stop

# Recover orphaned 127.0.0.1:/ws/* mounts after a crash
npm-mount clean
```

## Optional Automatic Setup

```bash
# Start the shared daemon automatically at login (macOS LaunchAgent)
npm-mount service install

# Auto-mount node_modules whenever git creates a new worktree in a repo
npm-mount hook install /path/to/repo
```

## Troubleshooting

- **`EPERM` when reading `node_modules` on macOS**: macOS classifies localhost NFS mounts as Network Volumes. Grant access in System Settings -> Privacy & Security -> Files & Folders -> \<Terminal or Host App\> -> Network Volumes.
- **Dirty overlay after failed build**: run `npm-mount reset-overlay <worktree>` to discard local writes inside `node_modules` without unmounting.
