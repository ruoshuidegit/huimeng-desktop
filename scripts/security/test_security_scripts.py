#!/usr/bin/env python3
"""桌面安全脚本单元测试（红队静态发布审计）。"""

from __future__ import annotations

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT_DIR = Path(__file__).resolve().parent
AUDIT_SCRIPT = SCRIPT_DIR / "audit-release-binary.py"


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


if __name__ == "__main__":
    unittest.main()
