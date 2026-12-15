"""Offline regression tests for npm publication boundaries."""

import ctypes
from email.message import Message
import importlib.util
import io
import json
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch
import urllib.error
import urllib.request
from urllib.response import addinfourl


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "npm_publish.py"
spec = importlib.util.spec_from_file_location("publish_safety_helper", SCRIPT)
pub = importlib.util.module_from_spec(spec)
with patch.object(ctypes, "WinDLL", create=True):
    spec.loader.exec_module(pub)

MARKER = "synthetic-test-marker-only"


class PublishSafetyTests(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.object(pub.os, "environ", {}))
        self.enterContext(patch.object(urllib.request, "getproxies", return_value={}))
        self.https = self.enterContext(patch.object(urllib.request.HTTPSHandler, "https_open"))
        self.http = self.enterContext(patch.object(urllib.request.HTTPHandler, "http_open"))
        self.enterContext(patch.object(subprocess, "run", side_effect=AssertionError("real npm")))
        self.load = self.enterContext(patch.object(pub, "load_token_or_error", return_value=MARKER))
        self.run = self.enterContext(patch.object(pub, "_run_npm"))

    def test_bad_arguments_fail_before_preflight_or_credentials(self):
        bad = [
            ["--tag", "--dry-run", "--package-tarball", "sample.tgz"],
            ["--tag=--dry-run"], ["--tag", "-n"], ["--tag", "  --dry-run"],
            ["--pkg-dir", "--dry-run"], ["--package-tarball=--dry-run"],
            ["--dry-run=false"], ["--tag", "next", "--tag=latest"],
        ]
        for option in ("--tag", "--pkg-dir", "--package-tarball"):
            bad.extend([[option], [option + "="], [option, ""], [option + "=  "], [option, "\t"]])
        with patch.object(pub, "resolve_target") as resolve:
            for action in ("publish", "stage"):
                for args in bad:
                    with self.subTest(action=action, args=args), self.assertRaises(pub.UsageError):
                        pub._run_publish_or_stage(action, args)
            with self.assertRaises(pub.UsageError):
                pub.cmd_pack_check(["--package-tarball="])
            with self.assertRaises(pub.UsageError):
                pub.cmd_whoami(["--pkg-dir", "--sync-scope"])
            resolve.assert_not_called()
        self.load.assert_not_called()
        self.run.assert_not_called()

    def test_otp_is_rejected_without_echo_or_child_process(self):
        for action in ("publish", "stage"):
            for args in (["--otp", "123456"], ["--otp=123456"], ["--dry-run", "--otp=123456"]):
                with self.subTest(action=action, args=args):
                    with self.assertRaisesRegex(pub.UsageError, "--otp is disabled") as raised:
                        pub._run_publish_or_stage(action, args)
                    self.assertNotIn("123456", str(raised.exception))
        self.load.assert_not_called()
        self.run.assert_not_called()

    def test_token_publish_and_offline_dry_run(self):
        pub.os.environ.update({
            "PATH": "mock-path", "NoDe_OpTiOnS": "--require=untrusted",
            "NODE_PATH": "untrusted", "NODE_DEBUG": "http", "NODE_AUTH_TOKEN": "untrusted",
            "OPENSSL_CONF": "untrusted", "npm_config_otp": "untrusted",
        })
        layout = {"name": "@example/agent-wrapped", "version": "1.2.0",
                  "package_type": "root", "target": None}
        preflight = ({"native_sha256": None}, pub.EXIT_OK, {}, layout)
        self.run.return_value = subprocess.CompletedProcess([], 0, stdout="", stderr="")
        with (
            patch.object(pub, "resolve_package_tarball", return_value=Path("sample.tgz")),
            patch.object(pub, "run_tarball_preflight", return_value=preflight),
            patch.object(pub, "resolve_node_and_npm_cli", return_value=("node", "npm-cli.js")),
            patch.object(pub, "snapshot_npmrc_paths", return_value={}),
            patch.object(pub, "assert_no_npmrc_created"),
            patch.object(pub, "query_npm_whoami", return_value="example") as whoami,
        ):
            args = ["--package-tarball=sample.tgz", "--tag", "next"]
            result, code = pub._run_publish_or_stage("publish", args + ["--dry-run"])
            self.assertEqual(code, pub.EXIT_OK)
            self.assertTrue(result["dry_run"])
            self.assertIn("--dry-run", self.run.call_args.args[0])
            self.assertEqual(self.run.call_args.kwargs["env"]["npm_config_offline"], "true")
            self.assertNotIn(MARKER, str(self.run.call_args))
            self.load.assert_not_called()
            whoami.assert_not_called()

            result, code = pub._run_publish_or_stage("publish", args)
            self.assertEqual(code, pub.EXIT_OK)
            self.load.assert_called_once_with(pub.DEFAULT_TARGET)
            whoami.assert_called_once_with(MARKER, pub.DEFAULT_REGISTRY_ORIGIN, False)
            argv = self.run.call_args.args[0]
            self.assertEqual(argv[2:], ["publish", "sample.tgz", "--access", "public", "--tag", "next"])
            env = self.run.call_args.kwargs["env"]
            self.assertEqual(env["npm_config_//registry.npmjs.org/:_authToken"], MARKER)
            self.assertEqual(env["PATH"], "mock-path")
            self.assertFalse((pub.os.environ.keys() - {"PATH"}) & env.keys())
            self.assertNotIn(MARKER, json.dumps(result))

    @staticmethod
    def response(body, status=200, location=None):
        headers = Message()
        if location:
            headers["Location"] = location
        response = addinfourl(io.BytesIO(body), headers, pub.DEFAULT_REGISTRY_ORIGIN, status)
        response.msg = "mock"
        return response

    def test_whoami_authenticates_only_the_initial_request(self):
        self.https.return_value = self.response(b'{"username":"example"}')
        self.assertEqual(pub.query_npm_whoami(MARKER, pub.DEFAULT_REGISTRY_ORIGIN, False), "example")
        request = self.https.call_args.args[0]
        self.assertEqual(request.get_header("Authorization"), f"Bearer {MARKER}")
        self.assertNotIn("Authorization", request.headers)

    def test_whoami_blocks_redirects_before_second_request(self):
        for status in (301, 302, 303, 307, 308):
            for location in ("https://other.invalid/path", "http://other.invalid/path", "/next"):
                with self.subTest(status=status, location=location):
                    self.https.reset_mock()
                    self.https.return_value = self.response(b"", status, location)
                    with self.assertRaisesRegex(pub.PublishHelperError, f"HTTP {status}"):
                        pub.query_npm_whoami(MARKER, pub.DEFAULT_REGISTRY_ORIGIN, False)
                    self.https.assert_called_once()
                    self.http.assert_not_called()

    def test_whoami_never_echoes_error_bodies_or_exception_details(self):
        partial = MARKER[:15]
        for response in (
            self.response(("x" * 385 + MARKER).encode(), 403),
            self.response(json.dumps({"username": "invalid " + partial}).encode()),
            self.response(json.dumps({"username": MARKER}).encode()),
            self.response(partial.encode()),
            urllib.error.URLError(partial), OSError(partial), ValueError(partial),
        ):
            with self.subTest(response=type(response).__name__):
                self.https.side_effect = [response]
                with self.assertRaises(pub.PublishHelperError) as raised:
                    pub.query_npm_whoami(MARKER, pub.DEFAULT_REGISTRY_ORIGIN, False)
                self.assertNotIn(partial, str(raised.exception))


if __name__ == "__main__":
    unittest.main(verbosity=2)
