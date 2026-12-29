use crate::tree::{BaseNode, BaseNodeKind, PackageTree};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubpackageLink {
    /// Relative path inside the worktree, e.g. `packages/validators/node_modules`.
    pub link_rel: String,
    /// Relative symlink target into the mounted root `node_modules/.nm-sub/<encoded>`,
    /// e.g. `../../node_modules/.nm-sub/packages__validators`.
    pub target: String,
}

/// Virtual subpackage symlink plan: instead of copying/cloning thousands of files into
/// workspace subpackage `node_modules/` dirs, each subpackage gets ONE symlink pointing into
/// `<worktree>/node_modules/.nm-sub/<encoded>` served out of the worktree's own NFSv3 mount.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubpackagePlan {
    pub links: Vec<SubpackageLink>,
}

impl SubpackagePlan {
    /// Materialize 1 symlink per workspace subpackage (e.g. 64 symlinks in <1ms total!).
    pub fn materialize_into(&self, worktree_dir: &Path) -> Result<usize> {
        let mut created = 0usize;
        for item in &self.links {
            let dst = worktree_dir.join(&item.link_rel);
            let Some(parent) = dst.parent() else {
                continue;
            };
            if !parent.is_dir() {
                continue;
            }
            if let Ok(meta) = fs::symlink_metadata(&dst) {
                if meta.file_type().is_symlink() {
                    let _ = fs::remove_file(&dst);
                } else if meta.is_dir() {
                    let _ = fs::remove_dir_all(&dst);
                }
            }
            if symlink(&item.target, &dst).is_ok() {
                created += 1;
            }
        }
        Ok(created)
    }

    pub fn cleanup_from(&self, worktree_dir: &Path) {
        for item in &self.links {
            let dst = worktree_dir.join(&item.link_rel);
            if let Ok(meta) = fs::symlink_metadata(&dst) {
                if meta.file_type().is_symlink() {
                    let _ = fs::remove_file(&dst);
                } else if meta.is_dir() {
                    let _ = fs::remove_dir_all(&dst);
                }
            }
        }
    }
}

/// Auto-detect the primary git repository checkout from a git worktree's `.git` file.
pub fn detect_primary_mirror_repo(worktree_dir: &Path) -> Option<PathBuf> {
    let dot_git = worktree_dir.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let content = fs::read_to_string(&dot_git).ok()?;
    let gitdir_line = content.lines().find_map(|l| l.strip_prefix("gitdir:"))?;
    let gitdir = PathBuf::from(gitdir_line.trim());
    let gitdir = if gitdir.is_absolute() {
        gitdir
    } else {
        worktree_dir.join(gitdir)
    };
    let gitdir = gitdir.canonicalize().ok()?;
    let worktrees_dir = gitdir.parent()?;
    if worktrees_dir.file_name()?.to_str()? != "worktrees" {
        return None;
    }
    let dot_git_dir = worktrees_dir.parent()?;
    if dot_git_dir.file_name()?.to_str()? != ".git" {
        return None;
    }
    let main_repo = dot_git_dir.parent()?.to_path_buf();
    if main_repo.join("node_modules").is_dir() {
        Some(main_repo)
    } else {
        None
    }
}

struct ScannedEntry {
    name: String,
    kind: ScannedKind,
}

enum ScannedKind {
    Dir(Vec<ScannedEntry>),
    /// `rel_path` is relative to `golden_repo` (so root files are `node_modules/...`
    /// and subpackage `.bin` shims are `packages/foo/node_modules/.bin/...`).
    File { rel_path: String, size: u64, mode: u32 },
    Symlink { target: String },
}

fn scan_dir_recursive(abs_dir: &Path, rel_from_repo: &str, skip_root_caches: bool) -> Vec<ScannedEntry> {
    let Ok(rd) = fs::read_dir(abs_dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for ent in rd.flatten() {
        let fname = ent.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if skip_root_caches
            && matches!(
                name,
                ".vite" | ".vite-temp" | ".vitest-cache" | ".cache" | ".pnpm-task-run-state-v1"
            )
        {
            continue;
        }
        let path = ent.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        let rel = format!("{rel_from_repo}/{name}");

        if ft.is_symlink() {
            if let Ok(target) = fs::read_link(&path) {
                entries.push(ScannedEntry {
                    name: name.to_string(),
                    kind: ScannedKind::Symlink {
                        target: target.to_string_lossy().to_string(),
                    },
                });
            }
        } else if ft.is_dir() {
            let children = scan_dir_recursive(&path, &rel, false);
            entries.push(ScannedEntry {
                name: name.to_string(),
                kind: ScannedKind::Dir(children),
            });
        } else if ft.is_file() {
            let raw_mode = meta.mode() & 0o777;
            let mode = if (raw_mode & 0o111) != 0 { 0o755 } else { 0o644 };
            entries.push(ScannedEntry {
                name: name.to_string(),
                kind: ScannedKind::File {
                    rel_path: rel,
                    size: meta.len(),
                    mode,
                },
            });
        }
    }
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Normalize a relative path `(base_dir_from_repo, raw_rel_target)` to a repo-relative path.
fn resolve_repo_rel_target(base_dir_from_repo: &str, raw_target: &str) -> Option<String> {
    if raw_target.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = base_dir_from_repo
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    for seg in raw_target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// Rewrite a symlink originally living at `<subpkg>/node_modules/<inner_parent>/<name>`
/// so it resolves identically when served from `node_modules/.nm-sub/<encoded>/<inner_parent>/<name>`.
fn rewrite_subpkg_symlink(
    orig_parent_from_repo: &str,
    inner_parent_depth: usize,
    raw_target: &str,
) -> String {
    let Some(target_from_repo) = resolve_repo_rel_target(orig_parent_from_repo, raw_target) else {
        return raw_target.to_string();
    };
    if let Some(rest_in_nm) = target_from_repo.strip_prefix("node_modules/") {
        // From `node_modules/.nm-sub/<encoded>/<inner_parent>` up to `node_modules/` = 2 + inner_parent_depth hops.
        format!("{}{}", "../".repeat(2 + inner_parent_depth), rest_in_nm)
    } else {
        // From `node_modules/.nm-sub/<encoded>/<inner_parent>` up to `<repo_root>` = 3 + inner_parent_depth hops.
        format!("{}{}", "../".repeat(3 + inner_parent_depth), target_from_repo)
    }
}

fn scan_subpkg_dir_for_virtual(
    abs_dir: &Path,
    orig_dir_from_repo: &str,
    inner_depth: usize,
) -> Vec<ScannedEntry> {
    let Ok(rd) = fs::read_dir(abs_dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for ent in rd.flatten() {
        let fname = ent.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        let path = ent.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        let child_from_repo = format!("{orig_dir_from_repo}/{name}");

        if ft.is_symlink() {
            if let Ok(target) = fs::read_link(&path) {
                let rewritten = rewrite_subpkg_symlink(
                    orig_dir_from_repo,
                    inner_depth,
                    &target.to_string_lossy(),
                );
                entries.push(ScannedEntry {
                    name: name.to_string(),
                    kind: ScannedKind::Symlink { target: rewritten },
                });
            }
        } else if ft.is_dir() {
            let children = scan_subpkg_dir_for_virtual(&path, &child_from_repo, inner_depth + 1);
            entries.push(ScannedEntry {
                name: name.to_string(),
                kind: ScannedKind::Dir(children),
            });
        } else if ft.is_file() {
            let raw_mode = meta.mode() & 0o777;
            let mode = if (raw_mode & 0o111) != 0 { 0o755 } else { 0o644 };
            entries.push(ScannedEntry {
                name: name.to_string(),
                kind: ScannedKind::File {
                    rel_path: child_from_repo,
                    size: meta.len(),
                    mode,
                },
            });
        }
    }
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Scan `<golden_repo>/node_modules` AND all workspace subpackage `node_modules/` in parallel
/// into a single shared `Arc<PackageTree>` (exposing subpackages at `node_modules/.nm-sub/<encoded>`).
/// Each worktree only needs 1 NFS mount + 1 symlink per workspace subpackage!
pub fn scan_golden_repo(
    golden_repo: &Path,
    lockfile_hash: String,
) -> Result<(Arc<PackageTree>, Arc<SubpackagePlan>)> {
    let golden_canon = golden_repo
        .canonicalize()
        .with_context(|| format!("golden repo not found: {}", golden_repo.display()))?;
    let nm_root = golden_canon.join("node_modules");
    if !nm_root.is_dir() {
        anyhow::bail!("golden node_modules not found in {}", golden_canon.display());
    }

    let top_entries: Vec<(String, PathBuf)> = fs::read_dir(&nm_root)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if matches!(
                name.as_str(),
                ".vite" | ".vite-temp" | ".vitest-cache" | ".cache" | ".pnpm-task-run-state-v1" | ".nm-sub"
            ) {
                return None;
            }
            Some((name, e.path()))
        })
        .collect();

    let n_threads = std::thread::available_parallelism()
        .map(|n| n.get().min(12))
        .unwrap_or(8);

    let mut regular_top = Vec::new();
    let mut pnpm_dir_path: Option<PathBuf> = None;
    for (name, path) in top_entries {
        if name == ".pnpm" && path.is_dir() {
            pnpm_dir_path = Some(path);
        } else {
            regular_top.push((name, path));
        }
    }

    let mut root_scanned: Vec<ScannedEntry> = Vec::new();

    // Scan `.pnpm/*` in parallel across cores.
    if let Some(pnpm_dir) = pnpm_dir_path {
        let pnpm_items: Vec<(String, PathBuf)> = fs::read_dir(&pnpm_dir)?
            .flatten()
            .filter_map(|e| Some((e.file_name().to_str()?.to_string(), e.path())))
            .collect();

        let chunk_size = (pnpm_items.len() / n_threads).max(16);
        let pnpm_scanned: Vec<ScannedEntry> = std::thread::scope(|s| {
            let handles: Vec<_> = pnpm_items
                .chunks(chunk_size)
                .map(|chunk| {
                    s.spawn(move || {
                        let mut out = Vec::with_capacity(chunk.len());
                        for (name, path) in chunk {
                            let Ok(meta) = fs::symlink_metadata(path) else {
                                continue;
                            };
                            let ft = meta.file_type();
                            let rel = format!("node_modules/.pnpm/{name}");
                            if ft.is_symlink() {
                                if let Ok(target) = fs::read_link(path) {
                                    out.push(ScannedEntry {
                                        name: name.clone(),
                                        kind: ScannedKind::Symlink {
                                            target: target.to_string_lossy().to_string(),
                                        },
                                    });
                                }
                            } else if ft.is_dir() {
                                let children = scan_dir_recursive(path, &rel, false);
                                out.push(ScannedEntry {
                                    name: name.clone(),
                                    kind: ScannedKind::Dir(children),
                                });
                            } else if ft.is_file() {
                                let raw_mode = meta.mode() & 0o777;
                                let mode = if (raw_mode & 0o111) != 0 { 0o755 } else { 0o644 };
                                out.push(ScannedEntry {
                                    name: name.clone(),
                                    kind: ScannedKind::File {
                                        rel_path: rel,
                                        size: meta.len(),
                                        mode,
                                    },
                                });
                            }
                        }
                        out
                    })
                })
                .collect();

            let mut all = Vec::with_capacity(pnpm_items.len());
            for h in handles {
                all.extend(h.join().unwrap_or_default());
            }
            all.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            all
        });

        root_scanned.push(ScannedEntry {
            name: ".pnpm".to_string(),
            kind: ScannedKind::Dir(pnpm_scanned),
        });
    }

    // Scan remaining top-level entries of `node_modules` in parallel.
    if !regular_top.is_empty() {
        let chunk_size = (regular_top.len() / n_threads).max(4);
        let top_scanned: Vec<ScannedEntry> = std::thread::scope(|s| {
            let handles: Vec<_> = regular_top
                .chunks(chunk_size)
                .map(|chunk| {
                    s.spawn(move || {
                        let mut out = Vec::with_capacity(chunk.len());
                        for (name, path) in chunk {
                            let Ok(meta) = fs::symlink_metadata(path) else {
                                continue;
                            };
                            let ft = meta.file_type();
                            let rel = format!("node_modules/{name}");
                            if ft.is_symlink() {
                                if let Ok(target) = fs::read_link(path) {
                                    out.push(ScannedEntry {
                                        name: name.clone(),
                                        kind: ScannedKind::Symlink {
                                            target: target.to_string_lossy().to_string(),
                                        },
                                    });
                                }
                            } else if ft.is_dir() {
                                let children = scan_dir_recursive(path, &rel, false);
                                out.push(ScannedEntry {
                                    name: name.clone(),
                                    kind: ScannedKind::Dir(children),
                                });
                            } else if ft.is_file() {
                                let raw_mode = meta.mode() & 0o777;
                                let mode = if (raw_mode & 0o111) != 0 { 0o755 } else { 0o644 };
                                out.push(ScannedEntry {
                                    name: name.clone(),
                                    kind: ScannedKind::File {
                                        rel_path: rel,
                                        size: meta.len(),
                                        mode,
                                    },
                                });
                            }
                        }
                        out
                    })
                })
                .collect();
            let mut all = Vec::new();
            for h in handles {
                all.extend(h.join().unwrap_or_default());
            }
            all
        });
        root_scanned.extend(top_scanned);
    }

    // Scan workspace subpackage `node_modules` into virtual `.nm-sub/<encoded>` entries!
    let (sub_virtual_entries, subpkg_plan) = build_virtual_subpackages(&golden_canon);
    if !sub_virtual_entries.is_empty() {
        root_scanned.push(ScannedEntry {
            name: ".nm-sub".to_string(),
            kind: ScannedKind::Dir(sub_virtual_entries),
        });
    }

    root_scanned.sort_unstable_by(|a, b| a.name.cmp(&b.name));

    let mut nodes: Vec<BaseNode> = vec![BaseNode {
        parent: 0,
        kind: BaseNodeKind::Dir {
            children: Vec::new(),
        },
    }];
    let mut mirror_paths: Vec<String> = Vec::new();
    let mut file_count = 0usize;
    let mut symlink_count = 0usize;
    let mut bin_count = 0usize;
    let mut package_count = 0usize;

    #[allow(clippy::too_many_arguments)]
    fn flatten(
        parent_id: u32,
        entries: Vec<ScannedEntry>,
        is_bin_dir: bool,
        is_pnpm_dir: bool,
        nodes: &mut Vec<BaseNode>,
        mirror_paths: &mut Vec<String>,
        file_count: &mut usize,
        symlink_count: &mut usize,
        bin_count: &mut usize,
        package_count: &mut usize,
    ) -> Vec<(String, u32)> {
        let mut children = Vec::with_capacity(entries.len());
        for ent in entries {
            if is_bin_dir {
                *bin_count += 1;
            }
            if is_pnpm_dir && ent.name != "node_modules" {
                *package_count += 1;
            }
            let id = nodes.len() as u32;
            match ent.kind {
                ScannedKind::Dir(sub) => {
                    let sub_is_bin = ent.name == ".bin";
                    let sub_is_pnpm = parent_id == 0 && ent.name == ".pnpm";
                    nodes.push(BaseNode {
                        parent: parent_id,
                        kind: BaseNodeKind::Dir {
                            children: Vec::new(),
                        },
                    });
                    let sub_children = flatten(
                        id,
                        sub,
                        sub_is_bin,
                        sub_is_pnpm,
                        nodes,
                        mirror_paths,
                        file_count,
                        symlink_count,
                        bin_count,
                        package_count,
                    );
                    nodes[id as usize].kind = BaseNodeKind::Dir {
                        children: sub_children,
                    };
                }
                ScannedKind::File {
                    rel_path,
                    size,
                    mode,
                } => {
                    let path_idx = mirror_paths.len() as u32;
                    mirror_paths.push(rel_path);
                    nodes.push(BaseNode {
                        parent: parent_id,
                        kind: BaseNodeKind::MirrorFile {
                            path_idx,
                            size,
                            mode,
                        },
                    });
                    *file_count += 1;
                }
                ScannedKind::Symlink { target } => {
                    nodes.push(BaseNode {
                        parent: parent_id,
                        kind: BaseNodeKind::Symlink { target },
                    });
                    *symlink_count += 1;
                }
            }
            children.push((ent.name, id));
        }
        children
    }

    let root_children = flatten(
        0,
        root_scanned,
        false,
        false,
        &mut nodes,
        &mut mirror_paths,
        &mut file_count,
        &mut symlink_count,
        &mut bin_count,
        &mut package_count,
    );
    if package_count == 0 {
        package_count = root_children.len();
    }
    nodes[0].kind = BaseNodeKind::Dir {
        children: root_children,
    };

    let tree = Arc::new(PackageTree {
        lockfile_hash,
        nodes,
        mirror_root: Some(golden_canon),
        mirror_paths,
        package_count,
        file_count,
        symlink_count,
        bin_count,
    });

    Ok((tree, Arc::new(subpkg_plan)))
}

fn read_pnpm_importer_paths(golden_repo: &Path) -> Option<Vec<String>> {
    let raw = fs::read_to_string(golden_repo.join("pnpm-lock.yaml")).ok()?;
    let mut importers = Vec::new();
    let mut in_importers = false;
    for line in raw.lines() {
        if line == "importers:" {
            in_importers = true;
            continue;
        }
        if !in_importers {
            continue;
        }
        if !line.is_empty() && !line.starts_with(' ') && !line.starts_with('\t') {
            break;
        }
        if let Some(rest) = line.strip_prefix("  ")
            && !rest.starts_with(' ')
            && let Some(key) = rest.strip_suffix(':')
        {
            let clean = key.trim().trim_matches('\'').trim_matches('"');
            if !clean.is_empty() && clean != "." {
                importers.push(clean.to_string());
            }
        }
    }
    if importers.is_empty() {
        None
    } else {
        Some(importers)
    }
}

fn discover_subpackage_dirs(golden_repo: &Path) -> Vec<String> {
    if let Some(importers) = read_pnpm_importer_paths(golden_repo) {
        let mut out: Vec<String> = importers
            .into_iter()
            .filter(|imp| {
                let nm = golden_repo.join(imp).join("node_modules");
                nm.is_dir() && !nm.join(".pnpm").exists()
            })
            .collect();
        out.sort();
        return out;
    }

    let mut found = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();
    let mut stack = vec![(golden_repo.to_path_buf(), String::new(), 0usize)];
    while let Some((dir, rel, depth)) = stack.pop() {
        if depth > 4 {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let fname = ent.file_name();
            let Some(name) = fname.to_str() else {
                continue;
            };
            if name.starts_with('.')
                || matches!(
                    name,
                    "dist" | "build" | "target" | "out" | "coverage" | "tmp" | "work"
                )
            {
                continue;
            }
            let path = ent.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_dir() {
                continue;
            }
            let child_rel = if rel.is_empty() {
                name.to_string()
            } else {
                format!("{rel}/{name}")
            };

            if name == "node_modules" {
                if depth == 0 || path.join(".pnpm").exists() {
                    continue;
                }
                if dir.join("package.json").is_file() && seen.insert(rel.clone(), ()).is_none() {
                    found.push(rel.clone());
                }
                continue;
            }
            if path.join(".git").exists() {
                continue;
            }
            stack.push((path, child_rel, depth + 1));
        }
    }
    found.sort();
    found
}

fn build_virtual_subpackages(golden_repo: &Path) -> (Vec<ScannedEntry>, SubpackagePlan) {
    let subpkgs = discover_subpackage_dirs(golden_repo);
    if subpkgs.is_empty() {
        return (Vec::new(), SubpackagePlan::default());
    }

    let mut virtual_dirs = Vec::with_capacity(subpkgs.len());
    let mut links = Vec::with_capacity(subpkgs.len());

    for subpkg_rel in subpkgs {
        let encoded = subpkg_rel.replace('/', "__");
        let nm_rel = format!("{subpkg_rel}/node_modules");
        let nm_abs = golden_repo.join(&nm_rel);
        let children = scan_subpkg_dir_for_virtual(&nm_abs, &nm_rel, 0);
        virtual_dirs.push(ScannedEntry {
            name: encoded.clone(),
            kind: ScannedKind::Dir(children),
        });

        let depth = subpkg_rel.split('/').filter(|s| !s.is_empty()).count();
        let target = format!("{}node_modules/.nm-sub/{encoded}", "../".repeat(depth));
        links.push(SubpackageLink {
            link_rel: nm_rel,
            target,
        });
    }

    virtual_dirs.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    (virtual_dirs, SubpackagePlan { links })
}
