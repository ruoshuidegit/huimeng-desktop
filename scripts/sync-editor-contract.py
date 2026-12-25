"""生成桌面端与在线版共享的编辑器契约常量快照（分栏比例、配乐/剧情色板、画幅与快捷键）。

在 huimeng-desktop 执行：
python3 scripts/sync-editor-contract.py [--check]
"""
import argparse
import json
import os
import re
import sys
from pathlib import Path

root = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--check", action="store_true")
parser.add_argument(
    "--web-root",
    type=Path,
    default=root.parent / "huimeng-main/web-frontend/src",
)
args = parser.parse_args()

web_root = args.web_root.resolve()
tokens = json.loads((web_root / "styles/design-tokens.json").read_text(encoding="utf-8"))
dark = tokens["themes"]["dark"]

# 从在线版 schema 读取标准画幅列表，防止双端漂移。
comp_ts = (web_root / "api/dramaTimelineCompositions.ts").read_text(encoding="utf-8")
m_ratio = re.search(r"ratioSchema\s*=\s*z\.enum\(\[([^\]]+)\]\)", comp_ts)
if not m_ratio:
    sys.exit("未能在 dramaTimelineCompositions.ts 中解析 ratioSchema")
aspect_ratios = re.findall(r"'([^']+)'", m_ratio.group(1))

m_actions = re.search(r"action:\s*z\.enum\(\[([^\]]+)\]\)", comp_ts)
if not m_actions:
    sys.exit("未能在 dramaTimelineCompositions.ts 中解析 scoreCue action 枚举")
score_actions = re.findall(r"'([^']+)'", m_actions.group(1))

contract = {
    "layout": {
        "mode": "top-three-bottom-full",
        "mainContentDefault": "58%",
        "mainContentMin": "34%",
        "mainContentMax": "78%",
        "tracksDefault": "42%",
        "tracksMin": "22%",
        "tracksMax": "66%",
        "toolsDefault": "22%",
        "toolsMinPx": 236,
        "toolsMax": "34%",
        "playerDefault": "54%",
        "playerMin": "34%",
        "propertiesDefault": "24%",
        "propertiesMinPx": 272,
        "propertiesMax": "36%",
        "mobileBreakpointPx": 1024,
    },
    "aspectRatios": aspect_ratios,
    "scoreActions": score_actions,
    "scoreActionColors": {
        "keep": dark["info"],
        "focus": dark["warning"],
        "add": dark["success"],
        "replace": dark["accent"],
        "silence": dark["danger"],
    },
    "storyToneColors": [
        dark["accent"],
        dark["success"],
        dark["warning"],
        "#38bdf8",
        "#a78bfa",
        "#fb7185",
    ],
    "shortcuts": {
        "playPause": "Space",
        "undo": "Mod+Z",
        "redo": ["Mod+Shift+Z", "Ctrl+Y"],
        "split": ["S", "B"],
        "inPoint": ["I", "["],
        "outPoint": ["O", "]"],
        "copy": "Mod+C",
        "paste": "Mod+V",
        "delete": ["Delete", "Backspace"],
        "loop": "L",
        "expandPreview": "F",
        "fitTimeline": "Shift+Z",
        "stepFrameLeft": "ArrowLeft",
        "stepFrameRight": "ArrowRight",
        "stepSecondLeft": "Shift+ArrowLeft",
        "stepSecondRight": "Shift+ArrowRight",
    },
}

data = json.dumps(contract, ensure_ascii=False, indent=2) + "\n"
target = root / "src/editorContract.json"
if args.check:
    if not target.is_file() or target.read_text(encoding="utf-8") != data:
        sys.exit("桌面端编辑器契约快照与在线版不一致，请重新运行 scripts/sync-editor-contract.py")
else:
    tmp = target.with_suffix(".json.tmp")
    tmp.write_text(data, encoding="utf-8")
    os.replace(tmp, target)

print(
    f"contract synced -> {target.name} "
    f"({len(aspect_ratios)} ratios, {len(score_actions)} score actions)"
)
