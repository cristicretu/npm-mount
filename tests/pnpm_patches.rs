use npm_mount::cas::{CasStore, PackageManifest};
use npm_mount::lockfile::{ParsedLockfile, parse_lockfile_in_dir};
use npm_mount::tree::{BaseNodeKind, PackageTree};
use sha2::{Digest, Sha256};
use std::fs;
use std::sync::Arc;
use tempfile::TempDir;

const LOCK: &str = r#"
lockfileVersion: '9.0'
patchedDependencies:
  '@demo/lib@1.0.0': old
importers:
  .:
    dependencies:
      consumer: 2.0.0(@demo/lib@1.0.0(patch_hash=old))
      '@demo/lib': 1.0.0(patch_hash=old)
      other: '@demo/lib@2.0.0'
packages:
  '@demo/lib@1.0.0': {}
  '@demo/lib@2.0.0': {}
  consumer@2.0.0: {}
snapshots:
  consumer@2.0.0(@demo/lib@1.0.0(patch_hash=old)):
    dependencies:
      '@demo/lib': 1.0.0(patch_hash=old)
  '@demo/lib@1.0.0(patch_hash=old)': {}
  '@demo/lib@2.0.0': {}
"#;

const DIFF: &str = "diff --git a/index.js b/index.js
--- a/index.js
+++ b/index.js
@@ -1 +1 @@
-original
+patched
diff --git a/obsolete b/obsolete
deleted file mode 100644
--- a/obsolete
+++ /dev/null
@@ -1 +0,0 @@
-unused
diff --git a/lib/new.js b/lib/new.js
new file mode 100644
--- /dev/null
+++ b/lib/new.js
@@ -0,0 +1 @@
+added
";

fn project(diff: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("pnpm-lock.yaml"), LOCK).unwrap();
    fs::write(
        dir.path().join("pnpm-workspace.yaml"),
        "patchedDependencies:\n  '@demo/lib@1.0.0': fix.patch\n",
    )
    .unwrap();
    fs::write(dir.path().join("fix.patch"), diff).unwrap();
    dir
}

fn parse(project: &TempDir) -> ParsedLockfile {
    parse_lockfile_in_dir(project.path(), None).unwrap()
}

// Seed the unmodified tarball contents once. Tests run without network or a daemon.
fn seed(dir: &TempDir) -> Arc<CasStore> {
    let store = CasStore::open(dir.path().to_owned(), false).unwrap();
    let raw = TempDir::new().unwrap();
    fs::write(raw.path().join("index.js"), "original\n").unwrap();
    fs::write(raw.path().join("obsolete"), "unused\n").unwrap();
    fs::write(
        raw.path().join("package.json"),
        r#"{"bin":{"demo":"index.js"}}"#,
    )
    .unwrap();
    let plain = npm_mount::lockfile::parse_pnpm_lock_yaml(
        "lockfileVersion: '9.0'\ndependencies: {'@demo/lib': 1.0.0, other: '@demo/lib@2.0.0', consumer: 2.0.0}\n",
    ).unwrap();
    for pkg in plain {
        store
            .ingest_directory_as_key(raw.path(), pkg.cache_key(), &pkg)
            .unwrap();
    }
    store
}

fn contents(cas: &CasStore, manifest: &PackageManifest, path: &str) -> String {
    let file = manifest.files.iter().find(|f| f.path == path).unwrap();
    String::from_utf8(cas.read_all(file.offset, file.len).unwrap()).unwrap()
}

fn link(tree: &PackageTree, path: &str) -> String {
    let id = path
        .split('/')
        .fold(0, |id, part| tree.lookup_child(id, part).unwrap());
    let BaseNodeKind::Symlink { target } = &tree.get(id).unwrap().kind else {
        panic!("{path} is not a link")
    };
    target.clone()
}

#[tokio::test]
async fn scoped_patch_and_peer_links() {
    let project = project(DIFF);
    let parsed = parse(&project);
    let dir = TempDir::new().unwrap();
    let cas = seed(&dir);
    let (manifests, _) = cas.hydrate_packages(&parsed.packages, 2).await.unwrap();
    let hash = hex::encode(Sha256::digest(DIFF));
    let dest = format!("@demo+lib@1.0.0_patch_hash={hash}/node_modules/@demo/lib");
    let pkg = parsed
        .packages
        .iter()
        .find(|p| p.version == "1.0.0")
        .unwrap();
    assert_eq!(pkg.install_path, format!(".pnpm/{dest}"));
    let m = &manifests[&pkg.cache_key()];
    assert_eq!(contents(&cas, m, "index.js"), "patched\n");
    assert_eq!(contents(&cas, m, "lib/new.js"), "added\n");
    assert!(!m.files.iter().any(|f| f.path == "obsolete"));
    let other = parsed
        .packages
        .iter()
        .find(|p| p.name == "@demo/lib" && p.version == "2.0.0")
        .unwrap();
    assert_eq!(
        contents(&cas, &manifests[&other.cache_key()], "index.js"),
        "original\n"
    );

    let tree = PackageTree::build_with_links(
        parsed.content_hash,
        &parsed.packages,
        &parsed.workspace_links,
        &manifests,
    );
    assert_eq!(link(&tree, "@demo/lib"), format!("../.pnpm/{dest}"));
    let peer =
        format!(".pnpm/consumer@2.0.0_@demo+lib@1.0.0_patch_hash={hash}_/node_modules/@demo/lib");
    assert_eq!(link(&tree, &peer), format!("../../../{dest}"));
    assert_eq!(link(&tree, ".bin/demo"), "../@demo/lib/index.js");
}

#[tokio::test]
async fn worktrees_and_patch_edits_are_isolated_in_shared_cas() {
    let a = project(DIFF);
    let b = project(&DIFF.replace("+patched", "+second"));
    let first = parse(&a);
    let second = parse(&b);
    assert_ne!(first.content_hash, second.content_hash);
    let dir = TempDir::new().unwrap();
    let cas = seed(&dir);
    fs::write(
        a.path().join("fix.patch"),
        DIFF.replace("+patched", "+edited"),
    )
    .unwrap();
    let edited = parse(&a);
    assert_ne!(first.content_hash, edited.content_hash);
    fs::remove_file(a.path().join("pnpm-workspace.yaml")).unwrap();
    fs::write(
        a.path().join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\ndependencies: {'@demo/lib': 1.0.0}\n",
    )
    .unwrap();
    let plain = parse(&a);
    for (parsed, expected) in [
        (&first, "patched"),
        (&second, "second"),
        (&edited, "edited"),
        (&plain, "original"),
        (&first, "patched"),
    ] {
        let (manifests, _) = cas.hydrate_packages(&parsed.packages, 2).await.unwrap();
        let pkg = parsed
            .packages
            .iter()
            .find(|p| p.version == "1.0.0")
            .unwrap();
        assert_eq!(
            contents(&cas, &manifests[&pkg.cache_key()], "index.js").trim(),
            expected
        );
    }
}

#[tokio::test]
async fn missing_or_broken_patch_never_returns_plain_package() {
    let project = project(&DIFF.replace("-original", "-wrong"));
    let parsed = parse(&project);
    let dir = TempDir::new().unwrap();
    let cas = seed(&dir);
    let error = cas.hydrate_packages(&parsed.packages, 2).await.unwrap_err();
    assert!(format!("{error:#}").contains("@demo/lib@1.0.0"));
    let pkg = parsed
        .packages
        .iter()
        .find(|p| p.version == "1.0.0")
        .unwrap();
    assert!(cas.get_package(&pkg.cache_key()).is_none());
    fs::remove_file(project.path().join("fix.patch")).unwrap();
    let error = parse_lockfile_in_dir(project.path(), None).unwrap_err();
    assert!(error.to_string().contains("@demo/lib@1.0.0"));
    fs::remove_file(project.path().join("pnpm-workspace.yaml")).unwrap();
    assert!(
        parse_lockfile_in_dir(project.path(), None)
            .unwrap_err()
            .to_string()
            .contains("@demo/lib@1.0.0")
    );
}

#[tokio::test]
async fn package_json_name_only_patches_both_versions() {
    let project = project(DIFF);
    fs::remove_file(project.path().join("pnpm-workspace.yaml")).unwrap();
    fs::write(
        project.path().join("package.json"),
        r#"{"pnpm":{"patchedDependencies":{"@demo/lib":"fix.patch"}}}"#,
    )
    .unwrap();
    fs::write(
        project.path().join("pnpm-lock.yaml"),
        LOCK.replace("'@demo/lib@1.0.0': old", "'@demo/lib': old"),
    )
    .unwrap();
    let parsed = parse(&project);
    let dir = TempDir::new().unwrap();
    let cas = seed(&dir);
    let (manifests, _) = cas.hydrate_packages(&parsed.packages, 2).await.unwrap();
    let libs: Vec<_> = manifests
        .values()
        .filter(|m| m.name == "@demo/lib")
        .collect();
    assert_eq!(libs.len(), 2);
    for m in libs {
        assert_eq!(contents(&cas, m, "index.js"), "patched\n");
    }
}
