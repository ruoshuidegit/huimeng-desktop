# 商业安全构建与发版注入清单

## 1. 必配构建期安全变量（GitHub Secrets / Vars）

正式发布 `commercial-gui,strict-signature-check` 构建前，注入以下变量：

- `HM_TLS_SPKI_PINS`：`tapxflow.com` 主备双 Pin（逗号分隔的 32 字节 SHA-256 Base64），可通过 `python3 scripts/security/fetch-spki-pins.py --host tapxflow.com` 导出。
- `HM_LEASE_PUBKEY_B64`：服务端 `GET /api/v1/desktop/entitlement/public-key` 返回的 32 字节 Ed25519 公钥（Base64）。
- `HM_LEASE_KEY_EPOCH`：对应的密钥代次整数（默认 `1`）。
- `HM_APPLE_TEAM_ID`：Apple Developer ID 10 位 TeamID（macOS `SecCodeCheckValidity` 锚点）。
- `HM_WINDOWS_PUBLISHER_SHA256`：Windows Authenticode 发布者证书 64 位 SHA-256 指纹（`WinVerifyTrust` 锚点）。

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
