#!/usr/bin/env node
/**
 * Head-to-head monorepo worktree benchmark: `pnpm install --offline` vs `npm-mount up` (auto-mirror).
 *
 * Usage:
 *   node bench/monorepo-bench.mjs --repo /path/to/monorepo [--runtime-only]
 *
 * Optional env vars:
 *   MONOREPO_PATH   Path to a pnpm monorepo with an existing node_modules/
 *   PNPM_BIN        Path to pnpm binary (default: "pnpm")
 */
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { performance } from 'node:perf_hooks';

const REPO_ROOT = path.resolve(path.dirname(new URL(import.meta.url).pathname), '..');
const BIN = path.join(REPO_ROOT, 'target/release/npm-mount');
const PNPM_BIN = process.env.PNPM_BIN || 'pnpm';
const BASE = path.join(REPO_ROOT, '.monorepo-bench');
const CAS = path.join(BASE, 'cas');
const SOCK = path.join(BASE, 'daemon.sock');

function parseArgs(argv) {
  let repo = process.env.MONOREPO_PATH || null;
  let runtimeOnly = false;
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === '--repo' && argv[i + 1]) repo = argv[++i];
    else if (argv[i] === '--runtime-only') runtimeOnly = true;
  }
  return { repo, runtimeOnly };
}

const { repo: TARGET_REPO, runtimeOnly: RUNTIME_ONLY } = parseArgs(process.argv.slice(2));
if (!TARGET_REPO || !fs.existsSync(TARGET_REPO)) {
  console.error('Usage: node bench/monorepo-bench.mjs --repo /path/to/pnpm-monorepo [--runtime-only]');
  process.exit(1);
}

function sh(cmd, args, opts = {}) {
  return execFileSync(cmd, args, { stdio: 'pipe', encoding: 'utf8', maxBuffer: 64 * 1024 * 1024, ...opts });
}

function runAsync(cmd, args, cwd) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, args, { cwd, stdio: 'pipe' });
    let err = '';
    child.stderr.on('data', (d) => (err += d.toString()));
    child.on('close', (code) => {
      if (code === 0) resolve();
      else reject(new Error(`${cmd} ${args.join(' ')} failed (${code}): ${err.slice(-400)}`));
    });
  });
}

async function runPool(items, concurrency, fn) {
  let idx = 0;
  const workers = Array.from({ length: Math.min(concurrency, items.length) }, async () => {
    while (idx < items.length) {
      const i = idx++;
      await fn(items[i], i);
    }
  });
  await Promise.all(workers);
}

function countEntries(dir) {
  if (!fs.existsSync(dir)) return 0;
  let count = 0;
  const stack = [dir];
  while (stack.length > 0) {
    const cur = stack.pop();
    count += 1;
    let ents;
    try {
      ents = fs.readdirSync(cur, { withFileTypes: true });
    } catch {
      continue;
    }
    for (const e of ents) {
      if (e.isDirectory() && !e.isSymbolicLink()) {
        stack.push(path.join(cur, e.name));
      } else {
        count += 1;
      }
    }
  }
  return count;
}

function countAllSubpkgNodeModules(wt) {
  let entries = 0;
  let dirs = 0;
  for (const top of ['apps', 'packages', 'routers', 'tooling', 'infra', 'vendor']) {
    const tp = path.join(wt, top);
    if (!fs.existsSync(tp)) continue;
    const stack = [[tp, 0]];
    while (stack.length > 0) {
      const [cur, depth] = stack.pop();
      if (depth > 3) continue;
      let ents;
      try {
        ents = fs.readdirSync(cur, { withFileTypes: true });
      } catch {
        continue;
      }
      for (const e of ents) {
        if (!e.isDirectory() || e.isSymbolicLink()) continue;
        if (e.name === 'node_modules') {
          dirs += 1;
          entries += countEntries(path.join(cur, e.name));
        } else if (!['.git', '.next', '.turbo', '.vercel', 'dist', 'build'].includes(e.name)) {
          stack.push([path.join(cur, e.name), depth + 1]);
        }
      }
    }
  }
  return { dirs, entries };
}

function duMb(dir) {
  if (!fs.existsSync(dir)) return 0;
  const out = sh('/usr/bin/du', ['-sk', dir]);
  return Math.round(parseInt(out.trim().split(/\s+/)[0], 10) / 1024);
}

function createWorktrees(prefix, count) {
  const wts = [];
  for (let i = 0; i < count; i++) {
    const wt = path.join(BASE, `${prefix}-${i}`);
    sh('git', ['-C', TARGET_REPO, 'worktree', 'add', '--detach', '--quiet', wt, 'HEAD']);
    wts.push(wt);
  }
  return wts;
}

function removeWorktrees(wts) {
  const t0 = performance.now();
  for (const wt of wts) {
    try {
      sh('git', ['-C', TARGET_REPO, 'worktree', 'remove', '--force', wt]);
    } catch {
      fs.rmSync(wt, { recursive: true, force: true });
    }
  }
  try { sh('git', ['-C', TARGET_REPO, 'worktree', 'prune']); } catch {}
  return Math.round(performance.now() - t0);
}

function median(arr) {
  const s = [...arr].sort((a, b) => a - b);
  return s[Math.floor(s.length / 2)];
}

function timeCmd(cmd, args, cwd) {
  const t0 = performance.now();
  sh(cmd, args, { cwd });
  return Math.round(performance.now() - t0);
}

async function benchRuntime(pnpmWt, nmWt) {
  try {
    fs.readdirSync(path.join(nmWt, 'node_modules'));
  } catch (e) {
    if (e.code === 'EPERM') {
      return {
        blocked: 'TCC_NETWORK_VOLUMES',
        hint: 'Grant Files & Folders -> Network Volumes to your terminal app, then re-run with --runtime-only',
      };
    }
    throw e;
  }

  // Probe whichever common tools exist in the target monorepo's node_modules/.bin
  const candidates = [
    { name: 'oxlint --version', cmd: './node_modules/.bin/oxlint', args: ['--version'] },
    { name: 'tsc --version', cmd: './node_modules/.bin/tsc', args: ['--version'] },
  ];

  const out = {};
  for (const t of candidates) {
    if (!fs.existsSync(path.join(pnpmWt, t.cmd))) continue;
    try {
      const coldPnpm = timeCmd(t.cmd, t.args, pnpmWt);
      const coldNm = timeCmd(t.cmd, t.args, nmWt);
      const warmPnpm = [];
      const warmNm = [];
      for (let i = 0; i < 5; i++) {
        warmPnpm.push(timeCmd(t.cmd, t.args, pnpmWt));
        warmNm.push(timeCmd(t.cmd, t.args, nmWt));
      }
      out[t.name] = {
        cold_pnpm_ms: coldPnpm,
        cold_npm_mount_ms: coldNm,
        warm_pnpm_p50_ms: median(warmPnpm),
        warm_npm_mount_p50_ms: median(warmNm),
        ratio_warm: +(median(warmNm) / median(warmPnpm)).toFixed(2),
      };
    } catch (e) {
      out[t.name] = { error: e.message.slice(0, 300) };
    }
  }
  return out;
}

async function main() {
  try { sh(BIN, ['--cas-dir', CAS, '--socket', SOCK, 'stop']); } catch {}
  fs.rmSync(BASE, { recursive: true, force: true });
  fs.mkdirSync(BASE, { recursive: true });

  const allCreated = [];
  try {
    if (RUNTIME_ONLY) {
      console.log('=== Monorepo Runtime-Only A/B Benchmark (APFS pnpm vs npm-mount NFS) ===');
      const [pnpmWt] = createWorktrees('rt-pnpm', 1);
      const [nmWt] = createWorktrees('rt-nm', 1);
      allCreated.push(pnpmWt, nmWt);

      sh(PNPM_BIN, ['install', '--offline', '--frozen-lockfile', '--ignore-scripts', '--reporter=silent'], { cwd: pnpmWt });
      sh(BIN, ['--cas-dir', CAS, '--socket', SOCK, 'up', nmWt]);

      const rt = await benchRuntime(pnpmWt, nmWt);
      console.log(JSON.stringify(rt, null, 2));

      sh(BIN, ['--cas-dir', CAS, '--socket', SOCK, 'detach', '--all']);
      sh(BIN, ['--cas-dir', CAS, '--socket', SOCK, 'stop']);
      removeWorktrees([pnpmWt, nmWt]);
      allCreated.length = 0;
      return;
    }

    console.log('=== 1. Cold auto-mirror scan + mount on 1st worktree ===');
    const [warmWt] = createWorktrees('cold-nm', 1);
    allCreated.push(warmWt);
    const tCold0 = performance.now();
    const coldOut = sh(BIN, ['--cas-dir', CAS, '--socket', SOCK, 'up', warmWt]).trim();
    const coldScanAndMountMs = Math.round(performance.now() - tCold0);
    console.log(`Cold scan+mount: ${coldScanAndMountMs}ms\n${coldOut}`);
    console.log(sh(BIN, ['--cas-dir', CAS, '--socket', SOCK, 'status']).trim());
    sh(BIN, ['--cas-dir', CAS, '--socket', SOCK, 'detach', '--all']);
    removeWorktrees([warmWt]);
    allCreated.length = 0;

    const summary = { coldScanAndMountMs, runs: [] };

    for (const N of [1, 5, 10]) {
      console.log(`\n=== Benchmarking N=${N} worktrees ===`);

      const pnpmWts = createWorktrees(`pnpm-${N}`, N);
      allCreated.push(...pnpmWts);
      const tP0 = performance.now();
      await runPool(pnpmWts, Math.min(4, N), (wt) =>
        runAsync(PNPM_BIN, ['install', '--offline', '--frozen-lockfile', '--ignore-scripts', '--reporter=silent'], wt)
      );
      const pnpmInstallMs = Math.round(performance.now() - tP0);
      const rootEntriesOne = countEntries(path.join(pnpmWts[0], 'node_modules'));
      const subOne = countAllSubpkgNodeModules(pnpmWts[0]);
      const pnpmTotalInodes = (rootEntriesOne + subOne.entries) * N;
      const pnpmPerWtMb = duMb(path.join(pnpmWts[0], 'node_modules'));

      let runtimeResult = null;

      const nmWts = createWorktrees(`nm-${N}`, N);
      allCreated.push(...nmWts);
      const tN0 = performance.now();
      const upOut = sh(BIN, ['--cas-dir', CAS, '--socket', SOCK, 'up', ...nmWts]).trim();
      const nmMountMs = Math.round(performance.now() - tN0);
      const nmSubOne = countAllSubpkgNodeModules(nmWts[0]);
      const nmTotalInodes = (1 + nmSubOne.entries) * N;

      if (N === 1) {
        runtimeResult = await benchRuntime(pnpmWts[0], nmWts[0]);
      }

      const tNmTear0 = performance.now();
      sh(BIN, ['--cas-dir', CAS, '--socket', SOCK, 'detach', '--all']);
      removeWorktrees(nmWts);
      const nmTeardownMs = Math.round(performance.now() - tNmTear0);

      const pnpmTeardownMs = removeWorktrees(pnpmWts);
      allCreated.length = 0;

      const row = {
        N,
        pnpm: {
          install_ms: pnpmInstallMs,
          teardown_ms: pnpmTeardownMs,
          total_inodes: pnpmTotalInodes,
          root_nm_inodes_per_wt: rootEntriesOne,
          subpkg_inodes_per_wt: subOne.entries,
          apparent_mb_per_wt: pnpmPerWtMb,
        },
        npm_mount: {
          mount_ms: nmMountMs,
          teardown_ms: nmTeardownMs,
          total_inodes: nmTotalInodes,
          root_nm_inodes_per_wt: 1,
          subpkg_inodes_per_wt: nmSubOne.entries,
          extra_disk_mb: 0,
        },
        speedup_provision: +(pnpmInstallMs / Math.max(1, nmMountMs)).toFixed(1),
        speedup_teardown: +(pnpmTeardownMs / Math.max(1, nmTeardownMs)).toFixed(1),
        inode_reduction_pct: +(((pnpmTotalInodes - nmTotalInodes) / pnpmTotalInodes) * 100).toFixed(2),
      };
      if (runtimeResult) row.runtime = runtimeResult;
      console.log(upOut.split('\n').slice(0, 4).join('\n'));
      console.log(JSON.stringify(row, null, 2));
      summary.runs.push(row);
    }

    console.log('\n=== MONOREPO BENCHMARK SUMMARY ===');
    console.log(JSON.stringify(summary, null, 2));
  } finally {
    try { sh(BIN, ['--cas-dir', CAS, '--socket', SOCK, 'detach', '--all']); } catch {}
    try { sh(BIN, ['--cas-dir', CAS, '--socket', SOCK, 'stop']); } catch {}
    if (allCreated.length > 0) {
      removeWorktrees(allCreated);
    }
    fs.rmSync(BASE, { recursive: true, force: true });
    try { sh('git', ['-C', TARGET_REPO, 'worktree', 'prune']); } catch {}
  }
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
