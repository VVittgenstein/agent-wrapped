"""Prepare isolated hosted runners and check native CI artifacts."""

import hashlib
import json
import os
from pathlib import Path
import platform
import re
import struct
import subprocess
import sys
import tarfile


TARGETS = {
    "win32-x64": "x86_64-pc-windows-msvc",
    "linux-x64-gnu": "x86_64-unknown-linux-gnu",
    "linux-arm64-gnu": "aarch64-unknown-linux-gnu",
    "darwin-arm64": "aarch64-apple-darwin",
    "darwin-x64": "x86_64-apple-darwin",
}


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def prepare(label, root):
    system, arch, *_ = label.split("-")
    machine = platform.machine().lower()
    expected = {"x64": ("amd64", "x86_64"), "arm64": ("aarch64", "arm64")}
    rust = output("rustc", "-vV")
    node = output("node", "-p", "process.platform + '-' + process.arch")
    if (sys.platform != system or machine not in expected[arch]
            or os.environ["RUNNER_ARCH"].lower() != arch or node != f"{system}-{arch}"
            or f"host: {TARGETS[label]}" not in rust.splitlines()):
        raise SystemExit(f"Unexpected native host for {label}: {machine}, {node}, {rust}")
    if system == "darwin" and output("sysctl", "-in", "sysctl.proc_translated") == "1":
        raise SystemExit("Rosetta is not a native runner")
    # Win32 local time follows the system zone regardless of the TZ environment.
    if system == "win32" and output("tzutil", "/g") != "UTC":
        raise SystemExit("Win32 tests require a UTC runner")

    home = root / "home"
    home.mkdir(parents=True)
    rustup = Path(output("rustup", "show", "home"))
    binary = "agent-wrapped.exe" if system == "win32" else "agent-wrapped"
    # Map the more specific prefixes last, as required by rustc.
    prefixes = {Path.home(): "/home", rustup: "/rustup", root: "/build", Path.cwd(): "/src"}
    flags = [f"--remap-path-prefix={p}={alias}" for p, alias in prefixes.items()]
    if system == "win32":
        flags.append("-Clink-arg=/PDBALTPATH:%_PDB%")
    env = {
        "CI_ROOT": root, "CI_BINARY": root / "target" / "release" / binary,
        "CI_HOST_HOME": Path.home(), "RUSTUP_HOME": rustup,
        "CARGO_HOME": root / "cargo", "CARGO_TARGET_DIR": root / "target",
        "CARGO_ENCODED_RUSTFLAGS": "\x1f".join(flags),
        "HOME": home, "USERPROFILE": home, "LOCALAPPDATA": home / "local",
        "APPDATA": home / "roaming", "XDG_CACHE_HOME": home / "cache",
    }
    if system != "win32":
        env["CFLAGS"] = " ".join(f"-ffile-prefix-map={p}={alias}" for p, alias in prefixes.items())
    for path in prefixes:
        print(f"::add-mask::{path}")
    with open(os.environ["GITHUB_ENV"], "a", encoding="utf-8") as stream:
        for key, value in env.items():
            print(f"{key}={value}", file=stream)


def glibc_floor(versions):
    # Only version needs of the linked ELF count, not the build host's libc.
    names = re.findall(r"\bName: GLIBC_([\w.]+)", versions)
    numbers = [tuple(map(int, n.split("."))) for n in names if re.fullmatch(r"\d+(\.\d+)+", n)]
    if "ABI_DT_RELR" in names:
        numbers.append((2, 36))
    if not numbers:
        raise SystemExit("Missing GLIBC version requirements")
    return ".".join(map(str, max(numbers)))


def check_paths(data):
    for path in (Path.cwd(), os.environ["RUNNER_TEMP"], os.environ["CI_HOST_HOME"],
                 os.environ["RUSTUP_HOME"]):
        for spelling in {str(path), str(path).replace("\\", "/")}:
            if any(spelling.encode(enc).lower() in data for enc in ("utf-8", "utf-16le")):
                raise SystemExit("A private absolute path remains in a candidate artifact")


def inspect(label, root):
    binary = Path(os.environ["CI_BINARY"])
    data = binary.read_bytes()
    check_paths(data.lower())
    arm = "arm64" in label
    info = {
        "platform": label, "os": platform.platform(), "machine": platform.machine(),
        "image_version": os.getenv("ImageVersion"), "sha256": hashlib.sha256(data).hexdigest(),
        "rust": output("rustc", "-vV"), "cargo": output("cargo", "--version"),
        "node": output("node", "--version"), "python": platform.python_version(),
        "rust_test_timezones": ["UTC"] if sys.platform == "win32" else ["UTC", "America/New_York"],
        "benchmark_timezone": "UTC",
    }
    if label.startswith("win32"):
        pe = struct.unpack_from("<I", data, 60)[0]
        valid = data[:2] == b"MZ" and data[pe:pe+6] == b"PE\0\0\x64\x86"
    elif label.startswith("darwin"):
        valid = output("lipo", "-archs", binary) == ("arm64" if arm else "x86_64")
    else:
        valid = data[:6] == b"\x7fELF\x02\x01" and data[18:20] == (b"\xb7\0" if arm else b"\x3e\0")
        info["glibc_runtime"] = os.confstr("CS_GNU_LIBC_VERSION")
        info["glibc_required"] = glibc_floor(output("readelf", "--version-info", "--wide", binary))
    if not valid:
        raise SystemExit(f"Wrong release executable for {label}")
    report = json.dumps(info, indent=2)
    print(report)
    (root / "runtime.json").write_text(report, encoding="utf-8")


def stage(label, root):
    dest = root / "artifacts"
    dest.mkdir()
    binary = Path(os.environ["CI_BINARY"])
    info = json.loads((root / "runtime.json").read_text(encoding="utf-8"))
    timings = json.loads((root / "utc.json").read_text(encoding="utf-8"))
    if info["platform"] != label or info["sha256"] != hashlib.sha256(binary.read_bytes()).hexdigest():
        raise SystemExit("Release executable changed after inspection")
    if timings["ok"] is not True or timings["iterations"] != 5 or not timings["timings"]:
        raise SystemExit("Incomplete acceptance report")
    if label == "win32-x64" and "baseline" not in timings["png_sha256"]:
        raise SystemExit("Missing Windows baseline")
    for name, report in (("runtime.json", info), ("utc.json", timings)):
        text = json.dumps(report, ensure_ascii=False, indent=2)
        check_paths(text.replace("\\\\", "\\").encode().lower())
        (dest / name).write_text(text + "\n", encoding="utf-8")
    # Keep the Unix executable bit, without retaining owner names or build paths.
    with tarfile.open(dest / "agent-wrapped.tar.gz", "w:gz") as archive:
        entry = tarfile.TarInfo(binary.name)
        entry.size, entry.mode = binary.stat().st_size, 0o755
        with binary.open("rb") as source:
            archive.addfile(entry, source)


if __name__ == "__main__":
    action, platform_label = sys.argv[1:]
    work = Path(os.environ["RUNNER_TEMP"]) / "agent-wrapped"
    {"prepare": prepare, "inspect": inspect, "stage": stage}[action](platform_label, work)
