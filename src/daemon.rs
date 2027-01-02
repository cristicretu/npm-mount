use crate::cas::CasStore;
use crate::lockfile::{LockfileKind, parse_with_patches, read_and_hash_lockfile};
use crate::mirror::{SubpackagePlan, detect_primary_mirror_repo, scan_golden_repo};
use crate::mount::{MountOptions, is_npm_mounted, mount_nfs_macos, refresh_mount, unmount_macos};
use crate::npmrc::NpmrcConfig;
use crate::postinstall::{current_node_abi, ensure_built_package, load_allowed_builds};
use crate::tree::PackageTree;
use crate::vfs::{NpmMountVfs, SharedNpmMountVfs};
use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Attach {
        projects: Vec<String>,
        lockfile: Option<String>,
        #[serde(default)]
        mirror: Option<String>,
        #[serde(default)]
        no_mirror: bool,
        symlink_mode: bool,
        concurrency: usize,
        mount_concurrency: usize,
    },
    Sync {
        projects: Vec<String>,
        all: bool,
        concurrency: usize,
    },
    ResetOverlay {
        projects: Vec<String>,
        all: bool,
    },
    Prune,
    Detach {
        projects: Vec<String>,
        all: bool,
    },
    Status,
    Stop,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachedWorktreeSummary {
    pub project: String,
    pub mountpoint: String,
    pub ws_name: String,
    pub lockfile: String,
    pub packages: usize,
    pub files: usize,
    pub bins: usize,
    pub from_cas: usize,
    pub from_local_cache: usize,
    pub from_registry: usize,
    #[serde(default)]
    pub subpackage_links: usize,
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncedWorktreeSummary {
    pub project: String,
    pub ws_name: String,
    pub changed: bool,
    pub tree_gen: u8,
    pub packages: usize,
    pub files: usize,
    pub bins: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    pub nfs_port: u16,
    pub cas_dir: String,
    pub cas_pack_bytes: u64,
    pub cached_packages: usize,
    pub shared_trees: usize,
    pub shared_root_mount: Option<String>,
    pub watch_enabled: bool,
    pub workspaces: Vec<WorkspaceStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceStatus {
    pub ws_id: u16,
    pub name: String,
    pub mountpoint: String,
    pub lockfile_hash: String,
    pub tree_gen: u8,
    pub packages: usize,
    pub files: usize,
    pub bins: usize,
    pub overlay_nodes: usize,
    pub overlay_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DaemonResponse {
    Pong {
        pid: u32,
        nfs_port: u16,
    },
    Attached {
        items: Vec<AttachedWorktreeSummary>,
        elapsed_ms: u64,
    },
    Synced {
        items: Vec<SyncedWorktreeSummary>,
        elapsed_ms: u64,
    },
    OverlayReset {
        workspaces: usize,
        freed_nodes: usize,
        freed_bytes: u64,
    },
    Pruned {
        removed: Vec<String>,
    },
    Detached {
        count: usize,
    },
    Status(DaemonStatus),
    Stopping,
    Error {
        message: String,
    },
}

pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub cas_dir: PathBuf,
    pub shared_mnt_dir: PathBuf,
    pub nfs_port: u16,
    pub use_local_caches: bool,
    pub watch_interval_ms: u64,
    pub mount_opts: MountOptions,
}

#[derive(Clone)]
struct AttachedEntry {
    ws_name: String,
    mountpoint: PathBuf,
    lockfile_path: PathBuf,
    explicit_lockfile: Option<PathBuf>,
    explicit_mirror: Option<PathBuf>,
    no_mirror: bool,
    subpackage_plan: Option<Arc<SubpackagePlan>>,
    last_hash: String,
    last_sig: Option<(SystemTime, u64)>,
    #[allow(dead_code)]
    is_symlink: bool,
}

type MirrorCacheEntry = (Arc<PackageTree>, Arc<SubpackagePlan>);

struct DaemonState {
    vfs: Arc<NpmMountVfs>,
    nfs_port: u16,
    shared_mnt_dir: PathBuf,
    shared_root_mounted: tokio::sync::Mutex<bool>,
    /// Cached golden-repo mirrors: mirror_key -> (PackageTree, SubpackagePlan)
    mirrors: tokio::sync::Mutex<HashMap<String, MirrorCacheEntry>>,
    /// Map canonical project path -> AttachedEntry
    attached: tokio::sync::Mutex<HashMap<PathBuf, AttachedEntry>>,
    mount_opts: MountOptions,
    watch_interval_ms: u64,
    shutdown: Arc<Notify>,
}

fn workspace_name_for_project(project_dir: &Path) -> String {
    let hash = blake3::hash(project_dir.to_string_lossy().as_bytes()).to_hex();
    format!("w-{}", &hash[..12])
}

fn file_sig(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    Some((mtime, meta.len()))
}

pub async fn run_daemon(cfg: DaemonConfig) -> Result<()> {
    if let Some(parent) = cfg.socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if cfg.socket_path.exists() {
        if send_request(&cfg.socket_path, &DaemonRequest::Ping)
            .await
            .is_ok()
        {
            bail!(
                "another npm-mount daemon is already running at {}",
                cfg.socket_path.display()
            );
        }
        let _ = std::fs::remove_file(&cfg.socket_path);
    }

    let cas = CasStore::open(cfg.cas_dir.clone(), cfg.use_local_caches)?;
    let vfs = NpmMountVfs::new(cas);

    let bind_addr = format!("127.0.0.1:{}", cfg.nfs_port);
    let listener = NFSTcpListener::bind(&bind_addr, SharedNpmMountVfs(vfs.clone()))
        .await
        .with_context(|| format!("failed to bind NFSv3 listener on {bind_addr}"))?;
    let nfs_port = listener.get_listen_port();

    let server_handle = tokio::spawn(async move {
        if let Err(e) = listener.handle_forever().await {
            tracing::error!("NFSv3 server stopped: {e}");
        }
    });

    let unix_listener = UnixListener::bind(&cfg.socket_path)
        .with_context(|| format!("failed to bind control socket {}", cfg.socket_path.display()))?;

    let shutdown = Arc::new(Notify::new());
    let state = Arc::new(DaemonState {
        vfs,
        nfs_port,
        shared_mnt_dir: cfg.shared_mnt_dir,
        shared_root_mounted: tokio::sync::Mutex::new(false),
        mirrors: tokio::sync::Mutex::new(HashMap::new()),
        attached: tokio::sync::Mutex::new(HashMap::new()),
        mount_opts: cfg.mount_opts,
        watch_interval_ms: cfg.watch_interval_ms,
        shutdown: shutdown.clone(),
    });

    info!(
        "daemon listening on NFS 127.0.0.1:{} and socket {}",
        nfs_port,
        cfg.socket_path.display()
    );
    eprintln!(
        "npm-mount daemon: pid={} nfs=127.0.0.1:{} socket={} cas={}",
        std::process::id(),
        nfs_port,
        cfg.socket_path.display(),
        cfg.cas_dir.display()
    );

    let shutdown_sig = shutdown.clone();
    tokio::spawn(async move {
        wait_for_signal().await;
        shutdown_sig.notify_waiters();
    });

    // Background lockfile watcher + deleted-worktree auto-pruner.
    let watcher_handle = if cfg.watch_interval_ms > 0 {
        let st = state.clone();
        let stop = shutdown.clone();
        Some(tokio::spawn(async move {
            run_lockfile_watcher(st, stop).await;
        }))
    } else {
        None
    };

    loop {
        tokio::select! {
            _ = shutdown.notified() => {
                break;
            }
            res = unix_listener.accept() => {
                match res {
                    Ok((stream, _)) => {
                        let st = state.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_client(stream, st).await {
                                warn!("daemon client error: {e:#}");
                            }
                        });
                    }
                    Err(e) => {
                        warn!("unix socket accept error: {e}");
                    }
                }
            }
        }
    }

    if let Some(wh) = watcher_handle {
        wh.abort();
    }
    let _ = detach_all(&state).await;
    if *state.shared_root_mounted.lock().await {
        let _ = unmount_macos(&state.shared_mnt_dir).await;
    }
    server_handle.abort();
    let _ = std::fs::remove_file(&cfg.socket_path);
    Ok(())
}

/// Polls attached worktrees for lockfile edits (git checkout, package add/remove)
/// and hot-swaps their `PackageTree` in place without unmounting; auto-prunes deleted worktrees.
async fn run_lockfile_watcher(state: Arc<DaemonState>, shutdown: Arc<Notify>) {
    let interval = Duration::from_millis(state.watch_interval_ms.max(100));
    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            _ = tokio::time::sleep(interval) => {}
        }

        let snapshot: Vec<(PathBuf, AttachedEntry)> = {
            state
                .attached
                .lock()
                .await
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };

        for (proj_dir, entry) in snapshot {
            if !proj_dir.exists() {
                info!("worktree {} removed on disk; pruning mount", proj_dir.display());
                let _ = detach_one_entry(&state, &proj_dir, entry).await;
                continue;
            }

            let cur_sig = file_sig(&entry.lockfile_path);
            if cur_sig.is_none() || cur_sig == entry.last_sig {
                continue;
            }

            match sync_one_project(&state, &proj_dir, 32).await {
                Ok(Some(sum)) if sum.changed => {
                    info!(
                        "hot-swapped {} (gen={}, {} pkgs, {} files)",
                        proj_dir.display(),
                        sum.tree_gen,
                        sum.packages,
                        sum.files
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    debug!("watcher skipped transient lockfile state for {}: {e:#}", proj_dir.display());
                }
            }
        }
    }
}

async fn handle_client(stream: UnixStream, state: Arc<DaemonState>) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(());
    }
    let req: DaemonRequest = match serde_json::from_str(&line) {
        Ok(r) => r,
        Err(e) => {
            let resp = DaemonResponse::Error {
                message: format!("invalid request JSON: {e}"),
            };
            let mut out = serde_json::to_vec(&resp)?;
            out.push(b'\n');
            write_half.write_all(&out).await?;
            return Ok(());
        }
    };

    let resp = match req {
        DaemonRequest::Ping => DaemonResponse::Pong {
            pid: std::process::id(),
            nfs_port: state.nfs_port,
        },
        DaemonRequest::Attach {
            projects,
            lockfile,
            mirror,
            no_mirror,
            symlink_mode,
            concurrency,
            mount_concurrency,
        } => match handle_attach(
            &state,
            projects,
            lockfile,
            mirror,
            no_mirror,
            symlink_mode,
            concurrency,
            mount_concurrency,
        )
        .await
        {
            Ok((items, elapsed_ms)) => DaemonResponse::Attached { items, elapsed_ms },
            Err(e) => DaemonResponse::Error {
                message: format!("{e:#}"),
            },
        },
        DaemonRequest::Sync {
            projects,
            all,
            concurrency,
        } => match handle_sync(&state, projects, all, concurrency).await {
            Ok((items, elapsed_ms)) => DaemonResponse::Synced { items, elapsed_ms },
            Err(e) => DaemonResponse::Error {
                message: format!("{e:#}"),
            },
        },
        DaemonRequest::ResetOverlay { projects, all } => {
            let (workspaces, freed_nodes, freed_bytes) =
                handle_reset_overlay(&state, projects, all).await;
            DaemonResponse::OverlayReset {
                workspaces,
                freed_nodes,
                freed_bytes,
            }
        }
        DaemonRequest::Prune => {
            let removed = handle_prune(&state).await;
            DaemonResponse::Pruned { removed }
        }
        DaemonRequest::Detach { projects, all } => {
            let count = if all {
                detach_all(&state).await.unwrap_or(0)
            } else {
                detach_projects(&state, &projects).await.unwrap_or(0)
            };
            DaemonResponse::Detached { count }
        }
        DaemonRequest::Status => {
            let shared_mounted = *state.shared_root_mounted.lock().await;
            let cas = state.vfs.cas();
            let workspaces = state
                .vfs
                .list_workspaces()
                .into_iter()
                .map(|w| WorkspaceStatus {
                    ws_id: w.ws_id,
                    name: w.name,
                    mountpoint: w.mountpoint,
                    lockfile_hash: w.lockfile_hash,
                    tree_gen: w.tree_gen,
                    packages: w.package_count,
                    files: w.file_count,
                    bins: w.bin_count,
                    overlay_nodes: w.overlay_nodes,
                    overlay_bytes: w.overlay_bytes,
                })
                .collect();
            DaemonResponse::Status(DaemonStatus {
                pid: std::process::id(),
                nfs_port: state.nfs_port,
                cas_dir: cas.dir().display().to_string(),
                cas_pack_bytes: cas.pack_size_bytes(),
                cached_packages: cas.cached_package_count(),
                shared_trees: state.vfs.shared_tree_count(),
                shared_root_mount: if shared_mounted {
                    Some(state.shared_mnt_dir.display().to_string())
                } else {
                    None
                },
                watch_enabled: state.watch_interval_ms > 0,
                workspaces,
            })
        }
        DaemonRequest::Stop => {
            // Unmount all attached worktrees synchronously before returning Stopping so callers
            // can safely rm/remove directories immediately after `npm-mount stop` returns.
            let _ = detach_all(&state).await;
            if *state.shared_root_mounted.lock().await {
                let _ = unmount_macos(&state.shared_mnt_dir).await;
                *state.shared_root_mounted.lock().await = false;
            }
            state.shutdown.notify_waiters();
            DaemonResponse::Stopping
        }
    };

    let mut out = serde_json::to_vec(&resp)?;
    out.push(b'\n');
    write_half.write_all(&out).await?;
    write_half.shutdown().await?;
    Ok(())
}

async fn resolve_or_build_tree(
    state: &Arc<DaemonState>,
    project_dir: &Path,
    explicit_lf: Option<&Path>,
    explicit_mirror: Option<&Path>,
    no_mirror: bool,
    concurrency: usize,
) -> Result<(
    LockfileKind,
    PathBuf,
    String,
    Arc<PackageTree>,
    Option<Arc<SubpackagePlan>>,
    usize,
    usize,
    usize,
)> {
    let (kind, lf_path, mut content_hash, raw_lf) = read_and_hash_lockfile(project_dir, explicit_lf)?;
    let mut patches = None;

    // Check golden-mirror mode (explicit `--mirror` or auto-detected primary git repo with matching lockfile).
    if !no_mirror {
        let candidate = explicit_mirror
            .map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()))
            .or_else(|| detect_primary_mirror_repo(project_dir));

        if let Some(golden_repo) = candidate
            && golden_repo != project_dir
            && golden_repo.join("node_modules").is_dir()
        {
            let lock_matches = if explicit_mirror.is_some() {
                true
            } else {
                // Auto-mirrors also need matching patch inputs, even with identical lockfiles.
                patches = Some(crate::patches::load(kind, project_dir, &mut content_hash)?);
                read_and_hash_lockfile(&golden_repo, explicit_lf)
                    .and_then(|(g_kind, _, mut g_hash, _)| {
                        crate::patches::load(g_kind, &golden_repo, &mut g_hash)?;
                        Ok(g_hash == content_hash)
                    })
                    .unwrap_or(false)
            };

            if lock_matches {
                let mirror_key = format!("mirror:{}|{}", golden_repo.display(), content_hash);
                if let Some((tree, plan)) = state.mirrors.lock().await.get(&mirror_key).cloned() {
                    let n = tree.package_count;
                    return Ok((kind, lf_path, content_hash, tree, Some(plan), n, 0, 0));
                }

                let golden_clone = golden_repo.clone();
                let key_clone = mirror_key.clone();
                let (tree, plan) =
                    tokio::task::spawn_blocking(move || scan_golden_repo(&golden_clone, key_clone))
                        .await??;
                state
                    .mirrors
                    .lock()
                    .await
                    .insert(mirror_key, (tree.clone(), plan.clone()));
                let n = tree.package_count;
                return Ok((kind, lf_path, content_hash, tree, Some(plan), 0, n, 0));
            }
        }
    }

    let patches = match patches {
        Some(patches) => patches,
        None => crate::patches::load(kind, project_dir, &mut content_hash)?,
    };
    if let Some(cached_tree) = state.vfs.get_cached_tree(&content_hash) {
        let n = cached_tree.package_count;
        return Ok((kind, lf_path, content_hash, cached_tree, None, n, 0, 0));
    }

    let npmrc = NpmrcConfig::load_for_project(project_dir);
    let parsed = parse_with_patches(
        kind,
        lf_path.clone(),
        content_hash.clone(),
        &raw_lf,
        &npmrc,
        &patches,
    )?;
    let (mut manifests, stats) = state
        .vfs
        .cas()
        .hydrate_packages_with_auth(&parsed.packages, concurrency, &npmrc)
        .await?;

    // Run cached postinstall builds ONCE for allowlisted packages (e.g. sharp, better-sqlite3).
    let allowed_builds = load_allowed_builds(project_dir);
    if !allowed_builds.is_empty() {
        let node_abi = current_node_abi();
        let cas = state.vfs.cas().clone();
        for pkg in &parsed.packages {
            let allow_match = allowed_builds.contains(&pkg.name)
                || allowed_builds.contains(&format!("{}@{}", pkg.name, pkg.version));
            if allow_match
                && let Some(raw_m) = manifests.get(&pkg.cache_key()).cloned()
            {
                let cas_c = cas.clone();
                let pkg_c = pkg.clone();
                let abi_c = node_abi.clone();
                if let Ok(built) =
                    tokio::task::spawn_blocking(move || ensure_built_package(&cas_c, &pkg_c, &raw_m, &abi_c))
                        .await?
                {
                    manifests.insert(pkg.cache_key(), built);
                }
            }
        }
    }

    let tree = PackageTree::build_with_links(
        parsed.content_hash.clone(),
        &parsed.packages,
        &parsed.workspace_links,
        &manifests,
    );
    state.vfs.cache_tree(tree.clone());
    Ok((
        kind,
        lf_path,
        content_hash,
        tree,
        None,
        stats.from_cas,
        stats.from_bun_cache + stats.from_npm_cache,
        stats.from_registry,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_attach(
    state: &Arc<DaemonState>,
    projects: Vec<String>,
    explicit_lockfile: Option<String>,
    explicit_mirror: Option<String>,
    no_mirror: bool,
    symlink_mode: bool,
    concurrency: usize,
    mount_concurrency: usize,
) -> Result<(Vec<AttachedWorktreeSummary>, u64)> {
    let t0 = Instant::now();

    if symlink_mode {
        let mut mounted = state.shared_root_mounted.lock().await;
        if !*mounted {
            mount_nfs_macos(
                state.nfs_port,
                "/",
                &state.shared_mnt_dir,
                &state.mount_opts,
            )
            .await?;
            *mounted = true;
        }
    }

    struct PreparedWorktree {
        project_dir: PathBuf,
        mountpoint: PathBuf,
        lockfile_path: PathBuf,
        explicit_lockfile: Option<PathBuf>,
        explicit_mirror: Option<PathBuf>,
        content_hash: String,
        ws_name: String,
        lockfile_kind: String,
        tree: Arc<PackageTree>,
        subpackage_plan: Option<Arc<SubpackagePlan>>,
        from_cas: usize,
        from_local_cache: usize,
        from_registry: usize,
        already_mounted_same_mode: bool,
    }

    let mut prepared = Vec::with_capacity(projects.len());
    let explicit_lf_buf = explicit_lockfile.map(PathBuf::from);
    let explicit_mirror_buf = explicit_mirror.map(PathBuf::from);

    for proj_str in projects {
        let raw_dir = PathBuf::from(&proj_str);
        let project_dir = raw_dir
            .canonicalize()
            .with_context(|| format!("project directory not found: {}", raw_dir.display()))?;

        let (
            kind,
            lf_path,
            content_hash,
            tree,
            subpackage_plan,
            from_cas,
            from_local_cache,
            from_registry,
        ) = resolve_or_build_tree(
            state,
            &project_dir,
            explicit_lf_buf.as_deref(),
            explicit_mirror_buf.as_deref(),
            no_mirror,
            concurrency,
        )
        .await?;

        let ws_name = workspace_name_for_project(&project_dir);
        let mountpoint = project_dir.join("node_modules");

        // If already mounted in the same mode, hot-swap in place without unmounting!
        let attached_same_mode = {
            let map = state.attached.lock().await;
            map.get(&project_dir)
                .map(|e| e.is_symlink == symlink_mode)
                .unwrap_or(false)
        };
        // Someone may have unmounted it by hand, or deleted the symlink.
        let already_mounted_same_mode = attached_same_mode
            && if symlink_mode {
                mountpoint.is_symlink()
            } else {
                is_npm_mounted(&mountpoint).await?
            };

        state.vfs.register_workspace(
            ws_name.clone(),
            mountpoint.display().to_string(),
            tree.clone(),
        );

        prepared.push(PreparedWorktree {
            project_dir,
            mountpoint,
            lockfile_path: lf_path,
            explicit_lockfile: explicit_lf_buf.clone(),
            explicit_mirror: explicit_mirror_buf.clone(),
            content_hash,
            ws_name,
            lockfile_kind: kind.as_str().to_string(),
            tree,
            subpackage_plan,
            from_cas,
            from_local_cache,
            from_registry,
            already_mounted_same_mode,
        });
    }

    let nfs_port = state.nfs_port;
    let mount_opts = state.mount_opts.clone();
    let shared_mnt = state.shared_mnt_dir.clone();
    let st_ref = state.clone();

    let summaries: Vec<Result<AttachedWorktreeSummary>> = stream::iter(prepared.into_iter().map(
        move |p| {
            let mount_opts = mount_opts.clone();
            let shared_mnt = shared_mnt.clone();
            let st_ref = st_ref.clone();
            async move {
                if !p.already_mounted_same_mode {
                    let prev = st_ref.attached.lock().await.remove(&p.project_dir);
                    if let Some(old) = prev {
                        let _ = unmount_macos(&old.mountpoint).await;
                    }

                    if symlink_mode {
                        if let Ok(meta) = std::fs::symlink_metadata(&p.mountpoint) {
                            if meta.file_type().is_symlink() {
                                let _ = std::fs::remove_file(&p.mountpoint);
                            } else if meta.is_dir() {
                                let _ = std::fs::remove_dir(&p.mountpoint);
                            }
                        }
                        let target = shared_mnt.join("sym").join(&p.ws_name).join("node_modules");
                        symlink(&target, &p.mountpoint).with_context(|| {
                            format!(
                                "failed to symlink {} -> {}",
                                p.mountpoint.display(),
                                target.display()
                            )
                        })?;
                    } else {
                        if let Ok(meta) = std::fs::symlink_metadata(&p.mountpoint)
                            && meta.file_type().is_symlink()
                        {
                            let _ = std::fs::remove_file(&p.mountpoint);
                        }
                        let export = format!("/ws/{}", p.ws_name);
                        mount_nfs_macos(nfs_port, &export, &p.mountpoint, &mount_opts).await?;
                    }
                } else {
                    refresh_mount(&p.mountpoint).await;
                }

                // Materialize tiny workspace subpackage symlink dirs if running in monorepo mirror mode.
                let subpackage_links = if let Some(ref plan) = p.subpackage_plan {
                    let plan_c = plan.clone();
                    let dir_c = p.project_dir.clone();
                    tokio::task::spawn_blocking(move || plan_c.materialize_into(&dir_c))
                        .await??
                } else {
                    0
                };

                let is_mirror = p.tree.mirror_root.is_some();
                let sig = file_sig(&p.lockfile_path);
                st_ref.attached.lock().await.insert(
                    p.project_dir.clone(),
                    AttachedEntry {
                        ws_name: p.ws_name.clone(),
                        mountpoint: p.mountpoint.clone(),
                        lockfile_path: p.lockfile_path,
                        explicit_lockfile: p.explicit_lockfile,
                        explicit_mirror: p.explicit_mirror,
                        no_mirror,
                        subpackage_plan: p.subpackage_plan,
                        last_hash: p.content_hash,
                        last_sig: sig,
                        is_symlink: symlink_mode,
                    },
                );

                let mode = match (symlink_mode, is_mirror) {
                    (true, true) => "symlink+mirror",
                    (true, false) => "symlink",
                    (false, true) => "nfs_mount+mirror",
                    (false, false) => "nfs_mount",
                };

                Ok(AttachedWorktreeSummary {
                    project: p.project_dir.display().to_string(),
                    mountpoint: p.mountpoint.display().to_string(),
                    ws_name: p.ws_name,
                    lockfile: p.lockfile_kind,
                    packages: p.tree.package_count,
                    files: p.tree.file_count,
                    bins: p.tree.bin_count,
                    from_cas: p.from_cas,
                    from_local_cache: p.from_local_cache,
                    from_registry: p.from_registry,
                    subpackage_links,
                    mode: mode.to_string(),
                })
            }
        },
    ))
    .buffer_unordered(mount_concurrency.max(1))
    .collect()
    .await;

    let mut out = Vec::with_capacity(summaries.len());
    for s in summaries {
        out.push(s?);
    }
    Ok((out, t0.elapsed().as_millis() as u64))
}

async fn sync_one_project(
    state: &Arc<DaemonState>,
    project_dir: &Path,
    concurrency: usize,
) -> Result<Option<SyncedWorktreeSummary>> {
    let entry = {
        let map = state.attached.lock().await;
        map.get(project_dir).cloned()
    };
    let Some(mut entry) = entry else {
        return Ok(None);
    };

    let (_, lf_path, new_hash, tree, subpkg_plan, _, _, _) = resolve_or_build_tree(
        state,
        project_dir,
        entry.explicit_lockfile.as_deref(),
        entry.explicit_mirror.as_deref(),
        entry.no_mirror,
        concurrency,
    )
    .await?;

    let new_sig = file_sig(&lf_path);
    let changed = new_hash != entry.last_hash;
    let tree_gen = if changed {
        if let Some(ref plan) = subpkg_plan {
            let plan_c = plan.clone();
            let dir_c = project_dir.to_path_buf();
            let _ = tokio::task::spawn_blocking(move || plan_c.materialize_into(&dir_c)).await;
        }
        let tree_gen = state
            .vfs
            .hot_swap_workspace(&entry.ws_name, tree.clone())
            .unwrap_or(1);
        refresh_mount(&entry.mountpoint).await;
        tree_gen
    } else {
        state
            .vfs
            .list_workspaces()
            .into_iter()
            .find(|w| w.name == entry.ws_name)
            .map(|w| w.tree_gen)
            .unwrap_or(1)
    };

    entry.lockfile_path = lf_path;
    entry.subpackage_plan = subpkg_plan;
    entry.last_hash = new_hash;
    entry.last_sig = new_sig;
    state
        .attached
        .lock()
        .await
        .insert(project_dir.to_path_buf(), entry.clone());

    Ok(Some(SyncedWorktreeSummary {
        project: project_dir.display().to_string(),
        ws_name: entry.ws_name,
        changed,
        tree_gen,
        packages: tree.package_count,
        files: tree.file_count,
        bins: tree.bin_count,
    }))
}

async fn handle_sync(
    state: &Arc<DaemonState>,
    projects: Vec<String>,
    all: bool,
    concurrency: usize,
) -> Result<(Vec<SyncedWorktreeSummary>, u64)> {
    let t0 = Instant::now();
    let targets: Vec<PathBuf> = if all || projects.is_empty() {
        state.attached.lock().await.keys().cloned().collect()
    } else {
        projects
            .into_iter()
            .map(|p| {
                let pb = PathBuf::from(p);
                pb.canonicalize().unwrap_or(pb)
            })
            .collect()
    };

    let mut out = Vec::with_capacity(targets.len());
    for proj in targets {
        if let Some(sum) = sync_one_project(state, &proj, concurrency).await? {
            out.push(sum);
        }
    }
    Ok((out, t0.elapsed().as_millis() as u64))
}

async fn handle_reset_overlay(
    state: &Arc<DaemonState>,
    projects: Vec<String>,
    all: bool,
) -> (usize, usize, u64) {
    let targets: Vec<AttachedEntry> = {
        let map = state.attached.lock().await;
        if all || projects.is_empty() {
            map.values().cloned().collect()
        } else {
            projects
                .into_iter()
                .filter_map(|p| {
                    let pb = PathBuf::from(p);
                    let canon = pb.canonicalize().unwrap_or(pb);
                    map.get(&canon).cloned()
                })
                .collect()
        }
    };

    let mut count = 0usize;
    let mut freed_nodes = 0usize;
    let mut freed_bytes = 0u64;
    for entry in targets {
        if let Some((n, b)) = state.vfs.reset_workspace_overlay(&entry.ws_name) {
            refresh_mount(&entry.mountpoint).await;
            count += 1;
            freed_nodes += n;
            freed_bytes += b;
        }
    }
    (count, freed_nodes, freed_bytes)
}

async fn handle_prune(state: &Arc<DaemonState>) -> Vec<String> {
    let stale: Vec<(PathBuf, AttachedEntry)> = {
        let map = state.attached.lock().await;
        map.iter()
            .filter(|(dir, _)| !dir.exists())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };

    let mut removed = Vec::with_capacity(stale.len());
    for (dir, entry) in stale {
        let _ = detach_one_entry(state, &dir, entry).await;
        removed.push(dir.display().to_string());
    }
    removed
}

async fn detach_one_entry(
    state: &Arc<DaemonState>,
    proj_dir: &Path,
    entry: AttachedEntry,
) -> Result<()> {
    state.attached.lock().await.remove(proj_dir);
    let _ = unmount_macos(&entry.mountpoint).await;
    if let Some(plan) = entry.subpackage_plan {
        let dir = proj_dir.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || plan.cleanup_from(&dir)).await;
    }
    state.vfs.remove_workspace_by_name(&entry.ws_name);
    Ok(())
}

async fn detach_projects(state: &Arc<DaemonState>, projects: &[String]) -> Result<usize> {
    let mut to_unmount = Vec::new();
    {
        let mut map = state.attached.lock().await;
        for p in projects {
            let path = PathBuf::from(p);
            let canon = path.canonicalize().unwrap_or(path);
            if let Some(entry) = map.remove(&canon) {
                to_unmount.push((canon, entry.ws_name, entry.mountpoint, entry.subpackage_plan));
            } else {
                let mp = canon.join("node_modules");
                let ws_name = workspace_name_for_project(&canon);
                to_unmount.push((canon, ws_name, mp, None));
            }
        }
    }

    let count = to_unmount.len();
    stream::iter(to_unmount.into_iter().map(|(proj_dir, ws_name, mp, plan)| {
        let vfs = state.vfs.clone();
        async move {
            let _ = unmount_macos(&mp).await;
            if let Some(plan) = plan {
                let _ = tokio::task::spawn_blocking(move || plan.cleanup_from(&proj_dir)).await;
            }
            vfs.remove_workspace_by_name(&ws_name);
        }
    }))
    .buffer_unordered(16)
    .collect::<Vec<_>>()
    .await;

    Ok(count)
}

async fn detach_all(state: &Arc<DaemonState>) -> Result<usize> {
    let entries: Vec<(PathBuf, String, PathBuf, Option<Arc<SubpackagePlan>>)> = {
        let mut map = state.attached.lock().await;
        map.drain()
            .map(|(dir, v)| (dir, v.ws_name, v.mountpoint, v.subpackage_plan))
            .collect()
    };
    let count = entries.len();
    stream::iter(entries.into_iter().map(|(proj_dir, ws_name, mp, plan)| {
        let vfs = state.vfs.clone();
        async move {
            let _ = unmount_macos(&mp).await;
            if let Some(plan) = plan {
                let _ = tokio::task::spawn_blocking(move || plan.cleanup_from(&proj_dir)).await;
            }
            vfs.remove_workspace_by_name(&ws_name);
        }
    }))
    .buffer_unordered(16)
    .collect::<Vec<_>>()
    .await;
    Ok(count)
}

pub async fn send_request(socket_path: &Path, req: &DaemonRequest) -> Result<DaemonResponse> {
    let mut stream = UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("failed to connect to daemon socket {}", socket_path.display()))?;
    let mut payload = serde_json::to_vec(req)?;
    payload.push(b'\n');
    stream.write_all(&payload).await?;
    stream.shutdown().await?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let resp: DaemonResponse = serde_json::from_str(&line)
        .with_context(|| format!("invalid daemon response: {}", line.trim()))?;
    Ok(resp)
}

pub async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigint = signal(SignalKind::interrupt()).expect("register SIGINT");
        let mut sigterm = signal(SignalKind::terminate()).expect("register SIGTERM");
        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
