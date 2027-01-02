use nfsserve::nfs::{sattr3, set_mode3, set_size3};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use nfsserve::vfs::NFSFileSystem;
use npm_mount::cas::{CasStore, PackageManifest, PackedFile};
use npm_mount::lockfile::{
    LockfileKind, ResolvedPackage, matches_platform_constraint, parse_bun_lock,
    parse_package_lock_json, parse_pnpm_lock_yaml, strip_jsonc,
};
use npm_mount::tree::{BaseNodeKind, PackageTree};
use npm_mount::vfs::{NpmMountVfs, SharedNpmMountVfs};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

#[test]
fn test_platform_constraint_matching() {
    assert!(matches_platform_constraint(&[], "darwin"));
    assert!(matches_platform_constraint(&["darwin".into()], "darwin"));
    assert!(!matches_platform_constraint(&["linux".into()], "darwin"));
    assert!(matches_platform_constraint(&["!win32".into()], "darwin"));
    assert!(!matches_platform_constraint(&["!darwin".into()], "darwin"));
    assert!(matches_platform_constraint(
        &["linux".into(), "darwin".into()],
        "darwin"
    ));
}

#[test]
fn test_strip_jsonc_preserves_urls_and_removes_trailing_commas() {
    let raw = r#"{
  // top comment
  "url": "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz", /* block comment */
  "arr": [1, 2, 3,],
  "obj": { "a": "x//y", },
}"#;
    let cleaned = strip_jsonc(raw);
    let parsed: serde_json::Value = serde_json::from_str(&cleaned).expect("valid json");
    assert_eq!(
        parsed["url"],
        "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz"
    );
    assert_eq!(parsed["obj"]["a"], "x//y");
    assert_eq!(parsed["arr"].as_array().unwrap().len(), 3);
}

#[test]
fn test_parse_package_lock_v3_scoped_nested_and_os_filter() {
    let raw = r#"{
      "name": "demo",
      "lockfileVersion": 3,
      "packages": {
        "": { "name": "demo" },
        "node_modules/react": {
          "version": "19.0.0",
          "resolved": "https://registry.npmjs.org/react/-/react-19.0.0.tgz",
          "integrity": "sha512-abc"
        },
        "node_modules/@scope/cli": {
          "version": "1.2.3",
          "resolved": "https://registry.npmjs.org/@scope/cli/-/cli-1.2.3.tgz",
          "bin": { "mycli": "./bin/cli.js" }
        },
        "node_modules/vite/node_modules/esbuild": {
          "version": "0.25.0",
          "resolved": "https://registry.npmjs.org/esbuild/-/esbuild-0.25.0.tgz"
        },
        "node_modules/@esbuild/win32-x64": {
          "version": "0.25.0",
          "optional": true,
          "os": ["win32"],
          "cpu": ["x64"]
        }
      }
    }"#;

    let pkgs = parse_package_lock_json(raw).expect("parse package-lock.json");
    assert_eq!(pkgs.len(), 3);
    assert!(pkgs.iter().any(|p| p.install_path == "react" && p.version == "19.0.0"));
    assert!(pkgs.iter().any(|p| p.install_path == "@scope/cli" && p.bin.get("mycli").map(String::as_str) == Some("bin/cli.js")));
    assert!(pkgs.iter().any(|p| p.install_path == "vite/node_modules/esbuild" && p.name == "esbuild"));
}

#[test]
fn test_parse_pnpm_lock_v9_peer_suffix_and_conflict_nesting() {
    let raw = r#"
lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      app-a:
        specifier: ^1.0.0
        version: 1.0.0(react@19.0.0)
      app-b:
        specifier: ^1.0.0
        version: 1.0.0
      react:
        specifier: ^19.0.0
        version: 19.0.0
packages:
  app-a@1.0.0:
    resolution: {integrity: sha512-aaa}
  app-b@1.0.0:
    resolution: {integrity: sha512-bbb}
  react@19.0.0:
    resolution: {integrity: sha512-rrr}
  shared@1.0.0:
    resolution: {integrity: sha512-s1}
  shared@2.0.0:
    resolution: {integrity: sha512-s2}
  '@esbuild/win32-x64@0.25.0':
    resolution: {integrity: sha512-win}
    os: [win32]
    cpu: [x64]
snapshots:
  app-a@1.0.0(react@19.0.0):
    dependencies:
      shared: 1.0.0
    optionalDependencies:
      '@esbuild/win32-x64': 0.25.0
  app-b@1.0.0:
    dependencies:
      shared: 2.0.0
  react@19.0.0: {}
  shared@1.0.0: {}
  shared@2.0.0: {}
"#;

    let pkgs = parse_pnpm_lock_yaml(raw).expect("parse pnpm-lock.yaml");
    // Expect app-a, app-b, react, shared@1.0.0 hoisted, and shared@2.0.0 nested under app-b.
    assert!(pkgs.iter().any(|p| p.install_path == "app-a" && p.version == "1.0.0"));
    assert!(pkgs.iter().any(|p| p.install_path == "shared" && p.version == "1.0.0"));
    assert!(pkgs.iter().any(|p| p.install_path == "app-b/node_modules/shared" && p.version == "2.0.0"));
    assert!(!pkgs.iter().any(|p| p.name == "@esbuild/win32-x64"));
}

#[test]
fn test_parse_bun_lock_jsonc_nested_and_os_filter() {
    let raw = r#"{
  "lockfileVersion": 1,
  "workspaces": { "": { "dependencies": { "react": "^19.0.0", }, }, },
  "packages": {
    "react": ["react@19.0.0", "", {}, "sha512-rrr"],
    "@babel/core/@babel/helper-x": ["@babel/helper-x@7.1.0", "", {}, "sha512-hhh"],
    "vite": ["vite@6.0.0", "", { "bin": { "vite": "bin/vite.js", }, }, "sha512-vvv"],
    "@esbuild/win32-x64": ["@esbuild/win32-x64@0.25.0", "", { "os": "win32", "cpu": "x64", }, "sha512-www"],
  },
}"#;

    let pkgs = parse_bun_lock(raw).expect("parse bun.lock");
    assert_eq!(pkgs.len(), 3);
    assert!(pkgs.iter().any(|p| p.install_path == "@babel/core/node_modules/@babel/helper-x"));
    assert!(pkgs.iter().any(|p| p.install_path == "vite" && p.bin.get("vite").map(String::as_str) == Some("bin/vite.js")));
    assert_eq!(LockfileKind::BunLock.as_str(), "bun.lock");
}

fn build_synthetic_fixture(cas_dir: &TempDir) -> (Arc<CasStore>, Arc<PackageTree>) {
    // Write a tiny pack file manually with 2 files so tests run offline & deterministically.
    let pack_path = cas_dir.path().join("store.pack");
    let idx_path = cas_dir.path().join("store.idx");
    let f1 = b"export const answer = 42;\n";
    let f2 = b"#!/usr/bin/env node\nconsole.log('cli-ok');\n";
    let mut pack_bytes = Vec::new();
    let off1 = 0u64;
    pack_bytes.extend_from_slice(f1);
    let off2 = pack_bytes.len() as u64;
    pack_bytes.extend_from_slice(f2);
    std::fs::write(&pack_path, &pack_bytes).unwrap();

    let mut bins = BTreeMap::new();
    bins.insert("demo-cli".to_string(), "bin/cli.js".to_string());

    let pkg = ResolvedPackage {
        install_path: "demo-pkg".to_string(),
        name: "demo-pkg".to_string(),
        version: "1.0.0".to_string(),
        tarball_url: "https://registry.npmjs.org/demo-pkg/-/demo-pkg-1.0.0.tgz".to_string(),
        integrity: Some("sha512-synthetic".to_string()),
        bin: bins.clone(),
        has_bin: true,
        optional: false,
        bundled: false,
        patch: None,
    };

    let manifest = PackageManifest {
        cache_key: pkg.cache_key(),
        name: "demo-pkg".to_string(),
        version: "1.0.0".to_string(),
        files: vec![
            PackedFile {
                path: "index.js".to_string(),
                offset: off1,
                len: f1.len() as u64,
                mode: 0o644,
                blake3: blake3::hash(f1).to_hex().to_string(),
            },
            PackedFile {
                path: "bin/cli.js".to_string(),
                offset: off2,
                len: f2.len() as u64,
                mode: 0o644, // TreeBuilder must promote bin targets to 0o755!
                blake3: blake3::hash(f2).to_hex().to_string(),
            },
        ],
        symlinks: vec![],
        bins,
    };

    let mut line = serde_json::to_vec(&manifest).unwrap();
    line.push(b'\n');
    std::fs::write(&idx_path, &line).unwrap();

    let cas = CasStore::open(cas_dir.path().to_path_buf(), false).unwrap();
    let mut manifests = HashMap::new();
    manifests.insert(manifest.cache_key.clone(), Arc::new(manifest));
    let tree = PackageTree::build("hash-1".to_string(), &[pkg], &manifests);
    (cas, tree)
}

#[tokio::test]
async fn test_vfs_shared_tree_and_isolated_cow_overlay() {
    let cas_dir = TempDir::new().unwrap();
    let (cas, tree) = build_synthetic_fixture(&cas_dir);
    let vfs = NpmMountVfs::new(cas);

    vfs.register_workspace("ws1".into(), "/m/ws1".into(), tree.clone());
    vfs.register_workspace("ws2".into(), "/m/ws2".into(), tree.clone());

    let ws1_root = vfs.path_to_id(b"/ws/ws1").await.unwrap();
    let ws2_root = vfs.path_to_id(b"/ws/ws2").await.unwrap();
    assert_ne!(ws1_root, ws2_root);

    // Verify .bin/demo-cli symlink and +x executable bit on target.
    let bin_dir = vfs.lookup(ws1_root, &b".bin".as_slice().into()).await.unwrap();
    let bin_link = vfs.lookup(bin_dir, &b"demo-cli".as_slice().into()).await.unwrap();
    let target = vfs.readlink(bin_link).await.unwrap();
    assert_eq!(std::str::from_utf8(target.as_ref()).unwrap(), "../demo-pkg/bin/cli.js");

    let pkg_dir = vfs.lookup(ws1_root, &b"demo-pkg".as_slice().into()).await.unwrap();
    let pkg_bin_dir = vfs.lookup(pkg_dir, &b"bin".as_slice().into()).await.unwrap();
    let cli_id = vfs.lookup(pkg_bin_dir, &b"cli.js".as_slice().into()).await.unwrap();
    let cli_attr = vfs.getattr(cli_id).await.unwrap();
    assert_eq!(cli_attr.mode & 0o777, 0o755);

    // Read base file via zero-copy mmap path.
    let idx1 = vfs.lookup(pkg_dir, &b"index.js".as_slice().into()).await.unwrap();
    let (bytes, eof) = vfs.read(idx1, 0, 1024).await.unwrap();
    assert!(eof);
    assert_eq!(bytes, b"export const answer = 42;\n");

    // CoW write on ws1: create .vite/deps/chunk.js, rename it, AND mutate base index.js!
    let (vite_dir, _) = vfs.mkdir(ws1_root, &b".vite".as_slice().into()).await.unwrap();
    let (tmp_f, _) = vfs
        .create(vite_dir, &b"tmp.js".as_slice().into(), sattr3::default())
        .await
        .unwrap();
    vfs.write(tmp_f, 0, b"vite-cache-payload").await.unwrap();
    vfs.rename(
        vite_dir,
        &b"tmp.js".as_slice().into(),
        vite_dir,
        &b"final.js".as_slice().into(),
    )
    .await
    .unwrap();
    let final_id = vfs.lookup(vite_dir, &b"final.js".as_slice().into()).await.unwrap();
    let (vbytes, _) = vfs.read(final_id, 0, 1024).await.unwrap();
    assert_eq!(vbytes, b"vite-cache-payload");

    // CoW mutate base file in ws1; verify ws2 still reads original immutable bytes!
    vfs.setattr(
        idx1,
        sattr3 {
            mode: set_mode3::Void,
            size: set_size3::size(0),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    vfs.write(idx1, 0, b"mutated-in-ws1").await.unwrap();
    let (ws1_mut, _) = vfs.read(idx1, 0, 1024).await.unwrap();
    assert_eq!(ws1_mut, b"mutated-in-ws1");

    // ws2 must NOT see .vite or the ws1 mutation.
    assert!(vfs.lookup(ws2_root, &b".vite".as_slice().into()).await.is_err());
    let pkg2 = vfs.lookup(ws2_root, &b"demo-pkg".as_slice().into()).await.unwrap();
    let idx2 = vfs.lookup(pkg2, &b"index.js".as_slice().into()).await.unwrap();
    let (ws2_bytes, _) = vfs.read(idx2, 0, 1024).await.unwrap();
    assert_eq!(ws2_bytes, b"export const answer = 42;\n");
}

// ---------- RFC 1813 NFSv3 TCP wire-protocol E2E test ----------

struct XdrBuf(Vec<u8>);
impl XdrBuf {
    fn new() -> Self {
        Self(Vec::new())
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn opaque(&mut self, data: &[u8]) {
        self.u32(data.len() as u32);
        self.0.extend_from_slice(data);
        let pad = (4 - (data.len() % 4)) % 4;
        for _ in 0..pad {
            self.0.push(0);
        }
    }
}

struct XdrReader<'a> {
    buf: &'a [u8],
    pos: usize,
}
impl<'a> XdrReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn u32(&mut self) -> u32 {
        let v = u32::from_be_bytes(self.buf[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        v
    }
    fn skip(&mut self, n: usize) {
        self.pos += n;
    }
    fn opaque(&mut self) -> Vec<u8> {
        let len = self.u32() as usize;
        let out = self.buf[self.pos..self.pos + len].to_vec();
        let pad = (4 - (len % 4)) % 4;
        self.pos += len + pad;
        out
    }
    fn skip_post_op_attr(&mut self) {
        if self.u32() != 0 {
            self.skip(84);
        }
    }
}

fn rpc_call(stream: &mut TcpStream, xid: u32, prog: u32, vers: u32, proc_num: u32, args: &[u8]) -> Vec<u8> {
    let mut req = XdrBuf::new();
    req.u32(xid);
    req.u32(0); // CALL
    req.u32(2); // RPCv2
    req.u32(prog);
    req.u32(vers);
    req.u32(proc_num);
    req.u32(0); // AUTH_NULL
    req.u32(0);
    req.u32(0);
    req.u32(0);
    req.0.extend_from_slice(args);

    let header = (req.0.len() as u32) | (1u32 << 31);
    stream.write_all(&header.to_be_bytes()).unwrap();
    stream.write_all(&req.0).unwrap();

    let mut reply = Vec::new();
    loop {
        let mut hdr = [0u8; 4];
        stream.read_exact(&mut hdr).unwrap();
        let val = u32::from_be_bytes(hdr);
        let last = (val & (1u32 << 31)) != 0;
        let len = (val & 0x7fff_ffff) as usize;
        let start = reply.len();
        reply.resize(start + len, 0);
        stream.read_exact(&mut reply[start..]).unwrap();
        if last {
            break;
        }
    }
    reply
}

#[tokio::test]
async fn test_nfsv3_tcp_subpath_mount_and_read_wire_protocol() {
    let cas_dir = TempDir::new().unwrap();
    let (cas, tree) = build_synthetic_fixture(&cas_dir);
    let vfs = NpmMountVfs::new(cas);
    vfs.register_workspace("wt-a".into(), "/m/wt-a".into(), tree.clone());
    vfs.register_workspace("wt-b".into(), "/m/wt-b".into(), tree.clone());

    let listener = NFSTcpListener::bind("127.0.0.1:0", SharedNpmMountVfs(vfs))
        .await
        .unwrap();
    let port = listener.get_listen_port();
    let handle = tokio::spawn(async move {
        let _ = listener.handle_forever().await;
    });

    let res = tokio::task::spawn_blocking(move || {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

        // 1. MOUNTPROC3_MNT "/ws/wt-a"
        let mut mnt_args = XdrBuf::new();
        mnt_args.opaque(b"/ws/wt-a");
        let rep = rpc_call(&mut s, 1, 100005, 3, 1, &mnt_args.0);
        let mut r = XdrReader::new(&rep);
        assert_eq!(r.u32(), 1); // xid
        assert_eq!(r.u32(), 1); // REPLY
        assert_eq!(r.u32(), 0); // MSG_ACCEPTED
        let _verf_flav = r.u32();
        let _verf_body = r.opaque();
        assert_eq!(r.u32(), 0); // SUCCESS
        assert_eq!(r.u32(), 0); // MNT3_OK
        let root_fh = r.opaque();
        assert_eq!(root_fh.len(), 16);

        // 2. NFSPROC3_LOOKUP "demo-pkg"
        let mut lu_args = XdrBuf::new();
        lu_args.opaque(&root_fh);
        lu_args.opaque(b"demo-pkg");
        let rep = rpc_call(&mut s, 2, 100003, 3, 3, &lu_args.0);
        let mut r = XdrReader::new(&rep);
        r.skip(24);
        assert_eq!(r.u32(), 0); // NFS3_OK
        let pkg_fh = r.opaque();

        // 3. NFSPROC3_LOOKUP "index.js"
        let mut lu2 = XdrBuf::new();
        lu2.opaque(&pkg_fh);
        lu2.opaque(b"index.js");
        let rep = rpc_call(&mut s, 3, 100003, 3, 3, &lu2.0);
        let mut r = XdrReader::new(&rep);
        r.skip(24);
        assert_eq!(r.u32(), 0);
        let file_fh = r.opaque();

        // 4. NFSPROC3_READ index.js
        let mut rd = XdrBuf::new();
        rd.opaque(&file_fh);
        rd.u64(0);
        rd.u32(4096);
        let rep = rpc_call(&mut s, 4, 100003, 3, 6, &rd.0);
        let mut r = XdrReader::new(&rep);
        r.skip(24);
        assert_eq!(r.u32(), 0); // NFS3_OK
        r.skip_post_op_attr();
        let count = r.u32();
        let eof = r.u32();
        let data = r.opaque();
        assert_eq!(eof, 1);
        assert_eq!(count as usize, data.len());
        assert_eq!(data, b"export const answer = 42;\n");

        // 5. MOUNTPROC3_MNT "/ws/wt-b" returns a distinct filehandle
        let mut mnt_b = XdrBuf::new();
        mnt_b.opaque(b"/ws/wt-b");
        let rep = rpc_call(&mut s, 5, 100005, 3, 1, &mnt_b.0);
        let mut r = XdrReader::new(&rep);
        r.skip(24);
        assert_eq!(r.u32(), 0);
        let root_fh_b = r.opaque();
        assert_ne!(root_fh, root_fh_b);

        // 6. NFSPROC3_MKDIR ".vite" in wt-a, CREATE + WRITE + RENAME, then verify wt-b does NOT see ".vite"
        let mut mk = XdrBuf::new();
        mk.opaque(&root_fh);
        mk.opaque(b".vite");
        for _ in 0..6 {
            mk.u32(0); // empty sattr3
        }
        let rep = rpc_call(&mut s, 6, 100003, 3, 9, &mk.0);
        let mut r = XdrReader::new(&rep);
        r.skip(24);
        assert_eq!(r.u32(), 0); // NFS3_OK
        assert_eq!(r.u32(), 1); // post_op_fh3 present
        let vite_fh = r.opaque();

        // CREATE "tmp.js" inside .vite
        let mut cr = XdrBuf::new();
        cr.opaque(&vite_fh);
        cr.opaque(b"tmp.js");
        cr.u32(0); // UNCHECKED
        for _ in 0..6 {
            cr.u32(0);
        }
        let rep = rpc_call(&mut s, 7, 100003, 3, 8, &cr.0);
        let mut r = XdrReader::new(&rep);
        r.skip(24);
        assert_eq!(r.u32(), 0);
        assert_eq!(r.u32(), 1);
        let tmp_fh = r.opaque();

        // WRITE "chunk-data" into tmp.js
        let mut wr = XdrBuf::new();
        wr.opaque(&tmp_fh);
        wr.u64(0);
        wr.u32(10);
        wr.u32(2); // FILE_SYNC
        wr.opaque(b"chunk-data");
        let rep = rpc_call(&mut s, 8, 100003, 3, 7, &wr.0);
        let mut r = XdrReader::new(&rep);
        r.skip(24);
        assert_eq!(r.u32(), 0);

        // RENAME tmp.js -> dep.js
        let mut rn = XdrBuf::new();
        rn.opaque(&vite_fh);
        rn.opaque(b"tmp.js");
        rn.opaque(&vite_fh);
        rn.opaque(b"dep.js");
        let rep = rpc_call(&mut s, 9, 100003, 3, 14, &rn.0);
        let mut r = XdrReader::new(&rep);
        r.skip(24);
        assert_eq!(r.u32(), 0);

        // READLINK .bin/demo-cli in wt-a
        let mut lu_bin = XdrBuf::new();
        lu_bin.opaque(&root_fh);
        lu_bin.opaque(b".bin");
        let rep = rpc_call(&mut s, 10, 100003, 3, 3, &lu_bin.0);
        let mut r = XdrReader::new(&rep);
        r.skip(24);
        assert_eq!(r.u32(), 0);
        let bin_fh = r.opaque();

        let mut lu_cli = XdrBuf::new();
        lu_cli.opaque(&bin_fh);
        lu_cli.opaque(b"demo-cli");
        let rep = rpc_call(&mut s, 11, 100003, 3, 3, &lu_cli.0);
        let mut r = XdrReader::new(&rep);
        r.skip(24);
        assert_eq!(r.u32(), 0);
        let link_fh = r.opaque();

        let mut rl = XdrBuf::new();
        rl.opaque(&link_fh);
        let rep = rpc_call(&mut s, 12, 100003, 3, 5, &rl.0);
        let mut r = XdrReader::new(&rep);
        r.skip(24);
        assert_eq!(r.u32(), 0);
        r.skip_post_op_attr();
        let target = r.opaque();
        assert_eq!(target, b"../demo-pkg/bin/cli.js");

        // Verify wt-b does NOT see ".vite" (CoW isolation over live TCP!)
        let mut lu_b = XdrBuf::new();
        lu_b.opaque(&root_fh_b);
        lu_b.opaque(b".vite");
        let rep = rpc_call(&mut s, 13, 100003, 3, 3, &lu_b.0);
        let mut r = XdrReader::new(&rep);
        r.skip(24);
        assert_eq!(r.u32(), 2); // NFS3ERR_NOENT
    })
    .await;

    handle.abort();
    res.unwrap();
}

#[test]
fn test_real_bundled_lockfiles_parity() {
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let npm_raw = std::fs::read_to_string(manifest_dir.join("bench/lockfiles/package-lock.json")).unwrap();
    let pnpm_raw = std::fs::read_to_string(manifest_dir.join("bench/lockfiles/pnpm-lock.yaml")).unwrap();
    let bun_raw = std::fs::read_to_string(manifest_dir.join("bench/lockfiles/bun.lock")).unwrap();

    let npm_pkgs = parse_package_lock_json(&npm_raw).unwrap();
    let pnpm_pkgs = parse_pnpm_lock_yaml(&pnpm_raw).unwrap();
    let bun_pkgs = parse_bun_lock(&bun_raw).unwrap();

    assert_eq!(npm_pkgs.len(), pnpm_pkgs.len());
    assert_eq!(npm_pkgs.len(), bun_pkgs.len());
    assert!(npm_pkgs.len() >= 70);

    let npm_set: std::collections::BTreeSet<_> = npm_pkgs
        .iter()
        .map(|p| (p.name.as_str(), p.version.as_str()))
        .collect();
    let pnpm_set: std::collections::BTreeSet<_> = pnpm_pkgs
        .iter()
        .map(|p| (p.name.as_str(), p.version.as_str()))
        .collect();
    let bun_set: std::collections::BTreeSet<_> = bun_pkgs
        .iter()
        .map(|p| (p.name.as_str(), p.version.as_str()))
        .collect();

    assert_eq!(npm_set, pnpm_set);
    assert_eq!(npm_set, bun_set);
}

#[test]
fn test_npmrc_scoped_registry_and_auth_token_resolution() {
    use npm_mount::npmrc::NpmrcConfig;

    let mut cfg = NpmrcConfig::default();
    cfg.parse_str(
        r#"
        # comment
        registry=https://registry.example.com/
        @acme:registry=https://npm.pkg.github.com/
        //npm.pkg.github.com/:_authToken=ghp_secret123
        //registry.example.com/team/:_authToken=team_tok
        //registry.example.com/:_authToken=root_tok
        "#,
    );

    assert_eq!(cfg.registry_for_package("react"), "https://registry.example.com");
    assert_eq!(cfg.registry_for_package("@acme/ui"), "https://npm.pkg.github.com");
    assert_eq!(
        cfg.auth_token_for_url("https://npm.pkg.github.com/@acme/ui/-/ui-1.0.0.tgz"),
        Some("ghp_secret123")
    );
    // Longest prefix wins
    assert_eq!(
        cfg.auth_token_for_url("https://registry.example.com/team/pkg/-/pkg-1.0.0.tgz"),
        Some("team_tok")
    );
    assert_eq!(
        cfg.auth_token_for_url("https://registry.example.com/other/-/other-1.0.0.tgz"),
        Some("root_tok")
    );
}

#[test]
fn test_monorepo_workspace_links_all_three_lockfiles() {
    use npm_mount::lockfile::{
        parse_bun_lock_full, parse_package_lock_json_full, parse_pnpm_lock_yaml_full,
    };
    use npm_mount::npmrc::NpmrcConfig;

    let npmrc = NpmrcConfig::default();

    let npm_raw = r#"{
      "name": "mono",
      "lockfileVersion": 3,
      "packages": {
        "": { "workspaces": ["packages/*"] },
        "packages/shared": { "name": "@acme/shared", "version": "1.0.0" },
        "node_modules/@acme/shared": { "resolved": "packages/shared", "link": true },
        "node_modules/utils": { "resolved": "packages/utils", "link": true }
      }
    }"#;
    let (_, npm_links) = parse_package_lock_json_full(npm_raw, &npmrc).unwrap();
    assert_eq!(npm_links.len(), 2);
    assert_eq!(npm_links[0].install_path, "@acme/shared");
    assert_eq!(npm_links[0].target_rel_project, "packages/shared");

    let bun_raw = r#"{
      "lockfileVersion": 1,
      "packages": {
        "@acme/shared": ["@acme/shared@workspace:packages/shared"],
        "utils": ["utils@workspace:packages/utils"],
      }
    }"#;
    let (_, bun_links) = parse_bun_lock_full(bun_raw, &npmrc).unwrap();
    assert_eq!(bun_links, npm_links);

    let pnpm_raw = r#"
lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      '@acme/shared':
        specifier: workspace:*
        version: link:packages/shared
  packages/web:
    dependencies:
      utils:
        specifier: workspace:*
        version: link:../utils
      clsx:
        specifier: ^2.1.1
        version: 2.1.1
packages:
  clsx@2.1.1:
    resolution: {integrity: sha512-abc}
snapshots:
  clsx@2.1.1: {}
"#;
    let (pnpm_pkgs, pnpm_links) = parse_pnpm_lock_yaml_full(pnpm_raw, &npmrc).unwrap();
    assert_eq!(pnpm_pkgs.len(), 1);
    assert_eq!(pnpm_pkgs[0].name, "clsx");
    assert_eq!(pnpm_links, npm_links);
}

#[tokio::test]
async fn test_vfs_hot_swap_stale_handles_overlay_preservation_and_spotlight_marker() {
    let cas_dir = TempDir::new().unwrap();
    let (cas, tree_v1) = build_synthetic_fixture(&cas_dir);

    // Build a second tree v2 with a workspace link AND different content.
    let ws_links = vec![npm_mount::lockfile::WorkspaceLink {
        install_path: "@acme/shared".to_string(),
        target_rel_project: "packages/shared".to_string(),
    }];
    let tree_v2 = PackageTree::build_with_links("hash-2".to_string(), &[], &ws_links, &HashMap::new());

    let vfs = NpmMountVfs::new(cas);
    vfs.register_workspace("ws-hot".into(), "/m/ws-hot".into(), tree_v1);

    let root_id = vfs.path_to_id(b"/ws/ws-hot").await.unwrap();

    // Spotlight `.metadata_never_index` resolves via lookup, is 0 bytes, and is hidden from readdir.
    let spot_id = vfs
        .lookup(root_id, &b".metadata_never_index".as_slice().into())
        .await
        .unwrap();
    let spot_attr = vfs.getattr(spot_id).await.unwrap();
    assert_eq!(spot_attr.size, 0);
    let rd = vfs.readdir(root_id, 0, 100).await.unwrap();
    assert!(!rd.entries.iter().any(|e| e.name.as_ref() == b".metadata_never_index"));

    // Grab a v1 child filehandle AND create a root `.vite/dep.js` overlay entry.
    let pkg_v1_id = vfs.lookup(root_id, &b"demo-pkg".as_slice().into()).await.unwrap();
    let (vite_dir, _) = vfs.mkdir(root_id, &b".vite".as_slice().into()).await.unwrap();
    let (dep_f, _) = vfs
        .create(vite_dir, &b"dep.js".as_slice().into(), sattr3::default())
        .await
        .unwrap();
    vfs.write(dep_f, 0, b"keep-me").await.unwrap();

    let file_v1_id = vfs.lookup(pkg_v1_id, &b"index.js".as_slice().into()).await.unwrap();
    let (open_bytes, _) = vfs.read(file_v1_id, 0, 1024).await.unwrap();

    // Hot-swap to tree_v2 WITHOUT unmounting!
    let new_gen = vfs.hot_swap_workspace("ws-hot", tree_v2).unwrap();
    assert_eq!(new_gen, 2);

    // Root filehandle is UNCHANGED!
    assert_eq!(vfs.path_to_id(b"/ws/ws-hot").await.unwrap(), root_id);

    // Old v1 child handle MUST return NFS3ERR_STALE!
    let stale_err = vfs.getattr(pkg_v1_id).await.unwrap_err();
    assert_eq!(stale_err as u32, nfsserve::nfs::nfsstat3::NFS3ERR_STALE as u32);

    // A file that was open before the swap keeps reading what it opened.
    assert_eq!(vfs.getattr(file_v1_id).await.unwrap().fileid, file_v1_id);
    assert_eq!(vfs.read(file_v1_id, 0, 1024).await.unwrap().0, open_bytes);

    // New monorepo symlink `@acme/shared` -> `../../packages/shared` is live immediately!
    let acme_dir = vfs.lookup(root_id, &b"@acme".as_slice().into()).await.unwrap();
    let shared_link = vfs.lookup(acme_dir, &b"shared".as_slice().into()).await.unwrap();
    let target = vfs.readlink(shared_link).await.unwrap();
    assert_eq!(std::str::from_utf8(target.as_ref()).unwrap(), "../../packages/shared");

    // Root `.vite/dep.js` CoW overlay SURVIVED the hot-swap!
    let vite_after = vfs.lookup(root_id, &b".vite".as_slice().into()).await.unwrap();
    let dep_after = vfs.lookup(vite_after, &b"dep.js".as_slice().into()).await.unwrap();
    let (bytes, _) = vfs.read(dep_after, 0, 1024).await.unwrap();
    assert_eq!(bytes, b"keep-me");

    // reset_overlay clears CoW writes cleanly.
    let (freed_nodes, freed_bytes) = vfs.reset_workspace_overlay("ws-hot").unwrap();
    assert_eq!(freed_nodes, 2);
    assert_eq!(freed_bytes, 7);
    assert!(vfs.lookup(root_id, &b".vite".as_slice().into()).await.is_err());

    // Every name gets an id it never had, so nothing the kernel cached can come back.
    let acme_after = vfs.lookup(root_id, &b"@acme".as_slice().into()).await.unwrap();
    assert_ne!(acme_after, acme_dir);
    let (vite_new, _) = vfs.mkdir(root_id, &b".vite".as_slice().into()).await.unwrap();
    assert_ne!(vite_new, vite_dir);
    assert_ne!(vite_new, dep_f);
}

#[tokio::test]
async fn test_swapping_in_the_same_tree_changes_nothing_unless_a_package_was_edited() {
    let cas_dir = TempDir::new().unwrap();
    let (cas, tree) = build_synthetic_fixture(&cas_dir);
    let vfs = NpmMountVfs::new(cas);
    vfs.register_workspace("ws".into(), "/m/ws".into(), tree.clone());
    let root_id = vfs.path_to_id(b"/ws/ws").await.unwrap();
    let pkg_id = vfs.lookup(root_id, &b"demo-pkg".as_slice().into()).await.unwrap();
    vfs.mkdir(root_id, &b".vite".as_slice().into()).await.unwrap();

    // `up` on a project with a dev server running leaves it alone.
    vfs.register_workspace("ws".into(), "/m/ws".into(), tree.clone());
    assert_eq!(vfs.lookup(root_id, &b"demo-pkg".as_slice().into()).await.unwrap(), pkg_id);

    // `up` after deleting a package's files brings them back.
    vfs.remove(pkg_id, &b"index.js".as_slice().into()).await.unwrap();
    assert!(vfs.lookup(pkg_id, &b"index.js".as_slice().into()).await.is_err());
    vfs.register_workspace("ws".into(), "/m/ws".into(), tree);
    let pkg_after = vfs.lookup(root_id, &b"demo-pkg".as_slice().into()).await.unwrap();
    assert!(vfs.lookup(pkg_after, &b"index.js".as_slice().into()).await.is_ok());
}

#[test]
fn test_bundled_packages_are_marked_and_kept_from_the_parent_tarball() {
    let bun = r#"{ "lockfileVersion": 1, "packages": {
        "outer": ["outer@1.0.0", "", {}, "sha512-a"],
        "outer/inner": ["inner@2.0.0", "", { "bundled": true, "bin": { "inner": "cli.js" } }, "sha512-b"],
        "outer/plain": ["plain@3.0.0", "", {}, "sha512-c"],
    } }"#;
    let npm = r#"{ "lockfileVersion": 3, "packages": {
        "node_modules/outer": { "version": "1.0.0", "resolved": "https://r/o.tgz", "integrity": "sha512-a" },
        "node_modules/outer/node_modules/inner": { "version": "2.0.0", "inBundle": true, "bin": { "inner": "cli.js" } },
        "node_modules/outer/node_modules/plain": { "version": "3.0.0", "resolved": "https://r/p.tgz", "integrity": "sha512-c" },
        "node_modules/mine": { "version": "4.0.0", "inBundle": true, "resolved": "https://r/m.tgz", "integrity": "sha512-d" }
    } }"#;

    let file = |path: &str| PackedFile {
        path: path.to_string(),
        blake3: String::new(),
        offset: 0,
        len: 1,
        mode: 0o644,
    };
    for pkgs in [parse_bun_lock(bun).unwrap(), parse_package_lock_json(npm).unwrap()] {
        let bundled: Vec<&str> = pkgs
            .iter()
            .filter(|p| p.bundled)
            .map(|p| p.install_path.as_str())
            .collect();
        assert_eq!(bundled, ["outer/node_modules/inner"]);

        let outer = pkgs.iter().find(|p| p.name == "outer").unwrap();
        let manifest = PackageManifest {
            cache_key: outer.cache_key(),
            name: "outer".to_string(),
            version: "1.0.0".to_string(),
            files: vec![
                file("index.js"),
                file("node_modules/inner/package.json"),
                file("node_modules/inner/cli.js"),
            ],
            symlinks: vec![],
            bins: BTreeMap::new(),
        };
        let manifests = HashMap::from([(outer.cache_key(), Arc::new(manifest))]);
        let tree = PackageTree::build("h".to_string(), &pkgs, &manifests);
        assert_eq!((tree.package_count, tree.file_count, tree.bin_count), (2, 3, 1));

        let walk = |path: &str| path.split('/').try_fold(0, |dir, name| tree.lookup_child(dir, name));
        let cli = tree.get(walk("outer/node_modules/inner/cli.js").unwrap()).unwrap();
        assert!(matches!(cli.kind, BaseNodeKind::File { mode: 0o755, .. }));
        let link = tree.get(walk("outer/node_modules/.bin/inner").unwrap()).unwrap();
        assert!(matches!(&link.kind, BaseNodeKind::Symlink { target } if target == "../inner/cli.js"));
    }
}

#[tokio::test]
async fn test_mirror_mode_reads_cow_isolation_and_disk_overlay_spillover() {
    use npm_mount::mirror::scan_golden_repo;
    use std::os::unix::fs::symlink;

    let golden = TempDir::new().unwrap();
    let nm = golden.path().join("node_modules");
    std::fs::create_dir_all(nm.join("react")).unwrap();
    std::fs::write(nm.join("react/index.js"), b"export const v = 'golden';\n").unwrap();

    // Workspace subpackage with its own symlinked node_modules
    let sub_nm = golden.path().join("packages/ui/node_modules");
    std::fs::create_dir_all(&sub_nm).unwrap();
    std::fs::write(golden.path().join("packages/ui/package.json"), b"{\"name\":\"@acme/ui\"}").unwrap();
    symlink("../../../node_modules/react", sub_nm.join("react")).unwrap();

    let (tree, plan) = scan_golden_repo(golden.path(), "mirror-test".to_string()).unwrap();
    assert_eq!(tree.file_count, 1);
    assert_eq!(plan.links.len(), 1);
    assert_eq!(plan.links[0].link_rel, "packages/ui/node_modules");
    assert_eq!(plan.links[0].target, "../../node_modules/.nm-sub/packages__ui");

    let cas_dir = TempDir::new().unwrap();
    let cas = CasStore::open(cas_dir.path().to_path_buf(), false).unwrap();
    let ov_dir = TempDir::new().unwrap();
    let vfs = NpmMountVfs::with_overlay_dir(cas, Some(ov_dir.path().to_path_buf()));
    vfs.register_workspace("ws-mirror".into(), "/m/ws-mirror".into(), tree);

    // Read directly from MirrorFile backing
    let root = vfs.path_to_id(b"/ws/ws-mirror").await.unwrap();
    let react_dir = vfs.lookup(root, &b"react".as_slice().into()).await.unwrap();
    let idx_id = vfs.lookup(react_dir, &b"index.js".as_slice().into()).await.unwrap();
    let (bytes, eof) = vfs.read(idx_id, 0, 1024).await.unwrap();
    assert!(eof);
    assert_eq!(bytes, b"export const v = 'golden';\n");

    // Verify virtual `.nm-sub/packages__ui/react` symlink target was rewritten cleanly to `../../react`!
    let nmsub_dir = vfs.lookup(root, &b".nm-sub".as_slice().into()).await.unwrap();
    let ui_dir = vfs.lookup(nmsub_dir, &b"packages__ui".as_slice().into()).await.unwrap();
    let ui_react = vfs.lookup(ui_dir, &b"react".as_slice().into()).await.unwrap();
    let ui_target = vfs.readlink(ui_react).await.unwrap();
    assert_eq!(std::str::from_utf8(ui_target.as_ref()).unwrap(), "../../react");

    // Mutate MirrorFile via CoW; golden file on disk MUST remain untouched!
    vfs.write(idx_id, 0, b"export const v = 'cow';\n").await.unwrap();
    let golden_disk = std::fs::read(nm.join("react/index.js")).unwrap();
    assert_eq!(golden_disk, b"export const v = 'golden';\n");

    // Write a 128 KB CoW file (> 64 KB spill threshold) and verify disk spillover + readback + cleanup.
    let (big_id, _) = vfs
        .create(root, &b"big-cache.bin".as_slice().into(), sattr3::default())
        .await
        .unwrap();
    let payload = vec![0xABu8; 128 * 1024];
    vfs.write(big_id, 0, &payload).await.unwrap();
    let (got1, eof1) = vfs.read(big_id, 0, 64 * 1024).await.unwrap();
    assert!(!eof1);
    let (got2, eof2) = vfs.read(big_id, 64 * 1024, 64 * 1024).await.unwrap();
    assert!(eof2);
    assert_eq!(got1.len() + got2.len(), payload.len());
    assert!(got1.iter().all(|&b| b == 0xAB) && got2.iter().all(|&b| b == 0xAB));
    assert!(ov_dir.path().join("ws-mirror").is_dir());

    // Materialize single subpackage symlink into a target worktree and verify cleanup.
    let wt = TempDir::new().unwrap();
    std::fs::create_dir_all(wt.path().join("packages/ui")).unwrap();
    let created = plan.materialize_into(wt.path()).unwrap();
    assert_eq!(created, 1);
    let target = std::fs::read_link(wt.path().join("packages/ui/node_modules")).unwrap();
    assert_eq!(target.to_string_lossy(), "../../node_modules/.nm-sub/packages__ui");
    plan.cleanup_from(wt.path());
    assert!(std::fs::symlink_metadata(wt.path().join("packages/ui/node_modules")).is_err());

    // Removing workspace cleans up disk spill directory.
    vfs.remove_workspace_by_name("ws-mirror");
    assert!(!ov_dir.path().join("ws-mirror").exists());
}

#[test]
fn test_postinstall_allow_builds_parser() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("pnpm-workspace.yaml"),
        "allowBuilds:\n  sharp: true\n  aws-sdk: false\n  '@swc/core': true\n",
    )
    .unwrap();
    let allowed = npm_mount::postinstall::load_allowed_builds(dir.path());
    assert!(allowed.contains("sharp"));
    assert!(allowed.contains("@swc/core"));
    assert!(!allowed.contains("aws-sdk"));
}
