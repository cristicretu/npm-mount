use crate::lockfile::ResolvedPackage;
use crate::npmrc::NpmrcConfig;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use flate2::read::GzDecoder;
use futures::stream::{self, StreamExt};
use memmap2::Mmap;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tar::Archive;
use tracing::{debug, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackedFile {
    /// Relative path inside the package root, e.g. `package.json` or `dist/index.js`.
    pub path: String,
    /// Byte offset inside `store.pack`.
    pub offset: u64,
    /// Byte length inside `store.pack`.
    pub len: u64,
    /// Unix file mode bits (e.g. `0o644` or `0o755`).
    pub mode: u32,
    /// Content blake3 hex hash for cross-package deduplication.
    pub blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackedSymlink {
    pub path: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageManifest {
    pub cache_key: String,
    pub name: String,
    pub version: String,
    pub files: Vec<PackedFile>,
    pub symlinks: Vec<PackedSymlink>,
    /// Extracted from `package.json`'s `bin` field (command -> relative target path).
    pub bins: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct HydrateStats {
    pub total_packages: usize,
    pub from_cas: usize,
    pub from_bun_cache: usize,
    pub from_npm_cache: usize,
    pub from_registry: usize,
    pub files_deduped: usize,
    pub bytes_written: u64,
}

struct PackWriter {
    pack_file: File,
    idx_file: File,
    pack_len: u64,
    /// Content-addressed dedup map: blake3 hex -> (offset, len).
    blobs: HashMap<String, (u64, u64)>,
}

/// Zero-copy, append-only packed Content-Addressed Store (`store.pack` + `store.idx`).
///
/// Literally 2 files on APFS hold every file of every cached npm package across all worktrees.
/// Reads are lock-free slices out of an `Arc<Mmap>` (with `pread` fallback for brand-new tail bytes).
pub struct CasStore {
    dir: PathBuf,
    pack_path: PathBuf,
    pack_read_file: File,
    mmap: RwLock<Option<Arc<Mmap>>>,
    packages: RwLock<HashMap<String, Arc<PackageManifest>>>,
    writer: Mutex<PackWriter>,
    http: reqwest::Client,
    use_local_caches: bool,
    bun_cache_dir: Option<PathBuf>,
    npm_cache_dir: Option<PathBuf>,
}

impl CasStore {
    pub fn open(dir: PathBuf, use_local_caches: bool) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create CAS dir {}", dir.display()))?;

        let pack_path = dir.join("store.pack");
        let idx_path = dir.join("store.idx");

        let mut pack_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&pack_path)
            .with_context(|| format!("failed to open {}", pack_path.display()))?;
        let pack_len = pack_file.seek(SeekFrom::End(0))?;

        let pack_read_file = File::open(&pack_path)
            .with_context(|| format!("failed to open {} for reading", pack_path.display()))?;

        let idx_file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&idx_path)
            .with_context(|| format!("failed to open {}", idx_path.display()))?;

        // Load existing package index and rebuild content dedup map.
        let mut packages = HashMap::new();
        let mut blobs = HashMap::new();
        {
            let reader = BufReader::new(File::open(&idx_path)?);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<PackageManifest>(trimmed) {
                    Ok(manifest) => {
                        for f in &manifest.files {
                            if f.offset + f.len <= pack_len {
                                blobs.entry(f.blake3.clone()).or_insert((f.offset, f.len));
                            }
                        }
                        packages.insert(manifest.cache_key.clone(), Arc::new(manifest));
                    }
                    Err(e) => {
                        warn!("ignoring truncated/corrupt store.idx line: {e}");
                    }
                }
            }
        }

        let initial_mmap = if pack_len > 0 {
            // SAFETY: store.pack is strictly append-only; bytes within [0..pack_len] are immutable.
            unsafe { Mmap::map(&pack_read_file).ok().map(Arc::new) }
        } else {
            None
        };

        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(64)
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("npm-mount/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("failed to build HTTP client")?;

        let home = dirs::home_dir();
        let bun_cache_dir = home.as_ref().map(|h| h.join(".bun/install/cache"));
        let npm_cache_dir = home.as_ref().map(|h| h.join(".npm/_cacache/content-v2"));

        Ok(Arc::new(Self {
            dir,
            pack_path,
            pack_read_file,
            mmap: RwLock::new(initial_mmap),
            packages: RwLock::new(packages),
            writer: Mutex::new(PackWriter {
                pack_file,
                idx_file,
                pack_len,
                blobs,
            }),
            http,
            use_local_caches,
            bun_cache_dir,
            npm_cache_dir,
        }))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn pack_size_bytes(&self) -> u64 {
        self.writer.lock().pack_len
    }

    pub fn cached_package_count(&self) -> usize {
        self.packages.read().len()
    }

    pub fn get_package(&self, cache_key: &str) -> Option<Arc<PackageManifest>> {
        self.packages.read().get(cache_key).cloned()
    }

    /// Zero-copy slice read from mmap'd `store.pack` (or `pread` fallback for just-appended tail).
    #[inline]
    pub fn read_slice(&self, offset: u64, len: u64, file_offset: u64, count: u32) -> Result<(Vec<u8>, bool)> {
        if file_offset >= len {
            return Ok((Vec::new(), true));
        }
        let avail = (len - file_offset) as usize;
        let to_read = avail.min(count as usize);
        let eof = (file_offset + to_read as u64) >= len;
        let abs_start = (offset + file_offset) as usize;
        let abs_end = abs_start + to_read;

        if let Some(mmap) = self.mmap.read().as_ref()
            && abs_end <= mmap.len()
        {
            return Ok((mmap[abs_start..abs_end].to_vec(), eof));
        }

        let mut buf = vec![0u8; to_read];
        self.pack_read_file
            .read_exact_at(&mut buf, offset + file_offset)
            .with_context(|| format!("pread failed at offset {}", offset + file_offset))?;
        Ok((buf, eof))
    }

    /// Read full file bytes from `store.pack` (used for CoW clone on write).
    pub fn read_all(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        let (bytes, _) = self.read_slice(offset, len, 0, len as u32)?;
        Ok(bytes)
    }

    fn refresh_mmap(&self) {
        let pack_len = self.writer.lock().pack_len;
        if pack_len == 0 {
            return;
        }
        let current_len = self.mmap.read().as_ref().map(|m| m.len() as u64).unwrap_or(0);
        if pack_len > current_len {
            // SAFETY: store.pack is strictly append-only; old Mmap Arcs stay valid until dropped.
            if let Ok(new_map) = unsafe { Mmap::map(&self.pack_read_file) } {
                *self.mmap.write() = Some(Arc::new(new_map));
            }
        }
    }

    /// Ensure every package in `pkgs` is hydrated into `store.pack` and indexed.
    pub async fn hydrate_packages(
        self: &Arc<Self>,
        pkgs: &[ResolvedPackage],
        concurrency: usize,
    ) -> Result<(HashMap<String, Arc<PackageManifest>>, HydrateStats)> {
        self.hydrate_packages_with_auth(pkgs, concurrency, &NpmrcConfig::default())
            .await
    }

    pub async fn hydrate_packages_with_auth(
        self: &Arc<Self>,
        pkgs: &[ResolvedPackage],
        concurrency: usize,
        npmrc: &NpmrcConfig,
    ) -> Result<(HashMap<String, Arc<PackageManifest>>, HydrateStats)> {
        let mut stats = HydrateStats {
            total_packages: 0,
            ..Default::default()
        };

        // Deduplicate by cache_key across the lockfile.
        let mut unique: Vec<ResolvedPackage> = Vec::new();
        let mut seen = HashSet::new();
        for p in pkgs.iter().filter(|p| !p.bundled) {
            let k = p.cache_key();
            if seen.insert(k) {
                unique.push(p.clone());
            }
        }
        stats.total_packages = unique.len();

        let mut manifests: HashMap<String, Arc<PackageManifest>> = HashMap::with_capacity(unique.len());
        let mut missing: Vec<ResolvedPackage> = Vec::new();

        {
            let guard = self.packages.read();
            for p in unique {
                let k = p.cache_key();
                if let Some(m) = guard.get(&k) {
                    manifests.insert(k, m.clone());
                    stats.from_cas += 1;
                } else {
                    missing.push(p);
                }
            }
        }

        if missing.is_empty() {
            return Ok((manifests, stats));
        }

        // Hydrate missing packages in parallel (local caches first, then HTTP/2 registry).
        let store = self.clone();
        let npmrc = Arc::new(npmrc.clone());
        type HydrateOutput = Result<(Arc<PackageManifest>, IngestSource, usize, u64)>;
        let results: Vec<HydrateOutput> =
            stream::iter(missing.into_iter().map(move |pkg| {
                let store = store.clone();
                let npmrc = npmrc.clone();
                async move { store.hydrate_one(pkg, &npmrc).await }
            }))
            .buffer_unordered(concurrency.max(1))
            .collect()
            .await;

        for res in results {
            let (manifest, source, deduped, written) = res?;
            match source {
                IngestSource::Cas => stats.from_cas += 1,
                IngestSource::BunCache => stats.from_bun_cache += 1,
                IngestSource::NpmCache => stats.from_npm_cache += 1,
                IngestSource::Registry => stats.from_registry += 1,
            }
            stats.files_deduped += deduped;
            stats.bytes_written += written;
            manifests.insert(manifest.cache_key.clone(), manifest);
        }

        // Flush pack + index once and refresh the mmap so all new bytes are zero-copy mapped.
        {
            let mut w = self.writer.lock();
            w.pack_file.flush()?;
            w.idx_file.flush()?;
        }
        self.refresh_mmap();

        Ok((manifests, stats))
    }

    async fn hydrate_one(
        self: &Arc<Self>,
        pkg: ResolvedPackage,
        npmrc: &NpmrcConfig,
    ) -> Result<(Arc<PackageManifest>, IngestSource, usize, u64)> {
        let Some(patch) = pkg.patch.clone() else {
            return self.hydrate_base(pkg, npmrc).await;
        };
        let mut raw = pkg.clone();
        raw.patch = None;
        let (base, source, deduped, written) = match self.get_package(&raw.cache_key()) {
            Some(m) => (m, IngestSource::Cas, 0, 0),
            None => self.hydrate_base(raw, npmrc).await?,
        };
        let store = self.clone();
        let (patched, reused, added) = tokio::task::spawn_blocking(move || {
            let scratch = patch.apply(&store, &base)
                .with_context(|| format!("applying patch to {}@{}", pkg.name, pkg.version))?;
            let unpacked = unpack_from_directory(scratch.path(), &pkg.name)?;
            store.commit_unpacked(pkg.cache_key(), &pkg, unpacked)
        })
        .await??;
        Ok((patched, source, deduped + reused, written + added))
    }

    async fn hydrate_base(
        self: &Arc<Self>,
        pkg: ResolvedPackage,
        npmrc: &NpmrcConfig,
    ) -> Result<(Arc<PackageManifest>, IngestSource, usize, u64)> {
        let cache_key = pkg.cache_key();

        // 1. Try local Bun cache directory (`~/.bun/install/cache/<name>@<ver>@@@1`).
        if self.use_local_caches
            && let Some(bun_dir) = self.find_bun_cache_dir(&pkg.name, &pkg.version)
        {
            let store = self.clone();
            let pkg_clone = pkg.clone();
            let key_clone = cache_key.clone();
            let res = tokio::task::spawn_blocking(move || {
                let unpacked = unpack_from_directory(&bun_dir, &pkg_clone.name)?;
                store.commit_unpacked(key_clone, &pkg_clone, unpacked)
            })
            .await??;
            debug!("ingested {}@{} from Bun local cache", pkg.name, pkg.version);
            return Ok((res.0, IngestSource::BunCache, res.1, res.2));
        }

        // 2. Try local npm `_cacache/content-v2/sha512/...` tarball.
        if self.use_local_caches
            && let Some(npm_tgz) = self.find_npm_cache_tarball(pkg.integrity.as_deref())
        {
            let store = self.clone();
            let pkg_clone = pkg.clone();
            let key_clone = cache_key.clone();
            let res = tokio::task::spawn_blocking(move || {
                let tgz_bytes = std::fs::read(&npm_tgz)
                    .with_context(|| format!("failed reading npm cache {}", npm_tgz.display()))?;
                let unpacked = unpack_tgz_bytes(&tgz_bytes, &pkg_clone.name, None)?;
                store.commit_unpacked(key_clone, &pkg_clone, unpacked)
            })
            .await??;
            debug!("ingested {}@{} from npm local cache", pkg.name, pkg.version);
            return Ok((res.0, IngestSource::NpmCache, res.1, res.2));
        }

        // 3. Download tarball over HTTP/2 from npm registry (with .npmrc Bearer auth if configured).
        let auth_token = npmrc.auth_token_for_url(&pkg.tarball_url);
        let tgz_bytes = self.download_tarball(&pkg.tarball_url, auth_token).await?;
        let store = self.clone();
        let pkg_clone = pkg.clone();
        let key_clone = cache_key.clone();
        let res = tokio::task::spawn_blocking(move || {
            let unpacked = unpack_tgz_bytes(
                &tgz_bytes,
                &pkg_clone.name,
                pkg_clone.integrity.as_deref(),
            )?;
            store.commit_unpacked(key_clone, &pkg_clone, unpacked)
        })
        .await??;
        debug!("fetched {}@{} from registry", pkg.name, pkg.version);
        Ok((res.0, IngestSource::Registry, res.1, res.2))
    }

    fn find_bun_cache_dir(&self, name: &str, version: &str) -> Option<PathBuf> {
        let base = self.bun_cache_dir.as_ref()?;
        let candidate = base.join(format!("{name}@{version}@@@1"));
        if candidate.is_dir() && candidate.join("package.json").is_file() {
            Some(candidate)
        } else {
            None
        }
    }

    fn find_npm_cache_tarball(&self, integrity: Option<&str>) -> Option<PathBuf> {
        let base = self.npm_cache_dir.as_ref()?;
        let integ = integrity?;
        let b64 = integ.strip_prefix("sha512-")?;
        let raw = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
        let hex_str = hex::encode(raw);
        if hex_str.len() < 5 {
            return None;
        }
        let path = base
            .join("sha512")
            .join(&hex_str[0..2])
            .join(&hex_str[2..4])
            .join(&hex_str[4..]);
        if path.is_file() { Some(path) } else { None }
    }

    async fn download_tarball(&self, url: &str, auth_token: Option<&str>) -> Result<Vec<u8>> {
        let mut last_err = None;
        for attempt in 0..3 {
            let mut req = self.http.get(url);
            if let Some(tok) = auth_token {
                req = req.bearer_auth(tok);
            }
            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    let bytes = resp
                        .bytes()
                        .await
                        .with_context(|| format!("failed reading body for {url}"))?;
                    return Ok(bytes.to_vec());
                }
                Ok(resp) => {
                    last_err = Some(anyhow!("HTTP {} for {url}", resp.status()));
                }
                Err(e) => {
                    last_err = Some(anyhow!("request error for {url}: {e}"));
                }
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_millis(150 * (attempt + 1))).await;
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("failed downloading {url}")))
    }

    fn commit_unpacked(
        &self,
        cache_key: String,
        pkg: &ResolvedPackage,
        unpacked: UnpackedPackage,
    ) -> Result<(Arc<PackageManifest>, usize, u64)> {
        let mut deduped = 0usize;
        let mut written = 0u64;
        let mut packed_files = Vec::with_capacity(unpacked.files.len());

        // Compute blake3 hashes before taking the writer lock.
        let hashed_files: Vec<(String, u32, String, Vec<u8>)> = unpacked
            .files
            .into_iter()
            .map(|(path, mode, data)| {
                let hash = blake3::hash(&data).to_hex().to_string();
                (path, mode, hash, data)
            })
            .collect();

        let manifest = {
            let mut w = self.writer.lock();
            for (path, mode, hash, data) in hashed_files {
                let len = data.len() as u64;
                let offset = if let Some(&(existing_off, existing_len)) = w.blobs.get(&hash)
                    && existing_len == len
                {
                    deduped += 1;
                    existing_off
                } else {
                    let off = w.pack_len;
                    w.pack_file.write_all(&data)?;
                    w.pack_len += len;
                    written += len;
                    w.blobs.insert(hash.clone(), (off, len));
                    off
                };
                packed_files.push(PackedFile {
                    path,
                    offset,
                    len,
                    mode,
                    blake3: hash,
                });
            }

            // Merge bin hints from package.json (authoritative) + lockfile fallback.
            let mut bins = unpacked.bins;
            for (k, v) in &pkg.bin {
                bins.entry(k.clone()).or_insert_with(|| v.clone());
            }

            let manifest = Arc::new(PackageManifest {
                cache_key: cache_key.clone(),
                name: pkg.name.clone(),
                version: pkg.version.clone(),
                files: packed_files,
                symlinks: unpacked.symlinks,
                bins,
            });

            let mut line = serde_json::to_vec(&*manifest)?;
            line.push(b'\n');
            w.idx_file.write_all(&line)?;

            manifest
        };

        self.packages
            .write()
            .insert(cache_key, manifest.clone());

        Ok((manifest, deduped, written))
    }

    pub fn pack_path(&self) -> &Path {
        &self.pack_path
    }

    /// Pack an arbitrary directory on disk (e.g. after running a native `postinstall` script)
    /// into `store.pack` + `store.idx` under `cache_key` and refresh the mmap.
    pub fn ingest_directory_as_key(
        &self,
        dir: &Path,
        cache_key: String,
        pkg: &ResolvedPackage,
    ) -> Result<Arc<PackageManifest>> {
        let unpacked = unpack_from_directory(dir, &pkg.name)?;
        let (manifest, _, _) = self.commit_unpacked(cache_key, pkg, unpacked)?;
        {
            let mut w = self.writer.lock();
            w.pack_file.flush()?;
            w.idx_file.flush()?;
        }
        self.refresh_mmap();
        Ok(manifest)
    }
}

#[derive(Debug, Clone, Copy)]
enum IngestSource {
    Cas,
    BunCache,
    NpmCache,
    Registry,
}

struct UnpackedPackage {
    files: Vec<(String, u32, Vec<u8>)>,
    symlinks: Vec<PackedSymlink>,
    bins: BTreeMap<String, String>,
}

fn normalize_tar_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim_start_matches("./").trim_start_matches('/');
    // Strip the single top-level directory (`package/` or `<pkg>/`).
    let (_, rest) = trimmed.split_once('/')?;
    let clean = rest.trim_start_matches("./").trim_matches('/');
    if clean.is_empty() {
        return None;
    }
    // Reject path traversal components.
    if clean.split('/').any(|seg| seg == ".." || seg == "." || seg.is_empty()) {
        return None;
    }
    Some(clean.to_string())
}

fn extract_bins_from_package_json(pkg_name: &str, bytes: &[u8]) -> BTreeMap<String, String> {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    let norm = |s: &str| {
        s.replace('\\', "/")
            .trim_start_matches("./")
            .trim_start_matches('/')
            .to_string()
    };
    match val.get("bin") {
        Some(serde_json::Value::String(s)) => {
            let cmd = pkg_name.rsplit('/').next().unwrap_or(pkg_name);
            let target = norm(s);
            if !target.is_empty() {
                out.insert(cmd.to_string(), target);
            }
        }
        Some(serde_json::Value::Object(map)) => {
            for (k, v) in map {
                if let Some(s) = v.as_str() {
                    let target = norm(s);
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

fn verify_sri_sha512(tgz_bytes: &[u8], integrity: &str) -> Result<()> {
    let Some(expected_b64) = integrity.strip_prefix("sha512-") else {
        return Ok(());
    };
    let actual = Sha512::digest(tgz_bytes);
    let actual_b64 = base64::engine::general_purpose::STANDARD.encode(actual);
    if actual_b64 != expected_b64 {
        bail!("integrity mismatch: expected sha512-{expected_b64}, got sha512-{actual_b64}");
    }
    Ok(())
}

fn unpack_tgz_bytes(
    tgz_bytes: &[u8],
    pkg_name: &str,
    integrity: Option<&str>,
) -> Result<UnpackedPackage> {
    if let Some(integ) = integrity {
        verify_sri_sha512(tgz_bytes, integ)?;
    }

    let gz = GzDecoder::new(tgz_bytes);
    let mut archive = Archive::new(gz);
    let mut files: Vec<(String, u32, Vec<u8>)> = Vec::new();
    let mut file_index: HashMap<String, usize> = HashMap::new();
    let mut symlinks = Vec::new();
    let mut bins = BTreeMap::new();

    for entry_res in archive.entries().context("failed reading tar entries")? {
        let mut entry = entry_res.context("corrupt tar entry")?;
        let entry_type = entry.header().entry_type();
        let raw_path = entry
            .path()
            .context("invalid tar entry path")?
            .to_string_lossy()
            .to_string();

        let Some(rel_path) = normalize_tar_path(&raw_path) else {
            continue;
        };

        if entry_type.is_file() {
            let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
            // Ensure readable by owner/group/other; preserve executable bits.
            let mode = if (mode & 0o111) != 0 { 0o755 } else { 0o644 };
            let mut buf = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut buf)?;
            if rel_path == "package.json" {
                bins = extract_bins_from_package_json(pkg_name, &buf);
            }
            let idx = files.len();
            file_index.insert(rel_path.clone(), idx);
            files.push((rel_path, mode, buf));
        } else if entry_type.is_hard_link()
            && let Ok(Some(link)) = entry.link_name()
        {
            let link_raw = link.to_string_lossy().to_string();
            if let Some(target_rel) = normalize_tar_path(&link_raw)
                && let Some(&target_idx) = file_index.get(&target_rel)
            {
                let (_, mode, data) = files[target_idx].clone();
                let idx = files.len();
                file_index.insert(rel_path.clone(), idx);
                files.push((rel_path, mode, data));
            }
        } else if entry_type.is_symlink()
            && let Ok(Some(link)) = entry.link_name()
        {
            symlinks.push(PackedSymlink {
                path: rel_path,
                target: link.to_string_lossy().to_string(),
            });
        }
    }

    Ok(UnpackedPackage {
        files,
        symlinks,
        bins,
    })
}

fn unpack_from_directory(root: &Path, pkg_name: &str) -> Result<UnpackedPackage> {
    let mut files = Vec::new();
    let mut symlinks = Vec::new();
    let mut bins = BTreeMap::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];

    while let Some((dir, prefix)) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .with_context(|| format!("read_dir failed on {}", dir.display()))?;
        for ent in entries {
            let ent = ent?;
            let fname = ent.file_name();
            let Some(name_str) = fname.to_str() else {
                continue;
            };
            let rel = if prefix.is_empty() {
                name_str.to_string()
            } else {
                format!("{prefix}/{name_str}")
            };
            let path = ent.path();
            let meta = std::fs::symlink_metadata(&path)?;
            let ft = meta.file_type();
            if ft.is_dir() {
                stack.push((path, rel));
            } else if ft.is_symlink() {
                let target = std::fs::read_link(&path)?;
                symlinks.push(PackedSymlink {
                    path: rel,
                    target: target.to_string_lossy().to_string(),
                });
            } else if ft.is_file() {
                use std::os::unix::fs::PermissionsExt;
                let raw_mode = meta.permissions().mode() & 0o777;
                let mode = if (raw_mode & 0o111) != 0 { 0o755 } else { 0o644 };
                let data = std::fs::read(&path)?;
                if rel == "package.json" {
                    bins = extract_bins_from_package_json(pkg_name, &data);
                }
                files.push((rel, mode, data));
            }
        }
    }

    Ok(UnpackedPackage {
        files,
        symlinks,
        bins,
    })
}
