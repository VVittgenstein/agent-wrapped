"""Offline automated test suite for scripts/npm_publish.py and npm package metadata.

Uses an isolated temporary Windows Credential Manager target (cleaned up in tearDown),
a 127.0.0.1 loopback HTTP mock registry, and temporary workspace copies so zero external
network requests are made and zero files in Z:\\agent-wrapped or C:\\Sys M are mutated.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import hashlib
import http.server
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import threading
import unittest
import uuid
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "npm_publish.py"
CMD_PATH = REPO_ROOT / "scripts" / "npm_publish.cmd"

_spec = importlib.util.spec_from_file_location("npm_publish_mod", SCRIPT_PATH)
assert _spec is not None and _spec.loader is not None
npm_pub = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(npm_pub)

FAKE_TOKEN = "npm_UnitTestGranularToken9876543210AbCdEf"


class _MockRegistryState:
    def __init__(self) -> None:
        self.username = "vvittgenstein"
        self.mode = "ok"
        self.requests: list[tuple[str, str, dict[str, str]]] = []


class _MockRegistryHandler(http.server.BaseHTTPRequestHandler):
    state: _MockRegistryState

    def log_message(self, fmt: str, *args: Any) -> None:
        return

    def _send_json(self, status: int, payload: dict[str, Any]) -> None:
        raw = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self) -> None:
        headers = {k.lower(): v for k, v in self.headers.items()}
        self.state.requests.append(("GET", self.path, headers))
        auth = headers.get("authorization", "")
        if self.path == "/-/whoami":
            if self.state.mode == "401" or auth != f"Bearer {FAKE_TOKEN}":
                self._send_json(
                    401,
                    {
                        "error": f"Unauthorized token {FAKE_TOKEN} rejected by registry"
                    },
                )
                return
            self._send_json(200, {"username": self.state.username})
            return
        self._send_json(404, {"error": "Not found"})


class NpmPublishHelperTests(unittest.TestCase):
    def setUp(self) -> None:
        self.home_npmrc = Path.home() / ".npmrc"
        self.home_npmrc_existed_before = self.home_npmrc.exists()
        self.real_cred_before = npm_pub.cred_read_full(npm_pub.DEFAULT_TARGET) is not None

        self.test_target = f"NPM/UnitTest-{os.getpid()}-{uuid.uuid4().hex[:10]}"
        self.state = _MockRegistryState()
        handler_cls = type("BoundRegistryHandler", (_MockRegistryHandler,), {"state": self.state})
        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler_cls)
        self.port = self.httpd.server_address[1]
        self.server_thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.server_thread.start()
        self.registry_url = f"http://127.0.0.1:{self.port}"

        self.temp_dir_obj = tempfile.TemporaryDirectory(prefix="agent-wrapped-npm-test-")
        self.temp_root = Path(self.temp_dir_obj.name)
        self.pkg_dir = self.temp_root / "pkg"
        self._populate_temp_pkg_dir(include_binary=True)

    def tearDown(self) -> None:
        try:
            npm_pub.cred_delete(self.test_target)
        finally:
            self.httpd.shutdown()
            self.httpd.server_close()
            self.temp_dir_obj.cleanup()

        real_cred_after = npm_pub.cred_read_full(npm_pub.DEFAULT_TARGET) is not None
        self.assertEqual(self.real_cred_before, real_cred_after)
        self.assertFalse((REPO_ROOT / ".npmrc").exists())
        if not self.home_npmrc_existed_before:
            self.assertFalse(self.home_npmrc.exists())

    def _populate_temp_pkg_dir(self, *, include_binary: bool) -> None:
        self.pkg_dir.mkdir(parents=True, exist_ok=True)
        (self.pkg_dir / "bin").mkdir(parents=True, exist_ok=True)
        (self.pkg_dir / "vendor").mkdir(parents=True, exist_ok=True)
        (self.pkg_dir / "scripts").mkdir(parents=True, exist_ok=True)

        for rel in (
            "package.json",
            "README.md",
            "LICENSE",
            "THIRD_PARTY_NOTICES.md",
            "bin/agent-wrapped.mjs",
        ):
            shutil.copy2(REPO_ROOT / rel, self.pkg_dir / rel)

        # Extra file outside package.json "files" allowlist to confirm npm pack excludes it
        (self.pkg_dir / "scripts" / "extra_dev_note.txt").write_text("dev-only\n", encoding="utf-8")

        bin_path = self.pkg_dir / "vendor" / "agent-wrapped.exe"
        if include_binary:
            bin_path.write_bytes(b"MZ" + b"\x00" * 128)
        elif bin_path.exists():
            bin_path.unlink()

    def _base_env(self, *, use_test_target: bool = True) -> dict[str, str]:
        env = os.environ.copy()
        for k in list(env.keys()):
            if k.startswith("NPM_PUBLISH_TEST_"):
                env.pop(k, None)
        env.pop("AGENT_BRIDGE", None)
        if use_test_target:
            env["NPM_PUBLISH_TEST_CRED_TARGET"] = self.test_target
            env["NPM_PUBLISH_TEST_REGISTRY_URL"] = self.registry_url
        return env

    def _run_py(
        self,
        args: list[str],
        *,
        env: dict[str, str] | None = None,
        stdin_text: str | None = None,
        via_cmd: bool = False,
    ) -> subprocess.CompletedProcess[str]:
        run_env = self._base_env() if env is None else env
        cmd = (
            [str(CMD_PATH), *args]
            if via_cmd
            else [sys.executable, "-B", "-X", "utf8", str(SCRIPT_PATH), *args]
        )
        return subprocess.run(
            cmd,
            env=run_env,
            input=stdin_text,
            capture_output=True,
            text=True,
            encoding="utf-8",
            timeout=60,
        )

    def test_01_help_and_version_and_cmd_launcher(self) -> None:
        proc_help = self._run_py(["help"])
        self.assertEqual(proc_help.returncode, 0, proc_help.stderr)
        self.assertIn("NPM/Publish-Token", proc_help.stdout)
        self.assertIn("whoami", proc_help.stdout)
        self.assertIn("pack-check", proc_help.stdout)
        self.assertIn("stage", proc_help.stdout)

        proc_cmd = self._run_py(["--version"], via_cmd=True)
        self.assertEqual(proc_cmd.returncode, 0, proc_cmd.stderr)
        self.assertIn("npm_publish 1.0.0", proc_cmd.stdout)

    def test_02_store_status_delete_isolated_credential_lifecycle(self) -> None:
        # 1. --test-secret-stdin must be rejected when targeting default NPM/Publish-Token
        prod_env = self._base_env(use_test_target=False)
        blocked = self._run_py(
            ["store", "--test-secret-stdin"],
            env=prod_env,
            stdin_text=FAKE_TOKEN + "\n",
        )
        self.assertEqual(blocked.returncode, 2)
        self.assertFalse(json.loads(blocked.stdout)["ok"])

        # 2. Initial status under isolated test target
        st0 = self._run_py(["status"])
        self.assertEqual(st0.returncode, 0)
        st0_json = json.loads(st0.stdout)
        self.assertFalse(st0_json["exists"])
        self.assertFalse(st0_json["configured"])
        self.assertEqual(st0_json["target"], self.test_target)

        # 3. Store token into isolated test target via --test-secret-stdin
        stored = self._run_py(
            ["store", "--test-secret-stdin"],
            stdin_text=FAKE_TOKEN + "\n",
            via_cmd=True,
        )
        self.assertEqual(stored.returncode, 0, stored.stderr)
        self.assertNotIn(FAKE_TOKEN, stored.stdout)
        self.assertNotIn(FAKE_TOKEN, stored.stderr)
        st_saved = json.loads(stored.stdout)
        self.assertTrue(st_saved["ok"])
        self.assertEqual(st_saved["target"], self.test_target)
        self.assertEqual(st_saved["username"], "npm")
        self.assertEqual(st_saved["char_length"], len(FAKE_TOKEN))
        self.assertTrue(st_saved["last_written"])

        # 4. Status reports metadata only, zero secret characters
        st1 = self._run_py(["status"])
        self.assertEqual(st1.returncode, 0)
        self.assertNotIn(FAKE_TOKEN, st1.stdout)
        st1_json = json.loads(st1.stdout)
        self.assertTrue(st1_json["exists"])
        self.assertEqual(st1_json["type"], 1)
        self.assertEqual(st1_json["persist"], 2)
        self.assertEqual(st1_json["char_length"], len(FAKE_TOKEN))

        # 5. Delete and verify removal
        del1 = self._run_py(["delete"])
        self.assertEqual(del1.returncode, 0)
        self.assertTrue(json.loads(del1.stdout)["deleted"])

        del2 = self._run_py(["delete"])
        self.assertEqual(del2.returncode, 0)
        self.assertFalse(json.loads(del2.stdout)["deleted"])

    def test_03_agent_bridge_and_exebox_desktop_guards(self) -> None:
        expected_wt_cmd = f'& "{CMD_PATH}" store'

        # Guard 1: AGENT_BRIDGE without --allow-bridge -> exit code 2 + Windows Terminal command
        env_bridge = self._base_env()
        env_bridge["AGENT_BRIDGE"] = "1"
        env_bridge["NPM_PUBLISH_TEST_DESKTOP_NAME"] = "Default"
        res_bridge = self._run_py(["store"], env=env_bridge)
        self.assertEqual(res_bridge.returncode, 2)
        err_bridge = json.loads(res_bridge.stdout)
        self.assertFalse(err_bridge["ok"])
        self.assertIn("AGENT_BRIDGE", err_bridge["error"])
        self.assertIn(expected_wt_cmd, err_bridge["error"])

        # Guard 2: Non-Default interactive desktop (exebox-*) -> exit code 2 + Windows Terminal command
        env_exebox = self._base_env()
        env_exebox["NPM_PUBLISH_TEST_DESKTOP_NAME"] = "exebox-4ZSTLO4J6MR6BYEPNOF2CHVM7P"
        res_exebox = self._run_py(["store", "--allow-bridge"], env=env_exebox)
        self.assertEqual(res_exebox.returncode, 2)
        err_exebox = json.loads(res_exebox.stdout)
        self.assertFalse(err_exebox["ok"])
        self.assertIn("exebox-4ZSTLO4J6MR6BYEPNOF2CHVM7P", err_exebox["error"])
        self.assertIn(expected_wt_cmd, err_exebox["error"])

        # Direct function check for real Win32 GetThreadDesktop + Default vs exebox-*
        real_desktop = npm_pub.get_current_desktop_name()
        self.assertIsInstance(real_desktop, str)
        self.assertGreater(len(real_desktop), 0)
        npm_pub.check_interactive_desktop("Default")
        with self.assertRaises(npm_pub.UsageError):
            npm_pub.check_interactive_desktop("exebox-UNITTEST")

    def test_04_invalid_token_format_rejection(self) -> None:
        invalid_samples = [
            "",
            "   ",
            f" {FAKE_TOKEN} ",
            f"{FAKE_TOKEN[:10]} {FAKE_TOKEN[10:]}",
            f"{FAKE_TOKEN[:10]}\t{FAKE_TOKEN[10:]}",
            f"{FAKE_TOKEN[:10]}\n{FAKE_TOKEN[10:]}",
            f"{FAKE_TOKEN[:10]}\x00{FAKE_TOKEN[10:]}",
            f"{FAKE_TOKEN[:10]}\x07{FAKE_TOKEN[10:]}",
            f"NPM_TOKEN={FAKE_TOKEN}",
            f"npm_token={FAKE_TOKEN}",
            f"NODE_AUTH_TOKEN={FAKE_TOKEN}",
            f"Bearer {FAKE_TOKEN}",
            f"bearer {FAKE_TOKEN}",
            f"_authToken={FAKE_TOKEN}",
            f"//registry.npmjs.org/:_authToken={FAKE_TOKEN}",
            f'"{FAKE_TOKEN}"',
            "npm_short",
        ]
        for sample in invalid_samples:
            cleaned, err = npm_pub.validate_npm_token(sample)
            self.assertEqual(cleaned, "", f"Expected rejection for {sample!r}")
            self.assertNotEqual(err, "", f"Expected error message for {sample!r}")

        # Verify CLI store --test-secret-stdin exits with code 2 on invalid token
        bad_cli = self._run_py(
            ["store", "--test-secret-stdin"],
            stdin_text=f"Bearer {FAKE_TOKEN}\n",
        )
        self.assertEqual(bad_cli.returncode, 2)
        self.assertNotIn(FAKE_TOKEN, bad_cli.stdout)
        self.assertFalse(json.loads(bad_cli.stdout)["ok"])

    def test_05_loopback_whoami_and_sync_scope_and_url_guard(self) -> None:
        npm_pub.cred_write(FAKE_TOKEN, target=self.test_target)

        # Non-loopback test registry override must be rejected with exit code 2
        bad_url_env = self._base_env()
        bad_url_env["NPM_PUBLISH_TEST_REGISTRY_URL"] = "https://example.com"
        bad_url_res = self._run_py(["whoami", "--pkg-dir", str(self.pkg_dir)], env=bad_url_env)
        self.assertEqual(bad_url_res.returncode, 2)

        # HTTP 401 whoami response echoing token must redact token completely
        self.state.mode = "401"
        unauth = self._run_py(["whoami", "--pkg-dir", str(self.pkg_dir)])
        self.assertEqual(unauth.returncode, 1)
        self.assertNotIn(FAKE_TOKEN, unauth.stdout)
        self.assertNotIn(FAKE_TOKEN, unauth.stderr)
        self.assertIn("[REDACTED]", json.loads(unauth.stdout)["error"])

        # Valid whoami with different account scope + --sync-scope
        self.state.mode = "ok"
        self.state.username = "yzz-npm-dev"

        check_only = self._run_py(["whoami", "--pkg-dir", str(self.pkg_dir)])
        self.assertEqual(check_only.returncode, 0, check_only.stderr)
        check_data = json.loads(check_only.stdout)
        self.assertTrue(check_data["ok"])
        self.assertEqual(check_data["username"], "yzz-npm-dev")
        self.assertFalse(check_data["scope_matches"])
        self.assertFalse(check_data["synced"])

        sync_res = self._run_py(["whoami", "--sync-scope", "--pkg-dir", str(self.pkg_dir)])
        self.assertEqual(sync_res.returncode, 0, sync_res.stderr)
        sync_data = json.loads(sync_res.stdout)
        self.assertTrue(sync_data["ok"])
        self.assertTrue(sync_data["scope_matches"])
        self.assertTrue(sync_data["synced"])
        self.assertTrue(sync_data["readme_updated"])
        self.assertEqual(sync_data["package_name"], "@yzz-npm-dev/agent-wrapped")

        updated_pkg = json.loads((self.pkg_dir / "package.json").read_text(encoding="utf-8"))
        self.assertEqual(updated_pkg["name"], "@yzz-npm-dev/agent-wrapped")
        updated_readme = (self.pkg_dir / "README.md").read_text(encoding="utf-8")
        self.assertIn("npx @yzz-npm-dev/agent-wrapped", updated_readme)
        self.assertNotIn("@vvittgenstein/agent-wrapped", updated_readme)

    def test_06_pack_check_verifies_tarball_allowlist(self) -> None:
        res = self._run_py(["pack-check", "--pkg-dir", str(self.pkg_dir)])
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        data = json.loads(res.stdout)
        self.assertTrue(data["ok"])
        self.assertEqual(
            set(data["files"]),
            {
                "package.json",
                "bin/agent-wrapped.mjs",
                "vendor/agent-wrapped.exe",
                "LICENSE",
                "THIRD_PARTY_NOTICES.md",
                "README.md",
            },
        )
        self.assertEqual(data["unexpected_files"], [])
        self.assertEqual(data["forbidden_files"], [])
        self.assertFalse((self.pkg_dir / ".npmrc").exists())

        # Missing binary must fail pack-check unless --allow-missing-binary is passed
        (self.pkg_dir / "vendor" / "agent-wrapped.exe").unlink()
        missing_res = self._run_py(["pack-check", "--pkg-dir", str(self.pkg_dir)])
        self.assertEqual(missing_res.returncode, 1)
        missing_data = json.loads(missing_res.stdout)
        self.assertFalse(missing_data["ok"])
        self.assertEqual(missing_data["missing_required"], ["vendor/agent-wrapped.exe"])

        allowed_res = self._run_py(
            ["pack-check", "--allow-missing-binary", "--pkg-dir", str(self.pkg_dir)]
        )
        self.assertEqual(allowed_res.returncode, 0)

    def test_07_publish_and_stage_in_memory_env_injection_and_redaction(self) -> None:
        npm_pub.cred_write(FAKE_TOKEN, target=self.test_target)

        # Create a mock npm-cli.mjs run by real node.exe to verify exact env injection & redaction
        mock_cli = self.temp_root / "mock-npm-cli.mjs"
        mock_cli.write_text(
            """import crypto from "node:crypto";
const args = process.argv.slice(2);
const regToken = process.env["npm_config_//registry.npmjs.org/:_authToken"] || "";
const digest = crypto.createHash("sha256").update(regToken, "utf8").digest("hex");
const hasPlainNpmToken = Boolean(process.env.NPM_TOKEN);
const hasTestVars = Object.keys(process.env).some((k) => k.toLowerCase().startsWith("npm_publish_test_"));
if (args.includes("leak-test")) {
  process.stdout.write(`stdout leak: ${regToken}\\n`);
  process.stderr.write(`stderr leak: ${regToken}\\n`);
  process.exit(1);
}
process.stdout.write(JSON.stringify({ args, tokenLen: regToken.length, digest, hasPlainNpmToken, hasTestVars }) + "\\n");
process.exit(0);
""",
            encoding="utf-8",
        )

        env = self._base_env()
        env["NPM_PUBLISH_TEST_NPM_CLI_JS"] = str(mock_cli)
        env["NPM_TOKEN"] = "stale_env_token_should_be_stripped"
        expected_sha256 = hashlib.sha256(FAKE_TOKEN.encode("utf-8")).hexdigest()

        # 1. Missing vendor/agent-wrapped.exe must fail with exit code 2
        self._populate_temp_pkg_dir(include_binary=False)
        no_bin = self._run_py(["publish", "--dry-run", "--pkg-dir", str(self.pkg_dir)], env=env)
        self.assertEqual(no_bin.returncode, 2)
        self._populate_temp_pkg_dir(include_binary=True)

        # 2. Scope mismatch between /-/whoami and package.json must fail with exit code 2
        self.state.username = "different_owner"
        mismatch = self._run_py(["publish", "--dry-run", "--pkg-dir", str(self.pkg_dir)], env=env)
        self.assertEqual(mismatch.returncode, 2)
        self.assertIn("--sync-scope", json.loads(mismatch.stdout)["error"])

        # 3. --skip-whoami without --dry-run must fail with exit code 2
        bad_skip = self._run_py(["publish", "--skip-whoami", "--pkg-dir", str(self.pkg_dir)], env=env)
        self.assertEqual(bad_skip.returncode, 2)

        # 4. Matching whoami + publish --dry-run --tag next
        self.state.username = "vvittgenstein"
        pub_ok = self._run_py(
            ["publish", "--dry-run", "--tag", "next", "--pkg-dir", str(self.pkg_dir)],
            env=env,
        )
        self.assertEqual(pub_ok.returncode, 0, pub_ok.stdout + pub_ok.stderr)
        self.assertNotIn(FAKE_TOKEN, pub_ok.stdout)
        pub_json = json.loads(pub_ok.stdout)
        self.assertTrue(pub_json["ok"])
        child_report = json.loads(pub_json["stdout"])
        self.assertEqual(child_report["tokenLen"], len(FAKE_TOKEN))
        self.assertEqual(child_report["digest"], expected_sha256)
        self.assertFalse(child_report["hasPlainNpmToken"])
        self.assertFalse(child_report["hasTestVars"])
        self.assertEqual(
            child_report["args"][:6],
            ["publish", "--access", "public", "--dry-run", "--tag", "next"],
        )

        # 5. Staged publishing workflow (npm stage publish --access public)
        stage_ok = self._run_py(
            ["stage", "--dry-run", "--pkg-dir", str(self.pkg_dir)],
            env=env,
        )
        self.assertEqual(stage_ok.returncode, 0, stage_ok.stdout + stage_ok.stderr)
        stage_report = json.loads(json.loads(stage_ok.stdout)["stdout"])
        self.assertEqual(
            stage_report["args"][:5],
            ["stage", "publish", "--access", "public", "--dry-run"],
        )
        self.assertEqual(stage_report["digest"], expected_sha256)

        # 6. Secret redaction when child npm prints token on stdout & stderr and fails
        leak_res = self._run_py(
            ["publish", "--dry-run", "--tag", "leak-test", "--pkg-dir", str(self.pkg_dir)],
            env=env,
        )
        self.assertEqual(leak_res.returncode, 1)
        self.assertNotIn(FAKE_TOKEN, leak_res.stdout)
        self.assertNotIn(FAKE_TOKEN, leak_res.stderr)
        leak_json = json.loads(leak_res.stdout)
        self.assertFalse(leak_json["ok"])
        self.assertIn("[REDACTED]", leak_json["stdout"])
        self.assertIn("[REDACTED]", leak_json["stderr"])
        self.assertIn("[REDACTED]", leak_json["error"])

        # 7. Zero .npmrc created anywhere
        self.assertFalse((self.pkg_dir / ".npmrc").exists())
        self.assertFalse((REPO_ROOT / ".npmrc").exists())
        if not self.home_npmrc_existed_before:
            self.assertFalse(self.home_npmrc.exists())

    def test_08_repo_package_prose_and_bytecode_hygiene(self) -> None:
        # 1. Verify package.json single bin command, zero dependencies, zero postinstall
        pkg = json.loads((REPO_ROOT / "package.json").read_text(encoding="utf-8"))
        self.assertEqual(pkg["name"], "@vvittgenstein/agent-wrapped")
        self.assertEqual(pkg["author"], "VVittgenstein")
        self.assertEqual(pkg["license"], "MIT")
        self.assertEqual(pkg["os"], ["win32"])
        self.assertEqual(pkg["cpu"], ["x64"])
        self.assertEqual(pkg["bin"], {"agent-wrapped": "bin/agent-wrapped.mjs"})
        self.assertNotIn("dependencies", pkg)
        self.assertNotIn("postinstall", pkg.get("scripts", {}))

        # 2. Verify zero em-dashes and zero contrast phrasing across all 10 owned files
        em_dash = chr(0x2014)
        contrast_en = re.compile(r"\bnot\s+[^,.;:\n]{1,60},\s*but\s+", re.IGNORECASE)
        contrast_zh = re.compile(
            r"(?:\u4e0d\u662f.{1,40}\u800c\u662f|\u662f.{1,40}\u4e0d\u662f)"
        )
        checked_files = [
            REPO_ROOT / ".gitignore",
            REPO_ROOT / "package.json",
            REPO_ROOT / "bin" / "agent-wrapped.mjs",
            REPO_ROOT / "LICENSE",
            REPO_ROOT / "THIRD_PARTY_NOTICES.md",
            REPO_ROOT / "assets" / "fonts" / "OFL.txt",
            REPO_ROOT / "README.md",
            REPO_ROOT / "scripts" / "npm_publish.py",
            REPO_ROOT / "scripts" / "npm_publish.cmd",
            REPO_ROOT / "tests" / "test_npm_publish.py",
        ]
        for path in checked_files:
            self.assertTrue(path.is_file(), f"Missing expected file: {path}")
            content = path.read_text(encoding="utf-8")
            self.assertNotIn(em_dash, content, f"Em-dash found in {path}")
            self.assertNotIn(em_dash * 2, content, f"Double em-dash found in {path}")
            self.assertIsNone(
                contrast_en.search(content),
                f"Forbidden English contrast phrasing detected in {path}",
            )
            self.assertIsNone(
                contrast_zh.search(content),
                f"Forbidden Chinese contrast phrasing detected in {path}",
            )

        # 3. Verify zero .pyc, __pycache__, or .npmrc files inside Z:\agent-wrapped
        pyc_files = list(REPO_ROOT.rglob("*.pyc"))
        pycache_dirs = list(REPO_ROOT.rglob("__pycache__"))
        npmrc_files = list(REPO_ROOT.rglob(".npmrc"))
        self.assertEqual(pyc_files, [])
        self.assertEqual(pycache_dirs, [])
        self.assertEqual(npmrc_files, [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
