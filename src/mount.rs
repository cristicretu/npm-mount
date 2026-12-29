use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tracing::warn;

#[derive(Debug, Clone)]
pub struct MountOptions {
    pub actimeo: u32,
    pub rsize: u32,
    pub wsize: u32,
    pub readahead: u32,
    pub rdirplus: bool,
    pub locallocks: bool,
    pub async_io: bool,
}

impl Default for MountOptions {
    fn default() -> Self {
        Self {
            actimeo: 3600,
            rsize: 1048576,
            wsize: 1048576,
            readahead: 64,
            rdirplus: true,
            locallocks: true,
            async_io: true,
        }
    }
}

impl MountOptions {
    pub fn to_nfs_opts(&self, port: u16) -> String {
        let mut parts = vec![
            "rw".to_string(),
            "vers=3".to_string(),
            "tcp".to_string(),
            format!("rsize={}", self.rsize),
            format!("wsize={}", self.wsize),
            format!("readahead={}", self.readahead),
            "soft".to_string(),
            "intr".to_string(),
            "timeo=100".to_string(),
            "retrans=3".to_string(),
            // Keep `timeo` at 10 s. macOS otherwise shortens it to match how fast earlier answers came, and a busy
            // mount then fails reads after a pause of a few seconds.
            "dumbtimer".to_string(),
            "noquota".to_string(),
            format!("actimeo={}", self.actimeo),
            format!("port={port}"),
            format!("mountport={port}"),
        ];
        if self.rdirplus {
            parts.push("rdirplus".to_string());
        } else {
            parts.push("nordirplus".to_string());
        }
        if self.locallocks {
            parts.push("locallocks".to_string());
        } else {
            parts.push("nolocks".to_string());
        }
        if self.async_io {
            parts.push("async".to_string());
        }
        parts.join(",")
    }
}

/// Mount `127.0.0.1:<export_path>` at `mountpoint` using `/sbin/mount_nfs`.
pub async fn mount_nfs_macos(
    port: u16,
    export_path: &str,
    mountpoint: &Path,
    opts: &MountOptions,
) -> Result<()> {
    unmount_leftovers(mountpoint).await?;
    std::fs::create_dir_all(mountpoint).with_context(|| {
        format!(
            "failed to create mountpoint directory {}",
            mountpoint.display()
        )
    })?;

    let opt_str = opts.to_nfs_opts(port);
    let remote = format!("127.0.0.1:{export_path}");
    let output = Command::new("/sbin/mount_nfs")
        .args(["-o", &opt_str, &remote])
        .arg(mountpoint)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("failed to execute /sbin/mount_nfs")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "mount_nfs failed for {} -> {} ({}): {}",
            remote,
            mountpoint.display(),
            output.status,
            stderr.trim()
        );
    }
    Ok(())
}

/// Whether an npm-mount mount is on `mountpoint`, dead or alive.
///
/// Reads the mount table only: touching the path itself waits for a dead server.
pub async fn is_npm_mounted(mountpoint: &Path) -> Result<bool> {
    let resolved = match (mountpoint.parent(), mountpoint.file_name()) {
        (Some(dir), Some(name)) => dir
            .canonicalize()
            .map(|dir| dir.join(name))
            .unwrap_or_else(|_| mountpoint.to_path_buf()),
        _ => mountpoint.to_path_buf(),
    };
    Ok(local_nfs_mounts().await?.iter().any(|(_, mp)| *mp == resolved))
}

/// Remove what a killed daemon left on `mountpoint`.
///
/// Mounting on top of a dead mount works once, but then neither of the two can be unmounted.
async fn unmount_leftovers(mountpoint: &Path) -> Result<()> {
    for _ in 0..4 {
        if !is_npm_mounted(mountpoint).await? {
            return Ok(());
        }
        unmount_macos(mountpoint).await.with_context(|| {
            format!(
                "{} is still mounted by an npm-mount daemon that is gone, and macOS won't let go of it. \
                 Restarting the Mac removes it",
                mountpoint.display()
            )
        })?;
    }
    Ok(())
}

/// Make the kernel look at a mounted `node_modules` again after its content was swapped.
///
/// Attributes are cached for an hour (`actimeo`), so without this every file that was read before
/// keeps its old content. Removing a name always makes macOS fetch the folder's attributes first,
/// whatever it has cached; the new mtime then drops the cached names, and everything below is
/// looked up again under its new id. The name doesn't exist, so nothing is removed.
pub async fn refresh_mount(mountpoint: &Path) {
    let probe = mountpoint.join(".npm-mount-refresh");
    let refresh = tokio::task::spawn_blocking(move || std::fs::remove_file(probe));
    if tokio::time::timeout(Duration::from_secs(5), refresh)
        .await
        .is_err()
    {
        warn!("{} did not answer a refresh", mountpoint.display());
    }
}

/// Cleanly unmount an NFS mountpoint on macOS (falls back to `diskutil unmount [force]`).
pub async fn unmount_macos(mountpoint: &Path) -> Result<()> {
    // Handle symlink mode cleanup gracefully.
    if let Ok(meta) = std::fs::symlink_metadata(mountpoint)
        && meta.file_type().is_symlink()
    {
        std::fs::remove_file(mountpoint)
            .with_context(|| format!("failed to remove symlink {}", mountpoint.display()))?;
        return Ok(());
    }

    let attempts: &[(&str, &[&str])] = &[
        ("/sbin/umount", &[]),
        ("/sbin/umount", &["-f"]),
        ("/usr/sbin/diskutil", &["unmount"]),
        ("/usr/sbin/diskutil", &["unmount", "force"]),
    ];

    let mut last_err = String::new();
    for (idx, (bin, args)) in attempts.iter().enumerate() {
        let output = Command::new(bin)
            .args(*args)
            .arg(mountpoint)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .with_context(|| format!("failed to execute {bin}"))?;

        if output.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let combined = format!("{} {}", stdout.trim(), stderr.trim())
            .trim()
            .to_string();

        if combined.contains("not currently mounted")
            || combined.contains("already unmounted")
            || combined.contains("not found")
        {
            return Ok(());
        }

        if idx == 0 {
            warn!("graceful umount failed ({combined}), retrying with force");
        }
        last_err = combined;
    }

    bail!("failed to unmount {}: {}", mountpoint.display(), last_err);
}

/// Scan active macOS mounts for any `127.0.0.1:/ws/w-*` or `npm-mount` NFS mounts.
pub async fn list_active_npm_mounts() -> Result<Vec<(String, PathBuf)>> {
    let mut mounts = local_nfs_mounts().await?;
    mounts.retain(|(remote, _)| remote.starts_with("127.0.0.1:/ws/"));
    Ok(mounts)
}

/// Every NFS mount served from this computer: `/ws/<name>`, or `/` for the shared one.
async fn local_nfs_mounts() -> Result<Vec<(String, PathBuf)>> {
    let output = Command::new("/sbin/mount")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("failed to execute /sbin/mount")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut found = Vec::new();
    for line in stdout.lines() {
        // Format: `127.0.0.1:/ws/w-xxxx on /path/to/node_modules (nfs, ...)`
        if !line.starts_with("127.0.0.1:/ws/") && !line.starts_with("127.0.0.1:/ on ") {
            continue;
        }
        let Some((remote, rest)) = line.split_once(" on ") else {
            continue;
        };
        let Some((mp_str, _)) = rest.rsplit_once(" (") else {
            continue;
        };
        found.push((remote.to_string(), PathBuf::from(mp_str)));
    }
    Ok(found)
}
