"""Windows Credential Manager helper and pure in-memory npm publisher for agent-wrapped.

Credential storage specification:
  TargetName : NPM/Publish-Token
  UserName   : npm
  Type       : CRED_TYPE_GENERIC (1)
  Persist    : CRED_PERSIST_LOCAL_MACHINE (2)
  Encoding   : UTF-16LE (DPAPI encrypted by Windows for the current local account)

The token is read directly into Python process memory and passed to child node.exe
invocations of npm-cli.js via the environment variable:
  npm_config_//registry.npmjs.org/:_authToken

Zero .npmrc files are created or modified on disk, and all stdout, stderr, and error
messages scrub any occurrence of the token value before output.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

from contextlib import suppress
import ctypes
from ctypes import wintypes
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import queue
import re
import shutil
import stat
import subprocess
import tarfile
import tempfile
import threading
import urllib.error
import urllib.parse
import urllib.request
from typing import Any

VERSION = "1.0.0"
DEFAULT_TARGET = "NPM/Publish-Token"
DEFAULT_USERNAME = "npm"
DEFAULT_COMMENT = "npm granular publish token, saved by npm_publish.py"
DEFAULT_REGISTRY_ORIGIN = "https://registry.npmjs.org"

CRED_TYPE_GENERIC = 1
CRED_PERSIST_LOCAL_MACHINE = 2
ERROR_NOT_FOUND = 1168
UOI_NAME = 2
FILETIME_EPOCH_DIFF_TICKS = 116444736000000000

EXIT_OK = 0
EXIT_FAILED = 1
EXIT_USAGE = 2

HTTP_TIMEOUT_SECONDS = 20.0
STDIN_IDLE_SECONDS = 15.0

SCRIPT_PATH = Path(__file__).resolve()
SCRIPTS_DIR = SCRIPT_PATH.parent
REPO_ROOT = SCRIPTS_DIR.parent
CMD_PATH = SCRIPTS_DIR / "npm_publish.cmd"

CRED_TARGET_RE = re.compile(r"^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$")
NPM_USERNAME_RE = re.compile(r"^[a-z0-9](?:[a-z0-9._-]{0,62}[a-z0-9])?$")
NPM_TAG_RE = re.compile(r"^[A-Za-z0-9._-]+$")
SCOPED_PKG_RE = re.compile(r"^@([a-z0-9._-]+)/([a-z0-9._-]+)$")

ROOT_PACKAGE_FILES = frozenset({
    "package.json",
    "bin/agent-wrapped.mjs",
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
    "README.md",
})
NATIVE_TARGETS = (
    "win32-x64",
    "linux-x64-gnu",
    "linux-arm64-gnu",
    "darwin-x64",
    "darwin-arm64",
)
NATIVE_PACKAGE_BASES = frozenset(f"agent-wrapped-{target}" for target in NATIVE_TARGETS)
NATIVE_TARGET_SPECS = {
    "win32-x64": ("win32", "x64", None, "bin/agent-wrapped.exe"),
    "linux-x64-gnu": ("linux", "x64", "glibc", "bin/agent-wrapped"),
    "linux-arm64-gnu": ("linux", "arm64", "glibc", "bin/agent-wrapped"),
    "darwin-x64": ("darwin", "x64", None, "bin/agent-wrapped"),
    "darwin-arm64": ("darwin", "arm64", None, "bin/agent-wrapped"),
}
LEGACY_VENDOR_EXECUTABLE_SHA256 = (
    "4dee90a8d853dec76771a2c1bd3b8f25de5805c7bede278c503ef5e71b3a2900"
)
PACKAGE_VERSION_RE = re.compile(r"^\d+\.\d+\.\d+(?:-[\w.-]+)?$")

SENSITIVE_JSON_KEYS = frozenset({
    "token",
    "authtoken",
    "_authtoken",
    "npm_token",
    "authorization",
    "secret",
    "password",
})

FORBIDDEN_TOKEN_PREFIXES = (
    "npm_token=",
    "node_auth_token=",
    "_authtoken=",
    "authtoken=",
    "authorization:",
    "bearer ",
    "//registry.npmjs.org/:_authtoken=",
)

USAGE_TEXT = f"""npm_publish {VERSION}: Windows Credential Manager and pure in-memory npm publish helper.

Credential target: {DEFAULT_TARGET} (Generic Windows Credential, UTF-16LE DPAPI)

Commands:
  store [--allow-bridge]
      Open a topmost masked Tkinter prompt on the interactive Default desktop
      and store the npm Granular Access Token in Windows Credential Manager.
  status
      Inspect credential metadata (existence, length, timestamp) without exposing
      any token characters.
  delete
      Remove the credential entry from Windows Credential Manager.
  whoami [--sync-scope] [--pkg-dir DIR]
      Verify the stored token against GET /-/whoami and optionally update
      package.json ("@<username>/agent-wrapped") and README.md to match.
  pack-check [--pkg-dir DIR | --package-tarball FILE] [--allow-missing-binary]
      Validate package contents and platform executables without credentials.
  publish [--dry-run] [--tag TAG] [--skip-whoami]
          [--pkg-dir DIR | --package-tarball FILE]
      Verify package contents and scope, inject the token purely
      in child process memory, and run npm publish --access public.
  stage [--dry-run] [--tag TAG] [--skip-whoami] [--pkg-dir DIR]
      Run npm stage publish --access public with pure in-memory token injection
      for npm staged publishing.
      Both dry runs use offline mode and skip credentials and account checks.
      Command-line OTPs are disabled because process arguments can be inspected.
  help | version

Exit codes:
  0  Success
  1  Runtime, network, or npm execution failure
  2  Usage, validation, environment isolation, or missing-credential error
"""


class PublishHelperError(Exception):
    code = EXIT_FAILED


class UsageError(PublishHelperError):
    code = EXIT_USAGE


# ------------------------------------------------ Windows Credential Manager


if os.name == "nt":

    class FILETIME(ctypes.Structure):
        _fields_ = [
            ("dwLowDateTime", wintypes.DWORD),
            ("dwHighDateTime", wintypes.DWORD),
        ]

    class CREDENTIALW(ctypes.Structure):
        _fields_ = [
            ("Flags", wintypes.DWORD),
            ("Type", wintypes.DWORD),
            ("TargetName", wintypes.LPWSTR),
            ("Comment", wintypes.LPWSTR),
            ("LastWritten", FILETIME),
            ("CredentialBlobSize", wintypes.DWORD),
            ("CredentialBlob", ctypes.POINTER(ctypes.c_ubyte)),
            ("Persist", wintypes.DWORD),
            ("AttributeCount", wintypes.DWORD),
            ("Attributes", ctypes.c_void_p),
            ("TargetAlias", wintypes.LPWSTR),
            ("UserName", wintypes.LPWSTR),
        ]

    PCREDENTIALW = ctypes.POINTER(CREDENTIALW)

    _advapi32 = ctypes.WinDLL("advapi32", use_last_error=True)
    _advapi32.CredWriteW.argtypes = [PCREDENTIALW, wintypes.DWORD]
    _advapi32.CredWriteW.restype = wintypes.BOOL
    _advapi32.CredReadW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        ctypes.POINTER(PCREDENTIALW),
    ]
    _advapi32.CredReadW.restype = wintypes.BOOL
    _advapi32.CredDeleteW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD]
    _advapi32.CredDeleteW.restype = wintypes.BOOL
    _advapi32.CredFree.argtypes = [ctypes.c_void_p]
    _advapi32.CredFree.restype = None


def _require_windows_credman() -> None:
    if os.name != "nt":
        raise PublishHelperError("Windows Credential Manager is only available on Windows.")


def filetime_to_iso(ft: Any) -> str | None:
    ticks = (int(ft.dwHighDateTime) << 32) | int(ft.dwLowDateTime)
    if ticks <= FILETIME_EPOCH_DIFF_TICKS:
        return None
    seconds = (ticks - FILETIME_EPOCH_DIFF_TICKS) / 10_000_000.0
    return (
        datetime.fromtimestamp(seconds, tz=timezone.utc)
        .strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3]
        + "Z"
    )


def resolve_target() -> tuple[str, bool]:
    override = os.environ.get("NPM_PUBLISH_TEST_CRED_TARGET", "").strip()
    if not override:
        return DEFAULT_TARGET, False
    if not CRED_TARGET_RE.fullmatch(override):
        raise UsageError(
            "NPM_PUBLISH_TEST_CRED_TARGET must match <Service>/<Name> using ASCII letters, digits, '.', '_', or '-'."
        )
    is_test = override.casefold() != DEFAULT_TARGET.casefold()
    return override, is_test


def resolve_registry_origin(is_test_target: bool) -> tuple[str, bool]:
    override = os.environ.get("NPM_PUBLISH_TEST_REGISTRY_URL", "").strip()
    if not override:
        return DEFAULT_REGISTRY_ORIGIN, False
    if not is_test_target:
        raise UsageError(
            "NPM_PUBLISH_TEST_REGISTRY_URL is permitted only when NPM_PUBLISH_TEST_CRED_TARGET selects a non-default test target."
        )
    cleaned = override.rstrip("/")
    parsed = urllib.parse.urlparse(cleaned)
    host = (parsed.hostname or "").lower()
    if (
        parsed.scheme != "http"
        or host not in ("127.0.0.1", "localhost")
        or parsed.port is None
        or parsed.username is not None
        or parsed.password is not None
        or parsed.path not in ("", "/")
        or parsed.query
        or parsed.fragment
    ):
        raise UsageError(
            "NPM_PUBLISH_TEST_REGISTRY_URL only allows loopback origins http://127.0.0.1:<port> or http://localhost:<port>."
        )
    return f"http://{host}:{parsed.port}", True


def resolve_pkg_dir(raw_pkg_dir: str | None = None) -> Path:
    candidate_raw = raw_pkg_dir
    if candidate_raw is None:
        env_dir = os.environ.get("NPM_PUBLISH_TEST_PKG_DIR", "").strip()
        candidate_raw = env_dir if env_dir else None
    pkg_dir = Path(candidate_raw).resolve() if candidate_raw else REPO_ROOT
    if not pkg_dir.is_dir():
        raise UsageError(f"Package directory does not exist: {pkg_dir}")
    if not (pkg_dir / "package.json").is_file():
        raise UsageError(f"package.json was not found in directory: {pkg_dir}")
    return pkg_dir


def resolve_package_tarball(raw_path: str) -> Path:
    tarball = Path(raw_path).absolute()
    try:
        info = tarball.lstat()
    except OSError:
        raise UsageError(f"Package tarball does not exist: {tarball}") from None
    if not stat.S_ISREG(info.st_mode):
        raise UsageError(f"Package tarball must be a regular file: {tarball}")
    return tarball


def redact_text(text: str | None, secret: str | None) -> str | None:
    if text is None or not secret:
        return text
    pattern = re.compile(re.escape(secret), re.IGNORECASE)
    return pattern.sub("[REDACTED]", text)


def sanitize_obj(obj: Any, secret: str | None = None) -> Any:
    if isinstance(obj, dict):
        out: dict[str, Any] = {}
        for k, v in obj.items():
            key_str = str(k)
            if key_str.lower() in SENSITIVE_JSON_KEYS:
                continue
            safe_key = redact_text(key_str, secret) or key_str
            out[safe_key] = sanitize_obj(v, secret)
        return out
    if isinstance(obj, list):
        return [sanitize_obj(item, secret) for item in obj]
    if isinstance(obj, str):
        return redact_text(obj, secret)
    return obj


def validate_npm_token(raw: str) -> tuple[str, str]:
    """Validate an npm token string. Returns (token, error_message)."""
    if not raw:
        return ("", "Token input is empty. Paste the npm Granular Access Token value.")
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in raw):
        if any(ch in ("\r", "\n", "\t") for ch in raw):
            return ("", "Token contains whitespace, tab, or newline characters.")
        return ("", "Token contains ASCII control characters.")
    if any(ch.isspace() for ch in raw):
        return ("", "Token contains leading, trailing, or internal whitespace.")
    if any(ord(ch) > 0x7E for ch in raw):
        return ("", "Token contains non-ASCII characters.")
    if '"' in raw or "'" in raw:
        return ("", "Token contains quote characters. Paste only the raw token value.")
    lower = raw.lower()
    for prefix in FORBIDDEN_TOKEN_PREFIXES:
        if lower.startswith(prefix):
            return (
                "",
                "Paste only the raw token value without variable names, .npmrc keys, or Bearer prefixes.",
            )
    if "=" in raw or ":" in raw:
        return (
            "",
            "Paste only the raw token value without assignment or header punctuation.",
        )
    if len(raw) < 12:
        return ("", "Token length is too short for an npm access token.")
    return (raw, "")


def cred_write(
    secret: str,
    target: str | None = None,
    username: str = DEFAULT_USERNAME,
    comment: str = DEFAULT_COMMENT,
) -> None:
    _require_windows_credman()
    tgt = target if target is not None else resolve_target()[0]
    cleaned, err = validate_npm_token(secret)
    if err:
        raise UsageError(err)
    blob = cleaned.encode("utf-16-le")
    buf = (ctypes.c_ubyte * len(blob)).from_buffer_copy(blob)
    cred = CREDENTIALW()
    cred.Type = CRED_TYPE_GENERIC
    cred.TargetName = tgt
    cred.Comment = comment
    cred.CredentialBlobSize = len(blob)
    cred.CredentialBlob = ctypes.cast(buf, ctypes.POINTER(ctypes.c_ubyte))
    cred.Persist = CRED_PERSIST_LOCAL_MACHINE
    cred.UserName = username
    if not _advapi32.CredWriteW(ctypes.byref(cred), 0):
        raise ctypes.WinError(ctypes.get_last_error())


def cred_read_full(target: str | None = None) -> tuple[str, dict[str, Any]] | None:
    _require_windows_credman()
    tgt = target if target is not None else resolve_target()[0]
    ptr = PCREDENTIALW()
    if not _advapi32.CredReadW(tgt, CRED_TYPE_GENERIC, 0, ctypes.byref(ptr)):
        err = ctypes.get_last_error()
        if err == ERROR_NOT_FOUND:
            return None
        raise ctypes.WinError(err)
    try:
        c = ptr.contents
        raw_bytes = (
            ctypes.string_at(c.CredentialBlob, c.CredentialBlobSize)
            if c.CredentialBlobSize > 0 and c.CredentialBlob
            else b""
        )
        secret = raw_bytes.decode("utf-16-le")
        meta = {
            "target": c.TargetName or tgt,
            "username": c.UserName or "",
            "type": int(c.Type),
            "persist": int(c.Persist),
            "comment": c.Comment or "",
            "blob_bytes": int(c.CredentialBlobSize),
            "char_length": len(secret),
            "last_written": filetime_to_iso(c.LastWritten),
        }
        return secret, meta
    finally:
        _advapi32.CredFree(ptr)


def load_token_or_error(target: str | None = None) -> str:
    tgt = target if target is not None else resolve_target()[0]
    entry = cred_read_full(tgt)
    if entry is None:
        raise UsageError(
            f'Credential {tgt} was not found in Windows Credential Manager. '
            f'Run in Windows Terminal: & "{CMD_PATH}" store'
        )
    secret, _meta = entry
    cleaned, err = validate_npm_token(secret)
    if err:
        raise UsageError(f"Stored credential {tgt} failed validation: {err}")
    return cleaned


def cred_delete(target: str | None = None) -> bool:
    _require_windows_credman()
    tgt = target if target is not None else resolve_target()[0]
    if _advapi32.CredDeleteW(tgt, CRED_TYPE_GENERIC, 0):
        return True
    err = ctypes.get_last_error()
    if err == ERROR_NOT_FOUND:
        return False
    raise ctypes.WinError(err)


# --------------------------------------------------- Interactive Desktop Guard


def store_terminal_command() -> str:
    return f'& "{CMD_PATH}" store'


def get_current_desktop_name() -> str:
    override = os.environ.get("NPM_PUBLISH_TEST_DESKTOP_NAME", "").strip()
    if override:
        return override
    if os.name != "nt":
        return ""
    try:
        user32 = ctypes.WinDLL("user32", use_last_error=True)
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        user32.GetThreadDesktop.argtypes = [wintypes.DWORD]
        user32.GetThreadDesktop.restype = wintypes.HANDLE
        user32.GetUserObjectInformationW.argtypes = [
            wintypes.HANDLE,
            ctypes.c_int,
            ctypes.c_void_p,
            wintypes.DWORD,
            ctypes.POINTER(wintypes.DWORD),
        ]
        user32.GetUserObjectInformationW.restype = wintypes.BOOL
        tid = kernel32.GetCurrentThreadId()
        hdesk = user32.GetThreadDesktop(tid)
        if not hdesk:
            return ""
        needed = wintypes.DWORD(0)
        user32.GetUserObjectInformationW(hdesk, UOI_NAME, None, 0, ctypes.byref(needed))
        if needed.value == 0:
            return ""
        buf = ctypes.create_unicode_buffer(needed.value // 2 + 2)
        if user32.GetUserObjectInformationW(
            hdesk, UOI_NAME, buf, ctypes.sizeof(buf), ctypes.byref(needed)
        ):
            return buf.value
    except Exception:
        return ""
    return ""


def check_interactive_desktop(desktop_name: str | None = None) -> None:
    name = desktop_name if desktop_name is not None else get_current_desktop_name()
    if name and name.casefold() != "default":
        raise UsageError(
            f"Current process is attached to non-interactive desktop {name!r}, where GUI prompts "
            f"are invisible on the primary Default desktop. Run this command in Windows Terminal: "
            f"{store_terminal_command()}"
        )


def check_agent_bridge_guard(allow_bridge: bool) -> None:
    if os.environ.get("AGENT_BRIDGE") and not allow_bridge:
        raise UsageError(
            f"AGENT_BRIDGE environment variable detected without --allow-bridge; refusing to open "
            f"a GUI token prompt. Run this command directly in Windows Terminal: "
            f"{store_terminal_command()}"
        )


def prompt_secret_dialog(target: str) -> int:
    import tkinter as tk

    result = {"length": 0}
    root = tk.Tk()
    root.title("Save npm Granular Access Token")
    root.attributes("-topmost", True)
    root.resizable(False, False)

    prompt_text = (
        "Paste your npm Granular Access Token below and click Save.\n\n"
        f"The token will be stored exclusively in Windows Credential Manager under: {target}\n"
        "Zero .npmrc files will be written, and the token value will never be printed."
    )
    tk.Label(
        root,
        text=prompt_text,
        justify="left",
        wraplength=540,
        padx=16,
        pady=12,
        font=("Segoe UI", 10),
    ).pack(anchor="w")

    entry = tk.Entry(root, show="•", width=68, font=("Consolas", 11))
    entry.pack(padx=16, pady=(0, 6))

    note = tk.Label(
        root,
        text="",
        fg="#b00020",
        justify="left",
        wraplength=540,
        padx=16,
        font=("Segoe UI", 9),
    )
    note.pack(anchor="w")

    def on_save(_event: Any = None) -> None:
        raw_input = entry.get()
        if raw_input.endswith("\r\n"):
            raw_input = raw_input[:-2]
        elif raw_input.endswith("\n") or raw_input.endswith("\r"):
            raw_input = raw_input[:-1]
        cleaned, problem = validate_npm_token(raw_input)
        if problem:
            note.config(text=problem)
            return
        try:
            cred_write(cleaned, target=target)
            verify = cred_read_full(target)
        except Exception as exc:
            note.config(text=f"Failed to write or verify credential: {exc}")
            return
        if verify is None or verify[0] != cleaned:
            note.config(text="Read-back verification mismatch; credential was not saved.")
            return
        result["length"] = len(cleaned)
        entry.delete(0, "end")
        root.destroy()

    row = tk.Frame(root)
    row.pack(pady=(4, 14))
    tk.Button(row, text="Save", width=12, command=on_save).pack(side="left", padx=8)
    tk.Button(row, text="Cancel", width=12, command=root.destroy).pack(side="left", padx=8)
    entry.bind("<Return>", on_save)

    root.update_idletasks()
    w, h = root.winfo_width(), root.winfo_height()
    x = max(0, (root.winfo_screenwidth() - w) // 2)
    y = max(0, (root.winfo_screenheight() - h) // 3)
    root.geometry(f"+{x}+{y}")
    root.deiconify()
    root.lift()
    if os.name == "nt":
        with suppress(Exception):
            user32 = ctypes.WinDLL("user32", use_last_error=True)
            hwnd = user32.GetParent(root.winfo_id()) or root.winfo_id()
            user32.ShowWindow(hwnd, 9)
            user32.ShowWindow(hwnd, 5)
            user32.SetForegroundWindow(hwnd)
    entry.focus_force()
    root.mainloop()
    return result["length"]


def read_stdin_bytes(timeout_sec: float = STDIN_IDLE_SECONDS) -> bytes:
    fd = sys.stdin.fileno()
    q: queue.Queue[bytes | BaseException | None] = queue.Queue()

    def reader() -> None:
        try:
            while True:
                chunk = os.read(fd, 4096)
                if not chunk:
                    q.put(None)
                    return
                q.put(chunk)
        except BaseException as exc:
            q.put(exc)

    t = threading.Thread(target=reader, daemon=True)
    t.start()

    chunks: list[bytes] = []
    while True:
        try:
            item = q.get(timeout=timeout_sec)
        except queue.Empty:
            raise UsageError(
                f"Standard input timed out after {timeout_sec:g} seconds without EOF."
            ) from None
        if item is None:
            return b"".join(chunks)
        if isinstance(item, BaseException):
            raise UsageError(f"Failed to read standard input: {item}") from item
        chunks.append(item)


# ------------------------------------------------ Registry & npm CLI Helpers


def query_npm_whoami(secret: str, registry_origin: str, is_loopback: bool) -> str:
    class NoRedirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, req, fp, code, msg, headers, newurl):
            return None

    url = f"{registry_origin}/-/whoami"
    req = urllib.request.Request(
        url,
        method="GET",
        headers={
            "Accept": "application/json",
            "User-Agent": f"agent-wrapped-npm-publish/{VERSION}",
        },
    )
    req.add_unredirected_header("Authorization", f"Bearer {secret}")
    try:
        handlers = [NoRedirect()]
        if is_loopback:
            handlers.append(urllib.request.ProxyHandler({}))
        opener = urllib.request.build_opener(*handlers)
        with opener.open(req, timeout=HTTP_TIMEOUT_SECONDS) as resp:
            raw_body = resp.read()
    except urllib.error.HTTPError as exc:
        # Error bodies, Location headers and exception details can echo credentials.
        with suppress(Exception):
            exc.close()
        raise PublishHelperError(f"npm /-/whoami failed with HTTP {exc.code}.") from None
    except Exception:
        raise PublishHelperError("npm /-/whoami request failed.") from None

    try:
        payload = json.loads(raw_body.decode("utf-8"))
    except (ValueError, RecursionError):
        raise PublishHelperError("Invalid JSON returned by npm /-/whoami.") from None

    if not isinstance(payload, dict) or not isinstance(payload.get("username"), str):
        raise PublishHelperError("Unexpected npm /-/whoami payload structure.")

    username = payload["username"].strip()
    scope = username.lower()
    if not NPM_USERNAME_RE.fullmatch(scope) or secret.lower() in scope:
        raise PublishHelperError("Registry returned an unsupported npm username.")
    return username


def read_package_json(pkg_dir: Path) -> dict[str, Any]:
    pkg_json_path = pkg_dir / "package.json"
    try:
        data = json.loads(
            pkg_json_path.read_text(encoding="utf-8"),
            object_pairs_hook=_json_object_without_duplicate_keys,
        )
    except (OSError, json.JSONDecodeError, ValueError) as exc:
        raise UsageError(f"Failed to parse {pkg_json_path}: {exc}") from None
    if not isinstance(data, dict):
        raise UsageError(f"{pkg_json_path} must contain a JSON object.")
    return data


def _json_object_without_duplicate_keys(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON key {key!r}")
        result[key] = value
    return result


def split_scoped_package_name(pkg_name: str) -> tuple[str, str]:
    m = SCOPED_PKG_RE.fullmatch(pkg_name.strip())
    if not m:
        raise UsageError(
            f"package.json 'name' must use scoped format '@<scope>/<name>', got: {pkg_name!r}"
        )
    return m.group(1), m.group(2)


def _require_exact_string_list(value: Any, expected: set[str], field: str) -> None:
    if (
        not isinstance(value, list)
        or any(not isinstance(item, str) for item in value)
        or len(value) != len(expected)
        or set(value) != expected
    ):
        raise UsageError(f"package.json '{field}' must contain exactly {sorted(expected)}.")


def _reject_sensitive_manifest_keys(value: Any, where: str = "package.json") -> None:
    if isinstance(value, dict):
        for key, child in value.items():
            if str(key).lower() in SENSITIVE_JSON_KEYS:
                raise UsageError(f"Refusing to publish {where} with sensitive field {key!r}.")
            _reject_sensitive_manifest_keys(child, f"{where}.{key}")
    elif isinstance(value, list):
        for index, child in enumerate(value):
            _reject_sensitive_manifest_keys(child, f"{where}[{index}]")


def package_layout(pkg_data: dict[str, Any]) -> dict[str, Any]:
    """Validate the root or platform package manifest and return its file contract."""
    _reject_sensitive_manifest_keys(pkg_data)
    package_name = pkg_data.get("name")
    version = pkg_data.get("version")
    if not isinstance(package_name, str) or not isinstance(version, str):
        raise UsageError("package.json must contain string 'name' and 'version' fields.")
    if not PACKAGE_VERSION_RE.fullmatch(version):
        raise UsageError(f"Unsupported package version format: {version!r}")
    scope, base = split_scoped_package_name(package_name)

    scripts = pkg_data.get("scripts", {})
    if not isinstance(scripts, dict) or scripts:
        raise UsageError("Refusing to publish package.json with lifecycle or other scripts.")
    for dependency_field in ("dependencies", "devDependencies", "peerDependencies"):
        if pkg_data.get(dependency_field):
            raise UsageError(f"package.json '{dependency_field}' must be empty or absent.")
    for field in ("tag", "publishConfig", "registry", "access", "dist-tags"):
        if field in pkg_data:
            raise UsageError(f"Refusing package.json with a '{field}' publish override.")

    if "glibcRequired" in pkg_data and not base.startswith("agent-wrapped-linux-"):
        raise UsageError("Only Linux platform packages may declare glibcRequired.")
    if base == "agent-wrapped":
        _require_exact_string_list(
            pkg_data.get("os"),
            {"win32", "linux", "darwin"},
            "os",
        )
        _require_exact_string_list(pkg_data.get("cpu"), {"x64", "arm64"}, "cpu")
        _require_exact_string_list(
            pkg_data.get("files"),
            {"bin/agent-wrapped.mjs", "LICENSE", "THIRD_PARTY_NOTICES.md", "README.md"},
            "files",
        )
        if pkg_data.get("bin") != {"agent-wrapped": "bin/agent-wrapped.mjs"}:
            raise UsageError("Root package.json must expose only the agent-wrapped launcher.")
        optional = pkg_data.get("optionalDependencies")
        expected_optional = {
            f"@{scope}/agent-wrapped-{target}": version for target in NATIVE_TARGETS
        }
        if optional != expected_optional:
            raise UsageError(
                "Root package.json optionalDependencies must list exactly the five platform "
                "packages at the root package version."
            )
        if pkg_data.get("libc") is not None:
            raise UsageError("Root package.json must not declare a platform-specific libc.")
        return {
            "name": package_name,
            "version": version,
            "package_type": "root",
            "target": None,
            "binary_path": None,
            "expected_files": set(ROOT_PACKAGE_FILES),
        }

    if base not in NATIVE_PACKAGE_BASES:
        raise UsageError(
            "Package name must be the root agent-wrapped package or one of its five platform packages."
        )
    root_manifest = read_package_json(REPO_ROOT)
    if root_manifest.get("version") != version:
        raise UsageError(
            "Platform package version must match the root package version in the current checkout."
        )
    target = base.removeprefix("agent-wrapped-")
    platform, cpu, libc, binary_path = NATIVE_TARGET_SPECS[target]
    _require_exact_string_list(pkg_data.get("os"), {platform}, "os")
    _require_exact_string_list(pkg_data.get("cpu"), {cpu}, "cpu")
    if libc is None:
        if pkg_data.get("libc") is not None:
            raise UsageError(f"package.json for {target} must not declare libc.")
    else:
        _require_exact_string_list(pkg_data.get("libc"), {libc}, "libc")
        required = pkg_data.get("glibcRequired")
        if not isinstance(required, str) or not re.fullmatch(r"[0-9]+\.[0-9]+(?:\.[0-9]+)?", required):
            raise UsageError("Linux packages require a numeric glibcRequired string such as '2.36'.")
    if pkg_data.get("bin") is not None:
        raise UsageError("Platform packages must not register a separate npm bin command.")
    if pkg_data.get("optionalDependencies") not in (None, {}):
        raise UsageError("Platform packages must not declare optionalDependencies.")
    _require_exact_string_list(
        pkg_data.get("files"),
        {"LICENSE", "THIRD_PARTY_NOTICES.md", binary_path},
        "files",
    )
    return {
        "name": package_name,
        "version": version,
        "package_type": "native",
        "target": target,
        "binary_path": binary_path,
        "expected_files": {
            "package.json",
            "LICENSE",
            "THIRD_PARTY_NOTICES.md",
            binary_path,
        },
    }


def validate_native_executable(path: Path, target: str) -> str:
    try:
        info = path.lstat()
    except OSError:
        raise UsageError(f"Required native executable is missing: {path}") from None
    if not stat.S_ISREG(info.st_mode) or info.st_size == 0:
        raise UsageError(f"Native executable must be a non-empty regular file: {path}")
    try:
        data = path.read_bytes()
    except OSError as exc:
        raise UsageError(f"Unable to read native executable {path}: {exc}") from None
    return validate_native_executable_data(data, target, str(path))


def validate_native_executable_data(data: bytes, target: str, source: str) -> str:
    """Validate native executable format, architecture, and legacy Windows payload hash."""
    digest = hashlib.sha256(data).hexdigest()
    if digest == LEGACY_VENDOR_EXECUTABLE_SHA256:
        raise UsageError("Refusing the legacy vendor executable from the v1.1.2 package.")

    platform, cpu, _libc, _binary_path = NATIVE_TARGET_SPECS[target]
    valid = False
    if platform == "win32":
        if len(data) >= 64 and data[:2] == b"MZ":
            pe = int.from_bytes(data[60:64], "little")
            if pe >= 64 and pe + 26 <= len(data) and data[pe : pe + 4] == b"PE\0\0":
                machine = int.from_bytes(data[pe + 4 : pe + 6], "little")
                sections = int.from_bytes(data[pe + 6 : pe + 8], "little")
                optional_size = int.from_bytes(data[pe + 20 : pe + 22], "little")
                characteristics = int.from_bytes(data[pe + 22 : pe + 24], "little")
                optional_magic = (
                    int.from_bytes(data[pe + 24 : pe + 26], "little")
                    if optional_size >= 2
                    else 0
                )
                valid = (
                    machine == 0x8664
                    and sections > 0
                    and characteristics & 0x2002 == 2
                    and optional_size >= 112
                    and optional_magic == 0x20B
                    and pe + 24 + optional_size + 40 * sections <= len(data)
                )
    elif platform == "linux":
        if (
            len(data) >= 64
            and data[:4] == b"\x7fELF"
            and data[4:7] == b"\x02\x01\x01"
            and int.from_bytes(data[16:18], "little") in (2, 3)
            and int.from_bytes(data[18:20], "little")
            == (62 if cpu == "x64" else 183)
        ):
            ph_start = int.from_bytes(data[32:40], "little")
            ph_size = int.from_bytes(data[54:56], "little")
            ph_count = int.from_bytes(data[56:58], "little")
            if (
                ph_start >= 64
                and ph_size == 56
                and ph_start + ph_size * ph_count <= len(data)
            ):
                expected_loader = (
                    "ld-linux-x86-64.so.2"
                    if cpu == "x64"
                    else "ld-linux-aarch64.so.1"
                )
                interpreter: str | None = None
                executable_load = False
                valid = True
                for index in range(ph_count):
                    offset = ph_start + index * ph_size
                    segment_type = int.from_bytes(data[offset : offset + 4], "little")
                    flags = int.from_bytes(data[offset + 4 : offset + 8], "little")
                    file_offset = int.from_bytes(data[offset + 8 : offset + 16], "little")
                    file_size = int.from_bytes(data[offset + 32 : offset + 40], "little")
                    if file_offset + file_size > len(data):
                        valid = False
                        break
                    if segment_type == 1 and file_size and flags & 1:
                        executable_load = True
                    if segment_type == 3:
                        if (
                            interpreter is not None
                            or file_size < 2
                            or data[file_offset + file_size - 1] != 0
                        ):
                            valid = False
                            break
                        try:
                            interpreter = data[file_offset : file_offset + file_size - 1].decode(
                                "utf-8"
                            )
                        except UnicodeDecodeError:
                            valid = False
                            break
                valid = (
                    valid
                    and executable_load
                    and interpreter is not None
                    and interpreter.startswith("/")
                    and Path(interpreter).name == expected_loader
                )
    elif platform == "darwin" and len(data) >= 32:
        cpu_type = int.from_bytes(data[4:8], "little")
        command_count = int.from_bytes(data[16:20], "little")
        command_size = int.from_bytes(data[20:24], "little")
        valid = (
            int.from_bytes(data[:4], "little") == 0xFEEDFACF
            and cpu_type == (0x01000007 if cpu == "x64" else 0x0100000C)
            and int.from_bytes(data[12:16], "little") == 2
            and command_count > 0
            and command_size >= command_count * 8
            and 32 + command_size <= len(data)
        )

    if not valid:
        format_name = {
            "win32": "PE32+ AMD64 executable",
            "linux": "ELF64 executable with the target glibc loader",
            "darwin": "thin Mach-O 64 executable",
        }[platform]
        raise UsageError(f"Native executable {source} is not a valid {target} {format_name}.")
    return digest


def resolve_node_and_npm_cli(is_test_target: bool) -> tuple[str, str]:
    node_exe = shutil.which("node")
    if not node_exe:
        raise PublishHelperError("node executable was not found on PATH.")
    node_path = Path(node_exe).resolve()

    override_cli = os.environ.get("NPM_PUBLISH_TEST_NPM_CLI_JS", "").strip()
    if override_cli:
        if not is_test_target:
            raise UsageError(
                "NPM_PUBLISH_TEST_NPM_CLI_JS is permitted only with a non-default NPM_PUBLISH_TEST_CRED_TARGET."
            )
        cli_path = Path(override_cli).resolve()
        if not cli_path.is_file():
            raise UsageError(f"NPM_PUBLISH_TEST_NPM_CLI_JS does not exist: {cli_path}")
        return str(node_path), str(cli_path)

    candidates: list[Path] = [
        node_path.parent / "node_modules" / "npm" / "bin" / "npm-cli.js",
        node_path.parent.parent / "lib" / "node_modules" / "npm" / "bin" / "npm-cli.js",
    ]
    npm_shim = shutil.which("npm.cmd") or shutil.which("npm")
    if npm_shim:
        shim_dir = Path(npm_shim).resolve().parent
        candidates.append(shim_dir / "node_modules" / "npm" / "bin" / "npm-cli.js")
        candidates.append(shim_dir.parent / "lib" / "node_modules" / "npm" / "bin" / "npm-cli.js")

    for candidate in candidates:
        if candidate.is_file():
            return str(node_path), str(candidate)

    raise PublishHelperError("Unable to locate npm-cli.js relative to node on PATH.")


def snapshot_npmrc_paths(pkg_dir: Path) -> dict[str, tuple[Path, bool]]:
    home_npmrc = Path.home() / ".npmrc"
    pkg_npmrc = pkg_dir / ".npmrc"
    repo_npmrc = REPO_ROOT / ".npmrc"
    if pkg_npmrc.exists():
        raise UsageError(f"Refusing to run while {pkg_npmrc} exists on disk.")
    if repo_npmrc.exists():
        raise UsageError(f"Refusing to run while {repo_npmrc} exists on disk.")
    return {
        "home": (home_npmrc, home_npmrc.exists()),
        "pkg": (pkg_npmrc, False),
        "repo": (repo_npmrc, False),
    }


def assert_no_npmrc_created(snapshot: dict[str, tuple[Path, bool]]) -> None:
    for label, (path, existed_before) in snapshot.items():
        if not existed_before and path.exists():
            raise PublishHelperError(
                f"Security invariant violated: .npmrc file was unexpectedly created at {path} ({label})."
            )


def build_npm_child_env(secret: str | None, registry_origin: str, is_loopback: bool) -> dict[str, str]:
    env: dict[str, str] = {}
    for k, v in os.environ.items():
        lower = k.lower()
        if (
            lower in ("npm_token", "node_auth_token")
            or lower.startswith("npm_config_")
            or "_authtoken" in lower
        ):
            continue
        if lower.startswith(("npm_publish_test_", "node_", "openssl_", "ld_", "dyld_")):
            continue
        env[k] = v

    env["NO_UPDATE_NOTIFIER"] = "1"
    env["npm_config_ignore_scripts"] = "true"
    env["npm_config_update_notifier"] = "false"
    env["npm_config_fund"] = "false"
    env["npm_config_audit"] = "false"

    if secret is None:
        env["npm_config_offline"] = "true"
    else:
        env["npm_config_//registry.npmjs.org/:_authToken"] = secret
        if is_loopback:
            parsed = urllib.parse.urlparse(registry_origin)
            env[f"npm_config_//{parsed.netloc}/:_authToken"] = secret

    return env


def _run_npm(command: list[str], *, env: dict[str, str], **kwargs: Any) -> subprocess.CompletedProcess[str]:
    # npm 11 rejects duplicate config sources even when neither file exists.
    with tempfile.TemporaryDirectory(prefix="agent-wrapped-npm-config-") as folder:
        env["npm_config_userconfig"] = str(Path(folder) / "user-config")
        env["npm_config_globalconfig"] = str(Path(folder) / "global-config")
        return subprocess.run(command, env=env, **kwargs)


# --------------------------------------------------------------- CLI Parsing


def parse_options(
    args: list[str],
    *,
    value_options: frozenset[str] = frozenset(),
    flag_options: frozenset[str] = frozenset(),
) -> dict[str, Any]:
    opts: dict[str, Any] = {}
    i = 0
    while i < len(args):
        arg = args[i]
        if not arg.startswith("--") or arg == "--":
            raise UsageError("Unexpected positional argument.")
        name, inline, value = arg[2:].partition("=")
        if name == "otp":
            raise UsageError("--otp is disabled because command-line arguments can expose codes.")
        if name not in flag_options and name not in value_options:
            raise UsageError("Unsupported option.")
        if name in opts:
            raise UsageError(f"Duplicate option: --{name}")
        i += 1
        if name in flag_options:
            if inline:
                raise UsageError(f"--{name} is a boolean flag and does not take a value.")
            opts[name] = True
            continue
        if not inline:
            if i >= len(args):
                raise UsageError(f"Missing value for option: --{name}")
            value = args[i]
            i += 1
        if not value.strip() or value.lstrip().startswith("-"):
            raise UsageError(f"Missing value for option: --{name}")
        opts[name] = value
    return opts


# ------------------------------------------------------------------ Commands


def cmd_store(raw_args: list[str]) -> tuple[dict[str, Any], int]:
    opts = parse_options(
        raw_args,
        flag_options=frozenset({"allow-bridge", "test-secret-stdin"}),
    )
    target, is_test_target = resolve_target()

    if opts.get("test-secret-stdin"):
        if not is_test_target:
            raise UsageError(
                "--test-secret-stdin is allowed only when NPM_PUBLISH_TEST_CRED_TARGET selects a non-default test target."
            )
        if sys.stdin.isatty():
            raise UsageError(
                "--test-secret-stdin requires non-interactive piped standard input."
            )
        raw_bytes = read_stdin_bytes()
        try:
            raw_text = raw_bytes.decode("utf-8-sig")
        except UnicodeDecodeError as exc:
            raise UsageError(f"Standard input is invalid UTF-8: {exc}") from None
        if raw_text.endswith("\r\n"):
            raw_text = raw_text[:-2]
        elif raw_text.endswith("\n") or raw_text.endswith("\r"):
            raw_text = raw_text[:-1]
        cleaned, problem = validate_npm_token(raw_text)
        if problem:
            raise UsageError(problem)
        cred_write(cleaned, target=target)
        verify = cred_read_full(target)
        if verify is None or verify[0] != cleaned:
            raise PublishHelperError("Read-back verification failed after CredWriteW.")
        meta = verify[1]
        return (
            {
                "ok": True,
                "target": meta["target"],
                "username": meta["username"],
                "configured": True,
                "char_length": meta["char_length"],
                "last_written": meta["last_written"],
            },
            EXIT_OK,
        )

    check_agent_bridge_guard(bool(opts.get("allow-bridge")))
    check_interactive_desktop()

    saved_len = prompt_secret_dialog(target)
    if saved_len <= 0:
        existing = cred_read_full(target)
        return (
            {
                "ok": False,
                "target": target,
                "configured": existing is not None,
                "char_length": existing[1]["char_length"] if existing else None,
                "last_written": existing[1]["last_written"] if existing else None,
                "error": "Cancelled; credential was not saved.",
            },
            EXIT_FAILED,
        )

    verify = cred_read_full(target)
    if verify is None:
        raise PublishHelperError("Credential could not be read back after saving.")
    meta = verify[1]
    return (
        {
            "ok": True,
            "target": meta["target"],
            "username": meta["username"],
            "configured": True,
            "char_length": meta["char_length"],
            "last_written": meta["last_written"],
        },
        EXIT_OK,
    )


def cmd_status(raw_args: list[str]) -> tuple[dict[str, Any], int]:
    parse_options(raw_args)
    target, _is_test = resolve_target()
    entry = cred_read_full(target)
    if entry is None:
        return (
            {
                "ok": True,
                "exists": False,
                "configured": False,
                "target": target,
                "username": None,
                "type": None,
                "persist": None,
                "char_length": None,
                "last_written": None,
            },
            EXIT_OK,
        )
    meta = entry[1]
    return (
        {
            "ok": True,
            "exists": True,
            "configured": True,
            "target": meta["target"],
            "username": meta["username"],
            "type": meta["type"],
            "persist": meta["persist"],
            "char_length": meta["char_length"],
            "last_written": meta["last_written"],
        },
        EXIT_OK,
    )


def cmd_delete(raw_args: list[str]) -> tuple[dict[str, Any], int]:
    parse_options(raw_args)
    target, _is_test = resolve_target()
    removed = cred_delete(target)
    return {"ok": True, "target": target, "deleted": removed}, EXIT_OK


def cmd_whoami(raw_args: list[str]) -> tuple[dict[str, Any], int]:
    opts = parse_options(
        raw_args,
        value_options=frozenset({"pkg-dir"}),
        flag_options=frozenset({"sync-scope"}),
    )
    target, is_test_target = resolve_target()
    registry_origin, is_loopback = resolve_registry_origin(is_test_target)
    pkg_dir = resolve_pkg_dir(opts.get("pkg-dir"))

    secret = load_token_or_error(target)
    try:
        username = query_npm_whoami(secret, registry_origin, is_loopback)
        npm_scope = username.lower()
        pkg_data = read_package_json(pkg_dir)
        current_name = str(pkg_data.get("name", "")).strip()
        old_scope, pkg_base = split_scoped_package_name(current_name)
        expected_name = f"@{npm_scope}/{pkg_base}"

        synced = False
        readme_updated = False
        if opts.get("sync-scope") and current_name != expected_name:
            if pkg_base == "agent-wrapped" and pkg_data.get("optionalDependencies") is not None:
                optional = pkg_data.get("optionalDependencies")
                expected_old = {
                    f"@{old_scope}/agent-wrapped-{target}": pkg_data.get("version")
                    for target in NATIVE_TARGETS
                }
                if optional != expected_old:
                    raise UsageError(
                        "Cannot sync package scope because optionalDependencies do not match "
                        "the five platform packages at the root version."
                    )
                pkg_data["optionalDependencies"] = {
                    f"@{npm_scope}/agent-wrapped-{target}": pkg_data["version"]
                    for target in NATIVE_TARGETS
                }
            pkg_data["name"] = expected_name
            (pkg_dir / "package.json").write_text(
                json.dumps(pkg_data, ensure_ascii=False, indent=2) + "\n",
                encoding="utf-8",
            )
            synced = True

            readme_path = pkg_dir / "README.md"
            if readme_path.is_file():
                old_readme = readme_path.read_text(encoding="utf-8")
                old_ref_re = re.compile(
                    r"@" + re.escape(old_scope) + r"/" + re.escape(pkg_base),
                    re.IGNORECASE,
                )
                new_readme = old_ref_re.sub(expected_name, old_readme)
                if new_readme != old_readme:
                    readme_path.write_text(new_readme, encoding="utf-8")
                    readme_updated = True

        final_name = expected_name if opts.get("sync-scope") else current_name
        return (
            sanitize_obj(
                {
                    "ok": True,
                    "username": username,
                    "scope": npm_scope,
                    "previous_package_name": current_name,
                    "package_name": final_name,
                    "scope_matches": (final_name == expected_name),
                    "synced": synced,
                    "readme_updated": readme_updated,
                },
                secret,
            ),
            EXIT_OK,
        )
    except PublishHelperError:
        raise
    except Exception as exc:
        raise PublishHelperError(
            redact_text(str(exc), secret) or "whoami failed"
        ) from None


def run_package_preflight(
    pkg_dir: Path,
    is_test_target: bool,
) -> tuple[dict[str, Any], int, dict[str, Any], dict[str, Any]]:
    pkg_data = read_package_json(pkg_dir)
    layout = package_layout(pkg_data)
    binary_sha256: str | None = None
    if layout["binary_path"] is not None:
        binary_sha256 = validate_native_executable(
            pkg_dir / layout["binary_path"],
            layout["target"],
        )

    npmrc_snap = snapshot_npmrc_paths(pkg_dir)
    node_exe, npm_cli_js = resolve_node_and_npm_cli(is_test_target)
    child_env = build_npm_child_env(
        secret=None,
        registry_origin=DEFAULT_REGISTRY_ORIGIN,
        is_loopback=False,
    )

    try:
        proc = _run_npm(
            [
                node_exe,
                npm_cli_js,
                "pack",
                "--dry-run",
                "--json",
                "--ignore-scripts",
            ],
            cwd=str(pkg_dir),
            env=child_env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=60,
        )
    finally:
        assert_no_npmrc_created(npmrc_snap)

    if proc.returncode != 0:
        raise PublishHelperError(
            f"npm pack --dry-run failed (exit {proc.returncode}): "
            f"{proc.stderr.strip() or proc.stdout.strip()}"
        )

    try:
        parsed = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise PublishHelperError(
            f"npm pack --dry-run --json produced invalid JSON: {exc}"
        ) from None

    if not isinstance(parsed, list) or not parsed or not isinstance(parsed[0], dict):
        raise PublishHelperError("Unexpected JSON payload from npm pack --dry-run --json.")
    entry = parsed[0]
    raw_files = entry.get("files")
    if not isinstance(raw_files, list):
        raise PublishHelperError("npm pack --dry-run --json output is missing 'files' list.")

    packed_paths: list[str] = []
    invalid_entries = 0
    mode_errors: list[str] = []
    for item in raw_files:
        if not isinstance(item, dict) or not isinstance(item.get("path"), str):
            invalid_entries += 1
            continue
        path = item["path"].replace("\\", "/")
        if path.startswith("/") or any(part in ("", ".", "..") for part in path.split("/")):
            invalid_entries += 1
        if path == layout["binary_path"] and layout["target"] != "win32-x64" and item.get("mode") != 0o755:
            mode_errors.append(path)
        packed_paths.append(path)

    packed_set = set(packed_paths)
    forbidden_hits = sorted(
        {
            p
            for p in packed_paths
            if Path(p).name.lower() in (".npmrc", ".env")
            or p.lower().endswith((".pyc", ".pdb"))
        }
    )
    unexpected_files = sorted(p for p in packed_set if p not in layout["expected_files"])
    missing_required = sorted(p for p in layout["expected_files"] if p not in packed_set)
    errors: list[str] = []
    if invalid_entries:
        errors.append(f"invalid file entries: {invalid_entries}")
    if mode_errors:
        errors.append(f"unexpected file modes: {sorted(mode_errors)}")
    if len(packed_paths) != len(packed_set):
        errors.append("duplicate package paths are present")
    if entry.get("name") != layout["name"] or entry.get("version") != layout["version"]:
        errors.append("npm pack metadata does not match package.json name and version")
    if forbidden_hits:
        errors.append(f"forbidden files present: {forbidden_hits}")
    if unexpected_files:
        errors.append(f"unexpected files present: {unexpected_files}")
    if missing_required:
        errors.append(f"missing required files: {missing_required}")

    ok = not errors
    result: dict[str, Any] = {
        "ok": ok,
        "name": entry.get("name"),
        "version": entry.get("version"),
        "package_type": layout["package_type"],
        "target": layout["target"],
        "size": entry.get("size"),
        "unpacked_size": entry.get("unpackedSize"),
        "entry_count": len(packed_paths),
        "files": sorted(packed_paths),
        "missing_required": missing_required,
        "unexpected_files": unexpected_files,
        "forbidden_files": forbidden_hits,
        "native_sha256": binary_sha256,
    }
    if errors:
        result["error"] = "; ".join(errors)
    return result, (EXIT_OK if ok else EXIT_FAILED), pkg_data, layout


def run_tarball_preflight(
    tarball: Path,
) -> tuple[dict[str, Any], int, dict[str, Any], dict[str, Any]]:
    try:
        archive = tarfile.open(tarball, mode="r:gz")
    except (OSError, tarfile.TarError) as exc:
        raise UsageError(f"Unable to read package tarball {tarball}: {exc}") from None

    with archive:
        members = archive.getmembers()
        members_by_path: dict[str, tarfile.TarInfo] = {}
        invalid_paths: list[str] = []
        non_regular: list[str] = []
        duplicates: list[str] = []
        for member in members:
            path = member.name.replace("\\", "/")
            if not path.startswith("package/"):
                invalid_paths.append(path)
                continue
            relative = path[len("package/") :]
            if (
                not relative
                or relative.startswith("/")
                or any(part in ("", ".", "..") for part in relative.split("/"))
            ):
                invalid_paths.append(path)
                continue
            if not member.isfile():
                non_regular.append(relative)
                continue
            if relative in members_by_path:
                duplicates.append(relative)
            else:
                members_by_path[relative] = member

        manifest_member = members_by_path.get("package.json")
        if manifest_member is None:
            raise UsageError(f"Package tarball {tarball} is missing package/package.json.")
        if manifest_member.size > 1_048_576:
            raise UsageError("Packaged package.json is larger than 1 MiB.")
        manifest_stream = archive.extractfile(manifest_member)
        if manifest_stream is None:
            raise UsageError("Unable to read package.json from the package tarball.")
        manifest_bytes = manifest_stream.read(manifest_member.size + 1)
        if len(manifest_bytes) != manifest_member.size:
            raise UsageError("Packaged package.json is truncated or has an invalid size.")
        try:
            pkg_data = json.loads(
                manifest_bytes.decode("utf-8"),
                object_pairs_hook=_json_object_without_duplicate_keys,
            )
        except (UnicodeDecodeError, json.JSONDecodeError, ValueError) as exc:
            raise UsageError(f"Packaged package.json is invalid: {exc}") from None
        if not isinstance(pkg_data, dict):
            raise UsageError("Packaged package.json must contain a JSON object.")
        layout = package_layout(pkg_data)

        packed_paths = sorted(members_by_path)
        packed_set = set(packed_paths)
        unexpected_files = sorted(p for p in packed_set if p not in layout["expected_files"])
        missing_required = sorted(p for p in layout["expected_files"] if p not in packed_set)
        forbidden_hits = sorted(
            p
            for p in packed_paths
            if Path(p).name.lower() in (".npmrc", ".env")
            or p.lower().endswith((".pyc", ".pdb"))
        )
        mode_errors: list[str] = []
        for relative, member in members_by_path.items():
            expected_mode = 0o755 if relative.startswith("bin/") else 0o644
            if member.mode != expected_mode:
                mode_errors.append(relative)

        binary_data: bytes | None = None
        unpacked_size = 0
        for relative, member in members_by_path.items():
            unpacked_size += member.size
            stream = archive.extractfile(member)
            if stream is None:
                raise UsageError(f"Unable to read packaged file {relative}.")
            chunks: list[bytes] = []
            bytes_read = 0
            while True:
                chunk = stream.read(1024 * 1024)
                if not chunk:
                    break
                bytes_read += len(chunk)
                if relative == layout["binary_path"]:
                    chunks.append(chunk)
            if bytes_read != member.size:
                raise UsageError(f"Packaged file {relative} is truncated or has an invalid size.")
            if relative == layout["binary_path"]:
                binary_data = b"".join(chunks)

        binary_sha256: str | None = None
        if layout["binary_path"] is not None and binary_data is not None:
            binary_sha256 = validate_native_executable_data(
                binary_data,
                layout["target"],
                f"{tarball}:package/{layout['binary_path']}",
            )

        errors: list[str] = []
        if invalid_paths:
            errors.append(f"invalid archive paths: {sorted(invalid_paths)}")
        if non_regular:
            errors.append(f"non-regular archive entries: {sorted(non_regular)}")
        if duplicates:
            errors.append(f"duplicate archive paths: {sorted(duplicates)}")
        if forbidden_hits:
            errors.append(f"forbidden files present: {forbidden_hits}")
        if unexpected_files:
            errors.append(f"unexpected files present: {unexpected_files}")
        if missing_required:
            errors.append(f"missing required files: {missing_required}")
        if mode_errors:
            errors.append(f"unexpected file modes: {sorted(mode_errors)}")

        result: dict[str, Any] = {
            "ok": not errors,
            "name": layout["name"],
            "version": layout["version"],
            "package_type": layout["package_type"],
            "target": layout["target"],
            "size": tarball.stat().st_size,
            "unpacked_size": unpacked_size,
            "entry_count": len(members),
            "files": packed_paths,
            "missing_required": missing_required,
            "unexpected_files": unexpected_files,
            "forbidden_files": forbidden_hits,
            "native_sha256": binary_sha256,
        }
        if errors:
            result["error"] = "; ".join(errors)
        return result, (EXIT_OK if not errors else EXIT_FAILED), pkg_data, layout


def cmd_pack_check(raw_args: list[str]) -> tuple[dict[str, Any], int]:
    opts = parse_options(
        raw_args,
        value_options=frozenset({"pkg-dir", "package-tarball"}),
        flag_options=frozenset({"allow-missing-binary"}),
    )
    if opts.get("pkg-dir") and opts.get("package-tarball"):
        raise UsageError("Choose either --pkg-dir or --package-tarball.")
    if opts.get("package-tarball"):
        tarball = resolve_package_tarball(str(opts["package-tarball"]))
        result, code, _pkg_data, _layout = run_tarball_preflight(tarball)
        result["source"] = "package-tarball"
        return result, code
    _target, is_test_target = resolve_target()
    pkg_dir = resolve_pkg_dir(opts.get("pkg-dir"))
    result, code, _pkg_data, _layout = run_package_preflight(pkg_dir, is_test_target)
    result["source"] = "package-directory"
    return result, code


def _run_publish_or_stage(action: str, raw_args: list[str]) -> tuple[dict[str, Any], int]:
    opts = parse_options(
        raw_args,
        value_options=frozenset({"tag", "pkg-dir", "package-tarball"}),
        flag_options=frozenset({"dry-run", "skip-whoami"}),
    )
    if opts.get("pkg-dir") and opts.get("package-tarball"):
        raise UsageError("Choose either --pkg-dir or --package-tarball.")
    if action == "stage" and opts.get("package-tarball"):
        raise UsageError("The staged publish command currently requires --pkg-dir.")
    dry_run = bool(opts.get("dry-run"))
    skip_whoami = bool(opts.get("skip-whoami"))
    if skip_whoami and not dry_run:
        raise UsageError("--skip-whoami is permitted only together with --dry-run.")

    tag = opts.get("tag")
    if tag is not None:
        if not NPM_TAG_RE.fullmatch(str(tag)):
            raise UsageError("Invalid dist-tag format.")

    target, is_test_target = resolve_target()
    registry_origin, is_loopback = resolve_registry_origin(is_test_target)
    package_tarball: Path | None = None
    if opts.get("package-tarball"):
        package_tarball = resolve_package_tarball(str(opts["package-tarball"]))
        package_cwd = package_tarball.parent
        preflight, preflight_code, _pkg_data, layout = run_tarball_preflight(package_tarball)
    else:
        package_cwd = resolve_pkg_dir(opts.get("pkg-dir"))
        preflight, preflight_code, _pkg_data, layout = run_package_preflight(
            package_cwd,
            is_test_target,
        )
    if preflight_code != EXIT_OK:
        raise UsageError(f"Package preflight failed: {preflight.get('error', 'validation failed')}")
    if layout["package_type"] == "native" and package_tarball is None:
        raise UsageError(
            "Publish native platform packages from pack-npm .tgz files using --package-tarball."
        )
    if action == "stage" and layout["package_type"] != "root":
        raise UsageError("The staged publish workflow supports the root package only.")

    pkg_name = layout["name"]
    pkg_version = layout["version"]
    pkg_scope, pkg_base = split_scoped_package_name(pkg_name)
    node_exe, npm_cli_js = resolve_node_and_npm_cli(is_test_target)
    npmrc_snap = snapshot_npmrc_paths(package_cwd)
    secret = None if dry_run else load_token_or_error(target)

    try:
        whoami_user: str | None = None
        if secret is not None:
            whoami_user = query_npm_whoami(secret, registry_origin, is_loopback)
            if whoami_user.lower() != pkg_scope.lower():
                raise UsageError(
                    f"package.json scope '@{pkg_scope}/{pkg_base}' does not match authenticated npm account "
                    f"'{whoami_user}'. Run 'npm_publish.cmd whoami --sync-scope' first."
                )

        child_env = build_npm_child_env(
            secret=secret,
            registry_origin=registry_origin,
            is_loopback=is_loopback,
        )

        if action == "stage":
            npm_args = [node_exe, npm_cli_js, "stage", "publish", "--access", "public"]
        elif package_tarball is not None:
            npm_args = [
                node_exe,
                npm_cli_js,
                "publish",
                str(package_tarball),
                "--access",
                "public",
            ]
        else:
            npm_args = [node_exe, npm_cli_js, "publish", "--access", "public"]

        if dry_run:
            npm_args.append("--dry-run")
        if tag is not None:
            npm_args.extend(["--tag", str(tag)])
        if is_loopback:
            npm_args.extend(["--registry", registry_origin])

        try:
            proc = _run_npm(
                npm_args,
                cwd=str(package_cwd),
                env=child_env,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=180,
            )
        finally:
            assert_no_npmrc_created(npmrc_snap)

        safe_stdout = redact_text(proc.stdout.strip(), secret) or ""
        safe_stderr = redact_text(proc.stderr.strip(), secret) or ""
        ok = proc.returncode == 0
        payload: dict[str, Any] = {
            "ok": ok,
            "action": action,
            "dry_run": dry_run,
            "tag": tag or "latest",
            "package_name": pkg_name,
            "version": pkg_version,
            "package_type": layout["package_type"],
            "target": layout["target"],
            "native_sha256": preflight["native_sha256"],
            "source": "package-tarball" if package_tarball is not None else "package-directory",
            "whoami": whoami_user,
            "npm_exit_code": int(proc.returncode),
            "stdout": safe_stdout,
            "stderr": safe_stderr,
        }
        if not ok:
            payload["error"] = (
                safe_stderr or safe_stdout or f"npm {action} exited with code {proc.returncode}."
            )
        return sanitize_obj(payload, secret), (EXIT_OK if ok else EXIT_FAILED)
    except PublishHelperError as exc:
        safe_msg = redact_text(str(exc), secret) or "Publish failed."
        if isinstance(exc, UsageError):
            raise UsageError(safe_msg) from None
        raise PublishHelperError(safe_msg) from None
    except Exception as exc:
        raise PublishHelperError(
            redact_text(str(exc), secret) or "Unexpected publish error."
        ) from None


# --------------------------------------------------------------- Entrypoint


def emit_json(payload: dict[str, Any], exit_code: int) -> int:
    text = json.dumps(payload, ensure_ascii=False, indent=2) + "\n"
    sys.stdout.buffer.write(text.encode("utf-8"))
    sys.stdout.buffer.flush()
    return exit_code


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    if not args or args[0] in ("help", "--help", "-h"):
        sys.stdout.buffer.write(USAGE_TEXT.encode("utf-8"))
        sys.stdout.buffer.flush()
        return EXIT_OK
    if args[0] in ("version", "--version", "-V"):
        sys.stdout.buffer.write(f"npm_publish {VERSION}\n".encode("utf-8"))
        sys.stdout.buffer.flush()
        return EXIT_OK

    command = args[0]
    rest = args[1:]

    try:
        if command == "store":
            result, code = cmd_store(rest)
        elif command == "status":
            result, code = cmd_status(rest)
        elif command == "delete":
            result, code = cmd_delete(rest)
        elif command == "whoami":
            result, code = cmd_whoami(rest)
        elif command == "pack-check":
            result, code = cmd_pack_check(rest)
        elif command == "publish":
            result, code = _run_publish_or_stage("publish", rest)
        elif command == "stage":
            result, code = _run_publish_or_stage("stage", rest)
        else:
            raise UsageError(f"Unknown subcommand: {command}")
        return emit_json(result, code)
    except UsageError as exc:
        return emit_json(
            {"ok": False, "error": str(exc), "help": f'& "{CMD_PATH}" help'},
            EXIT_USAGE,
        )
    except PublishHelperError as exc:
        return emit_json({"ok": False, "error": str(exc)}, exc.code)
    except Exception as exc:
        return emit_json(
            {"ok": False, "error": f"{type(exc).__name__}: {exc}"},
            EXIT_FAILED,
        )


if __name__ == "__main__":
    sys.exit(main())
