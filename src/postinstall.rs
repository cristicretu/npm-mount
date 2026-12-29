use crate::cas::{CasStore, PackageManifest};
use crate::lockfile::{ResolvedPackage, host_npm_cpu, host_npm_os};
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tracing::{info, warn};

/// Read allowlisted build-script package names from `pnpm-workspace.yaml` (`allowBuilds` / `onlyBuiltDependencies`)
/// or `package.json` (`pnpm.onlyBuiltDependencies`).
pub fn load_allowed_builds(project_dir: &Path) -> HashSet<String> {
    let mut allowed = HashSet::new();

    if let Ok(yaml_raw) = fs::read_to_string(project_dir.join("pnpm-workspace.yaml"))
        && let Ok(val) = serde_yaml::from_str::<serde_yaml::Value>(&yaml_raw)
    {
        if let Some(map) = val.get("allowBuilds").and_then(|v| v.as_mapping()) {
            for (k, v) in map {
                if v.as_bool() == Some(true)
                    && let Some(name) = k.as_str()
                {
                    allowed.insert(name.to_string());
                }
            }
        }
        if let Some(seq) = val
            .get("onlyBuiltDependencies")
            .and_then(|v| v.as_sequence())
        {
            for item in seq {
                if let Some(name) = item.as_str() {
                    allowed.insert(name.to_string());
                }
            }
        }
    }

    if let Ok(json_raw) = fs::read_to_string(project_dir.join("package.json"))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&json_raw)
        && let Some(arr) = val
            .get("pnpm")
            .and_then(|p| p.get("onlyBuiltDependencies"))
            .and_then(|v| v.as_array())
    {
        for item in arr {
            if let Some(name) = item.as_str() {
                allowed.insert(name.to_string());
            }
        }
    }

    allowed
}

/// Detect the current Node ABI / major version string so cached native builds stay ABI-compatible.
pub fn current_node_abi() -> String {
    Command::new("node")
        .args(["-p", "process.versions.modules || process.version"])
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
            } else {
                None
            }
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Returns the install/postinstall script string if `package.json` defines one.
pub fn detect_build_script(cas: &CasStore, manifest: &PackageManifest) -> Option<String> {
    let pkg_json = manifest.files.iter().find(|f| f.path == "package.json")?;
    let bytes = cas.read_all(pkg_json.offset, pkg_json.len).ok()?;
    let val: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let scripts = val.get("scripts")?.as_object()?;
    for key in ["install", "postinstall"] {
        if let Some(cmd) = scripts.get(key).and_then(|v| v.as_str())
            && !cmd.trim().is_empty()
        {
            return Some(cmd.to_string());
        }
    }
    None
}

/// Build-artifact cache key incorporating package cache key + Node ABI + OS + CPU.
pub fn built_cache_key(pkg: &ResolvedPackage, node_abi: &str) -> String {
    format!(
        "{}|built:abi={}:{}:{}",
        pkg.cache_key(),
        node_abi,
        host_npm_os(),
        host_npm_cpu()
    )
}

/// Run an allowlisted package's `install`/`postinstall` script ONCE in an isolated scratch directory,
/// then pack the resulting built directory into `store.pack` under its ABI-qualified cache key.
pub fn ensure_built_package(
    cas: &Arc<CasStore>,
    pkg: &ResolvedPackage,
    raw_manifest: &Arc<PackageManifest>,
    node_abi: &str,
) -> Result<Arc<PackageManifest>> {
    let bkey = built_cache_key(pkg, node_abi);
    if let Some(cached) = cas.get_package(&bkey) {
        return Ok(cached);
    }

    let Some(script) = detect_build_script(cas, raw_manifest) else {
        return Ok(raw_manifest.clone());
    };

    let tmp = std::env::temp_dir().join(format!(
        "npm-mount-build-{}-{}",
        std::process::id(),
        blake3::hash(bkey.as_bytes()).to_hex()
    ));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;

    // Materialize raw package into scratch dir
    for f in &raw_manifest.files {
        let dst = tmp.join(&f.path);
        if let Some(p) = dst.parent() {
            fs::create_dir_all(p)?;
        }
        let bytes = cas.read_all(f.offset, f.len)?;
        fs::write(&dst, &bytes)?;
        let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(f.mode));
    }

    info!("running build script for {}@{}: {script}", pkg.name, pkg.version);
    let output = Command::new("/bin/sh")
        .args(["-c", &script])
        .current_dir(&tmp)
        .output()
        .with_context(|| format!("failed to run postinstall for {}@{}", pkg.name, pkg.version))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!(
            "postinstall script failed for {}@{} ({}): {}",
            pkg.name,
            pkg.version,
            output.status,
            stderr.trim()
        );
        let _ = fs::remove_dir_all(&tmp);
        return Ok(raw_manifest.clone());
    }

    let built = cas.ingest_directory_as_key(&tmp, bkey, pkg)?;
    let _ = fs::remove_dir_all(&tmp);
    Ok(built)
}
