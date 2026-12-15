"""Offline mocked tests for scripts/npm_publish.py and npm package metadata.

Credential APIs, npm, and the registry are replaced with mocks. Package fixtures contain
synthetic files under the system temporary directory.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import hashlib
import io
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tarfile
import unittest
import uuid
from typing import Any
from unittest.mock import patch

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "npm_publish.py"
CMD_PATH = REPO_ROOT / "scripts" / "npm_publish.cmd"

_spec = importlib.util.spec_from_file_location("npm_publish_mod", SCRIPT_PATH)
assert _spec is not None and _spec.loader is not None
npm_pub = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(npm_pub)

FAKE_TOKEN = "npm_UnitTestGranularToken9876543210AbCdEf"


def _synthetic_executable(target: str) -> bytes:
    platform, cpu, _libc, _binary_path = npm_pub.NATIVE_TARGET_SPECS[target]
    if platform == "win32":
        data = bytearray(512)
        pe = 128
        data[:2] = b"MZ"
        data[60:64] = pe.to_bytes(4, "little")
        data[pe : pe + 4] = b"PE\0\0"
        data[pe + 4 : pe + 6] = (0x8664).to_bytes(2, "little")
        data[pe + 6 : pe + 8] = (1).to_bytes(2, "little")
        data[pe + 20 : pe + 22] = (112).to_bytes(2, "little")
        data[pe + 22 : pe + 24] = (2).to_bytes(2, "little")
        data[pe + 24 : pe + 26] = (0x20B).to_bytes(2, "little")
        return bytes(data)
    if platform == "linux":
        loader = (
            b"/lib64/ld-linux-x86-64.so.2\0"
            if cpu == "x64"
            else b"/lib/ld-linux-aarch64.so.1\0"
        )
        data = bytearray(512)
        data[:4] = b"\x7fELF"
        data[4:7] = b"\x02\x01\x01"
        data[16:18] = (3).to_bytes(2, "little")
        data[18:20] = (62 if cpu == "x64" else 183).to_bytes(2, "little")
        data[32:40] = (64).to_bytes(8, "little")
        data[54:56] = (56).to_bytes(2, "little")
        data[56:58] = (2).to_bytes(2, "little")
        data[64:68] = (1).to_bytes(4, "little")
        data[68:72] = (5).to_bytes(4, "little")
        data[72:80] = (0).to_bytes(8, "little")
        data[96:104] = (512).to_bytes(8, "little")
        second = 64 + 56
        data[second : second + 4] = (3).to_bytes(4, "little")
        data[second + 8 : second + 16] = (256).to_bytes(8, "little")
        data[second + 32 : second + 40] = len(loader).to_bytes(8, "little")
        data[256 : 256 + len(loader)] = loader
        return bytes(data)
    data = bytearray(64)
    data[:4] = (0xFEEDFACF).to_bytes(4, "little")
    data[4:8] = (0x01000007 if cpu == "x64" else 0x0100000C).to_bytes(4, "little")
    data[12:16] = (2).to_bytes(4, "little")
    data[16:20] = (1).to_bytes(4, "little")
    data[20:24] = (8).to_bytes(4, "little")
    return bytes(data)


class NpmPublishHelperTests(unittest.TestCase):
    def setUp(self) -> None:
        self.test_target = f"NPM/UnitTest-{os.getpid()}-{uuid.uuid4().hex[:10]}"
        self.temp_dir_obj = tempfile.TemporaryDirectory(prefix="agent-wrapped-npm-test-")
        self.temp_root = Path(self.temp_dir_obj.name)
        self.pkg_dir = self.temp_root / "pkg"
        self._populate_temp_pkg_dir()

    def tearDown(self) -> None:
        self.temp_dir_obj.cleanup()

    def _populate_temp_pkg_dir(self) -> None:
        self.pkg_dir.mkdir(parents=True, exist_ok=True)
        (self.pkg_dir / "bin").mkdir(parents=True, exist_ok=True)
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

    def _populate_native_pkg(self, target: str, binary: bytes | None = None) -> Path:
        pkg_dir = self.temp_root / target
        pkg_dir.mkdir(parents=True, exist_ok=True)
        root_pkg = json.loads((REPO_ROOT / "package.json").read_text(encoding="utf-8"))
        platform, cpu, libc, binary_path = npm_pub.NATIVE_TARGET_SPECS[target]
        manifest: dict[str, Any] = {
            "name": f"{root_pkg['name']}-{target}",
            "version": root_pkg["version"],
            "description": f"Native executable for {root_pkg['name']} ({target})",
            "license": root_pkg["license"],
            "repository": root_pkg["repository"],
            "engines": root_pkg["engines"],
            "os": [platform],
            "cpu": [cpu],
        }
        if libc:
            manifest["libc"] = [libc]
            manifest["glibcRequired"] = "2.36"
        manifest["files"] = ["LICENSE", "THIRD_PARTY_NOTICES.md", binary_path]
        (pkg_dir / "package.json").write_text(
            json.dumps(manifest, ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8",
        )
        for rel in ("LICENSE", "THIRD_PARTY_NOTICES.md"):
            shutil.copy2(REPO_ROOT / rel, pkg_dir / rel)
        executable = pkg_dir / binary_path
        executable.parent.mkdir(parents=True, exist_ok=True)
        executable.write_bytes(binary if binary is not None else _synthetic_executable(target))
        return pkg_dir

    def _mock_pack_result(
        self,
        pkg_dir: Path,
        *,
        file_paths: list[str] | None = None,
        name: str | None = None,
        version: str | None = None,
    ) -> subprocess.CompletedProcess[str]:
        pkg_data = json.loads((pkg_dir / "package.json").read_text(encoding="utf-8"))
        layout = npm_pub.package_layout(pkg_data)
        paths = sorted(layout["expected_files"]) if file_paths is None else file_paths
        payload = [
            {
                "name": name if name is not None else pkg_data["name"],
                "version": version if version is not None else pkg_data["version"],
                "size": 120,
                "unpackedSize": 512,
                "files": [
                    {"path": path, "mode": 0o755 if path.startswith("bin/") else 0o644}
                    for path in paths
                ],
            }
        ]
        return subprocess.CompletedProcess(
            args=["node", "npm-cli.js", "pack"],
            returncode=0,
            stdout=json.dumps(payload),
            stderr="",
        )

    def _write_package_tarball(
        self,
        pkg_dir: Path,
        filename: str,
        *,
        extra_files: dict[str, bytes] | None = None,
        bin_mode: int = 0o755,
    ) -> Path:
        pkg_data = json.loads((pkg_dir / "package.json").read_text(encoding="utf-8"))
        layout = npm_pub.package_layout(pkg_data)
        output_dir = self.temp_root / "tarballs" / filename.removesuffix(".tgz")
        output_dir.mkdir(parents=True, exist_ok=True)
        tarball = output_dir / filename
        files = {relative: (pkg_dir / relative).read_bytes() for relative in layout["expected_files"]}
        if extra_files:
            files.update(extra_files)
        with tarfile.open(tarball, mode="w:gz", format=tarfile.USTAR_FORMAT) as archive:
            for relative, data in sorted(files.items()):
                member = tarfile.TarInfo(f"package/{relative}")
                member.size = len(data)
                member.mode = bin_mode if relative.startswith("bin/") else 0o644
                member.mtime = 0
                member.uid = 0
                member.gid = 0
                archive.addfile(member, io.BytesIO(data))
        return tarball

    def _run_preflight(
        self,
        pkg_dir: Path,
        *,
        file_paths: list[str] | None = None,
        name: str | None = None,
        version: str | None = None,
    ) -> tuple[dict[str, Any], int]:
        proc = self._mock_pack_result(
            pkg_dir,
            file_paths=file_paths,
            name=name,
            version=version,
        )
        with (
            patch.object(npm_pub, "snapshot_npmrc_paths", return_value={}),
            patch.object(npm_pub, "assert_no_npmrc_created"),
            patch.object(npm_pub, "resolve_node_and_npm_cli", return_value=("node", "npm-cli.js")),
            patch.object(npm_pub.subprocess, "run", return_value=proc),
        ):
            result, code, _pkg_data, _layout = npm_pub.run_package_preflight(
                pkg_dir,
                is_test_target=True,
            )
        return result, code

    def _base_env(self, *, use_test_target: bool = True) -> dict[str, str]:
        env = os.environ.copy()
        for k in list(env.keys()):
            if k.startswith("NPM_PUBLISH_TEST_"):
                env.pop(k, None)
        env.pop("AGENT_BRIDGE", None)
        if use_test_target:
            env["NPM_PUBLISH_TEST_CRED_TARGET"] = self.test_target
        return env

    def _run_py(
        self,
        args: list[str],
        *,
        env: dict[str, str] | None = None,
        stdin_text: str | None = None,
    ) -> subprocess.CompletedProcess[str]:
        run_env = self._base_env() if env is None else env
        return subprocess.run(
            [sys.executable, "-B", "-X", "utf8", str(SCRIPT_PATH), *args],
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

        proc_version = self._run_py(["--version"])
        self.assertEqual(proc_version.returncode, 0, proc_version.stderr)
        self.assertIn("npm_publish 1.0.0", proc_version.stdout)

        launcher = CMD_PATH.read_text(encoding="utf-8")
        self.assertIn("py -3 -B -X utf8", launcher)
        self.assertIn("python -B -X utf8", launcher)
        self.assertIn("%~dp0npm_publish.py", launcher)

    def test_02_credential_commands_are_mocked_without_writes(self) -> None:
        # 1. --test-secret-stdin must be rejected when targeting default NPM/Publish-Token
        prod_env = self._base_env(use_test_target=False)
        blocked = self._run_py(
            ["store", "--test-secret-stdin"],
            env=prod_env,
            stdin_text=FAKE_TOKEN + "\n",
        )
        self.assertEqual(blocked.returncode, 2)
        self.assertFalse(json.loads(blocked.stdout)["ok"])

        with patch.dict(os.environ, {"NPM_PUBLISH_TEST_CRED_TARGET": self.test_target}):
            with patch.object(npm_pub, "cred_read_full", return_value=None) as read_mock:
                status, status_code = npm_pub.cmd_status([])
            self.assertEqual(status_code, 0)
            self.assertFalse(status["exists"])
            self.assertEqual(status["target"], self.test_target)
            read_mock.assert_called_once_with(self.test_target)

            with patch.object(npm_pub, "cred_delete", return_value=False) as delete_mock:
                deleted, deleted_code = npm_pub.cmd_delete([])
            self.assertEqual(deleted_code, 0)
            self.assertFalse(deleted["deleted"])
            delete_mock.assert_called_once_with(self.test_target)

        # No test path invokes CredWriteW or changes a credential entry.
        with patch.object(npm_pub, "cred_write", side_effect=AssertionError("credential write")):
            cleaned, error = npm_pub.validate_npm_token("Bearer " + FAKE_TOKEN)
        self.assertEqual(cleaned, "")
        self.assertTrue(error)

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
        env_exebox["NPM_PUBLISH_TEST_DESKTOP_NAME"] = "exebox-UNITTEST"
        res_exebox = self._run_py(["store", "--allow-bridge"], env=env_exebox)
        self.assertEqual(res_exebox.returncode, 2)
        err_exebox = json.loads(res_exebox.stdout)
        self.assertFalse(err_exebox["ok"])
        self.assertIn("exebox-UNITTEST", err_exebox["error"])
        self.assertIn(expected_wt_cmd, err_exebox["error"])

        # Direct guard checks use only synthetic desktop names.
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

    def test_05_mocked_whoami_scope_sync_and_url_guard(self) -> None:
        with patch.dict(
            os.environ,
            {
                "NPM_PUBLISH_TEST_CRED_TARGET": self.test_target,
                "NPM_PUBLISH_TEST_REGISTRY_URL": "https://example.com",
            },
        ):
            with self.assertRaises(npm_pub.UsageError):
                npm_pub.cmd_whoami(["--pkg-dir", str(self.pkg_dir)])

        with (
            patch.dict(os.environ, {"NPM_PUBLISH_TEST_CRED_TARGET": self.test_target}),
            patch.object(npm_pub, "load_token_or_error", return_value=FAKE_TOKEN),
            patch.object(npm_pub, "query_npm_whoami", return_value="example-dev"),
        ):
            check_data, check_code = npm_pub.cmd_whoami(["--pkg-dir", str(self.pkg_dir)])
            self.assertEqual(check_code, 0)
            self.assertEqual(check_data["username"], "example-dev")
            self.assertFalse(check_data["scope_matches"])
            self.assertFalse(check_data["synced"])

            sync_data, sync_code = npm_pub.cmd_whoami(
                ["--sync-scope", "--pkg-dir", str(self.pkg_dir)]
            )
            self.assertEqual(sync_code, 0)
            self.assertTrue(sync_data["scope_matches"])
            self.assertTrue(sync_data["synced"])
            self.assertTrue(sync_data["readme_updated"])
            self.assertEqual(sync_data["package_name"], "@example-dev/agent-wrapped")

        updated_pkg = json.loads((self.pkg_dir / "package.json").read_text(encoding="utf-8"))
        self.assertEqual(updated_pkg["name"], "@example-dev/agent-wrapped")
        self.assertEqual(
            updated_pkg["optionalDependencies"],
            {
                f"@example-dev/agent-wrapped-{target}": updated_pkg["version"]
                for target in npm_pub.NATIVE_TARGETS
            },
        )
        updated_readme = (self.pkg_dir / "README.md").read_text(encoding="utf-8")
        self.assertIn("npx @example-dev/agent-wrapped", updated_readme)
        self.assertNotIn("@vvittgenstein/agent-wrapped", updated_readme)

    def test_06_pack_check_validates_root_and_all_native_payloads(self) -> None:
        data, code = self._run_preflight(self.pkg_dir)
        self.assertEqual(code, 0, data)
        self.assertTrue(data["ok"])
        self.assertEqual(data["package_type"], "root")
        self.assertEqual(
            set(data["files"]),
            {
                "package.json",
                "bin/agent-wrapped.mjs",
                "LICENSE",
                "THIRD_PARTY_NOTICES.md",
                "README.md",
            },
        )
        self.assertEqual(data["unexpected_files"], [])
        self.assertNotIn("vendor/agent-wrapped.exe", data["files"])

        root_tarball = self._write_package_tarball(self.pkg_dir, "agent-wrapped-root.tgz")
        root_tarball_result, root_tarball_code = npm_pub.cmd_pack_check(
            ["--package-tarball", str(root_tarball)]
        )
        self.assertEqual(root_tarball_code, 0, root_tarball_result)
        self.assertEqual(root_tarball_result["source"], "package-tarball")
        self.assertEqual(root_tarball_result["package_type"], "root")

        # Reject the former vendor executable even if npm's file listing includes it.
        old_layout, old_code = self._run_preflight(
            self.pkg_dir,
            file_paths=sorted(npm_pub.ROOT_PACKAGE_FILES | {"vendor/agent-wrapped.exe"}),
        )
        self.assertEqual(old_code, npm_pub.EXIT_FAILED)
        self.assertIn("vendor/agent-wrapped.exe", old_layout["unexpected_files"])
        old_tarball = self._write_package_tarball(
            self.pkg_dir,
            "agent-wrapped-legacy-layout.tgz",
            extra_files={"vendor/agent-wrapped.exe": b"MZ" + b"\0" * 128},
        )
        old_tarball_result, old_tarball_code = npm_pub.cmd_pack_check(
            ["--package-tarball", str(old_tarball)]
        )
        self.assertEqual(old_tarball_code, npm_pub.EXIT_FAILED)
        self.assertIn("vendor/agent-wrapped.exe", old_tarball_result["unexpected_files"])

        # Each package name, platform metadata, executable format, and architecture must agree.
        for target in npm_pub.NATIVE_TARGETS:
            native_dir = self._populate_native_pkg(target)
            native, native_code = self._run_preflight(native_dir)
            self.assertEqual(native_code, 0, f"{target}: {native}")
            self.assertEqual(native["package_type"], "native")
            self.assertEqual(native["target"], target)
            self.assertTrue(native["native_sha256"])
            native_tarball = self._write_package_tarball(
                native_dir,
                f"{target}.tgz",
            )
            native_tarball_result, native_tarball_code = npm_pub.cmd_pack_check(
                ["--package-tarball", str(native_tarball)]
            )
            self.assertEqual(native_tarball_code, 0, f"{target}: {native_tarball_result}")
            self.assertEqual(native_tarball_result["target"], target)

        mismatched_version_dir = self._populate_native_pkg("darwin-arm64")
        native_manifest_path = mismatched_version_dir / "package.json"
        native_manifest = json.loads(native_manifest_path.read_text(encoding="utf-8"))
        native_manifest["version"] = "9.9.9"
        native_manifest_path.write_text(json.dumps(native_manifest), encoding="utf-8")
        with (
            patch.object(npm_pub, "snapshot_npmrc_paths", return_value={}),
            patch.object(npm_pub, "resolve_node_and_npm_cli", return_value=("node", "npm-cli.js")),
            patch.object(npm_pub.subprocess, "run") as pack_mock,
            self.assertRaises(npm_pub.UsageError),
        ):
            npm_pub.run_package_preflight(mismatched_version_dir, is_test_target=True)
        pack_mock.assert_not_called()

        malformed_dir = self._populate_native_pkg("linux-x64-gnu")
        malformed = bytearray((malformed_dir / "bin" / "agent-wrapped").read_bytes())
        malformed[18:20] = (183).to_bytes(2, "little")
        (malformed_dir / "bin" / "agent-wrapped").write_bytes(malformed)
        with (
            patch.object(npm_pub, "snapshot_npmrc_paths", return_value={}),
            patch.object(npm_pub, "resolve_node_and_npm_cli", return_value=("node", "npm-cli.js")),
            patch.object(npm_pub.subprocess, "run") as pack_mock,
            self.assertRaises(npm_pub.UsageError),
        ):
            npm_pub.run_package_preflight(malformed_dir, is_test_target=True)
        pack_mock.assert_not_called()
        malformed_tarball = self._write_package_tarball(
            malformed_dir,
            "linux-x64-gnu-wrong-arch.tgz",
        )
        with self.assertRaises(npm_pub.UsageError):
            npm_pub.run_tarball_preflight(malformed_tarball)

        legacy_dir = self._populate_native_pkg("win32-x64")
        with (
            patch.object(
                npm_pub.hashlib,
                "sha256",
                return_value=type(
                    "DigestStub",
                    (),
                    {"hexdigest": lambda self: npm_pub.LEGACY_VENDOR_EXECUTABLE_SHA256},
                )(),
            ),
            self.assertRaises(npm_pub.UsageError),
        ):
            npm_pub.validate_native_executable(
                legacy_dir / "bin" / "agent-wrapped.exe",
                "win32-x64",
            )

    def test_06b_linux_tarball_requires_glibc_version(self) -> None:
        folder = self._populate_native_pkg("linux-x64-gnu")
        manifest = json.loads((folder / "package.json").read_text(encoding="utf-8"))
        manifest.pop("glibcRequired")
        for value in (None, "", 2.36, "2", "2.36\n", "2.36beta", "2.3.4.5"):
            with self.subTest(value=value):
                invalid = dict(manifest)
                if value is not None:
                    invalid["glibcRequired"] = value
                archive = self._write_package_tarball(
                    folder, "bad-glibc.tgz", extra_files={"package.json": json.dumps(invalid).encode()}
                )
                with self.assertRaisesRegex(npm_pub.UsageError, "glibcRequired"):
                    npm_pub.cmd_pack_check(["--package-tarball", str(archive)])

    def test_06c_reject_missing_unix_execute_bit(self) -> None:
        for target in ("linux-arm64-gnu", "darwin-x64"):
            with self.subTest(target=target):
                folder = self._populate_native_pkg(target)
                archive = self._write_package_tarball(folder, "nonexec.tgz", bin_mode=0o644)
                result, code = npm_pub.cmd_pack_check(["--package-tarball", str(archive)])
                self.assertEqual(code, npm_pub.EXIT_FAILED)
                self.assertIn("unexpected file modes", result["error"])
                proc = self._mock_pack_result(folder)
                files = json.loads(proc.stdout)
                for item in files[0]["files"]:
                    item["mode"] = 0o644
                proc.stdout = json.dumps(files)
                with patch.object(self, "_mock_pack_result", return_value=proc):
                    result, code = self._run_preflight(folder)
                self.assertEqual(code, npm_pub.EXIT_FAILED)
                self.assertIn("unexpected file modes", result["error"])

    def test_06d_reject_publish_overrides_in_tarballs(self) -> None:
        for folder in (self.pkg_dir, self._populate_native_pkg("win32-x64")):
            manifest = json.loads((folder / "package.json").read_text(encoding="utf-8"))
            for field, value in {
                "tag": "other",
                "publishConfig": {"tag": "other"},
                "registry": "https://example.invalid/",
                "access": "restricted",
                "dist-tags": {"latest": "0.0.1"},
            }.items():
                with self.subTest(package=manifest["name"], field=field):
                    data = json.dumps({**manifest, field: value}).encode()
                    archive = self._write_package_tarball(
                        folder, "override.tgz", extra_files={"package.json": data}
                    )
                    with self.assertRaisesRegex(npm_pub.UsageError, field):
                        npm_pub.cmd_pack_check(["--package-tarball", str(archive)])

    def test_07_publish_and_stage_keep_workflows_and_credentials_isolated(self) -> None:
        calls: list[tuple[list[str], dict[str, str]]] = []
        native_dir = self._populate_native_pkg("darwin-arm64")
        native_tarball = self._write_package_tarball(native_dir, "darwin-arm64.tgz")

        def mock_npm_run(command: list[str], **kwargs: Any) -> subprocess.CompletedProcess[str]:
            child_env = kwargs["env"]
            calls.append((command, child_env))
            self.assertNotIn("NPM_TOKEN", child_env)
            self.assertNotIn("NODE_AUTH_TOKEN", child_env)
            self.assertNotIn("NPM_PUBLISH_TEST_CRED_TARGET", child_env)
            user = Path(child_env["npm_config_userconfig"])
            global_config = Path(child_env["npm_config_globalconfig"])
            self.assertNotEqual(user, global_config)
            self.assertEqual(user.parent, global_config.parent)
            self.assertEqual(user.parent.parent.resolve(), Path(tempfile.gettempdir()).resolve())
            self.assertEqual(list(user.parent.iterdir()), [])
            self.assertEqual(child_env["npm_config_ignore_scripts"], "true")
            if "--dry-run" in command:
                self.assertEqual(child_env["npm_config_offline"], "true")
                self.assertFalse(any("_authtoken" in key.lower() for key in child_env))
            if "pack" in command:
                return self._mock_pack_result(self.pkg_dir)
            if "--tag" in command and "leak-test" in command:
                self.assertEqual(child_env["npm_config_//registry.npmjs.org/:_authToken"], FAKE_TOKEN)
                return subprocess.CompletedProcess(
                    command,
                    1,
                    stdout=f"stdout leak: {FAKE_TOKEN}",
                    stderr=f"stderr leak: {FAKE_TOKEN}",
                )
            return subprocess.CompletedProcess(command, 0, stdout=json.dumps({"args": command[2:]}), stderr="")

        env = {
            "NPM_PUBLISH_TEST_CRED_TARGET": self.test_target,
            "NPM_TOKEN": "ambient-token",
            "NODE_AUTH_TOKEN": "ambient-node-token",
            "npm_config_//registry.npmjs.org/:_authToken": "ambient-auth-token",
            "npm_config_userconfig": "ambient-user-config",
            "NPM_PUBLISH_TEST_NPM_CLI_JS": "ambient-test-path",
        }
        with (
            patch.dict(os.environ, env),
            patch.object(npm_pub, "snapshot_npmrc_paths", return_value={}),
            patch.object(npm_pub, "assert_no_npmrc_created"),
            patch.object(npm_pub, "resolve_node_and_npm_cli", return_value=("node", "npm-cli.js")),
            patch.object(npm_pub, "load_token_or_error", return_value=FAKE_TOKEN) as load,
            patch.object(npm_pub, "query_npm_whoami", return_value="vvittgenstein") as whoami,
            patch.object(npm_pub.subprocess, "run", side_effect=mock_npm_run),
        ):
            pub, pub_code = npm_pub._run_publish_or_stage(
                "publish",
                ["--dry-run", "--tag", "next", "--pkg-dir", str(self.pkg_dir)],
            )
            self.assertEqual(pub_code, 0, pub)
            self.assertTrue(pub["ok"])
            self.assertEqual(pub["package_type"], "root")
            publish_report = json.loads(pub["stdout"])
            self.assertEqual(
                publish_report["args"],
                ["publish", "--access", "public", "--dry-run", "--tag", "next"],
            )
            self.assertIsNone(pub["whoami"])

            native_pub, native_code = npm_pub._run_publish_or_stage(
                "publish",
                ["--dry-run", "--package-tarball", str(native_tarball)],
            )
            self.assertEqual(native_code, 0, native_pub)
            self.assertEqual(native_pub["package_type"], "native")
            self.assertEqual(native_pub["target"], "darwin-arm64")
            self.assertEqual(native_pub["source"], "package-tarball")
            native_report = json.loads(native_pub["stdout"])
            self.assertEqual(
                native_report["args"],
                ["publish", str(native_tarball), "--access", "public", "--dry-run"],
            )

            stage, stage_code = npm_pub._run_publish_or_stage(
                "stage",
                ["--dry-run", "--pkg-dir", str(self.pkg_dir)],
            )
            self.assertEqual(stage_code, 0, stage)
            stage_report = json.loads(stage["stdout"])
            self.assertEqual(
                stage_report["args"],
                ["stage", "publish", "--access", "public", "--dry-run"],
            )

            load.assert_not_called()
            whoami.assert_not_called()
            # Only the fully mocked error path exercises token redaction.
            leak, leak_code = npm_pub._run_publish_or_stage(
                "publish",
                ["--tag", "leak-test", "--pkg-dir", str(self.pkg_dir)],
            )
            self.assertEqual(leak_code, npm_pub.EXIT_FAILED)
            self.assertNotIn(FAKE_TOKEN, leak["stdout"])
            self.assertNotIn(FAKE_TOKEN, leak["stderr"])
            self.assertIn("[REDACTED]", leak["stdout"])
            self.assertIn("[REDACTED]", leak["stderr"])
            self.assertIn("[REDACTED]", leak["error"])

        config_dirs = {Path(env["npm_config_userconfig"]).parent for _, env in calls}
        self.assertEqual(len(config_dirs), len(calls))
        self.assertFalse(any(folder.exists() for folder in config_dirs))
        pack_calls = [command for command, _env in calls if "pack" in command]
        self.assertEqual(len(pack_calls), 3)
        for command in pack_calls:
            self.assertIn("--ignore-scripts", command)

    def test_07b_publish_stops_on_invalid_optional_dependencies_before_token_load(self) -> None:
        root_json = self.pkg_dir / "package.json"
        manifest = json.loads(root_json.read_text(encoding="utf-8"))
        manifest["optionalDependencies"].pop(next(iter(manifest["optionalDependencies"])))
        root_json.write_text(json.dumps(manifest), encoding="utf-8")
        with (
            patch.dict(os.environ, {"NPM_PUBLISH_TEST_CRED_TARGET": self.test_target}),
            patch.object(npm_pub, "load_token_or_error") as token_mock,
            self.assertRaises(npm_pub.UsageError),
        ):
            npm_pub._run_publish_or_stage(
                "publish",
                ["--dry-run", "--pkg-dir", str(self.pkg_dir)],
            )
        token_mock.assert_not_called()

    def test_07c_native_directory_publish_requires_packer_tarball(self) -> None:
        native_dir = self._populate_native_pkg("linux-arm64-gnu")
        pack_result = self._mock_pack_result(native_dir)
        with (
            patch.dict(os.environ, {"NPM_PUBLISH_TEST_CRED_TARGET": self.test_target}),
            patch.object(npm_pub, "snapshot_npmrc_paths", return_value={}),
            patch.object(npm_pub, "assert_no_npmrc_created"),
            patch.object(npm_pub, "resolve_node_and_npm_cli", return_value=("node", "npm-cli.js")),
            patch.object(npm_pub.subprocess, "run", return_value=pack_result),
            patch.object(npm_pub, "load_token_or_error") as token_mock,
            self.assertRaises(npm_pub.UsageError),
        ):
            npm_pub._run_publish_or_stage(
                "publish",
                ["--dry-run", "--pkg-dir", str(native_dir)],
            )
        token_mock.assert_not_called()

    def test_08_repo_package_prose_and_bytecode_hygiene(self) -> None:
        # 1. Verify root package metadata and the five exact optional dependencies
        pkg = json.loads((REPO_ROOT / "package.json").read_text(encoding="utf-8"))
        self.assertEqual(pkg["name"], "@vvittgenstein/agent-wrapped")
        self.assertEqual(pkg["author"], "VVittgenstein")
        self.assertEqual(pkg["license"], "MIT")
        self.assertEqual(set(pkg["os"]), {"win32", "linux", "darwin"})
        self.assertEqual(set(pkg["cpu"]), {"x64", "arm64"})
        self.assertEqual(pkg["bin"], {"agent-wrapped": "bin/agent-wrapped.mjs"})
        self.assertNotIn("dependencies", pkg)
        self.assertNotIn("postinstall", pkg.get("scripts", {}))
        self.assertEqual(
            pkg["optionalDependencies"],
            {
                f"@vvittgenstein/agent-wrapped-{target}": pkg["version"]
                for target in npm_pub.NATIVE_TARGETS
            },
        )
        self.assertEqual(npm_pub.package_layout(pkg)["package_type"], "root")
        self.assertEqual(
            npm_pub.NATIVE_TARGETS,
            (
                "win32-x64",
                "linux-x64-gnu",
                "linux-arm64-gnu",
                "darwin-x64",
                "darwin-arm64",
            ),
        )
        self.assertEqual(
            npm_pub.NATIVE_TARGET_SPECS,
            {
                "win32-x64": ("win32", "x64", None, "bin/agent-wrapped.exe"),
                "linux-x64-gnu": ("linux", "x64", "glibc", "bin/agent-wrapped"),
                "linux-arm64-gnu": ("linux", "arm64", "glibc", "bin/agent-wrapped"),
                "darwin-x64": ("darwin", "x64", None, "bin/agent-wrapped"),
                "darwin-arm64": ("darwin", "arm64", None, "bin/agent-wrapped"),
            },
        )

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

        # 3. Verify the helper test directories contain no bytecode or config files.
        owned_dirs = (REPO_ROOT / "scripts", REPO_ROOT / "tests")
        pyc_files = [path for root in owned_dirs for path in root.rglob("*.pyc")]
        pycache_dirs = [path for root in owned_dirs for path in root.rglob("__pycache__")]
        npmrc_files = list(self.temp_root.rglob(".npmrc"))
        self.assertEqual(pyc_files, [])
        self.assertEqual(pycache_dirs, [])
        self.assertEqual(npmrc_files, [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
