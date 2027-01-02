use crate::npmrc::NpmrcConfig;
use crate::patches::{self, Patch, Patches};
use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockfileKind {
    PackageLockJson,
    PnpmLockYaml,
    BunLock,
}

impl LockfileKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            LockfileKind::PackageLockJson => "package-lock.json",
            LockfileKind::PnpmLockYaml => "pnpm-lock.yaml",
            LockfileKind::BunLock => "bun.lock",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPackage {
    /// Path relative to `node_modules/`, e.g. `react`, `@babel/core`, `vite/node_modules/esbuild`.
    pub install_path: String,
    /// Canonical npm package name, e.g. `react` or `@babel/core`.
    pub name: String,
    /// Exact resolved version, e.g. `19.3.1`.
    pub version: String,
    /// Tarball download URL.
    pub tarball_url: String,
    /// SRI integrity string if present, e.g. `sha512-...`.
    pub integrity: Option<String>,
    /// Binary mappings from lockfile if present (bin_name -> relative target path).
    pub bin: BTreeMap<String, String>,
    /// Whether the lockfile indicates this package has binaries.
    pub has_bin: bool,
    /// Whether this package was marked optional.
    pub optional: bool,
    /// Whether it comes inside the tarball of the package it is nested in (`bundleDependencies`).
    /// It is not downloaded: the version in the lockfile can differ from the one in the tarball.
    pub bundled: bool,
    pub patch: Option<Patch>,
}

impl ResolvedPackage {
    /// Stable cache key identifying the tarball and any applied patch.
    pub fn cache_key(&self) -> String {
        let source = self.integrity.as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.tarball_url);
        let mut key = format!("{}@{}|{}", self.name, self.version, source);
        if let Some(patch) = &self.patch {
            key.push_str("|patch_hash=");
            key.push_str(&patch.hash);
        }
        key
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceLink {
    /// Path relative to `node_modules/`, e.g. `@acme/shared` or `shared`.
    pub install_path: String,
    /// Target path relative to the project/worktree root, e.g. `packages/shared`.
    pub target_rel_project: String,
}

#[derive(Debug, Clone)]
pub struct ParsedLockfile {
    pub kind: LockfileKind,
    pub path: PathBuf,
    /// Hash of lockfile contents + patch inputs + host platform (used to share `Arc<PackageTree>` across worktrees).
    pub content_hash: String,
    pub packages: Vec<ResolvedPackage>,
    /// Monorepo / workspace symlinks pointing to live packages inside the worktree.
    pub workspace_links: Vec<WorkspaceLink>,
}

/// Host OS name in Node/npm convention (`darwin`, `linux`, `win32`).
pub fn host_npm_os() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        std::env::consts::OS
    }
}

/// Host CPU arch in Node/npm convention (`arm64`, `x64`, `ia32`, `arm`).
pub fn host_npm_cpu() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86_64") {
        "x64"
    } else if cfg!(target_arch = "x86") {
        "ia32"
    } else {
        std::env::consts::ARCH
    }
}

/// Implements npm's `os`/`cpu` constraint matching (`!negation` + positive allowlist).
pub fn matches_platform_constraint(constraints: &[String], current: &str) -> bool {
    if constraints.is_empty() {
        return true;
    }
    let mut has_positive = false;
    let mut matched_positive = false;
    for raw in constraints {
        let entry = raw.trim();
        if entry.is_empty() || entry == "any" {
            continue;
        }
        if let Some(neg) = entry.strip_prefix('!') {
            if neg == current {
                return false;
            }
        } else {
            has_positive = true;
            if entry == current {
                matched_positive = true;
            }
        }
    }
    if has_positive {
        matched_positive
    } else {
        true
    }
}

pub fn matches_host_platform(os: &[String], cpu: &[String]) -> bool {
    matches_platform_constraint(os, host_npm_os())
        && matches_platform_constraint(cpu, host_npm_cpu())
}

pub fn default_tarball_url(registry: &str, name: &str, version: &str) -> String {
    let base = registry.trim_end_matches('/');
    let base = if base.is_empty() {
        "https://registry.npmjs.org"
    } else {
        base
    };
    let bare_name = name.rsplit('/').next().unwrap_or(name);
    format!("{base}/{name}/-/{bare_name}-{version}.tgz")
}

/// Auto-detect the lockfile in a project directory (or use an explicit file path).
pub fn detect_lockfile(project_dir: &Path, explicit: Option<&Path>) -> Result<(LockfileKind, PathBuf)> {
    if let Some(path) = explicit {
        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let kind = match fname {
            "package-lock.json" | "npm-shrinkwrap.json" => LockfileKind::PackageLockJson,
            "pnpm-lock.yaml" => LockfileKind::PnpmLockYaml,
            "bun.lock" => LockfileKind::BunLock,
            other => bail!("unsupported lockfile name: {other} (expected package-lock.json, pnpm-lock.yaml, or bun.lock)"),
        };
        return Ok((kind, path.to_path_buf()));
    }

    // Check package.json `packageManager` hint if multiple lockfiles exist.
    let pkg_json_path = project_dir.join("package.json");
    let pm_hint = std::fs::read_to_string(&pkg_json_path)
        .ok()
        .and_then(|s| serde_json::from_str::<JsonValue>(&s).ok())
        .and_then(|v| v.get("packageManager").and_then(|p| p.as_str()).map(String::from));

    let candidates: &[(&str, LockfileKind)] = match pm_hint.as_deref() {
        Some(h) if h.starts_with("pnpm") => &[
            ("pnpm-lock.yaml", LockfileKind::PnpmLockYaml),
            ("package-lock.json", LockfileKind::PackageLockJson),
            ("bun.lock", LockfileKind::BunLock),
        ],
        Some(h) if h.starts_with("bun") => &[
            ("bun.lock", LockfileKind::BunLock),
            ("package-lock.json", LockfileKind::PackageLockJson),
            ("pnpm-lock.yaml", LockfileKind::PnpmLockYaml),
        ],
        _ => &[
            ("package-lock.json", LockfileKind::PackageLockJson),
            ("pnpm-lock.yaml", LockfileKind::PnpmLockYaml),
            ("bun.lock", LockfileKind::BunLock),
        ],
    };

    for (name, kind) in candidates {
        let p = project_dir.join(name);
        if p.is_file() {
            return Ok((*kind, p));
        }
    }

    bail!(
        "no supported lockfile (package-lock.json, pnpm-lock.yaml, bun.lock) found in {}",
        project_dir.display()
    )
}

pub fn compute_lockfile_hash(kind: LockfileKind, raw: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(kind.as_str().as_bytes());
    hasher.update(b":");
    hasher.update(host_npm_os().as_bytes());
    hasher.update(b":");
    hasher.update(host_npm_cpu().as_bytes());
    hasher.update(b":");
    hasher.update(raw);
    hasher.finalize().to_hex().to_string()
}

/// Detect and read raw lockfile bytes + compute its platform-qualified blake3 hash
/// without paying JSON/YAML parse cost when the `PackageTree` is already cached.
pub fn read_and_hash_lockfile(
    project_dir: &Path,
    explicit: Option<&Path>,
) -> Result<(LockfileKind, PathBuf, String, String)> {
    let (kind, path) = detect_lockfile(project_dir, explicit)?;
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read lockfile {}", path.display()))?;
    let content_hash = compute_lockfile_hash(kind, raw.as_bytes());
    Ok((kind, path, content_hash, raw))
}

pub fn parse_lockfile_in_dir(project_dir: &Path, explicit: Option<&Path>) -> Result<ParsedLockfile> {
    let npmrc = NpmrcConfig::load_for_project(project_dir);
    let (kind, path, content_hash, raw) = read_and_hash_lockfile(project_dir, explicit)?;
    let mut hash = content_hash;
    let patches = patches::load(kind, project_dir, &mut hash)?;
    parse_with_patches(kind, path, hash, &raw, &npmrc, &patches)
}

pub fn parse_lockfile_str(kind: LockfileKind, path: PathBuf, raw: &str) -> Result<ParsedLockfile> {
    let content_hash = compute_lockfile_hash(kind, raw.as_bytes());
    parse_lockfile_str_with_hash_and_npmrc(kind, path, content_hash, raw, &NpmrcConfig::default())
}

pub fn parse_lockfile_str_with_hash(
    kind: LockfileKind,
    path: PathBuf,
    content_hash: String,
    raw: &str,
) -> Result<ParsedLockfile> {
    parse_lockfile_str_with_hash_and_npmrc(kind, path, content_hash, raw, &NpmrcConfig::default())
}

pub fn parse_lockfile_str_with_hash_and_npmrc(
    kind: LockfileKind,
    path: PathBuf,
    content_hash: String,
    raw: &str,
    npmrc: &NpmrcConfig,
) -> Result<ParsedLockfile> {
    let mut hash = content_hash;
    let patches = patches::load(kind, path.parent().unwrap_or(Path::new(".")), &mut hash)?;
    parse_with_patches(kind, path, hash, raw, npmrc, &patches)
}

pub(crate) fn parse_with_patches(
    kind: LockfileKind,
    path: PathBuf,
    content_hash: String,
    raw: &str,
    npmrc: &NpmrcConfig,
    patches: &Patches,
) -> Result<ParsedLockfile> {
    let (mut packages, workspace_links) = match kind {
        LockfileKind::PackageLockJson => parse_package_lock_json_full(raw, npmrc)?,
        LockfileKind::PnpmLockYaml => parse_pnpm(raw, npmrc, patches)?,
        LockfileKind::BunLock => parse_bun_lock_full(raw, npmrc)?,
    };

    // Sort by nesting depth first so top-level packages always take priority in `.bin/`.
    packages.sort_by(|a, b| {
        let da = a.install_path.matches("node_modules/").count();
        let db = b.install_path.matches("node_modules/").count();
        da.cmp(&db).then_with(|| a.install_path.cmp(&b.install_path))
    });

    Ok(ParsedLockfile {
        kind,
        path,
        content_hash,
        packages,
        workspace_links,
    })
}

fn parse_string_or_vec(val: Option<&JsonValue>) -> Vec<String> {
    match val {
        Some(JsonValue::String(s)) => vec![s.clone()],
        Some(JsonValue::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

fn normalize_bin_rel(s: &str) -> String {
    s.replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

fn parse_bin_field(pkg_name: &str, val: Option<&JsonValue>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    match val {
        Some(JsonValue::String(s)) => {
            let cmd = pkg_name.rsplit('/').next().unwrap_or(pkg_name);
            let target = normalize_bin_rel(s);
            if !target.is_empty() {
                out.insert(cmd.to_string(), target);
            }
        }
        Some(JsonValue::Object(map)) => {
            for (k, v) in map {
                if let Some(s) = v.as_str() {
                    let target = normalize_bin_rel(s);
                    if !target.is_empty() {
                        out.insert(k.clone(), target);
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// Extract canonical package name from a `node_modules/...` install path.
/// e.g. `vite/node_modules/@esbuild/darwin-arm64` -> `@esbuild/darwin-arm64`.
fn pkg_name_from_install_path(install_path: &str) -> String {
    match install_path.rsplit_once("node_modules/") {
        Some((_, tail)) => tail.to_string(),
        None => install_path.to_string(),
    }
}

/// Parse npm `package-lock.json` (lockfileVersion 2 and 3).
pub fn parse_package_lock_json(raw: &str) -> Result<Vec<ResolvedPackage>> {
    Ok(parse_package_lock_json_full(raw, &NpmrcConfig::default())?.0)
}

pub fn parse_package_lock_json_full(
    raw: &str,
    npmrc: &NpmrcConfig,
) -> Result<(Vec<ResolvedPackage>, Vec<WorkspaceLink>)> {
    let root: JsonValue = serde_json::from_str(raw).context("invalid JSON in package-lock.json")?;
    let lock_ver = root
        .get("lockfileVersion")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if lock_ver < 2 {
        bail!("unsupported package-lock.json lockfileVersion {lock_ver} (need v2 or v3)");
    }

    let packages_obj = root
        .get("packages")
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow!("package-lock.json missing top-level `packages` object"))?;

    let mut result = Vec::with_capacity(packages_obj.len());
    let mut links = Vec::new();

    for (key, entry) in packages_obj {
        if key.is_empty() {
            continue;
        }
        let Some(install_path) = key.strip_prefix("node_modules/") else {
            // Skip workspace definition entries outside root node_modules
            continue;
        };
        if entry.get("link").and_then(|v| v.as_bool()).unwrap_or(false) {
            if let Some(resolved) = entry.get("resolved").and_then(|v| v.as_str())
                && !resolved.is_empty()
            {
                links.push(WorkspaceLink {
                    install_path: install_path.to_string(),
                    target_rel_project: resolved.trim_start_matches("./").to_string(),
                });
            }
            continue;
        }

        let os = parse_string_or_vec(entry.get("os"));
        let cpu = parse_string_or_vec(entry.get("cpu"));
        let optional = entry
            .get("optional")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if !matches_host_platform(&os, &cpu) {
            continue;
        }

        let Some(version) = entry.get("version").and_then(|v| v.as_str()) else {
            continue;
        };
        let name = entry
            .get("name")
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(|| pkg_name_from_install_path(install_path));

        let tarball_url = entry
            .get("resolved")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| default_tarball_url(npmrc.registry_for_package(&name), &name, version));

        // npm writes no `resolved` for these. A package the project itself bundles has one.
        let bundled = entry.get("resolved").is_none()
            && entry.get("inBundle").and_then(|v| v.as_bool()).unwrap_or(false)
            && install_path.contains("/node_modules/");

        let integrity = entry
            .get("integrity")
            .and_then(|v| v.as_str())
            .map(String::from);

        let bin = parse_bin_field(&name, entry.get("bin"));
        let has_bin = !bin.is_empty();

        result.push(ResolvedPackage {
            install_path: install_path.to_string(),
            name,
            version: version.to_string(),
            tarball_url,
            integrity,
            bin,
            has_bin,
            optional,
            bundled,
            patch: None,
        });
    }

    result.sort_by(|a, b| a.install_path.cmp(&b.install_path));
    links.sort_by(|a, b| a.install_path.cmp(&b.install_path));
    Ok((result, links))
}

/// Strip comments and trailing commas from JSONC (used by `bun.lock`).
pub fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut no_comments = Vec::with_capacity(len);
    let mut i = 0;
    let mut in_string = false;
    let mut escape = false;

    while i < len {
        let b = bytes[i];
        if in_string {
            no_comments.push(b);
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            no_comments.push(b);
            i += 1;
        } else if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < len {
                i += 2;
            }
        } else {
            no_comments.push(b);
            i += 1;
        }
    }

    // Second pass: remove trailing commas before `}` or `]` outside strings.
    let mut out = Vec::with_capacity(no_comments.len());
    let mut j = 0;
    let n = no_comments.len();
    in_string = false;
    escape = false;

    while j < n {
        let b = no_comments[j];
        if in_string {
            out.push(b);
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            j += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push(b);
            j += 1;
        } else if b == b',' {
            // Look ahead past whitespace for `}` or `]`.
            let mut k = j + 1;
            while k < n && matches!(no_comments[k], b' ' | b'\t' | b'\r' | b'\n') {
                k += 1;
            }
            if k < n && matches!(no_comments[k], b'}' | b']') {
                // Skip trailing comma
                j += 1;
            } else {
                out.push(b);
                j += 1;
            }
        } else {
            out.push(b);
            j += 1;
        }
    }

    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

/// Convert a `bun.lock` package map key like `@babel/core/@babel/helper-x` or `vite/esbuild`
/// into a `node_modules`-relative install path like `@babel/core/node_modules/@babel/helper-x`.
fn bun_key_to_install_path(key: &str) -> String {
    let raw_parts: Vec<&str> = key.split('/').collect();
    let mut pkg_segments: Vec<String> = Vec::new();
    let mut i = 0;
    while i < raw_parts.len() {
        let seg = raw_parts[i];
        if seg.starts_with('@') && i + 1 < raw_parts.len() {
            pkg_segments.push(format!("{seg}/{}", raw_parts[i + 1]));
            i += 2;
        } else {
            pkg_segments.push(seg.to_string());
            i += 1;
        }
    }
    pkg_segments.join("/node_modules/")
}

fn split_name_at_version(spec: &str) -> Option<(String, String)> {
    let idx = spec.rfind('@')?;
    if idx == 0 {
        return None;
    }
    let name = &spec[..idx];
    let version = &spec[idx + 1..];
    if name.is_empty() || version.is_empty() {
        return None;
    }
    Some((name.to_string(), version.to_string()))
}

/// Parse Bun's text `bun.lock` (JSONC format, lockfileVersion 0/1).
pub fn parse_bun_lock(raw: &str) -> Result<Vec<ResolvedPackage>> {
    Ok(parse_bun_lock_full(raw, &NpmrcConfig::default())?.0)
}

pub fn parse_bun_lock_full(
    raw: &str,
    npmrc: &NpmrcConfig,
) -> Result<(Vec<ResolvedPackage>, Vec<WorkspaceLink>)> {
    let clean = strip_jsonc(raw);
    let root: JsonValue = serde_json::from_str(&clean).context("invalid JSONC in bun.lock")?;

    let packages_obj = root
        .get("packages")
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow!("bun.lock missing top-level `packages` object"))?;

    let mut result = Vec::with_capacity(packages_obj.len());
    let mut links = Vec::new();

    for (key, val) in packages_obj {
        let Some(arr) = val.as_array() else {
            continue;
        };
        let Some(spec) = arr.first().and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some((_, target)) = spec.split_once("@workspace:") {
            let install_path = bun_key_to_install_path(key);
            let target_rel = target.trim_start_matches("./").to_string();
            if !target_rel.is_empty() {
                links.push(WorkspaceLink {
                    install_path,
                    target_rel_project: target_rel,
                });
            }
            continue;
        }
        if let Some((_, target)) = spec.split_once("@link:") {
            let install_path = bun_key_to_install_path(key);
            let target_rel = target.trim_start_matches("./").to_string();
            if !target_rel.is_empty() {
                links.push(WorkspaceLink {
                    install_path,
                    target_rel_project: target_rel,
                });
            }
            continue;
        }
        if spec.contains("@file:") {
            continue;
        }
        let Some((name, version)) = split_name_at_version(spec) else {
            continue;
        };

        let registry_or_url = arr.get(1).and_then(|v| v.as_str()).unwrap_or("");
        let meta = arr.get(2);
        let integrity = arr
            .get(3)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from);

        let os = parse_string_or_vec(meta.and_then(|m| m.get("os")));
        let cpu = parse_string_or_vec(meta.and_then(|m| m.get("cpu")));
        if !matches_host_platform(&os, &cpu) {
            continue;
        }

        let tarball_url = if registry_or_url.starts_with("http://")
            || registry_or_url.starts_with("https://")
        {
            if registry_or_url.ends_with(".tgz") || registry_or_url.ends_with(".tar.gz") {
                registry_or_url.to_string()
            } else {
                default_tarball_url(registry_or_url, &name, &version)
            }
        } else {
            default_tarball_url(npmrc.registry_for_package(&name), &name, &version)
        };

        let bin = parse_bin_field(&name, meta.and_then(|m| m.get("bin")));
        let has_bin = !bin.is_empty();
        let install_path = bun_key_to_install_path(key);
        let bundled = meta
            .and_then(|m| m.get("bundled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            && install_path.contains("/node_modules/");

        result.push(ResolvedPackage {
            install_path,
            name,
            version,
            tarball_url,
            integrity,
            bin,
            has_bin,
            optional: false,
            bundled,
            patch: None,
        });
    }

    result.sort_by(|a, b| a.install_path.cmp(&b.install_path));
    links.sort_by(|a, b| a.install_path.cmp(&b.install_path));
    Ok((result, links))
}

// ---------- pnpm-lock.yaml (v6 and v9) ----------

#[derive(Debug, Deserialize)]
struct PnpmLockRaw {
    #[serde(default, rename = "patchedDependencies")]
    patched_dependencies: BTreeMap<String, serde_yaml::Value>,
    #[serde(rename = "lockfileVersion")]
    lockfile_version: Option<serde_yaml::Value>,
    #[serde(default)]
    importers: BTreeMap<String, PnpmImporter>,
    #[serde(default)]
    dependencies: BTreeMap<String, serde_yaml::Value>,
    #[serde(default, rename = "devDependencies")]
    dev_dependencies: BTreeMap<String, serde_yaml::Value>,
    #[serde(default, rename = "optionalDependencies")]
    optional_dependencies: BTreeMap<String, serde_yaml::Value>,
    #[serde(default)]
    packages: BTreeMap<String, PnpmPackageMeta>,
    #[serde(default)]
    snapshots: BTreeMap<String, PnpmSnapshot>,
}

#[derive(Debug, Default, Deserialize)]
struct PnpmImporter {
    #[serde(default)]
    dependencies: BTreeMap<String, serde_yaml::Value>,
    #[serde(default, rename = "devDependencies")]
    dev_dependencies: BTreeMap<String, serde_yaml::Value>,
    #[serde(default, rename = "optionalDependencies")]
    optional_dependencies: BTreeMap<String, serde_yaml::Value>,
}

#[derive(Debug, Default, Deserialize)]
struct PnpmResolution {
    integrity: Option<String>,
    tarball: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct PnpmPackageMeta {
    version: Option<String>,
    #[serde(default)]
    resolution: PnpmResolution,
    #[serde(default)]
    os: Vec<String>,
    #[serde(default)]
    cpu: Vec<String>,
    #[serde(default, rename = "hasBin")]
    has_bin: bool,
    // In pnpm v6, dependencies live directly on packages entries
    #[serde(default)]
    dependencies: BTreeMap<String, String>,
    #[serde(default, rename = "optionalDependencies")]
    optional_dependencies: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
struct PnpmSnapshot {
    #[serde(default)]
    dependencies: BTreeMap<String, String>,
    #[serde(default, rename = "optionalDependencies")]
    optional_dependencies: BTreeMap<String, String>,
}

fn strip_peer_suffix(s: &str) -> &str {
    match s.find('(') {
        Some(idx) => &s[..idx],
        None => s,
    }
}

fn parse_pnpm_dep_version_value(val: &serde_yaml::Value) -> Option<String> {
    match val {
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Mapping(m) => m
            .get(serde_yaml::Value::String("version".to_string()))
            .and_then(|v| v.as_str())
            .map(String::from),
        _ => None,
    }
}

/// Normalize a pnpm snapshot/package key into `(pkg_name, base_version, pkg_meta_key, snapshot_key)`.
/// Examples:
/// - dep `lucide-react`, ver `0.468.0(react@19.3.1)` -> `("lucide-react", "0.468.0", "lucide-react@0.468.0", "lucide-react@0.468.0(react@19.3.1)")`
/// - dep `foo`, ver `bar@1.2.3(peer@1.0)` -> `("bar", "1.2.3", "bar@1.2.3", "bar@1.2.3(peer@1.0)")`
/// - dep `foo`, ver `/@babel/core@7.29.21` -> `("@babel/core", "7.29.21", "@babel/core@7.29.21", "@babel/core@7.29.21")`
fn parse_pnpm_pkg_ref(dep_name: &str, ver_spec: &str) -> Option<(String, String, String, String)> {
    if ver_spec.starts_with("link:")
        || ver_spec.starts_with("workspace:")
        || ver_spec.starts_with("file:")
    {
        return None;
    }

    let cleaned = ver_spec.trim_start_matches('/');
    let base_before_peers = strip_peer_suffix(cleaned);
    let peers_suffix = &cleaned[base_before_peers.len()..];

    let (actual_name, base_version) = if let Some(rest_after_scope) = base_before_peers.strip_prefix('@') {
        // Scoped aliased ref like `@scope/pkg@1.2.3`
        let at_idx = rest_after_scope.find('@')?;
        let n = &base_before_peers[..at_idx + 1];
        let v = &base_before_peers[at_idx + 2..];
        (n.to_string(), v.to_string())
    } else if let Some((n, v)) = base_before_peers.split_once('@') {
        // Unscoped aliased ref like `other-pkg@1.2.3`
        (n.to_string(), v.to_string())
    } else {
        // Standard version like `0.468.0` (with optional peer suffix `(react@19.3.1)`)
        (dep_name.to_string(), base_before_peers.to_string())
    };

    let pkg_meta_key = format!("{actual_name}@{base_version}");
    let snapshot_key = format!("{actual_name}@{base_version}{peers_suffix}");
    Some((actual_name, base_version, pkg_meta_key, snapshot_key))
}

/// Parse `pnpm-lock.yaml` (v6 and v9) and compute a hoisted+nested `node_modules` layout
/// satisfying every dependency edge across all workspace importers.
pub fn parse_pnpm_lock_yaml(raw: &str) -> Result<Vec<ResolvedPackage>> {
    Ok(parse_pnpm_lock_yaml_full(raw, &NpmrcConfig::default())?.0)
}

fn resolve_relative_importer_target(importer_path: &str, link_target: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if importer_path != "." && !importer_path.is_empty() {
        for seg in importer_path.split('/') {
            if !seg.is_empty() && seg != "." {
                parts.push(seg);
            }
        }
    }
    for seg in link_target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

pub fn parse_pnpm_lock_yaml_full(
    raw: &str,
    npmrc: &NpmrcConfig,
) -> Result<(Vec<ResolvedPackage>, Vec<WorkspaceLink>)> {
    parse_pnpm(raw, npmrc, &Patches::new())
}

fn parse_pnpm(
    raw: &str,
    npmrc: &NpmrcConfig,
    patches: &Patches,
) -> Result<(Vec<ResolvedPackage>, Vec<WorkspaceLink>)> {
    let lock: PnpmLockRaw =
        serde_yaml::from_str(raw).context("invalid YAML in pnpm-lock.yaml")?;

    let is_v9 = !lock.snapshots.is_empty()
        || lock
            .lockfile_version
            .as_ref()
            .and_then(|v| v.as_str().or_else(|| v.as_f64().map(|_| "9.0")))
            .map(|s| s.starts_with('9'))
            .unwrap_or(false);

    // Lookup helper for `packages` (handles both `name@ver` and `/name@ver`).
    let find_meta = |pkg_meta_key: &str| -> Option<&PnpmPackageMeta> {
        lock.packages
            .get(pkg_meta_key)
            .or_else(|| lock.packages.get(&format!("/{pkg_meta_key}")))
    };

    // Collect direct dependencies across `.` first, then all other workspace importers.
    let mut root_deps: Vec<(String, String, bool)> = Vec::new();
    let mut links_map: BTreeMap<String, String> = BTreeMap::new();

    if !lock.importers.is_empty() {
        // Process "." first so root direct dependencies win hoisting.
        let mut importer_order: Vec<(&String, &PnpmImporter)> = Vec::new();
        if let Some((k, v)) = lock.importers.get_key_value(".") {
            importer_order.push((k, v));
        }
        for (k, v) in &lock.importers {
            if k != "." {
                importer_order.push((k, v));
            }
        }

        for (imp_path, imp) in importer_order {
            for (map, is_opt) in [
                (&imp.dependencies, false),
                (&imp.dev_dependencies, false),
                (&imp.optional_dependencies, true),
            ] {
                for (dep_name, val) in map {
                    if let Some(ver) = parse_pnpm_dep_version_value(val) {
                        if let Some(link_rest) = ver.strip_prefix("link:") {
                            let rel = resolve_relative_importer_target(imp_path, link_rest);
                            if !rel.is_empty() {
                                links_map.entry(dep_name.clone()).or_insert(rel);
                            }
                        } else {
                            root_deps.push((dep_name.clone(), ver, is_opt));
                        }
                    }
                }
            }
        }
    } else {
        for (map, is_opt) in [
            (&lock.dependencies, false),
            (&lock.dev_dependencies, false),
            (&lock.optional_dependencies, true),
        ] {
            for (dep_name, val) in map {
                if let Some(ver) = parse_pnpm_dep_version_value(val) {
                    if let Some(link_rest) = ver.strip_prefix("link:") {
                        let rel = resolve_relative_importer_target(".", link_rest);
                        if !rel.is_empty() {
                            links_map.entry(dep_name.clone()).or_insert(rel);
                        }
                    } else {
                        root_deps.push((dep_name.clone(), ver, is_opt));
                    }
                }
            }
        }
    }

    if !patches.is_empty() || raw.contains("(patch_hash=") || !lock.patched_dependencies.is_empty() {
        return virtual_store::resolve(&lock, npmrc, patches, root_deps, links_map);
    }

    // Track placed packages by install_path -> (actual_name, base_version, pkg_meta_key, optional)
    let mut placed: HashMap<String, (String, String, String, bool)> = HashMap::new();
    // BFS queue of `(install_path, snapshot_key, pkg_meta_key)`
    let mut queue: VecDeque<(String, String, String)> = VecDeque::new();
    let mut visited_edges: HashSet<(String, String)> = HashSet::new();

    // Place direct dependencies at top-level `node_modules/<dep_name>`.
    for (dep_name, ver_spec, is_opt) in root_deps {
        let Some((actual_name, base_version, pkg_meta_key, snapshot_key)) =
            parse_pnpm_pkg_ref(&dep_name, &ver_spec)
        else {
            continue;
        };
        if let Some(meta) = find_meta(&pkg_meta_key)
            && !matches_host_platform(&meta.os, &meta.cpu)
        {
            continue;
        }
        placed.entry(dep_name.clone()).or_insert((
            actual_name,
            base_version,
            pkg_meta_key.clone(),
            is_opt,
        ));
        if visited_edges.insert((dep_name.clone(), snapshot_key.clone())) {
            queue.push_back((dep_name, snapshot_key, pkg_meta_key));
        }
    }

    // Helper: check if walking up from `parent_path` resolves `dep_name` to `(actual_name, base_version)`.
    let resolves_via_ancestors = |placed: &HashMap<String, (String, String, String, bool)>,
                                  parent_path: &str,
                                  dep_name: &str,
                                  target_name: &str,
                                  target_ver: &str|
     -> bool {
        let mut cur = parent_path;
        loop {
            let candidate = format!("{cur}/node_modules/{dep_name}");
            if let Some((n, v, _, _)) = placed.get(&candidate) {
                return n == target_name && v == target_ver;
            }
            if let Some((upper, _)) = cur.rsplit_once("/node_modules/") {
                cur = upper;
            } else {
                break;
            }
        }
        if let Some((n, v, _, _)) = placed.get(dep_name) {
            return n == target_name && v == target_ver;
        }
        false
    };

    while let Some((parent_install_path, snapshot_key, pkg_meta_key)) = queue.pop_front() {
        let mut child_deps: Vec<(String, String, bool)> = Vec::new();
        if is_v9 {
            let snap = lock
                .snapshots
                .get(&snapshot_key)
                .or_else(|| lock.snapshots.get(&pkg_meta_key));
            if let Some(s) = snap {
                for (k, v) in &s.dependencies {
                    child_deps.push((k.clone(), v.clone(), false));
                }
                for (k, v) in &s.optional_dependencies {
                    child_deps.push((k.clone(), v.clone(), true));
                }
            }
        } else if let Some(meta) = find_meta(&pkg_meta_key) {
            for (k, v) in &meta.dependencies {
                child_deps.push((k.clone(), v.clone(), false));
            }
            for (k, v) in &meta.optional_dependencies {
                child_deps.push((k.clone(), v.clone(), true));
            }
        }

        for (dep_name, ver_spec, is_opt) in child_deps {
            let Some((actual_name, base_version, child_meta_key, child_snap_key)) =
                parse_pnpm_pkg_ref(&dep_name, &ver_spec)
            else {
                continue;
            };
            if let Some(meta) = find_meta(&child_meta_key)
                && !matches_host_platform(&meta.os, &meta.cpu)
            {
                continue;
            }

            if resolves_via_ancestors(
                &placed,
                &parent_install_path,
                &dep_name,
                &actual_name,
                &base_version,
            ) {
                continue;
            }

            // Hoist to top-level if unoccupied; otherwise nest under parent.
            let target_install_path = if !placed.contains_key(&dep_name) {
                dep_name.clone()
            } else {
                format!("{parent_install_path}/node_modules/{dep_name}")
            };

            placed.entry(target_install_path.clone()).or_insert((
                actual_name,
                base_version,
                child_meta_key.clone(),
                is_opt,
            ));

            if visited_edges.insert((target_install_path.clone(), child_snap_key.clone())) {
                queue.push_back((target_install_path, child_snap_key, child_meta_key));
            }
        }
    }

    // Convert placed entries into ResolvedPackage records.
    let mut result = Vec::with_capacity(placed.len());
    for (install_path, (name, version, pkg_meta_key, optional)) in placed {
        let meta = find_meta(&pkg_meta_key);
        let tarball_url = meta
            .and_then(|m| m.resolution.tarball.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_tarball_url(npmrc.registry_for_package(&name), &name, &version));
        let integrity = meta.and_then(|m| m.resolution.integrity.clone());
        let has_bin = meta.map(|m| m.has_bin).unwrap_or(false);

        result.push(ResolvedPackage {
            install_path,
            name,
            version,
            tarball_url,
            integrity,
            bin: BTreeMap::new(),
            has_bin,
            optional,
            bundled: false,
            patch: None,
        });
    }

    let links: Vec<WorkspaceLink> = links_map
        .into_iter()
        .map(|(install_path, target_rel_project)| WorkspaceLink {
            install_path,
            target_rel_project,
        })
        .collect();

    result.sort_by(|a, b| a.install_path.cmp(&b.install_path));
    Ok((result, links))
}

mod virtual_store;
