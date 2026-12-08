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
import json
import os
from pathlib import Path
import queue
import re
import shutil
import subprocess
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

EXPECTED_PACK_FILES = frozenset({
    "package.json",
    "bin/agent-wrapped.mjs",
    "vendor/agent-wrapped.exe",
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
    "README.md",
})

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
  pack-check [--pkg-dir DIR] [--allow-missing-binary]
      Run npm pack --dry-run --json without credentials and verify tarball files.
  publish [--dry-run] [--tag TAG] [--otp CODE] [--skip-whoami] [--pkg-dir DIR]
      Verify vendor/agent-wrapped.exe and package scope, inject the token purely
      in child process memory, and run npm publish --access public.
  stage [--dry-run] [--tag TAG] [--otp CODE] [--skip-whoami] [--pkg-dir DIR]
      Run npm stage publish --access public with pure in-memory token injection
      for npm staged publishing.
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
    url = f"{registry_origin}/-/whoami"
    req = urllib.request.Request(
        url,
        method="GET",
        headers={
            "Authorization": f"Bearer {secret}",
            "Accept": "application/json",
            "User-Agent": f"agent-wrapped-npm-publish/{VERSION}",
        },
    )
    opener = (
        urllib.request.build_opener(urllib.request.ProxyHandler({}))
        if is_loopback
        else urllib.request.build_opener()
    )
    try:
        with opener.open(req, timeout=HTTP_TIMEOUT_SECONDS) as resp:
            raw_body = resp.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as exc:
        detail = ""
        with suppress(Exception):
            detail = exc.read().decode("utf-8", errors="replace")[:400].strip()
        safe_detail = redact_text(detail, secret)
        msg = f"npm /-/whoami failed with HTTP {exc.code}"
        if safe_detail:
            msg += f": {safe_detail}"
        raise PublishHelperError(msg) from None
    except urllib.error.URLError as exc:
        reason = redact_text(str(exc.reason), secret)
        raise PublishHelperError(f"Failed to reach {url}: {reason}") from None
    except OSError as exc:
        raise PublishHelperError(
            f"Network error contacting {url}: {redact_text(str(exc), secret)}"
        ) from None

    try:
        payload = json.loads(raw_body)
    except json.JSONDecodeError as exc:
        raise PublishHelperError(f"Invalid JSON returned from {url}: {exc}") from None

    if not isinstance(payload, dict) or not isinstance(payload.get("username"), str):
        raise PublishHelperError(f"Unexpected /-/whoami payload structure from {url}.")

    username = payload["username"].strip()
    scope = username.lower()
    if not NPM_USERNAME_RE.fullmatch(scope):
        raise PublishHelperError(
            f"Registry returned an unsupported npm username format: {redact_text(username, secret)!r}"
        )
    return username


def read_package_json(pkg_dir: Path) -> dict[str, Any]:
    pkg_json_path = pkg_dir / "package.json"
    try:
        data = json.loads(pkg_json_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise UsageError(f"Failed to parse {pkg_json_path}: {exc}") from None
    if not isinstance(data, dict):
        raise UsageError(f"{pkg_json_path} must contain a JSON object.")
    return data


def split_scoped_package_name(pkg_name: str) -> tuple[str, str]:
    m = SCOPED_PKG_RE.fullmatch(pkg_name.strip())
    if not m:
        raise UsageError(
            f"package.json 'name' must use scoped format '@<scope>/<name>', got: {pkg_name!r}"
        )
    return m.group(1), m.group(2)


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
        if lower in ("npm_token", "node_auth_token") or "_authtoken" in lower:
            continue
        if lower.startswith("npm_publish_test_"):
            continue
        env[k] = v

    env["NO_UPDATE_NOTIFIER"] = "1"
    env["npm_config_update_notifier"] = "false"
    env["npm_config_fund"] = "false"
    env["npm_config_audit"] = "false"

    if secret is not None:
        env["npm_config_//registry.npmjs.org/:_authToken"] = secret
        if is_loopback:
            parsed = urllib.parse.urlparse(registry_origin)
            env[f"npm_config_//{parsed.netloc}/:_authToken"] = secret

    return env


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
            raise UsageError(f"Unrecognized positional argument: {arg}")
        body = arg[2:]
        if "=" in body:
            name, val = body.split("=", 1)
            if name in flag_options:
                raise UsageError(f"--{name} is a boolean flag and does not take a value.")
            if name not in value_options:
                raise UsageError(f"Unsupported option: --{name}")
            if name in opts:
                raise UsageError(f"Duplicate option: --{name}")
            opts[name] = val
            i += 1
            continue
        name = body
        if name in flag_options:
            if name in opts:
                raise UsageError(f"Duplicate option: --{name}")
            opts[name] = True
            i += 1
            continue
        if name not in value_options:
            raise UsageError(f"Unsupported option: --{name}")
        if i + 1 >= len(args):
            raise UsageError(f"Missing value for option: --{name}")
        if name in opts:
            raise UsageError(f"Duplicate option: --{name}")
        opts[name] = args[i + 1]
        i += 2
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


def cmd_pack_check(raw_args: list[str]) -> tuple[dict[str, Any], int]:
    opts = parse_options(
        raw_args,
        value_options=frozenset({"pkg-dir"}),
        flag_options=frozenset({"allow-missing-binary"}),
    )
    _target, is_test_target = resolve_target()
    pkg_dir = resolve_pkg_dir(opts.get("pkg-dir"))
    npmrc_snap = snapshot_npmrc_paths(pkg_dir)
    node_exe, npm_cli_js = resolve_node_and_npm_cli(is_test_target)
    child_env = build_npm_child_env(
        secret=None,
        registry_origin=DEFAULT_REGISTRY_ORIGIN,
        is_loopback=False,
    )

    try:
        proc = subprocess.run(
            [node_exe, npm_cli_js, "pack", "--dry-run", "--json"],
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
            f"npm pack --dry-run failed (exit {proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}"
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
    for item in raw_files:
        if isinstance(item, dict) and isinstance(item.get("path"), str):
            packed_paths.append(item["path"].replace("\\", "/"))

    packed_set = set(packed_paths)
    forbidden_hits = [
        p
        for p in packed_paths
        if Path(p).name.lower() in (".npmrc", ".env")
        or p.lower().endswith((".pyc", ".pdb"))
    ]
    unexpected_files = sorted(p for p in packed_set if p not in EXPECTED_PACK_FILES)

    required = set(EXPECTED_PACK_FILES)
    if opts.get("allow-missing-binary"):
        required.discard("vendor/agent-wrapped.exe")
    missing_required = sorted(p for p in required if p not in packed_set)

    ok = not forbidden_hits and not unexpected_files and not missing_required
    result: dict[str, Any] = {
        "ok": ok,
        "name": entry.get("name"),
        "version": entry.get("version"),
        "size": entry.get("size"),
        "unpacked_size": entry.get("unpackedSize"),
        "entry_count": len(packed_paths),
        "files": sorted(packed_paths),
        "missing_required": missing_required,
        "unexpected_files": unexpected_files,
        "forbidden_files": forbidden_hits,
    }
    if not ok:
        problems: list[str] = []
        if forbidden_hits:
            problems.append(f"forbidden files present: {forbidden_hits}")
        if unexpected_files:
            problems.append(f"unexpected files present: {unexpected_files}")
        if missing_required:
            problems.append(f"missing required files: {missing_required}")
        result["error"] = "; ".join(problems)
        return result, EXIT_FAILED
    return result, EXIT_OK


def _run_publish_or_stage(action: str, raw_args: list[str]) -> tuple[dict[str, Any], int]:
    opts = parse_options(
        raw_args,
        value_options=frozenset({"tag", "otp", "pkg-dir"}),
        flag_options=frozenset({"dry-run", "skip-whoami"}),
    )
    dry_run = bool(opts.get("dry-run"))
    skip_whoami = bool(opts.get("skip-whoami"))
    if skip_whoami and not dry_run:
        raise UsageError("--skip-whoami is permitted only together with --dry-run.")

    tag = opts.get("tag")
    if tag is not None:
        if not NPM_TAG_RE.fullmatch(str(tag)):
            raise UsageError(f"Invalid dist-tag format: {tag!r}")

    otp = opts.get("otp")
    if otp is not None:
        if not re.fullmatch(r"^[0-9]{6,8}$", str(otp)):
            raise UsageError("Invalid --otp value; expected a 6 to 8 digit numeric code.")

    target, is_test_target = resolve_target()
    registry_origin, is_loopback = resolve_registry_origin(is_test_target)
    pkg_dir = resolve_pkg_dir(opts.get("pkg-dir"))

    vendor_exe = pkg_dir / "vendor" / "agent-wrapped.exe"
    if not vendor_exe.is_file() or vendor_exe.stat().st_size == 0:
        raise UsageError(
            f"Native binary is missing or empty at {vendor_exe}. Build vendor/agent-wrapped.exe before publishing."
        )

    pkg_data = read_package_json(pkg_dir)
    pkg_name = str(pkg_data.get("name", "")).strip()
    pkg_version = str(pkg_data.get("version", "")).strip()
    pkg_scope, pkg_base = split_scoped_package_name(pkg_name)

    npmrc_snap = snapshot_npmrc_paths(pkg_dir)
    secret = load_token_or_error(target)

    try:
        whoami_user: str | None = None
        if not skip_whoami:
            whoami_user = query_npm_whoami(secret, registry_origin, is_loopback)
            if whoami_user.lower() != pkg_scope.lower():
                raise UsageError(
                    f"package.json scope '@{pkg_scope}/{pkg_base}' does not match authenticated npm account "
                    f"'{whoami_user}'. Run 'npm_publish.cmd whoami --sync-scope' first."
                )

        node_exe, npm_cli_js = resolve_node_and_npm_cli(is_test_target)
        child_env = build_npm_child_env(
            secret=secret,
            registry_origin=registry_origin,
            is_loopback=is_loopback,
        )

        if action == "stage":
            npm_args = [node_exe, npm_cli_js, "stage", "publish", "--access", "public"]
        else:
            npm_args = [node_exe, npm_cli_js, "publish", "--access", "public"]

        if dry_run:
            npm_args.append("--dry-run")
        if tag is not None:
            npm_args.extend(["--tag", str(tag)])
        if otp is not None:
            npm_args.extend(["--otp", str(otp)])
        if is_loopback:
            npm_args.extend(["--registry", registry_origin])

        try:
            proc = subprocess.run(
                npm_args,
                cwd=str(pkg_dir),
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
