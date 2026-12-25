#!/usr/bin/env bash
# 仅对轻量安全核心 crate (hm-security-core) 施加可选 LLVM 混淆 Pass（Polaris-Obfuscator / Arkari）。
# 未配置 HM_OBFUSCATOR_RUSTC 时安全透传常规 rustc 构建，避免阻塞日常与 preview 构建。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/../.." && pwd)"
MANIFEST="$ROOT_DIR/src-tauri/Cargo.toml"

TARGET_ARGS=()
if [[ -n "${RUST_TARGET:-}" ]]; then
  TARGET_ARGS=(--target "$RUST_TARGET")
fi

EXTRA_FEATURES="${HM_SECURITY_FEATURES:-commercial-gui}"

if [[ -n "${HM_OBFUSCATOR_RUSTC:-}" ]]; then
  echo "[obfuscate] 使用自定义 LLVM 混淆工具链构建 hm-security-core: $HM_OBFUSCATOR_RUSTC"
  RUSTC="$HM_OBFUSCATOR_RUSTC" \
  RUSTFLAGS="${RUSTFLAGS:-} ${HM_OBFUSCATOR_RUSTFLAGS:-}" \
  cargo build --release --locked --manifest-path "$MANIFEST" \
    -p hm-security-core --features "$EXTRA_FEATURES" "${TARGET_ARGS[@]}"
else
  echo "[obfuscate] 未设置 HM_OBFUSCATOR_RUSTC，跳过 LLVM 混淆 Pass（使用常规 Release 硬化构建）"
  cargo build --release --locked --manifest-path "$MANIFEST" \
    -p hm-security-core --features "$EXTRA_FEATURES" "${TARGET_ARGS[@]}"
fi
