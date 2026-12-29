#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const __dirname = path.dirname(fileURLToPath(import.meta.url));

const PLATFORM_PACKAGES = {
  "darwin-arm64": "npm-mount-darwin-arm64",
  "darwin-x64": "npm-mount-darwin-x64",
};

export function resolveBinaryPath() {
  if (process.env.NPM_MOUNT_BIN && fs.existsSync(process.env.NPM_MOUNT_BIN)) {
    return process.env.NPM_MOUNT_BIN;
  }

  const key = `${process.platform}-${process.arch}`;
  const pkg = PLATFORM_PACKAGES[key];
  if (pkg) {
    try {
      return require.resolve(`${pkg}/bin/npm-mount`);
    } catch {
      // Fall through to local/workspace fallback paths below.
    }
    const localPlatformBin = path.resolve(
      __dirname,
      "../../platforms",
      pkg.replace(/^npm-mount-/, ""),
      "bin/npm-mount"
    );
    if (fs.existsSync(localPlatformBin)) {
      return localPlatformBin;
    }
  }

  const cargoRelease = path.resolve(__dirname, "../../../target/release/npm-mount");
  if (fs.existsSync(cargoRelease)) {
    return cargoRelease;
  }

  throw new Error(
    `npm-mount native binary not found for ${key}. ` +
      (pkg
        ? `Expected optional dependency ${pkg} to be installed.`
        : "npm-mount currently supports macOS (darwin-arm64, darwin-x64) only.")
  );
}

const isDirect =
  process.argv[1] &&
  fs.realpathSync(process.argv[1]) === fs.realpathSync(fileURLToPath(import.meta.url));

if (isDirect) {
  let binPath;
  try {
    binPath = resolveBinaryPath();
  } catch (err) {
    console.error(`npm-mount: ${err.message}`);
    process.exit(1);
  }

  const res = spawnSync(binPath, process.argv.slice(2), {
    stdio: "inherit",
    env: process.env,
  });

  if (res.signal) {
    process.kill(process.pid, res.signal);
  }
  process.exit(res.status == null ? 1 : res.status);
}
