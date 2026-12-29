use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Stdio;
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
            warn!("graceful umount failed ({combined}), retrying with diskutil unmount");
        }
        last_err = combined;
    }

    bail!("failed to unmount {}: {}", mountpoint.display(), last_err);
}

/// Scan active macOS mounts for any `127.0.0.1:/ws/w-*` or `npm-mount` NFS mounts.
pub async fn list_active_npm_mounts() -> Result<Vec<(String, PathBuf)>> {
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
        if !line.starts_with("127.0.0.1:/ws/") {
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
