use crate::cas::PackageManifest;
use crate::lockfile::{ResolvedPackage, WorkspaceLink};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum BaseNodeKind {
    Dir {
        /// Sorted by entry name for O(log N) binary search lookup and deterministic readdir.
        children: Vec<(String, u32)>,
    },
    File {
        offset: u64,
        size: u64,
        mode: u32,
    },
    /// Directly backed by a file inside a golden mirror `node_modules` directory (zero extra disk).
    MirrorFile {
        path_idx: u32,
        size: u64,
        mode: u32,
    },
    Symlink {
        target: String,
    },
}

#[derive(Debug, Clone)]
pub struct BaseNode {
    pub parent: u32,
    pub kind: BaseNodeKind,
}

/// Immutable flat-array representation of an entire `node_modules/` tree.
///
/// Shared via `Arc<PackageTree>` across all worktrees that have the same lockfile hash:
/// 50 worktrees consume 1x memory, and lookups/getattrs are O(1) array indexes.
#[derive(Debug)]
pub struct PackageTree {
    pub lockfile_hash: String,
    pub nodes: Vec<BaseNode>,
    /// Set when backed by a golden repo's `node_modules` instead of `store.pack`.
    pub mirror_root: Option<PathBuf>,
    /// Relative paths under `mirror_root` indexed by `MirrorFile::path_idx`.
    pub mirror_paths: Vec<String>,
    pub package_count: usize,
    pub file_count: usize,
    pub symlink_count: usize,
    pub bin_count: usize,
}

impl PackageTree {
    pub fn build(
        lockfile_hash: String,
        packages: &[ResolvedPackage],
        manifests: &HashMap<String, Arc<PackageManifest>>,
    ) -> Arc<Self> {
        Self::build_with_links(lockfile_hash, packages, &[], manifests)
    }

    pub fn build_with_links(
        lockfile_hash: String,
        packages: &[ResolvedPackage],
        workspace_links: &[WorkspaceLink],
        manifests: &HashMap<String, Arc<PackageManifest>>,
    ) -> Arc<Self> {
        let mut builder = TreeBuilder::new();
        let mut package_count = 0usize;
        let mut file_count = 0usize;
        let mut symlink_count = 0usize;
        let mut bin_count = 0usize;

        for pkg in packages {
            let Some(manifest) = manifests.get(&pkg.cache_key()) else {
                continue;
            };
            package_count += 1;

            let pkg_root_id = builder.ensure_dir_path(&pkg.install_path);

            // Collect normalized bin target paths so we force `0o755` executable mode on them.
            let mut bin_targets: Vec<(&str, &str)> = Vec::new();
            for (cmd, rel_target) in &manifest.bins {
                let clean = rel_target.trim_start_matches("./");
                if !clean.is_empty() {
                    bin_targets.push((cmd.as_str(), clean));
                }
            }

            for f in &manifest.files {
                let is_bin_target = bin_targets.iter().any(|(_, t)| *t == f.path);
                let mode = if is_bin_target { 0o755 } else { f.mode };
                builder.insert_file(pkg_root_id, &f.path, f.offset, f.len, mode);
                file_count += 1;
            }

            for s in &manifest.symlinks {
                builder.insert_symlink(pkg_root_id, &s.path, &s.target);
                symlink_count += 1;
            }

            // Synthesize `.bin/<cmd>` symlinks in the enclosing `node_modules/.bin/`.
            if !bin_targets.is_empty() {
                let (bin_dir_path, pkg_rel_from_nm) = match pkg.install_path.rsplit_once("/node_modules/") {
                    Some((prefix, tail)) => (format!("{prefix}/node_modules/.bin"), tail),
                    None => (".bin".to_string(), pkg.install_path.as_str()),
                };
                let bin_dir_id = builder.ensure_dir_path(&bin_dir_path);

                for (cmd, rel_target) in bin_targets {
                    // Relative symlink target from `.bin/<cmd>` is `../<pkg>/<rel_target>`.
                    let link_target = format!("../{pkg_rel_from_nm}/{rel_target}");
                    // Don't overwrite an already-placed top-level bin shim.
                    if builder.insert_symlink_if_absent(bin_dir_id, cmd, &link_target) {
                        bin_count += 1;
                        symlink_count += 1;
                    }
                }
            }
        }

        // Synthesize monorepo/workspace symlinks pointing back into each worktree's live source tree.
        // e.g. `node_modules/@acme/shared` -> `../../packages/shared`
        for link in workspace_links {
            let depth = 1 + link.install_path.matches('/').count();
            let target = format!(
                "{}{}",
                "../".repeat(depth),
                link.target_rel_project.trim_start_matches("./")
            );
            builder.insert_symlink(0, &link.install_path, &target);
            symlink_count += 1;
        }

        let nodes = builder.finish();
        Arc::new(Self {
            lockfile_hash,
            nodes,
            mirror_root: None,
            mirror_paths: Vec::new(),
            package_count,
            file_count,
            symlink_count,
            bin_count,
        })
    }

    #[inline]
    pub fn get(&self, local_id: u32) -> Option<&BaseNode> {
        self.nodes.get(local_id as usize)
    }

    #[inline]
    pub fn lookup_child(&self, dir_local_id: u32, name: &str) -> Option<u32> {
        let node = self.nodes.get(dir_local_id as usize)?;
        let BaseNodeKind::Dir { children } = &node.kind else {
            return None;
        };
        children
            .binary_search_by(|(k, _)| k.as_str().cmp(name))
            .ok()
            .map(|idx| children[idx].1)
    }
}

enum BuildNodeKind {
    Dir(HashMap<String, u32>),
    File { offset: u64, size: u64, mode: u32 },
    Symlink(String),
}

struct BuildNode {
    parent: u32,
    kind: BuildNodeKind,
}

struct TreeBuilder {
    nodes: Vec<BuildNode>,
}

impl TreeBuilder {
    fn new() -> Self {
        Self {
            nodes: vec![BuildNode {
                parent: 0,
                kind: BuildNodeKind::Dir(HashMap::new()),
            }],
        }
    }

    fn ensure_dir_child(&mut self, parent: u32, name: &str) -> u32 {
        if let BuildNodeKind::Dir(map) = &self.nodes[parent as usize].kind
            && let Some(&existing) = map.get(name)
            && matches!(self.nodes[existing as usize].kind, BuildNodeKind::Dir(_))
        {
            return existing;
        }
        let id = self.nodes.len() as u32;
        self.nodes.push(BuildNode {
            parent,
            kind: BuildNodeKind::Dir(HashMap::new()),
        });
        if let BuildNodeKind::Dir(map) = &mut self.nodes[parent as usize].kind {
            map.insert(name.to_string(), id);
        }
        id
    }

    fn ensure_dir_path(&mut self, rel_path: &str) -> u32 {
        let mut cur = 0u32;
        for seg in rel_path.split('/').filter(|s| !s.is_empty()) {
            cur = self.ensure_dir_child(cur, seg);
        }
        cur
    }

    fn split_parent_and_name(rel_path: &str) -> Option<(&str, &str)> {
        let trimmed = rel_path.trim_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        match trimmed.rsplit_once('/') {
            Some((dir, file)) => Some((dir, file)),
            None => Some(("", trimmed)),
        }
    }

    fn ensure_subdir_from(&mut self, base: u32, rel_dir: &str) -> u32 {
        let mut cur = base;
        for seg in rel_dir.split('/').filter(|s| !s.is_empty()) {
            cur = self.ensure_dir_child(cur, seg);
        }
        cur
    }

    fn insert_file(&mut self, base: u32, rel_path: &str, offset: u64, size: u64, mode: u32) {
        let Some((dir_part, file_name)) = Self::split_parent_and_name(rel_path) else {
            return;
        };
        let parent = self.ensure_subdir_from(base, dir_part);
        let id = self.nodes.len() as u32;
        self.nodes.push(BuildNode {
            parent,
            kind: BuildNodeKind::File { offset, size, mode },
        });
        if let BuildNodeKind::Dir(map) = &mut self.nodes[parent as usize].kind {
            map.insert(file_name.to_string(), id);
        }
    }

    fn insert_symlink(&mut self, base: u32, rel_path: &str, target: &str) {
        let Some((dir_part, file_name)) = Self::split_parent_and_name(rel_path) else {
            return;
        };
        let parent = self.ensure_subdir_from(base, dir_part);
        let id = self.nodes.len() as u32;
        self.nodes.push(BuildNode {
            parent,
            kind: BuildNodeKind::Symlink(target.to_string()),
        });
        if let BuildNodeKind::Dir(map) = &mut self.nodes[parent as usize].kind {
            map.insert(file_name.to_string(), id);
        }
    }

    fn insert_symlink_if_absent(&mut self, parent: u32, name: &str, target: &str) -> bool {
        if let BuildNodeKind::Dir(map) = &self.nodes[parent as usize].kind
            && map.contains_key(name)
        {
            return false;
        }
        let id = self.nodes.len() as u32;
        self.nodes.push(BuildNode {
            parent,
            kind: BuildNodeKind::Symlink(target.to_string()),
        });
        if let BuildNodeKind::Dir(map) = &mut self.nodes[parent as usize].kind {
            map.insert(name.to_string(), id);
        }
        true
    }

    fn finish(self) -> Vec<BaseNode> {
        self.nodes
            .into_iter()
            .map(|n| {
                let kind = match n.kind {
                    BuildNodeKind::Dir(map) => {
                        let mut children: Vec<(String, u32)> = map.into_iter().collect();
                        children.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                        BaseNodeKind::Dir { children }
                    }
                    BuildNodeKind::File { offset, size, mode } => {
                        BaseNodeKind::File { offset, size, mode }
                    }
                    BuildNodeKind::Symlink(target) => BaseNodeKind::Symlink { target },
                };
                BaseNode {
                    parent: n.parent,
                    kind,
                }
            })
            .collect()
    }
}
