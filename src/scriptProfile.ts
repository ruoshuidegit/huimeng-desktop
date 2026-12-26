import { unzipSync } from "fflate";
import type catalog from "./timelineStyles.json";

export const paceNames = { fast: "紧凑", natural: "自然", calm: "舒缓" };
export const editGenres = { drama: "剧情", romance: "爱情", suspense: "悬疑", comedy: "喜剧", action: "动作" };
export const scoreNames = {
  reversal: "危局反转", vigilance: "戒备加深", ambush: "突袭", chase: "追逼与交锋",
  lament: "悲意与告别", resolve: "坚定与展望", standoff: "对峙与压迫", suspense: "悬疑与试探",
  lively: "欢快与诙谐", epic: "史诗与揭示", quiet: "温柔与回忆", daily: "市井与日常",
  silence: "留白 · 仅原声",
};
export type MusicDensity = "diegetic_only" | "restrained" | "standard" | "dense" | "adaptive";
export const musicDensityNames: Record<MusicDensity, string> = {
  diegetic_only: "仅剧情内音乐",
  restrained: "克制配乐（30%–50%）",
  standard: "标准短剧配乐（60%–80%）",
  dense: "高密度配乐（80%–95%）",
  adaptive: "AI 自适应",
};
export type Direction = {
  beat: string; intent: string; pace: keyof typeof paceNames; edit_hint: string; preserve_pause: boolean;
  music_profile: keyof typeof scoreNames; intensity: number; music_reason: string;
  sound_role?: "dramatic_bgm" | "diegetic_music" | "ambient_sfx" | "silence";
  silence_kind?: "no_bgm" | "duck_bgm" | "keep_ambient" | "keep_diegetic" | "full_silence";
  story_function?: string;
  conflict_level?: number;
  suspense_level?: number;
  action_level?: number;
  rhythm_change?: string;
  emotion_turn?: string;
  music_entry_hint?: string;
  music_exit_hint?: string;
  silence_reason?: string;
};
export type ScriptScene = {
  title: string; mood: string; position: number; cue_id?: string | null; direction?: Direction | null;
};
export type CharacterProfile = { name: string; identity: string; badge: string; clue: string };
export type ScriptContext = {
  cast?: CharacterProfile[];
  analysis_source?: string; source_name: string; era: string; genre: string; style: string; tone: string;
  palette: string; synopsis: string; pace: keyof typeof paceNames; characters: string[]; scenes: ScriptScene[];
  episode_arc?: string; edit_genre?: keyof typeof editGenres; recommended_pack?: keyof typeof catalog.packs;
};

// 浏览器只解码文件，不在这里推断任何剧情、题材或配乐方向。
export async function readScript(file: File) {
  if (file.size > 5 * 1024 * 1024) throw Error("文件超过 5 MB，请选择单集剧本或粘贴本集正文。");
  const bytes = new Uint8Array(await file.arrayBuffer());
  if (/\.docx$/i.test(file.name)) {
    const name = "word/document.xml";
    let xml: string;
    try {
      const data = unzipSync(bytes, { filter: (f) => f.name === name && f.originalSize <= 8 * 1024 * 1024 });
      if (!data[name]) throw Error("无正文");
      xml = new TextDecoder("utf-8", { fatal: true }).decode(data[name]);
    } catch {
      throw Error("无法读取 Word 正文，请检查文档是否加密，或另存为 TXT 再导入。");
    }
    if (/<!DOCTYPE/i.test(xml)) throw Error("文档格式不支持，请粘贴剧本正文。");
    const doc = new DOMParser().parseFromString(xml, "application/xml");
    if (doc.querySelector("parsererror")) throw Error("Word 正文格式异常，请另存为 TXT 再试。");
    return Array.from(doc.getElementsByTagNameNS("*", "p"), (p) =>
      Array.from(p.getElementsByTagNameNS("*", "t"), (t) => t.textContent).join("")).join("\n");
  }
  if (!/\.(txt|md|srt|fountain)$/i.test(file.name)) throw Error("请导入 DOCX、TXT、MD、Fountain 或 SRT 文件。");
  const encoding = bytes[0] === 255 && bytes[1] === 254 ? "utf-16le" :
    bytes[0] === 254 && bytes[1] === 255 ? "utf-16be" : "utf-8";
  try {
    return new TextDecoder(encoding, { fatal: true }).decode(bytes);
  } catch {
    return new TextDecoder("gb18030", { fatal: true }).decode(bytes);
  }
}
