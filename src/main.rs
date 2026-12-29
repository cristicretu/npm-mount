use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use npm_mount::cas::CasStore;
use npm_mount::daemon::{
    DaemonConfig, DaemonRequest, DaemonResponse, run_daemon, send_request, wait_for_signal,
};
use npm_mount::lockfile::{LockfileKind, detect_lockfile, parse_lockfile_in_dir};
use npm_mount::mount::{
    MountOptions, list_active_npm_mounts, mount_nfs_macos, unmount_macos,
};
use npm_mount::npmrc::NpmrcConfig;
use npm_mount::tree::PackageTree;
use npm_mount::vfs::{NpmMountVfs, SharedNpmMountVfs};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "npm-mount",
    version,
    about = "Zero-kext localhost NFSv3 virtual node_modules filesystem for parallel agent worktrees"
)]
struct Cli {
    /// Directory for packed CAS store (`store.pack` + `store.idx`).
    #[arg(long, global = true, default_value = "~/.npm-mount/cas")]
    cas_dir: PathBuf,

    /// Control Unix socket for the shared multi-worktree daemon.
    #[arg(long, global = true, default_value = "~/.npm-mount/daemon.sock")]
    socket: PathBuf,

    /// Disable ingesting from local ~/.bun/install/cache and ~/.npm/_cacache.
    #[arg(long, global = true)]
    no_local_cache: bool,

    /// Enable verbose debug logging.
    #[arg(short, long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Foreground single-project mount (Ctrl+C to unmount cleanly).
    Mount {
        /// Project directory containing package-lock.json, pnpm-lock.yaml, or bun.lock.
        #[arg(default_value = ".")]
        project: PathBuf,

        /// Explicit lockfile path override.
        #[arg(long)]
        lockfile: Option<PathBuf>,

        /// Custom mountpoint (defaults to <project>/node_modules).
        #[arg(long)]
        mountpoint: Option<PathBuf>,

        /// NFS attribute cache timeout in seconds.
        #[arg(long, default_value_t = 3600)]
        actimeo: u32,

        /// Disable NFSv3 READDIRPLUS.
        #[arg(long)]
        no_rdirplus: bool,

        /// Use nolocks instead of locallocks.
        #[arg(long)]
        nolocks: bool,

        /// Parallel package hydration concurrency.
        #[arg(long, default_value_t = 32)]
        concurrency: usize,

        /// TCP port on 127.0.0.1 (0 picks an ephemeral port).
        #[arg(long, default_value_t = 0)]
        port: u16,
    },

    /// Pre-warm the packed CAS store from a project's lockfile without mounting.
    Warm {
        /// Project directory containing a supported lockfile.
        #[arg(default_value = ".")]
        project: PathBuf,

        /// Explicit lockfile path override.
        #[arg(long)]
        lockfile: Option<PathBuf>,

        /// Parallel package hydration concurrency.
        #[arg(long, default_value_t = 32)]
        concurrency: usize,
    },

    /// Run the shared multi-worktree NFSv3 daemon.
    Daemon {
        /// Shared mountpoint used only when clients attach with `--symlink`.
        #[arg(long, default_value = "~/.npm-mount/mnt")]
        shared_mnt: PathBuf,

        /// NFS attribute cache timeout in seconds.
        #[arg(long, default_value_t = 3600)]
        actimeo: u32,

        /// Disable NFSv3 READDIRPLUS.
        #[arg(long)]
        no_rdirplus: bool,

        /// Use nolocks instead of locallocks.
        #[arg(long)]
        nolocks: bool,

        /// Lockfile watch polling interval in ms (0 disables auto-reload watcher).
        #[arg(long, default_value_t = 500)]
        watch_ms: u64,

        /// TCP port on 127.0.0.1 (0 picks an ephemeral port).
        #[arg(long, default_value_t = 0)]
        port: u16,
    },

    /// Attach and mount node_modules into 1..N worktrees (auto-starts daemon if needed).
    Up {
        /// One or more project/worktree directories.
        #[arg(required = true)]
        projects: Vec<PathBuf>,

        /// Explicit lockfile path override.
        #[arg(long)]
        lockfile: Option<PathBuf>,

        /// Explicit golden repository checkout to mirror `node_modules` from (zero disk duplication).
        #[arg(long)]
        mirror: Option<PathBuf>,

        /// Disable automatic primary-repo mirror detection for git worktrees.
        #[arg(long)]
        no_mirror: bool,

        /// Use single shared NFS mount + symlink per worktree instead of per-worktree mount_nfs.
        #[arg(long)]
        symlink: bool,

        /// NFS attribute cache timeout in seconds (used if auto-starting daemon).
        #[arg(long, default_value_t = 60)]
        actimeo: u32,

        /// Parallel package hydration concurrency.
        #[arg(long, default_value_t = 32)]
        concurrency: usize,

        /// Parallel mount_nfs concurrency across worktrees.
        #[arg(long, default_value_t = 16)]
        mount_concurrency: usize,
    },

    /// Git worktree wrapper (`add` creates + mounts instantly; `rm` detaches + removes cleanly).
    Wt {
        #[command(subcommand)]
        action: WtAction,
    },

    /// Manage macOS LaunchAgent (`~/Library/LaunchAgents/com.npm-mount.daemon.plist`).
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },

    /// Install or remove automatic `post-checkout` git hook for a repository.
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },

    /// Hot-swap a mounted worktree's package tree from its updated lockfile without unmounting.
    Sync {
        /// Project/worktree directories to sync (defaults to all attached worktrees).
        projects: Vec<PathBuf>,

        /// Sync all attached worktrees.
        #[arg(long)]
        all: bool,

        /// Parallel package hydration concurrency.
        #[arg(long, default_value_t = 32)]
        concurrency: usize,
    },

    /// Add package(s) to a worktree via lockfile-only update and hot-swap in place.
    Add {
        /// Package specs to add (e.g. `lodash` or `zod@3.24.0`).
        #[arg(required = true)]
        packages: Vec<String>,

        /// Project/worktree directory (defaults to current directory).
        #[arg(short, long, default_value = ".")]
        project: PathBuf,

        /// Save to devDependencies.
        #[arg(short = 'D', long)]
        dev: bool,

        /// Parallel package hydration concurrency.
        #[arg(long, default_value_t = 32)]
        concurrency: usize,
    },

    /// Remove package(s) from a worktree via lockfile-only update and hot-swap in place.
    Remove {
        /// Package names to remove.
        #[arg(required = true)]
        packages: Vec<String>,

        /// Project/worktree directory (defaults to current directory).
        #[arg(short, long, default_value = ".")]
        project: PathBuf,

        /// Parallel package hydration concurrency.
        #[arg(long, default_value_t = 32)]
        concurrency: usize,
    },

    /// Reset per-worktree Copy-on-Write overlay back to a clean base tree.
    ResetOverlay {
        /// Project/worktree directories to reset (defaults to all attached worktrees).
        projects: Vec<PathBuf>,

        /// Reset overlays on all attached worktrees.
        #[arg(long)]
        all: bool,
    },

    /// Unmount and forget attached worktrees whose directories were deleted on disk.
    Prune,

    /// Unmount orphaned `127.0.0.1:/ws/*` mounts left behind by a crashed daemon.
    Clean,

    /// Detach and unmount node_modules from worktrees.
    Detach {
        /// Project/worktree directories to detach.
        projects: Vec<PathBuf>,

        /// Detach all currently mounted worktrees.
        #[arg(long)]
        all: bool,
    },

    /// Show daemon status, mounted worktrees, overlay memory, and CAS pack stats.
    Status,

    /// Unmount all worktrees and stop the shared daemon cleanly.
    Stop,
}

#[derive(Subcommand, Debug)]
enum WtAction {
    /// Run `git worktree add <path> [args...]` and immediately mount `node_modules`.
    Add {
        /// Destination path for the new git worktree.
        path: PathBuf,

        /// Optional branch/commit or extra flags forwarded to `git worktree add`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        git_args: Vec<String>,
    },
    /// Detach `npm-mount` cleanly and run `git worktree remove <path>`.
    Rm {
        /// Worktree path to remove.
        path: PathBuf,

        /// Pass `--force` to `git worktree remove`.
        #[arg(short, long)]
        force: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ServiceAction {
    /// Install and load the macOS LaunchAgent so `npm-mount daemon` starts at login.
    Install,
    /// Unload and remove the macOS LaunchAgent.
    Uninstall,
    /// Show LaunchAgent plist and daemon status.
    Status,
}

#[derive(Subcommand, Debug)]
enum HookAction {
    /// Install an idempotent `post-checkout` hook that mounts `node_modules` for new worktrees.
    Install {
        /// Target git repository (defaults to current directory).
        #[arg(default_value = ".")]
        repo: PathBuf,
    },
    /// Remove the `npm-mount` snippet from `post-checkout`.
    Uninstall {
        /// Target git repository (defaults to current directory).
        #[arg(default_value = ".")]
        repo: PathBuf,
    },
}

fn expand_tilde(path: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    if s == "~" {
        return dirs::home_dir().unwrap_or_else(|| path.to_path_buf());
    }
    if let Some(rest) = s.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    path.to_path_buf()
}

async fn ensure_daemon_running(
    socket_path: &Path,
    cas_dir: &Path,
    no_local_cache: bool,
    actimeo: u32,
) -> Result<()> {
    if send_request(socket_path, &DaemonRequest::Ping).await.is_ok() {
        return Ok(());
    }

    let exe = std::env::current_exe().context("failed to resolve current binary path")?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--cas-dir")
        .arg(cas_dir)
        .arg("--socket")
        .arg(socket_path);
    if no_local_cache {
        cmd.arg("--no-local-cache");
    }
    cmd.arg("daemon")
        .arg("--actimeo")
        .arg(actimeo.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    cmd.spawn()
        .context("failed to spawn background npm-mount daemon")?;

    for _ in 0..100 {
        if send_request(socket_path, &DaemonRequest::Ping).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    bail!(
        "timed out waiting for npm-mount daemon to listen at {}",
        socket_path.display()
    );
}

async fn run_lockfile_mutation(
    project_dir: &Path,
    kind: LockfileKind,
    is_add: bool,
    dev: bool,
    packages: &[String],
) -> Result<()> {
    let (bin, mut args): (&str, Vec<&str>) = match (kind, is_add) {
        (LockfileKind::PackageLockJson, true) => {
            let mut a = vec!["install", "--package-lock-only", "--no-audit", "--no-fund"];
            if dev {
                a.push("--save-dev");
            }
            ("npm", a)
        }
        (LockfileKind::PackageLockJson, false) => {
            ("npm", vec!["uninstall", "--package-lock-only", "--no-audit", "--no-fund"])
        }
        (LockfileKind::PnpmLockYaml, true) => {
            let mut a = vec!["add", "--lockfile-only"];
            if dev {
                a.push("-D");
            }
            ("pnpm", a)
        }
        (LockfileKind::PnpmLockYaml, false) => ("pnpm", vec!["remove", "--lockfile-only"]),
        (LockfileKind::BunLock, true) => {
            let mut a = vec!["add", "--lockfile-only"];
            if dev {
                a.push("-d");
            }
            ("bun", a)
        }
        (LockfileKind::BunLock, false) => ("bun", vec!["remove", "--lockfile-only"]),
    };
    for p in packages {
        args.push(p.as_str());
    }

    let output = Command::new(bin)
        .args(&args)
        .current_dir(project_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .with_context(|| format!("failed to run `{bin} {}`", args.join(" ")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "`{bin} {}` failed ({}): {}{}",
            args.join(" "),
            output.status,
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let default_filter = if cli.verbose {
        "npm_mount=debug,nfsserve=info"
    } else {
        "npm_mount=warn,nfsserve=error"
    };
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .init();

    let cas_dir = expand_tilde(&cli.cas_dir);
    let socket_path = expand_tilde(&cli.socket);

    match cli.command {
        Commands::Warm {
            project,
            lockfile,
            concurrency,
        } => {
            let t0 = Instant::now();
            let project_dir = expand_tilde(&project)
                .canonicalize()
                .with_context(|| format!("project not found: {}", project.display()))?;
            let parsed = parse_lockfile_in_dir(&project_dir, lockfile.as_deref())?;
            let npmrc = NpmrcConfig::load_for_project(&project_dir);
            let cas = CasStore::open(cas_dir.clone(), !cli.no_local_cache)?;
            let (manifests, stats) = cas
                .hydrate_packages_with_auth(&parsed.packages, concurrency, &npmrc)
                .await?;
            let tree = PackageTree::build_with_links(
                parsed.content_hash,
                &parsed.packages,
                &parsed.workspace_links,
                &manifests,
            );
            let dt = t0.elapsed().as_millis();
            println!(
                "warmed {} ({}): {} packages, {} files, {} bins in {}ms (cas={}, bun={}, npm={}, registry={}, pack={:.1} MiB)",
                project_dir.display(),
                parsed.kind.as_str(),
                tree.package_count,
                tree.file_count,
                tree.bin_count,
                dt,
                stats.from_cas,
                stats.from_bun_cache,
                stats.from_npm_cache,
                stats.from_registry,
                cas.pack_size_bytes() as f64 / (1024.0 * 1024.0),
            );
        }

        Commands::Mount {
            project,
            lockfile,
            mountpoint,
            actimeo,
            no_rdirplus,
            nolocks,
            concurrency,
            port,
        } => {
            let t0 = Instant::now();
            let project_dir = expand_tilde(&project)
                .canonicalize()
                .with_context(|| format!("project not found: {}", project.display()))?;
            let mp = mountpoint
                .as_deref()
                .map(expand_tilde)
                .unwrap_or_else(|| project_dir.join("node_modules"));

            let parsed = parse_lockfile_in_dir(&project_dir, lockfile.as_deref())?;
            let npmrc = NpmrcConfig::load_for_project(&project_dir);
            let cas = CasStore::open(cas_dir.clone(), !cli.no_local_cache)?;
            let (manifests, stats) = cas
                .hydrate_packages_with_auth(&parsed.packages, concurrency, &npmrc)
                .await?;
            let tree = PackageTree::build_with_links(
                parsed.content_hash,
                &parsed.packages,
                &parsed.workspace_links,
                &manifests,
            );

            let vfs = NpmMountVfs::new(cas.clone());
            vfs.register_workspace("default".to_string(), mp.display().to_string(), tree.clone());

            let bind_addr = format!("127.0.0.1:{port}");
            let listener = NFSTcpListener::bind(&bind_addr, SharedNpmMountVfs(vfs))
                .await
                .with_context(|| format!("failed to bind NFSv3 on {bind_addr}"))?;
            let actual_port = listener.get_listen_port();
            let server_handle = tokio::spawn(async move {
                if let Err(e) = listener.handle_forever().await {
                    tracing::error!("NFSv3 server stopped: {e}");
                }
            });

            let opts = MountOptions {
                actimeo,
                rdirplus: !no_rdirplus,
                locallocks: !nolocks,
                ..Default::default()
            };

            if let Err(e) = mount_nfs_macos(actual_port, "/ws/default", &mp, &opts).await {
                server_handle.abort();
                return Err(e);
            }

            eprintln!(
                "npm-mount: mounted {} ({}, {} pkgs, {} files, {} bins) in {}ms (cas={}, local={}, net={}, pack={:.1} MiB)",
                mp.display(),
                parsed.kind.as_str(),
                tree.package_count,
                tree.file_count,
                tree.bin_count,
                t0.elapsed().as_millis(),
                stats.from_cas,
                stats.from_bun_cache + stats.from_npm_cache,
                stats.from_registry,
                cas.pack_size_bytes() as f64 / (1024.0 * 1024.0),
            );
            eprintln!("Press Ctrl+C to unmount.");

            wait_for_signal().await;
            eprintln!("\nnpm-mount: unmounting {}...", mp.display());
            let umount_res = unmount_macos(&mp).await;
            server_handle.abort();
            umount_res?;
            eprintln!("npm-mount: unmounted cleanly.");
        }

        Commands::Daemon {
            shared_mnt,
            actimeo,
            no_rdirplus,
            nolocks,
            watch_ms,
            port,
        } => {
            let cfg = DaemonConfig {
                socket_path,
                cas_dir,
                shared_mnt_dir: expand_tilde(&shared_mnt),
                nfs_port: port,
                use_local_caches: !cli.no_local_cache,
                watch_interval_ms: watch_ms,
                mount_opts: MountOptions {
                    actimeo,
                    rdirplus: !no_rdirplus,
                    locallocks: !nolocks,
                    ..Default::default()
                },
            };
            run_daemon(cfg).await?;
        }

        Commands::Up {
            projects,
            lockfile,
            mirror,
            no_mirror,
            symlink,
            actimeo,
            concurrency,
            mount_concurrency,
        } => {
            ensure_daemon_running(&socket_path, &cas_dir, cli.no_local_cache, actimeo).await?;
            let project_strs: Vec<String> = projects
                .iter()
                .map(|p| expand_tilde(p).display().to_string())
                .collect();
            let req = DaemonRequest::Attach {
                projects: project_strs,
                lockfile: lockfile.map(|p| expand_tilde(&p).display().to_string()),
                mirror: mirror.map(|p| expand_tilde(&p).display().to_string()),
                no_mirror,
                symlink_mode: symlink,
                concurrency,
                mount_concurrency,
            };
            match send_request(&socket_path, &req).await? {
                DaemonResponse::Attached { items, elapsed_ms } => {
                    println!(
                        "mounted {} worktree(s) in {}ms ({} mode):",
                        items.len(),
                        elapsed_ms,
                        items
                            .first()
                            .map(|i| i.mode.as_str())
                            .unwrap_or("nfs_mount")
                    );
                    for item in items.iter().take(10) {
                        let sub = if item.subpackage_links > 0 {
                            format!(", {} subpkg links", item.subpackage_links)
                        } else {
                            String::new()
                        };
                        println!(
                            "  {} -> {} ({}, {} pkgs, {} files, {} bins{})",
                            item.ws_name,
                            item.mountpoint,
                            item.lockfile,
                            item.packages,
                            item.files,
                            item.bins,
                            sub
                        );
                    }
                    if items.len() > 10 {
                        println!("  ... and {} more", items.len() - 10);
                    }
                }
                DaemonResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected daemon response: {other:?}"),
            }
        }

        Commands::Wt { action } => match action {
            WtAction::Add { path, git_args } => {
                let t0 = Instant::now();
                let target = expand_tilde(&path);
                let mut cmd = Command::new("git");
                cmd.arg("worktree").arg("add").arg(&target).args(&git_args);
                let out = cmd.output().await.context("failed to run `git worktree add`")?;
                if !out.status.success() {
                    bail!(
                        "git worktree add failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
                ensure_daemon_running(&socket_path, &cas_dir, cli.no_local_cache, 3600).await?;
                let canon = target.canonicalize().unwrap_or(target);
                let req = DaemonRequest::Attach {
                    projects: vec![canon.display().to_string()],
                    lockfile: None,
                    mirror: None,
                    no_mirror: false,
                    symlink_mode: false,
                    concurrency: 32,
                    mount_concurrency: 16,
                };
                match send_request(&socket_path, &req).await? {
                    DaemonResponse::Attached { items, .. } => {
                        if let Some(it) = items.first() {
                            println!(
                                "worktree ready at {} ({}, {} pkgs, {} files, {} subpkg links) in {}ms",
                                canon.display(),
                                it.mode,
                                it.packages,
                                it.files,
                                it.subpackage_links,
                                t0.elapsed().as_millis()
                            );
                        }
                    }
                    DaemonResponse::Error { message } => bail!("{message}"),
                    other => bail!("unexpected daemon response: {other:?}"),
                }
            }
            WtAction::Rm { path, force } => {
                let target = expand_tilde(&path);
                let canon = target.canonicalize().unwrap_or_else(|_| target.clone());
                let _ = send_request(
                    &socket_path,
                    &DaemonRequest::Detach {
                        projects: vec![canon.display().to_string()],
                        all: false,
                    },
                )
                .await;
                let mut cmd = Command::new("git");
                cmd.arg("worktree").arg("remove");
                if force {
                    cmd.arg("--force");
                }
                cmd.arg(&canon);
                let out = cmd
                    .output()
                    .await
                    .context("failed to run `git worktree remove`")?;
                if !out.status.success() {
                    bail!(
                        "git worktree remove failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
                println!("detached and removed worktree {}", canon.display());
            }
        },

        Commands::Service { action } => {
            let home = dirs::home_dir().context("could not determine HOME directory")?;
            let plist_dir = home.join("Library/LaunchAgents");
            let plist_path = plist_dir.join("com.npm-mount.daemon.plist");
            let log_path = home.join(".npm-mount/daemon.log");

            match action {
                ServiceAction::Install => {
                    std::fs::create_dir_all(&plist_dir)?;
                    if let Some(p) = log_path.parent() {
                        std::fs::create_dir_all(p)?;
                    }
                    let exe = std::env::current_exe()?.canonicalize()?;
                    let plist = format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.npm-mount.daemon</string>
  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
    <string>--cas-dir</string>
    <string>{}</string>
    <string>--socket</string>
    <string>{}</string>
    <string>daemon</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{}</string>
  <key>StandardErrorPath</key>
  <string>{}</string>
</dict>
</plist>
"#,
                        exe.display(),
                        cas_dir.display(),
                        socket_path.display(),
                        log_path.display(),
                        log_path.display()
                    );
                    std::fs::write(&plist_path, plist)?;
                    let _ = Command::new("/bin/launchctl")
                        .args(["unload", "-w"])
                        .arg(&plist_path)
                        .output()
                        .await;
                    let out = Command::new("/bin/launchctl")
                        .args(["load", "-w"])
                        .arg(&plist_path)
                        .output()
                        .await?;
                    if !out.status.success() {
                        bail!(
                            "launchctl load failed: {}",
                            String::from_utf8_lossy(&out.stderr).trim()
                        );
                    }
                    println!("installed and loaded LaunchAgent {}", plist_path.display());
                }
                ServiceAction::Uninstall => {
                    if plist_path.exists() {
                        let _ = Command::new("/bin/launchctl")
                            .args(["unload", "-w"])
                            .arg(&plist_path)
                            .output()
                            .await;
                        std::fs::remove_file(&plist_path)?;
                        println!("unloaded and removed {}", plist_path.display());
                    } else {
                        println!("LaunchAgent not installed.");
                    }
                }
                ServiceAction::Status => {
                    println!(
                        "LaunchAgent plist: {} ({})",
                        plist_path.display(),
                        if plist_path.exists() { "installed" } else { "not installed" }
                    );
                    if let Ok(DaemonResponse::Pong { pid, nfs_port }) =
                        send_request(&socket_path, &DaemonRequest::Ping).await
                    {
                        println!("daemon running: pid={pid}, nfs=127.0.0.1:{nfs_port}");
                    } else {
                        println!("daemon running: no");
                    }
                }
            }
        }

        Commands::Hook { action } => {
            const MARKER_START: &str = "# >>> npm-mount auto-attach >>>";
            const MARKER_END: &str = "# <<< npm-mount auto-attach <<<";
            match action {
                HookAction::Install { repo } => {
                    let repo_dir = expand_tilde(&repo).canonicalize()?;
                    let out = Command::new("git")
                        .args(["rev-parse", "--git-common-dir"])
                        .current_dir(&repo_dir)
                        .output()
                        .await?;
                    if !out.status.success() {
                        bail!("not a git repository: {}", repo_dir.display());
                    }
                    let common = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
                    let hooks_dir = if common.is_absolute() {
                        common.join("hooks")
                    } else {
                        repo_dir.join(common).join("hooks")
                    };
                    std::fs::create_dir_all(&hooks_dir)?;
                    let hook_path = hooks_dir.join("post-checkout");
                    let existing = std::fs::read_to_string(&hook_path).unwrap_or_default();
                    if existing.contains(MARKER_START) {
                        println!("hook already installed in {}", hook_path.display());
                    } else {
                        let exe = std::env::current_exe()?.canonicalize()?;
                        let snippet = format!(
                            "\n{MARKER_START}\nif [ \"$3\" = \"1\" ] && [ ! -e \"node_modules\" ] && [ -x \"{}\" ]; then\n  \"{}\" up . >/dev/null 2>&1 || true\nfi\n{MARKER_END}\n",
                            exe.display(),
                            exe.display()
                        );
                        let new_content = if existing.trim().is_empty() {
                            format!("#!/bin/sh\n{snippet}")
                        } else {
                            format!("{existing}{snippet}")
                        };
                        std::fs::write(&hook_path, new_content)?;
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))?;
                        println!("installed post-checkout hook at {}", hook_path.display());
                    }
                }
                HookAction::Uninstall { repo } => {
                    let repo_dir = expand_tilde(&repo).canonicalize()?;
                    let out = Command::new("git")
                        .args(["rev-parse", "--git-common-dir"])
                        .current_dir(&repo_dir)
                        .output()
                        .await?;
                    if !out.status.success() {
                        bail!("not a git repository: {}", repo_dir.display());
                    }
                    let common = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
                    let hook_path = if common.is_absolute() {
                        common.join("hooks/post-checkout")
                    } else {
                        repo_dir.join(common).join("hooks/post-checkout")
                    };
                    if let Ok(existing) = std::fs::read_to_string(&hook_path)
                        && let (Some(s), Some(e)) =
                            (existing.find(MARKER_START), existing.find(MARKER_END))
                    {
                        let cleaned = format!(
                            "{}{}",
                            existing[..s].trim_end(),
                            &existing[e + MARKER_END.len()..]
                        );
                        std::fs::write(&hook_path, cleaned)?;
                        println!("removed npm-mount hook from {}", hook_path.display());
                    } else {
                        println!("no npm-mount hook found.");
                    }
                }
            }
        }

        Commands::Sync {
            projects,
            all,
            concurrency,
        } => {
            let project_strs: Vec<String> = projects
                .iter()
                .map(|p| expand_tilde(p).display().to_string())
                .collect();
            let req = DaemonRequest::Sync {
                projects: project_strs,
                all,
                concurrency,
            };
            match send_request(&socket_path, &req).await? {
                DaemonResponse::Synced { items, elapsed_ms } => {
                    let changed = items.iter().filter(|i| i.changed).count();
                    println!(
                        "synced {} worktree(s) ({} hot-swapped) in {}ms:",
                        items.len(),
                        changed,
                        elapsed_ms
                    );
                    for item in items {
                        println!(
                            "  {} ({}) gen={} {} pkgs, {} files",
                            item.project,
                            if item.changed { "swapped" } else { "unchanged" },
                            item.tree_gen,
                            item.packages,
                            item.files
                        );
                    }
                }
                DaemonResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected daemon response: {other:?}"),
            }
        }

        Commands::Add {
            packages,
            project,
            dev,
            concurrency,
        } => {
            let t0 = Instant::now();
            let project_dir = expand_tilde(&project)
                .canonicalize()
                .with_context(|| format!("project not found: {}", project.display()))?;
            let (kind, _) = detect_lockfile(&project_dir, None)?;
            run_lockfile_mutation(&project_dir, kind, true, dev, &packages).await?;

            // If daemon is running, hot-swap this worktree in place (or attach if not yet mounted).
            if send_request(&socket_path, &DaemonRequest::Ping).await.is_ok() {
                let sync_resp = send_request(
                    &socket_path,
                    &DaemonRequest::Sync {
                        projects: vec![project_dir.display().to_string()],
                        all: false,
                        concurrency,
                    },
                )
                .await?;
                match sync_resp {
                    DaemonResponse::Synced { items, .. } if !items.is_empty() => {
                        let it = &items[0];
                        println!(
                            "added {} and hot-swapped {} (gen={}, {} pkgs, {} files) in {}ms",
                            packages.join(" "),
                            project_dir.display(),
                            it.tree_gen,
                            it.packages,
                            it.files,
                            t0.elapsed().as_millis()
                        );
                    }
                    DaemonResponse::Error { message } => bail!("{message}"),
                    _ => {
                        println!(
                            "updated {} in {}ms (worktree not attached to daemon; run `npm-mount up` to mount)",
                            kind.as_str(),
                            t0.elapsed().as_millis()
                        );
                    }
                }
            } else {
                println!(
                    "updated {} in {}ms (daemon not running; run `npm-mount up` to mount)",
                    kind.as_str(),
                    t0.elapsed().as_millis()
                );
            }
        }

        Commands::Remove {
            packages,
            project,
            concurrency,
        } => {
            let t0 = Instant::now();
            let project_dir = expand_tilde(&project)
                .canonicalize()
                .with_context(|| format!("project not found: {}", project.display()))?;
            let (kind, _) = detect_lockfile(&project_dir, None)?;
            run_lockfile_mutation(&project_dir, kind, false, false, &packages).await?;

            if send_request(&socket_path, &DaemonRequest::Ping).await.is_ok() {
                let sync_resp = send_request(
                    &socket_path,
                    &DaemonRequest::Sync {
                        projects: vec![project_dir.display().to_string()],
                        all: false,
                        concurrency,
                    },
                )
                .await?;
                match sync_resp {
                    DaemonResponse::Synced { items, .. } if !items.is_empty() => {
                        let it = &items[0];
                        println!(
                            "removed {} and hot-swapped {} (gen={}, {} pkgs, {} files) in {}ms",
                            packages.join(" "),
                            project_dir.display(),
                            it.tree_gen,
                            it.packages,
                            it.files,
                            t0.elapsed().as_millis()
                        );
                    }
                    DaemonResponse::Error { message } => bail!("{message}"),
                    _ => {
                        println!(
                            "updated {} in {}ms",
                            kind.as_str(),
                            t0.elapsed().as_millis()
                        );
                    }
                }
            } else {
                println!("updated {} in {}ms", kind.as_str(), t0.elapsed().as_millis());
            }
        }

        Commands::ResetOverlay { projects, all } => {
            let project_strs: Vec<String> = projects
                .iter()
                .map(|p| expand_tilde(p).display().to_string())
                .collect();
            match send_request(
                &socket_path,
                &DaemonRequest::ResetOverlay {
                    projects: project_strs,
                    all,
                },
            )
            .await?
            {
                DaemonResponse::OverlayReset {
                    workspaces,
                    freed_nodes,
                    freed_bytes,
                } => {
                    println!(
                        "reset overlay on {} worktree(s) (freed {} nodes, {:.2} MiB)",
                        workspaces,
                        freed_nodes,
                        freed_bytes as f64 / (1024.0 * 1024.0)
                    );
                }
                DaemonResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected daemon response: {other:?}"),
            }
        }

        Commands::Prune => match send_request(&socket_path, &DaemonRequest::Prune).await? {
            DaemonResponse::Pruned { removed } => {
                println!("pruned {} deleted worktree(s).", removed.len());
                for r in removed {
                    println!("  {r}");
                }
            }
            DaemonResponse::Error { message } => bail!("{message}"),
            other => bail!("unexpected daemon response: {other:?}"),
        },

        Commands::Clean => {
            if send_request(&socket_path, &DaemonRequest::Ping).await.is_ok() {
                bail!("daemon is currently running; use `npm-mount detach --all` or `npm-mount stop` instead");
            }
            let mounts = list_active_npm_mounts().await?;
            let mut unmounted = 0usize;
            for (remote, mp) in mounts {
                if unmount_macos(&mp).await.is_ok() {
                    println!("unmounted orphan {remote} -> {}", mp.display());
                    unmounted += 1;
                }
            }
            println!("cleaned {unmounted} orphaned mount(s).");
        }

        Commands::Detach { projects, all } => {
            let project_strs: Vec<String> = projects
                .iter()
                .map(|p| expand_tilde(p).display().to_string())
                .collect();
            let req = DaemonRequest::Detach {
                projects: project_strs,
                all,
            };
            match send_request(&socket_path, &req).await? {
                DaemonResponse::Detached { count } => {
                    println!("detached {count} worktree(s).");
                }
                DaemonResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected daemon response: {other:?}"),
            }
        }

        Commands::Status => match send_request(&socket_path, &DaemonRequest::Status).await {
            Ok(DaemonResponse::Status(st)) => {
                println!(
                    "daemon pid={} nfs=127.0.0.1:{} watch={} cas={} ({:.1} MiB, {} pkgs, {} shared trees)",
                    st.pid,
                    st.nfs_port,
                    if st.watch_enabled { "on" } else { "off" },
                    st.cas_dir,
                    st.cas_pack_bytes as f64 / (1024.0 * 1024.0),
                    st.cached_packages,
                    st.shared_trees
                );
                if let Some(root) = st.shared_root_mount {
                    println!("shared root mount: {root}");
                }
                println!("mounted worktrees ({}):", st.workspaces.len());
                for ws in st.workspaces {
                    println!(
                        "  [{}] {} -> {} (gen={}, {} pkgs, {} files, overlay: {} nodes / {:.1} KiB)",
                        ws.ws_id,
                        ws.name,
                        ws.mountpoint,
                        ws.tree_gen,
                        ws.packages,
                        ws.files,
                        ws.overlay_nodes,
                        ws.overlay_bytes as f64 / 1024.0
                    );
                }
            }
            Ok(DaemonResponse::Error { message }) => bail!("{message}"),
            Ok(other) => bail!("unexpected response: {other:?}"),
            Err(_) => {
                println!("daemon is not running (socket: {})", socket_path.display());
            }
        },

        Commands::Stop => match send_request(&socket_path, &DaemonRequest::Stop).await {
            Ok(DaemonResponse::Stopping) => {
                for _ in 0..80 {
                    if !socket_path.exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                println!("npm-mount daemon stopped cleanly.");
            }
            Ok(DaemonResponse::Error { message }) => bail!("{message}"),
            Ok(other) => bail!("unexpected response: {other:?}"),
            Err(_) => {
                println!("daemon is not running.");
            }
        },
    }

    Ok(())
}
