//! Patched packages need pnpm's snapshot layout. Two snapshots can share
//! every file in the CAS but resolve a peer to different patched packages.
use super::*;
use sha2::{Digest, Sha256};

fn directory(snapshot: &str) -> String {
    // pnpm depPathToFilename, using the default Unix virtualStoreDirMaxLength.
    let escaped = snapshot.replace(['\\', '/', ':', '*', '?', '"', '<', '>', '|', '#'], "+");
    let name = escaped
        .strip_suffix(')')
        .unwrap_or(&escaped)
        .replace(")(", "_")
        .replace(['(', ')'], "_");
    if name.len() > 120 || name != name.to_lowercase() {
        let digest = hex::encode(Sha256::digest(name.as_bytes()));
        return format!(
            "{}_{}",
            name.chars().take(87).collect::<String>(),
            &digest[..32]
        );
    }
    name
}

// Git tarballs can be keyed by URL while patchedDependencies uses the
// version recorded in packages, e.g. @electron/node-gyp@10.2.0-electron.1.
fn patch_for<'a>(lock: &PnpmLockRaw, patches: &'a Patches, id: &str) -> Option<&'a Patch> {
    let (name, _) = id.rsplit_once('@')?;
    let version = lock.packages.get(id).and_then(|m| m.version.as_ref());
    version
        .and_then(|v| patches.get(&format!("{name}@{v}")))
        .or_else(|| patches.get(id))
        .or_else(|| patches.get(name))
}

fn store_snapshot(lock: &PnpmLockRaw, snapshot: &str, patches: &Patches) -> Result<String> {
    // Keep the original key for lockfile lookups. Refresh the on-disk name
    // independently, including patched peers nested inside other suffixes.
    let mut result = String::new();
    let mut rest = snapshot;
    while let Some((before, after)) = rest.split_once("(patch_hash=") {
        let id = before.rsplit('(').next().unwrap();
        let patch = patch_for(lock, patches, id)
            .with_context(|| format!("missing patchedDependencies entry for {id}"))?;
        let (_, tail) = after
            .split_once(')')
            .context("unterminated pnpm patch hash")?;
        result.push_str(before);
        result.push_str(&format!("(patch_hash={})", patch.hash));
        rest = tail;
    }
    result.push_str(rest);
    Ok(result)
}

pub(super) fn resolve(
    lock: &PnpmLockRaw,
    npmrc: &NpmrcConfig,
    patches: &Patches,
    roots: Vec<(String, String, bool)>,
    mut links: BTreeMap<String, String>,
) -> Result<(Vec<ResolvedPackage>, Vec<WorkspaceLink>)> {
    for selector in lock.patched_dependencies.keys() {
        if !patches.contains_key(selector) {
            bail!("missing patchedDependencies entry for {selector}");
        }
    }

    let mut packages = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    for (alias, spec, optional) in roots {
        queue.push_back((String::new(), alias, spec, optional));
    }
    while let Some((parent, alias, spec, optional)) = queue.pop_front() {
        let Some((name, version, id, snapshot)) = parse_pnpm_pkg_ref(&alias, &spec) else {
            continue;
        };
        let find = |key: &str| {
            lock.packages
                .get(key)
                .or_else(|| lock.packages.get(&format!("/{key}")))
        };
        let meta = find(&snapshot).or_else(|| find(&id));
        if let Some(m) = meta
            && !matches_host_platform(&m.os, &m.cpu)
        {
            continue;
        }
        let patch = patch_for(lock, patches, &id);
        let version = meta.and_then(|m| m.version.clone()).unwrap_or(version);
        let mut store_key = store_snapshot(lock, &snapshot, patches)?;
        if let Some(p) = patch
            && !snapshot[id.len()..].starts_with("(patch_hash=")
        {
            store_key.insert_str(id.len(), &format!("(patch_hash={})", p.hash));
        }
        let modules = format!(".pnpm/{}/node_modules", directory(&store_key));
        let install_path = format!("{modules}/{name}");
        let target = format!("node_modules/{install_path}");
        // Preserve the existing root-first hoisting across workspace importers.
        links.entry(alias.clone()).or_insert_with(|| target.clone());
        if !parent.is_empty() && format!("{parent}/{alias}") != install_path {
            links.insert(format!("{parent}/{alias}"), target);
        }
        if !visited.insert(snapshot.clone()) {
            continue;
        }

        let deps = lock
            .snapshots
            .get(&snapshot)
            .or_else(|| lock.snapshots.get(&id))
            .map(|s| (&s.dependencies, &s.optional_dependencies))
            .or_else(|| meta.map(|m| (&m.dependencies, &m.optional_dependencies)));
        if let Some((required, optional_deps)) = deps {
            for (map, is_optional) in [(required, false), (optional_deps, true)] {
                for (child, reference) in map {
                    queue.push_back((
                        modules.clone(),
                        child.clone(),
                        reference.clone(),
                        is_optional,
                    ));
                }
            }
        }
        let tarball_url = meta
            .and_then(|m| m.resolution.tarball.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                default_tarball_url(npmrc.registry_for_package(&name), &name, &version)
            });
        packages.push(ResolvedPackage {
            install_path,
            name,
            version,
            tarball_url,
            integrity: meta.and_then(|m| m.resolution.integrity.clone()),
            bin: BTreeMap::new(),
            has_bin: meta.is_some_and(|m| m.has_bin),
            optional,
            bundled: false,
            patch: patch.cloned(),
        });
    }
    let links = links
        .into_iter()
        .map(|(install_path, target_rel_project)| WorkspaceLink {
            install_path,
            target_rel_project,
        })
        .collect();
    Ok((packages, links))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pnpm_12_shortens_long_patched_peer_paths() {
        let snapshot = concat!(
            "vite@8.3.7(patch_hash=bfc40ef9251e52c4393a09000c2afaf498f68518f08e895589afc4b736462494)",
            "(@types/node@24.12.2)(esbuild@0.28.1)(jiti@2.7.0)(terser@5.51.4)(tsx@4.21.0)(yaml@2.8.3)"
        );
        assert_eq!(
            directory(snapshot),
            "vite@8.3.7_patch_hash=bfc40ef9251e52c4393a09000c2afaf498f68518f08e895589afc4b736462494__e6f4e36d84e81ce0f2cb3bc4ee650e19"
        );
    }
}
