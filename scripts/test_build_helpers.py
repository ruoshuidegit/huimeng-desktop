#!/usr/bin/env python3
"""Unit tests for cross-platform model, FFmpeg, and Windows signing helpers."""

from __future__ import annotations

import base64
import hashlib
import importlib.util
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = Path(__file__).resolve().parent


def _load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


fetch_mrx = _load_module("fetch_mrx_model", SCRIPTS_DIR / "fetch-mrx-model.py")
fetch_ffmpeg = _load_module("fetch_ffmpeg", SCRIPTS_DIR / "fetch-ffmpeg.py")


class BuildHelpersTest(unittest.TestCase):
    def test_mrx_sha256_in_sync_with_rust_and_notices(self) -> None:
        sep_rs = (ROOT / "src-tauri" / "src" / "editor_core" / "separation.rs").read_text(encoding="utf-8")
        m = re.search(r'pub const MRX_MODEL_SHA256: &str =\s*"([0-9a-f]{64})";', sep_rs)
        self.assertIsNotNone(m, "MRX_MODEL_SHA256 not found in separation.rs")
        assert m is not None
        self.assertEqual(fetch_mrx.MRX_MODEL_SHA256, m.group(1))

        notices = (ROOT / "THIRD_PARTY_NOTICES.md").read_text(encoding="utf-8")
        self.assertIn(fetch_mrx.MRX_MODEL_SHA256, notices)

    def test_fetch_mrx_model_check_only_and_download(self) -> None:
        local_model = ROOT / "src-tauri" / "resources" / "models" / "mrx.int8.onnx"
        if local_model.is_file():
            res = subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "fetch-mrx-model.py"), "--check-only"],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("[mrx] ready:", res.stdout)

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            payload = b"mock-mrx-weights-" * 64
            expected_sha = hashlib.sha256(payload).hexdigest()
            src = root / "src.onnx"
            src.write_bytes(payload)
            dest = root / "out" / "mrx.int8.onnx"

            rc = fetch_mrx.fetch_model(
                dest,
                src.as_uri(),
                expected_sha256=expected_sha,
                min_bytes=16,
                max_bytes=100_000,
            )
            self.assertEqual(rc, 0)
            self.assertEqual(dest.read_bytes(), payload)

            # Idempotent hit even with an unreachable URL
            rc_cached = fetch_mrx.fetch_model(
                dest,
                "https://invalid.example.invalid/never.onnx",
                expected_sha256=expected_sha,
                min_bytes=16,
                max_bytes=100_000,
            )
            self.assertEqual(rc_cached, 0)

            # Tampered source rejected without leaving tmp or dest behind
            bad_src = root / "bad.onnx"
            bad_src.write_bytes(b"corrupted-payload-bytes")
            bad_dest = root / "bad_out" / "mrx.int8.onnx"
            rc_bad = fetch_mrx.fetch_model(
                bad_dest,
                bad_src.as_uri(),
                expected_sha256=expected_sha,
                min_bytes=16,
                max_bytes=100_000,
            )
            self.assertEqual(rc_bad, 1)
            self.assertFalse(bad_dest.exists())
            self.assertEqual(list((root / "bad_out").glob("*.tmp.*")), [])

            # Check-only fails when missing
            rc_missing = fetch_mrx.fetch_model(
                bad_dest,
                src.as_uri(),
                check_only=True,
                expected_sha256=expected_sha,
                min_bytes=16,
                max_bytes=100_000,
            )
            self.assertEqual(rc_missing, 1)

    def test_fetch_ffmpeg_optional_valid_zip_and_bad_hash(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            dest_dir = root / "bin"

            # Optional skip with empty URL
            res_skip = subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "fetch-ffmpeg.py"), "--platform", "windows", "--optional", "--dest-dir", str(dest_dir)],
                env={k: v for k, v in os.environ.items() if not k.startswith("HM_BUNDLED_FFMPEG_")},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_skip.returncode, 0, res_skip.stderr)
            self.assertIn("skipped", res_skip.stdout)

            # Build fake Windows FFmpeg zip
            archive = root / "ffmpeg-win.zip"
            with zipfile.ZipFile(archive, "w") as zf:
                zf.writestr("ffmpeg-7.1/bin/ffmpeg.exe", b"MZ-fake-ffmpeg")
                zf.writestr("ffmpeg-7.1/bin/ffprobe.exe", b"MZ-fake-ffprobe")
                zf.writestr("ffmpeg-7.1/README.txt", b"ignore me")
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()

            res_ok = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "fetch-ffmpeg.py"),
                    "--platform", "windows",
                    "--url", archive.as_uri(),
                    "--sha256", digest,
                    "--dest-dir", str(dest_dir),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_ok.returncode, 0, res_ok.stderr)
            self.assertEqual((dest_dir / "ffmpeg.exe").read_bytes(), b"MZ-fake-ffmpeg")
            self.assertEqual((dest_dir / "ffprobe.exe").read_bytes(), b"MZ-fake-ffprobe")
            self.assertFalse((dest_dir / "README.txt").exists())

            # Bad hash fails closed
            bad_dest = root / "bad_bin"
            res_bad = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "fetch-ffmpeg.py"),
                    "--platform", "windows",
                    "--url", archive.as_uri(),
                    "--sha256", "0" * 64,
                    "--dest-dir", str(bad_dest),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_bad.returncode, 1)
            self.assertIn("SHA-256 mismatch", res_bad.stderr)
            self.assertFalse((bad_dest / "ffmpeg.exe").exists())

    def test_sign_windows_mock_signtool_fallback_and_cleanup(self) -> None:
        if os.name == "nt":
            self.skipTest("POSIX mock signtool script test")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            target = root / "huimeng-desktop.exe"
            target.write_bytes(b"MZ-binary")
            log_file = root / "signtool.log"
            mock_tool = root / "mock_signtool.py"
            mock_tool.write_text(
                f"""#!/usr/bin/env python3
import os, sys
from pathlib import Path
args = sys.argv[1:]
with open({str(log_file)!r}, "a", encoding="utf-8") as fh:
    fh.write(" ".join(args) + "\\n")
if args[0] == "sign":
    pfx = args[args.index("/f") + 1]
    assert Path(pfx).is_file(), "pfx missing during sign"
    ts = args[args.index("/tr") + 1]
    if "first.invalid" in ts:
        print("ts down pw=" + args[args.index("/p") + 1], file=sys.stderr)
        sys.exit(2)
    sys.exit(0)
if args[0] == "verify":
    assert args[1] == "/pa"
    sys.exit(0)
sys.exit(1)
""",
                encoding="utf-8",
            )
            mock_tool.chmod(mock_tool.stat().st_mode | stat.S_IXUSR)

            secret_pw = "SuperSecretCertPassword_99!"
            env = {
                **os.environ,
                "HM_WINDOWS_SIGNTOOL": str(mock_tool),
                "WINDOWS_CERT_PFX": base64.b64encode(b"FAKE-PFX-BYTES").decode("ascii"),
                "WINDOWS_CERT_PASSWORD": secret_pw,
                "HM_WINDOWS_TIMESTAMP_URLS": "https://first.invalid/ts,https://second.valid/ts",
            }
            res = subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "signing" / "sign-windows.py"), str(target)],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertNotIn(secret_pw, res.stdout)
            self.assertNotIn(secret_pw, res.stderr)
            self.assertIn("***", res.stderr)
            self.assertIn("verified Authenticode signature", res.stdout)

            calls = log_file.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(calls), 3)
            self.assertIn("https://first.invalid/ts", calls[0])
            self.assertIn("https://second.valid/ts", calls[1])
            self.assertTrue(calls[2].startswith("verify /pa "))

            # Temp PFX must have been removed
            m = re.search(r"/f (\S+)", calls[0])
            assert m is not None
            self.assertFalse(Path(m.group(1)).exists(), "temporary PFX file was not cleaned up")


if __name__ == "__main__":
    unittest.main()
