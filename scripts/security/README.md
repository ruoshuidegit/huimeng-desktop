# 商业安全构建与发版注入清单（纯免费分发模式）

## 1. 必配构建期免费安全变量（GitHub Secrets / Vars）

正式发布 `commercial-gui` 构建前，注入以下免费安全锚点（无需购买 Apple Developer ID 或 Windows 商业代码签名证书）：

- `TAURI_SIGNING_PRIVATE_KEY`（Secret）：Tauri minisign 自动更新私钥（用户首次安装放行一次后，后续自动更新静默验签）。
- `HM_LEASE_PUBKEY_B64`（Var / Secret）：服务端 `GET /api/v1/desktop/entitlement/public-key` 返回的 32 字节 Ed25519 公钥（Base64）。
- `HM_LEASE_KEY_EPOCH`（Var，默认 `1`）：对应的密钥代次整数。
- `HM_TLS_SPKI_PINS`（可选）：域名经 Cloudflare Universal SSL 自动换证时可留空，避免 CA 轮换断网；如需固定 Pin，可通过 `python3 scripts/security/fetch-spki-pins.py --host tapxflow.com` 导出。

macOS 随包 FFmpeg 与应用本体统一使用免费 ad-hoc 签名（`codesign --force --sign -`），Windows 保持未签名并附官方 `SHASUMS256.txt` 校验文件。

## 2. 精准 LLVM 混淆（仅 `hm-security-core`）

严禁对整个 Tauri 二进制全量商业加壳。若发布 runner 已预装 Polaris-Obfuscator / Arkari：

```bash
export HM_OBFUSCATOR_RUSTC=/opt/obf-rustc/bin/rustc
export HM_OBFUSCATOR_RUSTFLAGS="-C passes=fla,bcf,sub,indibr"
bash scripts/security/obfuscate-security-core.sh
```

## 3. 红队发布静态审计

每次生成商业 Release 二进制或安装包后执行：

```bash
python3 scripts/security/audit-release-binary.py \
  --binary src-tauri/target/release/huimeng-desktop \
  --bundle-dir src-tauri/target/release/bundle/macos
```

审计确认：零源码路径泄露、零明文样式字段、零反调试/注入特征串、不含 `hm-edit` / `.pdb` / `.dSYM` / `.map`。
