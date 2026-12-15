"""Verify a published release in a clean install on each native runner."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

from ci_native import TARGETS


REPO = Path(__file__).resolve().parents[1]
NAME = "@vvittgenstein/agent-wrapped"


def manifest(directory):
    return json.loads((directory / "package.json").read_text(encoding="utf-8"))


def installed_binary(modules, target, version):
    native = f"{NAME}-{target}"
    expected = modules / native / "package.json"
    if set(modules.rglob(f"{NAME}-*/package.json")) != {expected}:
        raise SystemExit(f"Expected exactly one native package, {native}")
    for name in (NAME, native):
        package = manifest(modules / name)
        if package["name"] != name or package["version"] != version:
            raise SystemExit(f"Expected {name}@{version}")
    pins = {f"{NAME}-{label}": version for label in TARGETS}
    if manifest(modules / NAME)["optionalDependencies"] != pins:
        raise SystemExit("Published platform dependencies differ from the release")
    binary = expected.parent / "bin" / ("agent-wrapped.exe" if target == "win32-x64" else "agent-wrapped")
    if binary.is_symlink() or not binary.is_file() or not os.access(binary, os.X_OK):
        raise SystemExit(f"Missing or non-executable binary for {target}")
    return binary


def verify(target, work):
    release = manifest(REPO)
    version = release["version"]
    if release["name"] != NAME or version != "1.2.0":
        raise SystemExit("Expected the 1.2.0 release manifest on main")

    keep = ("PATH", "SystemRoot", "WINDIR", "ComSpec", "PATHEXT")
    env = {key: os.environ[key] for key in keep if key in os.environ}
    for key in ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "TMPDIR", "TMP", "TEMP"):
        env[key] = str(work)
    env.update(
        TZ="UTC", npm_config_registry="https://registry.npmjs.org/",
        npm_config_cache=str(work / "cache"), npm_config_userconfig=str(work / "user.npmrc"),
        npm_config_globalconfig=str(work / "global.npmrc"), npm_config_ignore_scripts="true",
        npm_config_update_notifier="false", npm_config_audit="false", npm_config_fund="false",
    )
    node = Path(shutil.which("node")).resolve()
    host = subprocess.check_output(
        [node, "-p", "process.platform + '-' + process.arch"], cwd=work, env=env, text=True
    ).strip()
    if host != target.removesuffix("-gnu") or os.environ["RUNNER_ARCH"].lower() != target.split("-")[1]:
        raise SystemExit(f"Unexpected host {host} for {target}")

    # Use Node's JS entry points directly, including on Windows with .cmd shims.
    paths = (node.parent, node.parent.parent / "lib", node.parent.parent / "share/nodejs")
    cli = next(p / "node_modules/npm/bin" for p in paths if (p / "node_modules/npm/bin/npm-cli.js").is_file())
    (work / "package.json").write_text('{"private":true}\n', encoding="utf-8")
    subprocess.run(
        [node, cli / "npm-cli.js", "install", "--include=optional", "--no-package-lock",
         "--no-save", f"{NAME}@{version}"], cwd=work, env=env, check=True,
    )
    binary = installed_binary(work / "node_modules", target, version)

    # A separate empty cache prevents npx from reinstalling a missing package.
    env["npm_config_cache"] = str(work / "npx-cache")
    output = subprocess.check_output(
        [node, cli / "npx-cli.js", "--offline", "--yes=false", NAME, "--version"],
        cwd=work, env=env, text=True,
    )
    if output != f"agent-wrapped v{version}\n":
        raise SystemExit("Unexpected npx --version output")
    print(f"Verified {NAME}@{version} and {NAME}-{target}@{version}", flush=True)
    subprocess.run(
        [sys.executable, "-B", REPO / "tests/cross_platform.py", "--binary", binary],
        cwd=work, env=env, check=True,
    )


if __name__ == "__main__":
    with TemporaryDirectory(prefix="verify-npm-", dir=os.environ["RUNNER_TEMP"]) as tmp:
        verify(sys.argv[1], Path(tmp))
