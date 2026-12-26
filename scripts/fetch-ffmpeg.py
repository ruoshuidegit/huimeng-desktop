#!/usr/bin/env python3
"""Download, verify SHA-256, and stage bundled ffmpeg/ffprobe binaries."""

from __future__ import annotations

import argparse
import hashlib
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import sys
import tarfile
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import zipfile

ROOT = Path(__file__).resolve().parents[1]
CHUNK_SIZE = 1024 * 1024
SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")


def sha256_file(path: Path) -> str:
    hasher = hashlib.sha256()
    with path.open("rb") as stream:
        while True:
            chunk = stream.read(CHUNK_SIZE)
            if not chunk:
                break
            hasher.update(chunk)
    return hasher.hexdigest()


def validate_url(url: str, *, allow_http: bool) -> None:
    parsed = urllib.parse.urlparse(url)
    allowed = {"https", "file"} | ({"http"} if allow_http else set())
    if parsed.scheme not in allowed:
        raise ValueError(f"unsupported URL scheme {parsed.scheme!r} (allowed: {', '.join(sorted(allowed))})")


def _safe_member_basename(member_name: str, expected_names: set[str]) -> str | None:
    normalized = member_name.replace("\\", "/")
    posix = PurePosixPath(normalized)
    if posix.is_absolute() or ".." in posix.parts:
        raise ValueError(f"unsafe archive path: {member_name}")
    name = posix.name
    if name in expected_names:
        return name
    return None


def _write_staged(src_stream, dest_path: Path, *, executable: bool) -> None:
    tmp_path = dest_path.parent / f".{dest_path.name}.tmp.{os.getpid()}"
    try:
        with tmp_path.open("wb") as out:
            shutil.copyfileobj(src_stream, out, length=CHUNK_SIZE)
        if tmp_path.stat().st_size == 0:
            raise ValueError(f"extracted binary is empty: {dest_path.name}")
        if executable and os.name != "nt":
            mode = tmp_path.stat().st_mode
            tmp_path.chmod(mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH | stat.S_IRUSR | stat.S_IRGRP | stat.S_IROTH)
        os.replace(tmp_path, dest_path)
    finally:
        tmp_path.unlink(missing_ok=True)


def extract_from_zip(archive_path: Path, dest_dir: Path, expected_names: list[str], *, is_windows: bool) -> None:
    wanted = set(expected_names)
    found: dict[str, Path] = {}
    with zipfile.ZipFile(archive_path, "r") as zf:
        for info in zf.infolist():
            if info.is_dir():
                continue
            # Reject symlinks encoded in POSIX external attributes.
            unix_mode = (info.external_attr >> 16) & 0o170000
            if unix_mode == stat.S_IFLNK:
                raise ValueError(f"symlink entry rejected in zip: {info.filename}")
            base = _safe_member_basename(info.filename, wanted)
            if base is None:
                continue
            if base in found:
                raise ValueError(f"duplicate {base} entries found in archive")
            out_path = dest_dir / base
            with zf.open(info, "r") as src:
                _write_staged(src, out_path, executable=not is_windows)
            found[base] = out_path
    missing = [name for name in expected_names if name not in found]
    if missing:
        raise ValueError(f"archive missing expected binaries: {', '.join(missing)}")


def extract_from_tar(archive_path: Path, dest_dir: Path, expected_names: list[str], *, is_windows: bool) -> None:
    wanted = set(expected_names)
    found: dict[str, Path] = {}
    with tarfile.open(archive_path, "r:*") as tf:
        for member in tf.getmembers():
            if member.isdir():
                continue
            if member.issym() or member.islnk():
                raise ValueError(f"link entry rejected in tar: {member.name}")
            base = _safe_member_basename(member.name, wanted)
            if base is None:
                continue
            if not member.isfile():
                raise ValueError(f"non-regular file entry rejected: {member.name}")
            if base in found:
                raise ValueError(f"duplicate {base} entries found in archive")
            src = tf.extractfile(member)
            if src is None:
                raise ValueError(f"failed to extract {member.name}")
            out_path = dest_dir / base
            with src:
                _write_staged(src, out_path, executable=not is_windows)
            found[base] = out_path
    missing = [name for name in expected_names if name not in found]
    if missing:
        raise ValueError(f"archive missing expected binaries: {', '.join(missing)}")


def fetch_and_stage(
    *,
    platform: str,
    url: str,
    expected_sha256: str,
    dest_dir: Path,
    optional: bool,
    allow_http: bool,
    timeout: int,
) -> int:
    url = url.strip()
    expected_sha256 = expected_sha256.strip().lower()
    if not url:
        if optional:
            print(f"[ffmpeg] skipped optional bundled FFmpeg for {platform} (no URL configured)")
            return 0
        print(f"[ffmpeg] missing URL for {platform}", file=sys.stderr)
        return 1

    if not SHA256_RE.fullmatch(expected_sha256):
        print("[ffmpeg] invalid or missing --sha256 (must be 64 hex chars)", file=sys.stderr)
        return 1

    try:
        validate_url(url, allow_http=allow_http)
    except ValueError as err:
        print(f"[ffmpeg] invalid URL: {err}", file=sys.stderr)
        return 1

    is_windows = platform == "windows"
    expected_names = ["ffmpeg.exe", "ffprobe.exe"] if is_windows else ["ffmpeg", "ffprobe"]
    parsed_path = urllib.parse.urlparse(url).path.lower()
    dest_dir.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="hm-ffmpeg-") as td:
        archive_name = Path(parsed_path).name or "ffmpeg_archive"
        archive_path = Path(td) / archive_name
        req = urllib.request.Request(url, headers={"User-Agent": "huimeng-desktop-build/1.0"})
        try:
            print(f"[ffmpeg] downloading {platform} archive: {url}")
            with urllib.request.urlopen(req, timeout=timeout) as resp, archive_path.open("wb") as out:
                shutil.copyfileobj(resp, out, length=CHUNK_SIZE)
        except (urllib.error.URLError, TimeoutError, OSError) as err:
            print(f"[ffmpeg] download failed: {err}", file=sys.stderr)
            return 1

        actual_sha = sha256_file(archive_path)
        if actual_sha.lower() != expected_sha256:
            print(
                f"[ffmpeg] archive SHA-256 mismatch: expected {expected_sha256}, actual {actual_sha}",
                file=sys.stderr,
            )
            return 1

        try:
            if parsed_path.endswith(".zip"):
                extract_from_zip(archive_path, dest_dir, expected_names, is_windows=is_windows)
            elif parsed_path.endswith((".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.bz2", ".tar")):
                extract_from_tar(archive_path, dest_dir, expected_names, is_windows=is_windows)
            else:
                raise ValueError(f"unsupported archive extension: {archive_name}")
        except (ValueError, zipfile.BadZipFile, tarfile.TarError, OSError) as err:
            for name in expected_names:
                (dest_dir / name).unlink(missing_ok=True)
            print(f"[ffmpeg] extraction failed: {err}", file=sys.stderr)
            return 1

    for name in expected_names:
        staged = dest_dir / name
        print(f"[ffmpeg] staged: {staged} sha256={sha256_file(staged)}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--platform", choices=["windows", "macos"], required=True)
    parser.add_argument("--url", default=os.environ.get("HM_BUNDLED_FFMPEG_URL", ""))
    parser.add_argument("--sha256", default=os.environ.get("HM_BUNDLED_FFMPEG_SHA256", ""))
    parser.add_argument("--dest-dir", type=Path, default=ROOT / "src-tauri" / "resources" / "bin")
    parser.add_argument("--optional", action="store_true")
    parser.add_argument("--allow-http", action="store_true")
    parser.add_argument("--timeout", type=int, default=300)
    args = parser.parse_args()
    return fetch_and_stage(
        platform=args.platform,
        url=args.url,
        expected_sha256=args.sha256,
        dest_dir=args.dest_dir,
        optional=args.optional,
        allow_http=args.allow_http,
        timeout=args.timeout,
    )


if __name__ == "__main__":
    raise SystemExit(main())
