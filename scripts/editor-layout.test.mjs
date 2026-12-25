import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const root = new URL("../", import.meta.url);
const read = (rel) => readFileSync(new URL(rel, root), "utf8");

test("resizable panels suppress outer auto overflow", () => {
  const layoutTsx = read("src/EditorLayout.tsx");
  const panelTags = layoutTsx.match(/<Panel[\s\S]*?>/g) ?? [];
  assert.equal(panelTags.length, 5, "expected 5 Panel declarations");
  for (const tag of panelTags) {
    assert.match(tag, /style=\{\{\s*overflow:\s*"hidden"\s*\}\}/, `panel missing overflow hidden: ${tag}`);
  }
});

test("split layout and dock panes stretch cleanly to prevent container-type: size collapse", () => {
  const layoutCss = read("src/EditorLayout.css");
  const localCss = read("src/LocalEditor.css");

  assert.match(layoutCss, /\.hm-cut-shell\s*\{[^}]*flex:\s*1\s+1\s+0/);
  assert.match(
    layoutCss,
    /\.hm-cut-panel-properties,\s*\.hm-cut-tracks-host\s*\{[^}]*flex:\s*1\s+1\s+0[^}]*width:\s*100%[^}]*height:\s*100%/,
  );
  assert.match(
    layoutCss,
    /\.hm-cut-panel-player[^}]*height:\s*100%/,
  );
  assert.match(
    localCss,
    /\.hm-dock,\s*\.hm-monitor-pane,\s*\.hm-timeline-dock\s*\{[^}]*flex:\s*1\s+1\s+0;\s*width:\s*100%;\s*height:\s*100%;/,
  );
  assert.match(localCss, /\.hm-tl-body\s*\{[^}]*flex:\s*1\s+1\s+0;/);
  assert.match(localCss, /\.hm-tl-scroll\s*\{[^}]*align-self:\s*stretch;/);
});

test("expanded preview uses fixed overlay and folded timeline shrinks panel cleanly", () => {
  const layoutCss = read("src/EditorLayout.css");
  const localCss = read("src/LocalEditor.css");

  assert.match(
    layoutCss,
    /\.hm-editor-shell\.is-expanded\s+\.hm-monitor-pane\s*\{[^}]*position:\s*fixed;[^}]*inset:\s*0;[^}]*z-index:\s*25;/,
  );
  assert.match(layoutCss, /\.hm-editor-shell\.is-folded\s+\[data-panel\]:has\(>\s*\.hm-cut-panel-tracks\)/);
  assert.match(layoutCss, /\.hm-editor-shell\.is-folded\s+\[data-panel\]:has\(>\s*\.hm-cut-panel-main\)/);
  assert.doesNotMatch(localCss, /\.hm-editor-shell\.is-expanded\s+/);
  assert.doesNotMatch(localCss, /\.hm-editor-shell\.is-folded\s+/);
});

test("left dock shares hm-dock surface class and PlayerControls keeps 3-column single-row grid", () => {
  const localTsx = read("src/LocalEditor.tsx");
  const panelsTsx = read("src/StudioPanels.tsx");
  const localCss = read("src/LocalEditor.css");

  assert.match(localTsx, /<aside className="hm-dock hm-left-dock"/);
  assert.match(localTsx, /timelineFolded=\{timelineFolded\}/);
  assert.match(panelsTsx, /const hasExtras = Boolean\(/);
  assert.match(panelsTsx, /className="hm-clock-group"/);
  assert.match(localCss, /\.hm-clock-group\s*\{/);
  assert.match(localCss, /\.hm-transport-bar\s*\{[^}]*container-type:\s*inline-size;/);
});

test("editor contract tightens default tracks height and EditorLayout enables auto-fit", () => {
  const contract = JSON.parse(read("src/editorContract.json"));
  const layoutTsx = read("src/EditorLayout.tsx");
  const layoutCss = read("src/EditorLayout.css");

  assert.equal(contract.layout.mainContentDefault, "68%");
  assert.equal(contract.layout.tracksDefault, "32%");
  assert.equal(contract.layout.tracksMin, "16%");
  assert.match(layoutTsx, /\busePanelRef\b/);
  assert.match(layoutTsx, /\bcomputeAutoTracksHeightPx\b/);
  assert.match(layoutTsx, /\bisUserInteraction\b/);
  assert.match(layoutTsx, /className="hm-cut-tracks-host"/);
  assert.match(layoutCss, /\.hm-cut-tracks-host\s*\{/);
});
