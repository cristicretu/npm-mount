use crate::cas::{CasStore, PackageManifest};
use crate::lockfile::LockfileKind;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Seek, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    pub(crate) hash: String,
    path: PathBuf,
    bytes: Arc<[u8]>,
}

pub(crate) type Patches = BTreeMap<String, Patch>;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    patched_dependencies: BTreeMap<String, PathBuf>,
}

#[derive(Deserialize)]
struct Manifest {
    pnpm: Option<Settings>,
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

// Snapshot bytes before looking up the shared tree. The same bytes must later
// be applied, even if a checkout changes a patch during hydration.
pub(crate) fn load(kind: LockfileKind, root: &Path, hash: &mut String) -> Result<Patches> {
    let mut patches = Patches::new();
    if kind != LockfileKind::PnpmLockYaml {
        return Ok(patches);
    }
    let mut paths = BTreeMap::new();
    if let Some(raw) = read_optional(&root.join("package.json"))? {
        let manifest: Manifest =
            serde_json::from_str(&raw).context("reading pnpm settings in package.json")?;
        paths = manifest.pnpm.unwrap_or_default().patched_dependencies;
    }
    if let Some(raw) = read_optional(&root.join("pnpm-workspace.yaml"))? {
        let settings: Settings =
            serde_yaml::from_str(&raw).context("reading pnpm-workspace.yaml")?;
        paths.extend(settings.patched_dependencies);
    }
    if paths.is_empty() {
        return Ok(patches);
    }

    let mut tree_hash = blake3::Hasher::new();
    tree_hash.update(hash.as_bytes());
    for (selector, relative) in paths {
        let path = root.join(relative);
        let bytes = fs::read(&path)
            .with_context(|| format!("reading patch for {selector}: {}", path.display()))?;
        let digest = Sha256::digest(&bytes);
        tree_hash
            .update(selector.as_bytes())
            .update(&[0])
            .update(&digest);
        patches.insert(
            selector,
            Patch {
                hash: hex::encode(digest),
                path,
                bytes: bytes.into(),
            },
        );
    }
    *hash = tree_hash.finalize().to_hex().to_string();
    Ok(patches)
}

impl Patch {
    pub(crate) fn apply(
        &self,
        cas: &CasStore,
        base: &PackageManifest,
    ) -> Result<tempfile::TempDir> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path();
        // Create every parent before any symlink, so extraction cannot
        // follow a link outside the scratch directory.
        for path in base
            .files
            .iter()
            .map(|f| &f.path)
            .chain(base.symlinks.iter().map(|s| &s.path))
        {
            if !Path::new(path)
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
            {
                bail!("invalid package path {path}");
            }
            fs::create_dir_all(root.join(path).parent().unwrap())?;
        }
        for file in &base.files {
            let dst = root.join(&file.path);
            fs::write(&dst, cas.read_all(file.offset, file.len)?)?;
            fs::set_permissions(dst, fs::Permissions::from_mode(file.mode))?;
        }
        for link in &base.symlinks {
            symlink(&link.target, root.join(&link.path))?;
        }

        let mut diff = tempfile::tempfile()?;
        diff.write_all(&self.bytes)?;
        diff.rewind()?;
        let output = Command::new("git")
            .current_dir(root)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CEILING_DIRECTORIES", root.parent().unwrap())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["apply", "--whitespace=nowarn"])
            .stdin(diff)
            .output()
            .context("running git apply (is Git installed?)")?;
        if !output.status.success() {
            bail!(
                "git apply failed for {}: {}",
                self.path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(scratch)
    }
}
