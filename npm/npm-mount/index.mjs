import { execFileSync } from "node:child_process";
import { resolveBinaryPath } from "./bin/npm-mount.js";

export { resolveBinaryPath };

function globalFlags(opts = {}) {
  const args = [];
  if (opts.casDir) args.push("--cas-dir", opts.casDir);
  if (opts.socket) args.push("--socket", opts.socket);
  if (opts.noLocalCache) args.push("--no-local-cache");
  if (opts.verbose) args.push("--verbose");
  return args;
}

export function run(args, opts = {}) {
  const bin = resolveBinaryPath();
  return execFileSync(bin, [...globalFlags(opts), ...args], {
    cwd: opts.cwd,
    env: opts.env || process.env,
    encoding: "utf8",
    stdio: opts.stdio || "pipe",
  });
}

export function up(projects, opts = {}) {
  const list = Array.isArray(projects) ? projects : [projects];
  const args = ["up"];
  if (opts.lockfile) args.push("--lockfile", opts.lockfile);
  if (opts.mirror) args.push("--mirror", opts.mirror);
  if (opts.noMirror) args.push("--no-mirror");
  if (opts.symlink) args.push("--symlink");
  if (opts.actimeo != null) args.push("--actimeo", String(opts.actimeo));
  if (opts.concurrency != null) args.push("--concurrency", String(opts.concurrency));
  if (opts.mountConcurrency != null) {
    args.push("--mount-concurrency", String(opts.mountConcurrency));
  }
  args.push(...list);
  return run(args, opts);
}

export function detach(projects = [], opts = {}) {
  const args = ["detach"];
  if (opts.all) {
    args.push("--all");
  } else {
    const list = Array.isArray(projects) ? projects : [projects];
    args.push(...list);
  }
  return run(args, opts);
}

export function sync(projects = [], opts = {}) {
  const args = ["sync"];
  if (opts.all) {
    args.push("--all");
  } else {
    const list = Array.isArray(projects) ? projects : [projects];
    args.push(...list);
  }
  if (opts.concurrency != null) args.push("--concurrency", String(opts.concurrency));
  return run(args, opts);
}

export function add(packages, opts = {}) {
  const list = Array.isArray(packages) ? packages : [packages];
  const args = ["add"];
  if (opts.project) args.push("--project", opts.project);
  if (opts.dev) args.push("--dev");
  if (opts.concurrency != null) args.push("--concurrency", String(opts.concurrency));
  args.push(...list);
  return run(args, opts);
}

export function remove(packages, opts = {}) {
  const list = Array.isArray(packages) ? packages : [packages];
  const args = ["remove"];
  if (opts.project) args.push("--project", opts.project);
  if (opts.concurrency != null) args.push("--concurrency", String(opts.concurrency));
  args.push(...list);
  return run(args, opts);
}

export function resetOverlay(projects = [], opts = {}) {
  const args = ["reset-overlay"];
  if (opts.all) {
    args.push("--all");
  } else {
    const list = Array.isArray(projects) ? projects : [projects];
    args.push(...list);
  }
  return run(args, opts);
}

export function warm(project = ".", opts = {}) {
  const args = ["warm"];
  if (opts.lockfile) args.push("--lockfile", opts.lockfile);
  if (opts.concurrency != null) args.push("--concurrency", String(opts.concurrency));
  args.push(project);
  return run(args, opts);
}

export function status(opts = {}) {
  return run(["status"], opts);
}

export function prune(opts = {}) {
  return run(["prune"], opts);
}

export function clean(opts = {}) {
  return run(["clean"], opts);
}

export function stop(opts = {}) {
  return run(["stop"], opts);
}
