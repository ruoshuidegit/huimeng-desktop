#!/usr/bin/env python3
"""导出指定域名或 PEM 证书链的 SPKI SHA-256 Base64 Pin（用于配置 HM_TLS_SPKI_PINS 主备双 Pin）。"""

import argparse
import base64
import hashlib
import subprocess
import sys


def spki_pin_from_pem(pem_bytes: bytes) -> str:
    pub_der = subprocess.check_output(
        ["openssl", "x509", "-pubkey", "-noout"],
        input=pem_bytes,
    )
    spki_der = subprocess.check_output(
        ["openssl", "pkey", "-pubin", "-outform", "DER"],
        input=pub_der,
    )
    return base64.b64encode(hashlib.sha256(spki_der).digest()).decode("ascii")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--host", help="在线域名，例如 tapxflow.com")
    group.add_argument("--pem", help="本地 PEM 证书文件路径")
    parser.add_argument("--port", type=int, default=443)
    args = parser.parse_args()

    if args.pem:
        with open(args.pem, "rb") as fh:
            print(spki_pin_from_pem(fh.read()))
        return 0

    raw = subprocess.check_output(
        [
            "openssl",
            "s_client",
            "-showcerts",
            "-servername",
            args.host,
            "-connect",
            f"{args.host}:{args.port}",
        ],
        input=b"",
        stderr=subprocess.DEVNULL,
    )
    marker_begin = b"-----BEGIN CERTIFICATE-----"
    marker_end = b"-----END CERTIFICATE-----"
    idx = 0
    pins = []
    while True:
        s = raw.find(marker_begin, idx)
        if s < 0:
            break
        e = raw.find(marker_end, s)
        if e < 0:
            break
        cert_pem = raw[s : e + len(marker_end)] + b"\n"
        pins.append(spki_pin_from_pem(cert_pem))
        idx = e + len(marker_end)

    if not pins:
        print("未能从目标主机读取证书链", file=sys.stderr)
        return 1
    for i, pin in enumerate(pins):
        print(f"chain[{i}]: {pin}")
    print(f"HM_TLS_SPKI_PINS={','.join(pins[:2])}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
