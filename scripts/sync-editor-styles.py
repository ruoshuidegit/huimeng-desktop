"""将同级慧梦仓库的内置时间轴样式同步为桌面端离线快照，不连接数据库。

在 huimeng-desktop 执行：
../huimeng-main/web-backend/.venv/bin/python scripts/sync-editor-styles.py [--check]
"""
import argparse
import json
import os
import sys
from pathlib import Path

root = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--check", action="store_true")
parser.add_argument("--backend", type=Path, default=root.parent / "huimeng-main/web-backend")
args = parser.parse_args()
sys.path.insert(0, str(args.backend.resolve()))
from app.data.timeline_style_packs import BUILTIN_STYLE_PACKS_RAW, DEFAULT_STYLE_PACK_CODE

packs = {item["pack_code"]: item for item in BUILTIN_STYLE_PACKS_RAW if item["is_enabled"]}
if DEFAULT_STYLE_PACK_CODE not in packs:
    sys.exit("缺少默认样式包")
target = root / "src/timelineStyles.json"
data = json.dumps({"default": DEFAULT_STYLE_PACK_CODE, "packs": packs},
                  ensure_ascii=False, indent=2) + "\n"
if args.check:
    if target.read_text(encoding="utf-8") != data:
        sys.exit("桌面样式与网页端内置配置不一致，请重新同步")
else:
    tmp = target.with_suffix(".json.tmp")
    tmp.write_text(data, encoding="utf-8")
    os.replace(tmp, target)
print(f"{len(packs)} 套主题 · {sum(len(p['config']['slots']) for p in packs.values())} 套包装 · "
      f"{sum(len(p['config']['subtitle_styles']) for p in packs.values())} 套字幕")
