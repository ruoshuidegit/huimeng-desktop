"""将同级慧梦仓库的纯配乐单源规则同步为桌面端离线快照，不连接数据库。

在 huimeng-desktop 执行：
../huimeng-main/web-backend/.venv/bin/python scripts/sync-score-rules.py [--check]
"""
import argparse
import json
import os
import sys
from pathlib import Path

REQUIRED_GENRES = (
    "guofeng",
    "electronic_scifi",
    "jazz_blues",
    "rock_metal",
    "modern_urban",
    "orchestral_cinematic",
    "fallback",
)
ALLOWED_MOOD_ROLES = {
    "opening",
    "suspense",
    "standoff",
    "crisis",
    "reversal",
    "resolve",
    "ending",
    "lament",
    "quiet",
    "daily",
    "lively",
}

root = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--check", action="store_true")
parser.add_argument("--backend", type=Path, default=root.parent / "huimeng-main/web-backend")
args = parser.parse_args()

source = args.backend.resolve() / "app/data/score_rules.json"
if not source.is_file():
    sys.exit(f"缺少源规则文件：{source}")
rules = json.loads(source.read_text(encoding="utf-8"))
if rules.get("schema_version") != 1:
    sys.exit("score_rules.json schema_version 必须为 1")
profiles = rules.get("profiles") or []
if len(profiles) != 12:
    sys.exit(f"score_rules.json profiles 数量必须为 12，当前为 {len(profiles)}")
for prof in profiles:
    role = prof.get("canonical_mood_role")
    if role not in ALLOWED_MOOD_ROLES:
        sys.exit(f"画像 {prof.get('id')} 缺少合法 canonical_mood_role：{role}")
arrangements = rules.get("genre_arrangements") or {}
missing = [k for k in REQUIRED_GENRES if k not in arrangements]
if missing:
    sys.exit(f"genre_arrangements 缺少曲风键：{missing}")

target = root / "src-tauri/src/editor_core/score_rules.json"
data = json.dumps(rules, ensure_ascii=False, indent=2) + "\n"
if args.check:
    if not target.is_file() or target.read_text(encoding="utf-8") != data:
        sys.exit("桌面配乐规则与网页端单源配置不一致，请重新同步")
else:
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp = target.with_suffix(".json.tmp")
    tmp.write_text(data, encoding="utf-8")
    os.replace(tmp, target)

print(
    f"v{rules['schema_version']} · {len(profiles)} 画像 · "
    f"{len(arrangements)} 曲风配器 · 防碎 {rules['anti_fragment_ms']}ms"
)
