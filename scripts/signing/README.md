# 代码签名接入说明（预留）

当前尚未备齐双端正式证书，CI 默认运行 `preview` 模式（缺失证书时打印告警并构建未签名/临时签名包）。取得证书后，按以下 Secrets 配置即可无缝切换为正式签名发布：

## macOS（Apple Developer ID Application + 公证）

在 GitHub Repository Secrets 配置：
- `APPLE_SIGNING_IDENTITY`：例如 `Developer ID Application: Your Company (TEAMID)`
- `APPLE_API_KEY_ID`：App Store Connect API Key ID
- `APPLE_API_ISSUER_ID`：App Store Connect Issuer ID
- `APPLE_API_KEY_P8`：API 私钥 `.p8` 原文

签名配合 `src-tauri/entitlements.plist` 启用 Hardened Runtime（`--options runtime`），**严禁**添加 `allow-dyld-environment-variables`、`disable-library-validation` 或 `get-task-allow`。

## Windows（Authenticode OV / EV）

在 GitHub Repository Secrets 配置：
- `WINDOWS_CERT_PFX`：Base64 编码的 `.pfx` 证书文件
- `WINDOWS_CERT_PASSWORD`：证书导出密码

## 切换为强制校验

1. 将 `.github/workflows/build.yml` 中的 `prepare-signing-env.py --mode preview` 改为 `--mode release-strict`。
2. 为正式商业包构建命令追加 `--no-default-features --features commercial-gui,strict-signature-check`（同时在 `src-tauri/src/security.rs` 填入正式 TeamID / 发布者证书指纹锚点）。
