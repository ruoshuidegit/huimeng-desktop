#!/usr/bin/env python3
"""Sign a Windows PE binary with signtool and RFC3161 timestamping (Tauri signCommand)."""

from __future__ import annotations

import base64
import binascii
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

DEFAULT_TIMESTAMP_URLS = (
    "http://timestamp.digicert.com",
    "http://timestamp.sectigo.com",
)


def _version_sort_key(path: Path) -> tuple[int, ...]:
    nums = [int(part) for part in re.findall(r"\d+", str(path.parent.parent.name))]
    return tuple(nums)


def locate_signtool() -> str:
    explicit = os.environ.get("HM_WINDOWS_SIGNTOOL", "").strip()
    if explicit:
        explicit_path = Path(explicit)
        if explicit_path.is_file():
            return str(explicit_path)
        raise FileNotFoundError(f"HM_WINDOWS_SIGNTOOL does not exist: {explicit}")

    for name in ("signtool.exe", "signtool"):
        found = shutil.which(name)
        if found:
            return found

    kits_root = Path(r"C:\Program Files (x86)\Windows Kits\10\bin")
    if kits_root.is_dir():
        candidates = sorted(
            kits_root.glob("*/x64/signtool.exe"),
            key=_version_sort_key,
            reverse=True,
        )
        if candidates:
            return str(candidates[0])

    raise FileNotFoundError("signtool.exe not found in PATH or Windows Kits")


def timestamp_urls() -> list[str]:
    raw = os.environ.get("HM_WINDOWS_TIMESTAMP_URLS", "").strip()
    if not raw:
        return list(DEFAULT_TIMESTAMP_URLS)
    urls = [part.strip() for part in raw.split(",") if part.strip()]
    return urls or list(DEFAULT_TIMESTAMP_URLS)


def redact(text: str, secret: str) -> str:
    if not secret:
        return text
    return text.replace(secret, "***")


def sign_binary(target: Path) -> int:
    if not target.is_file():
        print(f"[sign-windows] target binary not found: {target}", file=sys.stderr)
        return 1

    password = os.environ.get("WINDOWS_CERT_PASSWORD", "")
    if not password:
        print("[sign-windows] missing WINDOWS_CERT_PASSWORD", file=sys.stderr)
        return 1

    pfx_b64 = os.environ.get("WINDOWS_CERT_PFX", "").strip()
    pfx_path_env = os.environ.get("HM_WINDOWS_PFX_PATH", "").strip()
    if not pfx_b64 and not pfx_path_env:
        print("[sign-windows] missing WINDOWS_CERT_PFX or HM_WINDOWS_PFX_PATH", file=sys.stderr)
        return 1

    try:
        signtool = locate_signtool()
    except FileNotFoundError as err:
        print(f"[sign-windows] {err}", file=sys.stderr)
        return 1

    temp_pfx: Path | None = None
    try:
        if pfx_b64:
            try:
                pfx_bytes = base64.b64decode(pfx_b64, validate=True)
            except (ValueError, binascii.Error):
                print("[sign-windows] WINDOWS_CERT_PFX is not valid Base64", file=sys.stderr)
                return 1
            fd, raw_path = tempfile.mkstemp(prefix="hm-win-cert-", suffix=".pfx")
            temp_pfx = Path(raw_path)
            try:
                if os.name != "nt":
                    os.fchmod(fd, 0o600)
                with os.fdopen(fd, "wb") as handle:
                    handle.write(pfx_bytes)
            except OSError:
                temp_pfx.unlink(missing_ok=True)
                raise
            pfx_path = temp_pfx
        else:
            pfx_path = Path(pfx_path_env)
            if not pfx_path.is_file():
                print(f"[sign-windows] HM_WINDOWS_PFX_PATH not found: {pfx_path}", file=sys.stderr)
                return 1

        urls = timestamp_urls()
        signed = False
        last_err = ""
        for ts_url in urls:
            cmd = [
                signtool,
                "sign",
                "/fd",
                "SHA256",
                "/tr",
                ts_url,
                "/td",
                "SHA256",
                "/f",
                str(pfx_path),
                "/p",
                password,
                str(target),
            ]
            res = subprocess.run(cmd, capture_output=True, text=True, check=False)
            if res.returncode == 0:
                print(f"[sign-windows] signed {target.name} with timestamp {ts_url}")
                signed = True
                break
            combined = f"{res.stdout}\n{res.stderr}".strip()
            last_err = redact(combined, password)
            print(f"[sign-windows] sign attempt via {ts_url} failed (rc={res.returncode}): {last_err}", file=sys.stderr)

        if not signed:
            print(f"[sign-windows] all timestamp servers failed for {target.name}", file=sys.stderr)
            return 1

        verify_res = subprocess.run(
            [signtool, "verify", "/pa", str(target)],
            capture_output=True,
            text=True,
            check=False,
        )
        if verify_res.returncode != 0:
            err = redact(f"{verify_res.stdout}\n{verify_res.stderr}".strip(), password)
            print(f"[sign-windows] signature verification failed for {target.name}: {err}", file=sys.stderr)
            return 1

        print(f"[sign-windows] verified Authenticode signature: {target.name}")
        return 0
    finally:
        if temp_pfx is not None:
            temp_pfx.unlink(missing_ok=True)


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: sign-windows.py <binary_path>", file=sys.stderr)
        return 2
    return sign_binary(Path(sys.argv[1]))


if __name__ == "__main__":
    raise SystemExit(main())
