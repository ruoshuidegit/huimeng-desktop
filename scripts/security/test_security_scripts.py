#!/usr/bin/env python3
"""桌面安全脚本单元测试（红队静态发布审计与签名/安全变量预检）。"""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT_DIR = Path(__file__).resolve().parent
AUDIT_SCRIPT = SCRIPT_DIR / "audit-release-binary.py"
SIGNING_SCRIPT = SCRIPT_DIR.parent / "signing" / "prepare-signing-env.py"


class SecurityScriptsTest(unittest.TestCase):
    def test_audit_binary_detects_leaks_and_passes_clean_artifact(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            clean_bin = root / "clean_bin"
            clean_bin.write_bytes(b"\x00huimeng-desktop-clean-payload\x00")
            clean_bundle = root / "bundle_clean"
            clean_bundle.mkdir()
            (clean_bundle / "huimeng-desktop").write_bytes(b"app")

            res_ok = subprocess.run(
                [sys.executable, str(AUDIT_SCRIPT), "--binary", str(clean_bin), "--bundle-dir", str(clean_bundle)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_ok.returncode, 0, res_ok.stderr)

            dirty_bin = root / "dirty_bin"
            dirty_bin.write_bytes(
                b"/Users/alice/dev/src/main.rs\x00"
                b'{"bg_alpha":0.5}\x00'
                + "武戏回合因果".encode("utf-8")
                + b"\x00"
                b"sk-1234567890ABCDEFGH\x00"
                b"frida-agent\x00"
                b"NtQueryInformationProcess\x00"
            )
            dirty_bundle = root / "bundle_dirty"
            dirty_bundle.mkdir()
            (dirty_bundle / "hm-edit").write_bytes(b"cli")
            (dirty_bundle / "app.pdb").write_bytes(b"sym")

            res_bad = subprocess.run(
                [sys.executable, str(AUDIT_SCRIPT), "--binary", str(dirty_bin), "--bundle-dir", str(dirty_bundle)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(res_bad.returncode, 0)
            self.assertIn("/Users/alice/dev/src/main.rs", res_bad.stderr)
            self.assertIn('"bg_alpha"', res_bad.stderr)
            self.assertIn("武戏回合因果", res_bad.stderr)
            self.assertIn("疑似硬编码密钥泄露", res_bad.stderr)
            self.assertIn("frida-agent", res_bad.stderr)
            self.assertIn("NtQueryInformationProcess", res_bad.stderr)
            self.assertIn("hm-edit", res_bad.stderr)
            self.assertIn("app.pdb", res_bad.stderr)

    def test_prepare_signing_env_preview_strict_and_complete(self) -> None:
        base_env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(("APPLE_", "WINDOWS_CERT_", "HM_TLS_SPKI_", "HM_LEASE_PUBKEY_"))
        }
        with tempfile.TemporaryDirectory() as td:
            gh_out = Path(td) / "out.txt"
            res_preview = subprocess.run(
                [sys.executable, str(SIGNING_SCRIPT), "--platform", "macos", "--mode", "preview", "--github-output", str(gh_out)],
                env=base_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_preview.returncode, 0)
            text_preview = gh_out.read_text(encoding="utf-8")
            self.assertIn("signed=false", text_preview)
            self.assertIn("features=commercial-gui", text_preview)
            self.assertIn("require_anchors=false", text_preview)

            res_strict_fail = subprocess.run(
                [sys.executable, str(SIGNING_SCRIPT), "--platform", "macos", "--mode", "release-strict"],
                env=base_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_strict_fail.returncode, 1)

            # Cloudflare 兼容：仅提供 HM_LEASE_PUBKEY_B64（省略 HM_TLS_SPKI_PINS）时 release-strict 仍须放行
            gh_out_ok = Path(td) / "out_ok.txt"
            full_env = {
                **base_env,
                "APPLE_SIGNING_IDENTITY": "Developer ID Application: Test (ABCD123456)",
                "APPLE_API_KEY_ID": "KEYID123",
                "APPLE_API_ISSUER_ID": "ISSUER123",
                "APPLE_API_KEY_P8": "-----BEGIN PRIVATE KEY-----\nTEST\n-----END PRIVATE KEY-----",
                "HM_LEASE_PUBKEY_B64": "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=",
            }
            res_strict_ok = subprocess.run(
                [sys.executable, str(SIGNING_SCRIPT), "--platform", "macos", "--mode", "release-strict", "--github-output", str(gh_out_ok)],
                env=full_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_strict_ok.returncode, 0, res_strict_ok.stderr)
            text_ok = gh_out_ok.read_text(encoding="utf-8")
            self.assertIn("signed=true", text_ok)
            self.assertIn("features=commercial-gui,strict-signature-check", text_ok)
            self.assertIn("require_anchors=true", text_ok)

            # 缺少 HM_LEASE_PUBKEY_B64 时（即使有 HM_TLS_SPKI_PINS）仍须阻断
            no_pk_env = {
                **base_env,
                "APPLE_SIGNING_IDENTITY": "Developer ID Application: Test (ABCD123456)",
                "APPLE_API_KEY_ID": "KEYID123",
                "APPLE_API_ISSUER_ID": "ISSUER123",
                "APPLE_API_KEY_P8": "-----BEGIN PRIVATE KEY-----\nTEST\n-----END PRIVATE KEY-----",
                "HM_TLS_SPKI_PINS": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            }
            res_strict_no_pk = subprocess.run(
                [sys.executable, str(SIGNING_SCRIPT), "--platform", "macos", "--mode", "release-strict"],
                env=no_pk_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_strict_no_pk.returncode, 1)
            self.assertIn("HM_LEASE_PUBKEY_B64", res_strict_no_pk.stderr)


if __name__ == "__main__":
    unittest.main()
