#!/usr/bin/env python3
"""Fetch and verify the bundled MRX INT8 ONNX model (cross-platform, stdlib-only)."""

from __future__ import annotations

import argparse
import hashlib
import os
from pathlib import Path
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
MRX_MODEL_FILENAME = "mrx.int8.onnx"
MRX_MODEL_SHA256 = "d876c92d224f5d8cd2207d528b23369da895a6de71fb24132416fcb16f9f8424"
MODEL_MIN_BYTES = 20_000_000
MODEL_MAX_BYTES = 40_000_000
DEFAULT_MODEL_URL = (
    "https://github.com/ruoshuidegit/huimeng-desktop/releases/download/"
    "model-assets-v1/mrx.int8.onnx"
)
CHUNK_SIZE = 1024 * 1024


def sha256_file(path: Path) -> str:
    hasher = hashlib.sha256()
    with path.open("rb") as stream:
        while True:
            chunk = stream.read(CHUNK_SIZE)
            if not chunk:
                break
            hasher.update(chunk)
    return hasher.hexdigest()


def verify_model(
    path: Path,
    *,
    expected_sha256: str = MRX_MODEL_SHA256,
    min_bytes: int = MODEL_MIN_BYTES,
    max_bytes: int = MODEL_MAX_BYTES,
) -> tuple[bool, str]:
    if not path.is_file():
        return False, f"file not found: {path}"
    size = path.stat().st_size
    if not (min_bytes <= size <= max_bytes):
        return False, f"unexpected size {size} bytes (expected {min_bytes}..={max_bytes})"
    actual = sha256_file(path)
    if actual.lower() != expected_sha256.lower():
        return False, f"SHA-256 mismatch: expected {expected_sha256}, actual {actual}"
    return True, f"size={size} sha256={actual}"


def validate_url(url: str, *, allow_http: bool) -> str:
    parsed = urllib.parse.urlparse(url)
    allowed = {"https", "file"} | ({"http"} if allow_http else set())
    if parsed.scheme not in allowed:
        raise ValueError(f"unsupported URL scheme {parsed.scheme!r} (allowed: {', '.join(sorted(allowed))})")
    return url


def download_once(
    url: str,
    tmp_path: Path,
    *,
    timeout: int,
    max_bytes: int,
) -> int:
    req = urllib.request.Request(url, headers={"User-Agent": "huimeng-desktop-build/1.0"})
    total = 0
    with urllib.request.urlopen(req, timeout=timeout) as resp, tmp_path.open("wb") as out:
        while True:
            chunk = resp.read(CHUNK_SIZE)
            if not chunk:
                break
            total += len(chunk)
            if total > max_bytes:
                raise ValueError(f"download exceeded max allowed size ({max_bytes} bytes)")
            out.write(chunk)
    return total


def fetch_model(
    dest: Path,
    url: str,
    *,
    check_only: bool = False,
    retries: int = 3,
    timeout: int = 120,
    allow_http: bool = False,
    expected_sha256: str = MRX_MODEL_SHA256,
    min_bytes: int = MODEL_MIN_BYTES,
    max_bytes: int = MODEL_MAX_BYTES,
) -> int:
    ok, detail = verify_model(
        dest,
        expected_sha256=expected_sha256,
        min_bytes=min_bytes,
        max_bytes=max_bytes,
    )
    if ok:
        print(f"[mrx] ready: {dest} ({detail})")
        return 0

    if check_only:
        print(f"[mrx] check failed: {detail}", file=sys.stderr)
        return 1

    try:
        validate_url(url, allow_http=allow_http)
    except ValueError as err:
        print(f"[mrx] invalid URL: {err}", file=sys.stderr)
        return 1

    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = dest.parent / f"{dest.name}.tmp.{os.getpid()}"
    attempts = max(1, retries)

    for attempt in range(1, attempts + 1):
        try:
            print(f"[mrx] downloading attempt {attempt}/{attempts}: {url}")
            download_once(url, tmp_path, timeout=timeout, max_bytes=max_bytes)
        except ValueError as err:
            tmp_path.unlink(missing_ok=True)
            print(f"[mrx] download rejected: {err}", file=sys.stderr)
            return 1
        except (urllib.error.URLError, TimeoutError, OSError) as err:
            tmp_path.unlink(missing_ok=True)
            if attempt >= attempts:
                print(f"[mrx] download failed after {attempts} attempts: {err}", file=sys.stderr)
                return 1
            delay = 2 ** attempt
            print(f"[mrx] transient error ({err}), retrying in {delay}s...", file=sys.stderr)
            time.sleep(delay)
            continue

        ok, detail = verify_model(
            tmp_path,
            expected_sha256=expected_sha256,
            min_bytes=min_bytes,
            max_bytes=max_bytes,
        )
        if not ok:
            tmp_path.unlink(missing_ok=True)
            print(f"[mrx] verification failed (not retrying): {detail}", file=sys.stderr)
            return 1

        os.replace(tmp_path, dest)
        print(f"[mrx] downloaded and verified: {dest} ({detail})")
        return 0

    tmp_path.unlink(missing_ok=True)
    return 1


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--dest",
        type=Path,
        default=ROOT / "src-tauri" / "resources" / "models" / MRX_MODEL_FILENAME,
    )
    parser.add_argument(
        "--url",
        default=os.environ.get("HM_MRX_MODEL_URL", "").strip() or DEFAULT_MODEL_URL,
    )
    parser.add_argument("--check-only", action="store_true")
    parser.add_argument("--retries", type=int, default=3)
    parser.add_argument("--timeout", type=int, default=120)
    parser.add_argument("--allow-http", action="store_true")
    args = parser.parse_args()
    return fetch_model(
        args.dest,
        args.url,
        check_only=args.check_only,
        retries=args.retries,
        timeout=args.timeout,
        allow_http=args.allow_http,
    )


if __name__ == "__main__":
    raise SystemExit(main())
