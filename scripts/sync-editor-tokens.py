"""将同级慧梦仓库的 design-tokens.json 暗色体系同步为桌面端冷黑灰 + 蓝色 CSS 变量。

在 huimeng-desktop 执行：
python3 scripts/sync-editor-tokens.py [--check]
"""
import argparse
import json
import os
import sys
from pathlib import Path

root = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--check", action="store_true")
parser.add_argument(
    "--tokens",
    type=Path,
    default=root.parent / "huimeng-main/web-frontend/src/styles/design-tokens.json",
)
args = parser.parse_args()

raw = json.loads(args.tokens.read_text(encoding="utf-8"))
shared = raw["shared"]
dark = raw["themes"]["dark"]

lines = [
    "/* 由 scripts/sync-editor-tokens.py 从 huimeng-main/web-frontend/src/styles/design-tokens.json 生成，请勿手改。 */",
    "html.local-editor-mode {",
    "  color-scheme: only dark;",
    f"  --bg-color: {dark['surface0']};",
    f"  --panel-bg: {dark['surface1']};",
    f"  --elevated-bg: {dark['surface2']};",
    f"  --hover-bg: {dark['surface3']};",
    f"  --overlay-bg: {dark['surfaceOverlay']};",
    f"  --border-color: {dark['border']};",
    f"  --border-strong: {dark['borderStrong']};",
    f"  --hairline: {dark['borderHairline']};",
    f"  --surface-1: {dark['fillSubtle']};",
    f"  --tint-1: {dark['tint1']};",
    f"  --tint-2: {dark['tint2']};",
    f"  --tint-3: {dark['tint3']};",
    f"  --primary-color: {dark['accent']};",
    f"  --success-color: {dark['success']};",
    f"  --warning-color: {dark['warning']};",
    f"  --danger-color: {dark['danger']};",
    f"  --info-color: {dark['info']};",
    f"  --dialog-backdrop: {dark['dialogBackdrop']};",
    f"  --text-primary: {dark['text']};",
    f"  --text-regular: {dark['actionActive']};",
    f"  --text-secondary: {dark['textSecondary']};",
    f"  --text-muted: {dark['textHint']};",
    f"  --action-bg: {dark['actionBg']};",
    f"  --action-text: {dark['actionText']};",
    f"  --action-hover: {dark['actionHover']};",
    f"  --scrollbar-thumb: {dark['scrollbarThumb']};",
    f"  --scrollbar-thumb-hover: {dark['scrollbarThumbHover']};",
    f"  --shadow-sm: {dark['shadowSm']};",
    f"  --shadow-md: {dark['shadowMd']};",
    f"  --shadow-lg: {dark['shadowLg']};",
    f"  --radius-xs: {shared['radiusXs']}px;",
    f"  --radius-sm: {shared['radiusSm']}px;",
    f"  --radius-md: {shared['radiusMd']}px;",
    f"  --radius-lg: {shared['radiusLg']}px;",
    f"  --radius-xl: {shared['radiusModal']}px;",
    f"  --radius-pill: {shared['radiusPill']}px;",
    f"  --font-family: {shared['fontFamily']};",
    "  /* 统一映射旧 --hm-* 语义变量至冷黑灰 + #5ea1ff 蓝 */",
    "  --hm-bg: var(--bg-color);",
    "  --hm-surface: var(--panel-bg);",
    "  --hm-surface-2: var(--elevated-bg);",
    "  --hm-surface-active: var(--hover-bg);",
    "  --hm-accent: var(--primary-color);",
    "  --hm-accent-hover: color-mix(in srgb, var(--primary-color) 86%, white);",
    "  --hm-accent-bright: var(--primary-color);",
    "  --hm-accent-soft: color-mix(in srgb, var(--primary-color) 18%, transparent);",
    "  --hm-accent-border: color-mix(in srgb, var(--primary-color) 52%, transparent);",
    "  --hm-on-accent: var(--action-text);",
    "  --hm-hero-bg: radial-gradient(620px 180px at 78% 15%, rgba(94, 161, 255, 0.22), transparent 70%), radial-gradient(520px 160px at 18% 90%, rgba(52, 211, 153, 0.14), transparent 72%), linear-gradient(125deg, #141720 0%, #111319 52%, #181c26 100%);",
    "  --hm-cta-bg: linear-gradient(135deg, #5ea1ff, #3b82f6);",
    "  --hm-cta-shadow: 0 8px 24px rgba(94, 161, 255, 0.24);",
    f"  background: var(--bg-color);",
    f"  color: var(--text-primary);",
    "  font-family: var(--font-family);",
    "}",
    "",
]

output = "\n".join(lines)
target = root / "src/designTokens.css"
if args.check:
    if not target.is_file() or target.read_text(encoding="utf-8") != output:
        sys.exit("桌面端设计 Token 与网页端 design-tokens.json 不一致，请重新运行 scripts/sync-editor-tokens.py")
else:
    tmp = target.with_suffix(".css.tmp")
    tmp.write_text(output, encoding="utf-8")
    os.replace(tmp, target)

print(f"tokens synced -> {target.name} (bg={dark['surface0']}, primary={dark['accent']})")
