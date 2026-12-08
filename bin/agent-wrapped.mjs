#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const binDir = dirname(fileURLToPath(import.meta.url));
const exePath = resolve(binDir, "..", "vendor", "agent-wrapped.exe");

if (process.platform !== "win32" || process.arch !== "x64") {
  process.stderr.write(
    `agent-wrapped requires Windows x64 (win32-x64); current runtime is ${process.platform}-${process.arch}.\n`
  );
  process.exit(1);
}

if (!existsSync(exePath)) {
  process.stderr.write(
    `agent-wrapped native binary was not found at ${exePath}.\n`
  );
  process.exit(1);
}

const res = spawnSync(exePath, process.argv.slice(2), {
  stdio: "inherit",
  windowsHide: false,
});

if (res.error) {
  process.stderr.write(
    `Failed to execute agent-wrapped native binary: ${res.error.message}\n`
  );
  process.exit(1);
}

process.exit(res.status ?? 1);
