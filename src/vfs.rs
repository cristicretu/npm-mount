use crate::cas::CasStore;
use crate::tree::{BaseNode, BaseNodeKind, PackageTree};
use async_trait::async_trait;
use nfsserve::nfs::{
    self, fattr3, fileid3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, sattr3, set_atime,
    set_mode3, set_mtime, set_size3, specdata3,
};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use parking_lot::RwLock;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const OVERLAY_SPILL_THRESHOLD: usize = 64 * 1024;
const MIRROR_FD_CACHE_CAP: usize = 128;
const MIRROR_MEM_CACHE_SHARDS: usize = 16;
const MIRROR_MEM_CACHE_MAX_FILE: u64 = 512 * 1024;
const MIRROR_MEM_CACHE_BUDGET_BYTES: usize = 256 * 1024 * 1024;

/// How many trees from before a swap each workspace keeps for files that are still open.
const PREVIOUS_TREES: usize = 4;

pub const ROOT_ID: fileid3 = 1;
pub const WS_DIR_ID: fileid3 = 2;
pub const SYM_DIR_ID: fileid3 = 3;

// 64-bit fileid3 layout for workspace nodes:
//   bits 52..63 (12 bits): ws_id (1..=4095)
//   bit  51     (1 bit):   is_overlay
//   bit  50     (1 bit):   is_spotlight_marker (hidden 0-byte `.metadata_never_index`)
//   bit  49     (1 bit):   is_sym_wrapper (`/sym/<ws_name>` dir containing single child `node_modules`)
//   bits 41..48 (8 bits):  tree_gen (0 for root local_id==0 so mount handle never goes stale;
//                          current gen for all non-root base nodes, so a hot-swap changes their ids)
//   bits 0..40  (41 bits): local_id / ov_seq
const WS_SHIFT: u32 = 52;
const OVERLAY_BIT: u64 = 1u64 << 51;
const SPOTLIGHT_BIT: u64 = 1u64 << 50;
const SYM_WRAPPER_BIT: u64 = 1u64 << 49;
const GEN_SHIFT: u32 = 41;
const GEN_MASK: u64 = 0xFF;
const LOCAL_MASK: u64 = (1u64 << 41) - 1;

#[inline]
pub fn encode_base_id(ws_id: u16, tree_gen: u8, local_id: u32) -> fileid3 {
    let eff_gen = if local_id == 0 { 0u64 } else { tree_gen as u64 };
    ((ws_id as u64) << WS_SHIFT) | (eff_gen << GEN_SHIFT) | (local_id as u64)
}

#[inline]
pub fn encode_ov_id(ws_id: u16, ov_seq: u64) -> fileid3 {
    ((ws_id as u64) << WS_SHIFT) | OVERLAY_BIT | (ov_seq & LOCAL_MASK)
}

#[inline]
fn encode_spotlight_id(ws_id: u16) -> fileid3 {
    ((ws_id as u64) << WS_SHIFT) | SPOTLIGHT_BIT | 1
}

#[inline]
fn encode_sym_wrapper_id(ws_id: u16) -> fileid3 {
    ((ws_id as u64) << WS_SHIFT) | SYM_WRAPPER_BIT | 1
}

#[inline]
fn is_sym_wrapper_id(id: fileid3) -> bool {
    (id & SYM_WRAPPER_BIT) != 0
}

#[inline]
fn decode_ws_id(id: fileid3) -> u16 {
    (id >> WS_SHIFT) as u16
}

#[inline]
fn is_overlay_id(id: fileid3) -> bool {
    (id & OVERLAY_BIT) != 0
}

#[inline]
fn is_spotlight_id(id: fileid3) -> bool {
    (id & SPOTLIGHT_BIT) != 0
}

#[inline]
fn decode_gen(id: fileid3) -> u8 {
    ((id >> GEN_SHIFT) & GEN_MASK) as u8
}

#[inline]
fn local_id_of(id: fileid3) -> u64 {
    id & LOCAL_MASK
}

fn now_nfstime() -> nfstime3 {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    nfstime3 {
        seconds: d.as_secs() as u32,
        nseconds: d.subsec_nanos(),
    }
}

struct OvDir {
    children: BTreeMap<String, fileid3>,
    mode: u32,
    mtime: nfstime3,
    atime: nfstime3,
}

enum OvData {
    Inline(Vec<u8>),
    Spilled { path: PathBuf, len: u64 },
}

impl OvData {
    fn len(&self) -> u64 {
        match self {
            OvData::Inline(v) => v.len() as u64,
            OvData::Spilled { len, .. } => *len,
        }
    }

    fn read_slice(&self, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        let total = self.len();
        if offset >= total {
            return Ok((Vec::new(), true));
        }
        let avail = (total - offset) as usize;
        let to_read = avail.min(count as usize);
        let eof = offset + to_read as u64 >= total;
        match self {
            OvData::Inline(v) => {
                let s = offset as usize;
                Ok((v[s..s + to_read].to_vec(), eof))
            }
            OvData::Spilled { path, .. } => {
                let f = File::open(path).map_err(|_| nfsstat3::NFS3ERR_IO)?;
                let mut buf = vec![0u8; to_read];
                f.read_exact_at(&mut buf, offset)
                    .map_err(|_| nfsstat3::NFS3ERR_IO)?;
                Ok((buf, eof))
            }
        }
    }

    fn write_at(
        &mut self,
        offset: u64,
        data: &[u8],
        spill_dir: Option<&Path>,
        spill_tag: u64,
    ) -> Result<(), nfsstat3> {
        let end = offset.saturating_add(data.len() as u64);
        match self {
            OvData::Inline(v) => {
                if let Some(dir) = spill_dir
                    && end as usize > OVERLAY_SPILL_THRESHOLD
                {
                    let _ = fs::create_dir_all(dir);
                    let blob_path = dir.join(format!("{spill_tag}.blob"));
                    let f = OpenOptions::new()
                        .create(true)
                        .read(true)
                        .write(true)
                        .truncate(true)
                        .open(&blob_path)
                        .map_err(|_| nfsstat3::NFS3ERR_IO)?;
                    if !v.is_empty() {
                        f.write_all_at(v, 0).map_err(|_| nfsstat3::NFS3ERR_IO)?;
                    }
                    f.write_all_at(data, offset)
                        .map_err(|_| nfsstat3::NFS3ERR_IO)?;
                    let new_len = (v.len() as u64).max(end);
                    f.set_len(new_len).map_err(|_| nfsstat3::NFS3ERR_IO)?;
                    *self = OvData::Spilled {
                        path: blob_path,
                        len: new_len,
                    };
                    return Ok(());
                }
                let s = offset as usize;
                let e = end as usize;
                if e > v.len() {
                    v.resize(e, 0);
                }
                v[s..e].copy_from_slice(data);
                Ok(())
            }
            OvData::Spilled { path, len } => {
                let f = OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(path)
                    .map_err(|_| nfsstat3::NFS3ERR_IO)?;
                f.write_all_at(data, offset)
                    .map_err(|_| nfsstat3::NFS3ERR_IO)?;
                if end > *len {
                    *len = end;
                    f.set_len(end).map_err(|_| nfsstat3::NFS3ERR_IO)?;
                }
                Ok(())
            }
        }
    }

    fn resize(&mut self, new_size: u64) -> Result<(), nfsstat3> {
        match self {
            OvData::Inline(v) => {
                v.resize(new_size as usize, 0);
                Ok(())
            }
            OvData::Spilled { path, len } => {
                let f = OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(path)
                    .map_err(|_| nfsstat3::NFS3ERR_IO)?;
                f.set_len(new_size).map_err(|_| nfsstat3::NFS3ERR_IO)?;
                *len = new_size;
                Ok(())
            }
        }
    }

    fn to_vec(&self) -> Result<Vec<u8>, nfsstat3> {
        match self {
            OvData::Inline(v) => Ok(v.clone()),
            OvData::Spilled { path, .. } => fs::read(path).map_err(|_| nfsstat3::NFS3ERR_IO),
        }
    }
}

struct OvFile {
    data: OvData,
    mode: u32,
    mtime: nfstime3,
    atime: nfstime3,
}

struct OvSymlink {
    target: String,
    mtime: nfstime3,
    atime: nfstime3,
}

enum OvNodeKind {
    Dir(OvDir),
    File(OvFile),
    Symlink(OvSymlink),
}

struct OvNode {
    parent: fileid3,
    kind: OvNodeKind,
}

#[derive(Default)]
struct DirDelta {
    added: BTreeMap<String, fileid3>,
    deleted: HashSet<String>,
    mtime: Option<nfstime3>,
}

struct Overlay {
    next_ov_seq: u64,
    spill_dir: Option<PathBuf>,
    nodes: HashMap<fileid3, OvNode>,
    base_dir_deltas: HashMap<u32, DirDelta>,
    cow_base_files: HashMap<u32, OvFile>,
}

impl Overlay {
    fn new(spill_dir: Option<PathBuf>) -> Self {
        Self {
            next_ov_seq: 1,
            spill_dir,
            nodes: HashMap::new(),
            base_dir_deltas: HashMap::new(),
            cow_base_files: HashMap::new(),
        }
    }

    fn alloc_id(&mut self, ws_id: u16) -> fileid3 {
        let seq = self.next_ov_seq;
        self.next_ov_seq += 1;
        encode_ov_id(ws_id, seq)
    }

    fn byte_size(&self) -> u64 {
        let mut total = 0u64;
        for n in self.nodes.values() {
            if let OvNodeKind::File(f) = &n.kind {
                total += f.data.len();
            }
        }
        for f in self.cow_base_files.values() {
            total += f.data.len();
        }
        total
    }

    /// Whether anything inside a package was edited, added or deleted (not just e.g. `.vite/`).
    fn changes_packages(&self) -> bool {
        !self.cow_base_files.is_empty()
            || self
                .base_dir_deltas
                .iter()
                .any(|(&dir, delta)| dir != 0 || !delta.deleted.is_empty())
    }

    fn cleanup_spill_dir(&self) {
        if let Some(ref dir) = self.spill_dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

#[derive(Clone)]
struct TreeSnapshot {
    tree: Arc<PackageTree>,
    tree_gen: u8,
    mount_time: nfstime3,
}

pub struct WorkspaceInfo {
    pub ws_id: u16,
    pub name: String,
    pub mountpoint: String,
    pub lockfile_hash: String,
    pub tree_gen: u8,
    pub package_count: usize,
    pub file_count: usize,
    pub bin_count: usize,
    pub overlay_nodes: usize,
    pub overlay_bytes: u64,
}

pub struct Workspace {
    pub ws_id: u16,
    pub name: String,
    pub mountpoint: String,
    snapshot: RwLock<TreeSnapshot>,
    /// The trees before the last few swaps. Files a process still has open (a dev server's native
    /// modules, say) keep reading what they opened, like a deleted file on a local disk.
    previous: RwLock<VecDeque<TreeSnapshot>>,
    pub has_overlay: AtomicBool,
    overlay: RwLock<Overlay>,
}

impl Workspace {
    fn new(
        ws_id: u16,
        name: String,
        mountpoint: String,
        base: Arc<PackageTree>,
        spill_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            ws_id,
            name,
            mountpoint,
            snapshot: RwLock::new(TreeSnapshot {
                tree: base,
                tree_gen: 1,
                mount_time: now_nfstime(),
            }),
            previous: RwLock::new(VecDeque::new()),
            has_overlay: AtomicBool::new(false),
            overlay: RwLock::new(Overlay::new(spill_dir)),
        }
    }

    #[inline]
    fn snap(&self) -> TreeSnapshot {
        self.snapshot.read().clone()
    }

    /// The tree a handle from before a swap belongs to, if it is still kept.
    fn previous_snap(&self, current: &TreeSnapshot, id: fileid3) -> Option<TreeSnapshot> {
        let tree_gen = decode_gen(id);
        if is_overlay_id(id) || local_id_of(id) == 0 || tree_gen == current.tree_gen {
            return None;
        }
        self.previous
            .read()
            .iter()
            .find(|s| s.tree_gen == tree_gen)
            .cloned()
    }

    /// Give every node below the root a new id, serving `tree`. The old tree is kept for open files.
    fn next_generation(&self, tree: Arc<PackageTree>, now: nfstime3) -> u8 {
        let mut snap = self.snapshot.write();
        {
            let mut previous = self.previous.write();
            previous.push_back(snap.clone());
            while previous.len() > PREVIOUS_TREES {
                previous.pop_front();
            }
        }
        snap.tree = tree;
        snap.tree_gen = snap.tree_gen.checked_add(1).unwrap_or(1);
        snap.mount_time = now;
        snap.tree_gen
    }

    /// Atomically hot-swap the immutable `PackageTree` without unmounting.
    ///
    /// Bumps `tree_gen`, so lookups give new file ids, and retains root-level overlay entries
    /// (e.g. `.vite/`, `.cache/`). Does nothing when this very tree is served unchanged.
    ///
    /// The kernel caches attributes for an hour, so follow this with `mount::refresh_mount`.
    pub fn swap_base(&self, new_tree: Arc<PackageTree>) -> u8 {
        let mut ov = self.overlay.write();
        {
            let snap = self.snapshot.read();
            if Arc::ptr_eq(&snap.tree, &new_tree) && !ov.changes_packages() {
                return snap.tree_gen;
            }
        }
        let now = now_nfstime();
        let new_gen = self.next_generation(new_tree, now);

        // Drop base-node-specific CoW deltas (their local_ids belonged to the previous tree),
        // while keeping root-level overlay additions (such as `.vite` and `.cache`).
        if self.has_overlay.load(Ordering::Acquire) {
            ov.cow_base_files.clear();
            let root_delta = ov.base_dir_deltas.remove(&0);
            ov.base_dir_deltas.clear();
            if let Some(mut rd) = root_delta {
                rd.deleted.clear();
                rd.mtime = Some(now);
                if !rd.added.is_empty() {
                    ov.base_dir_deltas.insert(0, rd);
                }
            }
            if ov.nodes.is_empty() && ov.base_dir_deltas.is_empty() {
                self.has_overlay.store(false, Ordering::Release);
            }
        }
        new_gen
    }

    /// Clear the per-worktree CoW overlay back to a clean base tree.
    ///
    /// Files get new ids, or the kernel would keep serving the changed content it has cached.
    /// Follow this with `mount::refresh_mount`.
    pub fn reset_overlay(&self) -> (usize, u64) {
        let mut ov = self.overlay.write();
        let nodes = ov.nodes.len() + ov.cow_base_files.len();
        let bytes = ov.byte_size();
        let spill = ov.spill_dir.clone();
        ov.cleanup_spill_dir();
        let next_ov_seq = ov.next_ov_seq;
        *ov = Overlay::new(spill);
        // Never hand out an id again: the kernel may still have the old file's content under it.
        ov.next_ov_seq = next_ov_seq;
        self.has_overlay.store(false, Ordering::Release);
        let tree = self.snapshot.read().tree.clone();
        self.next_generation(tree, now_nfstime());
        (nodes, bytes)
    }

    fn info(&self) -> WorkspaceInfo {
        let snap = self.snap();
        let (overlay_nodes, overlay_bytes) = if self.has_overlay.load(Ordering::Relaxed) {
            let ov = self.overlay.read();
            (ov.nodes.len() + ov.cow_base_files.len(), ov.byte_size())
        } else {
            (0, 0)
        };
        WorkspaceInfo {
            ws_id: self.ws_id,
            name: self.name.clone(),
            mountpoint: self.mountpoint.clone(),
            lockfile_hash: snap.tree.lockfile_hash.clone(),
            tree_gen: snap.tree_gen,
            package_count: snap.tree.package_count,
            file_count: snap.tree.file_count,
            bin_count: snap.tree.bin_count,
            overlay_nodes,
            overlay_bytes,
        }
    }
}

/// Multi-worktree localhost NFSv3 VFS.
///
/// Exports `/ws/<name>` for every attached worktree so a single daemon can back 1..50+
/// simultaneous `mount_nfs` mounts with zero APFS inode bloat, lock-free immutable reads,
/// generational hot-swap on lockfile changes, and per-worktree Copy-on-Write overlays.
type MirrorMemShard = RwLock<HashMap<(usize, u32), Arc<[u8]>>>;

pub struct NpmMountVfs {
    cas: Arc<CasStore>,
    /// Optional base directory for spilling large CoW overlay files off daemon RAM.
    overlay_root_dir: Option<PathBuf>,
    /// 16-shard shared in-RAM byte cache for hot `MirrorFile` reads across all worktrees.
    /// Keyed by `(tree_ptr, path_idx)` with zero PathBuf allocation on cache hit.
    mirror_mem_shards: Vec<MirrorMemShard>,
    mirror_mem_bytes: AtomicUsize,
    /// Bounded cache of open read-only file descriptors for large (>512 KiB) `MirrorFile` reads.
    mirror_fds: RwLock<HashMap<(usize, u32), Arc<File>>>,
    /// Indexed by `ws_id` for O(1) workspace resolution on every NFS RPC.
    workspaces: RwLock<Vec<Option<Arc<Workspace>>>>,
    ws_by_name: RwLock<HashMap<String, u16>>,
    trees_by_hash: RwLock<HashMap<String, Arc<PackageTree>>>,
    next_ws_id: AtomicU16,
    uid: u32,
    gid: u32,
    boot_time: nfstime3,
}

impl NpmMountVfs {
    pub fn new(cas: Arc<CasStore>) -> Arc<Self> {
        let overlay_root = cas
            .dir()
            .parent()
            .map(|p| p.join("overlays"));
        Self::with_overlay_dir(cas, overlay_root)
    }

    pub fn with_overlay_dir(cas: Arc<CasStore>, overlay_root_dir: Option<PathBuf>) -> Arc<Self> {
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        let mirror_mem_shards = (0..MIRROR_MEM_CACHE_SHARDS)
            .map(|_| RwLock::new(HashMap::with_capacity(256)))
            .collect();
        Arc::new(Self {
            cas,
            overlay_root_dir,
            mirror_mem_shards,
            mirror_mem_bytes: AtomicUsize::new(0),
            mirror_fds: RwLock::new(HashMap::with_capacity(MIRROR_FD_CACHE_CAP)),
            workspaces: RwLock::new(vec![None; 64]),
            ws_by_name: RwLock::new(HashMap::new()),
            trees_by_hash: RwLock::new(HashMap::new()),
            next_ws_id: AtomicU16::new(1),
            uid,
            gid,
            boot_time: now_nfstime(),
        })
    }

    #[inline]
    fn read_mirror_slice(
        &self,
        tree: &Arc<PackageTree>,
        path_idx: u32,
        size: u64,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsstat3> {
        if offset >= size {
            return Ok((Vec::new(), true));
        }
        let avail = (size - offset) as usize;
        let to_read = avail.min(count as usize);
        let eof = offset + to_read as u64 >= size;

        let tree_key = Arc::as_ptr(tree) as usize;
        let key = (tree_key, path_idx);

        // Fast path for files <= 512 KiB (99.8% of .js/.d.ts/.json): serve out of shared 16-shard RAM cache!
        if size <= MIRROR_MEM_CACHE_MAX_FILE {
            let shard_idx = (path_idx as usize) & (MIRROR_MEM_CACHE_SHARDS - 1);
            if let Some(cached) = self.mirror_mem_shards[shard_idx].read().get(&key).cloned() {
                let s = offset as usize;
                let e = (s + to_read).min(cached.len());
                return Ok((cached[s..e].to_vec(), e >= cached.len()));
            }

            let root = tree.mirror_root.as_ref().ok_or(nfsstat3::NFS3ERR_IO)?;
            let rel = tree
                .mirror_paths
                .get(path_idx as usize)
                .ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let bytes: Arc<[u8]> = fs::read(root.join(rel))
                .map_err(|_| nfsstat3::NFS3ERR_IO)?
                .into();
            let s = offset as usize;
            let e = (s + to_read).min(bytes.len());
            let out = bytes[s..e].to_vec();
            let actual_eof = e >= bytes.len();

            if self.mirror_mem_bytes.load(Ordering::Relaxed) + bytes.len()
                <= MIRROR_MEM_CACHE_BUDGET_BYTES
            {
                let mut guard = self.mirror_mem_shards[shard_idx].write();
                if let std::collections::hash_map::Entry::Vacant(ent) = guard.entry(key) {
                    self.mirror_mem_bytes
                        .fetch_add(bytes.len(), Ordering::Relaxed);
                    ent.insert(bytes);
                }
            }
            return Ok((out, actual_eof));
        }

        // Large files (> 512 KiB, e.g. native binaries): bounded FD cache with single-entry eviction.
        let file = {
            if let Some(f) = self.mirror_fds.read().get(&key) {
                f.clone()
            } else {
                let root = tree.mirror_root.as_ref().ok_or(nfsstat3::NFS3ERR_IO)?;
                let rel = tree
                    .mirror_paths
                    .get(path_idx as usize)
                    .ok_or(nfsstat3::NFS3ERR_NOENT)?;
                let opened = Arc::new(File::open(root.join(rel)).map_err(|_| nfsstat3::NFS3ERR_IO)?);
                let mut cache = self.mirror_fds.write();
                if cache.len() >= MIRROR_FD_CACHE_CAP
                    && let Some(evict_key) = cache.keys().next().copied()
                {
                    cache.remove(&evict_key);
                }
                cache.insert(key, opened.clone());
                opened
            }
        };

        let mut buf = vec![0u8; to_read];
        let mut read_total = 0usize;
        while read_total < to_read {
            let n = file
                .read_at(&mut buf[read_total..], offset + read_total as u64)
                .map_err(|_| nfsstat3::NFS3ERR_IO)?;
            if n == 0 {
                buf.truncate(read_total);
                return Ok((buf, true));
            }
            read_total += n;
        }
        Ok((buf, eof))
    }

    pub fn cas(&self) -> &Arc<CasStore> {
        &self.cas
    }

    pub fn get_cached_tree(&self, lockfile_hash: &str) -> Option<Arc<PackageTree>> {
        self.trees_by_hash.read().get(lockfile_hash).cloned()
    }

    pub fn cache_tree(&self, tree: Arc<PackageTree>) {
        self.trees_by_hash
            .write()
            .insert(tree.lockfile_hash.clone(), tree);
    }

    pub fn register_workspace(
        &self,
        name: String,
        mountpoint: String,
        tree: Arc<PackageTree>,
    ) -> Arc<Workspace> {
        // If already registered, hot-swap its tree in place so existing mounts stay live.
        if let Some(existing_id) = self.ws_by_name.read().get(&name).copied() {
            let existing_ws = self
                .workspaces
                .read()
                .get(existing_id as usize)
                .and_then(|o| o.clone());
            if let Some(ws) = existing_ws {
                ws.swap_base(tree);
                return ws;
            }
        }

        let ws_id = self.next_ws_id.fetch_add(1, Ordering::Relaxed);
        let spill_dir = self.overlay_root_dir.as_ref().map(|r| r.join(&name));
        let ws = Arc::new(Workspace::new(
            ws_id,
            name.clone(),
            mountpoint,
            tree,
            spill_dir,
        ));
        {
            let mut vec = self.workspaces.write();
            if (ws_id as usize) >= vec.len() {
                vec.resize(ws_id as usize + 64, None);
            }
            vec[ws_id as usize] = Some(ws.clone());
        }
        self.ws_by_name.write().insert(name, ws_id);
        ws
    }

    pub fn hot_swap_workspace(&self, name: &str, new_tree: Arc<PackageTree>) -> Option<u8> {
        let ws_id = self.ws_by_name.read().get(name).copied()?;
        let ws = self
            .workspaces
            .read()
            .get(ws_id as usize)
            .and_then(|o| o.clone())?;
        Some(ws.swap_base(new_tree))
    }

    pub fn reset_workspace_overlay(&self, name: &str) -> Option<(usize, u64)> {
        let ws_id = self.ws_by_name.read().get(name).copied()?;
        let ws = self
            .workspaces
            .read()
            .get(ws_id as usize)
            .and_then(|o| o.clone())?;
        Some(ws.reset_overlay())
    }

    pub fn remove_workspace_by_name(&self, name: &str) -> Option<Arc<Workspace>> {
        let ws_id = self.ws_by_name.write().remove(name)?;
        let mut vec = self.workspaces.write();
        let removed = if (ws_id as usize) < vec.len() {
            vec[ws_id as usize].take()
        } else {
            None
        };
        if let Some(ref ws) = removed {
            ws.overlay.write().cleanup_spill_dir();
        }
        removed
    }

    pub fn list_workspaces(&self) -> Vec<WorkspaceInfo> {
        let vec = self.workspaces.read();
        let mut out: Vec<WorkspaceInfo> = vec
            .iter()
            .filter_map(|w| w.as_ref().map(|ws| ws.info()))
            .collect();
        out.sort_by_key(|w| w.ws_id);
        out
    }

    pub fn shared_tree_count(&self) -> usize {
        self.trees_by_hash.read().len()
    }

    #[inline]
    fn get_workspace(&self, ws_id: u16) -> Result<Arc<Workspace>, nfsstat3> {
        let vec = self.workspaces.read();
        vec.get(ws_id as usize)
            .and_then(|o| o.clone())
            .ok_or(nfsstat3::NFS3ERR_STALE)
    }

    #[inline]
    fn check_base_gen(snap: &TreeSnapshot, id: fileid3) -> Result<u32, nfsstat3> {
        let local = local_id_of(id) as u32;
        if local != 0 && decode_gen(id) != snap.tree_gen {
            return Err(nfsstat3::NFS3ERR_STALE);
        }
        Ok(local)
    }

    /// Read from an immutable package file, straight from the CAS or the golden mirror.
    fn read_base_file(
        &self,
        snap: &TreeSnapshot,
        local: u32,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsstat3> {
        let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        match base_node.kind {
            BaseNodeKind::File {
                offset: pack_off,
                size,
                ..
            } => self
                .cas
                .read_slice(pack_off, size, offset, count)
                .map_err(|_| nfsstat3::NFS3ERR_IO),
            BaseNodeKind::MirrorFile { path_idx, size, .. } => {
                self.read_mirror_slice(&snap.tree, path_idx, size, offset, count)
            }
            _ => Err(nfsstat3::NFS3ERR_ISDIR),
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn make_fattr(
        &self,
        ftype: ftype3,
        mode: u32,
        nlink: u32,
        size: u64,
        fsid: u64,
        fileid: fileid3,
        atime: nfstime3,
        mtime: nfstime3,
    ) -> fattr3 {
        fattr3 {
            ftype,
            mode,
            nlink,
            uid: self.uid,
            gid: self.gid,
            size,
            used: size,
            rdev: specdata3 {
                specdata1: 0,
                specdata2: 0,
            },
            fsid,
            fileid,
            atime,
            mtime,
            ctime: mtime,
        }
    }

    #[inline]
    fn attr_for_base_node(
        &self,
        ws_id: u16,
        snap: &TreeSnapshot,
        local_id: u32,
        node: &BaseNode,
        override_mtime: Option<nfstime3>,
    ) -> fattr3 {
        let fileid = encode_base_id(ws_id, snap.tree_gen, local_id);
        let fsid = ws_id as u64;
        let mtime = override_mtime.unwrap_or(snap.mount_time);
        match &node.kind {
            BaseNodeKind::Dir { .. } => self.make_fattr(
                ftype3::NF3DIR,
                0o755,
                2,
                4096,
                fsid,
                fileid,
                snap.mount_time,
                mtime,
            ),
            BaseNodeKind::File { size, mode, .. }
            | BaseNodeKind::MirrorFile { size, mode, .. } => self.make_fattr(
                ftype3::NF3REG,
                *mode,
                1,
                *size,
                fsid,
                fileid,
                snap.mount_time,
                mtime,
            ),
            BaseNodeKind::Symlink { target } => self.make_fattr(
                ftype3::NF3LNK,
                0o777,
                1,
                target.len() as u64,
                fsid,
                fileid,
                snap.mount_time,
                mtime,
            ),
        }
    }

    #[inline]
    fn attr_for_ov_node(&self, ws_id: u16, fileid: fileid3, node: &OvNode) -> fattr3 {
        let fsid = ws_id as u64;
        match &node.kind {
            OvNodeKind::Dir(d) => {
                self.make_fattr(ftype3::NF3DIR, d.mode, 2, 4096, fsid, fileid, d.atime, d.mtime)
            }
            OvNodeKind::File(f) => self.make_fattr(
                ftype3::NF3REG,
                f.mode,
                1,
                f.data.len(),
                fsid,
                fileid,
                f.atime,
                f.mtime,
            ),
            OvNodeKind::Symlink(s) => self.make_fattr(
                ftype3::NF3LNK,
                0o777,
                1,
                s.target.len() as u64,
                fsid,
                fileid,
                s.atime,
                s.mtime,
            ),
        }
    }

    #[inline]
    fn attr_for_ov_file(&self, ws_id: u16, fileid: fileid3, f: &OvFile) -> fattr3 {
        self.make_fattr(
            ftype3::NF3REG,
            f.mode,
            1,
            f.data.len(),
            ws_id as u64,
            fileid,
            f.atime,
            f.mtime,
        )
    }

    fn getattr_in_ws_locked(
        &self,
        ws_id: u16,
        snap: &TreeSnapshot,
        ov: &Overlay,
        id: fileid3,
    ) -> Result<fattr3, nfsstat3> {
        if is_spotlight_id(id) {
            return Ok(self.make_fattr(
                ftype3::NF3REG,
                0o444,
                1,
                0,
                ws_id as u64,
                id,
                snap.mount_time,
                snap.mount_time,
            ));
        }
        if is_overlay_id(id) {
            let node = ov.nodes.get(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            return Ok(self.attr_for_ov_node(ws_id, id, node));
        }
        let local = Self::check_base_gen(snap, id)?;
        if let Some(cow) = ov.cow_base_files.get(&local) {
            return Ok(self.attr_for_ov_file(ws_id, id, cow));
        }
        let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        let mtime = ov.base_dir_deltas.get(&local).and_then(|d| d.mtime);
        Ok(self.attr_for_base_node(ws_id, snap, local, base_node, mtime))
    }

    fn lookup_in_dir_locked(
        &self,
        ws_id: u16,
        snap: &TreeSnapshot,
        ov: &Overlay,
        dirid: fileid3,
        name: &str,
    ) -> Result<fileid3, nfsstat3> {
        if is_overlay_id(dirid) {
            let node = ov.nodes.get(&dirid).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let OvNodeKind::Dir(d) = &node.kind else {
                return Err(nfsstat3::NFS3ERR_NOTDIR);
            };
            return d.children.get(name).copied().ok_or(nfsstat3::NFS3ERR_NOENT);
        }

        let local = Self::check_base_gen(snap, dirid)?;
        if local == 0 && name == ".metadata_never_index" {
            return Ok(encode_spotlight_id(ws_id));
        }
        let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        if !matches!(base_node.kind, BaseNodeKind::Dir { .. }) {
            return Err(nfsstat3::NFS3ERR_NOTDIR);
        }
        if let Some(delta) = ov.base_dir_deltas.get(&local) {
            if let Some(&fid) = delta.added.get(name) {
                return Ok(fid);
            }
            if delta.deleted.contains(name) {
                return Err(nfsstat3::NFS3ERR_NOENT);
            }
        }
        snap.tree
            .lookup_child(local, name)
            .map(|c| encode_base_id(ws_id, snap.tree_gen, c))
            .ok_or(nfsstat3::NFS3ERR_NOENT)
    }

    fn is_dir_empty_locked(
        &self,
        snap: &TreeSnapshot,
        ov: &Overlay,
        dirid: fileid3,
    ) -> Result<bool, nfsstat3> {
        if is_overlay_id(dirid) {
            let node = ov.nodes.get(&dirid).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let OvNodeKind::Dir(d) = &node.kind else {
                return Err(nfsstat3::NFS3ERR_NOTDIR);
            };
            return Ok(d.children.is_empty());
        }
        let local = Self::check_base_gen(snap, dirid)?;
        let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        let BaseNodeKind::Dir { children } = &base_node.kind else {
            return Err(nfsstat3::NFS3ERR_NOTDIR);
        };
        if let Some(delta) = ov.base_dir_deltas.get(&local) {
            if !delta.added.is_empty() {
                return Ok(false);
            }
            for (name, _) in children {
                if !delta.deleted.contains(name) {
                    return Ok(false);
                }
            }
            Ok(true)
        } else {
            Ok(children.is_empty())
        }
    }

    fn attach_child_locked(
        &self,
        snap: &TreeSnapshot,
        ov: &mut Overlay,
        dirid: fileid3,
        name: String,
        child_id: fileid3,
        now: nfstime3,
    ) -> Result<(), nfsstat3> {
        if is_overlay_id(dirid) {
            let node = ov.nodes.get_mut(&dirid).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let OvNodeKind::Dir(d) = &mut node.kind else {
                return Err(nfsstat3::NFS3ERR_NOTDIR);
            };
            d.children.insert(name, child_id);
            d.mtime = now;
            Ok(())
        } else {
            let local = Self::check_base_gen(snap, dirid)?;
            let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            if !matches!(base_node.kind, BaseNodeKind::Dir { .. }) {
                return Err(nfsstat3::NFS3ERR_NOTDIR);
            }
            let delta = ov.base_dir_deltas.entry(local).or_default();
            delta.deleted.remove(&name);
            delta.added.insert(name, child_id);
            delta.mtime = Some(now);
            Ok(())
        }
    }

    fn detach_child_locked(
        &self,
        snap: &TreeSnapshot,
        ov: &mut Overlay,
        dirid: fileid3,
        name: &str,
        now: nfstime3,
    ) -> Result<(), nfsstat3> {
        if is_overlay_id(dirid) {
            let node = ov.nodes.get_mut(&dirid).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let OvNodeKind::Dir(d) = &mut node.kind else {
                return Err(nfsstat3::NFS3ERR_NOTDIR);
            };
            d.children.remove(name);
            d.mtime = now;
            Ok(())
        } else {
            let local = Self::check_base_gen(snap, dirid)?;
            let exists_in_base = snap.tree.lookup_child(local, name).is_some();
            let delta = ov.base_dir_deltas.entry(local).or_default();
            delta.added.remove(name);
            if exists_in_base {
                delta.deleted.insert(name.to_string());
            }
            delta.mtime = Some(now);
            Ok(())
        }
    }

    fn ensure_cow_base_file(
        &self,
        snap: &TreeSnapshot,
        ov: &mut Overlay,
        local: u32,
    ) -> Result<(), nfsstat3> {
        if ov.cow_base_files.contains_key(&local) {
            return Ok(());
        }
        let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        let (data, mode) = match base_node.kind {
            BaseNodeKind::File { offset, size, mode } => (
                self.cas
                    .read_all(offset, size)
                    .map_err(|_| nfsstat3::NFS3ERR_IO)?,
                mode,
            ),
            BaseNodeKind::MirrorFile {
                path_idx,
                size,
                mode,
            } => {
                let (bytes, _) =
                    self.read_mirror_slice(&snap.tree, path_idx, size, 0, size as u32)?;
                (bytes, mode)
            }
            _ => return Err(nfsstat3::NFS3ERR_ISDIR),
        };
        ov.cow_base_files.insert(
            local,
            OvFile {
                data: OvData::Inline(data),
                mode,
                mtime: snap.mount_time,
                atime: snap.mount_time,
            },
        );
        Ok(())
    }

    fn clone_base_subtree_to_overlay(
        &self,
        ws_id: u16,
        snap: &TreeSnapshot,
        ov: &mut Overlay,
        base_local: u32,
        new_parent: fileid3,
        now: nfstime3,
    ) -> Result<fileid3, nfsstat3> {
        let base_node = snap.tree.get(base_local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        match &base_node.kind {
            BaseNodeKind::File { offset, size, mode } => {
                let data = if let Some(cow) = ov.cow_base_files.get(&base_local) {
                    cow.data.to_vec()?
                } else {
                    self.cas
                        .read_all(*offset, *size)
                        .map_err(|_| nfsstat3::NFS3ERR_IO)?
                };
                let fid = ov.alloc_id(ws_id);
                ov.nodes.insert(
                    fid,
                    OvNode {
                        parent: new_parent,
                        kind: OvNodeKind::File(OvFile {
                            data: OvData::Inline(data),
                            mode: *mode,
                            mtime: now,
                            atime: now,
                        }),
                    },
                );
                Ok(fid)
            }
            BaseNodeKind::MirrorFile {
                path_idx,
                size,
                mode,
            } => {
                let data = if let Some(cow) = ov.cow_base_files.get(&base_local) {
                    cow.data.to_vec()?
                } else {
                    self.read_mirror_slice(&snap.tree, *path_idx, *size, 0, *size as u32)?
                        .0
                };
                let fid = ov.alloc_id(ws_id);
                ov.nodes.insert(
                    fid,
                    OvNode {
                        parent: new_parent,
                        kind: OvNodeKind::File(OvFile {
                            data: OvData::Inline(data),
                            mode: *mode,
                            mtime: now,
                            atime: now,
                        }),
                    },
                );
                Ok(fid)
            }
            BaseNodeKind::Symlink { target } => {
                let fid = ov.alloc_id(ws_id);
                ov.nodes.insert(
                    fid,
                    OvNode {
                        parent: new_parent,
                        kind: OvNodeKind::Symlink(OvSymlink {
                            target: target.clone(),
                            mtime: now,
                            atime: now,
                        }),
                    },
                );
                Ok(fid)
            }
            BaseNodeKind::Dir { children } => {
                let new_dir_id = ov.alloc_id(ws_id);
                let mut effective: BTreeMap<String, fileid3> = BTreeMap::new();
                let delta_added = ov
                    .base_dir_deltas
                    .get(&base_local)
                    .map(|d| d.added.clone())
                    .unwrap_or_default();
                let delta_deleted = ov
                    .base_dir_deltas
                    .get(&base_local)
                    .map(|d| d.deleted.clone())
                    .unwrap_or_default();

                for (cname, clocal) in children {
                    if delta_deleted.contains(cname) || delta_added.contains_key(cname) {
                        continue;
                    }
                    let cloned = self.clone_base_subtree_to_overlay(
                        ws_id,
                        snap,
                        ov,
                        *clocal,
                        new_dir_id,
                        now,
                    )?;
                    effective.insert(cname.clone(), cloned);
                }
                for (cname, cfid) in delta_added {
                    if let Some(n) = ov.nodes.get_mut(&cfid) {
                        n.parent = new_dir_id;
                    }
                    effective.insert(cname, cfid);
                }

                ov.nodes.insert(
                    new_dir_id,
                    OvNode {
                        parent: new_parent,
                        kind: OvNodeKind::Dir(OvDir {
                            children: effective,
                            mode: 0o755,
                            mtime: now,
                            atime: now,
                        }),
                    },
                );
                Ok(new_dir_id)
            }
        }
    }
}

#[async_trait]
impl NFSFileSystem for NpmMountVfs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        ROOT_ID
    }

    async fn fsinfo(&self, root_fileid: fileid3) -> Result<nfs::fsinfo3, nfsstat3> {
        let dir_attr = match self.getattr(root_fileid).await {
            Ok(v) => nfs::post_op_attr::attributes(v),
            Err(_) => nfs::post_op_attr::Void,
        };
        Ok(nfs::fsinfo3 {
            obj_attributes: dir_attr,
            rtmax: 1024 * 1024,
            rtpref: 131072,
            rtmult: 4096,
            wtmax: 1024 * 1024,
            wtpref: 131072,
            wtmult: 4096,
            dtpref: 65536,
            maxfilesize: 16 * 1024 * 1024 * 1024,
            time_delta: nfstime3 {
                seconds: 0,
                nseconds: 1_000_000,
            },
            properties: nfs::FSF_SYMLINK | nfs::FSF_HOMOGENEOUS | nfs::FSF_CANSETTIME,
        })
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = std::str::from_utf8(filename.as_ref()).map_err(|_| nfsstat3::NFS3ERR_NOENT)?;
        if name == "." {
            return Ok(dirid);
        }

        if dirid == ROOT_ID {
            if name == ".." {
                return Ok(ROOT_ID);
            }
            if name == "ws" {
                return Ok(WS_DIR_ID);
            }
            if name == "sym" {
                return Ok(SYM_DIR_ID);
            }
            return Err(nfsstat3::NFS3ERR_NOENT);
        }

        if dirid == WS_DIR_ID || dirid == SYM_DIR_ID {
            if name == ".." {
                return Ok(ROOT_ID);
            }
            let ws_id = self
                .ws_by_name
                .read()
                .get(name)
                .copied()
                .ok_or(nfsstat3::NFS3ERR_NOENT)?;
            if dirid == SYM_DIR_ID {
                return Ok(encode_sym_wrapper_id(ws_id));
            }
            return Ok(encode_base_id(ws_id, 0, 0));
        }

        if is_sym_wrapper_id(dirid) {
            let ws_id = decode_ws_id(dirid);
            let _ = self.get_workspace(ws_id)?;
            if name == ".." {
                return Ok(SYM_DIR_ID);
            }
            if name == "node_modules" {
                return Ok(encode_base_id(ws_id, 0, 0));
            }
            return Err(nfsstat3::NFS3ERR_NOENT);
        }

        let ws_id = decode_ws_id(dirid);
        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();

        if name == ".." {
            if is_overlay_id(dirid) {
                let ov = ws.overlay.read();
                let node = ov.nodes.get(&dirid).ok_or(nfsstat3::NFS3ERR_NOENT)?;
                return Ok(node.parent);
            }
            let local = Self::check_base_gen(&snap, dirid)?;
            if local == 0 {
                return Ok(dirid);
            }
            let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            return Ok(encode_base_id(ws_id, snap.tree_gen, base_node.parent));
        }

        // Lock-free hot path when workspace has no overlay modifications yet.
        if !is_overlay_id(dirid) && !ws.has_overlay.load(Ordering::Acquire) {
            let local = Self::check_base_gen(&snap, dirid)?;
            // Suppress macOS Spotlight indexing via hidden 0-byte `.metadata_never_index`.
            if local == 0 && name == ".metadata_never_index" {
                return Ok(encode_spotlight_id(ws_id));
            }
            let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            if !matches!(base_node.kind, BaseNodeKind::Dir { .. }) {
                return Err(nfsstat3::NFS3ERR_NOTDIR);
            }
            return snap
                .tree
                .lookup_child(local, name)
                .map(|c| encode_base_id(ws_id, snap.tree_gen, c))
                .ok_or(nfsstat3::NFS3ERR_NOENT);
        }

        let ov = ws.overlay.read();
        self.lookup_in_dir_locked(ws_id, &snap, &ov, dirid, name)
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        if id == ROOT_ID || id == WS_DIR_ID || id == SYM_DIR_ID {
            return Ok(self.make_fattr(
                ftype3::NF3DIR,
                0o755,
                2,
                4096,
                1,
                id,
                self.boot_time,
                self.boot_time,
            ));
        }

        let ws_id = decode_ws_id(id);
        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();

        if is_sym_wrapper_id(id) {
            return Ok(self.make_fattr(
                ftype3::NF3DIR,
                0o755,
                2,
                4096,
                ws_id as u64,
                id,
                snap.mount_time,
                snap.mount_time,
            ));
        }

        if is_spotlight_id(id) {
            return Ok(self.make_fattr(
                ftype3::NF3REG,
                0o444,
                1,
                0,
                ws_id as u64,
                id,
                snap.mount_time,
                snap.mount_time,
            ));
        }

        if let Some(old) = ws.previous_snap(&snap, id) {
            let local = local_id_of(id) as u32;
            let base_node = old.tree.get(local).ok_or(nfsstat3::NFS3ERR_STALE)?;
            // Only files: a folder from before the swap must be looked up again.
            if matches!(base_node.kind, BaseNodeKind::Dir { .. }) {
                return Err(nfsstat3::NFS3ERR_STALE);
            }
            return Ok(self.attr_for_base_node(ws_id, &old, local, base_node, None));
        }

        // Lock-free hot path for immutable base nodes.
        if !is_overlay_id(id) && !ws.has_overlay.load(Ordering::Acquire) {
            let local = Self::check_base_gen(&snap, id)?;
            let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            return Ok(self.attr_for_base_node(ws_id, &snap, local, base_node, None));
        }

        let ov = ws.overlay.read();
        self.getattr_in_ws_locked(ws_id, &snap, &ov, id)
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        if id == ROOT_ID || id == WS_DIR_ID || is_spotlight_id(id) {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let ws_id = decode_ws_id(id);
        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();
        ws.has_overlay.store(true, Ordering::Release);
        let mut ov = ws.overlay.write();
        let now = now_nfstime();

        let apply_times = |atime: &mut nfstime3, mtime: &mut nfstime3| {
            match setattr.atime {
                set_atime::SET_TO_SERVER_TIME => *atime = now,
                set_atime::SET_TO_CLIENT_TIME(t) => *atime = t,
                set_atime::DONT_CHANGE => {}
            }
            match setattr.mtime {
                set_mtime::SET_TO_SERVER_TIME => *mtime = now,
                set_mtime::SET_TO_CLIENT_TIME(t) => *mtime = t,
                set_mtime::DONT_CHANGE => {}
            }
        };

        if is_overlay_id(id) {
            let node = ov.nodes.get_mut(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            match &mut node.kind {
                OvNodeKind::File(f) => {
                    if let set_mode3::mode(m) = setattr.mode {
                        f.mode = m & 0o7777;
                    }
                    if let set_size3::size(sz) = setattr.size {
                        f.data.resize(sz)?;
                        f.mtime = now;
                    }
                    apply_times(&mut f.atime, &mut f.mtime);
                }
                OvNodeKind::Dir(d) => {
                    if let set_mode3::mode(m) = setattr.mode {
                        d.mode = m & 0o7777;
                    }
                    apply_times(&mut d.atime, &mut d.mtime);
                }
                OvNodeKind::Symlink(s) => {
                    apply_times(&mut s.atime, &mut s.mtime);
                }
            }
            return Ok(self.attr_for_ov_node(ws_id, id, node));
        }

        let local = Self::check_base_gen(&snap, id)?;
        let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        match base_node.kind {
            BaseNodeKind::Dir { .. } => {
                let delta = ov.base_dir_deltas.entry(local).or_default();
                let mut mtime = delta.mtime.unwrap_or(snap.mount_time);
                let mut atime = snap.mount_time;
                apply_times(&mut atime, &mut mtime);
                delta.mtime = Some(mtime);
                Ok(self.attr_for_base_node(ws_id, &snap, local, base_node, Some(mtime)))
            }
            BaseNodeKind::File { .. } | BaseNodeKind::MirrorFile { .. } => {
                self.ensure_cow_base_file(&snap, &mut ov, local)?;
                let f = ov.cow_base_files.get_mut(&local).unwrap();
                if let set_mode3::mode(m) = setattr.mode {
                    f.mode = m & 0o7777;
                }
                if let set_size3::size(sz) = setattr.size {
                    f.data.resize(sz)?;
                    f.mtime = now;
                }
                apply_times(&mut f.atime, &mut f.mtime);
                Ok(self.attr_for_ov_file(ws_id, id, f))
            }
            BaseNodeKind::Symlink { .. } => {
                Ok(self.attr_for_base_node(ws_id, &snap, local, base_node, None))
            }
        }
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        if id == ROOT_ID || id == WS_DIR_ID {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        }
        if is_spotlight_id(id) {
            return Ok((Vec::new(), true));
        }
        let ws_id = decode_ws_id(id);
        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();

        if let Some(old) = ws.previous_snap(&snap, id) {
            return self.read_base_file(&old, local_id_of(id) as u32, offset, count);
        }

        // Lock-free hot path for immutable base files (mmap CAS or direct golden mirror).
        if !is_overlay_id(id) && !ws.has_overlay.load(Ordering::Acquire) {
            let local = Self::check_base_gen(&snap, id)?;
            return self.read_base_file(&snap, local, offset, count);
        }

        if is_overlay_id(id) {
            let ov = ws.overlay.read();
            let node = ov.nodes.get(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let OvNodeKind::File(f) = &node.kind else {
                return Err(nfsstat3::NFS3ERR_ISDIR);
            };
            return f.data.read_slice(offset, count);
        }

        let local = Self::check_base_gen(&snap, id)?;
        {
            let ov = ws.overlay.read();
            if let Some(f) = ov.cow_base_files.get(&local) {
                return f.data.read_slice(offset, count);
            }
        }

        self.read_base_file(&snap, local, offset, count)
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        if id == ROOT_ID || id == WS_DIR_ID || is_spotlight_id(id) {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let ws_id = decode_ws_id(id);
        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();
        ws.has_overlay.store(true, Ordering::Release);
        let mut ov = ws.overlay.write();
        let now = now_nfstime();

        let spill_dir = ov.spill_dir.clone();
        if is_overlay_id(id) {
            let node = ov.nodes.get_mut(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let OvNodeKind::File(f) = &mut node.kind else {
                return Err(nfsstat3::NFS3ERR_ISDIR);
            };
            f.data
                .write_at(offset, data, spill_dir.as_deref(), local_id_of(id))?;
            f.mtime = now;
            return Ok(self.attr_for_ov_node(ws_id, id, node));
        }

        let local = Self::check_base_gen(&snap, id)?;
        self.ensure_cow_base_file(&snap, &mut ov, local)?;
        let f = ov.cow_base_files.get_mut(&local).unwrap();
        f.data.write_at(
            offset,
            data,
            spill_dir.as_deref(),
            (1u64 << 40) | (local as u64),
        )?;
        f.mtime = now;
        Ok(self.attr_for_ov_file(ws_id, id, f))
    }

    async fn create(
        &self,
        dirid: fileid3,
        filename: &filename3,
        attr: sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        if dirid == ROOT_ID || dirid == WS_DIR_ID {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let name = std::str::from_utf8(filename.as_ref()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        let ws_id = decode_ws_id(dirid);
        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();
        ws.has_overlay.store(true, Ordering::Release);
        let mut ov = ws.overlay.write();
        let now = now_nfstime();

        let mode = match attr.mode {
            set_mode3::mode(m) => m & 0o7777,
            set_mode3::Void => 0o644,
        };
        let init_size = match attr.size {
            set_size3::size(sz) => sz as usize,
            set_size3::Void => 0,
        };

        if let Ok(existing_id) = self.lookup_in_dir_locked(ws_id, &snap, &ov, dirid, name) {
            if is_spotlight_id(existing_id) {
                return Err(nfsstat3::NFS3ERR_ROFS);
            }
            if is_overlay_id(existing_id) {
                let node = ov.nodes.get_mut(&existing_id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
                let OvNodeKind::File(f) = &mut node.kind else {
                    return Err(nfsstat3::NFS3ERR_ISDIR);
                };
                f.data = OvData::Inline(vec![0u8; init_size]);
                f.mode = mode;
                f.mtime = now;
                let fattr = self.attr_for_ov_node(ws_id, existing_id, node);
                return Ok((existing_id, fattr));
            } else {
                let local = Self::check_base_gen(&snap, existing_id)?;
                let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
                if !matches!(
                    base_node.kind,
                    BaseNodeKind::File { .. } | BaseNodeKind::MirrorFile { .. }
                ) {
                    return Err(nfsstat3::NFS3ERR_ISDIR);
                }
                let f = OvFile {
                    data: OvData::Inline(vec![0u8; init_size]),
                    mode,
                    mtime: now,
                    atime: now,
                };
                let fattr = self.attr_for_ov_file(ws_id, existing_id, &f);
                ov.cow_base_files.insert(local, f);
                return Ok((existing_id, fattr));
            }
        }

        let new_id = ov.alloc_id(ws_id);
        let node = OvNode {
            parent: dirid,
            kind: OvNodeKind::File(OvFile {
                data: OvData::Inline(vec![0u8; init_size]),
                mode,
                mtime: now,
                atime: now,
            }),
        };
        let fattr = self.attr_for_ov_node(ws_id, new_id, &node);
        ov.nodes.insert(new_id, node);
        self.attach_child_locked(&snap, &mut ov, dirid, name.to_string(), new_id, now)?;
        Ok((new_id, fattr))
    }

    async fn create_exclusive(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> Result<fileid3, nfsstat3> {
        if dirid == ROOT_ID || dirid == WS_DIR_ID {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let name = std::str::from_utf8(filename.as_ref()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        let ws_id = decode_ws_id(dirid);
        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();
        {
            let ov = ws.overlay.read();
            if self
                .lookup_in_dir_locked(ws_id, &snap, &ov, dirid, name)
                .is_ok()
            {
                return Err(nfsstat3::NFS3ERR_EXIST);
            }
        }
        let (id, _) = self.create(dirid, filename, sattr3::default()).await?;
        Ok(id)
    }

    async fn mkdir(
        &self,
        dirid: fileid3,
        dirname: &filename3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        if dirid == ROOT_ID || dirid == WS_DIR_ID {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let name = std::str::from_utf8(dirname.as_ref()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        let ws_id = decode_ws_id(dirid);
        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();
        ws.has_overlay.store(true, Ordering::Release);
        let mut ov = ws.overlay.write();
        let now = now_nfstime();

        if self
            .lookup_in_dir_locked(ws_id, &snap, &ov, dirid, name)
            .is_ok()
        {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }

        let new_id = ov.alloc_id(ws_id);
        let node = OvNode {
            parent: dirid,
            kind: OvNodeKind::Dir(OvDir {
                children: BTreeMap::new(),
                mode: 0o755,
                mtime: now,
                atime: now,
            }),
        };
        let fattr = self.attr_for_ov_node(ws_id, new_id, &node);
        ov.nodes.insert(new_id, node);
        self.attach_child_locked(&snap, &mut ov, dirid, name.to_string(), new_id, now)?;
        Ok((new_id, fattr))
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        if dirid == ROOT_ID || dirid == WS_DIR_ID {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let name = std::str::from_utf8(filename.as_ref()).map_err(|_| nfsstat3::NFS3ERR_NOENT)?;
        let ws_id = decode_ws_id(dirid);
        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();
        ws.has_overlay.store(true, Ordering::Release);
        let mut ov = ws.overlay.write();
        let now = now_nfstime();

        let target_id = self.lookup_in_dir_locked(ws_id, &snap, &ov, dirid, name)?;
        if is_spotlight_id(target_id) {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let is_dir = if is_overlay_id(target_id) {
            matches!(
                ov.nodes.get(&target_id).map(|n| &n.kind),
                Some(OvNodeKind::Dir(_))
            )
        } else {
            let local = Self::check_base_gen(&snap, target_id)?;
            matches!(
                snap.tree.get(local).map(|n| &n.kind),
                Some(BaseNodeKind::Dir { .. })
            )
        };

        if is_dir && !self.is_dir_empty_locked(&snap, &ov, target_id)? {
            return Err(nfsstat3::NFS3ERR_NOTEMPTY);
        }

        self.detach_child_locked(&snap, &mut ov, dirid, name, now)?;
        if is_overlay_id(target_id) {
            ov.nodes.remove(&target_id);
        } else {
            let local = local_id_of(target_id) as u32;
            ov.cow_base_files.remove(&local);
        }
        Ok(())
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        if from_dirid == ROOT_ID
            || from_dirid == WS_DIR_ID
            || to_dirid == ROOT_ID
            || to_dirid == WS_DIR_ID
        {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let from_name =
            std::str::from_utf8(from_filename.as_ref()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        let to_name =
            std::str::from_utf8(to_filename.as_ref()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        if to_name.is_empty() || to_name == "." || to_name == ".." || to_name.contains('/') {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        let ws_id = decode_ws_id(from_dirid);
        if ws_id != decode_ws_id(to_dirid) {
            return Err(nfsstat3::NFS3ERR_XDEV);
        }
        if from_dirid == to_dirid && from_name == to_name {
            return Ok(());
        }

        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();
        ws.has_overlay.store(true, Ordering::Release);
        let mut ov = ws.overlay.write();
        let now = now_nfstime();

        let src_id = self.lookup_in_dir_locked(ws_id, &snap, &ov, from_dirid, from_name)?;
        if is_spotlight_id(src_id) {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }

        // Check destination collision.
        if let Ok(existing_dst) = self.lookup_in_dir_locked(ws_id, &snap, &ov, to_dirid, to_name) {
            let dst_is_dir = if is_overlay_id(existing_dst) {
                matches!(
                    ov.nodes.get(&existing_dst).map(|n| &n.kind),
                    Some(OvNodeKind::Dir(_))
                )
            } else {
                let local = Self::check_base_gen(&snap, existing_dst)?;
                matches!(
                    snap.tree.get(local).map(|n| &n.kind),
                    Some(BaseNodeKind::Dir { .. })
                )
            };
            if dst_is_dir && !self.is_dir_empty_locked(&snap, &ov, existing_dst)? {
                return Err(nfsstat3::NFS3ERR_NOTEMPTY);
            }
            self.detach_child_locked(&snap, &mut ov, to_dirid, to_name, now)?;
            if is_overlay_id(existing_dst) {
                ov.nodes.remove(&existing_dst);
            } else {
                ov.cow_base_files.remove(&(local_id_of(existing_dst) as u32));
            }
        }

        let moved_id = if is_overlay_id(src_id) {
            self.detach_child_locked(&snap, &mut ov, from_dirid, from_name, now)?;
            if let Some(node) = ov.nodes.get_mut(&src_id) {
                node.parent = to_dirid;
            }
            src_id
        } else {
            let local = Self::check_base_gen(&snap, src_id)?;
            let cloned_id = self.clone_base_subtree_to_overlay(
                ws_id,
                &snap,
                &mut ov,
                local,
                to_dirid,
                now,
            )?;
            self.detach_child_locked(&snap, &mut ov, from_dirid, from_name, now)?;
            ov.cow_base_files.remove(&local);
            cloned_id
        };

        self.attach_child_locked(&snap, &mut ov, to_dirid, to_name.to_string(), moved_id, now)?;
        Ok(())
    }

    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        let max_entries = max_entries.max(1);

        if dirid == ROOT_ID {
            let all = vec![
                DirEntry {
                    fileid: SYM_DIR_ID,
                    name: b"sym".as_slice().into(),
                    attr: self.make_fattr(
                        ftype3::NF3DIR,
                        0o755,
                        2,
                        4096,
                        1,
                        SYM_DIR_ID,
                        self.boot_time,
                        self.boot_time,
                    ),
                },
                DirEntry {
                    fileid: WS_DIR_ID,
                    name: b"ws".as_slice().into(),
                    attr: self.make_fattr(
                        ftype3::NF3DIR,
                        0o755,
                        2,
                        4096,
                        1,
                        WS_DIR_ID,
                        self.boot_time,
                        self.boot_time,
                    ),
                },
            ];
            return Ok(paginate_entries(all, start_after, max_entries));
        }

        if dirid == WS_DIR_ID || dirid == SYM_DIR_ID {
            let mut pairs: Vec<(String, u16)> = self
                .ws_by_name
                .read()
                .iter()
                .map(|(k, &v)| (k.clone(), v))
                .collect();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            let mut entries = Vec::with_capacity(pairs.len());
            for (name, ws_id) in pairs {
                let fid = if dirid == SYM_DIR_ID {
                    encode_sym_wrapper_id(ws_id)
                } else {
                    encode_base_id(ws_id, 0, 0)
                };
                entries.push(DirEntry {
                    fileid: fid,
                    name: name.as_bytes().into(),
                    attr: self.make_fattr(
                        ftype3::NF3DIR,
                        0o755,
                        2,
                        4096,
                        ws_id as u64,
                        fid,
                        self.boot_time,
                        self.boot_time,
                    ),
                });
            }
            return Ok(paginate_entries(entries, start_after, max_entries));
        }

        if is_sym_wrapper_id(dirid) {
            let ws_id = decode_ws_id(dirid);
            let ws = self.get_workspace(ws_id)?;
            let snap = ws.snap();
            let fid = encode_base_id(ws_id, 0, 0);
            let all = vec![DirEntry {
                fileid: fid,
                name: b"node_modules".as_slice().into(),
                attr: self.make_fattr(
                    ftype3::NF3DIR,
                    0o755,
                    2,
                    4096,
                    ws_id as u64,
                    fid,
                    snap.mount_time,
                    snap.mount_time,
                ),
            }];
            return Ok(paginate_entries(all, start_after, max_entries));
        }

        let ws_id = decode_ws_id(dirid);
        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();

        // Fast path: immutable base directory with no overlay delta.
        if !is_overlay_id(dirid) && !ws.has_overlay.load(Ordering::Acquire) {
            let local = Self::check_base_gen(&snap, dirid)?;
            let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let BaseNodeKind::Dir { children } = &base_node.kind else {
                return Err(nfsstat3::NFS3ERR_NOTDIR);
            };
            let start_idx = if start_after == 0 {
                0
            } else {
                let target_local = local_id_of(start_after) as u32;
                match children.iter().position(|(_, c)| *c == target_local) {
                    Some(pos) => pos + 1,
                    None => {
                        return Ok(ReadDirResult {
                            entries: Vec::new(),
                            end: true,
                        });
                    }
                }
            };

            let end_idx = (start_idx + max_entries).min(children.len());
            let mut entries = Vec::with_capacity(end_idx.saturating_sub(start_idx));
            for (cname, clocal) in &children[start_idx..end_idx] {
                if let Some(cnode) = snap.tree.get(*clocal) {
                    entries.push(DirEntry {
                        fileid: encode_base_id(ws_id, snap.tree_gen, *clocal),
                        name: cname.as_bytes().into(),
                        attr: self.attr_for_base_node(ws_id, &snap, *clocal, cnode, None),
                    });
                }
            }
            return Ok(ReadDirResult {
                entries,
                end: end_idx >= children.len(),
            });
        }

        let ov = ws.overlay.read();
        if is_overlay_id(dirid) {
            let node = ov.nodes.get(&dirid).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let OvNodeKind::Dir(d) = &node.kind else {
                return Err(nfsstat3::NFS3ERR_NOTDIR);
            };
            let mut all = Vec::with_capacity(d.children.len());
            for (cname, &cfid) in &d.children {
                if let Ok(attr) = self.getattr_in_ws_locked(ws_id, &snap, &ov, cfid) {
                    all.push(DirEntry {
                        fileid: cfid,
                        name: cname.as_bytes().into(),
                        attr,
                    });
                }
            }
            return Ok(paginate_entries(all, start_after, max_entries));
        }

        // Base dir with possible overlay delta.
        let local = Self::check_base_gen(&snap, dirid)?;
        let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        let BaseNodeKind::Dir { children } = &base_node.kind else {
            return Err(nfsstat3::NFS3ERR_NOTDIR);
        };

        let delta = ov.base_dir_deltas.get(&local);
        let mut merged: BTreeMap<&str, fileid3> = BTreeMap::new();
        for (cname, clocal) in children {
            if let Some(d) = delta
                && (d.deleted.contains(cname) || d.added.contains_key(cname))
            {
                continue;
            }
            merged.insert(cname.as_str(), encode_base_id(ws_id, snap.tree_gen, *clocal));
        }
        if let Some(d) = delta {
            for (cname, &cfid) in &d.added {
                merged.insert(cname.as_str(), cfid);
            }
        }

        let mut all = Vec::with_capacity(merged.len());
        for (cname, cfid) in merged {
            if let Ok(attr) = self.getattr_in_ws_locked(ws_id, &snap, &ov, cfid) {
                all.push(DirEntry {
                    fileid: cfid,
                    name: cname.as_bytes().into(),
                    attr,
                });
            }
        }
        Ok(paginate_entries(all, start_after, max_entries))
    }

    async fn symlink(
        &self,
        dirid: fileid3,
        linkname: &filename3,
        symlink: &nfspath3,
        _attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        if dirid == ROOT_ID || dirid == WS_DIR_ID {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let name = std::str::from_utf8(linkname.as_ref()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        let target = std::str::from_utf8(symlink.as_ref()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }

        let ws_id = decode_ws_id(dirid);
        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();
        ws.has_overlay.store(true, Ordering::Release);
        let mut ov = ws.overlay.write();
        let now = now_nfstime();

        if self
            .lookup_in_dir_locked(ws_id, &snap, &ov, dirid, name)
            .is_ok()
        {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }

        let new_id = ov.alloc_id(ws_id);
        let node = OvNode {
            parent: dirid,
            kind: OvNodeKind::Symlink(OvSymlink {
                target: target.to_string(),
                mtime: now,
                atime: now,
            }),
        };
        let fattr = self.attr_for_ov_node(ws_id, new_id, &node);
        ov.nodes.insert(new_id, node);
        self.attach_child_locked(&snap, &mut ov, dirid, name.to_string(), new_id, now)?;
        Ok((new_id, fattr))
    }

    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        if id == ROOT_ID || id == WS_DIR_ID || is_spotlight_id(id) {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        let ws_id = decode_ws_id(id);
        let ws = self.get_workspace(ws_id)?;
        let snap = ws.snap();

        if is_overlay_id(id) {
            let ov = ws.overlay.read();
            let node = ov.nodes.get(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let OvNodeKind::Symlink(s) = &node.kind else {
                return Err(nfsstat3::NFS3ERR_INVAL);
            };
            return Ok(s.target.as_bytes().into());
        }

        let local = Self::check_base_gen(&snap, id)?;
        let base_node = snap.tree.get(local).ok_or(nfsstat3::NFS3ERR_NOENT)?;
        let BaseNodeKind::Symlink { target } = &base_node.kind else {
            return Err(nfsstat3::NFS3ERR_INVAL);
        };
        Ok(target.as_bytes().into())
    }
}

/// Cheaply cloneable wrapper implementing `NFSFileSystem` around `Arc<NpmMountVfs>`.
#[derive(Clone)]
pub struct SharedNpmMountVfs(pub Arc<NpmMountVfs>);

#[async_trait]
impl NFSFileSystem for SharedNpmMountVfs {
    fn capabilities(&self) -> VFSCapabilities {
        self.0.capabilities()
    }
    fn root_dir(&self) -> fileid3 {
        self.0.root_dir()
    }
    async fn fsinfo(&self, root_fileid: fileid3) -> Result<nfs::fsinfo3, nfsstat3> {
        self.0.fsinfo(root_fileid).await
    }
    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        self.0.lookup(dirid, filename).await
    }
    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        self.0.getattr(id).await
    }
    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        self.0.setattr(id, setattr).await
    }
    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        self.0.read(id, offset, count).await
    }
    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        self.0.write(id, offset, data).await
    }
    async fn create(
        &self,
        dirid: fileid3,
        filename: &filename3,
        attr: sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        self.0.create(dirid, filename, attr).await
    }
    async fn create_exclusive(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> Result<fileid3, nfsstat3> {
        self.0.create_exclusive(dirid, filename).await
    }
    async fn mkdir(
        &self,
        dirid: fileid3,
        dirname: &filename3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        self.0.mkdir(dirid, dirname).await
    }
    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        self.0.remove(dirid, filename).await
    }
    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        self.0
            .rename(from_dirid, from_filename, to_dirid, to_filename)
            .await
    }
    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        self.0.readdir(dirid, start_after, max_entries).await
    }
    async fn symlink(
        &self,
        dirid: fileid3,
        linkname: &filename3,
        symlink: &nfspath3,
        attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        self.0.symlink(dirid, linkname, symlink, attr).await
    }
    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        self.0.readlink(id).await
    }
}

fn paginate_entries(
    all: Vec<DirEntry>,
    start_after: fileid3,
    max_entries: usize,
) -> ReadDirResult {
    let start_idx = if start_after == 0 {
        0
    } else {
        match all.iter().position(|e| e.fileid == start_after) {
            Some(pos) => pos + 1,
            None => {
                return ReadDirResult {
                    entries: Vec::new(),
                    end: true,
                };
            }
        }
    };
    let total = all.len();
    let end = start_idx + max_entries >= total;
    let entries: Vec<DirEntry> = all.into_iter().skip(start_idx).take(max_entries).collect();
    ReadDirResult { entries, end }
}
