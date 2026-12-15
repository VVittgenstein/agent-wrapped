// node --test tests/npm.test.mjs (on Node 18.0 use node tests/npm.test.mjs)
// CI requires AGENT_WRAPPED_TEST_BINARY. Local runs may use Node as a mock.
import assert from "node:assert/strict";
import { execFile, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync,
  statSync, writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { gunzipSync } from "node:zlib";

const repo = fileURLToPath(new URL("../", import.meta.url));
const packer = join(repo, "scripts/pack-npm.mjs");
const root = JSON.parse(readFileSync(join(repo, "package.json")));
const targets = ["win32-x64", "linux-x64-gnu", "linux-arm64-gnu", "darwin-x64", "darwin-arm64"];
const host = `${process.platform}-${process.arch}${process.platform === "linux" ? "-gnu" : ""}`;
function nativeBuild(environment) {
  const binary = environment.AGENT_WRAPPED_TEST_BINARY?.trim();
  if (!binary && (environment.CI || environment.GITHUB_ACTIONS)) {
    throw new Error("CI requires AGENT_WRAPPED_TEST_BINARY for the native npx test.");
  }
  return binary ? resolve(binary) : undefined;
}

const realBinary = nativeBuild(process.env);
const temp = realpathSync(tmpdir());
const work = mkdtempSync(join(temp, "agent-wrapped-npm-"));
process.once("exit", () => {
  const path = realpathSync(work);
  assert.equal(dirname(path), temp);
  assert.match(basename(path), /^agent-wrapped-npm-/);
  rmSync(path, { recursive: true, force: true, maxRetries: 3 });
});

// Keep npm offline with a new cache, two empty config paths and a synthetic home.
const env = {
  PATH: process.env.PATH, SystemRoot: process.env.SystemRoot, ComSpec: process.env.ComSpec,
  PATHEXT: process.env.PATHEXT, HOME: work, USERPROFILE: work, TEMP: work, TMP: work,
  TMPDIR: work, APPDATA: work, LOCALAPPDATA: work, npm_config_offline: "true",
  npm_config_cache: join(work, "cache"), npm_config_userconfig: join(work, "user.npmrc"),
  npm_config_globalconfig: join(work, "global.npmrc"), npm_config_update_notifier: "false",
  npm_config_registry: "http://127.0.0.1:9/", npm_config_ignore_scripts: "true",
  npm_config_audit: "false", npm_config_fund: "false",
};

function run(args, cwd = work, input = "") {
  const result = spawnSync(process.execPath, args, { cwd, env, input, encoding: "utf8", timeout: 60000 });
  if (result.error) throw result.error;
  return result;
}

function success(result) {
  assert.equal(result.status, 0, result.stderr || result.stdout);
  return result.stdout.trim();
}

function pack(target, binary, outDir = join(work, "packages"), script = packer, gitHead) {
  const args = [script, "--target", target, "--out-dir", outDir];
  if (binary) args.push("--binary", binary);
  if (gitHead !== undefined) args.push("--git-head", gitHead);
  const info = JSON.parse(success(run(args)));
  const path = join(outDir, info.filename);
  const tgz = readFileSync(path);
  assert.equal(info.target, target);
  assert.equal(info.name, target === "root" ? root.name : `${root.name}-${target}`);
  assert.equal(info.version, root.version);
  assert.equal(info.sha256, createHash("sha256").update(tgz).digest("hex"));

  // Check the stored modes even on Windows, where stat() loses the execute bits.
  const tar = gunzipSync(tgz);
  const files = {};
  for (let pos = 0; pos < tar.length && tar[pos];) {
    const path = tar.toString("utf8", pos, pos + 100).split("\0")[0];
    assert.match(path, /^package\//);
    const name = path.slice(8);
    const mode = parseInt(tar.toString("ascii", pos + 100, pos + 107), 8);
    assert.equal(mode, name.startsWith("bin/") ? 0o755 : 0o644);
    const size = parseInt(tar.toString("ascii", pos + 124, pos + 135), 8);
    pos += 512;
    assert.ok(!Object.hasOwn(files, name));
    files[name] = tar.subarray(pos, pos + size);
    pos += Math.ceil(size / 512) * 512;
  }
  assert.deepEqual(info.files.sort(), Object.keys(files).sort());
  for (const name of ["LICENSE", "THIRD_PARTY_NOTICES.md"]) {
    assert.equal(files[name].toString(), readFileSync(join(repo, name), "utf8").replace(/\r\n/g, "\n"));
  }
  const manifest = JSON.parse(files["package.json"]);
  assert.equal(manifest.name, info.name);
  assert.equal(manifest.version, root.version);
  assert.equal(manifest.gitHead, gitHead);
  assert.equal(info.glibcRequired, manifest.glibcRequired);
  assert.equal(manifest.license, root.license);
  assert.equal(manifest.scripts, undefined);
  assert.deepEqual(manifest.files.slice().sort(), info.files.filter(name => name !== "package.json"));
  return { path, files, manifest, hash: info.sha256 };
}

// Minimal file headers for the packer's format checks. Never execute these bytes.
function fixture(target, musl = false, requirements = ["GLIBC_2.9", "GLIBC_2.10"]) {
  const [os, cpu] = target.split("-");
  const data = Buffer.alloc(os === "linux" ? 1024 : 512);
  if (os === "win32") {
    data.write("MZ");
    data.writeUInt32LE(64, 60);
    data.write("PE", 64);
    data.writeUInt16LE(0x8664, 68);
    data.writeUInt16LE(1, 70);
    data.writeUInt16LE(240, 84);
    data.writeUInt16LE(2, 86);
    data.writeUInt16LE(0x20b, 88);
    data.writeUInt32LE(128, 344);
    data.writeUInt32LE(384, 348);
    data.writeUInt32LE(0x60000020, 364);
  } else if (os === "linux") {
    data.set([0x7f, 69, 76, 70, 2, 1, 1]);
    data.writeUInt16LE(3, 16);
    data.writeUInt16LE(cpu === "x64" ? 62 : 183, 18);
    data.writeUInt32LE(64, 32);
    data.writeUInt16LE(56, 54);
    data.writeUInt16LE(2, 56);
    data.writeUInt32LE(1, 64);
    data.writeUInt32LE(5, 68);
    data.writeUInt32LE(data.length, 96);
    const loader = musl ? "/lib/ld-musl-x86_64.so.1" :
      cpu === "x64" ? "/lib64/ld-linux-x86-64.so.2" : "/lib/ld-linux-aarch64.so.1";
    data.writeUInt32LE(3, 120);
    data.writeUInt32LE(192, 128);
    data.writeUInt32LE(loader.length + 1, 152);
    data.write(loader, 192);
    // ELF section table with a string table and one version dependency.
    data.writeUInt32LE(256, 40);
    data.writeUInt16LE(64, 58);
    data.writeUInt16LE(3, 60);
    data.writeUInt32LE(3, 320 + 4);
    data.writeUInt32LE(512, 320 + 24);
    data.writeUInt32LE(128, 320 + 32);
    data.writeUInt32LE(0x6ffffffe, 384 + 4);
    data.writeUInt32LE(640, 384 + 24);
    data.writeUInt32LE(16 + 16 * requirements.length, 384 + 32);
    data.writeUInt32LE(1, 384 + 40);
    data.writeUInt16LE(1, 640);
    data.writeUInt16LE(requirements.length, 642);
    data.writeUInt32LE(1, 644);
    data.writeUInt32LE(16, 648);
    let cursor = data.write("\0libc.so.6\0GLIBC_99.0\0", 512); // Unreferenced decoy.
    requirements.forEach((name, i) => {
      data.writeUInt32LE(cursor, 656 + 16 * i + 8);
      if (i + 1 < requirements.length) data.writeUInt32LE(16, 656 + 16 * i + 12);
      cursor += data.write(`${name}\0`, 512 + cursor);
    });
  } else {
    data.writeUInt32LE(0xfeedfacf);
    data.writeUInt32LE(cpu === "x64" ? 0x01000007 : 0x0100000c, 4);
    data.writeUInt32LE(2, 12);
    data.writeUInt32LE(2, 16);
    data.writeUInt32LE(96, 20);
    data.writeUInt32LE(0x32, 32);
    data.writeUInt32LE(24, 36);
    data.writeUInt32LE(1, 40);
    data.writeUInt32LE(0x19, 56);
    data.writeUInt32LE(72, 60);
    data.writeUInt32LE(data.length, 104);
    data.writeUInt32LE(5, 116);
  }
  return data;
}

test("root contains only the launcher, metadata and docs, including on CRLF checkouts", () => {
  const first = pack("root", null, join(work, "lf"));
  assert.deepEqual(first.manifest, root);
  assert.deepEqual(root.bin, { "agent-wrapped": "bin/agent-wrapped.mjs" });
  assert.equal(root.engines.node, ">=18.0.0");
  assert.deepEqual(root.optionalDependencies, Object.fromEntries(
    targets.map(id => [`${root.name}-${id}`, root.version])
  ));
  assert.deepEqual(Object.keys(first.files).sort(),
    ["LICENSE", "README.md", "THIRD_PARTY_NOTICES.md", "bin/agent-wrapped.mjs", "package.json"]);
  assert.match(first.files["bin/agent-wrapped.mjs"].toString(), /^#!\/usr\/bin\/env node\n/);
  const checkout = join(work, "crlf");
  for (const name of [...Object.keys(first.files), "scripts/pack-npm.mjs"]) {
    mkdirSync(dirname(join(checkout, name)), { recursive: true });
    writeFileSync(join(checkout, name), readFileSync(join(repo, name), "utf8").replace(/\r?\n/g, "\r\n"));
  }
  mkdirSync(join(checkout, "vendor"));
  writeFileSync(join(checkout, "vendor/agent-wrapped.exe"), fixture("win32-x64"));
  const script = join(checkout, "scripts/pack-npm.mjs");
  assert.equal(pack("root", null, join(work, "output with spaces"), script).hash, first.hash);
  const [summary] = JSON.parse(success(run([cli("npm"), "pack", "--dry-run", "--json"], checkout)));
  assert.deepEqual(summary.files.map(file => file.path).sort(), Object.keys(first.files).sort());
  const legacy = run([script, "--target", "win32-x64", "--binary", "vendor/agent-wrapped.exe",
    "--out-dir", work], checkout);
  assert.equal(legacy.status, 1);
  assert.match(legacy.stderr, /vendor/);
  writeFileSync(join(checkout, "package.json"), JSON.stringify({ ...root, version: "0.0.0" }));
  const stale = run([script, "--target", "root", "--out-dir", join(work, "stale")]);
  assert.equal(stale.status, 1);
  assert.match(stale.stderr, /optionalDependencies/);
});

for (const target of targets) {
  test(`native package and reproducibility for ${target}`, () => {
    const [os, cpu] = target.split("-");
    const binary = join(work, `input ${target}`);
    writeFileSync(binary, fixture(target), { mode: 0o644 });
    const { manifest, files, hash } = pack(target, binary);
    assert.equal(pack(target, binary, join(work, "repeat")).hash, hash);
    const name = os === "win32" ? "bin/agent-wrapped.exe" : "bin/agent-wrapped";
    assert.deepEqual(manifest.os, [os]);
    assert.deepEqual(manifest.cpu, [cpu]);
    assert.deepEqual(manifest.libc, os === "linux" ? ["glibc"] : undefined);
    assert.equal(manifest.glibcRequired, os === "linux" ? "2.10" : undefined);
    assert.equal(manifest.bin, undefined);
    assert.deepEqual(Object.keys(files).sort(), ["LICENSE", "THIRD_PARTY_NOTICES.md", name, "package.json"]);
    assert.deepEqual(files[name], fixture(target));
  });
}

test("an explicit gitHead is reproducible in the root and all native packages", () => {
  const sha = createHash("sha1").update("synthetic commit").digest("hex");
  for (const target of ["root", ...targets]) {
    const binary = target === "root" ? null : join(work, `git-input-${target}`);
    if (binary) writeFileSync(binary, fixture(target));
    const first = pack(target, binary, join(work, "git-head"), packer, sha);
    assert.equal(pack(target, binary, join(work, "git-repeat"), packer, sha).hash, first.hash);
  }
});

test("invalid, missing or repeated --git-head fails before writing an archive", () => {
  const out = join(work, "invalid-git-head");
  const sha = "ab".repeat(20);
  for (const args of [[], [sha.slice(1)], [sha + "a"], [sha.toUpperCase()], ["g".repeat(40)],
    [" " + sha], [sha, "--git-head", sha]]) {
    const result = run([packer, "--target", "root", "--out-dir", out, "--git-head", ...args]);
    assert.equal(result.status, 1);
    assert.match(result.stderr, /--git-head/);
  }
  assert.equal(existsSync(out), false);
});

test("Linux records linked glibc requirements and rejects missing version information", () => {
  const binary = join(work, "relr");
  const target = "linux-arm64-gnu";
  writeFileSync(binary, fixture(target, false, ["GLIBC_2.2.5", "GLIBC_ABI_DT_RELR"]));
  assert.equal(pack(target, binary, join(work, "abi")).manifest.glibcRequired, "2.36");
  writeFileSync(binary, fixture(target, false, ["GCC_3.0"]));
  const result = run([packer, "--target", target, "--binary", binary, "--out-dir", work]);
  assert.equal(result.status, 1);
  assert.match(result.stderr, /glibc version requirements/);
});

test("ELF version chains cannot silently lower the required glibc version", () => {
  const input = join(work, "version-chain");
  const out = join(work, "rejected-chain");
  for (const target of ["linux-x64-gnu", "linux-arm64-gnu"]) {
    const data = fixture(target, false, ["GLIBC_2.17", "GLIBC_2.38"]);
    writeFileSync(input, data);
    assert.equal(pack(target, input, join(work, "valid-chain")).manifest.glibcRequired, "2.38");
    for (const corrupt of [
      bytes => bytes.writeUInt16LE(1, 642),      // vn_cnt hides the second requirement
      bytes => bytes.writeUInt32LE(0, 656 + 12), // premature end of the auxiliary chain
      bytes => bytes.writeUInt32LE(1, 320 + 4),  // linked section is SHT_PROGBITS
    ]) {
      const invalid = Buffer.from(data);
      corrupt(invalid);
      writeFileSync(input, invalid);
      const result = run([packer, "--target", target, "--binary", input, "--out-dir", out]);
      assert.equal(result.status, 1);
      assert.match(result.stderr, /invalid ELF glibc version requirements/);
      assert.equal(existsSync(out), false);
    }
  }
});

test("reject invalid targets, wrong formats or CPUs, musl, truncated data and implicit inputs", () => {
  const out = join(work, "invalid");
  const binary = join(work, "bad");
  const wrongPE = fixture("win32-x64");
  wrongPE.writeUInt16LE(0xaa64, 68);
  const ios = fixture("darwin-arm64");
  ios.writeUInt32LE(2, 40);
  for (const [target, data] of [
    ["linux-x64", fixture("linux-x64-gnu")], ["win32-x64", wrongPE],
    ["linux-x64-gnu", fixture("linux-arm64-gnu")], ["linux-x64-gnu", fixture("linux-x64-gnu", true)],
    ["darwin-arm64", fixture("darwin-x64")], ["darwin-arm64", fixture("linux-arm64-gnu")],
    ["darwin-arm64", ios], ["root", fixture("win32-x64")],
    ...targets.map(id => [id, fixture(id).subarray(0, 400)]),
  ]) {
    writeFileSync(binary, data);
    const result = run([packer, "--target", target, "--binary", binary, "--out-dir", out]);
    assert.equal(result.status, 1, target);
    assert.match(result.stderr, /Expected|--target/);
  }
  assert.equal(run([packer, "--target", "win32-x64", "--out-dir", out]).status, 1);
  assert.equal(existsSync(out), false);
});

test("launcher selects only the matching optional package and explains unsupported systems", () => {
  const dir = join(work, "selection");
  mkdirSync(join(dir, "bin"), { recursive: true });
  copyFileSync(join(repo, "bin/agent-wrapped.mjs"), join(dir, "bin/agent-wrapped.mjs"));
  writeFileSync(join(dir, "package.json"), JSON.stringify(root));
  mkdirSync(join(dir, "vendor"));
  writeFileSync(join(dir, "vendor/agent-wrapped.exe"), "unused");
  writeFileSync(join(dir, "platform.cjs"), `
    const [platform, arch, glibcVersionRuntime] = process.argv.slice(2);
    Object.defineProperty(process, "platform", { value: platform });
    Object.defineProperty(process, "arch", { value: arch });
    process.report.getReport = () => ({ header: { glibcVersionRuntime } });
  `);
  function error(...args) {
    const result = run(["-r", "./platform.cjs", "bin/agent-wrapped.mjs", ...args], dir);
    assert.equal(result.status, 1);
    return result.stderr;
  }
  for (const target of targets) {
    const [os, cpu] = target.split("-");
    const message = error(os, cpu, "2.31");
    assert.equal(message.trim(),
      `agent-wrapped: Missing ${root.name}-${target}@${root.version}. Reinstall ${root.name} with --include=optional.`);
  }
  assert.match(error("linux", "arm64"), /glibc.*musl/);
  assert.match(error("win32", "arm64"), /Unsupported platform/);
  assert.match(error("linux", "ia32"), /Unsupported platform/);
  assert.match(error("freebsd", "x64"), /Unsupported platform/);

  const name = `${root.name}-linux-x64-gnu`;
  const pkgDir = join(dir, "node_modules", name);
  mkdirSync(pkgDir, { recursive: true });
  const pkg = { name, version: root.version, os: ["linux"], cpu: ["x64"], libc: ["glibc"], glibcRequired: "2.31" };
  for (const patch of [{ version: `${root.version}0` }, { cpu: ["arm64"] }, { libc: ["musl"] },
    { name: "other" }, { glibcRequired: undefined }, { glibcRequired: "unknown" }]) {
    writeFileSync(join(pkgDir, "package.json"), JSON.stringify({ ...pkg, ...patch }));
    assert.match(error("linux", "x64", "2.31"), /Incompatible native package/);
  }
  writeFileSync(join(pkgDir, "package.json"), JSON.stringify(pkg));
  assert.match(error("linux", "x64", "2.9"), /requires glibc 2\.31 or newer\. Detected glibc 2\.9/);
  assert.match(error("linux", "x64", "2.31"), /Missing native binary/);
  assert.match(error("linux", "x64", "2.40"), /Missing native binary/);
});

function cli(name) {
  const bin = dirname(process.execPath);
  const file = `${name}-cli.js`;
  const path = [
    join(bin, "node_modules/npm/bin", file), resolve(bin, "../lib/node_modules/npm/bin", file),
    resolve(bin, "../share/nodejs/npm/bin", file),
  ].find(existsSync);
  assert.ok(path, `Cannot find ${file} next to Node.js`);
  return path;
}

function install(binary, dir) {
  mkdirSync(dir);
  writeFileSync(join(dir, "package.json"), JSON.stringify({ private: true }));
  const main = pack("root", null, dir);
  const native = pack(host, binary, dir);
  success(run([cli("npm"), "install", "--offline", "--ignore-scripts", "--no-package-lock",
    "--include=optional", main.path, native.path], dir));
  const path = join(dir, "node_modules", native.manifest.name, "bin",
    process.platform === "win32" ? "agent-wrapped.exe" : "agent-wrapped");
  if (process.platform !== "win32") assert.ok(statSync(path).mode & 0o100);
  return path;
}

test("offline npm install, scoped npx and installed launcher preserve native command behavior", () => {
  const dir = join(work, "mock install");
  const binary = join(work, "mock");
  writeFileSync(binary, fixture(host));
  const installed = install(binary, dir);
  assert.deepEqual(readFileSync(installed), fixture(host));
  // Replace the inert header with the local Node executable only in this temporary install.
  copyFileSync(process.execPath, installed);
  writeFileSync(join(dir, "probe.cjs"), `
    console.log(JSON.stringify(process.argv.slice(2)));
    if (process.argv[2] === "--probe") {
      console.error(require("node:fs").readFileSync(0, "utf8"));
      process.exitCode = 37;
    }
  `);
  const npx = run([cli("npx"), "--offline", root.name, "probe.cjs", "two words", "--json-timings"], dir);
  assert.deepEqual(JSON.parse(success(npx)), ["two words", "--json-timings"]);
  const args = ["--probe", "", "one two", "&", "--no-clipboard"];
  const entry = join(dir, "node_modules", root.name, root.bin["agent-wrapped"]);
  const child = run([entry, "probe.cjs", ...args], dir, "test input");
  assert.equal(child.status, 37, child.stderr);
  assert.deepEqual(JSON.parse(child.stdout), args);
  assert.equal(child.stderr.trim(), "test input");
  if (process.platform !== "win32") {
    assert.equal(run([entry, "-e", "process.kill(process.pid, 'SIGTERM')"], dir).signal, "SIGTERM");
  }
});

// Serve only the local tarballs. npm may read every manifest, but it should
// download and install exactly the root and the current host's native package.
async function firstNpx(binary) {
  const dir = join(work, "empty");
  const cache = join(work, "first-cache");
  const out = join(work, "registry");
  mkdirSync(dir);
  const packages = new Map();
  const archives = new Map();
  const downloads = new Set();
  for (const id of ["root", ...targets]) {
    let file;
    if (id === host) file = binary;
    else if (id !== "root") {
      file = join(work, `inert-${id}`);
      writeFileSync(file, fixture(id));
    }
    const { path, manifest } = pack(id, file, out);
    const archive = readFileSync(path);
    const integrity = `sha512-${createHash("sha512").update(archive).digest("base64")}`;
    const url = `/-/${basename(path)}`;
    packages.set(`/${manifest.name}`, { manifest, integrity, url });
    archives.set(url, { archive, name: manifest.name });
  }
  const server = createServer((request, response) => {
    const key = decodeURIComponent(request.url.split("?")[0]);
    const pkg = packages.get(key);
    const tar = archives.get(key);
    if (request.method === "GET" && pkg) {
      const { manifest, url, integrity } = pkg;
      const { name, version } = manifest;
      const dist = { tarball: `${origin}${url}`, integrity };
      response.writeHead(200, { "content-type": "application/json" });
      response.end(JSON.stringify({ name, "dist-tags": { latest: version },
        versions: { [version]: { ...manifest, dist } } }));
    } else if (request.method === "GET" && tar) {
      downloads.add(tar.name);
      response.writeHead(200, { "content-type": "application/octet-stream", "content-length": tar.archive.length });
      response.end(tar.archive);
    } else {
      response.writeHead(404).end();
    }
  });
  await new Promise((ready, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", ready);
  });
  const origin = `http://127.0.0.1:${server.address().port}`;
  try {
    const isolated = {
      ...env, npm_config_offline: "false", npm_config_registry: `${origin}/`, npm_config_cache: cache,
      npm_config_prefix: join(work, "prefix"), npm_config_fetch_retries: "0",
      npm_config_proxy: "http://127.0.0.1:9", npm_config_https_proxy: "http://127.0.0.1:9",
      npm_config_noproxy: "127.0.0.1", NO_PROXY: "127.0.0.1",
    };
    assert.deepEqual(readdirSync(dir), []);
    assert.equal(existsSync(cache), false);
    const args = [cli("npx"), "-y", `${root.name}@${root.version}`, "--version"];
    const { stdout } = await promisify(execFile)(process.execPath, args,
      { cwd: dir, env: isolated, timeout: 90000, windowsHide: true });
    const native = `${root.name}-${host}`;
    assert.deepEqual(downloads, new Set([root.name, native]));
    const npxCache = join(cache, "_npx");
    const entries = readdirSync(npxCache);
    assert.equal(entries.length, 1);
    const modules = join(npxCache, entries[0], "node_modules");
    const scoped = join(modules, root.name.split("/")[0]);
    assert.deepEqual(readdirSync(scoped).sort(), [basename(root.name), basename(native)]);
    for (const name of [root.name, native]) {
      const installed = JSON.parse(readFileSync(join(modules, name, "package.json")));
      assert.equal(installed.name, name);
      assert.equal(installed.version, root.version);
    }
    const installed = join(modules, native, "bin", process.platform === "win32" ? "agent-wrapped.exe" : "agent-wrapped");
    const digest = file => createHash("sha256").update(readFileSync(file)).digest("hex");
    assert.equal(digest(installed), digest(binary));
    return stdout.replaceAll("\r\n", "\n");
  } finally {
    await new Promise(done => server.close(done));
  }
}

test("CI cannot fall back to the Node mock when a build path is missing", () => {
  assert.throws(() => nativeBuild({ CI: "true" }), /CI requires AGENT_WRAPPED_TEST_BINARY/);
  assert.throws(() => nativeBuild({ GITHUB_ACTIONS: "true", AGENT_WRAPPED_TEST_BINARY: "  " }),
    /CI requires AGENT_WRAPPED_TEST_BINARY/);
  assert.equal(nativeBuild({}), undefined);
});

test(`first npx selects ${host} from loopback (${realBinary ? "native build" : "Node mock"})`, async () => {
  const output = await firstNpx(realBinary ?? process.execPath);
  assert.equal(output, realBinary ? `agent-wrapped v${root.version}\n` : `${process.version}\n`);
});
