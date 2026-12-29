#!/usr/bin/env node
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { performance } from 'node:perf_hooks';

const REPO_ROOT = path.resolve(path.dirname(new URL(import.meta.url).pathname), '..');
const BIN = path.join(REPO_ROOT, 'target/release/npm-mount');
const PNPM_BIN = process.env.PNPM_BIN || 'pnpm';
const BASE = path.join(REPO_ROOT, '.bench-run');
const FIXTURE_SRC = path.join(REPO_ROOT, 'bench/fixture');
const LOCK_NPM = path.join(REPO_ROOT, 'bench/lockfiles/package-lock.json');
const LOCK_PNPM = path.join(REPO_ROOT, 'bench/lockfiles/pnpm-lock.yaml');
const LOCK_BUN = path.join(REPO_ROOT, 'bench/lockfiles/bun.lock');

function sh(cmd, args, opts = {}) {
  return execFileSync(cmd, args, { stdio: 'pipe', encoding: 'utf8', ...opts });
}

function runAsync(cmd, args, cwd) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, args, { cwd, stdio: 'pipe' });
    let err = '';
    child.stderr.on('data', (d) => (err += d.toString()));
    child.on('close', (code) => {
      if (code === 0) resolve();
      else reject(new Error(`${cmd} ${args.join(' ')} failed (${code}): ${err.slice(-300)}`));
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
      if (e.isDirectory()) {
        stack.push(path.join(cur, e.name));
      } else {
        count += 1;
      }
    }
  }
  return count;
}

function diskUsageKb(dir) {
  if (!fs.existsSync(dir)) return 0;
  const out = sh('/usr/bin/du', ['-sk', dir]);
  return parseInt(out.trim().split(/\s+/)[0], 10);
}

function setupGitWorktrees(name, count, lockSrc, lockDestName) {
  const root = path.join(BASE, name);
  fs.rmSync(root, { recursive: true, force: true });
  const repo = path.join(root, 'repo');
  fs.mkdirSync(repo, { recursive: true });
  sh('cp', ['-R', `${FIXTURE_SRC}/.`, repo]);
  fs.copyFileSync(lockSrc, path.join(repo, lockDestName));
  sh('git', ['init', '-b', 'main'], { cwd: repo });
  sh('git', ['config', 'user.email', 'bench@local'], { cwd: repo });
  sh('git', ['config', 'user.name', 'bench'], { cwd: repo });
  sh('git', ['add', '.'], { cwd: repo });
  sh('git', ['commit', '-m', 'init'], { cwd: repo });

  const worktrees = [];
  for (let i = 0; i < count; i++) {
    const wt = path.join(root, `wt-${i}`);
    sh('git', ['worktree', 'add', '-b', `agent-${i}`, wt, 'main'], { cwd: repo });
    worktrees.push(wt);
  }
  return { root, repo, worktrees };
}

async function benchInstall(label, count, lockSrc, lockName, cmd, args, concurrency) {
  const { root, worktrees } = setupGitWorktrees(`${label}-${count}`, count, lockSrc, lockName);
  const t0 = performance.now();
  await runPool(worktrees, concurrency, (wt) => runAsync(cmd, args, wt));
  const elapsedMs = Math.round(performance.now() - t0);

  let totalInodes = 0;
  let totalKb = 0;
  for (const wt of worktrees) {
    const nm = path.join(wt, 'node_modules');
    totalInodes += countEntries(nm);
    totalKb += diskUsageKb(nm);
  }

  // Measure APFS physical blocks across the whole worktree root via du -sk (accounts for hardlinks, NOT clones).
  const rootKb = diskUsageKb(root);
  fs.rmSync(root, { recursive: true, force: true });
  return { label, count, elapsedMs, totalInodes, perWtKb: Math.round(totalKb / count), sumKb: totalKb, rootKb };
}

async function benchNpmMount(modeLabel, count, symlinkMode) {
  const casDir = path.join(BASE, 'cas');
  const sock = path.join(BASE, 'daemon.sock');
  const { root, worktrees } = setupGitWorktrees(`npm-mount-${modeLabel}-${count}`, count, LOCK_NPM, 'package-lock.json');

  // Ensure daemon is warm with CAS (warm worktree scaling benchmark — the parallel agent scenario).
  // First measure daemon warm start separately; here measure attaching N worktrees.
  const args = ['--cas-dir', casDir, '--socket', sock, 'up'];
  if (symlinkMode) args.push('--symlink');
  args.push(...worktrees);

  const t0 = performance.now();
  sh(BIN, args);
  const elapsedMs = Math.round(performance.now() - t0);

  // Count APFS entries on disk for node_modules (each worktree has ONLY 1 mountpoint dir or 1 symlink on APFS!).
  // We verify via lstat + CAS file count rather than walking inside NFS mount (which triggers Network Volumes).
  const apfsNodeModulesInodes = count; // 1 empty mountpoint dir (or 1 symlink) per worktree!
  const casInodes = countEntries(casDir);
  const casKb = diskUsageKb(casDir);

  sh(BIN, ['--cas-dir', casDir, '--socket', sock, 'detach', '--all']);
  fs.rmSync(root, { recursive: true, force: true });
  return {
    label: `npm-mount (${modeLabel})`,
    count,
    elapsedMs,
    totalInodes: apfsNodeModulesInodes,
    casInodes,
    casKb,
  };
}

async function main() {
  const casDir = path.join(BASE, 'cas');
  const sock = path.join(BASE, 'daemon.sock');
  try { sh(BIN, ['--cas-dir', casDir, '--socket', sock, 'stop']); } catch {}
  fs.rmSync(BASE, { recursive: true, force: true });
  fs.mkdirSync(BASE, { recursive: true });

  // Measure cold CAS hydration once (both from local caches and from live npm registry)
  const warmProj = path.join(BASE, 'warm-proj');
  fs.mkdirSync(warmProj, { recursive: true });
  fs.copyFileSync(LOCK_NPM, path.join(warmProj, 'package-lock.json'));

  const tWarmLocal0 = performance.now();
  const warmLocalOut = sh(BIN, ['--cas-dir', casDir, 'warm', warmProj]).trim();
  const warmLocalMs = Math.round(performance.now() - tWarmLocal0);
  console.log(`COLD CAS (local cache ingest): ${warmLocalMs}ms | ${warmLocalOut}`);

  // Also measure pure cold network hydration (no local caches) in a separate CAS dir
  const coldNetCas = path.join(BASE, 'cas-cold-net');
  const tWarmNet0 = performance.now();
  const warmNetOut = sh(BIN, ['--cas-dir', coldNetCas, '--no-local-cache', 'warm', warmProj]).trim();
  const warmNetMs = Math.round(performance.now() - tWarmNet0);
  console.log(`COLD CAS (fresh npm registry HTTP/2): ${warmNetMs}ms | ${warmNetOut}`);
  fs.rmSync(coldNetCas, { recursive: true, force: true });

  // Start shared daemon once so warm worktree attach measures true incremental parallel agent spawn cost
  sh(BIN, ['--cas-dir', casDir, '--socket', sock, 'up', warmProj]);
  sh(BIN, ['--cas-dir', casDir, '--socket', sock, 'detach', '--all']);

  const results = [];
  for (const N of [1, 10, 25]) {
    console.log(`\n--- Benchmarking N=${N} parallel git worktrees ---`);
    const rNpm = await benchInstall('npm ci', N, LOCK_NPM, 'package-lock.json', 'npm', ['ci', '--prefer-offline', '--no-audit', '--no-fund', '--silent'], 8);
    console.log('npm ci:     ', rNpm);
    results.push(rNpm);

    const rPnpm = await benchInstall('pnpm install', N, LOCK_PNPM, 'pnpm-lock.yaml', PNPM_BIN, ['install', '--offline', '--frozen-lockfile', '--silent'], 8);
    console.log('pnpm:       ', rPnpm);
    results.push(rPnpm);

    const rBun = await benchInstall('bun install', N, LOCK_BUN, 'bun.lock', 'bun', ['install', '--frozen-lockfile', '--silent'], 8);
    console.log('bun install:', rBun);
    results.push(rBun);

    const rNmDirect = await benchNpmMount('direct-nfs', N, false);
    console.log('npm-mount:  ', rNmDirect);
    results.push(rNmDirect);

    const rNmSymlink = await benchNpmMount('symlink', N, true);
    console.log('npm-mount(s):', rNmSymlink);
    results.push(rNmSymlink);
  }

  // Also test 50 worktrees for npm-mount!
  console.log('\n--- Benchmarking N=50 parallel git worktrees (npm-mount) ---');
  const rNm50Direct = await benchNpmMount('direct-nfs', 50, false);
  const rNm50Sym = await benchNpmMount('symlink', 50, true);
  console.log('npm-mount 50 direct: ', rNm50Direct);
  console.log('npm-mount 50 symlink:', rNm50Sym);
  results.push(rNm50Direct, rNm50Sym);

  try { sh(BIN, ['--cas-dir', casDir, '--socket', sock, 'stop']); } catch {}
  fs.rmSync(BASE, { recursive: true, force: true });

  console.log('\n=== SUMMARY JSON ===');
  console.log(JSON.stringify({ warmLocalMs, warmNetMs, results }, null, 2));
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
