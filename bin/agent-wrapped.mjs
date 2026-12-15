#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import { lstatSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";

const require = createRequire(import.meta.url);
const root = require("../package.json");
const glibcVersion = /^\d+\.\d+(?:\.\d+)?$/;

function runtimeTarget(glibc) {
  const platform = `${process.platform}-${process.arch}`;
  if (platform === "linux-x64" || platform === "linux-arm64") {
    if (!glibcVersion.test(glibc)) {
      throw new Error(`${platform} requires glibc. Linux with musl or an unknown libc is unsupported.`);
    }
    return `${platform}-gnu`;
  }
  if (platform === "win32-x64" || platform === "darwin-x64" || platform === "darwin-arm64") {
    return platform;
  }
  throw new Error(`Unsupported platform ${platform}.`);
}

function binaryPath(target, glibc) {
  const name = `${root.name}-${target}`;
  const expected = `${name}@${root.version}`;
  if (root.optionalDependencies?.[name] !== root.version) {
    throw new Error(`Expected ${expected} in optionalDependencies.`);
  }

  let manifest;
  try {
    manifest = require.resolve(`${name}/package.json`);
  } catch {
    throw new Error(`Missing ${expected}. Reinstall ${root.name} with --include=optional.`);
  }
  const pkg = JSON.parse(readFileSync(manifest, "utf8"));
  const matches = (field, value) => Array.isArray(field) && field.length === 1 && field[0] === value;
  const libcOK = process.platform === "linux"
    ? matches(pkg.libc, "glibc") && typeof pkg.glibcRequired === "string" && glibcVersion.test(pkg.glibcRequired)
    : pkg.libc === undefined;
  if (pkg.name !== name || pkg.version !== root.version || !matches(pkg.os, process.platform) ||
      !matches(pkg.cpu, process.arch) || !libcOK) {
    throw new Error(`Incompatible native package. Expected ${expected} for ${target}.`);
  }
  if (glibc && glibc.localeCompare(pkg.glibcRequired, "en", { numeric: true }) < 0) {
    throw new Error(`${expected} requires glibc ${pkg.glibcRequired} or newer. Detected glibc ${glibc}.`);
  }

  const file = process.platform === "win32" ? "agent-wrapped.exe" : "agent-wrapped";
  const path = join(dirname(manifest), "bin", file);
  const stat = lstatSync(path, { throwIfNoEntry: false });
  if (!stat?.isFile() || stat.size === 0) {
    throw new Error(`Missing native binary bin/${file} in ${expected}. Reinstall ${root.name}.`);
  }
  return path;
}

try {
  const glibc = process.platform === "linux" ? process.report?.getReport?.()?.header?.glibcVersionRuntime : undefined;
  const result = spawnSync(binaryPath(runtimeTarget(glibc), glibc), process.argv.slice(2), {
    stdio: "inherit",
    windowsHide: false,
  });
  if (result.error) throw result.error;
  process.exitCode = result.status ?? 1;
  if (result.signal) process.kill(process.pid, result.signal);
} catch (error) {
  console.error(`agent-wrapped: ${error.message}`);
  process.exitCode = 1;
}
