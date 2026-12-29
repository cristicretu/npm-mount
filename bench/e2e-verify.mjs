#!/usr/bin/env node
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { performance } from 'node:perf_hooks';

const REPO_ROOT = path.resolve(path.dirname(new URL(import.meta.url).pathname), '..');
const BIN = path.join(REPO_ROOT, 'target/release/npm-mount');
const BASE = path.join(REPO_ROOT, '.e2e-verify');
const FIXTURE_SRC = path.join(REPO_ROOT, 'bench/fixture');
const LOCKS = {
  npm: { src: path.join(REPO_ROOT, 'bench/lockfiles/package-lock.json'), name: 'package-lock.json' },
  pnpm: { src: path.join(REPO_ROOT, 'bench/lockfiles/pnpm-lock.yaml'), name: 'pnpm-lock.yaml' },
  bun: { src: path.join(REPO_ROOT, 'bench/lockfiles/bun.lock'), name: 'bun.lock' },
};

function sh(cmd, args, opts = {}) {
  return execFileSync(cmd, args, { stdio: 'pipe', encoding: 'utf8', ...opts });
}

function sha256File(p) {
  return crypto.createHash('sha256').update(fs.readFileSync(p)).digest('hex');
}

function hashDist(dir) {
  const distDir = path.join(dir, 'dist');
  const files = [];
  const walk = (d, rel = '') => {
    for (const ent of fs.readdirSync(d, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
      const full = path.join(d, ent.name);
      const r = rel ? `${rel}/${ent.name}` : ent.name;
      if (ent.isDirectory()) walk(full, r);
      else files.push([r, sha256File(full)]);
    }
  };
  walk(distDir);
  return Object.fromEntries(files);
}

function median(arr) {
  const s = [...arr].sort((a, b) => a - b);
  return s[Math.floor(s.length / 2)];
}

function p95(arr) {
  const s = [...arr].sort((a, b) => a - b);
  return s[Math.min(s.length - 1, Math.floor(s.length * 0.95))];
}

function timeCmd(cmd, args, cwd) {
  const t0 = performance.now();
  sh(cmd, args, { cwd });
  return Math.round(performance.now() - t0);
}

async function main() {
  const casDir = path.join(BASE, 'cas');
  const sock = path.join(BASE, 'daemon.sock');
  try { sh(BIN, ['--cas-dir', casDir, '--socket', sock, 'stop']); } catch {}
  fs.rmSync(BASE, { recursive: true, force: true });
  fs.mkdirSync(BASE, { recursive: true });

  try {
    // 1. APFS baseline
    const apfsDir = path.join(BASE, 'apfs-npm');
    fs.mkdirSync(apfsDir, { recursive: true });
    sh('cp', ['-R', `${FIXTURE_SRC}/.`, apfsDir]);
    fs.copyFileSync(LOCKS.npm.src, path.join(apfsDir, 'package-lock.json'));
    sh('npm', ['ci', '--prefer-offline', '--no-audit', '--no-fund', '--silent'], { cwd: apfsDir });
    sh('./node_modules/.bin/tsc', ['--noEmit'], { cwd: apfsDir });
    sh('./node_modules/.bin/vite', ['build'], { cwd: apfsDir });
    const baselineDist = hashDist(apfsDir);
    console.log('APFS baseline dist hashes:', baselineDist);

    // 2. Mount all 3 lockfiles simultaneously via ONE npm-mount daemon
    const mountDirs = {};
    for (const [k, info] of Object.entries(LOCKS)) {
      const d = path.join(BASE, `mnt-${k}`);
      fs.mkdirSync(d, { recursive: true });
      sh('cp', ['-R', `${FIXTURE_SRC}/.`, d]);
      fs.copyFileSync(info.src, path.join(d, info.name));
      mountDirs[k] = d;
    }

    console.log(sh(BIN, ['--cas-dir', casDir, '--socket', sock, 'up', mountDirs.npm, mountDirs.pnpm, mountDirs.bun]).trim());

    // Probe Network Volumes TCC before running workload
    try {
      fs.readdirSync(path.join(mountDirs.npm, 'node_modules'));
    } catch (e) {
      if (e.code === 'EPERM') {
        console.error(
          'BLOCKED_TCC_NETWORK_VOLUMES: macOS denied reading the mounted localhost NFSv3 volume (EPERM).\n' +
          'Grant Files & Folders -> Network Volumes to your terminal/host app in System Settings -> Privacy & Security, then re-run:\n' +
          '  node bench/e2e-verify.mjs'
        );
        process.exit(2);
      }
      throw e;
    }

    // 3. Verify node, bun, tsc --noEmit, vite build, realpath, and bit-exact dist parity on ALL 3 lockfiles!
    for (const [k, d] of Object.entries(mountDirs)) {
      const realReact = fs.realpathSync(path.join(d, 'node_modules/react/package.json'));
      const nodeOut = sh('node', ['src/smoke.mjs'], { cwd: d }).trim();
      const bunOut = sh('bun', ['src/smoke.mjs'], { cwd: d }).trim();
      const tTscCold = timeCmd('./node_modules/.bin/tsc', ['--noEmit'], d);
      const tViteCold = timeCmd('./node_modules/.bin/vite', ['build'], d);
      const distHashes = hashDist(d);
      const exactMatch = JSON.stringify(distHashes) === JSON.stringify(baselineDist);
      console.log(`[${k}] realpath=${realReact}`);
      console.log(`[${k}] node=${nodeOut} | bun=${bunOut}`);
      console.log(`[${k}] cold tsc=${tTscCold}ms | cold vite=${tViteCold}ms | bit-exact=${exactMatch}`);
      if (!exactMatch) {
        throw new Error(`Dist mismatch for ${k}: ${JSON.stringify(distHashes)} vs ${JSON.stringify(baselineDist)}`);
      }
    }

    // 4. CoW overlay isolation check across worktrees
    const viteTestDir = path.join(mountDirs.npm, 'node_modules/.vite');
    fs.mkdirSync(viteTestDir, { recursive: true });
    fs.writeFileSync(path.join(viteTestDir, 'agent-1.txt'), 'isolated-write');
    if (fs.existsSync(path.join(mountDirs.bun, 'node_modules/.vite/agent-1.txt'))) {
      throw new Error('CoW overlay leaked between worktrees!');
    }
    console.log('CoW overlay isolation: PASS');

    // 5. Interleaved A/B latency benchmark (N=5) APFS vs direct-NFS (warm)
    const apfsTsc = [], nfsTsc = [], apfsVite = [], nfsVite = [];
    for (let i = 0; i < 5; i++) {
      apfsTsc.push(timeCmd('./node_modules/.bin/tsc', ['--noEmit'], apfsDir));
      nfsTsc.push(timeCmd('./node_modules/.bin/tsc', ['--noEmit'], mountDirs.npm));
      apfsVite.push(timeCmd('./node_modules/.bin/vite', ['build'], apfsDir));
      nfsVite.push(timeCmd('./node_modules/.bin/vite', ['build'], mountDirs.npm));
    }
    console.log('Runtime benchmark (N=5 interleaved, warm):', {
      tsc: { apfs_p50: median(apfsTsc), apfs_p95: p95(apfsTsc), nfs_p50: median(nfsTsc), nfs_p95: p95(nfsTsc) },
      vite: { apfs_p50: median(apfsVite), apfs_p95: p95(apfsVite), nfs_p50: median(nfsVite), nfs_p95: p95(nfsVite) },
    });

    // 6. Test --symlink mode compatibility
    const symDir = path.join(BASE, 'mnt-symlink');
    fs.mkdirSync(symDir, { recursive: true });
    sh('cp', ['-R', `${FIXTURE_SRC}/.`, symDir]);
    fs.copyFileSync(LOCKS.npm.src, path.join(symDir, 'package-lock.json'));
    sh(BIN, ['--cas-dir', casDir, '--socket', sock, 'up', '--symlink', symDir]);
    const symReal = fs.realpathSync(path.join(symDir, 'node_modules/react/package.json'));
    const symTsc = timeCmd('./node_modules/.bin/tsc', ['--noEmit'], symDir);
    const symVite = timeCmd('./node_modules/.bin/vite', ['build'], symDir);
    const symExact = JSON.stringify(hashDist(symDir)) === JSON.stringify(baselineDist);
    console.log(`[symlink] realpath=${symReal} | tsc=${symTsc}ms | vite=${symVite}ms | bit-exact=${symExact}`);
    if (!symExact) {
      throw new Error('Symlink mode dist hash mismatch!');
    }

    console.log('ALL LIVE E2E VERIFICATION GATES PASSED!');
  } finally {
    try { sh(BIN, ['--cas-dir', casDir, '--socket', sock, 'stop']); } catch {}
    fs.rmSync(BASE, { recursive: true, force: true });
  }
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
