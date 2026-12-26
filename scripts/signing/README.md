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

当 `WINDOWS_CERT_PFX` 与 `WINDOWS_CERT_PASSWORD` 均已配置时，`.github/workflows/build.yml` 会自动通过 `bundle.windows.signCommand` 调用 `scripts/signing/sign-windows.py`，执行 SHA-256 + RFC3161 时间戳签名（DigiCert / Sectigo 回退）与 `signtool verify /pa` 校验，并在结束时清理临时 `.pfx`。

## MRX 音频分离模型托管（双端必需）

`src-tauri/resources/models/mrx.int8.onnx` 不进入 Git（SHA-256 锁定在 `src-tauri/src/editor_core/separation.rs` 与 `scripts/fetch-mrx-model.py`）。

- 默认下载地址：`https://github.com/ruoshuidegit/huimeng-desktop/releases/download/model-assets-v1/mrx.int8.onnx`（推荐上传到独立的 prerelease tag `model-assets-v1`，避免覆盖 `latest`）。
- 如改用 R2 / CDN 托管，在 GitHub Repository Variables 配置 `HM_MRX_MODEL_URL`。
- CI 与本地构建可通过 `python scripts/fetch-mrx-model.py`（或 `--check-only`）拉取并校验哈希。

## 可选随包 FFmpeg（按架构打包）

如需在安装包内嵌 `ffmpeg` / `ffprobe`（构建期自动写入 `ffmpeg_manifest.rs` SHA-256 白名单），在 GitHub Repository Variables 配置对应压缩包直链与 64 位 SHA-256（留空则跳过）：
- Windows x64：`HM_WINDOWS_FFMPEG_URL`、`HM_WINDOWS_FFMPEG_SHA256`
- macOS ARM64：`HM_MACOS_AARCH64_FFMPEG_URL`、`HM_MACOS_AARCH64_FFMPEG_SHA256`
- macOS x64：`HM_MACOS_X64_FFMPEG_URL`、`HM_MACOS_X64_FFMPEG_SHA256`

## 切换为强制校验

1. 在 GitHub Repository Variables 设置 `HM_SIGNING_MODE=release-strict`（`.github/workflows/build.yml` 默认读取该变量，缺省为 `preview`）。
2. 确保已配置 `HM_LEASE_PUBKEY_B64`、对应平台签名 Secrets，以及 `HM_APPLE_TEAM_ID` / `HM_WINDOWS_PUBLISHER_SHA256` 运行时签名锚点。
