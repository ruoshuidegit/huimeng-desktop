#!/usr/bin/env python3
"""红队静态发布审计：扫描商业 Release 二进制与产物目录，阻止明文路径/样式/反调试特征与独立 CLI 泄露。"""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import sys

SOURCE_PATH_PATTERNS = [
    re.compile(rb"/Users/[A-Za-z0-9._-]+/[^\x00]{1,180}\.rs"),
    re.compile(rb"/home/[A-Za-z0-9._-]+/[^\x00]{1,180}\.rs"),
    re.compile(rb"[A-Za-z]:\\Users\\[A-Za-z0-9._-]+\\[^\x00]{1,180}\.rs"),
]

FORBIDDEN_PLAINTEXT_LITERALS = [
    # timelineStyles.json 内部明文字段
    b'"bg_alpha"',
    b'"margin_v_ratio"',
    b'"outline_color"',
    # score_rules.json 内部明文字段（须经 score_rules.enc 加密嵌入）
    b'"genre_arrangements"',
    b'"canonical_mood_role"',
    b'"music_guardrails"',
    # 已迁往云端的独家导演 Prompt 特征短语（防误合回客户端）
    "武戏回合因果".encode("utf-8"),
    "双向口型核查".encode("utf-8"),
    "反讽、伪装和观众知情差".encode("utf-8"),
    # score_rules.json 内置配乐乐器文本（须经 score_rules.enc 加密嵌入，防明文表回流）
    "低笙气柱".encode("utf-8"),
    "古琴低音区".encode("utf-8"),
    # 反调试与动态注入特征字面量（须经 hm_obf! 混淆）
    b"frida-agent",
    b"frida-gadget",
    b"libhooker",
    b"NtQueryInformationProcess",
    b"ThreadHideFromDebugger",
    b"vehdebug-x86_64.dll",
]

SECRET_KEY_PATTERNS = [
    re.compile(rb"\bsk-[A-Za-z0-9]{16,}"),
]

FORBIDDEN_BUNDLE_NAMES = {"hm-edit", "hm-edit.exe"}
FORBIDDEN_BUNDLE_SUFFIXES = (".pdb", ".dsym", ".map")


def audit_binary(path: Path) -> list[str]:
    if not path.is_file():
        return [f"未找到目标二进制: {path}"]
    data = path.read_bytes()
    findings: list[str] = []

    for pat in SOURCE_PATH_PATTERNS:
        m = pat.search(data)
        if m:
            snippet = m.group(0).decode("utf-8", errors="replace")
            findings.append(f"源码绝对路径泄露: {snippet}")

    for lit in FORBIDDEN_PLAINTEXT_LITERALS:
        if lit in data:
            findings.append(f"明文敏感特征泄露: {lit.decode('utf-8', errors='replace')}")

    for pat in SECRET_KEY_PATTERNS:
        m = pat.search(data)
        if m:
            findings.append(f"疑似硬编码密钥泄露: {m.group(0)[:8].decode('utf-8', errors='replace')}…")

    return findings


def audit_bundle_dir(bundle_dir: Path) -> list[str]:
    if not bundle_dir.is_dir():
        return [f"未找到产物目录: {bundle_dir}"]
    findings: list[str] = []
    for entry in sorted(bundle_dir.rglob("*")):
        name = entry.name
        lower = name.lower()
        if name in FORBIDDEN_BUNDLE_NAMES:
            findings.append(f"商业安装包包含受控 CLI: {entry}")
        if lower.endswith(FORBIDDEN_BUNDLE_SUFFIXES):
            findings.append(f"商业安装包包含调试/映射产物: {entry}")
    return findings


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path, help="待审计的商业 Release 二进制路径")
    parser.add_argument("--bundle-dir", type=Path, help="可选：待审计的安装包或 .app/.nsis 解包目录")
    args = parser.parse_args()

    findings = audit_binary(args.binary)
    if args.bundle_dir:
        findings.extend(audit_bundle_dir(args.bundle_dir))

    if findings:
        print("[audit] 发现安全审计问题：", file=sys.stderr)
        for item in findings:
            print(f"  - {item}", file=sys.stderr)
        return 1

    print(f"[audit] 通过：{args.binary}" + (f" 及目录 {args.bundle_dir}" if args.bundle_dir else ""))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
