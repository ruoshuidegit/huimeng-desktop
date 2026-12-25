#!/usr/bin/env python3
"""预检双端正式代码签名环境变量（支持 preview 降级告警与 release-strict 强拦截）。"""

import argparse
import os
import sys


REQUIRED_BY_PLATFORM = {
    "macos": [
        "APPLE_SIGNING_IDENTITY",
        "APPLE_API_KEY_ID",
        "APPLE_API_ISSUER_ID",
        "APPLE_API_KEY_P8",
    ],
    "windows": [
        "WINDOWS_CERT_PFX",
        "WINDOWS_CERT_PASSWORD",
    ],
}

# 域名经 Cloudflare Universal SSL 代理时自动换证，HM_TLS_SPKI_PINS 改为可选以避免 CA 轮换断网。
REQUIRED_SECURITY_VARS = [
    "HM_LEASE_PUBKEY_B64",
]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--platform", choices=["macos", "windows"], required=True)
    parser.add_argument("--mode", choices=["preview", "release-strict"], default="preview")
    parser.add_argument("--github-output", default="")
    args = parser.parse_args()

    required = REQUIRED_BY_PLATFORM[args.platform]
    missing = [name for name in required if not os.environ.get(name, "").strip()]
    missing_sec = [name for name in REQUIRED_SECURITY_VARS if not os.environ.get(name, "").strip()]
    signed = len(missing) == 0
    features = "commercial-gui,strict-signature-check" if signed else "commercial-gui"

    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as fh:
            fh.write(f"signed={'true' if signed else 'false'}\n")
            fh.write(f"features={features}\n")
            fh.write(f"require_anchors={'true' if args.mode == 'release-strict' else 'false'}\n")

    if signed and not missing_sec:
        print(f"[signing] {args.platform} 正式签名与安全注入配置齐全 (signed=true, features={features})")
        return 0

    if args.mode == "release-strict":
        problems = []
        if missing:
            problems.append(f"签名变量: {', '.join(missing)}")
        if missing_sec:
            problems.append(f"安全注入变量: {', '.join(missing_sec)}")
        print(
            f"[signing] {args.platform} 缺少 {'；'.join(problems)}（release-strict 模式已阻断发布）",
            file=sys.stderr,
        )
        return 1

    notes = []
    if missing:
        notes.append(f"正式签名变量: {', '.join(missing)}")
    if missing_sec:
        notes.append(f"安全注入变量: {', '.join(missing_sec)}")
    print(
        f"[signing] {args.platform} 缺少 {'；'.join(notes)}"
        f"（preview 模式继续构建 previews, signed={'true' if signed else 'false'}, features={features}）"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
