#!/usr/bin/env node
import { createHash } from "node:crypto";
import { lstatSync, mkdirSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const repo = fileURLToPath(new URL("../", import.meta.url));
const targets = ["win32-x64", "linux-x64-gnu", "linux-arm64-gnu", "darwin-x64", "darwin-arm64"];
const usage = `node scripts/pack-npm.mjs --target root --out-dir DIR [--git-head SHA]
node scripts/pack-npm.mjs --target TARGET --binary FILE --out-dir DIR [--git-head SHA]
SHA: full Git commit ID (40 lowercase hexadecimal characters)
TARGET: ${targets.join(", ")}
Writes one npm .tgz and prints a JSON summary. Use a separate output directory for each build.`;

function options(args) {
  const opts = {};
  for (let i = 0; i < args.length; i += 2) {
    const flag = args[i];
    const value = args[i + 1];
    if (!["--target", "--binary", "--out-dir", "--git-head"].includes(flag) || flag in opts ||
        !value || value.startsWith("--")) throw new Error(usage);
    opts[flag] = value;
  }
  const { "--target": target, "--binary": binary, "--out-dir": outDir } = opts;
  if (!outDir || (target === "root" ? binary : !targets.includes(target) || !binary)) {
    throw new Error(usage);
  }
  const gitHead = opts["--git-head"];
  if (gitHead !== undefined && !/^[0-9a-f]{40}$/.test(gitHead)) {
    throw new Error("--git-head must be exactly 40 lowercase hexadecimal characters.");
  }
  return { target, binary, outDir: resolve(outDir), gitHead };
}

const sha256 = data => createHash("sha256").update(data).digest("hex");
const text = file => readFileSync(join(repo, file), "utf8").replace(/\r\n/g, "\n");

function isWindowsExe(data) {
  if (data.length < 64 || data.readUInt16LE(0) !== 0x5a4d) return false;
  const pe = data.readUInt32LE(60);
  if (pe < 64 || pe + 26 > data.length || data.readUInt32LE(pe) !== 0x4550) return false;
  const sections = data.readUInt16LE(pe + 6);
  const optionalSize = data.readUInt16LE(pe + 20);
  const start = pe + 24 + optionalSize;
  if (data.readUInt16LE(pe + 4) !== 0x8664 || (data.readUInt16LE(pe + 22) & 0x2002) !== 2 ||
      optionalSize < 112 || data.readUInt16LE(pe + 24) !== 0x20b ||
      start + 40 * sections > data.length) return false;
  let executable = false;
  for (let i = 0; i < sections; i++) {
    const section = start + i * 40;
    const size = data.readUInt32LE(section + 16);
    if (data.readUInt32LE(section + 20) + size > data.length) return false;
    if (size && (data.readUInt32LE(section + 36) & 0x20000000)) executable = true;
  }
  return executable;
}

function isLinuxExe(data, cpu) {
  if (data.length < 64 || data.readUInt32BE(0) !== 0x7f454c46 ||
      data[4] !== 2 || data[5] !== 1 || data[6] !== 1 ||
      ![2, 3].includes(data.readUInt16LE(16)) ||
      data.readUInt16LE(18) !== (cpu === "x64" ? 62 : 183)) return false;
  const start = Number(data.readBigUInt64LE(32));
  const size = data.readUInt16LE(54);
  const count = data.readUInt16LE(56);
  if (start < 64 || size !== 56 || start + size * count > data.length) return false;

  // Check PT_INTERP, not arbitrary strings that may occur in debug info.
  const loader = cpu === "x64" ? "ld-linux-x86-64.so.2" : "ld-linux-aarch64.so.1";
  let interpreter;
  let executable = false;
  for (let i = 0; i < count; i++) {
    const offset = start + i * size;
    const type = data.readUInt32LE(offset);
    const from = Number(data.readBigUInt64LE(offset + 8));
    const length = Number(data.readBigUInt64LE(offset + 32));
    if (from + length > data.length) return false;
    if (type === 1 && length && (data.readUInt32LE(offset + 4) & 1)) executable = true;
    if (type === 3) {
      if (interpreter !== undefined || length < 2 || data[from + length - 1] !== 0) return false;
      interpreter = data.toString("utf8", from, from + length - 1);
    }
  }
  return executable && interpreter?.startsWith("/") && !interpreter.includes("\0") &&
    interpreter.endsWith(`/${loader}`);
}

// ELF64 SHT_GNU_verneed entries reference names in their linked string table.
// Read these directly so cross-packaging does not depend on the host's readelf.
function glibcRequired(data) {
  const table = Number(data.readBigUInt64LE(40));
  const count = data.readUInt16LE(60);
  const invalid = new Error("Missing or invalid ELF glibc version requirements.");
  if (table < 64 || data.readUInt16LE(58) !== 64 || table + count * 64 > data.length) throw invalid;
  function section(index) {
    if (index >= count) throw invalid;
    const header = table + index * 64;
    const start = Number(data.readBigUInt64LE(header + 24));
    const end = start + Number(data.readBigUInt64LE(header + 32));
    if (end > data.length) throw invalid;
    return data.subarray(start, end);
  }

  const versions = new Set();
  for (let i = 0; i < count; i++) {
    const header = table + i * 64;
    if (data.readUInt32LE(header + 4) !== 0x6ffffffe) continue;
    const needs = section(i);
    const link = data.readUInt32LE(header + 40);
    if (link >= count || data.readUInt32LE(table + link * 64 + 4) !== 3) throw invalid; // SHT_STRTAB
    const strings = section(link);
    for (let offset = 0; ;) {
      if (offset + 16 > needs.length || needs.readUInt16LE(offset) !== 1) throw invalid;
      const entries = needs.readUInt16LE(offset + 2);
      let aux = offset + needs.readUInt32LE(offset + 8);
      if (!entries || aux < offset + 16) throw invalid;
      for (let j = 0; j < entries; j++) {
        if (aux + 16 > needs.length) throw invalid;
        const start = needs.readUInt32LE(aux + 8);
        const end = strings.indexOf(0, start);
        if (end < 0) throw invalid;
        const name = strings.toString("utf8", start, end);
        if (/^GLIBC_\d+\.\d+(?:\.\d+)?$/.test(name)) versions.add(name.slice(6));
        else if (name === "GLIBC_ABI_DT_RELR") versions.add("2.36");
        else if (name.startsWith("GLIBC_")) throw invalid;
        const step = needs.readUInt32LE(aux + 12);
        // A short vn_cnt must not hide a later, higher glibc requirement.
        if (j + 1 === entries ? step !== 0 : step < 16) throw invalid;
        aux += step;
      }
      const next = needs.readUInt32LE(offset + 12);
      if (!next) break;
      if (next < 16) throw invalid;
      offset += next;
    }
  }
  if (!versions.size) throw invalid;
  return [...versions].sort((a, b) => a.localeCompare(b, "en", { numeric: true })).at(-1);
}

function isMacExe(data, cpu) {
  if (data.length < 32 || data.readUInt32LE(0) !== 0xfeedfacf ||
      data.readUInt32LE(4) !== (cpu === "x64" ? 0x01000007 : 0x0100000c) ||
      data.readUInt32LE(12) !== 2) return false;
  const count = data.readUInt32LE(16);
  const end = 32 + data.readUInt32LE(20);
  if (end > data.length) return false;
  let offset = 32;
  let macOS = false;
  let executable = false;
  for (let i = 0; i < count; i++) {
    if (offset + 8 > end) return false;
    const cmd = data.readUInt32LE(offset);
    const size = data.readUInt32LE(offset + 4);
    if (size < 8 || offset + size > end) return false;
    if (cmd === 0x32) { // LC_BUILD_VERSION
      if (size < 24 || data.readUInt32LE(offset + 8) !== 1) return false;
      macOS = true;
    }
    if (cmd === 0x24 && size >= 16) macOS = true; // LC_VERSION_MIN_MACOSX
    if (cmd === 0x19) { // LC_SEGMENT_64
      if (size < 72) return false;
      const from = data.readBigUInt64LE(offset + 40);
      const length = data.readBigUInt64LE(offset + 48);
      if (from + length > BigInt(data.length)) return false;
      if (length && (data.readUInt32LE(offset + 60) & 4)) executable = true;
    }
    offset += size;
  }
  return offset === end && macOS && executable;
}

function readBinary(file, target) {
  const [os, cpu] = target.split("-");
  if (!lstatSync(file).isFile() || relative(join(repo, "vendor", "agent-wrapped.exe"), realpathSync(file)) === "") {
    throw new Error("Pass a freshly built regular file outside vendor.");
  }
  const data = readFileSync(file);
  // Also reject copies of the Windows executable shipped in the original v1.1.2 checkout.
  if (sha256(data) === "4dee90a8d853dec76771a2c1bd3b8f25de5805c7bede278c503ef5e71b3a2900") {
    throw new Error("Refusing the legacy vendor executable. Supply a fresh build.");
  }
  const valid = { win32: isWindowsExe, linux: isLinuxExe, darwin: isMacExe }[os](data, cpu);
  if (!valid) {
    const format = { win32: "PE32+", linux: "ELF64 with a glibc loader", darwin: "thin Mach-O 64" }[os];
    throw new Error(`Expected a ${target} executable (${format}).`);
  }
  return data;
}

// A fixed set of short ASCII paths fits ustar. Set modes here because Windows
// checkouts lose POSIX execute bits and only the launcher should be an npm bin.
function archive(files) {
  const chunks = [];
  for (const [path, content] of Object.entries(files)) {
    const data = Buffer.isBuffer(content) ? content : Buffer.from(content);
    const header = Buffer.alloc(512);
    const octal = (value, length) => value.toString(8).padStart(length, "0");
    header.write(`package/${path}`, 0);
    header.write(path.startsWith("bin/") ? "0000755" : "0000644", 100);
    header.write("0000000\0" + "0000000", 108);
    header.write(octal(data.length, 11), 124);
    header.write("00000000000", 136);
    header.fill(32, 148, 156);
    header.write("0", 156);
    header.write("ustar\0" + "00", 257);
    header.write(octal(header.reduce((sum, byte) => sum + byte, 0), 6) + "\0 ", 148);
    chunks.push(header, data, Buffer.alloc((512 - data.length % 512) % 512));
  }
  chunks.push(Buffer.alloc(1024));
  const tgz = gzipSync(Buffer.concat(chunks), { level: 9 });
  tgz[9] = 255; // No host OS in the gzip header.
  return tgz;
}

function pack({ target, binary, outDir, gitHead }) {
  const root = JSON.parse(text("package.json"));
  const { name, version, license, repository, engines, optionalDependencies } = root;
  if (name !== "@vvittgenstein/agent-wrapped" || !/^\d+\.\d+\.\d+(-[\w.-]+)?$/.test(version) ||
      Object.keys(optionalDependencies).length !== targets.length ||
      targets.some(id => optionalDependencies[`${name}-${id}`] !== version)) {
    throw new Error("Expected five native optionalDependencies pinned to the root package version.");
  }

  const files = { LICENSE: text("LICENSE"), "THIRD_PARTY_NOTICES.md": text("THIRD_PARTY_NOTICES.md") };
  let manifest = root;
  if (target === "root") {
    files["README.md"] = text("README.md");
    files["bin/agent-wrapped.mjs"] = text("bin/agent-wrapped.mjs");
  } else {
    const [os, cpu] = target.split("-");
    const path = os === "win32" ? "bin/agent-wrapped.exe" : "bin/agent-wrapped";
    files[path] = readBinary(binary, target);
    manifest = {
      name: `${name}-${target}`, version, description: `Native executable for ${name} (${target})`,
      license, repository, engines, os: [os], cpu: [cpu],
      ...(os === "linux" && { libc: ["glibc"], glibcRequired: glibcRequired(files[path]) }),
      files: Object.keys(files),
    };
  }
  manifest.gitHead = gitHead;
  files["package.json"] = JSON.stringify(manifest, null, 2) + "\n";
  const tgz = archive(files);
  const filename = `${manifest.name.slice(1).replace("/", "-")}-${version}.tgz`;
  mkdirSync(outDir, { recursive: true });
  writeFileSync(join(outDir, filename), tgz, { flag: "wx" });
  return { name: manifest.name, version, target, filename, sha256: sha256(tgz),
    glibcRequired: manifest.glibcRequired, files: Object.keys(files) };
}

try {
  if (process.argv[2] === "--help") console.log(usage);
  else console.log(JSON.stringify(pack(options(process.argv.slice(2)))));
} catch (error) {
  console.error(`pack-npm: ${error.message}`);
  process.exitCode = 1;
}
