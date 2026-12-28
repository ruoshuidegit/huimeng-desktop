use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::automix::dialogue_focus_spans;
use super::cloud::{
    huimeng_download_to_file_sync, huimeng_json_request_sync, resolve_huimeng_auth,
    HuimengAuthKind, ResolvedHuimengAuth,
};
use super::draft::apply_direct_op;
use super::dubbing::probe_audio_file;
use super::ffmpeg::{make_command, FfmpegTools};
use super::model::{
    editor_data_root, now_iso, push_project_snapshot, stable_uuid, AudioClip, EditOp, EditorError,
    ProjectFile,
};

pub const DEFAULT_ARK_ENDPOINT: &str =
    "https://ark.cn-beijing.volces.com/api/v3/contents/generations";
pub const DEFAULT_ARK_MODEL: &str = "doubao-seed-audio-1-5-261128";
const MAX_WAV_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScoringConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ark_base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ark_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ark_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub separation_endpoint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HuimengCloudScoreStatus {
    pub available: bool,
    pub base_url: String,
    pub has_api_key: bool,
    pub auth_source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_name: Option<String>,
    pub min_seconds: u64,
    pub max_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits_per_second: Option<f64>,
    pub max_prompt_chars: usize,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoringJobReceipt {
    pub job_id: String,
    pub provider: String,
    pub model: String,
    pub status: String,
    pub fingerprint: String,
    pub prompt_preview: String,
    #[serde(default)]
    pub start_ms: u64,
    #[serde(default)]
    pub duration_s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_wav_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_clip_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub palette_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tension: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MotifBankEntry {
    pub job_id: String,
    pub series_key: String,
    pub palette_hash: String,
    pub profile_id: String,
    pub tension: String,
    pub title: String,
    pub wav_path: String,
    pub duration_ms: u64,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MotifBankFile {
    pub series_key: String,
    pub entries: Vec<MotifBankEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoringStatusReport {
    pub configured: bool,
    pub active_provider: String,
    pub has_api_key: bool,
    pub has_ark_key: bool,
    pub ark_base_url: String,
    pub ark_model: String,
    pub huimeng_cloud: HuimengCloudScoreStatus,
    pub recent_jobs_count: usize,
    pub separation_configured: bool,
    pub message: String,
}

#[derive(Debug, Clone, Copy)]
pub struct ScoringProfileSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub tempo: &'static str,
    pub default_tension: &'static str,
    pub texture: &'static str,
    pub players: &'static str,
    pub colour: &'static str,
    pub keywords: &'static [&'static str],
}

/// 返回由加密内置 `score_rules.enc` 解密生成的配乐情绪档案切片（进程内只解密泄漏一次）。
pub fn scoring_profiles() -> &'static [ScoringProfileSpec] {
    static PROFILES: OnceLock<&'static [ScoringProfileSpec]> = OnceLock::new();
    PROFILES.get_or_init(|| {
        let leaked: Vec<ScoringProfileSpec> = score_rules()
            .profiles
            .iter()
            .map(|p| {
                let kws: Vec<&'static str> = p
                    .keywords
                    .iter()
                    .map(|k| Box::leak(k.clone().into_boxed_str()) as &'static str)
                    .collect();
                ScoringProfileSpec {
                    id: Box::leak(p.id.clone().into_boxed_str()),
                    name: Box::leak(p.name.clone().into_boxed_str()),
                    tempo: Box::leak(p.tempo.clone().into_boxed_str()),
                    default_tension: Box::leak(p.default_tension.clone().into_boxed_str()),
                    texture: Box::leak(p.texture.clone().into_boxed_str()),
                    players: Box::leak(p.guofeng_players.clone().into_boxed_str()),
                    colour: Box::leak(p.colour.clone().into_boxed_str()),
                    keywords: Box::leak(kws.into_boxed_slice()),
                }
            })
            .collect();
        Box::leak(leaked.into_boxed_slice())
    })
}

fn find_scoring_profile(id: &str) -> Option<&'static ScoringProfileSpec> {
    scoring_profiles().iter().find(|p| p.id == id)
}

pub fn list_scoring_profiles() -> Value {
    let items: Vec<Value> = scoring_profiles()
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "tempo": p.tempo,
                "default_tension": p.default_tension,
                "texture": p.texture,
                "players": p.players,
                "colour": p.colour
            })
        })
        .collect();
    Value::Array(items)
}

include!(concat!(env!("OUT_DIR"), "/score_rules_key.rs"));

#[derive(Debug, Clone, Deserialize)]
pub struct ScoreRuleProfile {
    pub id: String,
    pub name: String,
    pub canonical_mood_role: String,
    pub tempo: String,
    pub default_tension: String,
    pub texture: String,
    pub guofeng_players: String,
    pub colour: String,
    pub colour_phrase: String,
    pub dark_pressure_prompt: String,
    pub keywords: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GenreArrangement {
    pub keywords: Vec<String>,
    pub use_profile_guofeng_players: bool,
    pub normal: String,
    pub dark: String,
    pub shock: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ArrangementSuffix {
    pub normal: String,
    pub dark: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PressureLevel {
    pub label: String,
    pub movement: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TensionGuardrails {
    pub release_keywords: Vec<String>,
    pub unresolved_keywords: Vec<String>,
    pub fire_reversal_keywords: Vec<String>,
    pub active_threat_keywords: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ContrastRules {
    pub shared_motif_markers: Vec<String>,
    pub bounce_markers: Vec<String>,
    pub tail_strip_phrases: Vec<String>,
    pub cut_tail_return_ms_cap: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MusicGuardrails {
    pub opening_restraint: String,
    pub action_demelodize: String,
    pub dense_dialogue_no_pop_drums: String,
    pub anti_fragment_rule: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScoreRules {
    pub schema_version: u32,
    pub anti_fragment_ms: u64,
    pub opening_restraint_ms: u64,
    pub threat_profiles: Vec<String>,
    pub shock_profiles: Vec<String>,
    pub profiles: Vec<ScoreRuleProfile>,
    pub genre_priority: Vec<String>,
    pub genre_arrangements: BTreeMap<String, GenreArrangement>,
    pub arrangement_suffix: ArrangementSuffix,
    pub pressure_levels: BTreeMap<String, PressureLevel>,
    pub tension_guardrails: TensionGuardrails,
    pub contrast_rules: ContrastRules,
    pub music_guardrails: MusicGuardrails,
}

pub fn score_rules() -> &'static ScoreRules {
    static RULES: OnceLock<ScoreRules> = OnceLock::new();
    RULES.get_or_init(|| {
        use flate2::read::DeflateDecoder;
        use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
        use std::io::Read;
        use zeroize::Zeroize;

        let mut key_bytes = [0u8; 32];
        for i in 0..32 {
            key_bytes[i] = SCORE_RULES_KEY_MASK_A[i] ^ SCORE_RULES_KEY_MASK_B[i];
        }
        let unbound =
            UnboundKey::new(&CHACHA20_POLY1305, &key_bytes).expect("配乐规则密钥无效");
        key_bytes.zeroize();
        let key = LessSafeKey::new(unbound);

        let mut buf = include_bytes!(concat!(env!("OUT_DIR"), "/score_rules.enc")).to_vec();
        let plain = key
            .open_in_place(
                Nonce::assume_unique_for_key(SCORE_RULES_NONCE),
                Aad::from(b"hm-score-rules-v1"),
                &mut buf,
            )
            .expect("内置配乐规则校验失败");

        let mut json_bytes = Vec::new();
        DeflateDecoder::new(&*plain)
            .read_to_end(&mut json_bytes)
            .expect("内置配乐规则解压失败");
        buf.zeroize();

        let parsed: ScoreRules =
            serde_json::from_slice(&json_bytes).expect("内置配乐规则解析失败");
        json_bytes.zeroize();
        assert_eq!(parsed.schema_version, 1, "score_rules schema_version 不匹配");
        parsed
    })
}

fn find_rule_profile<'a>(rules: &'a ScoreRules, id: &str) -> Option<&'a ScoreRuleProfile> {
    rules.profiles.iter().find(|p| p.id == id)
}

pub fn resolve_genre_key(style_text: &str) -> &'static str {
    let rules = score_rules();
    let text = style_text.trim().to_lowercase();
    if text.is_empty() {
        return "fallback";
    }
    for key in &rules.genre_priority {
        if key == "fallback" {
            continue;
        }
        if let Some(spec) = rules.genre_arrangements.get(key) {
            if spec.keywords.iter().any(|kw| text.contains(&kw.to_lowercase())) {
                return key.as_str();
            }
        }
    }
    "fallback"
}

pub fn resolve_cue_arrangement(style_text: &str, profile_id: &str) -> (String, String) {
    let rules = score_rules();
    let profile = find_rule_profile(rules, profile_id)
        .or_else(|| find_rule_profile(rules, "daily"))
        .expect("score_rules 缺少 daily 画像");
    let genre_key = resolve_genre_key(style_text);
    let genre_spec = rules
        .genre_arrangements
        .get(genre_key)
        .or_else(|| rules.genre_arrangements.get("fallback"))
        .expect("score_rules 缺少 fallback 曲风");
    let dark = rules.threat_profiles.iter().any(|p| p == &profile.id);
    let shock = rules.shock_profiles.iter().any(|p| p == &profile.id);
    let voices = if genre_spec.use_profile_guofeng_players {
        profile.guofeng_players.clone()
    } else if dark && shock {
        genre_spec.shock.clone()
    } else if dark {
        genre_spec.dark.clone()
    } else {
        genre_spec.normal.clone()
    };
    let suffix = if dark {
        &rules.arrangement_suffix.dark
    } else {
        &rules.arrangement_suffix.normal
    };
    (voices.clone(), format!("影视合奏配器：{voices}。{suffix}"))
}

fn build_music_guardrails_clause(
    start_ms: u64,
    profile_id: &str,
    tension: &str,
    is_dialogue_dense: bool,
) -> String {
    let rules = score_rules();
    let mut parts = Vec::new();
    let is_shock = rules.shock_profiles.iter().any(|p| p == profile_id);
    if start_ms < rules.opening_restraint_ms && !is_shock && tension != "acute" && profile_id != "lively" {
        parts.push(rules.music_guardrails.opening_restraint.as_str());
    }
    if matches!(profile_id, "chase" | "ambush" | "reversal") {
        parts.push(rules.music_guardrails.action_demelodize.as_str());
    }
    if is_dialogue_dense {
        parts.push(rules.music_guardrails.dense_dialogue_no_pop_drums.as_str());
    }
    parts.join("")
}

fn pressure_prompt_for(level: &str) -> &'static str {
    static PROMPTS: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    let map = PROMPTS.get_or_init(|| {
        let rules = score_rules();
        rules
            .pressure_levels
            .iter()
            .map(|(k, v)| (k.clone(), format!("戏剧张力：{}。{}", v.label, v.movement)))
            .collect()
    });
    map.get(level)
        .or_else(|| map.get("calm"))
        .map(String::as_str)
        .unwrap_or("戏剧张力：平稳。让主题从容展开。")
}

pub fn resolve_scoring_profile(
    explicit_id: Option<&str>,
    mood: &str,
    tension_override: Option<&str>,
) -> (&'static ScoringProfileSpec, &'static str, &'static str) {
    let rules = score_rules();
    let mut profile = explicit_id
        .and_then(find_scoring_profile)
        .or_else(|| {
            rules
                .profiles
                .iter()
                .find(|p| p.keywords.iter().any(|kw| mood.contains(kw.as_str())))
                .and_then(|p| find_scoring_profile(&p.id))
        })
        .or_else(|| find_scoring_profile("daily"))
        .or_else(|| scoring_profiles().first())
        .expect("score_rules 缺少可用配乐模板");

    let mut level = match tension_override {
        Some("calm") => "calm",
        Some("uneasy") => "uneasy",
        Some("tense") => "tense",
        Some("acute") => "acute",
        _ => profile.default_tension,
    };

    let tg = &rules.tension_guardrails;
    let has_release = tg.release_keywords.iter().any(|kw| mood.contains(kw.as_str()));
    let has_unresolved = tg.unresolved_keywords.iter().any(|kw| mood.contains(kw.as_str()));
    let has_fire_reversal = tg.fire_reversal_keywords.iter().any(|kw| mood.contains(kw.as_str()));
    let has_active_threat = tg.active_threat_keywords.iter().any(|kw| mood.contains(kw.as_str()));

    if has_release && !has_unresolved {
        if matches!(profile.id, "ambush" | "reversal" | "standoff" | "chase" | "vigilance" | "suspense") {
            if let Some(next_prof) = find_scoring_profile("resolve") {
                profile = next_prof;
            }
        }
        level = "calm";
    } else if has_fire_reversal {
        if let Some(next_prof) = find_scoring_profile("reversal") {
            profile = next_prof;
        }
        level = "acute";
    } else if has_active_threat && matches!(profile.id, "resolve" | "daily" | "quiet" | "lively" | "suspense") {
        if let Some(next_prof) = find_scoring_profile("standoff") {
            profile = next_prof;
        }
        level = "tense";
    }

    if matches!(level, "tense" | "acute") && matches!(profile.id, "daily" | "quiet" | "lively" | "resolve") {
        let target_id = if level == "acute" { "ambush" } else { "standoff" };
        if let Some(next_prof) = find_scoring_profile(target_id) {
            profile = next_prof;
        }
    } else if level == "uneasy" && matches!(profile.id, "daily" | "lively" | "quiet") {
        if let Some(next_prof) = find_scoring_profile("vigilance") {
            profile = next_prof;
        }
    }

    (profile, level, pressure_prompt_for(level))
}

pub fn scoring_config_path() -> Result<PathBuf, EditorError> {
    Ok(editor_data_root()?.join("scoring-config.enc"))
}

fn legacy_scoring_config_path_for(path: &Path) -> Option<PathBuf> {
    if path.file_name().and_then(|s| s.to_str()) == Some("scoring-config.enc") {
        Some(path.with_file_name("scoring-config.json"))
    } else {
        None
    }
}

pub fn scoring_jobs_dir() -> Result<PathBuf, EditorError> {
    Ok(editor_data_root()?.join("scoring-jobs"))
}

fn load_scoring_config_in(path: &Path) -> ScoringConfig {
    let legacy = legacy_scoring_config_path_for(path);
    super::secure_store::load_encrypted_or_migrate_json(path, legacy.as_deref(), "scoring-config")
        .unwrap_or_default()
}

fn save_scoring_config_in(path: &Path, cfg: &ScoringConfig) -> Result<(), EditorError> {
    let legacy = legacy_scoring_config_path_for(path);
    super::secure_store::save_encrypted_json(path, legacy.as_deref(), "scoring-config", cfg)
}

pub fn load_scoring_config() -> ScoringConfig {
    let Ok(path) = scoring_config_path() else {
        return ScoringConfig::default();
    };
    load_scoring_config_in(&path)
}

pub fn save_scoring_config(cfg: &ScoringConfig) -> Result<(), EditorError> {
    let path = scoring_config_path()?;
    save_scoring_config_in(&path, cfg)
}

fn opt_clean(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn resolve_ark_key(cfg: &ScoringConfig) -> Option<String> {
    cfg.ark_api_key
        .clone()
        .filter(|k| !k.trim().is_empty())
        .or_else(|| opt_clean(std::env::var("VOLC_ARK_API_KEY").ok().as_deref()))
        .or_else(|| opt_clean(std::env::var("HUIMENG_ARK_API_KEY").ok().as_deref()))
}

fn resolve_ark_endpoint(cfg: &ScoringConfig) -> String {
    cfg.ark_base_url
        .clone()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_ARK_ENDPOINT.to_string())
}

fn resolve_ark_model(cfg: &ScoringConfig) -> String {
    cfg.ark_model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_ARK_MODEL.to_string())
}

fn compute_huimeng_score_max_credits(
    explicit: Option<f64>,
    credits_per_second: Option<f64>,
    max_seconds: u64,
    duration_s: u64,
) -> f64 {
    let raw = match explicit {
        Some(v) if v.is_finite() && v > 0.0 => v,
        _ => {
            let cps = credits_per_second
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(1.0)
                .max(0.1);
            let cap_secs = max_seconds.max(duration_s).max(1) as f64;
            cps * cap_secs
        }
    };
    ((raw * 10.0).ceil() / 10.0).max(0.1)
}

fn extract_public_error_hint(resp_body: &str, secret: &str) -> Option<String> {
    let val: Value = serde_json::from_str(resp_body).ok()?;
    let raw = val
        .get("message")
        .or_else(|| val.get("detail"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let lower = raw.to_ascii_lowercase();
    if lower.contains("://") || lower.contains("http") {
        return None;
    }
    let clean = redact_secret(raw, Some(secret));
    Some(clean.chars().take(160).collect())
}

fn fetch_huimeng_cloud_score_status_with_auth(auth: &ResolvedHuimengAuth) -> HuimengCloudScoreStatus {
    let base_url = auth.base_url.clone();
    let has_auth = auth.is_authenticated();
    let auth_source = auth.source_label().to_string();
    let account_username = auth.account_username().map(ToString::to_string);
    let fallback = |message: String| HuimengCloudScoreStatus {
        available: false,
        base_url: base_url.clone(),
        has_api_key: has_auth,
        auth_source: auth_source.clone(),
        account_username: account_username.clone(),
        mode_name: None,
        min_seconds: 2,
        max_seconds: 30,
        credits_per_second: None,
        max_prompt_chars: 3000,
        message,
    };
    if !has_auth {
        return fallback("未登录慧梦账号（请在客户端登录或运行 huimeng login 授权）".to_string());
    }
    let status_path = match &auth.kind {
        HuimengAuthKind::AccountSession { .. } => "/api/v1/generate/score/status",
        HuimengAuthKind::CliApiKey => "/api/v1/open/generate/score/status",
        HuimengAuthKind::None => unreachable!(),
    };
    let resp = match huimeng_json_request_sync(auth, "GET", status_path, None, 5, None) {
        Ok(r) => r,
        Err(err) if err.code == "AUTH_EXPIRED" => {
            return HuimengCloudScoreStatus {
                available: false,
                base_url,
                has_api_key: false,
                auth_source: "none".to_string(),
                account_username: None,
                mode_name: None,
                min_seconds: 2,
                max_seconds: 30,
                credits_per_second: None,
                max_prompt_chars: 3000,
                message: "登录状态已过期，请重新登录慧梦账号".to_string(),
            };
        }
        Err(_) => {
            return fallback("暂未连接慧梦云端配乐服务".to_string());
        }
    };
    if resp.status == 401 {
        let message = match &auth.kind {
            HuimengAuthKind::CliApiKey => {
                "慧梦 CLI 授权已失效，请登录客户端账号或重新运行 huimeng login"
            }
            _ => "登录状态已过期，请重新登录慧梦账号",
        };
        return HuimengCloudScoreStatus {
            available: false,
            base_url,
            has_api_key: false,
            auth_source: "none".to_string(),
            account_username: None,
            mode_name: None,
            min_seconds: 2,
            max_seconds: 30,
            credits_per_second: None,
            max_prompt_chars: 3000,
            message: message.to_string(),
        };
    }
    if resp.status == 404 && matches!(auth.kind, HuimengAuthKind::AccountSession { .. }) {
        return fallback(
            "当前服务端尚未开放账号直连配乐接口，请更新服务端或使用 huimeng CLI 授权".to_string(),
        );
    }
    if !(200..300).contains(&resp.status) {
        return fallback("慧梦云端配乐暂不可用，请检查账号状态".to_string());
    }
    let parsed: Value = serde_json::from_str(&resp.body).unwrap_or_default();
    let available = parsed["available"].as_bool().unwrap_or(false);
    let mode_name = parsed["mode_name"].as_str().map(ToString::to_string);
    let min_seconds = parsed["min_seconds"].as_u64().unwrap_or(2).max(1);
    let max_seconds = parsed["max_seconds"].as_u64().unwrap_or(30).max(min_seconds);
    let credits_per_second = parsed["credits_per_second"].as_f64();
    let max_prompt_chars = parsed["max_prompt_chars"].as_u64().unwrap_or(3000) as usize;
    let message = parsed["message"]
        .as_str()
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            if available {
                "云端配乐已就绪".to_string()
            } else {
                "当前配乐服务暂时不可用，请稍后重试".to_string()
            }
        });
    HuimengCloudScoreStatus {
        available,
        base_url,
        has_api_key: has_auth,
        auth_source,
        account_username,
        mode_name,
        min_seconds,
        max_seconds,
        credits_per_second,
        max_prompt_chars,
        message,
    }
}

fn fetch_huimeng_cloud_score_status(_cfg: &ScoringConfig) -> HuimengCloudScoreStatus {
    let auth = resolve_huimeng_auth();
    fetch_huimeng_cloud_score_status_with_auth(&auth)
}

fn select_score_provider(
    cfg: &ScoringConfig,
    explicit: Option<&str>,
    huimeng_ready: bool,
    ark_ready: bool,
) -> String {
    let pref = explicit
        .or(cfg.provider.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto");
    match pref {
        "huimeng_cloud" => "huimeng_cloud".to_string(),
        "volc_ark" => "volc_ark".to_string(),
        _ if huimeng_ready => "huimeng_cloud".to_string(),
        _ if ark_ready => "volc_ark".to_string(),
        _ => "none".to_string(),
    }
}

pub fn update_scoring_config_from_json(params: &Value) -> Result<ScoringStatusReport, EditorError> {
    let mut cfg = load_scoring_config();
    if let Some(p) = params["provider"].as_str() {
        let trimmed = p.trim();
        cfg.provider = if matches!(trimmed, "auto" | "huimeng_cloud" | "volc_ark") {
            Some(trimmed.to_string())
        } else if trimmed.is_empty() {
            None
        } else {
            return Err(EditorError::invalid_input("不支持的配乐服务模式"));
        };
    }
    if let Some(u) = params["ark_base_url"].as_str() {
        cfg.ark_base_url = opt_clean(Some(u));
    }
    if params["clear_ark_api_key"].as_bool() == Some(true) {
        cfg.ark_api_key = None;
    } else if let Some(k) = params["ark_api_key"].as_str() {
        let trimmed = k.trim();
        if !trimmed.is_empty() {
            if trimmed.len() > 4096 || trimmed.chars().any(char::is_whitespace) {
                return Err(EditorError::invalid_input("请填写有效的方舟 API Key"));
            }
            cfg.ark_api_key = Some(trimmed.to_string());
        }
    }
    if let Some(m) = params["ark_model"].as_str() {
        cfg.ark_model = opt_clean(Some(m));
    }
    if let Some(s) = params["separation_endpoint"].as_str() {
        cfg.separation_endpoint = opt_clean(Some(s));
    }
    save_scoring_config(&cfg)?;
    Ok(build_scoring_status_report())
}

pub fn build_scoring_status_report() -> ScoringStatusReport {
    let cfg = load_scoring_config();
    let has_ark_key = resolve_ark_key(&cfg).is_some();
    let ark_base_url = resolve_ark_endpoint(&cfg);
    let ark_model = resolve_ark_model(&cfg);
    let huimeng_cloud = fetch_huimeng_cloud_score_status(&cfg);
    let huimeng_ready = huimeng_cloud.available && huimeng_cloud.has_api_key;
    let active_provider = select_score_provider(&cfg, None, huimeng_ready, has_ark_key);
    let configured = match active_provider.as_str() {
        "huimeng_cloud" => huimeng_ready,
        "volc_ark" => has_ark_key,
        _ => huimeng_ready || has_ark_key,
    };
    let separation_configured = cfg.separation_endpoint.as_ref().is_some_and(|s| !s.is_empty());
    let recent_jobs_count = scoring_jobs_dir()
        .ok()
        .and_then(|d| fs::read_dir(d).ok())
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
                .count()
        })
        .unwrap_or(0);

    let message = match active_provider.as_str() {
        "huimeng_cloud" if huimeng_ready => {
            let label = huimeng_cloud.mode_name.as_deref().unwrap_or("慧梦云端配乐");
            format!("慧梦云端智能配乐已就绪（{label} · {recent_jobs_count} 条本地回执）")
        }
        "volc_ark" if has_ark_key => {
            format!("方舟 Seed Audio 1.5 直连已就绪（{ark_model} · {recent_jobs_count} 条本地回执）")
        }
        _ => "未检测到可用云端配乐授权（请登录慧梦账号或运行 huimeng login）；仍可离线使用本地曲库与导出多轨 ZIP".to_string(),
    };

    ScoringStatusReport {
        configured,
        active_provider,
        has_api_key: has_ark_key,
        has_ark_key,
        ark_base_url,
        ark_model,
        huimeng_cloud,
        recent_jobs_count,
        separation_configured,
        message,
    }
}

/// Pure-Rust RFC 4648 Base64 encoder (zero new crate dependencies).
pub fn base64_encode(input: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TBL[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TBL[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TBL[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn validate_wav_bytes(data: &[u8]) -> Result<(), EditorError> {
    if data.len() as u64 > MAX_WAV_BYTES {
        return Err(EditorError::invalid_input("音频文件超过本机 128MB 上限"));
    }
    if data.len() <= 44 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err(EditorError::invalid_input("返回的 WAV 音频头无效或不完整"));
    }
    let declared = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
    if declared != 0xFFFF_FFFF && declared > data.len() - 8 {
        return Err(EditorError::invalid_input("WAV 音频文件内容被截断"));
    }
    Ok(())
}

/// Generate a plot-aware, dialogue/marker/tempo synchronized Cue-Sheet prompt for Seed Audio 1.5.
pub fn build_project_cue_sheet(project: &ProjectFile, params: &Value) -> Result<Value, EditorError> {
    let mood = params["mood"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let style = params["style"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("现代影视短剧原声配乐（纯器乐无歌声）");
    let explicit_profile = params["profile"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "auto");
    let tension_override = params["tension"].as_str().map(str::trim);

    let proj_dur_ms = project.total_duration_ms().max(5_000);
    let start_ms = params["start_ms"]
        .as_u64()
        .unwrap_or(0)
        .min(proj_dur_ms.saturating_sub(1_000));
    let avail_s = ((proj_dur_ms - start_ms) / 1000).max(5);
    let duration_s = match params["end_ms"].as_u64().filter(|&e| e > start_ms) {
        Some(explicit_end) => ((explicit_end - start_ms) / 1000).clamp(5, 120).min(avail_s).max(5),
        None => params["duration_s"].as_u64().unwrap_or(30).clamp(5, 120).min(avail_s).max(5),
    };
    let end_ms = start_ms.saturating_add(duration_s * 1000);

    let inferred = super::story_music::infer(project, start_ms, end_ms);
    if inferred.profile.id == "silence" && explicit_profile.is_none() && mood.is_none() {
        return Err(EditorError::invalid_input("剧本建议此处留白，请选择其他场次或手动指定配乐方向"));
    }
    let profile = explicit_profile.or_else(|| mood.is_none().then_some(inferred.profile.id));
    let default_mood = profile.and_then(find_scoring_profile).unwrap_or(inferred.profile).name;
    let (profile_spec, final_tension, pressure_prompt) =
        resolve_scoring_profile(profile, mood.unwrap_or(""), tension_override);
    let mood = mood.unwrap_or(default_mood);
    let speech_spans = dialogue_focus_spans(project);
    let markers_in_win: Vec<_> = project
        .markers
        .iter()
        .filter(|m| m.at_ms >= start_ms && m.at_ms <= end_ms)
        .collect();
    let shots_in_win: Vec<_> = project
        .last_analysis
        .as_ref()
        .map(|a| {
            a.shots
                .iter()
                .filter(|s| s.end_ms > start_ms && s.start_ms < end_ms)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let reference_bpm = params["reference_music_path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Path::new)
        .filter(|p| p.is_file())
        .and_then(|p| {
            let tools = super::ffmpeg::resolve_ffmpeg_tools().ok()?;
            super::music_align::extract_reference_music_bpm(&tools, p)
        });
    let bpm_hint = reference_bpm.or_else(|| project.last_rhythm.as_ref().and_then(|r| r.bpm));
    let pace_hint = if shots_in_win.len() >= (duration_s as usize / 2).max(4) {
        "快节奏凌厉切镜"
    } else if shots_in_win.len() <= 2 {
        "长镜头留白沉浸感"
    } else {
        "自然短剧叙事推进"
    };

    // Segment the window by dialogue intervals & markers to tell the model when to breathe vs swell.
    let mut split_pts: Vec<u64> = vec![start_ms, end_ms];
    for &(s, e) in &speech_spans {
        if e > start_ms && s < end_ms {
            split_pts.push(s.clamp(start_ms, end_ms));
            split_pts.push(e.clamp(start_ms, end_ms));
        }
    }
    for m in &markers_in_win {
        split_pts.push(m.at_ms);
    }
    split_pts.sort_unstable();
    split_pts.dedup();

    // Collapse micro-segments under 1.2s so the cue sheet reads cleanly for Seed Audio 1.5.
    let mut boundaries: Vec<u64> = vec![start_ms];
    for pt in split_pts.into_iter().skip(1) {
        if pt == end_ms {
            if let Some(&prev) = boundaries.last() {
                if pt.saturating_sub(prev) < 900 && boundaries.len() > 1 {
                    boundaries.pop();
                }
            }
            boundaries.push(pt);
        } else if pt.saturating_sub(*boundaries.last().unwrap()) >= 1_200 {
            boundaries.push(pt);
        }
    }
    if *boundaries.last().unwrap_or(&start_ms) < end_ms {
        boundaries.push(end_ms);
    }

    let fmt_s = |ms: u64| format!("{:.1}s", (ms.saturating_sub(start_ms)) as f64 / 1000.0);
    let mut cues: Vec<Value> = Vec::new();
    let mut cue_lines: Vec<String> = Vec::new();

    for win in boundaries.windows(2) {
        let a = win[0];
        let b = win[1];
        if b <= a {
            continue;
        }
        let has_speech = speech_spans.iter().any(|&(s, e)| a < e && s < b);
        let hit_marker = markers_in_win
            .iter()
            .find(|m| m.at_ms >= a && m.at_ms <= b)
            .map(|m| m.label.as_str());
        // 字幕只提供对白时间窗，不把台词作为配乐文案发送给上游。
        let direction = match (has_speech, hit_marker) {
            (true, Some(mk)) => format!(
                "对白伴奏让行（节拍转折「{mk}」）：收细中高频配器，保留低音铺底留出清晰人声空间"
            ),
            (true, None) => "对白垫乐：轻柔稳态铺底，控制高频瞬态密度".to_string(),
            (false, Some(mk)) => format!(
                "无对白高潮起势（锚点「{mk}」）：推高鼓点与主旋律张力，强化情绪翻转冲击"
            ),
            (false, None) => format!(
                "无对白画面呼吸区：适度抬升「{mood}」主乐器织体与律动感，填满转场情绪"
            ),
        };

        let label = format!("{}–{}｜{}", fmt_s(a), fmt_s(b), direction);
        cue_lines.push(label);
        cues.push(json!({
            "start_ms": a,
            "end_ms": b,
            "has_dialogue": has_speech,
            "marker": hit_marker,
            "direction": direction
        }));
    }

    let bpm_clause = bpm_hint
        .map(|b| format!("，基准速度约 {b:.1} BPM"))
        .unwrap_or_default();
    let (arrangement_voices, arrangement_line) = resolve_cue_arrangement(style, profile_spec.id);
    let guardrails = build_music_guardrails_clause(
        start_ms,
        profile_spec.id,
        final_tension,
        !speech_spans.is_empty(),
    );
    let header = format!(
        "请为短剧《{}》创作一段 {duration_s} 秒、风格为「{style}」、核心情绪为「{mood}」、配器模板「{}」的纯器乐影视配乐（纯器乐，全程无人声、无歌唱{bpm_clause}，配合{pace_hint}）：\n{arrangement_line}\n节奏与织体：目标脉搏 {} BPM。{}\n{pressure_prompt}\n{guardrails}\n混音约束：纯器乐，不要人声；对白期间压低中高频伴奏密度避让人声，句间呼吸区适度抬升织体。",
        project.name,
        profile_spec.name,
        profile_spec.tempo,
        profile_spec.texture
    );
    let mut prompt_text = format!("{header}\n{}", cue_lines.join("\n"));
    if prompt_text.chars().count() > 9800 {
        prompt_text = prompt_text.chars().take(9800).collect();
    }
    let char_count = prompt_text.chars().count();

    Ok(json!({
        "prompt_text": prompt_text,
        "start_ms": start_ms,
        "end_ms": end_ms,
        "duration_s": duration_s,
        "profile_id": profile_spec.id,
        "profile_name": profile_spec.name,
        "tension": final_tension,
        "target_tempo": profile_spec.tempo,
        "players": arrangement_voices,
        "genre_key": resolve_genre_key(style),
        "texture": profile_spec.texture,
        "bpm_hint": bpm_hint,
        "reference_bpm": reference_bpm,
        "shot_count": shots_in_win.len(),
        "cue_count": cues.len(),
        "cues": cues,
        "character_count": char_count
    }))
}

pub fn public_receipt_json(r: &ScoringJobReceipt) -> Value {
    json!({
        "job_id": r.job_id,
        "provider": r.provider,
        "model": r.model,
        "status": r.status,
        "prompt_preview": r.prompt_preview,
        "start_ms": r.start_ms,
        "duration_s": r.duration_s,
        "upstream_id": r.upstream_id,
        "log_id": r.log_id,
        "output_wav_path": r.output_wav_path,
        "imported_clip_id": r.imported_clip_id,
        "message": r.message,
        "created_at": r.created_at,
        "updated_at": r.updated_at
    })
}

fn validate_job_id(raw: &str) -> Result<String, EditorError> {
    let trimmed = raw.trim();
    if trimmed.len() < 8
        || trimmed.len() > 64
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(EditorError::invalid_input(
            "任务 ID 仅允许 8~64 位字母、数字、连字符或下划线",
        ));
    }
    Ok(trimmed.to_string())
}

fn write_receipt_atomic(path: &Path, receipt: &ScoringJobReceipt) -> Result<(), EditorError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建回执目录失败: {e}")))?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(receipt)
        .map_err(|e| EditorError::io_error(format!("序列化配乐回执失败: {e}")))?;
    fs::write(&tmp, body)
        .map_err(|e| EditorError::io_error(format!("写入配乐回执失败: {e}")))?;
    fs::rename(&tmp, path)
        .map_err(|e| EditorError::io_error(format!("提交配乐回执失败: {e}")))?;
    Ok(())
}

fn redact_secret(text: &str, secret: Option<&str>) -> String {
    match secret.filter(|s| !s.is_empty()) {
        Some(k) => text.replace(k, "[redacted]"),
        None => text.to_string(),
    }
}

fn curl_post_json_no_retry(
    url: &str,
    bearer_key: &str,
    body: &Value,
    timeout_secs: u64,
) -> Result<(u16, String, String), EditorError> {
    let escaped_key = bearer_key.replace('\\', "\\\\").replace('"', "\\\"");
    let cfg_stdin = format!(
        "request = \"POST\"\nurl = \"{url}\"\nheader = \"Authorization: Bearer {escaped_key}\"\nheader = \"Content-Type: application/json\"\n"
    );
    let body_bytes =
        serde_json::to_vec(body).map_err(|e| EditorError::io_error(format!("序列化载荷失败: {e}")))?;
    let tmp_body =
        std::env::temp_dir().join(format!("hm_ark_{}.json", stable_uuid("arkpost", &now_iso())));
    fs::write(&tmp_body, body_bytes)
        .map_err(|e| EditorError::io_error(format!("写入请求临时文件失败: {e}")))?;

    let mut cmd = make_command(Path::new("curl"));
    cmd.args([
        "-sS",
        "-i",
        "--max-time",
        &timeout_secs.to_string(),
        "-w",
        "\n__HM_HTTP_STATUS__:%{http_code}",
        "-K",
        "-",
        "--data-binary",
        &format!("@{}", tmp_body.display()),
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let res = (|| {
        let mut child = cmd
            .spawn()
            .map_err(|e| EditorError::io_error(format!("启动网络请求失败: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(cfg_stdin.as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| EditorError::io_error(format!("读取云端配乐响应失败: {e}")))?;
        if !out.status.success() {
            return Err(EditorError::io_error("云端配乐服务连接超时或中断"));
        }
        let raw = String::from_utf8_lossy(&out.stdout).to_string();
        let (head_and_body, status_str) = raw
            .rsplit_once("\n__HM_HTTP_STATUS__:")
            .unwrap_or((raw.as_str(), "500"));
        let code = status_str.trim().parse::<u16>().unwrap_or(500);
        let (headers_part, resp_body) = head_and_body
            .split_once("\r\n\r\n")
            .or_else(|| head_and_body.split_once("\n\n"))
            .unwrap_or(("", head_and_body));
        let log_id = headers_part
            .lines()
            .find_map(|line| {
                let lower = line.to_ascii_lowercase();
                if lower.starts_with("x-tt-logid:") || lower.starts_with("x-request-id:") {
                    line.split_once(':').map(|(_, v)| v.trim().to_string())
                } else {
                    None
                }
            })
            .unwrap_or_default();
        Ok((code, resp_body.to_string(), log_id))
    })();

    let _ = fs::remove_file(&tmp_body);
    res
}

fn download_signed_wav(download_url: &str, dest_wav: &Path) -> Result<(), EditorError> {
    let parsed = url::Url::parse(download_url)
        .map_err(|_| EditorError::invalid_input("方舟返回的音频下载地址格式无效"))?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(EditorError::invalid_input("方舟返回的音频下载地址不安全或缺少 HTTPS"));
    }

    // Never forward API key to signed media CDN.
    let cfg_stdin = format!("url = \"{download_url}\"\nheader = \"Accept: audio/wav,*/*\"\n");
    let tmp_wav = dest_wav.with_extension("wav.tmp");
    let mut cmd = make_command(Path::new("curl"));
    cmd.args(["-fsSL", "--max-time", "180", "-K", "-", "-o"])
        .arg(dunce::simplified(&tmp_wav))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let res = (|| {
        let mut child = cmd
            .spawn()
            .map_err(|e| EditorError::io_error(format!("启动音频下载失败: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(cfg_stdin.as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| EditorError::io_error(format!("下载云端配乐音频失败: {e}")))?;
        if !out.status.success() {
            return Err(EditorError::io_error("方舟配乐已完成，下载音频失败（可使用原任务 ID 取回）"));
        }
        let bytes = fs::read(&tmp_wav)
            .map_err(|e| EditorError::io_error(format!("读取下载 WAV 失败: {e}")))?;
        validate_wav_bytes(&bytes)?;
        fs::rename(&tmp_wav, dest_wav)
            .map_err(|e| EditorError::io_error(format!("保存 WAV 配乐失败: {e}")))?;
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp_wav);
    }
    res
}

fn build_seed_audio_payload(cfg: &ScoringConfig, params: &Value) -> Result<Value, EditorError> {
    let text = params["prompt"]
        .as_str()
        .or_else(|| params["text_prompt"].as_str())
        .map(str::trim)
        .unwrap_or("");
    let char_count = text.chars().count();
    if !(1..=10_000).contains(&char_count) {
        return Err(EditorError::invalid_input("配乐提示词长度必须在 1~10000 字符以内"));
    }

    let mut content: Vec<Value> = vec![json!({ "type": "text", "text": text })];
    let has_image = params["image_path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let audio_paths: Vec<String> = params["audio_paths"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    if has_image.is_some() && !audio_paths.is_empty() {
        return Err(EditorError::invalid_input("图片参考与音频参考不能同时混用"));
    }
    if audio_paths.len() > 6 {
        return Err(EditorError::invalid_input("最多支持 6 条音频参考素材"));
    }

    if let Some(img_p) = has_image {
        let raw = fs::read(img_p)
            .map_err(|e| EditorError::not_found(format!("读取参考图片失败 {img_p}: {e}")))?;
        if raw.is_empty() || raw.len() > 10 * 1024 * 1024 {
            return Err(EditorError::invalid_input("参考图片不能为空且不能超过 10 MB"));
        }
        let mime = if raw.starts_with(b"\x89PNG") {
            "image/png"
        } else if raw.starts_with(b"\xff\xd8") {
            "image/jpeg"
        } else if raw.starts_with(b"RIFF") {
            "image/webp"
        } else {
            return Err(EditorError::invalid_input("参考图片仅支持 PNG / JPEG / WebP"));
        };
        let b64 = base64_encode(&raw);
        content.push(json!({
            "type": "image_url",
            "image_url": { "url": format!("data:{mime};base64,{b64}") },
            "role": "reference_image"
        }));
    }

    for ap in audio_paths {
        let raw = fs::read(&ap)
            .map_err(|e| EditorError::not_found(format!("读取参考音频失败 {ap}: {e}")))?;
        if raw.is_empty() || raw.len() > 15 * 1024 * 1024 {
            return Err(EditorError::invalid_input("单条参考音频不能为空且不能超过 15 MB"));
        }
        let mime = if raw.starts_with(b"RIFF") && raw.get(8..12) == Some(b"WAVE") {
            "audio/wav"
        } else if raw.starts_with(b"ID3") || raw[0] == 0xFF {
            "audio/mpeg"
        } else {
            return Err(EditorError::invalid_input("参考音频仅支持 WAV 或 MP3"));
        };
        let b64 = base64_encode(&raw);
        content.push(json!({
            "type": "audio_url",
            "audio_url": { "url": format!("data:{mime};base64,{b64}") },
            "role": "reference_audio"
        }));
    }

    Ok(json!({
        "model": resolve_ark_model(cfg),
        "content": content,
        "output_format": "wav",
        "audio_config": {
            "sample_rate": 44100,
            "speech_rate": 0,
            "loudness_rate": 0,
            "pitch_rate": 0
        },
        "watermark": false
    }))
}

fn download_cloud_audio_to_wav(
    tools: &FfmpegTools,
    auth: &ResolvedHuimengAuth,
    download_url: &str,
    dest_wav: &Path,
) -> Result<(), EditorError> {
    let tmp_raw = dest_wav.with_extension("raw.tmp");
    let tmp_wav = dest_wav.with_extension("wav.tmp");

    let res = (|| {
        huimeng_download_to_file_sync(
            auth,
            download_url,
            &tmp_raw,
            Some(MAX_WAV_BYTES),
            180,
            None,
        )?;
        let raw_bytes = fs::read(&tmp_raw)
            .map_err(|e| EditorError::io_error(format!("读取下载音频失败: {e}")))?;
        if raw_bytes.len() > MAX_WAV_BYTES as usize {
            return Err(EditorError::io_error("下载音频超出大小上限"));
        }
        if raw_bytes.len() >= 12 && &raw_bytes[0..4] == b"RIFF" && &raw_bytes[8..12] == b"WAVE" {
            validate_wav_bytes(&raw_bytes)?;
            fs::rename(&tmp_raw, dest_wav)
                .map_err(|e| EditorError::io_error(format!("保存 WAV 配乐失败: {e}")))?;
            return Ok(());
        }
        let conv = make_command(&tools.ffmpeg_bin)
            .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(dunce::simplified(&tmp_raw))
            .args(["-vn", "-ac", "2", "-ar", "48000", "-c:a", "pcm_s16le"])
            .arg(dunce::simplified(&tmp_wav))
            .output()
            .map_err(|e| EditorError::io_error(format!("转码云端配乐失败: {e}")))?;
        if !conv.status.success() {
            return Err(EditorError::io_error("云端配乐转码 WAV 失败"));
        }
        let wav_bytes = fs::read(&tmp_wav)
            .map_err(|e| EditorError::io_error(format!("读取转码 WAV 失败: {e}")))?;
        validate_wav_bytes(&wav_bytes)?;
        fs::rename(&tmp_wav, dest_wav)
            .map_err(|e| EditorError::io_error(format!("保存 WAV 配乐失败: {e}")))?;
        Ok(())
    })();

    let _ = fs::remove_file(&tmp_raw);
    if res.is_err() {
        let _ = fs::remove_file(&tmp_wav);
    }
    res
}

fn submit_huimeng_cloud_scoring_job(
    jobs_dir: &Path,
    tools: &FfmpegTools,
    project_opt: Option<&mut ProjectFile>,
    _cfg: &ScoringConfig,
    params: &Value,
    dry_run: bool,
) -> Result<Value, EditorError> {
    let auth = resolve_huimeng_auth();
    submit_huimeng_cloud_scoring_job_with_auth(jobs_dir, tools, project_opt, &auth, params, dry_run)
}

fn submit_huimeng_cloud_scoring_job_with_auth(
    jobs_dir: &Path,
    tools: &FfmpegTools,
    mut project_opt: Option<&mut ProjectFile>,
    auth: &ResolvedHuimengAuth,
    params: &Value,
    dry_run: bool,
) -> Result<Value, EditorError> {
    let prompt_str = params["prompt"]
        .as_str()
        .or_else(|| params["text_prompt"].as_str())
        .map(str::trim)
        .unwrap_or("");
    if prompt_str.is_empty() || prompt_str.chars().count() > 3000 {
        return Err(EditorError::invalid_input("配乐提示词长度必须在 1~3000 字符以内"));
    }
    let duration_s = params["duration_s"].as_u64().unwrap_or(30);
    if !(2..=30).contains(&duration_s) {
        return Err(EditorError::invalid_input("慧梦云端配乐单段时长须为 2–30 秒"));
    }
    let fp_payload = json!({
        "provider": "huimeng_cloud",
        "prompt": prompt_str,
        "duration_s": duration_s,
    });
    let fingerprint = hex::encode(Sha256::digest(serde_json::to_string(&fp_payload).unwrap_or_default().as_bytes()));
    let job_id = if let Some(explicit) = params["job_id"].as_str().filter(|s| !s.trim().is_empty()) {
        validate_job_id(explicit)?
    } else {
        stable_uuid("hm_score_job", &fingerprint)
    };
    let has_auth = auth.is_authenticated();
    if dry_run {
        return Ok(json!({
            "dry_run": true,
            "provider": "huimeng_cloud",
            "job_id": job_id,
            "duration_s": duration_s,
            "fingerprint_prefix": &fingerprint[..12],
            "prompt_chars": prompt_str.chars().count(),
            "base_url": auth.base_url,
            "has_api_key": has_auth,
            "auth_source": auth.source_label()
        }));
    }

    let receipt_path = jobs_dir.join(format!("{job_id}.json"));
    let wav_path = jobs_dir.join(format!("{job_id}.wav"));
    let auto_import = params["auto_import"].as_bool().unwrap_or(false);
    let recover_download = params["recover_download"].as_bool().unwrap_or(true);
    let start_ms = params["start_ms"].as_u64().unwrap_or(0);

    let mut receipt: ScoringJobReceipt;
    let resume_task_id: Option<String>;

    if receipt_path.is_file() {
        let raw = fs::read_to_string(&receipt_path)
            .map_err(|e| EditorError::io_error(format!("读取已有配乐回执失败: {e}")))?;
        receipt = serde_json::from_str(&raw)
            .map_err(|e| EditorError::io_error(format!("解析配乐回执失败: {e}")))?;
        if receipt.fingerprint != fingerprint {
            return Err(EditorError::new(
                "JOB_ID_CONFLICT",
                409,
                "任务 ID 已存在且与原提示词/参数不一致，已拒绝重复提交",
            ));
        }
        if receipt.status == "done" {
            return Ok(json!({
                "idempotent_hit": true,
                "receipt": public_receipt_json(&receipt)
            }));
        }
        if receipt.status == "download_pending" && recover_download {
            if let Some(ref dl_url) = receipt.download_url.clone() {
                match download_cloud_audio_to_wav(tools, auth, dl_url, &wav_path) {
                    Ok(()) => {
                        receipt.status = "done".to_string();
                        receipt.download_url = None;
                        receipt.output_wav_path = Some(dunce::simplified(&wav_path).display().to_string());
                        receipt.message = None;
                        receipt.updated_at = now_iso();
                        write_receipt_atomic(&receipt_path, &receipt)?;
                    }
                    Err(err) => {
                        let secret = auth.current_bearer();
                        receipt.message = Some(redact_secret(&err.message, secret.as_deref()));
                        receipt.updated_at = now_iso();
                        write_receipt_atomic(&receipt_path, &receipt)?;
                    }
                }
            }
            return Ok(json!({
                "idempotent_hit": true,
                "receipt": public_receipt_json(&receipt)
            }));
        }
        if receipt.status == "running" {
            if let Some(ref tid) = receipt.upstream_id {
                resume_task_id = Some(tid.clone());
            } else {
                return Ok(json!({
                    "idempotent_hit": true,
                    "receipt": public_receipt_json(&receipt)
                }));
            }
        } else {
            return Ok(json!({
                "idempotent_hit": true,
                "receipt": public_receipt_json(&receipt)
            }));
        }
    } else {
        if !has_auth {
            return Err(EditorError::invalid_input(
                "未登录慧梦账号，请先在客户端登录或运行 huimeng login 授权",
            ));
        }
        let status = fetch_huimeng_cloud_score_status_with_auth(auth);
        if !status.available {
            return Err(EditorError::new("CLOUD_SCORE_UNAVAILABLE", 503, status.message));
        }
        let now = now_iso();
        receipt = ScoringJobReceipt {
            job_id: job_id.clone(),
            provider: "huimeng_cloud".to_string(),
            model: status.mode_name.unwrap_or_else(|| "Seed-Audio 1.5".to_string()),
            status: "running".to_string(),
            fingerprint,
            prompt_preview: prompt_str.chars().take(160).collect(),
            start_ms,
            duration_s,
            upstream_id: None,
            log_id: None,
            download_url: None,
            output_wav_path: None,
            imported_clip_id: None,
            message: None,
            series_key: params["series_key"].as_str().map(str::to_string),
            palette_hash: params["palette_hash"].as_str().map(str::to_string),
            profile_id: params["profile_id"].as_str().map(str::to_string),
            tension: params["tension"].as_str().map(str::to_string),
            title: params["title"].as_str().map(str::to_string),
            created_at: now.clone(),
            updated_at: now,
        };
        write_receipt_atomic(&receipt_path, &receipt)?;

        let max_credits = compute_huimeng_score_max_credits(
            params["max_credits"].as_f64(),
            status.credits_per_second,
            status.max_seconds as u64,
            duration_s,
        );
        let post_path = match &auth.kind {
            HuimengAuthKind::AccountSession { .. } => "/api/v1/generate/score",
            HuimengAuthKind::CliApiKey => "/api/v1/open/generate/score",
            HuimengAuthKind::None => unreachable!(),
        };
        let payload = json!({
            "prompt": prompt_str,
            "duration_s": duration_s,
            "client_request_id": job_id,
            "max_credits": max_credits,
        });
        let secret_for_redact = auth.current_bearer().unwrap_or_default();
        match huimeng_json_request_sync(auth, "POST", post_path, Some(&payload), 60, None) {
            Ok(resp) => {
                if !resp.request_id.is_empty() {
                    receipt.log_id = Some(resp.request_id);
                }
                if (200..300).contains(&resp.status) {
                    let val: Value = serde_json::from_str(&resp.body).unwrap_or_default();
                    let task_id = val["task_id"].as_str().unwrap_or("").to_string();
                    if task_id.is_empty() {
                        receipt.status = "uncertain".to_string();
                        receipt.message = Some("慧梦云端未返回任务 ID，未自动重试。".to_string());
                        receipt.updated_at = now_iso();
                        write_receipt_atomic(&receipt_path, &receipt)?;
                        return Ok(json!({ "idempotent_hit": false, "receipt": public_receipt_json(&receipt) }));
                    }
                    receipt.upstream_id = Some(task_id.clone());
                    receipt.updated_at = now_iso();
                    write_receipt_atomic(&receipt_path, &receipt)?;
                    resume_task_id = Some(task_id);
                } else if resp.status >= 500 || resp.status == 408 {
                    receipt.status = "uncertain".to_string();
                    receipt.message = Some(format!(
                        "慧梦云端配乐返回 HTTP {}，为避免重复计费未自动重试",
                        resp.status
                    ));
                    receipt.updated_at = now_iso();
                    write_receipt_atomic(&receipt_path, &receipt)?;
                    return Ok(json!({ "idempotent_hit": false, "receipt": public_receipt_json(&receipt) }));
                } else if resp.status == 401
                    && matches!(auth.kind, HuimengAuthKind::AccountSession { .. })
                {
                    let _ = fs::remove_file(&receipt_path);
                    return Err(EditorError::new(
                        "AUTH_EXPIRED",
                        401,
                        "登录状态已过期，请重新登录慧梦账号",
                    ));
                } else {
                    let secret_now = auth.current_bearer().unwrap_or(secret_for_redact);
                    receipt.status = "failed".to_string();
                    receipt.message = Some(match extract_public_error_hint(&resp.body, &secret_now) {
                        Some(hint) => format!("慧梦云端配乐提交失败（HTTP {}）：{hint}", resp.status),
                        None => format!("慧梦云端配乐提交失败（HTTP {}）", resp.status),
                    });
                    receipt.updated_at = now_iso();
                    write_receipt_atomic(&receipt_path, &receipt)?;
                    return Ok(json!({ "idempotent_hit": false, "receipt": public_receipt_json(&receipt) }));
                }
            }
            Err(err) if err.code == "AUTH_EXPIRED" => {
                // 鉴权失败在服务端受理前就被拒，绝不会产生扣费；删除未提交回执以便重新登录后沿用原 job_id 重试。
                let _ = fs::remove_file(&receipt_path);
                return Err(EditorError::new(
                    "AUTH_EXPIRED",
                    401,
                    "登录状态已过期，请重新登录慧梦账号",
                ));
            }
            Err(err) => {
                let secret_now = auth.current_bearer().unwrap_or(secret_for_redact);
                receipt.status = "uncertain".to_string();
                receipt.message = Some(redact_secret(
                    &format!("{}；未自动重提交，任务 ID: {job_id}", err.message),
                    Some(&secret_now),
                ));
                receipt.updated_at = now_iso();
                write_receipt_atomic(&receipt_path, &receipt)?;
                return Ok(json!({ "idempotent_hit": false, "receipt": public_receipt_json(&receipt) }));
            }
        }
    }

    if let Some(task_id) = resume_task_id {
        if !auth.is_authenticated() {
            return Err(EditorError::invalid_input(
                "未登录慧梦账号，无法继续轮询任务",
            ));
        }
        let query_path = match &auth.kind {
            HuimengAuthKind::AccountSession { .. } => format!("/api/v1/generate/query/{task_id}"),
            HuimengAuthKind::CliApiKey => format!("/api/v1/open/generate/query/{task_id}"),
            HuimengAuthKind::None => unreachable!(),
        };
        let mut final_url: Option<String> = None;
        let mut auth_expired = false;
        for _ in 0..90 {
            let qresp = match huimeng_json_request_sync(auth, "GET", &query_path, None, 10, None) {
                Ok(v) => v,
                Err(err) if err.code == "AUTH_EXPIRED" => {
                    auth_expired = true;
                    break;
                }
                Err(_) => {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    continue;
                }
            };
            if qresp.status == 401 {
                auth_expired = true;
                break;
            }
            if !(200..300).contains(&qresp.status) {
                std::thread::sleep(std::time::Duration::from_secs(2));
                continue;
            }
            let qv: Value = serde_json::from_str(&qresp.body).unwrap_or_default();
            let st = qv["status"].as_str().unwrap_or("").to_ascii_lowercase();
            if matches!(st.as_str(), "completed" | "success" | "succeeded") {
                if let Some(u) = qv["result_url"].as_str().filter(|s| !s.is_empty()) {
                    final_url = Some(u.to_string());
                    break;
                }
            } else if matches!(st.as_str(), "failed" | "error" | "cancelled") {
                receipt.status = "failed".to_string();
                receipt.message = Some("慧梦云端配乐生成失败，请稍后重试".to_string());
                receipt.updated_at = now_iso();
                write_receipt_atomic(&receipt_path, &receipt)?;
                return Ok(json!({ "idempotent_hit": false, "receipt": public_receipt_json(&receipt) }));
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }

        if let Some(dl_url) = final_url {
            receipt.download_url = Some(dl_url.clone());
            receipt.status = "download_pending".to_string();
            receipt.updated_at = now_iso();
            write_receipt_atomic(&receipt_path, &receipt)?;
            match download_cloud_audio_to_wav(tools, auth, &dl_url, &wav_path) {
                Ok(()) => {
                    receipt.status = "done".to_string();
                    receipt.download_url = None;
                    receipt.output_wav_path = Some(dunce::simplified(&wav_path).display().to_string());
                    receipt.message = None;
                }
                Err(err) => {
                    let secret_now = auth.current_bearer();
                    receipt.message = Some(redact_secret(&err.message, secret_now.as_deref()));
                }
            }
            receipt.updated_at = now_iso();
            write_receipt_atomic(&receipt_path, &receipt)?;
        } else {
            receipt.message = Some(if auth_expired {
                "登录状态已过期，请重新登录后使用相同任务 ID 续查结果（不会重复计费）"
                    .to_string()
            } else {
                "云端配乐仍在处理中，稍后使用相同任务 ID 可续查结果（不会重复计费）".to_string()
            });
            receipt.updated_at = now_iso();
            write_receipt_atomic(&receipt_path, &receipt)?;
        }
    }

    if receipt.status == "done" && auto_import {
        if let Some(proj) = project_opt.as_deref_mut() {
            let import_res = import_scoring_job_in_dir(
                jobs_dir,
                tools,
                proj,
                &json!({
                    "job_id": receipt.job_id,
                    "track_id": params["track_id"].as_str().unwrap_or("a3"),
                    "start_ms": receipt.start_ms
                }),
            )?;
            if let Some(cid) = import_res["clip"]["clip_id"].as_str() {
                receipt.imported_clip_id = Some(cid.to_string());
                receipt.updated_at = now_iso();
                write_receipt_atomic(&receipt_path, &receipt)?;
            }
        }
    }

    Ok(json!({
        "idempotent_hit": false,
        "receipt": public_receipt_json(&receipt)
    }))
}

pub fn submit_scoring_job_in_dir(
    jobs_dir: &Path,
    tools: &FfmpegTools,
    mut project_opt: Option<&mut ProjectFile>,
    cfg: &ScoringConfig,
    params: &Value,
) -> Result<Value, EditorError> {
    let explicit_provider = params["provider"].as_str();
    let dry_run = params["dry_run"].as_bool().unwrap_or(false);
    let ark_ready = resolve_ark_key(cfg).is_some();
    let chosen_provider = match explicit_provider.or(cfg.provider.as_deref()).map(str::trim).filter(|s| !s.is_empty()) {
        Some("huimeng_cloud") => "huimeng_cloud".to_string(),
        Some("volc_ark") => "volc_ark".to_string(),
        _ => {
            if dry_run && !ark_ready {
                if resolve_huimeng_auth().is_authenticated() {
                    "huimeng_cloud".to_string()
                } else {
                    "volc_ark".to_string()
                }
            } else {
                let hm_ready = {
                    let s = fetch_huimeng_cloud_score_status(cfg);
                    s.available && s.has_api_key
                };
                select_score_provider(cfg, explicit_provider, hm_ready, ark_ready)
            }
        }
    };
    if chosen_provider == "huimeng_cloud" {
        return submit_huimeng_cloud_scoring_job(jobs_dir, tools, project_opt, cfg, params, dry_run);
    }

    let body = build_seed_audio_payload(cfg, params)?;
    let canon_json = serde_json::to_string(&body)
        .map_err(|e| EditorError::io_error(format!("计算载荷摘要失败: {e}")))?;
    let fingerprint = hex::encode(Sha256::digest(canon_json.as_bytes()));

    let job_id = if let Some(explicit) = params["job_id"].as_str().filter(|s| !s.trim().is_empty()) {
        validate_job_id(explicit)?
    } else {
        stable_uuid("seed_audio_job", &fingerprint)
    };

    let model_name = resolve_ark_model(cfg);
    let endpoint = resolve_ark_endpoint(cfg);
    let maybe_key = resolve_ark_key(cfg);

    if dry_run {
        let ref_count = body["content"].as_array().map(|a| a.len().saturating_sub(1)).unwrap_or(0);
        let text = params["prompt"]
            .as_str()
            .or_else(|| params["text_prompt"].as_str())
            .unwrap_or("")
            .trim();
        return Ok(json!({
            "dry_run": true,
            "job_id": job_id,
            "model": model_name,
            "fingerprint_prefix": &fingerprint[..12],
            "prompt_chars": text.chars().count(),
            "reference_count": ref_count,
            "endpoint": endpoint,
            "has_api_key": maybe_key.is_some()
        }));
    }

    let receipt_path = jobs_dir.join(format!("{job_id}.json"));
    let wav_path = jobs_dir.join(format!("{job_id}.wav"));
    let recover_download = params["recover_download"].as_bool().unwrap_or(true);
    let auto_import = params["auto_import"].as_bool().unwrap_or(false);

    if receipt_path.is_file() {
        let raw = fs::read_to_string(&receipt_path)
            .map_err(|e| EditorError::io_error(format!("读取已有配乐回执失败: {e}")))?;
        let mut existing: ScoringJobReceipt = serde_json::from_str(&raw)
            .map_err(|e| EditorError::io_error(format!("解析配乐回执失败: {e}")))?;

        if existing.fingerprint != fingerprint {
            return Err(EditorError::new(
                "JOB_ID_CONFLICT",
                409,
                "任务 ID 已存在且与原提示词/参数不一致，已拒绝重复提交",
            ));
        }

        if existing.status == "done" {
            return Ok(json!({
                "idempotent_hit": true,
                "receipt": public_receipt_json(&existing)
            }));
        }

        if existing.status == "download_pending" && recover_download {
            if let Some(ref dl_url) = existing.download_url.clone() {
                match download_signed_wav(dl_url, &wav_path) {
                    Ok(()) => {
                        existing.status = "done".to_string();
                        existing.download_url = None;
                        existing.output_wav_path =
                            Some(dunce::simplified(&wav_path).display().to_string());
                        existing.message = None;
                        existing.updated_at = now_iso();
                        write_receipt_atomic(&receipt_path, &existing)?;
                    }
                    Err(err) => {
                        existing.message = Some(redact_secret(&err.message, maybe_key.as_deref()));
                        existing.updated_at = now_iso();
                        write_receipt_atomic(&receipt_path, &existing)?;
                    }
                }
            }
            return Ok(json!({
                "idempotent_hit": true,
                "receipt": public_receipt_json(&existing)
            }));
        }

        // Never auto-retry failed, uncertain, or running paid API submissions.
        return Ok(json!({
            "idempotent_hit": true,
            "receipt": public_receipt_json(&existing)
        }));
    }

    let api_key = maybe_key.ok_or_else(|| {
        EditorError::invalid_input("请先配置方舟 Seed Audio 1.5 API Key（或设置 VOLC_ARK_API_KEY）")
    })?;

    let prompt_str = params["prompt"]
        .as_str()
        .or_else(|| params["text_prompt"].as_str())
        .unwrap_or("")
        .trim();
    let prompt_preview: String = prompt_str.chars().take(160).collect();
    let start_ms = params["start_ms"].as_u64().unwrap_or(0);
    let duration_s = params["duration_s"].as_u64().unwrap_or(30);
    let now = now_iso();

    let mut receipt = ScoringJobReceipt {
        job_id: job_id.clone(),
        provider: "seed_audio_1_5".to_string(),
        model: model_name,
        status: "running".to_string(),
        fingerprint,
        prompt_preview,
        start_ms,
        duration_s,
        upstream_id: None,
        log_id: None,
        download_url: None,
        output_wav_path: None,
        imported_clip_id: None,
        message: None,
        series_key: params["series_key"].as_str().map(str::to_string),
        palette_hash: params["palette_hash"].as_str().map(str::to_string),
        profile_id: params["profile_id"].as_str().map(str::to_string),
        tension: params["tension"].as_str().map(str::to_string),
        title: params["title"].as_str().map(str::to_string),
        created_at: now.clone(),
        updated_at: now,
    };
    write_receipt_atomic(&receipt_path, &receipt)?;

    match curl_post_json_no_retry(&endpoint, &api_key, &body, 180) {
        Ok((code, resp_body, log_id)) => {
            if !log_id.is_empty() {
                receipt.log_id = Some(log_id);
            }
            if (200..300).contains(&code) {
                let val: Value = serde_json::from_str(&resp_body).unwrap_or_default();
                let upstream_id = val["id"].as_str().unwrap_or("").to_string();
                let dl_url = val["content"]["audios"][0]["url"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                if upstream_id.is_empty() || dl_url.is_empty() {
                    receipt.status = "uncertain".to_string();
                    receipt.message = Some(
                        "云端配乐已响应但未返回完整音轨下载地址，未自动重试。".to_string(),
                    );
                    receipt.updated_at = now_iso();
                    write_receipt_atomic(&receipt_path, &receipt)?;
                } else {
                    receipt.upstream_id = Some(upstream_id);
                    receipt.download_url = Some(dl_url.clone());
                    receipt.status = "download_pending".to_string();
                    receipt.updated_at = now_iso();
                    write_receipt_atomic(&receipt_path, &receipt)?;

                    match download_signed_wav(&dl_url, &wav_path) {
                        Ok(()) => {
                            receipt.status = "done".to_string();
                            receipt.download_url = None;
                            receipt.output_wav_path =
                                Some(dunce::simplified(&wav_path).display().to_string());
                            receipt.message = None;
                            receipt.updated_at = now_iso();
                            write_receipt_atomic(&receipt_path, &receipt)?;
                        }
                        Err(err) => {
                            receipt.message =
                                Some(redact_secret(&err.message, Some(&api_key)));
                            receipt.updated_at = now_iso();
                            write_receipt_atomic(&receipt_path, &receipt)?;
                        }
                    }
                }
            } else if code >= 500 || code == 408 {
                receipt.status = "uncertain".to_string();
                receipt.message = Some(format!(
                    "云端配乐接口返回 HTTP {code}，为避免重复计费未自动重试，请凭任务 ID 核对"
                ));
                receipt.updated_at = now_iso();
                write_receipt_atomic(&receipt_path, &receipt)?;
            } else {
                receipt.status = "failed".to_string();
                receipt.message = Some(format!(
                    "Seed Audio HTTP {code}：请检查模型权限、参数或额度（未自动重试）"
                ));
                receipt.updated_at = now_iso();
                write_receipt_atomic(&receipt_path, &receipt)?;
            }
        }
        Err(err) => {
            receipt.status = "uncertain".to_string();
            receipt.message = Some(redact_secret(
                &format!(
                    "{}；为避免重复计费未自动重提交，任务 ID: {job_id}",
                    err.message
                ),
                Some(&api_key),
            ));
            receipt.updated_at = now_iso();
            write_receipt_atomic(&receipt_path, &receipt)?;
        }
    }

    if receipt.status == "done" && auto_import {
        if let Some(proj) = project_opt.as_deref_mut() {
            let import_res = import_scoring_job_in_dir(
                jobs_dir,
                tools,
                proj,
                &json!({
                    "job_id": receipt.job_id,
                    "track_id": params["track_id"].as_str().unwrap_or("a3"),
                    "start_ms": receipt.start_ms
                }),
            )?;
            if let Some(cid) = import_res["clip"]["clip_id"].as_str() {
                receipt.imported_clip_id = Some(cid.to_string());
                receipt.updated_at = now_iso();
                write_receipt_atomic(&receipt_path, &receipt)?;
            }
        }
    }

    Ok(json!({
        "idempotent_hit": false,
        "receipt": public_receipt_json(&receipt)
    }))
}

pub fn submit_scoring_job(
    tools: &FfmpegTools,
    project_opt: Option<&mut ProjectFile>,
    params: &Value,
) -> Result<Value, EditorError> {
    let dir = scoring_jobs_dir()?;
    let cfg = load_scoring_config();
    submit_scoring_job_in_dir(&dir, tools, project_opt, &cfg, params)
}

const EPISODE_ACT_TEMPLATES: &[(&str, &str, &str)] = &[
    ("vigilance", "开场定调・肃杀铺垫", "tense"),
    ("suspense", "局势展开・暗流涌动", "uneasy"),
    ("standoff", "矛盾升级・试探对峙", "tense"),
    ("ambush", "危机迫近・紧张压迫", "acute"),
    ("reversal", "冲突反转・高潮爆发", "acute"),
    ("resolve", "余波承压・坚定蓄势", "tense"),
    ("quiet", "尾声收束・悬念留白", "calm"),
];

fn tension_label_zh(tension: &str) -> &'static str {
    match tension {
        "calm" => "舒缓克制",
        "uneasy" => "暗流悬置",
        "acute" => "高压爆发",
        _ => "紧凑推进",
    }
}

fn intensity_to_tension(intensity: u8) -> &'static str {
    if intensity <= 25 {
        "calm"
    } else if intensity <= 50 {
        "uneasy"
    } else if intensity >= 78 {
        "acute"
    } else {
        "tense"
    }
}

fn build_cohesive_cue_prompt(
    title: &str,
    palette_line: &str,
    profile: &ScoringProfileSpec,
    tension: &str,
    start_ms: u64,
    duration_s: u64,
    reason: &str,
    part_note: Option<&str>,
) -> String {
    let (_, arrangement_line) = resolve_cue_arrangement(palette_line, profile.id);
    let guardrails = build_music_guardrails_clause(start_ms, profile.id, tension, true);
    let mut parts = vec![format!(
        "为短剧创作约 {duration_s} 秒的纯器乐背景音乐（仅器乐，无人声、无对白、无歌声）。主题：{palette_line}；本段剧情：{title}；情绪风格：「{}」；戏剧张力：{}。",
        profile.name,
        tension_label_zh(tension)
    )];
    parts.push(format!("{arrangement_line}目标脉搏：{} BPM。", profile.tempo));
    parts.push(format!("织体推进：{}", profile.texture));
    if !reason.trim().is_empty() {
        parts.push(format!("叙事重点：{}。", reason.trim()));
    }
    if let Some(note) = part_note {
        parts.push(note.to_string());
    }
    if !guardrails.is_empty() {
        parts.push(guardrails);
    }
    parts.push("全集保持统一调式、核心主奏乐器与混音空间；乐句结构工整，尾拍自然留韵不断崖，适合同场无缝衔接延展。混音约束：给对白留出空间。".to_string());
    parts.join("")
}

fn tension_from_zh(label: &str) -> &'static str {
    match label.trim() {
        "舒缓克制" => "calm",
        "暗流悬置" => "uneasy",
        "高压爆发" => "acute",
        _ => "tense",
    }
}

fn palette_digest(palette_line: &str) -> String {
    hex::encode(Sha256::digest(palette_line.trim().as_bytes()))[..16].to_string()
}

fn normalize_series_name(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    for marker in ["第", "EP", "Ep", "ep", "eP"] {
        if let Some(pos) = s.find(marker) {
            let tail = &s[pos + marker.len()..];
            let starts_num = tail.chars().skip_while(|c| *c == ' ' || *c == '_' || *c == '-').next().is_some_and(|c| c.is_ascii_digit());
            if starts_num && pos > 0 {
                // 仅在包含「集」或前缀为 ep 时截断集号后缀。
                if marker != "第" || tail.contains('集') {
                    s.truncate(pos);
                    break;
                }
            }
        }
    }
    for suffix in ["_自动精剪", "_大师级", "_整集", "·"] {
        if let Some(pos) = s.find(suffix) {
            if pos > 0 {
                s.truncate(pos);
            }
        }
    }
    let cleaned = s.trim_matches(|c: char| c.is_whitespace() || c == '_' || c == '-' || c == '·' || c == '.');
    if cleaned.is_empty() {
        raw.trim().chars().take(48).collect()
    } else {
        cleaned.chars().take(48).collect()
    }
}

pub fn derive_series_key(project: &ProjectFile, params: &Value) -> String {
    if let Some(explicit) = params["series_key"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return explicit.chars().take(64).collect();
    }
    if let Some(ref b) = project.cloud_binding {
        if b.project_id > 0 {
            return format!("cloud_project_{}", b.project_id);
        }
    }
    if let Some(ctx) = super::script_context::current(project) {
        if !ctx.source_name.trim().is_empty() {
            return normalize_series_name(&ctx.source_name);
        }
    }
    normalize_series_name(&project.name)
}

fn motif_bank_file_path(jobs_dir: &Path, series_key: &str) -> PathBuf {
    let key_hash = hex::encode(Sha256::digest(series_key.as_bytes()));
    jobs_dir.join("motif_bank").join(format!("bank_{}.json", &key_hash[..16]))
}

fn save_motif_bank_entry(jobs_dir: &Path, entry: MotifBankEntry) {
    let path = motif_bank_file_path(jobs_dir, &entry.series_key);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut bank = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<MotifBankFile>(&s).ok())
        .unwrap_or_else(|| MotifBankFile {
            series_key: entry.series_key.clone(),
            entries: Vec::new(),
        });
    if bank.entries.iter().any(|e| e.job_id == entry.job_id) {
        return;
    }
    bank.entries.push(entry);
    if let Ok(bytes) = serde_json::to_vec_pretty(&bank) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

fn parse_legacy_receipt_meta(preview: &str) -> Option<(String, String, String, String)> {
    let theme = preview.split_once("主题：")?.1.split_once("；本段剧情：")?.0.trim().to_string();
    let title = preview
        .split_once("；本段剧情：")?
        .1
        .split_once("；情绪风格：")?
        .0
        .trim()
        .to_string();
    let prof_name = preview.split_once("情绪风格：「")?.1.split_once("」")?.0.trim();
    let profile = scoring_profiles().iter().find(|p| p.name == prof_name)?;
    let tension_zh = preview
        .split_once("戏剧张力：")
        .and_then(|(_, rest)| rest.split_once('。'))
        .map(|(t, _)| t)
        .unwrap_or("紧凑推进");
    Some((palette_digest(&theme), profile.id.to_string(), tension_from_zh(tension_zh).to_string(), title))
}

fn load_series_motif_bank(
    jobs_dir: &Path,
    series_key: &str,
    palette_hash: &str,
) -> Vec<MotifBankEntry> {
    let mut entries: Vec<MotifBankEntry> = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    let bank_path = motif_bank_file_path(jobs_dir, series_key);
    if let Ok(raw) = fs::read_to_string(&bank_path) {
        if let Ok(bank) = serde_json::from_str::<MotifBankFile>(&raw) {
            for e in bank.entries {
                if e.palette_hash == palette_hash
                    && Path::new(&e.wav_path).is_file()
                    && seen_ids.insert(e.job_id.clone())
                {
                    entries.push(e);
                }
            }
        }
    }

    // 兼容扫描历史回执：已带显式标签或可从 prompt_preview 反推主题与情绪风格的 WAV 立即可复用。
    if let Ok(rd) = fs::read_dir(jobs_dir) {
        for item in rd.flatten() {
            let p = item.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&p) else { continue };
            let Ok(r) = serde_json::from_str::<ScoringJobReceipt>(&raw) else { continue };
            if r.status != "done" || seen_ids.contains(&r.job_id) {
                continue;
            }
            let Some(wav_path) = r.output_wav_path.as_deref().filter(|w| Path::new(w).is_file()) else {
                continue;
            };
            let (rec_pal, rec_prof, rec_tension, rec_title) = match (r.palette_hash.as_deref(), r.profile_id.as_deref()) {
                (Some(ph), Some(pf)) => (
                    ph.to_string(),
                    pf.to_string(),
                    r.tension.clone().unwrap_or_else(|| "tense".to_string()),
                    r.title.clone().unwrap_or_else(|| r.job_id.clone()),
                ),
                _ => match parse_legacy_receipt_meta(&r.prompt_preview) {
                    Some(parsed) => parsed,
                    None => continue,
                },
            };
            if rec_pal != palette_hash {
                continue;
            }
            if let Some(ref rs) = r.series_key {
                if rs != series_key && rec_pal != palette_hash {
                    continue;
                }
            }
            seen_ids.insert(r.job_id.clone());
            entries.push(MotifBankEntry {
                job_id: r.job_id,
                series_key: r.series_key.unwrap_or_else(|| series_key.to_string()),
                palette_hash: rec_pal,
                profile_id: rec_prof,
                tension: rec_tension,
                title: rec_title,
                wav_path: wav_path.to_string(),
                duration_ms: r.duration_s.max(2) * 1000,
                created_at: r.created_at,
            });
        }
    }

    entries.sort_by(|a, b| b.duration_ms.cmp(&a.duration_ms).then_with(|| b.job_id.cmp(&a.job_id)));
    entries
}

fn profile_fallbacks(profile_id: &str) -> &'static [&'static str] {
    match profile_id {
        "ambush" => &["chase", "reversal", "standoff"],
        "chase" => &["ambush", "reversal", "standoff"],
        "vigilance" => &["suspense", "standoff"],
        "standoff" => &["suspense", "vigilance", "reversal"],
        "suspense" => &["vigilance", "standoff"],
        "reversal" => &["ambush", "chase", "standoff"],
        "resolve" => &["lament", "quiet", "epic"],
        "lament" => &["resolve", "quiet"],
        "quiet" => &["lament", "resolve", "daily"],
        "daily" => &["lively", "quiet"],
        "lively" => &["daily", "quiet"],
        "epic" => &["resolve", "reversal", "standoff"],
        _ => &["suspense", "standoff"],
    }
}

fn match_local_music_library(music_library_dir: Option<&Path>, profile_id: &str) -> Option<PathBuf> {
    let dir = music_library_dir?;
    if !dir.is_dir() {
        return None;
    }
    let files: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && matches!(
                    p.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref(),
                    Some("mp3" | "wav" | "m4a" | "flac")
                )
        })
        .collect();
    if files.is_empty() {
        return None;
    }
    let needles_for = |pid: &str| -> &'static [&'static str] {
        match pid {
            "reversal" => &["reversal", "反转", "高能"],
            "suspense" => &["suspense", "脉冲", "悬疑紧迫"],
            "vigilance" | "standoff" | "epic" => &["mystery", "暗黑", "对峙", "低鸣"],
            "chase" | "ambush" => &["action", "chase", "追击", "高燃"],
            "lament" | "resolve" => &["emotional", "piano", "钢琴", "虐恋", "悲"],
            "quiet" | "daily" | "lively" => &["romance", "warm", "温暖", "日常", "甜"],
            _ => &["mystery", "suspense"],
        }
    };
    let mut roles: Vec<&str> = vec![profile_id];
    roles.extend_from_slice(profile_fallbacks(profile_id));
    for role in roles {
        for needle in needles_for(role) {
            if let Some(hit) = files.iter().find(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
                name.contains(&needle.to_ascii_lowercase())
            }) {
                return Some(hit.clone());
            }
        }
    }
    None
}

fn compute_offset_variation_ms(usage_count: usize, duration_ms: u64, is_split_cont: bool) -> u64 {
    if duration_ms <= 12_000 {
        return 0;
    }
    let cap = duration_ms.saturating_sub(10_000);
    if is_split_cont || usage_count == 1 {
        6_000.min(cap)
    } else if usage_count >= 2 {
        11_000.min(cap)
    } else {
        0
    }
}

fn pick_motif_entry<'a>(
    bank: &'a [MotifBankEntry],
    profile_id: &str,
    tension: &str,
    seed: &str,
    prev_wav: Option<&str>,
    allow_compat: bool,
    allow_adjacent_repeat: bool,
) -> Option<&'a MotifBankEntry> {
    let mut roles: Vec<&str> = vec![profile_id];
    if allow_compat {
        roles.extend_from_slice(profile_fallbacks(profile_id));
    }
    for role in roles {
        let exact: Vec<&MotifBankEntry> = bank
            .iter()
            .filter(|e| e.profile_id == role && e.tension == tension)
            .collect();
        let any_t: Vec<&MotifBankEntry> = bank.iter().filter(|e| e.profile_id == role).collect();
        let base = if !exact.is_empty() { exact } else { any_t };
        if base.is_empty() {
            continue;
        }
        let non_adj: Vec<&MotifBankEntry> = base
            .iter()
            .copied()
            .filter(|e| prev_wav != Some(e.wav_path.as_str()))
            .collect();
        let pool = if !non_adj.is_empty() {
            non_adj
        } else if allow_adjacent_repeat {
            base
        } else {
            continue;
        };
        let digest = Sha256::digest(seed.as_bytes());
        let idx = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) as usize % pool.len();
        return Some(pool[idx]);
    }
    None
}

fn is_allowed_reuse_path(path: &Path, jobs_dir: &Path, music_library_dir: Option<&Path>, project: &ProjectFile) -> bool {
    let Ok(cand) = fs::canonicalize(path) else {
        return false;
    };
    if let Ok(jd) = fs::canonicalize(jobs_dir) {
        if cand.starts_with(jd) {
            return true;
        }
    }
    if let Some(lib) = music_library_dir {
        if let Ok(ld) = fs::canonicalize(lib) {
            if cand.starts_with(ld) {
                return true;
            }
        }
    }
    for asset in &project.source_media {
        if let Some(parent) = Path::new(&asset.path).parent() {
            if let Ok(pd) = fs::canonicalize(parent) {
                if cand.starts_with(pd) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn list_series_motif_bank_in_dir(
    jobs_dir: &Path,
    project: &ProjectFile,
    params: &Value,
) -> Value {
    let series_key = derive_series_key(project, params);
    let palette_line = if let Some(ctx) = super::script_context::current(project) {
        format!("{}・{}・{}・{}", ctx.era, ctx.genre, ctx.tone, ctx.palette)
    } else {
        format!("《{}》影视短剧统一原声质感", project.name)
    };
    let pal_hash = palette_digest(&palette_line);
    let entries = load_series_motif_bank(jobs_dir, &series_key, &pal_hash);
    json!({
        "series_key": series_key,
        "palette_hash": pal_hash,
        "count": entries.len(),
        "entries": entries
    })
}

pub fn list_series_motif_bank(project: &ProjectFile, params: &Value) -> Result<Value, EditorError> {
    let dir = scoring_jobs_dir()?;
    Ok(list_series_motif_bank_in_dir(&dir, project, params))
}

fn snap_to_video_boundary(target_ms: u64, boundaries: &[u64], tolerance_ms: u64) -> u64 {
    boundaries
        .iter()
        .copied()
        .min_by_key(|b| b.abs_diff(target_ms))
        .filter(|b| b.abs_diff(target_ms) <= tolerance_ms)
        .unwrap_or(target_ms)
}

pub fn plan_episode_cloud_score_in_dir(
    jobs_dir: &Path,
    project: &ProjectFile,
    cfg: &ScoringConfig,
    params: &Value,
    status_override: Option<HuimengCloudScoreStatus>,
) -> Result<Value, EditorError> {
    plan_episode_cloud_score_with_lib(jobs_dir, None, project, cfg, params, status_override)
}

pub fn plan_episode_cloud_score_with_lib(
    jobs_dir: &Path,
    music_library_dir: Option<&Path>,
    project: &ProjectFile,
    cfg: &ScoringConfig,
    params: &Value,
    status_override: Option<HuimengCloudScoreStatus>,
) -> Result<Value, EditorError> {
    let total_ms = project.total_duration_ms();
    if total_ms < 2000 {
        return Err(EditorError::invalid_input("请先导入不少于 2 秒的视频"));
    }
    let has_ark = resolve_ark_key(cfg).is_some();
    let explicit_provider = params["provider"].as_str();
    let status = match status_override {
        Some(s) => s,
        None => {
            if explicit_provider == Some("volc_ark") && has_ark {
                HuimengCloudScoreStatus {
                    available: false,
                    base_url: String::new(),
                    has_api_key: false,
                    auth_source: "none".to_string(),
                    account_username: None,
                    mode_name: None,
                    min_seconds: 2,
                    max_seconds: 30,
                    credits_per_second: None,
                    max_prompt_chars: 3000,
                    message: String::new(),
                }
            } else {
                fetch_huimeng_cloud_score_status(cfg)
            }
        }
    };
    let provider = select_score_provider(cfg, explicit_provider, status.available, has_ark);
    let min_s = status.min_seconds.max(2);
    let max_s = status.max_seconds.clamp(min_s, 30);
    let max_cues = params["max_cues"].as_u64().unwrap_or(8).clamp(1, 16) as usize;
    let target_s = params["target_duration_s"].as_u64().unwrap_or(28).clamp(min_s, max_s);
    let include_silence = params["include_silence_gaps"].as_bool().unwrap_or(true);
    let density_param = params["music_density"]
        .as_str()
        .or_else(|| params["density"].as_str());
    let density = if let Some(raw) = density_param {
        super::story_music::MusicDensity::from_str_opt(Some(raw)).ok_or_else(|| {
            EditorError::invalid_input(format!(
                "不支持的配乐密度档位 {raw}，仅支持 diegetic_only / restrained / standard / dense / adaptive"
            ))
        })?
    } else {
        super::story_music::MusicDensity::resolve(
            None,
            project.audio_mix.music_density.as_deref(),
            super::script_context::current(project),
        )
    };
    let (target_cov_min, target_cov_max) = density.coverage_band(super::script_context::current(project));
    let mut rectified_silence_count = 0usize;
    let mut diegetic_cue_count = 0usize;
    let mut dramatic_bgm_cue_count = 0usize;
    let cps = if provider == "huimeng_cloud" {
        status.credits_per_second.unwrap_or(1.0).max(0.1)
    } else {
        0.0
    };
    let mode_name = if provider == "huimeng_cloud" {
        status.mode_name.clone().unwrap_or_else(|| "Seed-Audio 1.5".to_string())
    } else if provider == "volc_ark" {
        resolve_ark_model(cfg)
    } else {
        "未配置".to_string()
    };

    let mut boundaries: Vec<u64> = vec![0, total_ms];
    if let Some(vt) = project.primary_video_track() {
        for clip in &vt.clips {
            boundaries.push(clip.start_ms);
            boundaries.push(clip.end_ms());
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    let (palette_line, episode_arc, source_kind) = if let Some(ctx) = super::script_context::current(project) {
        (
            format!("{}・{}・{}・{}", ctx.era, ctx.genre, ctx.tone, ctx.palette),
            ctx.episode_arc.clone(),
            "script_context",
        )
    } else {
        (
            format!("《{}》影视短剧统一原声质感", project.name),
            "按叙事推进自动规划情绪起伏，段间留白保留原声呼吸感。".to_string(),
            "narrative_auto",
        )
    };

    let mut draft_cues: Vec<Value> = Vec::new();
    let mut raw_add_cues: Vec<(u64, u64, String, &'static ScoringProfileSpec, &'static str, String, Option<String>)> = Vec::new();
    let real_video_scenes = super::script_context::video_scene_spans(project);

    let split_midpoint_cut = |s: u64, e: u64| -> Option<u64> {
        let mid = s + (e - s) / 2;
        boundaries
            .iter()
            .copied()
            .filter(|&b| b >= s.saturating_add(20_000) && b + 20_000 <= e)
            .min_by_key(|&b| b.abs_diff(mid))
    };

    if let Some(_ctx) = super::script_context::current(project) {
        // 统一走反过度静音纠偏 + 五档配乐密度 + 三类声音分层规划器
        let planned = super::story_music::plan_episode_scenes(project, density);
        let mut eligible: Vec<(usize, &super::story_music::PlannedEpisodeScene, bool)> = Vec::new();
        for (idx, sc) in planned.iter().enumerate() {
            if sc.rectified {
                rectified_silence_count += 1;
            }
            if sc.end_ms <= sc.start_ms + 500 {
                continue;
            }
            if sc.profile.id == "silence" || sc.music_end_ms <= sc.music_start_ms {
                if include_silence {
                    draft_cues.push(json!({
                        "action": "silence",
                        "start_ms": sc.start_ms,
                        "end_ms": sc.end_ms,
                        "duration_s": ((sc.end_ms - sc.start_ms) as f64 / 1000.0).round() as u64,
                        "profile_id": "silence",
                        "profile_name": "留白・仅原声",
                        "sound_role": "silence",
                        "silence_kind": sc.silence_kind,
                        "tension": "calm",
                        "title": sc.title,
                        "reason": if sc.silence_reason.is_empty() { sc.evidence.clone() } else { sc.silence_reason.clone() },
                        "prompt_text": "",
                        "estimated_credits": 0.0,
                        "max_credits": 0.0,
                        "already_done": false
                    }));
                }
                continue;
            }
            let next_is_silence = sc.local_silence_tail_ms > 0
                || planned
                    .get(idx + 1)
                    .is_some_and(|nx| nx.profile.id == "silence" || nx.music_end_ms <= nx.music_start_ms);
            eligible.push((idx, sc, next_is_silence));
        }

        if !eligible.is_empty() && max_cues > 0 {
            let n = eligible.len();
            let selected: Vec<(usize, usize)> = if n <= max_cues {
                let mut slots = vec![1usize; n];
                let mut extra = max_cues - n;
                while extra > 0 {
                    // 优先拆分真正超长的场次（>= 78s），其余场次保持 1 段主题铺满整场。
                    let best = (0..n)
                        .filter(|&i| {
                            let span = eligible[i].1.music_end_ms.saturating_sub(eligible[i].1.music_start_ms);
                            slots[i] < 2 && span >= 78_000
                        })
                        .max_by_key(|&i| eligible[i].1.music_end_ms.saturating_sub(eligible[i].1.music_start_ms));
                    let Some(i) = best else {
                        break;
                    };
                    slots[i] += 1;
                    extra -= 1;
                }
                slots.into_iter().enumerate().collect()
            } else if max_cues == 1 {
                vec![(0, 1)]
            } else {
                let mut chosen = Vec::with_capacity(max_cues);
                for slot in 0..max_cues {
                    let idx = (slot * (n - 1) + (max_cues - 1) / 2) / (max_cues - 1);
                    if chosen.last().is_none_or(|&(last, _)| last != idx) {
                        chosen.push((idx, 1));
                    }
                }
                chosen
            };

            let last_sel_idx = selected.last().map(|&(idx, _)| idx);
            for (scene_idx, k) in selected {
                let (_, sc, next_is_silence) = eligible[scene_idx];
                let start_ms = sc.music_start_ms;
                let end_ms = sc.music_end_ms;
                let span = end_ms.saturating_sub(start_ms);
                let is_final = Some(scene_idx) == last_sel_idx && end_ms >= total_ms.saturating_sub(1_000);
                // 紧接显式留白、局部留白或尾场时严丝合缝铺满；其余中长场次仅在场尾留 5s 呼吸转场。
                let breath_ms = if next_is_silence || is_final || sc.local_silence_tail_ms > 0 {
                    0
                } else if span >= 38_000 {
                    5_000
                } else {
                    0
                };
                let cover_end = end_ms.saturating_sub(breath_ms);
                if cover_end < start_ms.saturating_add(min_s * 1000) {
                    continue;
                }
                if sc.sound_role == super::story_music::SoundRole::DiegeticMusic {
                    diegetic_cue_count += 1;
                } else {
                    dramatic_bgm_cue_count += 1;
                }
                let profile = sc.profile;
                let tension = intensity_to_tension(sc.intensity_ref);
                let reason = sc.evidence.clone();
                if k == 1 || cover_end.saturating_sub(start_ms) < 50_000 {
                    raw_add_cues.push((start_ms, cover_end, sc.title.clone(), profile, tension, reason, None));
                } else {
                    let cut = split_midpoint_cut(start_ms, cover_end)
                        .unwrap_or_else(|| start_ms + cover_end.saturating_sub(start_ms) / 2);
                    let first_end = cut.saturating_sub(2_000).max(start_ms + min_s * 1000);
                    let second_start = cut.min(cover_end.saturating_sub(min_s * 1000));
                    if second_start > first_end && first_end > start_ms && cover_end > second_start {
                        raw_add_cues.push((
                            start_ms,
                            first_end,
                            format!("{}・前段", sc.title),
                            profile,
                            tension,
                            reason.clone(),
                            Some("本段为该场前段起势与铺垫乐句，尾拍自然过渡。".to_string()),
                        ));
                        raw_add_cues.push((
                            second_start,
                            cover_end,
                            format!("{}・后段", sc.title),
                            profile,
                            tension,
                            reason,
                            Some("本段为该场后段推高与收束乐句，与前段保持同一调式与主题动机。".to_string()),
                        ));
                    } else {
                        raw_add_cues.push((start_ms, cover_end, sc.title.clone(), profile, tension, reason, None));
                    }
                }
            }
        }
    } else if real_video_scenes.len() >= 2 && max_cues > 0 {
        // 无 ScriptContext 但存在真实视频场次跨度时，直接沿用真实场次边界铺乐。
        let m = real_video_scenes.len();
        let pick_count = max_cues.min(m);
        for slot in 0..pick_count {
            let s_idx = if pick_count == m {
                slot
            } else if pick_count == 1 {
                0
            } else {
                (slot * (m - 1) + (pick_count - 1) / 2) / (pick_count - 1)
            };
            let (scene_pos, start_ms, end_ms) = real_video_scenes[s_idx];
            let tpl_pos = if pick_count > 1 {
                (slot * (EPISODE_ACT_TEMPLATES.len() - 1) + (pick_count - 1) / 2) / (pick_count - 1)
            } else {
                4
            };
            let (prof_id, act_title, tension) = EPISODE_ACT_TEMPLATES[tpl_pos];
            let profiles = scoring_profiles();
            let profile = profiles
                .iter()
                .find(|sp| sp.id == prof_id)
                .unwrap_or(&profiles[0]);
            let span = end_ms.saturating_sub(start_ms);
            let is_final = s_idx + 1 == m;
            let cover_end = end_ms.saturating_sub(if !is_final && span >= 38_000 { 5_000 } else { 0 });
            if cover_end >= start_ms.saturating_add(min_s * 1000) {
                raw_add_cues.push((
                    start_ms,
                    cover_end,
                    format!("第{}场・{act_title}", scene_pos + 1),
                    profile,
                    tension,
                    act_title.to_string(),
                    None,
                ));
            }
        }
    }

    if raw_add_cues.is_empty() && density != super::story_music::MusicDensity::DiegeticOnly {
        let count = max_cues.min((total_ms / (min_s * 1000).max(8000)).max(1) as usize);
        let step = total_ms as f64 / count as f64;
        for idx in 0..count {
            let tpl_pos = if count > 1 {
                (idx * (EPISODE_ACT_TEMPLATES.len() - 1) + (count - 1) / 2) / (count - 1)
            } else {
                4
            };
            let (prof_id, title, tension) = EPISODE_ACT_TEMPLATES[tpl_pos];
            let profiles = scoring_profiles();
            let profile = profiles
                .iter()
                .find(|sp| sp.id == prof_id)
                .unwrap_or(&profiles[0]);
            let raw_start = (idx as f64 * step) as u64;
            let raw_end = if idx + 1 == count {
                total_ms
            } else {
                (((idx + 1) as f64) * step) as u64
            };
            let seg_start = if idx == 0 {
                0
            } else {
                snap_to_video_boundary(raw_start, &boundaries, 4000)
            };
            let next_cut = if idx + 1 == count {
                total_ms
            } else {
                snap_to_video_boundary(raw_end, &boundaries, 4000)
            };
            let breath_ms = if idx + 1 == count || next_cut.saturating_sub(seg_start) < 25_000 {
                0
            } else {
                5_000
            };
            let seg_end = next_cut.saturating_sub(breath_ms);
            if seg_end >= seg_start.saturating_add(min_s * 1000) {
                raw_add_cues.push((
                    seg_start,
                    seg_end,
                    format!("第{}段・{title}", idx + 1),
                    profile,
                    tension,
                    title.to_string(),
                    None,
                ));
            }
        }
    }

    raw_add_cues.sort_by_key(|item| item.0);
    // 确保作曲段互不重叠，并将紧跟留白后不足 anti_fragment_ms（4s）的碎段并入留白。
    let rules = score_rules();
    let anti_frag_ms = rules.anti_fragment_ms;
    let mut non_overlap = Vec::new();
    let mut cursor_end = 0u64;
    for item in raw_add_cues {
        if item.0 < cursor_end {
            continue;
        }
        let dur_ms = item.1.saturating_sub(item.0);
        let has_silence_gap = (include_silence && item.0 > cursor_end.saturating_add(1500))
            || draft_cues.iter().any(|dc| {
                dc["action"].as_str() == Some("silence")
                    && dc["end_ms"].as_u64().unwrap_or(0) > cursor_end
                    && dc["start_ms"].as_u64().unwrap_or(u64::MAX) <= item.0
            });
        if has_silence_gap && dur_ms < anti_frag_ms {
            draft_cues.push(json!({
                "action": "silence",
                "start_ms": item.0,
                "end_ms": item.1,
                "duration_s": ((dur_ms as f64) / 1000.0).round() as u64,
                "profile_id": "silence",
                "profile_name": "留白・仅原声",
                "tension": "calm",
                "title": item.2,
                "reason": "原声留白后不足4秒不新起碎片配乐",
                "prompt_text": "",
                "estimated_credits": 0.0,
                "max_credits": 0.0,
                "already_done": false
            }));
            cursor_end = item.1;
            continue;
        }
        cursor_end = item.1;
        non_overlap.push(item);
    }

    let hash_seed = json!({
        "project_id": project.project_id,
        "provider": provider,
        "cues": non_overlap.iter().map(|(s, e, t, p, tn, _, _)| json!([s, e, t, p.id, tn])).collect::<Vec<_>>()
    });
    let plan_hash = hex::encode(Sha256::digest(serde_json::to_string(&hash_seed).unwrap_or_default().as_bytes()));
    let batch_id = match params["batch_id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => validate_job_id(raw)?,
        None => format!("ep_{}", &plan_hash[..12]),
    };

    let reuse_mode = match params["reuse_mode"].as_str().map(str::trim).unwrap_or("reuse_first") {
        "library_only" => "library_only",
        "fresh" => "fresh",
        _ => "reuse_first",
    };
    let max_unique_gen = params["max_unique_generations"].as_u64().map(|v| v.max(1) as usize);
    let series_key = derive_series_key(project, params);
    let pal_hash = palette_digest(&palette_line);
    let motif_bank = if reuse_mode != "fresh" {
        load_series_motif_bank(jobs_dir, &series_key, &pal_hash)
    } else {
        Vec::new()
    };

    let mut add_cues_json: Vec<Value> = Vec::new();
    let mut est_total = 0.0f64;
    let mut max_total = 0.0f64;
    let mut full_est_total = 0.0f64;
    let mut reused_cue_count = 0usize;
    let mut new_generation_count = 0usize;
    let mut bank_hit_count = 0usize;
    let mut cluster_hit_count = 0usize;
    let mut library_hit_count = 0usize;
    let mut wav_usage: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut prev_wav: Option<String> = None;
    let mut prev_leader_idx: Option<usize> = None;
    // (add_idx, profile_id, tension, dur_ms, uses)
    let mut cluster_leaders: Vec<(usize, &'static str, &'static str, u64, usize)> = Vec::new();
    let mut unavailable_warned = false;
    let mut prev_profile_id: Option<&'static str> = None;
    let mut prev_tension: Option<&'static str> = None;

    for (i, (start_ms, end_ms, title, profile, tension, reason, note)) in non_overlap.iter().enumerate() {
        let coverage_ms = end_ms.saturating_sub(*start_ms);
        let dur_s = (((coverage_ms as f64) / 1000.0).ceil() as u64).clamp(min_s, target_s);
        let will_tile = coverage_ms > dur_s.saturating_mul(1000).saturating_add(2_500);
        let is_split_cont = title.ends_with("・后段") || title.ends_with("・2/2") || title.ends_with("・3/3");
        let mut prompt = build_cohesive_cue_prompt(title, &palette_line, profile, tension, *start_ms, dur_s, reason, note.as_deref());
        let dark = rules.threat_profiles.iter().any(|p| p == profile.id);
        let was_dark = prev_profile_id.is_some_and(|pid| rules.threat_profiles.iter().any(|p| p == pid));
        let transition = match (prev_profile_id, prev_tension) {
            (None, _) => "start",
            (Some(_), _) if dark && !was_dark => "break",
            (Some(_), _) if was_dark && !dark => "release",
            (Some(_), Some(pt)) if *tension == "acute" && pt != "acute" => "impact",
            (Some(pid), Some(pt)) if pid != profile.id || pt != *tension => "change",
            _ => "continue",
        };
        if let Some(pr) = find_rule_profile(rules, profile.id) {
            const ARR_MARKER: &str = "影视合奏配器：";
            let arr_pos = prompt.find(ARR_MARKER);
            let motif_head = arr_pos.map(|i| &prompt[..i]).unwrap_or(&prompt);
            let repeated = rules.contrast_rules.shared_motif_markers.iter().any(|m| motif_head.contains(m.as_str()));
            let has_bounce = rules.contrast_rules.bounce_markers.iter().any(|m| motif_head.contains(m.as_str()));
            let needs_revoice = (dark && (repeated || has_bounce)) || (was_dark && !dark && repeated);
            let needs_colour = needs_revoice || (dark && matches!(transition, "break" | "impact" | "change"));
            if needs_colour && !prompt.contains(&pr.colour_phrase) {
                if let Some(arr_idx) = arr_pos {
                    let mut head = prompt[..arr_idx].to_string();
                    if needs_revoice {
                        for m in rules
                            .contrast_rules
                            .shared_motif_markers
                            .iter()
                            .chain(rules.contrast_rules.bounce_markers.iter())
                        {
                            head = head.replace(m.as_str(), "");
                        }
                    }
                    prompt = format!("{head}{}{}", pr.colour_phrase, &prompt[arr_idx..]);
                } else {
                    prompt = format!("{prompt}{}", pr.colour_phrase);
                }
            }
            if dark && !pr.dark_pressure_prompt.is_empty() && !prompt.contains(&pr.dark_pressure_prompt) {
                prompt.push_str(&pr.dark_pressure_prompt);
            }
        }
        if matches!(transition, "break" | "release" | "impact") {
            if let Some(prev_json) = add_cues_json.last_mut() {
                prev_json["cut_tail"] = json!(true);
                if let Some(prev_prompt) = prev_json["prompt_text"].as_str().map(str::to_string) {
                    let mut cleaned = prev_prompt;
                    for strip in &rules.contrast_rules.tail_strip_phrases {
                        cleaned = cleaned.replace(strip.as_str(), "");
                    }
                    prev_json["prompt_text"] = json!(cleaned);
                }
            }
        }
        prev_profile_id = Some(profile.id);
        prev_tension = Some(*tension);
        let job_id = format!("{batch_id}-c{:02}", i + 1);
        let receipt_path = jobs_dir.join(format!("{job_id}.json"));
        let exact_done = fs::read_to_string(&receipt_path)
            .ok()
            .and_then(|s| serde_json::from_str::<ScoringJobReceipt>(&s).ok())
            .is_some_and(|r| r.status == "done" && r.output_wav_path.as_deref().is_some_and(|p| Path::new(p).is_file()));
        let base_est = if provider == "huimeng_cloud" {
            ((dur_s as f64 * cps) * 10.0).ceil() / 10.0
        } else {
            dur_s as f64
        };
        full_est_total += base_est;

        let mut reuse_source: Option<&'static str> = None;
        let mut reused_audio_path: Option<String> = None;
        let mut reuse_cue_index: Option<usize> = None;
        let mut source_in_ms = 0u64;

        if exact_done {
            reuse_source = Some("exact_slot");
            prev_wav = None;
            prev_leader_idx = None;
        } else if reuse_mode != "fresh" {
            let seed = format!("{}:{i}:{}", project.project_id, profile.id);
            if let Some(hit) = pick_motif_entry(
                &motif_bank,
                profile.id,
                tension,
                &seed,
                if is_split_cont { None } else { prev_wav.as_deref() },
                false,
                is_split_cont,
            ) {
                reuse_source = Some("series_bank");
                reused_audio_path = Some(hit.wav_path.clone());
                let used = *wav_usage.get(&hit.wav_path).unwrap_or(&0);
                source_in_ms = compute_offset_variation_ms(used, hit.duration_ms, is_split_cont);
                wav_usage.insert(hit.wav_path.clone(), used + 1);
                prev_wav = Some(hit.wav_path.clone());
                prev_leader_idx = None;
                bank_hit_count += 1;
            }
        }

        if reuse_source.is_none() && reuse_mode == "reuse_first" {
            let mut matched_ld_pos: Option<usize> = None;
            for (pos, &(ld_idx, ld_prof, ld_ten, _, _)) in cluster_leaders.iter().enumerate() {
                if ld_prof == profile.id && ld_ten == *tension && (is_split_cont || i.saturating_sub(ld_idx) > 1) {
                    matched_ld_pos = Some(pos);
                    break;
                }
            }
            if matched_ld_pos.is_none() && max_unique_gen.is_some_and(|cap| new_generation_count >= cap) && !cluster_leaders.is_empty() {
                let pick = cluster_leaders
                    .iter()
                    .enumerate()
                    .filter(|(_, (ld_idx, ld_prof, _, _, _))| {
                        (profile.id == "reversal" || *ld_prof != "reversal")
                            && (is_split_cont || Some(*ld_idx) != prev_leader_idx)
                    })
                    .min_by_key(|(_, (ld_idx, _, ld_ten, _, _))| {
                        (if *ld_ten == *tension { 0 } else { 1 }, usize::MAX - *ld_idx)
                    })
                    .or_else(|| cluster_leaders.iter().enumerate().last())
                    .map(|(pos, _)| pos);
                matched_ld_pos = pick;
            }
            if let Some(pos) = matched_ld_pos {
                let (ld_idx, _, _, ld_dur, ref mut uses) = cluster_leaders[pos];
                *uses += 1;
                reuse_source = Some("episode_cluster");
                reuse_cue_index = Some(ld_idx);
                source_in_ms = compute_offset_variation_ms(*uses, ld_dur, is_split_cont);
                prev_wav = None;
                prev_leader_idx = Some(ld_idx);
                cluster_hit_count += 1;
            }
        }

        if reuse_source.is_none() && reuse_mode == "library_only" {
            let seed = format!("{}:{i}:compat:{}", project.project_id, profile.id);
            if let Some(hit) = pick_motif_entry(
                &motif_bank,
                profile.id,
                tension,
                &seed,
                if is_split_cont { None } else { prev_wav.as_deref() },
                true,
                true,
            ) {
                reuse_source = Some("series_bank");
                reused_audio_path = Some(hit.wav_path.clone());
                let used = *wav_usage.get(&hit.wav_path).unwrap_or(&0);
                source_in_ms = compute_offset_variation_ms(used, hit.duration_ms, is_split_cont);
                wav_usage.insert(hit.wav_path.clone(), used + 1);
                prev_wav = Some(hit.wav_path.clone());
                prev_leader_idx = None;
                bank_hit_count += 1;
            } else if let Some(mp3) = match_local_music_library(music_library_dir, profile.id) {
                let mp3_str = dunce::simplified(&mp3).display().to_string();
                reuse_source = Some("local_library");
                reused_audio_path = Some(mp3_str.clone());
                source_in_ms = 0;
                prev_wav = Some(mp3_str);
                prev_leader_idx = None;
                library_hit_count += 1;
            } else {
                reuse_source = Some("unavailable");
                unavailable_warned = true;
            }
        }

        let already_done = matches!(reuse_source, Some("exact_slot" | "series_bank" | "local_library" | "episode_cluster"));
        let is_new = reuse_source.is_none();
        if is_new {
            new_generation_count += 1;
            cluster_leaders.push((i, profile.id, *tension, dur_s * 1000, 0));
            prev_wav = None;
            prev_leader_idx = Some(i);
        } else {
            reused_cue_count += 1;
        }
        let est = if !is_new || provider != "huimeng_cloud" {
            0.0
        } else {
            ((dur_s as f64 * cps) * 10.0).ceil() / 10.0
        };
        let cap = if !is_new || provider != "huimeng_cloud" {
            0.0
        } else {
            compute_huimeng_score_max_credits(None, status.credits_per_second, max_s, dur_s)
        };
        est_total += est;
        max_total += cap;
        add_cues_json.push(json!({
            "cue_index": i,
            "action": "add",
            "start_ms": start_ms,
            "end_ms": end_ms,
            "coverage_ms": coverage_ms,
            "duration_s": dur_s,
            "will_tile": will_tile,
            "profile_id": profile.id,
            "profile_name": profile.name,
            "tension": tension,
            "transition": transition,
            "title": title,
            "reason": reason,
            "prompt_text": prompt,
            "estimated_credits": est,
            "max_credits": cap,
            "job_id": job_id,
            "already_done": already_done,
            "reuse_source": reuse_source,
            "reused_audio_path": reused_audio_path,
            "reuse_cue_index": reuse_cue_index,
            "source_in_ms": source_in_ms,
            "series_key": series_key,
            "palette_hash": pal_hash
        }));
    }

    // 合并 add 与 silence 并补齐呼吸间隔
    let mut all_cues = Vec::new();
    let mut silence_count = 0usize;
    let mut cursor = 0u64;
    for cue in &add_cues_json {
        let s = cue["start_ms"].as_u64().unwrap_or(0);
        if include_silence && s > cursor + 1500 {
            let kept = draft_cues.iter().find(|dc| {
                let ds = dc["start_ms"].as_u64().unwrap_or(0);
                let de = dc["end_ms"].as_u64().unwrap_or(0);
                ds < s && de > cursor
            });
            if let Some(kc) = kept {
                let mut merged = kc.clone();
                merged["start_ms"] = json!(cursor);
                merged["end_ms"] = json!(s);
                merged["duration_s"] = json!(((s - cursor) as f64 / 1000.0).round() as u64);
                all_cues.push(merged);
            } else {
                all_cues.push(json!({
                    "action": "silence",
                    "start_ms": cursor,
                    "end_ms": s,
                    "duration_s": ((s - cursor) as f64 / 1000.0).round() as u64,
                    "profile_id": "silence",
                    "profile_name": "留白・仅原声",
                    "tension": "calm",
                    "title": "原声呼吸",
                    "reason": "保留原片对白与环境呼吸感",
                    "prompt_text": "",
                    "estimated_credits": 0.0,
                    "max_credits": 0.0,
                    "already_done": false
                }));
            }
            silence_count += 1;
        }
        all_cues.push(cue.clone());
        cursor = cue["end_ms"].as_u64().unwrap_or(cursor);
    }
    if include_silence && total_ms > cursor + 1500 {
        all_cues.push(json!({
            "action": "silence",
            "start_ms": cursor,
            "end_ms": total_ms,
            "duration_s": ((total_ms - cursor) as f64 / 1000.0).round() as u64,
            "profile_id": "silence",
            "profile_name": "留白・仅原声",
            "tension": "calm",
            "title": "尾声留白",
            "reason": "保留原片收尾氛围",
            "prompt_text": "",
            "estimated_credits": 0.0,
            "max_credits": 0.0,
            "already_done": false
        }));
        silence_count += 1;
    }

    let covered_ms: u64 = non_overlap.iter().map(|c| c.1.saturating_sub(c.0)).sum();
    let coverage_ratio = if total_ms > 0 {
        ((covered_ms as f64 / total_ms as f64) * 1000.0).round() / 1000.0
    } else {
        0.0
    };
    let mut max_gap_ms = 0u64;
    let mut gap_cursor = 0u64;
    for c in &non_overlap {
        max_gap_ms = max_gap_ms.max(c.0.saturating_sub(gap_cursor));
        gap_cursor = c.1;
    }
    max_gap_ms = max_gap_ms.max(total_ms.saturating_sub(gap_cursor));
    let real_scene_count = real_video_scenes.len();
    let covered_scene_count = if real_scene_count > 0 {
        real_video_scenes
            .iter()
            .filter(|&&(_, ss, se)| non_overlap.iter().any(|c| c.0 < se && c.1 > ss))
            .count()
    } else {
        non_overlap.len()
    };
    let climax_start = total_ms.saturating_mul(55) / 100;
    let climax_end = total_ms.saturating_mul(85) / 100;
    let climax_covered = non_overlap
        .iter()
        .any(|c| c.0 < climax_end && c.1 > climax_start);
    let snapped_count = non_overlap
        .iter()
        .filter(|c| boundaries.iter().any(|&b| b.abs_diff(c.0) <= 300))
        .count();
    let boundary_snapped_ratio = if non_overlap.is_empty() {
        0.0
    } else {
        ((snapped_count as f64 / non_overlap.len() as f64) * 1000.0).round() / 1000.0
    };
    let mut warnings = Vec::new();
    let cov_floor = if density == super::story_music::MusicDensity::DiegeticOnly {
        0.0
    } else {
        target_cov_min
    };
    if cov_floor > 0.0 && coverage_ratio < cov_floor {
        warnings.push(format!(
            "当前「{}」模式下配乐覆盖率仅 {:.1}%（低于建议下限 {:.0}%），建议增加段数或延长场次覆盖",
            density.label_cn(),
            coverage_ratio * 100.0,
            cov_floor * 100.0
        ));
    }
    if density != super::story_music::MusicDensity::DiegeticOnly && max_gap_ms > 25_000 {
        warnings.push(format!("存在超过 25 秒的无配乐空白区间（{}s）", max_gap_ms / 1000));
    }
    if density != super::story_music::MusicDensity::DiegeticOnly && !climax_covered {
        warnings.push("全集高潮区间（55%–85%）缺少配乐覆盖".to_string());
    }
    if boundary_snapped_ratio < 0.85 {
        warnings.push("部分配乐入点未吸附到镜头切点".to_string());
    }
    if unavailable_warned {
        warnings.push("部分场次未找到可用本地/系列曲库素材".to_string());
    }
    let unique_moods: std::collections::HashSet<&str> = non_overlap.iter().map(|c| c.3.id).collect();
    let quality = json!({
        "music_density": density.as_str(),
        "music_density_label": density.label_cn(),
        "target_coverage_range": [target_cov_min, target_cov_max],
        "coverage_ratio": coverage_ratio,
        "max_gap_ms": max_gap_ms,
        "real_scene_count": real_scene_count,
        "covered_scene_count": covered_scene_count,
        "climax_covered": climax_covered,
        "boundary_snapped_ratio": boundary_snapped_ratio,
        "rectified_silence_count": rectified_silence_count,
        "diegetic_cue_count": diegetic_cue_count,
        "dramatic_bgm_cue_count": dramatic_bgm_cue_count,
        "unique_mood_count": unique_moods.len(),
        "passed": warnings.is_empty(),
        "warnings": warnings
    });
    let saved_credits = if provider == "huimeng_cloud" {
        (((full_est_total - est_total).max(0.0) * 10.0).round()) / 10.0
    } else {
        (((full_est_total - est_total).max(0.0) * 10.0).round()) / 10.0
    };

    Ok(json!({
        "batch_id": batch_id,
        "provider": provider,
        "mode_name": mode_name,
        "available": provider != "none" || new_generation_count == 0,
        "source": source_kind,
        "music_density": density.as_str(),
        "music_density_label": density.label_cn(),
        "reuse_mode": reuse_mode,
        "series_key": series_key,
        "palette_hash": pal_hash,
        "episode_arc": episode_arc,
        "total_duration_ms": total_ms,
        "add_cue_count": add_cues_json.len(),
        "silence_cue_count": silence_count,
        "reused_cue_count": reused_cue_count,
        "new_generation_count": new_generation_count,
        "bank_hit_count": bank_hit_count,
        "cluster_hit_count": cluster_hit_count,
        "library_hit_count": library_hit_count,
        "saved_credits_estimate": saved_credits,
        "credits_per_second": if provider == "huimeng_cloud" { Some(cps) } else { None },
        "estimated_credits": ((est_total * 10.0).ceil() / 10.0),
        "max_credits": ((max_total * 10.0).ceil() / 10.0),
        "plan_hash": plan_hash,
        "quality": quality,
        "cues": all_cues
    }))
}

pub fn score_plan_from_auto_plan(
    project: &ProjectFile,
    plan_val: &Value,
) -> Option<super::model::ScorePlan> {
    let raw_cues = plan_val["cues"].as_array()?;
    let total_ms = project.total_duration_ms();
    let mut cues: Vec<super::model::ScoreCue> = Vec::new();
    let mut prev_end = 0u64;
    for (idx, item) in raw_cues.iter().enumerate() {
        let mut start_ms = item["start_ms"].as_u64().unwrap_or(prev_end).max(prev_end);
        let mut end_ms = item["end_ms"].as_u64().unwrap_or(start_ms);
        if total_ms > 0 {
            end_ms = end_ms.min(total_ms);
            if start_ms >= total_ms {
                continue;
            }
        }
        if end_ms <= start_ms {
            continue;
        }
        let action = match item["action"].as_str().unwrap_or("silence") {
            "keep" | "focus" | "add" | "replace" | "silence" => {
                item["action"].as_str().unwrap_or("silence")
            }
            _ => "silence",
        };
        let title_raw = item["title"].as_str().unwrap_or("").trim();
        let title: String = if title_raw.is_empty() {
            format!("第{}段", idx + 1)
        } else {
            title_raw.chars().take(80).collect()
        };
        let reason: String = item["reason"].as_str().unwrap_or("").chars().take(300).collect();
        let music_prompt: String = item["prompt_text"]
            .as_str()
            .or_else(|| item["music_prompt"].as_str())
            .unwrap_or("")
            .chars()
            .take(800)
            .collect();
        let local_music_path = item["reused_audio_path"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string);
        let music_in_ms = item["source_in_ms"].as_u64().unwrap_or(0);
        let gain = if action == "silence" {
            0.0
        } else {
            item["gain"].as_f64().unwrap_or(0.3).clamp(0.0, 1.0)
        };
        let local_source = match item["reuse_source"].as_str() {
            Some("local_library") => Some("local_library".to_string()),
            Some("series_bank") | Some("episode_cluster") => Some("generated".to_string()),
            _ => Some("generated".to_string()),
        };
        // Avoid accidental single-ms drift gaps causing overlap rejections
        start_ms = start_ms.max(prev_end);
        cues.push(super::model::ScoreCue {
            title,
            reason,
            music_prompt,
            action: action.to_string(),
            start_ms,
            end_ms,
            locked: item["locked"].as_bool().unwrap_or(false),
            bed_id: None,
            bed_in_ms: 0,
            music_id: None,
            music_in_ms,
            auto_mix: action == "add" || action == "replace",
            gain,
            fade_in_ms: if action == "silence" { 0 } else { 400 },
            return_ms: if action == "silence" { 0 } else { 400 },
            local_bed_path: None,
            local_music_path,
            local_source,
        });
        prev_end = end_ms;
        if cues.len() >= 100 {
            break;
        }
    }
    if cues.is_empty() {
        return None;
    }
    let plan = super::model::ScorePlan {
        cues,
        source_key: super::model::compute_score_source_key(project),
        materialized: Some(false),
        created_track_ids: None,
    };
    super::model::validate_score_plan(&plan).ok()?;
    Some(plan)
}

pub fn plan_episode_cloud_score(
    project: &ProjectFile,
    params: &Value,
) -> Result<Value, EditorError> {
    let dir = scoring_jobs_dir()?;
    let lib_dir = editor_data_root().ok().map(|r| r.join("music-library"));
    let cfg = load_scoring_config();
    plan_episode_cloud_score_with_lib(&dir, lib_dir.as_deref(), project, &cfg, params, None)
}

pub fn run_episode_cloud_score_batch_in_dir(
    jobs_dir: &Path,
    project: &mut ProjectFile,
    tools: &FfmpegTools,
    cfg: &ScoringConfig,
    params: &Value,
    status_override: Option<HuimengCloudScoreStatus>,
) -> Result<Value, EditorError> {
    run_episode_cloud_score_batch_with_lib(jobs_dir, None, project, tools, cfg, params, status_override)
}

pub fn run_episode_cloud_score_batch_with_lib(
    jobs_dir: &Path,
    music_library_dir: Option<&Path>,
    project: &mut ProjectFile,
    tools: &FfmpegTools,
    cfg: &ScoringConfig,
    params: &Value,
    status_override: Option<HuimengCloudScoreStatus>,
) -> Result<Value, EditorError> {
    let plan = match params["cues"].as_array() {
        Some(custom) => {
            let batch_id = match params["batch_id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => validate_job_id(raw)?,
                None => format!("ep_{}", &stable_uuid(&project.project_id, "custom-batch")[..12]),
            };
            json!({
                "batch_id": batch_id,
                "provider": params["provider"].as_str().unwrap_or("huimeng_cloud"),
                "mode_name": "Seed-Audio 1.5",
                "reuse_mode": params["reuse_mode"].as_str().unwrap_or("reuse_first"),
                "series_key": derive_series_key(project, params),
                "cues": custom
            })
        }
        None => plan_episode_cloud_score_with_lib(jobs_dir, music_library_dir, project, cfg, params, status_override)?,
    };
    let batch_id = plan["batch_id"].as_str().unwrap_or("ep_score").to_string();
    let provider = plan["provider"].as_str().unwrap_or("huimeng_cloud").to_string();
    let mode_name = plan["mode_name"].as_str().unwrap_or("Seed-Audio 1.5").to_string();
    let reuse_mode = plan["reuse_mode"].as_str().unwrap_or("reuse_first").to_string();
    let default_series_key = plan["series_key"].as_str().unwrap_or("").to_string();
    let add_cues: Vec<Value> = plan["cues"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c["action"].as_str() == Some("add") || c["action"].as_str() == Some("replace"))
        .collect();
    if add_cues.is_empty() {
        return Err(EditorError::invalid_input("当前方案中没有需要生成的配乐区间"));
    }
    let dry_run = params["dry_run"].as_bool().unwrap_or(false);
    let est_total: f64 = add_cues.iter().map(|c| c["estimated_credits"].as_f64().unwrap_or(0.0)).sum();
    let max_total: f64 = add_cues.iter().map(|c| c["max_credits"].as_f64().unwrap_or(0.0)).sum();
    if dry_run {
        return Ok(json!({
            "dry_run": true,
            "batch_id": batch_id,
            "provider": provider,
            "mode_name": mode_name,
            "reuse_mode": reuse_mode,
            "add_cue_count": add_cues.len(),
            "estimated_credits": ((est_total * 10.0).ceil() / 10.0),
            "max_credits": ((max_total * 10.0).ceil() / 10.0),
            "cues": add_cues
        }));
    }
    let pending_new_count = add_cues
        .iter()
        .filter(|c| {
            let rs = c["reuse_source"].as_str();
            !matches!(rs, Some("exact_slot" | "series_bank" | "local_library" | "episode_cluster" | "unavailable"))
                && c["reused_audio_path"].as_str().is_none()
                && c["reuse_cue_index"].as_u64().is_none()
                && c["already_done"].as_bool() != Some(true)
        })
        .count();
    let budget_cap = match params["max_credits"].as_f64() {
        Some(v) if v.is_finite() && v > 0.0 => v,
        _ => {
            if provider == "huimeng_cloud" && pending_new_count > 0 && reuse_mode != "library_only" {
                return Err(EditorError::invalid_input("整集云端批量配乐必须明确 --max-credits 预算上限"));
            }
            f64::INFINITY
        }
    };
    let replace_a3 = params["replace_a3"].as_bool().unwrap_or(true);
    if replace_a3 && project.audio_clips.iter().any(|c| c.track_id == "a3" && c.locked) {
        return Err(EditorError::locked_target("配乐轨道存在已锁定片段，请先解锁再整集替换"));
    }
    let fade_in_ms = params["fade_in_ms"].as_u64().unwrap_or(600).min(5000);
    let fade_out_ms = params["fade_out_ms"].as_u64().unwrap_or(1200).min(5000);

    let mut spent_or_reserved = 0.0f64;
    // (start_ms, target_end_ms, title, job_id, wav_path, source_in_ms, profile_id, tension)
    let mut succeeded: Vec<(u64, u64, String, String, PathBuf, u64, String, String)> = Vec::new();
    let mut wav_by_cue_idx: std::collections::HashMap<usize, (PathBuf, String)> = std::collections::HashMap::new();
    let mut failed = 0usize;
    let mut idempotent_hits = 0usize;
    let mut bank_hits = 0usize;
    let mut cluster_hits = 0usize;
    let mut library_hits = 0usize;
    let mut new_generated = 0usize;
    let mut results = Vec::new();

    for (idx, cue) in add_cues.iter().enumerate() {
        let start_ms = cue["start_ms"].as_u64().unwrap_or(0);
        let target_end_ms = cue["end_ms"].as_u64().unwrap_or(start_ms.saturating_add(25_000));
        let duration_s = cue["duration_s"].as_u64().unwrap_or(28).clamp(2, 30);
        let source_in_ms = cue["source_in_ms"].as_u64().unwrap_or(0);
        let prompt = cue["prompt_text"].as_str().unwrap_or("").trim().to_string();
        let title = cue["title"].as_str().unwrap_or("剧情配乐").to_string();
        let reuse_src = cue["reuse_source"].as_str().unwrap_or("");
        let cue_prof = cue["profile_id"].as_str().unwrap_or("").to_string();
        let cue_ten = cue["tension"].as_str().unwrap_or("tense").to_string();
        let job_id = cue["job_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{batch_id}-c{:02}", idx + 1));

        // 1. 系列主题库 / 本地免费曲库直接复用（零网络、零扣费）
        if let Some(reused_p) = cue["reused_audio_path"].as_str().filter(|s| !s.is_empty()) {
            let candidate = PathBuf::from(reused_p);
            if !is_allowed_reuse_path(&candidate, jobs_dir, music_library_dir, project) || !candidate.is_file() {
                failed += 1;
                results.push(json!({
                    "job_id": job_id,
                    "title": title,
                    "start_ms": start_ms,
                    "status": "invalid_reuse_path",
                    "message": "复用音频路径不在允许目录或文件缺失"
                }));
                continue;
            }
            if reuse_src == "local_library" {
                library_hits += 1;
            } else {
                bank_hits += 1;
            }
            idempotent_hits += 1;
            wav_by_cue_idx.insert(idx, (candidate.clone(), job_id.clone()));
            succeeded.push((start_ms, target_end_ms, title.clone(), job_id.clone(), candidate, source_in_ms, cue_prof.clone(), cue_ten.clone()));
            results.push(json!({
                "job_id": job_id,
                "title": title,
                "start_ms": start_ms,
                "status": "done",
                "idempotent_hit": true,
                "reuse_source": if reuse_src.is_empty() { "series_bank" } else { reuse_src },
                "source_in_ms": source_in_ms
            }));
            continue;
        }

        // 2. 同集情绪簇共享：直接取领头段已产出的 WAV（零重复生成）
        if let Some(ld_idx) = cue["reuse_cue_index"].as_u64().map(|v| v as usize) {
            if let Some((ld_wav, ld_jid)) = wav_by_cue_idx.get(&ld_idx).cloned() {
                cluster_hits += 1;
                idempotent_hits += 1;
                succeeded.push((start_ms, target_end_ms, title.clone(), format!("{ld_jid}-cl{idx}"), ld_wav, source_in_ms, cue_prof.clone(), cue_ten.clone()));
                results.push(json!({
                    "job_id": job_id,
                    "title": title,
                    "start_ms": start_ms,
                    "status": "done",
                    "idempotent_hit": true,
                    "reuse_source": "episode_cluster",
                    "reuse_cue_index": ld_idx,
                    "source_in_ms": source_in_ms
                }));
                continue;
            }
            failed += 1;
            results.push(json!({
                "job_id": job_id,
                "title": title,
                "start_ms": start_ms,
                "status": "missing_cluster_leader",
                "message": "同集共享领头配乐未生成成功"
            }));
            continue;
        }

        if reuse_src == "unavailable" || reuse_mode == "library_only" {
            failed += 1;
            results.push(json!({
                "job_id": job_id,
                "title": title,
                "start_ms": start_ms,
                "status": "skipped_library_only",
                "message": "仅用曲库模式下未找到可用素材"
            }));
            continue;
        }

        let cue_cap = cue["max_credits"].as_f64().filter(|v| *v > 0.0).unwrap_or(duration_s as f64);
        let receipt_path = jobs_dir.join(format!("{job_id}.json"));
        let already_done = fs::read_to_string(&receipt_path)
            .ok()
            .and_then(|s| serde_json::from_str::<ScoringJobReceipt>(&s).ok())
            .is_some_and(|r| r.status == "done" && r.output_wav_path.as_deref().is_some_and(|p| Path::new(p).is_file()));

        if !already_done && spent_or_reserved + cue_cap > budget_cap + 1e-6 && spent_or_reserved + (duration_s as f64) > budget_cap + 1e-6 {
            failed += 1;
            results.push(json!({
                "job_id": job_id,
                "title": title,
                "start_ms": start_ms,
                "status": "skipped_budget",
                "message": "超出本次整集积分预算上限"
            }));
            continue;
        }
        let per_cue_max = cue_cap.min((budget_cap - spent_or_reserved).max(duration_s as f64));
        let cue_series = cue["series_key"].as_str().filter(|s| !s.is_empty()).unwrap_or(&default_series_key);
        let cue_pal = cue["palette_hash"].as_str().unwrap_or("");
        let sub_params = json!({
            "provider": provider,
            "prompt": prompt,
            "start_ms": start_ms,
            "duration_s": duration_s,
            "job_id": job_id,
            "max_credits": per_cue_max,
            "auto_import": false,
            "series_key": cue_series,
            "palette_hash": cue_pal,
            "profile_id": cue_prof.as_str(),
            "tension": cue_ten.as_str(),
            "title": title
        });
        match submit_scoring_job_in_dir(jobs_dir, tools, None, cfg, &sub_params) {
            Ok(val) => {
                let hit = val["idempotent_hit"].as_bool().unwrap_or(false);
                if hit {
                    idempotent_hits += 1;
                } else {
                    spent_or_reserved += duration_s as f64;
                }
                let rec = &val["receipt"];
                let st = rec["status"].as_str().unwrap_or("unknown");
                if st == "done" {
                    let wav = rec["output_wav_path"]
                        .as_str()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| jobs_dir.join(format!("{job_id}.wav")));
                    if wav.is_file() {
                        if !hit {
                            new_generated += 1;
                        }
                        if !cue_series.is_empty() && !cue_pal.is_empty() && !cue_prof.is_empty() {
                            save_motif_bank_entry(
                                jobs_dir,
                                MotifBankEntry {
                                    job_id: job_id.clone(),
                                    series_key: cue_series.to_string(),
                                    palette_hash: cue_pal.to_string(),
                                    profile_id: cue_prof.clone(),
                                    tension: cue_ten.clone(),
                                    title: title.clone(),
                                    wav_path: dunce::simplified(&wav).display().to_string(),
                                    duration_ms: duration_s * 1000,
                                    created_at: now_iso(),
                                },
                            );
                        }
                        wav_by_cue_idx.insert(idx, (wav.clone(), job_id.clone()));
                        succeeded.push((start_ms, target_end_ms, title.clone(), job_id.clone(), wav, source_in_ms, cue_prof.clone(), cue_ten.clone()));
                    } else {
                        failed += 1;
                    }
                } else {
                    failed += 1;
                }
                results.push(json!({
                    "job_id": job_id,
                    "title": title,
                    "start_ms": start_ms,
                    "status": st,
                    "idempotent_hit": hit,
                    "upstream_id": rec["upstream_id"]
                }));
            }
            Err(err) => {
                failed += 1;
                results.push(json!({
                    "job_id": job_id,
                    "title": title,
                    "start_ms": start_ms,
                    "status": "error",
                    "message": err.message
                }));
            }
        }
    }

    let mut imported_clip_ids = Vec::new();
    let mut align_reports: Vec<Value> = Vec::new();
    if !succeeded.is_empty() {
        succeeded.sort_by_key(|item| item.0);
        let mut new_clips = Vec::new();
        let total_ms = project.total_duration_ms();
        for (i, (start_ms, target_end_ms, title, job_id, wav_path, req_src_in, profile_id, tension)) in succeeded.iter().enumerate() {
            let (probed_ms, peaks) = probe_audio_file(tools, wav_path)?;
            let next_start = succeeded.get(i + 1).map_or(total_ms, |v| v.0);
            let end_ms = (*target_end_ms).min(next_start).min(total_ms);
            let target_span = end_ms.saturating_sub(*start_ms);
            if target_span < 100 || probed_ms < 100 {
                continue;
            }
            let first_src_in = (*req_src_in).min(probed_ms / 3);
            let first_avail = probed_ms.saturating_sub(first_src_in);
            let mut aligned_single: Option<(PathBuf, u64, Vec<f32>)> = None;
            if first_src_in == 0 && target_span >= 1_000 {
                let target_bpm = parse_profile_tempo_midpoint(if profile_id.is_empty() {
                    None
                } else {
                    Some(profile_id.as_str())
                });
                let free_time = matches!(
                    profile_id.as_str(),
                    "lament" | "quiet" | "resolve" | "epic" | "silence"
                ) || tension == "calm";
                let hits = collect_align_hits(project, *start_ms, target_span);
                let aligned_wav = jobs_dir.join(format!("{batch_id}_{job_id}_aligned.wav"));
                match super::music_align::align_music_file_to_wav(
                    tools,
                    wav_path,
                    &aligned_wav,
                    target_span,
                    target_bpm,
                    &hits,
                    free_time,
                ) {
                    Ok(rep) => {
                        if let Ok((a_ms, a_peaks)) = probe_audio_file(tools, &aligned_wav) {
                            align_reports.push(json!({
                                "job_id": job_id,
                                "title": title,
                                "report": rep
                            }));
                            aligned_single = Some((aligned_wav, a_ms, a_peaks));
                        } else {
                            let _ = fs::remove_file(&aligned_wav);
                        }
                    }
                    Err(_) => {
                        let _ = fs::remove_file(&aligned_wav);
                    }
                }
            }
            if let Some((a_wav, a_ms, a_peaks)) = aligned_single {
                let dur_ms = target_span.min(a_ms);
                let clip_id = stable_uuid(
                    &project.project_id,
                    &format!("batch:{batch_id}:{job_id}:aligned:{}", project.revision),
                );
                imported_clip_ids.push(clip_id.clone());
                new_clips.push(AudioClip {
                    clip_id,
                    track_id: "a3".to_string(),
                    label: title.chars().take(40).collect(),
                    path: dunce::simplified(&a_wav).display().to_string(),
                    start_ms: *start_ms,
                    duration_ms: dur_ms,
                    source_in_ms: 0,
                    source_duration_ms: a_ms,
                    speed: 1.0,
                    volume: 1.0,
                    muted: false,
                    locked: false,
                    fade_in_ms: fade_in_ms.min(dur_ms / 4),
                    fade_out_ms: fade_out_ms.min(dur_ms / 3),
                    gain_points: Vec::new(),
                    subtitle_cue_id: None,
                    voice_name: None,
                    provider: Some("seed_audio_1_5".to_string()),
                    stem_origin: Some("generated".to_string()),
                    waveform_peaks: a_peaks,
                });
            } else if target_span <= first_avail.saturating_add(1_500) {
                let dur_ms = target_span.min(first_avail);
                let clip_id = stable_uuid(
                    &project.project_id,
                    &format!("batch:{batch_id}:{job_id}:{}", project.revision),
                );
                imported_clip_ids.push(clip_id.clone());
                new_clips.push(AudioClip {
                    clip_id,
                    track_id: "a3".to_string(),
                    label: title.chars().take(40).collect(),
                    path: dunce::simplified(wav_path).display().to_string(),
                    start_ms: *start_ms,
                    duration_ms: dur_ms,
                    source_in_ms: first_src_in,
                    source_duration_ms: probed_ms,
                    speed: 1.0,
                    volume: 1.0,
                    muted: false,
                    locked: false,
                    fade_in_ms: fade_in_ms.min(dur_ms / 4),
                    fade_out_ms: fade_out_ms.min(dur_ms / 3),
                    gain_points: Vec::new(),
                    subtitle_cue_id: None,
                    voice_name: None,
                    provider: Some("seed_audio_1_5".to_string()),
                    stem_origin: Some("generated".to_string()),
                    waveform_peaks: peaks,
                });
            } else {
                // 长场次无缝交叉淡化铺满（1500ms crossfade；首段按错峰 source_in_ms 起播，续段跳过起音 500ms）
                let crossfade_ms = 1_500u64.min(probed_ms / 5);
                let mut cursor = *start_ms;
                let mut tile_idx = 0usize;
                while cursor < end_ms && tile_idx < 8 {
                    let src_in = if tile_idx == 0 {
                        first_src_in
                    } else {
                        500u64.min(probed_ms / 8)
                    };
                    let avail = probed_ms.saturating_sub(src_in);
                    if avail < 200 {
                        break;
                    }
                    let tile_dur = end_ms.saturating_sub(cursor).min(avail);
                    let is_last = cursor.saturating_add(tile_dur) >= end_ms || tile_idx == 7;
                    let fi = if tile_idx == 0 {
                        fade_in_ms.min(tile_dur / 4)
                    } else {
                        crossfade_ms.min(tile_dur / 3)
                    };
                    let fo = if is_last {
                        fade_out_ms.min(tile_dur / 3)
                    } else {
                        crossfade_ms.min(tile_dur / 3)
                    };
                    let clip_id = stable_uuid(
                        &project.project_id,
                        &format!("batch:{batch_id}:{job_id}:t{tile_idx}:{}", project.revision),
                    );
                    imported_clip_ids.push(clip_id.clone());
                    let label = if tile_idx == 0 {
                        title.chars().take(40).collect()
                    } else {
                        format!("{}・续{}", title.chars().take(34).collect::<String>(), tile_idx)
                    };
                    new_clips.push(AudioClip {
                        clip_id,
                        track_id: "a3".to_string(),
                        label,
                        path: dunce::simplified(wav_path).display().to_string(),
                        start_ms: cursor,
                        duration_ms: tile_dur,
                        source_in_ms: src_in,
                        source_duration_ms: probed_ms,
                        speed: 1.0,
                        volume: 1.0,
                        muted: false,
                        locked: false,
                        fade_in_ms: fi,
                        fade_out_ms: fo,
                        gain_points: Vec::new(),
                        subtitle_cue_id: None,
                        voice_name: None,
                        provider: Some("seed_audio_1_5".to_string()),
                        stem_origin: Some("generated".to_string()),
                        waveform_peaks: peaks.clone(),
                    });
                    if is_last {
                        break;
                    }
                    cursor = cursor.saturating_add(tile_dur).saturating_sub(crossfade_ms);
                    tile_idx += 1;
                }
            }
        }
        let keep_count = if replace_a3 {
            project.audio_clips.iter().filter(|a| a.track_id == "a3" && a.muted).count()
        } else {
            project.audio_clips.iter().filter(|a| a.track_id == "a3").count()
        };
        if keep_count + new_clips.len() > super::model::MAX_TRACK_CLIPS {
            return Err(EditorError::track_clip_limit("a3", keep_count + new_clips.len()));
        }
        push_project_snapshot(project, "整集云端智能配乐");
        if replace_a3 {
            project.audio_clips.retain(|a| a.track_id != "a3" || a.muted);
        }
        project.audio_clips.extend(new_clips);
        project.audio_clips.sort_by_key(|c| (c.track_id.clone(), c.start_ms));
        project.audio_mix.music_duck = true;
        if let Some(bv) = params["bgm_volume"].as_f64().filter(|v| v.is_finite() && *v > 0.0) {
            project.audio_mix.bgm_volume = bv.clamp(0.05, 1.5);
        } else if project.audio_mix.bgm_volume <= 0.35 {
            project.audio_mix.bgm_volume = 0.46;
        }
        if let Some(dd) = params["music_duck_db"].as_f64().filter(|v| v.is_finite() && *v > 0.0) {
            project.audio_mix.music_duck_db = dd.clamp(2.0, 20.0);
        } else if project.audio_mix.music_duck_db >= 9.5 {
            project.audio_mix.music_duck_db = 6.5;
        }
        if let Some(mr) = params["music_release_ms"].as_u64() {
            project.audio_mix.music_release_ms = mr.clamp(200, 2000);
        } else if project.audio_mix.music_release_ms <= 750 {
            project.audio_mix.music_release_ms = 900;
        }
        project.revision += 1;
        project.touch();
    }

    let overall = if succeeded.is_empty() {
        "failed"
    } else if failed > 0 {
        "partial"
    } else {
        "completed"
    };
    Ok(json!({
        "batch_id": batch_id,
        "status": overall,
        "provider": provider,
        "mode_name": mode_name,
        "reuse_mode": reuse_mode,
        "revision": project.revision,
        "succeeded": succeeded.len(),
        "failed": failed,
        "idempotent_hits": idempotent_hits,
        "bank_hits": bank_hits,
        "cluster_hits": cluster_hits,
        "library_hits": library_hits,
        "new_generated": new_generated,
        "imported_clip_ids": imported_clip_ids,
        "align_reports": align_reports,
        "results": results
    }))
}

pub fn run_episode_cloud_score_batch(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    params: &Value,
) -> Result<Value, EditorError> {
    let dir = scoring_jobs_dir()?;
    let lib_dir = editor_data_root().ok().map(|r| r.join("music-library"));
    let cfg = load_scoring_config();
    run_episode_cloud_score_batch_with_lib(&dir, lib_dir.as_deref(), project, tools, &cfg, params, None)
}

pub fn list_scoring_receipts_in_dir(jobs_dir: &Path) -> Result<Value, EditorError> {
    if !jobs_dir.is_dir() {
        return Ok(json!([]));
    }
    let mut rows: Vec<ScoringJobReceipt> = Vec::new();
    for entry in fs::read_dir(jobs_dir).into_iter().flatten().flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(r) = serde_json::from_str::<ScoringJobReceipt>(&raw) {
                rows.push(r);
            }
        }
    }
    rows.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.job_id.cmp(&a.job_id)));
    rows.truncate(30);
    let out: Vec<Value> = rows.iter().map(public_receipt_json).collect();
    Ok(json!(out))
}

pub fn list_scoring_receipts() -> Result<Value, EditorError> {
    let dir = scoring_jobs_dir()?;
    list_scoring_receipts_in_dir(&dir)
}

fn parse_profile_tempo_midpoint(profile_id: Option<&str>) -> f64 {
    let Some(spec) = profile_id.and_then(find_scoring_profile) else {
        return 100.0;
    };
    let nums: Vec<f64> = spec
        .tempo
        .split('–')
        .flat_map(|part| part.split('-'))
        .filter_map(|s| s.trim().parse::<f64>().ok())
        .collect();
    if nums.len() >= 2 {
        (nums[0] + nums[1]) * 0.5
    } else if let Some(&v) = nums.first() {
        v
    } else {
        100.0
    }
}

fn collect_align_hits(
    project: &ProjectFile,
    start_ms: u64,
    duration_ms: u64,
) -> Vec<super::music_align::AlignHit> {
    let end_ms = start_ms.saturating_add(duration_ms);
    let mut hits = Vec::new();
    for m in &project.markers {
        if m.at_ms >= start_ms && m.at_ms <= end_ms {
            hits.push(super::music_align::AlignHit {
                ms: (m.at_ms - start_ms) as i64,
                kind: "marker".to_string(),
                is_primary: true,
            });
        }
    }
    if let Some(plan) = project.score_plan.as_ref() {
        for cue in &plan.cues {
            if cue.start_ms > start_ms && cue.start_ms < end_ms {
                hits.push(super::music_align::AlignHit {
                    ms: (cue.start_ms - start_ms) as i64,
                    kind: "turn".to_string(),
                    is_primary: true,
                });
            }
        }
    }
    if let Some(analysis) = project.last_analysis.as_ref() {
        for shot in &analysis.shots {
            if shot.start_ms > start_ms && shot.start_ms < end_ms {
                hits.push(super::music_align::AlignHit {
                    ms: (shot.start_ms - start_ms) as i64,
                    kind: "hard_cut".to_string(),
                    is_primary: false,
                });
            }
        }
    }
    hits
}

pub fn import_scoring_job_in_dir(
    jobs_dir: &Path,
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    params: &Value,
) -> Result<Value, EditorError> {
    let raw_id = params["job_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| EditorError::invalid_input("缺少必填参数: job_id"))?;
    let job_id = validate_job_id(raw_id)?;
    let receipt_path = jobs_dir.join(format!("{job_id}.json"));
    if !receipt_path.is_file() {
        return Err(EditorError::not_found(format!("未找到配乐任务回执: {job_id}")));
    }
    let raw = fs::read_to_string(&receipt_path)
        .map_err(|e| EditorError::io_error(format!("读取配乐回执失败: {e}")))?;
    let mut receipt: ScoringJobReceipt = serde_json::from_str(&raw)
        .map_err(|e| EditorError::io_error(format!("解析配乐回执失败: {e}")))?;
    if receipt.status != "done" {
        return Err(EditorError::invalid_input(format!(
            "配乐任务当前状态为 {}，暂不可导入时间轴",
            receipt.status
        )));
    }
    let wav_path = receipt
        .output_wav_path
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| jobs_dir.join(format!("{job_id}.wav")));
    if !wav_path.is_file() {
        return Err(EditorError::not_found("本地配乐 WAV 文件缺失"));
    }

    let track_id = params["track_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("a3")
        .to_ascii_lowercase();
    if track_id != "a2" && track_id != "a3" {
        return Err(EditorError::invalid_input("目标音轨仅支持 a2 或 a3"));
    }
    let start_ms = params["start_ms"].as_u64().unwrap_or(receipt.start_ms);
    let replace_overlap = params["replace_overlap"].as_bool().unwrap_or(false);
    let align_to_hits = params["align_to_hits"].as_bool().unwrap_or(true);
    let (mut probed_ms, mut peaks) = probe_audio_file(tools, &wav_path)?;
    let mut effective_wav = wav_path.clone();
    let mut align_report = None;
    if track_id == "a3" && align_to_hits {
        let target_duration_ms = params["target_duration_ms"]
            .as_u64()
            .filter(|&d| d >= 1000)
            .unwrap_or_else(|| {
                if receipt.duration_s > 0 {
                    receipt.duration_s * 1000
                } else {
                    probed_ms
                }
            });
        let target_bpm = params["target_bpm"]
            .as_f64()
            .filter(|b| b.is_finite() && *b >= 40.0 && *b <= 220.0)
            .or_else(|| project.last_rhythm.as_ref().and_then(|r| r.bpm))
            .unwrap_or_else(|| parse_profile_tempo_midpoint(receipt.profile_id.as_deref()));
        let free_time = params["free_time"].as_bool().unwrap_or_else(|| {
            matches!(
                receipt.profile_id.as_deref(),
                Some("lament" | "quiet" | "resolve" | "epic" | "silence")
            ) || receipt.tension.as_deref() == Some("calm")
        });
        let hits = collect_align_hits(project, start_ms, target_duration_ms);
        if probed_ms.saturating_add(250) < target_duration_ms || !hits.is_empty() {
            let aligned_wav = jobs_dir.join(format!("{job_id}_aligned.wav"));
            match super::music_align::align_music_file_to_wav(
                tools,
                &wav_path,
                &aligned_wav,
                target_duration_ms,
                target_bpm,
                &hits,
                free_time,
            ) {
                Ok(rep) => {
                    if rep.extended
                        || rep.tempo_adjusted
                        || rep.shift_ms != 0
                        || rep.tail_rest_ms > 0
                    {
                        if let Ok((a_ms, a_peaks)) = probe_audio_file(tools, &aligned_wav) {
                            probed_ms = a_ms;
                            peaks = a_peaks;
                            effective_wav = aligned_wav;
                        } else {
                            let _ = fs::remove_file(&aligned_wav);
                        }
                    } else {
                        let _ = fs::remove_file(&aligned_wav);
                    }
                    align_report = Some(rep);
                }
                Err(_) => {
                    let _ = fs::remove_file(&aligned_wav);
                }
            }
        }
    }
    let clip_id = stable_uuid(
        &project.project_id,
        &format!("seed:{job_id}:{}", project.revision),
    );
    let label = format!("AI配乐 · {}", &job_id[..8]);
    let clean_wav = dunce::simplified(&effective_wav).display().to_string();

    if replace_overlap {
        let import_end = start_ms.saturating_add(probed_ms);
        push_project_snapshot(project, format!("切换采纳配乐 Take {label}"));
        for existing_clip in &mut project.audio_clips {
            if existing_clip.track_id == track_id
                && !existing_clip.muted
                && existing_clip.start_ms < import_end
                && existing_clip.end_ms() > start_ms
            {
                existing_clip.muted = true;
            }
        }
        project.audio_clips.push(AudioClip {
            clip_id: clip_id.clone(),
            track_id,
            label,
            path: clean_wav,
            start_ms,
            duration_ms: probed_ms,
            source_in_ms: 0,
            source_duration_ms: probed_ms,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: Vec::new(),
            subtitle_cue_id: None,
            voice_name: None,
            provider: Some("seed_audio_1_5".to_string()),
            stem_origin: Some("generated".to_string()),
            waveform_peaks: peaks,
        });
        project.touch();
    } else {
        apply_direct_op(
            project,
            format!("导入云端配乐 {label}"),
            EditOp::AddAudioClip {
                clip_id: Some(clip_id.clone()),
                track_id,
                label: label.clone(),
                path: clean_wav,
                start_ms,
                duration_ms: Some(probed_ms),
                volume: Some(1.0),
                subtitle_cue_id: None,
                voice_name: None,
                provider: Some("seed_audio_1_5".to_string()),
                stem_origin: Some("generated".to_string()),
            },
        )?;

        if let Some(inserted) = project
            .audio_clips
            .iter_mut()
            .find(|c| c.clip_id == clip_id)
        {
            inserted.waveform_peaks = peaks;
            inserted.source_duration_ms = probed_ms;
        }
    }
    let inserted_clone = project
        .audio_clips
        .iter()
        .find(|c| c.clip_id == clip_id)
        .cloned();

    receipt.imported_clip_id = Some(clip_id);
    receipt.updated_at = now_iso();
    let _ = write_receipt_atomic(&receipt_path, &receipt);

    Ok(json!({
        "revision": project.revision,
        "replace_overlap": replace_overlap,
        "align_report": align_report,
        "clip": inserted_clone,
        "receipt": public_receipt_json(&receipt)
    }))
}

pub fn import_scoring_job_to_project(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    params: &Value,
) -> Result<Value, EditorError> {
    let dir = scoring_jobs_dir()?;
    import_scoring_job_in_dir(&dir, tools, project, params)
}

/// Partition `[start_ms, end_ms)` into contiguous chunks strictly <= 60_000ms (with short-tail merge).
pub fn plan_separation_chunks(start_ms: u64, end_ms: u64, chunk_s: u64) -> Vec<(u64, u64)> {
    if end_ms <= start_ms {
        return Vec::new();
    }
    let chunk_ms = chunk_s.clamp(30, 60) * 1000;
    let mut out = Vec::new();
    let mut cur = start_ms;
    while cur < end_ms {
        let rem = end_ms - cur;
        if rem <= chunk_ms || (rem <= 60_000 && rem < chunk_ms + 10_000) {
            out.push((cur, end_ms));
            break;
        }
        let next = cur.saturating_add(chunk_ms).min(end_ms);
        out.push((cur, next));
        cur = next;
    }
    out
}

/// Build a positive-target Seed Audio 1.5 separation prompt with optional verbatim spoken anchors.
pub fn build_separation_prompt(stems: &[String], anchors: &[String]) -> String {
    let circled = ['①', '②', '③'];
    let mut clauses = Vec::with_capacity(stems.len());
    for (idx, stem) in stems.iter().enumerate() {
        let num = circled.get(idx).copied().unwrap_or('•');
        let target_desc = match stem.as_str() {
            "dialogue" => "全部角色人声对白（包含人物呼吸与叹息，不含背景配乐与动作音效）",
            "bgm" => "纯器乐背景配乐（不含人声对白与演唱）",
            "sfx" => "具体动作拟音与环境音效（不含人声对白与背景配乐）",
            other => other,
        };
        clauses.push(format!("{num} {target_desc}"));
    }

    let mut prompt = format!(
        "请从这段参考音频中严格按照原录音时间位置分离出以下 {} 条独立音轨，各轨互不串音：\n{}",
        clauses.len(),
        clauses.join("；\n")
    );
    if !anchors.is_empty() {
        let quoted: Vec<String> = anchors
            .iter()
            .take(3)
            .map(|a| format!("“{}”", a.trim()))
            .collect();
        prompt.push_str(&format!(
            "\n原话锚点定位（仅用于定位说话人，保持原录音内容、先后与表演不变）：{}",
            quoted.join("、")
        ));
    }
    prompt.push_str("\n保持各轨在原录音中的时间位置不变，不要重新配音或添加采样率说明。");
    prompt
}

fn concat_wav_chunks(
    tools: &FfmpegTools,
    chunk_wavs: &[PathBuf],
    dest_wav: &Path,
) -> Result<(), EditorError> {
    if chunk_wavs.is_empty() {
        return Err(EditorError::invalid_input("分离片段为空"));
    }
    if let Some(parent) = dest_wav.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| EditorError::io_error(format!("创建分离输出目录失败: {e}")))?;
    }
    if chunk_wavs.len() == 1 {
        fs::copy(&chunk_wavs[0], dest_wav)
            .map_err(|e| EditorError::io_error(format!("保存分离音轨失败: {e}")))?;
        return Ok(());
    }
    let list_path = dest_wav.with_extension("concat.txt");
    let list_body: String = chunk_wavs
        .iter()
        .map(|p| {
            let escaped = dunce::simplified(p)
                .display()
                .to_string()
                .replace('\'', "'\\''");
            format!("file '{escaped}'\n")
        })
        .collect();
    fs::write(&list_path, list_body)
        .map_err(|e| EditorError::io_error(format!("写入音频拼接清单失败: {e}")))?;

    let mut cmd = make_command(&tools.ffmpeg_bin);
    cmd.args([
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
    ])
    .arg(&list_path)
    .args(["-ar", "48000", "-ac", "2", "-c:a", "pcm_s16le"])
    .arg(dunce::simplified(dest_wav));

    let out = cmd
        .output()
        .map_err(|e| EditorError::io_error(format!("拼接分离音轨失败: {e}")))?;
    let _ = fs::remove_file(&list_path);
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(EditorError::io_error(format!(
            "FFmpeg 拼接分离音轨失败: {}",
            stderr.chars().take(320).collect::<String>()
        )));
    }
    Ok(())
}

pub(super) fn render_original_v1_wav(
    tools: &FfmpegTools,
    project: &ProjectFile,
    out_wav: &Path,
) -> Result<(), EditorError> {
    let total_s = project.total_duration_ms().max(100) as f64 / 1000.0;
    let Some(v1) = project.primary_video_track() else {
        return Err(EditorError::not_found("当前工程缺少主视频轨 V1"));
    };
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut idx_map: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut parts = Vec::new();
    let mut labels = Vec::new();

    for (clip_i, clip) in v1.clips.iter().enumerate() {
        let Some(asset) = project.find_media(&clip.media_id) else {
            continue;
        };
        if !asset.has_audio || clip.muted {
            continue;
        }
        let p = Path::new(&asset.path);
        if !p.is_file() {
            return Err(EditorError::not_found(format!("原视频文件缺失: {}", asset.path)));
        }
        let key = super::render::canonical_path_key(p);
        let in_idx = if let Some(&existing) = idx_map.get(&key) {
            existing
        } else {
            let next = inputs.len();
            idx_map.insert(key, next);
            inputs.push(dunce::simplified(p).to_path_buf());
            next
        };
        let s_in = clip.source_in_ms as f64 / 1000.0;
        let s_end = clip.source_in_ms.saturating_add(clip.source_used_ms()) as f64 / 1000.0;
        let delay = clip.start_ms;
        let atempo = super::render::format_atempo_chain(clip.speed);
        let tag = format!("sep_a_{clip_i}");
        parts.push(format!(
            "[{in_idx}:a]atrim=start={s_in:.3}:end={s_end:.3},asetpts=PTS-STARTPTS{atempo},aresample=44100,aformat=sample_fmts=s16:channel_layouts=stereo,adelay={delay}|{delay}[{tag}]"
        ));
        labels.push(format!("[{tag}]"));
    }

    if labels.is_empty() {
        return Err(EditorError::invalid_input("主视频轨 V1 没有任何包含原声的片段"));
    }
    if labels.len() == 1 {
        parts.push(format!(
            "{}apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}[sep_out]",
            labels[0]
        ));
    } else {
        parts.push(format!(
            "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0,apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}[sep_out]",
            labels.concat(),
            labels.len()
        ));
    }

    let filter_path = out_wav.with_extension("filter");
    fs::write(&filter_path, parts.join(";\n"))
        .map_err(|e| EditorError::io_error(format!("写入原声分离滤镜失败: {e}")))?;

    let mut cmd = make_command(&tools.ffmpeg_bin);
    cmd.args(["-y", "-hide_banner", "-loglevel", "error"]);
    for p in &inputs {
        cmd.arg("-i").arg(p);
    }
    cmd.arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin)).arg(&filter_path);
    cmd.args(["-map", "[sep_out]", "-vn", "-ar", "44100", "-ac", "2", "-c:a", "pcm_s16le"])
        .arg(dunce::simplified(out_wav));
    let out = cmd
        .output()
        .map_err(|e| EditorError::io_error(format!("提取原声全轨失败: {e}")))?;
    let _ = fs::remove_file(&filter_path);
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(EditorError::io_error(format!(
            "提取原声全轨失败: {}",
            stderr.chars().take(320).collect::<String>()
        )));
    }
    Ok(())
}

pub fn separate_project_audio_in_dir(
    jobs_dir: &Path,
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    work_dir: &Path,
    cfg: &ScoringConfig,
    params: &Value,
) -> Result<Value, EditorError> {
    let total_ms = project.total_duration_ms();
    if total_ms == 0 {
        return Err(EditorError::invalid_input("工程总时长为 0，无法分离音轨"));
    }
    let start_ms = params["start_ms"].as_u64().unwrap_or(0).min(total_ms.saturating_sub(100));
    let end_ms = params["end_ms"]
        .as_u64()
        .unwrap_or(total_ms)
        .min(total_ms);
    if end_ms <= start_ms {
        return Err(EditorError::invalid_input("分离结束时间必须晚于开始时间"));
    }
    let chunk_s = params["chunk_s"].as_u64().unwrap_or(55).clamp(30, 60);
    // A1 的静音开关作用于全片，局部选区不可用它替换原声。
    let mute_original = params["mute_original"].as_bool().unwrap_or(false);
    if mute_original && (start_ms > 0 || end_ms < total_ms) {
        return Err(EditorError::invalid_input("选区分离不能静音整片原声，请保留原声或选择全片"));
    }
    let dry_run = params["dry_run"].as_bool().unwrap_or(false);

    let stems: Vec<String> = match params["stems"].as_array() {
        Some(arr) if !arr.is_empty() => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim).map(str::to_ascii_lowercase))
            .filter(|s| matches!(s.as_str(), "dialogue" | "bgm" | "sfx"))
            .collect(),
        _ => vec!["dialogue".to_string(), "bgm".to_string(), "sfx".to_string()],
    };
    if stems.is_empty() || stems.len() > 3 {
        return Err(EditorError::invalid_input("分离音轨仅支持 1~3 项（dialogue / bgm / sfx）"));
    }

    let chunks = plan_separation_chunks(start_ms, end_ms, chunk_s);
    let maybe_key = resolve_ark_key(cfg);
    let endpoint = resolve_ark_endpoint(cfg);
    let model_name = resolve_ark_model(cfg);

    let mut chunk_plans: Vec<Value> = Vec::with_capacity(chunks.len());
    let mut chunk_meta: Vec<(u64, u64, String, String, String)> = Vec::with_capacity(chunks.len());

    for (idx, &(c_start, c_end)) in chunks.iter().enumerate() {
        let anchors: Vec<String> = project
            .subtitles
            .iter()
            .filter(|sub| sub.end_ms > c_start && sub.start_ms < c_end && !sub.text.trim().is_empty())
            .take(3)
            .map(|sub| sub.text.trim().to_string())
            .collect();
        let prompt = build_separation_prompt(&stems, &anchors);
        let fp_input = json!({
            "project_id": project.project_id,
            "model": model_name,
            "start_ms": c_start,
            "end_ms": c_end,
            "stems": stems,
            "prompt": prompt
        });
        let fp = hex::encode(Sha256::digest(fp_input.to_string().as_bytes()));
        let job_id = stable_uuid("seed_sep_chunk", &fp);
        chunk_plans.push(json!({
            "index": idx + 1,
            "start_ms": c_start,
            "end_ms": c_end,
            "duration_s": (c_end - c_start) as f64 / 1000.0,
            "job_id": job_id,
            "anchors": anchors,
            "prompt": prompt
        }));
        chunk_meta.push((c_start, c_end, prompt, fp, job_id));
    }

    if dry_run {
        return Ok(json!({
            "dry_run": true,
            "start_ms": start_ms,
            "end_ms": end_ms,
            "duration_ms": end_ms - start_ms,
            "chunk_s": chunk_s,
            "chunk_count": chunk_plans.len(),
            "stems": stems,
            "mute_original": mute_original,
            "endpoint": endpoint,
            "model": model_name,
            "has_api_key": maybe_key.is_some(),
            "chunks": chunk_plans
        }));
    }

    let api_key = maybe_key.ok_or_else(|| {
        EditorError::invalid_input("请先配置方舟 Seed Audio 1.5 API Key（或设置 VOLC_ARK_API_KEY）")
    })?;

    let sep_tmp = work_dir.join("sep_tmp");
    if sep_tmp.exists() {
        let _ = fs::remove_dir_all(&sep_tmp);
    }
    fs::create_dir_all(&sep_tmp)
        .map_err(|e| EditorError::io_error(format!("创建音频分离临时目录失败: {e}")))?;

    let res: Result<Value, EditorError> = (|| {
        let master_a1 = sep_tmp.join("master_a1.wav");
        render_original_v1_wav(tools, project, &master_a1)?;

        let mut stem_chunk_paths: Vec<Vec<PathBuf>> = vec![Vec::new(); stems.len()];

        for (c_idx, (c_start, c_end, prompt, fp, job_id)) in chunk_meta.iter().enumerate() {
            let receipt_path = jobs_dir.join(format!("sep_{job_id}.json"));
            let chunk_stem_paths: Vec<PathBuf> = stems
                .iter()
                .map(|st| jobs_dir.join(format!("sep_{job_id}_{st}.wav")))
                .collect();

            if receipt_path.is_file() {
                if let Ok(raw) = fs::read_to_string(&receipt_path) {
                    if let Ok(existing) = serde_json::from_str::<ScoringJobReceipt>(&raw) {
                        if existing.fingerprint != *fp {
                            return Err(EditorError::new(
                                "JOB_ID_CONFLICT",
                                409,
                                format!("分轨任务 {job_id} 与原请求指纹冲突，已拒绝重复提交"),
                            ));
                        }
                        if existing.status == "done" && chunk_stem_paths.iter().all(|p| p.is_file()) {
                            for (si, p) in chunk_stem_paths.into_iter().enumerate() {
                                stem_chunk_paths[si].push(p);
                            }
                            continue;
                        }
                        if existing.status != "done" {
                            return Err(EditorError::io_error(
                                existing.message.unwrap_or_else(|| {
                                    format!("分轨切片 #{}（{job_id}）处于 {} 状态，为防重复扣费未自动重试", c_idx + 1, existing.status)
                                }),
                            ));
                        }
                    }
                }
            }

            let slice_wav = sep_tmp.join(format!("slice_{c_idx}.wav"));
            let s_start = *c_start as f64 / 1000.0;
            let s_dur = (*c_end - *c_start) as f64 / 1000.0;
            let mut slice_cmd = make_command(&tools.ffmpeg_bin);
            slice_cmd
                .args(["-y", "-hide_banner", "-loglevel", "error", "-ss"])
                .arg(format!("{s_start:.3}"))
                .args(["-t", &format!("{s_dur:.3}"), "-i"])
                .arg(&master_a1)
                .args(["-ar", "44100", "-ac", "2", "-c:a", "pcm_s16le"])
                .arg(&slice_wav);
            let slice_out = slice_cmd
                .output()
                .map_err(|e| EditorError::io_error(format!("切分原声片段失败: {e}")))?;
            if !slice_out.status.success() {
                return Err(EditorError::io_error("切分待分离原声 WAV 失败"));
            }

            let body = build_seed_audio_payload(
                cfg,
                &json!({
                    "prompt": prompt,
                    "audio_paths": [slice_wav.display().to_string()]
                }),
            )?;

            let now = now_iso();
            let mut receipt = ScoringJobReceipt {
                job_id: job_id.clone(),
                provider: "seed_audio_1_5_sep".to_string(),
                model: model_name.clone(),
                status: "running".to_string(),
                fingerprint: fp.clone(),
                prompt_preview: prompt.chars().take(160).collect(),
                start_ms: *c_start,
                duration_s: (*c_end - *c_start) / 1000,
                upstream_id: None,
                log_id: None,
                download_url: None,
                output_wav_path: None,
                imported_clip_id: None,
                message: None,
                series_key: None,
                palette_hash: None,
                profile_id: None,
                tension: None,
                title: None,
                created_at: now.clone(),
                updated_at: now,
            };
            write_receipt_atomic(&receipt_path, &receipt)?;

            match curl_post_json_no_retry(&endpoint, &api_key, &body, 180) {
                Ok((code, resp_body, log_id)) => {
                    if !log_id.is_empty() {
                        receipt.log_id = Some(log_id);
                    }
                    if (200..300).contains(&code) {
                        let val: Value = serde_json::from_str(&resp_body).unwrap_or_default();
                        receipt.upstream_id = val["id"].as_str().map(ToString::to_string);
                        let audios = val["content"]["audios"].as_array().cloned().unwrap_or_default();
                        if audios.len() < stems.len() {
                            receipt.status = "failed".to_string();
                            receipt.message = Some("云端返回分离音轨数量不足（未自动重试）".to_string());
                            receipt.updated_at = now_iso();
                            write_receipt_atomic(&receipt_path, &receipt)?;
                            return Err(EditorError::io_error("云端返回分离音轨数量不足"));
                        }
                        for (si, out_wav) in chunk_stem_paths.iter().enumerate() {
                            let url = audios[si]["url"]
                                .as_str()
                                .or_else(|| audios[si]["audio_url"]["url"].as_str())
                                .ok_or_else(|| EditorError::io_error("分离音轨响应缺少音频地址"))?;
                            download_signed_wav(url, out_wav)?;
                            stem_chunk_paths[si].push(out_wav.clone());
                        }
                        receipt.status = "done".to_string();
                        receipt.updated_at = now_iso();
                        write_receipt_atomic(&receipt_path, &receipt)?;
                    } else {
                        receipt.status = if code >= 500 || code == 408 { "uncertain" } else { "failed" }.to_string();
                        receipt.message = Some(format!(
                            "Seed Audio 分轨返回 HTTP {code}，为防重复扣费未自动重试（任务 ID: {job_id}）"
                        ));
                        receipt.updated_at = now_iso();
                        write_receipt_atomic(&receipt_path, &receipt)?;
                        return Err(EditorError::io_error(receipt.message.clone().unwrap()));
                    }
                }
                Err(err) => {
                    receipt.status = "uncertain".to_string();
                    receipt.message = Some(redact_secret(
                        &format!("{}；为避免重复计费未自动重提交（任务 ID: {job_id}）", err.message),
                        Some(&api_key),
                    ));
                    receipt.updated_at = now_iso();
                    write_receipt_atomic(&receipt_path, &receipt)?;
                    return Err(EditorError::io_error(receipt.message.clone().unwrap()));
                }
            }
        }

        let mut imported_clips = Vec::new();
        let mut separated_files = Vec::new();
        let batch_id = uuid::Uuid::new_v4();
        for (si, stem) in stems.iter().enumerate() {
            let merged_wav = jobs_dir.join(format!("sep_merged_{batch_id}_{stem}.wav"));
            concat_wav_chunks(tools, &stem_chunk_paths[si], &merged_wav)?;
            separated_files.push(dunce::simplified(&merged_wav).display().to_string());
            // 保留原片时只保存文件，不将同一份人声、音效再次叠加到时间轴。
            if !mute_original {
                continue;
            }
            let (probed_ms, peaks) = probe_audio_file(tools, &merged_wav)?;
            let (track_id, label, muted_init) = match stem.as_str() {
                "dialogue" => ("a2".to_string(), "分离人声 (Seed Audio)".to_string(), false),
                "bgm" => ("a3".to_string(), "分离原片 BGM".to_string(), mute_original),
                _ => ("a2".to_string(), "分离动作音效".to_string(), false),
            };
            let clip_id = stable_uuid(
                &project.project_id,
                &format!("sep:{stem}:{start_ms}:{end_ms}:{}", project.revision),
            );
            let clip = AudioClip {
                clip_id,
                track_id,
                label,
                path: dunce::simplified(&merged_wav).display().to_string(),
                start_ms,
                duration_ms: probed_ms,
                source_in_ms: 0,
                source_duration_ms: probed_ms,
                speed: 1.0,
                volume: 1.0,
                muted: muted_init,
                locked: false,
                fade_in_ms: 0,
                fade_out_ms: 0,
                gain_points: Vec::new(),
                subtitle_cue_id: None,
                voice_name: None,
                provider: Some("seed_audio_1_5_sep".to_string()),
                stem_origin: Some("separated".to_string()),
                waveform_peaks: peaks,
            };
            imported_clips.push(clip);
        }
        if mute_original {
            push_project_snapshot(project, "用分离的人声和音效替换原声");
            project.audio_mix.mute_original_audio = true;
            project.audio_clips.extend(imported_clips.iter().cloned());
            project.revision = project.revision.saturating_add(1);
            project.touch();
        }

        Ok(json!({
            "dry_run": false,
            "separated_files": separated_files,
            "chunk_count": chunks.len(),
            "mute_original": mute_original,
            "imported_clips": imported_clips
        }))
    })();

    let _ = fs::remove_dir_all(&sep_tmp);
    res
}

pub fn separate_project_audio(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    work_dir: &Path,
    params: &Value,
) -> Result<Value, EditorError> {
    let dir = scoring_jobs_dir()?;
    let cfg = load_scoring_config();
    separate_project_audio_in_dir(&dir, tools, project, work_dir, &cfg, params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_core::model::{init_project_from_media, MediaAsset, SubtitleCue, TimelineMarker};

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn wav_validator_accepts_minimal_header_and_rejects_corrupt_bytes() {
        let mut wav = vec![0u8; 64];
        wav[0..4].copy_from_slice(b"RIFF");
        wav[4..8].copy_from_slice(&(56_u32).to_le_bytes());
        wav[8..12].copy_from_slice(b"WAVE");
        assert!(validate_wav_bytes(&wav).is_ok());

        assert!(validate_wav_bytes(b"RIFF").is_err());
        let mut bad_tag = wav.clone();
        bad_tag[8..12].copy_from_slice(b"WEBP");
        assert!(validate_wav_bytes(&bad_tag).is_err());
        let mut truncated = wav.clone();
        truncated[4..8].copy_from_slice(&(9999_u32).to_le_bytes());
        assert!(validate_wav_bytes(&truncated).is_err());
    }

    #[test]
    fn cue_sheet_includes_dialogue_markers_and_bpm_under_budget() {
        let mut proj = init_project_from_media(
            Some("测试短剧".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/a.mp4".into(),
                duration_ms: 40_000,
                width: 1080,
                height: 1920,
                fps: 30.0,
                has_audio: true,
                size_bytes: 2048,
                sha256_prefix: "aabb".into(),
                preview: None,
            },
        );
        proj.subtitles.push(SubtitleCue {
            cue_id: "s1".into(),
            start_ms: 2_000,
            end_ms: 6_000,
            text: "你竟然敢背叛宗门！".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        proj.markers.push(TimelineMarker {
            marker_id: "mk1".into(),
            at_ms: 12_000,
            label: "高能反转".into(),
            color: "#f59e0b".into(),
        });

        let val = build_project_cue_sheet(
            &proj,
            &json!({ "mood": "热血逆袭", "duration_s": 30 }),
        )
        .unwrap();
        let prompt = val["prompt_text"].as_str().unwrap();
        assert!(prompt.contains("热血逆袭"));
        assert!(!prompt.contains("你竟然敢背叛宗门"));
        assert!(prompt.contains("全程无人声"));
        assert!(val["cues"].as_array().unwrap().iter().any(|cue| cue["has_dialogue"] == true));
        assert!(prompt.contains("高能反转"));
        assert!(val["cue_count"].as_u64().unwrap() >= 3);
        assert!(prompt.chars().count() <= 9900);
    }

    #[test]
    fn idempotent_ledger_dedupes_done_rejects_mismatch_and_redacts_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let jobs_dir = dir.path();
        let tools = FfmpegTools {
            ffmpeg_bin: Path::new("ffmpeg").to_path_buf(),
            ffprobe_bin: Path::new("ffprobe").to_path_buf(),
            encoder: "libx264".into(),
        };
        let cfg = ScoringConfig {
            provider: Some("volc_ark".to_string()),
            ..ScoringConfig::default()
        };

        // Dry run writes no receipt file.
        let dry = submit_scoring_job_in_dir(
            jobs_dir,
            &tools,
            None,
            &cfg,
            &json!({ "prompt": "紧张弦乐 30秒", "job_id": "job_12345678", "dry_run": true }),
        )
        .unwrap();
        assert_eq!(dry["dry_run"], true);
        assert!(!jobs_dir.join("job_12345678.json").exists());

        // Pre-seed a finished receipt matching the canonical body fingerprint.
        let body = build_seed_audio_payload(&cfg, &json!({ "prompt": "紧张弦乐 30秒" })).unwrap();
        let fp = hex::encode(Sha256::digest(serde_json::to_string(&body).unwrap().as_bytes()));
        let seeded = ScoringJobReceipt {
            job_id: "job_12345678".into(),
            provider: "seed_audio_1_5".into(),
            model: DEFAULT_ARK_MODEL.into(),
            status: "done".into(),
            fingerprint: fp,
            prompt_preview: "紧张弦乐 30秒".into(),
            start_ms: 0,
            duration_s: 30,
            upstream_id: Some("up_1".into()),
            log_id: Some("log_1".into()),
            download_url: Some("https://secret-signed.example/audio.wav".into()),
            output_wav_path: Some("/tmp/out.wav".into()),
            imported_clip_id: None,
            message: None,
            series_key: None,
            palette_hash: None,
            profile_id: None,
            tension: None,
            title: None,
            created_at: now_iso(),
            updated_at: now_iso(),
        };
        write_receipt_atomic(&jobs_dir.join("job_12345678.json"), &seeded).unwrap();

        // Same job_id + same prompt => idempotent hit without billing or network.
        let hit = submit_scoring_job_in_dir(
            jobs_dir,
            &tools,
            None,
            &cfg,
            &json!({ "prompt": "紧张弦乐 30秒", "job_id": "job_12345678" }),
        )
        .unwrap();
        assert_eq!(hit["idempotent_hit"], true);
        assert!(hit["receipt"].get("fingerprint").is_none());
        assert!(hit["receipt"].get("download_url").is_none());

        // Same job_id + different prompt => 409 JOB_ID_CONFLICT.
        let err = submit_scoring_job_in_dir(
            jobs_dir,
            &tools,
            None,
            &cfg,
            &json!({ "prompt": "换一个提示词", "job_id": "job_12345678" }),
        )
        .unwrap_err();
        assert_eq!(err.code, "JOB_ID_CONFLICT");
        assert_eq!(err.status, 409);
    }

    #[test]
    fn profile_guardrail_promotes_threat_and_softens_release() {
        assert_eq!(scoring_profiles().len(), 12);
        let (threat_prof, threat_level, _) =
            resolve_scoring_profile(Some("daily"), "街头闲逛时突然持刀逼近对峙", None);
        assert_eq!(threat_prof.id, "standoff");
        assert_eq!(threat_level, "tense");

        let (rev_prof, rev_level, _) =
            resolve_scoring_profile(None, "被火焰吞没的一刻骤然反击", None);
        assert_eq!(rev_prof.id, "reversal");
        assert_eq!(rev_level, "acute");

        let (rel_prof, rel_level, _) =
            resolve_scoring_profile(Some("ambush"), "危机已解除终于脱险，众人心头大石落地", None);
        assert_eq!(rel_prof.id, "resolve");
        assert_eq!(rel_level, "calm");
    }

    #[test]
    fn separation_plan_preserves_source_by_default() {
        let mut project = init_project_from_media(None, MediaAsset {
            media_id: "m1".into(), path: "sample.mp4".into(), duration_ms: 9000,
            width: 1280, height: 720, fps: 24.0, has_audio: true,
            size_bytes: 1024, sha256_prefix: "abc".into(), preview: None,
        });
        let tmp = tempfile::tempdir().unwrap();
        let tools = FfmpegTools {
            ffmpeg_bin: "not-used-in-plan".into(),
            ffprobe_bin: "not-used-in-plan".into(),
            encoder: "libx264".into(),
        };
        let plan = separate_project_audio_in_dir(tmp.path(), &tools, &mut project,
            tmp.path(), &ScoringConfig::default(), &json!({"dry_run":true})).unwrap();
        assert_eq!(plan["mute_original"], false);
        let partial = separate_project_audio_in_dir(tmp.path(), &tools, &mut project,
            tmp.path(), &ScoringConfig::default(),
            &json!({"dry_run":true,"mute_original":true,"start_ms":1000}));
        assert!(partial.is_err());
        assert!(!project.audio_mix.mute_original_audio);
        assert!(project.audio_clips.is_empty());
    }

    #[test]
    fn separation_chunk_planner_splits_long_audio_under_60s_and_merges_short_tail() {
        let ep1 = plan_separation_chunks(0, 228_417, 55);
        assert_eq!(ep1.len(), 5);
        assert!(ep1.windows(2).all(|w| w[0].1 == w[1].0));
        assert!(ep1.iter().all(|&(s, e)| e - s <= 60_000));
        assert_eq!(ep1.first().unwrap().0, 0);
        assert_eq!(ep1.last().unwrap().1, 228_417);

        let merged = plan_separation_chunks(0, 59_000, 55);
        assert_eq!(merged, vec![(0, 59_000)]);
    }

    #[test]
    fn separation_prompt_uses_positive_targets_and_verbatim_anchors() {
        let stems = vec!["dialogue".into(), "bgm".into(), "sfx".into()];
        let anchors = vec!["你竟然敢背叛宗门！".into(), "王海，这钱我要攒着。".into()];
        let prompt = build_separation_prompt(&stems, &anchors);
        assert!(prompt.contains("全部角色人声对白"));
        assert!(prompt.contains("纯器乐背景配乐"));
        assert!(prompt.contains("具体动作拟音与环境音效"));
        assert!(prompt.contains("“你竟然敢背叛宗门！”"));
        assert!(!prompt.contains("44.1kHz"));
        assert!(!prompt.contains("48kHz"));
    }

    #[test]
    fn same_origin_check_blocks_bearer_leak_to_cdn_and_selects_cloud_provider() {
        use super::super::cloud::is_same_origin;
        assert!(is_same_origin("http://localhost:5011", "http://localhost:5011/api/v1/audio.wav"));
        assert!(!is_same_origin("http://localhost:5011", "https://cdn.example.com/audio.wav"));
        assert!(!is_same_origin("https://www.tapxflow.com", "https://r2.cloudflarestorage.com/obj.wav"));
        let cfg = ScoringConfig::default();
        assert_eq!(select_score_provider(&cfg, None, true, true), "huimeng_cloud");
        assert_eq!(select_score_provider(&cfg, None, false, true), "volc_ark");
        assert_eq!(select_score_provider(&cfg, None, false, false), "none");
        assert_eq!(select_score_provider(&cfg, Some("volc_ark"), true, true), "volc_ark");

        let dir = tempfile::tempdir().unwrap();
        let tools = FfmpegTools {
            ffmpeg_bin: Path::new("ffmpeg").to_path_buf(),
            ffprobe_bin: Path::new("ffprobe").to_path_buf(),
            encoder: "libx264".into(),
        };
        let dry = submit_scoring_job_in_dir(
            dir.path(),
            &tools,
            None,
            &cfg,
            &json!({ "provider": "huimeng_cloud", "prompt": "北境寒冬古琴低弦", "duration_s": 25, "job_id": "hm_dry_01", "dry_run": true }),
        ).unwrap();
        assert_eq!(dry["provider"], "huimeng_cloud");
        assert_eq!(dry["duration_s"], 25);
        assert!(!dir.path().join("hm_dry_01.json").exists());
    }

    #[test]
    fn huimeng_score_max_credits_snaps_and_redacts_error_hints() {
        assert!((compute_huimeng_score_max_credits(None, Some(1.0), 30, 25) - 30.0).abs() < 1e-9);
        assert!((compute_huimeng_score_max_credits(None, Some(1.23), 30, 10) - 36.9).abs() < 1e-9);
        assert!((compute_huimeng_score_max_credits(Some(12.31), Some(1.0), 30, 10) - 12.4).abs() < 1e-9);
        assert!((compute_huimeng_score_max_credits(Some(-5.0), None, 30, 25) - 30.0).abs() < 1e-9);
        assert_eq!(
            extract_public_error_hint(r#"{"message":"请明确设置预算上限"}"#, "sk-secret"),
            Some("请明确设置预算上限".to_string())
        );
        assert_eq!(
            extract_public_error_hint(r#"{"detail":"https://secret.example/x"}"#, "sk-secret"),
            None
        );
    }

    #[test]
    fn episode_cloud_score_planner_splits_long_scenes_and_dry_runs_batch() {
        use crate::editor_core::model::{init_project_from_media, MediaAsset};
        let mut p = init_project_from_media(
            None,
            MediaAsset {
                media_id: "v1".into(),
                path: "ep1.mp4".into(),
                duration_ms: 436_000,
                width: 854,
                height: 480,
                fps: 24.0,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "test".into(),
                preview: None,
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let cfg = ScoringConfig::default();
        let status = HuimengCloudScoreStatus {
            available: true,
            base_url: "http://localhost:5011".into(),
            has_api_key: true,
            auth_source: "account".into(),
            account_username: Some("ruoshui".into()),
            mode_name: Some("Seed-Audio 1.5".into()),
            min_seconds: 2,
            max_seconds: 30,
            credits_per_second: Some(1.0),
            max_prompt_chars: 2800,
            message: "ok".into(),
        };
        let plan = plan_episode_cloud_score_in_dir(
            dir.path(),
            &p,
            &cfg,
            &json!({ "max_cues": 7, "target_duration_s": 25 }),
            Some(status.clone()),
        )
        .unwrap();
        assert_eq!(plan["add_cue_count"], 7);
        assert!(plan["silence_cue_count"].as_u64().unwrap() >= 1);
        assert_eq!(plan["provider"], "huimeng_cloud");
        let cues = plan["cues"].as_array().unwrap();
        let mut prev_end = 0u64;
        for c in cues {
            let s = c["start_ms"].as_u64().unwrap();
            let e = c["end_ms"].as_u64().unwrap();
            assert!(s >= prev_end && e > s);
            prev_end = e;
            if c["action"] == "add" {
                assert!(c["duration_s"].as_u64().unwrap() <= 30);
            }
        }
        let tools = FfmpegTools {
            ffmpeg_bin: Path::new("ffmpeg").to_path_buf(),
            ffprobe_bin: Path::new("ffprobe").to_path_buf(),
            encoder: "libx264".into(),
        };
        let dry = run_episode_cloud_score_batch_in_dir(
            dir.path(),
            &mut p,
            &tools,
            &cfg,
            &json!({ "max_cues": 7, "dry_run": true }),
            Some(status.clone()),
        )
        .unwrap();
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["add_cue_count"], 7);
        assert!(p.audio_clips.is_empty());

        let missing_budget = run_episode_cloud_score_batch_in_dir(
            dir.path(),
            &mut p,
            &tools,
            &cfg,
            &json!({ "max_cues": 7, "dry_run": false }),
            Some(status),
        );
        assert!(missing_budget.is_err());
    }

    #[test]
    fn script_context_planner_distributes_across_all_scenes_before_splitting() {
        use crate::editor_core::model::{init_project_from_media, CloudClipRef, MediaAsset, Track, TrackClip};
        use crate::editor_core::script_context::{SceneDirection, ScriptContext, ScriptScene};

        let make_scene = |title: &str, mood: &str, position: u64, profile: &str, intensity: u8| ScriptScene {
            title: title.into(),
            mood: mood.into(),
            position,
            cue_id: None,
            scene_position: None,
            location: None,
            time_of_day: None,
            direction: Some(SceneDirection {
                beat: "测试节拍".into(),
                intent: "测试意图".into(),
                pace: "natural".into(),
                edit_hint: "保留节奏".into(),
                preserve_pause: profile == "silence",
                music_profile: profile.into(),
                intensity,
                music_reason: "测试配乐理由".into(),
                ..Default::default()
            }),
        };

        let mut p = init_project_from_media(
            None,
            MediaAsset {
                media_id: "v1".into(),
                path: "ep1.mp4".into(),
                duration_ms: 436_840,
                width: 854,
                height: 480,
                fps: 24.0,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "test".into(),
                preview: None,
            },
        );
        let spec: &[(i64, u64, u64)] = &[
            (0, 0, 62_130),
            (1, 62_130, 103_210),
            (1, 103_210, 156_290),
            (2, 156_290, 217_420),
            (3, 217_420, 278_550),
            (4, 278_550, 316_630),
            (4, 316_630, 328_670),
            (5, 328_670, 379_760),
            (5, 379_760, 407_800),
            (6, 407_800, 436_840),
        ];
        p.tracks = vec![Track {
            track_id: "v1".into(),
            kind: "video".into(),
            name: "V1".into(),
            locked: false,
            muted: false,
            volume: 1.0,
            clips: spec
                .iter()
                .enumerate()
                .map(|(i, &(sp, s, e))| TrackClip {
                    clip_id: format!("c{i}"),
                    media_id: "v1".into(),
                    label: format!("第{}场 · 片段{}", sp + 1, i + 1),
                    start_ms: s,
                    duration_ms: e - s,
                    source_in_ms: 0,
                    speed: 1.0,
                    volume: 1.0,
                    muted: false,
                    locked: false,
                    fade_in_ms: 0,
                    fade_out_ms: 0,
                    flip_horizontal: false,
                    rotation: 0,
                    cloud_ref: Some(CloudClipRef {
                        episode_id: 1,
                        episode_number: 1,
                        draft_id: format!("d{i}"),
                        take_id: format!("t{i}"),
                        media_id: None,
                        scene_position: sp,
                        position: i as i64,
                        sha256: None,
                        ..Default::default()
                    }),
                    transition: None,
                    transition_duration_ms: None,
                    visual_effect: None,
                    flashback_spans: None,
                })
                .collect(),
        }];
        p.script_context = Some(ScriptContext {
            source_name: "测试剧本".into(),
            analysis_source: "codex".into(),
            episode_arc: "从开场到高潮收尾完整弧线".into(),
            edit_genre: "action".into(),
            recommended_pack: "gufeng_ink".into(),
            genre: "古装热血".into(),
            era: "北境寒冬".into(),
            style: "写实古装".into(),
            tone: "肃杀转激昂".into(),
            palette: "古琴、中胡、堂鼓".into(),
            synopsis: "全集测试摘要".into(),
            pace: "natural".into(),
            characters: vec!["陆衡".into()],
            cast: vec![],
            scenes: vec![
                make_scene("1-1 校场", "戒备", 0, "vigilance", 55),
                make_scene("1-2 泥坯房", "压迫", 1400, "standoff", 70),
                make_scene("1-3 松林", "突袭", 3000, "ambush", 82),
                make_scene("1-4 获罪证", "悬疑", 4400, "suspense", 65),
                make_scene("1-5 斩王屠", "反转", 5800, "reversal", 92),
                make_scene("1-5尾 留白", "静默", 6800, "silence", 0),
                make_scene("1-6 分肉", "坚定", 7300, "resolve", 72),
                make_scene("1-7 敌袭", "追逼", 8800, "chase", 86),
            ],
        });
        let dir = tempfile::tempdir().unwrap();
        let cfg = ScoringConfig::default();
        let status = HuimengCloudScoreStatus {
            available: true,
            base_url: "http://localhost:5011".into(),
            has_api_key: true,
            auth_source: "account".into(),
            account_username: Some("ruoshui".into()),
            mode_name: Some("Seed-Audio 1.5".into()),
            min_seconds: 2,
            max_seconds: 30,
            credits_per_second: Some(1.0),
            max_prompt_chars: 2800,
            message: "ok".into(),
        };

        let plan7 = plan_episode_cloud_score_in_dir(
            dir.path(),
            &p,
            &cfg,
            &json!({ "max_cues": 7, "target_duration_s": 28 }),
            Some(status.clone()),
        )
        .unwrap();
        assert_eq!(plan7["add_cue_count"], 7);
        assert_eq!(plan7["source"], "script_context");
        assert_eq!(plan7["quality"]["passed"], true);
        assert!(plan7["quality"]["coverage_ratio"].as_f64().unwrap() >= 0.70);
        assert!(plan7["quality"]["max_gap_ms"].as_u64().unwrap() <= 16_000);
        assert!(plan7["quality"]["boundary_snapped_ratio"].as_f64().unwrap() >= 0.90);
        let add7: Vec<&Value> = plan7["cues"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["action"] == "add")
            .collect();
        assert_eq!(add7.len(), 7);
        for title in ["1-1 校场", "1-2 泥坯房", "1-3 松林", "1-4 获罪证", "1-5 斩王屠", "1-6 分肉", "1-7 敌袭"] {
            assert!(add7.iter().any(|c| c["title"] == title), "missing scene {title}");
        }
        let s5 = add7.iter().find(|c| c["title"] == "1-5 斩王屠").unwrap();
        assert_eq!(s5["start_ms"], 278_550);
        assert_eq!(s5["end_ms"], 316_630);
        assert_eq!(s5["will_tile"], true);
        assert!(plan7["cues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["action"] == "silence" && c["title"] == "1-5尾 留白" && c["start_ms"] == 316_630 && c["end_ms"] == 328_670));

        let plan9 = plan_episode_cloud_score_in_dir(
            dir.path(),
            &p,
            &cfg,
            &json!({ "max_cues": 9, "target_duration_s": 28 }),
            Some(status),
        )
        .unwrap();
        assert_eq!(plan9["add_cue_count"], 9);
        assert_eq!(plan9["quality"]["passed"], true);
        let add9: Vec<&Value> = plan9["cues"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["action"] == "add")
            .collect();
        assert!(add9.iter().any(|c| c["title"].as_str().unwrap_or("").contains("1-2 泥坯房・后段")));
        assert!(add9.iter().any(|c| c["title"].as_str().unwrap_or("").contains("1-6 分肉・后段")));
    }

    fn write_dummy_wav(path: &Path, seconds: u32) {
        let rate: u32 = 16000;
        let samples = rate * seconds;
        let data_bytes = samples * 2;
        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&rate.to_le_bytes());
        buf.extend_from_slice(&(rate * 2).to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..samples {
            let v = ((i as f32 * 0.05).sin() * 4000.0) as i16;
            buf.extend_from_slice(&v.to_le_bytes());
        }
        fs::write(path, buf).unwrap();
    }

    #[test]
    fn series_motif_bank_reuses_across_episodes_and_shifts_with_offset() {
        use crate::editor_core::model::{init_project_from_media, MediaAsset, TrackClip};
        let dir = tempfile::tempdir().unwrap();
        let jobs = dir.path().join("jobs");
        fs::create_dir_all(&jobs).unwrap();
        let wav = jobs.join("ep1-daqian-c01.wav");
        write_dummy_wav(&wav, 28);

        let palette_line = "古代・武侠・肃杀・古琴低弦";
        let legacy_preview = format!(
            "为短剧创作约 28 秒的纯器乐背景音乐（仅器乐，无人声、无对白、无歌声）。主题：{palette_line}；本段剧情：1-1 校场；情绪风格：「戒备加深」；戏剧张力：紧凑推进。配器：古琴"
        );
        let legacy_rec = ScoringJobReceipt {
            job_id: "ep1-daqian-c01".into(),
            provider: "huimeng_cloud".into(),
            model: "Seed-Audio 1.5".into(),
            status: "done".into(),
            fingerprint: "fp1".into(),
            prompt_preview: legacy_preview,
            start_ms: 0,
            duration_s: 28,
            upstream_id: Some("u1".into()),
            log_id: None,
            download_url: None,
            output_wav_path: Some(wav.display().to_string()),
            imported_clip_id: None,
            message: None,
            series_key: None,
            palette_hash: None,
            profile_id: None,
            tension: None,
            title: None,
            created_at: now_iso(),
            updated_at: now_iso(),
        };
        write_receipt_atomic(&jobs.join("ep1-daqian-c01.json"), &legacy_rec).unwrap();

        let mut ep2 = init_project_from_media(
            Some("大乾悍卒_第2集_跨集测试".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: wav.display().to_string(),
                duration_ms: 120_000,
                width: 854,
                height: 480,
                fps: 24.0,
                has_audio: true,
                size_bytes: 0,
                sha256_prefix: "test".into(),
                preview: None,
            },
        );
        ep2.tracks[0].clips = ["第1场・片段1", "第2场・片段1", "第3场・片段1"]
            .iter()
            .enumerate()
            .map(|(i, lbl)| TrackClip {
                clip_id: format!("c{i}"), media_id: "m1".into(), label: lbl.to_string(),
                start_ms: (i as u64) * 35_000, duration_ms: 35_000, source_in_ms: 0,
                speed: 1.0, volume: 1.0, muted: false, locked: false,
                fade_in_ms: 0, fade_out_ms: 0, flip_horizontal: false, rotation: 0, cloud_ref: None,
                transition: None, transition_duration_ms: None, visual_effect: None, flashback_spans: None,
            })
            .collect();
        let mk_dir = |prof: &str, intensity: u8| super::super::script_context::SceneDirection {
            beat: "冲突".into(), intent: "推进".into(), pace: "natural".into(),
            edit_hint: "切镜".into(), preserve_pause: false,
            music_profile: prof.into(), intensity, music_reason: "情绪推进".into(),
            ..Default::default()
        };
        ep2.script_context = Some(super::super::script_context::ScriptContext {
            source_name: "大乾悍卒_第2集".into(),
            analysis_source: "codex".into(),
            episode_arc: "肃杀推进".into(),
            edit_genre: "action".into(),
            recommended_pack: "gufeng_ink".into(),
            genre: "武侠".into(),
            era: "古代".into(),
            style: "写实".into(),
            tone: "肃杀".into(),
            palette: "古琴低弦".into(),
            synopsis: "概要".into(),
            pace: "natural".into(),
            characters: vec!["沈追".into()],
            cast: vec![],
            scenes: vec![
                super::super::script_context::ScriptScene { title: "2-1 开场戒备".into(), mood: "戒备".into(), position: 0, cue_id: None, scene_position: Some(0), location: None, time_of_day: None, direction: Some(mk_dir("vigilance", 60)) },
                super::super::script_context::ScriptScene { title: "2-2 爆发".into(), mood: "反转".into(), position: 3300, cue_id: None, scene_position: Some(1), location: None, time_of_day: None, direction: Some(mk_dir("reversal", 90)) },
                super::super::script_context::ScriptScene { title: "2-3 再戒备".into(), mood: "戒备".into(), position: 6600, cue_id: None, scene_position: Some(2), location: None, time_of_day: None, direction: Some(mk_dir("vigilance", 60)) },
            ],
        });

        let cfg = ScoringConfig::default();
        let status = HuimengCloudScoreStatus {
            available: true, base_url: "http://127.0.0.1:9".into(), has_api_key: true,
            auth_source: "account".into(), account_username: Some("ruoshui".into()),
            mode_name: Some("Seed-Audio 1.5".into()), min_seconds: 2, max_seconds: 30,
            credits_per_second: Some(1.0), max_prompt_chars: 3000, message: "ok".into(),
        };
        let plan = plan_episode_cloud_score_in_dir(&jobs, &ep2, &cfg, &json!({ "max_cues": 3, "reuse_mode": "reuse_first" }), Some(status)).unwrap();
        let adds: Vec<&Value> = plan["cues"].as_array().unwrap().iter().filter(|c| c["action"] == "add").collect();
        assert_eq!(adds.len(), 3);
        assert_eq!(adds[0]["reuse_source"], "series_bank");
        assert_eq!(adds[0]["source_in_ms"], 0);
        assert_eq!(adds[1]["reuse_source"], Value::Null);
        assert_eq!(adds[2]["reuse_source"], "series_bank");
        assert_eq!(adds[2]["source_in_ms"], 6000);
        assert_eq!(plan["bank_hit_count"], 2);
        assert_eq!(plan["new_generation_count"], 1);
    }

    #[test]
    fn intra_episode_cluster_dedupes_same_mood_and_protects_climax() {
        use crate::editor_core::model::{init_project_from_media, MediaAsset, TrackClip};
        let dir = tempfile::tempdir().unwrap();
        let mut p = init_project_from_media(
            Some("全新现代剧_第1集".into()),
            MediaAsset {
                media_id: "m1".into(), path: "ep1.mp4".into(), duration_ms: 90_000,
                width: 854, height: 480, fps: 24.0, has_audio: true, size_bytes: 0,
                sha256_prefix: "test".into(), preview: None,
            },
        );
        p.tracks[0].clips = ["第1场・片段1", "第2场・片段1", "第3场・片段1"]
            .iter()
            .enumerate()
            .map(|(i, label)| TrackClip {
                clip_id: format!("c{i}"), media_id: "m1".into(), label: label.to_string(),
                start_ms: (i as u64) * 30_000, duration_ms: 30_000, source_in_ms: 0,
                speed: 1.0, volume: 1.0, muted: false, locked: false,
                fade_in_ms: 0, fade_out_ms: 0, flip_horizontal: false, rotation: 0, cloud_ref: None,
                transition: None, transition_duration_ms: None, visual_effect: None, flashback_spans: None,
            })
            .collect();
        let mk_dir = |prof: &str, intensity: u8| super::super::script_context::SceneDirection {
            beat: "冲突".into(), intent: "推进".into(), pace: "natural".into(),
            edit_hint: "切镜".into(), preserve_pause: false,
            music_profile: prof.into(), intensity, music_reason: "情绪推进".into(),
            ..Default::default()
        };
        p.script_context = Some(super::super::script_context::ScriptContext {
            source_name: "全新现代剧_第1集".into(),
            analysis_source: "codex".into(),
            episode_arc: "悬疑推进".into(),
            edit_genre: "suspense".into(),
            recommended_pack: "gufeng_ink".into(),
            genre: "都市悬疑".into(),
            era: "现代".into(),
            style: "冷峻".into(),
            tone: "紧张".into(),
            palette: "钢琴大提琴".into(),
            synopsis: "概要".into(),
            pace: "natural".into(),
            characters: vec!["林川".into()],
            cast: vec![],
            scenes: vec![
                super::super::script_context::ScriptScene { title: "1-1 调查".into(), mood: "悬疑".into(), position: 0, cue_id: None, scene_position: Some(0), location: None, time_of_day: None, direction: Some(mk_dir("suspense", 60)) },
                super::super::script_context::ScriptScene { title: "1-2 高潮反转".into(), mood: "反转".into(), position: 3300, cue_id: None, scene_position: Some(1), location: None, time_of_day: None, direction: Some(mk_dir("reversal", 90)) },
                super::super::script_context::ScriptScene { title: "1-3 再调查".into(), mood: "悬疑".into(), position: 6600, cue_id: None, scene_position: Some(2), location: None, time_of_day: None, direction: Some(mk_dir("suspense", 60)) },
            ],
        });
        let cfg = ScoringConfig::default();
        let status = HuimengCloudScoreStatus {
            available: true, base_url: "http://127.0.0.1:9".into(), has_api_key: true,
            auth_source: "account".into(), account_username: Some("ruoshui".into()),
            mode_name: Some("Seed-Audio 1.5".into()), min_seconds: 2, max_seconds: 30,
            credits_per_second: Some(1.0), max_prompt_chars: 3000, message: "ok".into(),
        };
        let plan = plan_episode_cloud_score_in_dir(dir.path(), &p, &cfg, &json!({ "max_cues": 3, "reuse_mode": "reuse_first" }), Some(status.clone())).unwrap();
        let adds: Vec<&Value> = plan["cues"].as_array().unwrap().iter().filter(|c| c["action"] == "add").collect();
        assert_eq!(adds[0]["reuse_source"], Value::Null);
        assert_eq!(adds[1]["reuse_source"], Value::Null);
        assert_eq!(adds[2]["reuse_source"], "episode_cluster");
        assert_eq!(adds[2]["reuse_cue_index"], 0);
        assert_eq!(adds[2]["source_in_ms"], 6000);
        assert_eq!(plan["cluster_hit_count"], 1);
        assert_eq!(plan["new_generation_count"], 2);

        let capped = plan_episode_cloud_score_in_dir(dir.path(), &p, &cfg, &json!({ "max_cues": 3, "reuse_mode": "reuse_first", "max_unique_generations": 1 }), Some(status)).unwrap();
        assert_eq!(capped["new_generation_count"], 1);
    }

    #[test]
    fn library_only_mode_uses_local_music_library_without_cloud_billing() {
        use crate::editor_core::model::{init_project_from_media, MediaAsset, TrackClip};
        let dir = tempfile::tempdir().unwrap();
        let jobs = dir.path().join("jobs");
        let lib = dir.path().join("music-library");
        fs::create_dir_all(&jobs).unwrap();
        fs::create_dir_all(&lib).unwrap();
        write_dummy_wav(&lib.join("悬疑紧迫脉冲 · Suspense Pulse.wav"), 12);
        write_dummy_wav(&lib.join("甜宠温暖旋律 · Warm Romance.wav"), 12);
        let outside = dir.path().join("evil.wav");
        write_dummy_wav(&outside, 5);

        let mut p = init_project_from_media(
            Some("纯曲库测试_第1集".into()),
            MediaAsset {
                media_id: "m1".into(), path: "ep1.mp4".into(), duration_ms: 50_000,
                width: 854, height: 480, fps: 24.0, has_audio: true, size_bytes: 0,
                sha256_prefix: "test".into(), preview: None,
            },
        );
        p.tracks[0].clips = vec![
            TrackClip {
                clip_id: "c0".into(), media_id: "m1".into(), label: "第1场".into(),
                start_ms: 0, duration_ms: 25_000, source_in_ms: 0, speed: 1.0, volume: 1.0,
                muted: false, locked: false, fade_in_ms: 0, fade_out_ms: 0, flip_horizontal: false, rotation: 0, cloud_ref: None,
                transition: None, transition_duration_ms: None, visual_effect: None, flashback_spans: None,
            },
            TrackClip {
                clip_id: "c1".into(), media_id: "m1".into(), label: "第2场".into(),
                start_ms: 25_000, duration_ms: 25_000, source_in_ms: 0, speed: 1.0, volume: 1.0,
                muted: false, locked: false, fade_in_ms: 0, fade_out_ms: 0, flip_horizontal: false, rotation: 0, cloud_ref: None,
                transition: None, transition_duration_ms: None, visual_effect: None, flashback_spans: None,
            },
        ];
        let cfg = ScoringConfig::default();
        let plan = plan_episode_cloud_score_with_lib(
            &jobs, Some(&lib), &p, &cfg,
            &json!({ "max_cues": 2, "reuse_mode": "library_only" }),
            None,
        ).unwrap();
        assert_eq!(plan["new_generation_count"], 0);
        assert_eq!(plan["estimated_credits"], 0.0);
        assert_eq!(plan["library_hit_count"], 2);
        assert_eq!(plan["available"], true);
        assert!(!is_allowed_reuse_path(&outside, &jobs, Some(&lib), &p));
        assert!(is_allowed_reuse_path(&lib.join("悬疑紧迫脉冲 · Suspense Pulse.wav"), &jobs, Some(&lib), &p));
    }

    #[test]
    fn legacy_scoring_config_ignores_removed_huimeng_fields() {
        let raw = r#"{"provider":"auto","huimeng_base_url":"https://old.example","huimeng_api_key":"hm_sk_old","ark_model":"doubao-seed-audio-1-5-261128"}"#;
        let parsed: ScoringConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.provider.as_deref(), Some("auto"));
        assert_eq!(parsed.ark_model.as_deref(), Some("doubao-seed-audio-1-5-261128"));
    }

    #[test]
    fn account_session_scoring_uses_jwt_status_submit_and_query_endpoints() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let wav_dir = tempfile::tempdir().unwrap();
        let wav_file = wav_dir.path().join("mock.wav");
        write_dummy_wav(&wav_file, 2);
        let wav_bytes = fs::read(&wav_file).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{port}");
        let base_url_srv = base_url.clone();
        let seen = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
        let seen_t = Arc::clone(&seen);

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = raw.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_string();
                let target = parts.next().unwrap_or("/").to_string();
                let auth_hdr = raw.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.eq_ignore_ascii_case("authorization") {
                        Some(v.trim().to_string())
                    } else {
                        None
                    }
                });
                seen_t.lock().unwrap().push((format!("{method} {target}"), auth_hdr));
                let (code, ctype, body): (u16, &str, Vec<u8>) = if target == "/api/v1/generate/score/status" {
                    (200, "application/json", json!({
                        "available": true,
                        "mode_name": "Seed-Audio 1.5",
                        "min_seconds": 2,
                        "max_seconds": 30,
                        "credits_per_second": 1.0,
                        "max_prompt_chars": 3000,
                        "message": "云端配乐已就绪"
                    }).to_string().into_bytes())
                } else if target == "/api/v1/generate/score" {
                    (200, "application/json", json!({
                        "task_id": "score-jwt-1",
                        "status": "pending",
                        "is_async": true
                    }).to_string().into_bytes())
                } else if target == "/api/v1/generate/query/score-jwt-1" {
                    (200, "application/json", json!({
                        "task_id": "score-jwt-1",
                        "status": "completed",
                        "result_url": format!("{base_url_srv}/score.wav")
                    }).to_string().into_bytes())
                } else if target == "/score.wav" {
                    (200, "audio/wav", wav_bytes.clone())
                } else {
                    (404, "application/json", b"{}".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });

        let auth = ResolvedHuimengAuth {
            base_url,
            kind: HuimengAuthKind::AccountSession { username: "ruoshui".into() },
            bearer: Some("jwt-score-tok".into()),
            session_path: None,
        };
        let status = fetch_huimeng_cloud_score_status_with_auth(&auth);
        assert!(status.available);
        assert_eq!(status.auth_source, "account");
        assert_eq!(status.account_username.as_deref(), Some("ruoshui"));

        let jobs_dir = tempfile::tempdir().unwrap();
        let tools = FfmpegTools {
            ffmpeg_bin: Path::new("ffmpeg").to_path_buf(),
            ffprobe_bin: Path::new("ffprobe").to_path_buf(),
            encoder: "libx264".into(),
        };
        let res = submit_huimeng_cloud_scoring_job_with_auth(
            jobs_dir.path(),
            &tools,
            None,
            &auth,
            &json!({"prompt": "北境寒冬古琴低弦", "duration_s": 10, "job_id": "jwt_score_job_1"}),
            false,
        )
        .unwrap();
        assert_eq!(res["receipt"]["status"], "done");
        let reqs = seen.lock().unwrap().clone();
        assert!(reqs.iter().any(|(r, h)| r == "GET /api/v1/generate/score/status" && h.as_deref() == Some("Bearer jwt-score-tok")));
        assert!(reqs.iter().any(|(r, h)| r == "POST /api/v1/generate/score" && h.as_deref() == Some("Bearer jwt-score-tok")));
        assert!(reqs.iter().any(|(r, h)| r == "GET /api/v1/generate/query/score-jwt-1" && h.as_deref() == Some("Bearer jwt-score-tok")));
    }

    #[test]
    fn scoring_post_401_removes_uncommitted_receipt_so_relogin_can_retry() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let wav_dir = tempfile::tempdir().unwrap();
        let wav_file = wav_dir.path().join("ok.wav");
        write_dummy_wav(&wav_file, 2);
        let wav_bytes = fs::read(&wav_file).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{port}");
        let base_url_srv = base_url.clone();
        let post_hits = Arc::new(AtomicUsize::new(0));
        let post_hits_t = Arc::clone(&post_hits);

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let first = raw.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let target = parts.next().unwrap_or("/");
                let (code, ctype, body): (u16, &str, Vec<u8>) = if target == "/api/v1/generate/score/status" {
                    (200, "application/json", json!({
                        "available": true, "mode_name": "Seed-Audio 1.5",
                        "min_seconds": 2, "max_seconds": 30, "credits_per_second": 1.0, "max_prompt_chars": 3000
                    }).to_string().into_bytes())
                } else if method == "POST" && target == "/api/v1/generate/score" {
                    if post_hits_t.fetch_add(1, Ordering::Relaxed) == 0 {
                        (401, "application/json", b"{}".to_vec())
                    } else {
                        (200, "application/json", json!({"task_id": "score-retry-ok", "status": "pending"}).to_string().into_bytes())
                    }
                } else if target == "/api/v1/generate/query/score-retry-ok" {
                    (200, "application/json", json!({
                        "task_id": "score-retry-ok", "status": "completed",
                        "result_url": format!("{base_url_srv}/ok.wav")
                    }).to_string().into_bytes())
                } else if target == "/ok.wav" {
                    (200, "audio/wav", wav_bytes.clone())
                } else {
                    (404, "application/json", b"{}".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });

        let auth = ResolvedHuimengAuth {
            base_url,
            kind: HuimengAuthKind::AccountSession { username: "ruoshui".into() },
            bearer: Some("jwt-expired".into()),
            session_path: None,
        };
        let jobs_dir = tempfile::tempdir().unwrap();
        let tools = FfmpegTools {
            ffmpeg_bin: Path::new("ffmpeg").to_path_buf(),
            ffprobe_bin: Path::new("ffprobe").to_path_buf(),
            encoder: "libx264".into(),
        };
        let params = json!({"prompt": "北境寒冬古琴低弦", "duration_s": 10, "job_id": "retry_after_401"});
        let err = submit_huimeng_cloud_scoring_job_with_auth(
            jobs_dir.path(),
            &tools,
            None,
            &auth,
            &params,
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, "AUTH_EXPIRED");
        assert!(!jobs_dir.path().join("retry_after_401.json").exists());

        let ok = submit_huimeng_cloud_scoring_job_with_auth(
            jobs_dir.path(),
            &tools,
            None,
            &auth,
            &params,
            false,
        )
        .unwrap();
        assert_eq!(ok["receipt"]["status"], "done");
    }

    #[test]
    fn scoring_config_encrypts_api_key_and_migrates_legacy_json() {
        let dir = tempfile::tempdir().unwrap();
        let enc = dir.path().join("scoring-config.enc");
        let legacy = dir.path().join("scoring-config.json");
        let cfg = ScoringConfig {
            provider: Some("volc_ark".into()),
            ark_api_key: Some("ark-secret-key-sentinel".into()),
            ..ScoringConfig::default()
        };
        fs::write(&legacy, serde_json::to_vec(&cfg).unwrap()).unwrap();

        let loaded = load_scoring_config_in(&enc);
        assert_eq!(loaded.ark_api_key.as_deref(), Some("ark-secret-key-sentinel"));
        assert!(enc.is_file());
        assert!(!legacy.exists());

        let disk = String::from_utf8_lossy(&fs::read(&enc).unwrap()).to_string();
        assert!(!disk.contains("ark-secret-key-sentinel"));
    }

    #[test]
    fn score_plan_from_auto_plan_maps_cues_and_clamps_to_duration() {
        let proj = crate::editor_core::model::init_project_from_media(
            Some("整集配乐映射".into()),
            crate::editor_core::model::MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/a.mp4".into(),
                duration_ms: 30_000,
                width: 1280,
                height: 720,
                fps: 24.0,
                has_audio: true,
                size_bytes: 1024,
                sha256_prefix: "a".into(),
                preview: None,
            },
        );
        let plan_json = json!({
            "cues": [
                {
                    "action": "silence",
                    "start_ms": 0,
                    "end_ms": 5000,
                    "title": "开场呼吸",
                    "reason": "留白",
                    "prompt_text": ""
                },
                {
                    "action": "add",
                    "start_ms": 5000,
                    "end_ms": 35_000,
                    "title": "紧张推进",
                    "reason": "起冲突",
                    "prompt_text": "低弦急促推进",
                    "reuse_source": "local_library",
                    "reused_audio_path": "/tmp/bgm.mp3",
                    "source_in_ms": 1200
                }
            ]
        });
        let sp = score_plan_from_auto_plan(&proj, &plan_json).unwrap();
        assert_eq!(sp.cues.len(), 2);
        assert_eq!(sp.cues[0].action, "silence");
        assert_eq!(sp.cues[1].end_ms, 30_000);
        assert_eq!(sp.cues[1].music_prompt, "低弦急促推进");
        assert_eq!(sp.cues[1].local_music_path.as_deref(), Some("/tmp/bgm.mp3"));
        assert_eq!(sp.cues[1].music_in_ms, 1200);
        assert_eq!(sp.cues[1].local_source.as_deref(), Some("local_library"));
    }

    #[test]
    fn score_rules_enc_decrypts_and_matches_profiles() {
        let rules = score_rules();
        assert_eq!(rules.schema_version, 1);
        assert_eq!(rules.profiles.len(), scoring_profiles().len());
        for (rule_p, static_p) in rules.profiles.iter().zip(scoring_profiles().iter()) {
            assert_eq!(rule_p.id, static_p.id);
            assert_eq!(rule_p.name, static_p.name);
            assert_eq!(rule_p.tempo, static_p.tempo);
            assert!(!rule_p.canonical_mood_role.is_empty());
        }
    }

    #[test]
    fn cue_arrangement_routes_by_genre_without_leaking_guofeng() {
        let forbidden = ["古琴", "中胡", "低笙", "大阮", "琵琶", "云锣", "堂鼓"];
        let modern_styles = [
            "现代影视短剧原声配乐（纯器乐无歌声）",
            "都市甜宠恋爱",
            "科幻赛博动作",
            "美剧管弦悬疑",
            "爵士蓝调推理",
            "摇滚金属热血",
        ];
        for style in modern_styles {
            for profile in scoring_profiles() {
                let (voices, line) = resolve_cue_arrangement(style, profile.id);
                for inst in forbidden {
                    assert!(
                        !voices.contains(inst) && !line.contains(inst),
                        "style={style} profile={} unexpectedly contained {inst}: {line}",
                        profile.id
                    );
                }
            }
        }
        let (_, gf_line) = resolve_cue_arrangement("古风武侠", "chase");
        assert!(gf_line.contains("大阮") || gf_line.contains("琵琶") || gf_line.contains("中胡"));
    }

    #[test]
    fn cue_sheet_and_episode_plan_apply_arrangement_contrast_and_anti_fragment() {
        let mut proj = crate::editor_core::model::init_project_from_media(
            Some("现代都市悬疑".into()),
            crate::editor_core::model::MediaAsset {
                media_id: "m_p0".into(),
                path: "/tmp/p0.mp4".into(),
                duration_ms: 45_000,
                width: 1280,
                height: 720,
                fps: 24.0,
                has_audio: true,
                size_bytes: 1024,
                sha256_prefix: "p0".into(),
                preview: None,
            },
        );
        let sheet = build_project_cue_sheet(
            &proj,
            &json!({"style": "现代都市原声", "profile": "standoff", "start_ms": 0, "end_ms": 20_000}),
        )
        .unwrap();
        let prompt = sheet["prompt_text"].as_str().unwrap();
        assert!(!prompt.contains("低笙") && !prompt.contains("古琴"));
        assert!(prompt.contains("开场克制"));

        proj.script_context = Some(crate::editor_core::script_context::ScriptContext {
            source_name: "p0-test".into(),
            analysis_source: "codex".into(),
            synopsis: "都市悬疑测试".into(),
            episode_arc: "先日常后突袭再短尾".into(),
            edit_genre: "suspense".into(),
            recommended_pack: crate::editor_core::styles::pack_codes()[0].to_string(),
            era: "现代".into(),
            genre: "都市悬疑".into(),
            style: "现代冷峻".into(),
            tone: "克制".into(),
            palette: "钢琴与大提琴".into(),
            pace: "natural".into(),
            characters: vec![],
            cast: vec![],
            scenes: vec![
                crate::editor_core::script_context::ScriptScene {
                    position: 0,
                    scene_position: None,
                    cue_id: None,
                    location: None,
                    time_of_day: None,
                    title: "日常对话".into(),
                    mood: "日常".into(),
                    direction: Some(crate::editor_core::script_context::SceneDirection {
                        beat: "开场".into(),
                        intent: "交代关系".into(),
                        edit_hint: "稳剪".into(),
                        pace: "natural".into(),
                        preserve_pause: false,
                        music_profile: "daily".into(),
                        intensity: 40,
                        music_reason: "轻松开场".into(),
                        ..Default::default()
                    }),
                },
                crate::editor_core::script_context::ScriptScene {
                    position: 3333,
                    scene_position: None,
                    cue_id: None,
                    location: None,
                    time_of_day: None,
                    title: "突发遇袭".into(),
                    mood: "突袭".into(),
                    direction: Some(crate::editor_core::script_context::SceneDirection {
                        beat: "反转".into(),
                        intent: "制造惊吓".into(),
                        edit_hint: "紧切".into(),
                        pace: "fast".into(),
                        preserve_pause: false,
                        music_profile: "ambush".into(),
                        intensity: 90,
                        music_reason: "突然袭击".into(),
                        ..Default::default()
                    }),
                },
                crate::editor_core::script_context::ScriptScene {
                    position: 8444,
                    scene_position: None,
                    cue_id: None,
                    location: None,
                    time_of_day: None,
                    title: "短留白".into(),
                    mood: "留白".into(),
                    direction: Some(crate::editor_core::script_context::SceneDirection {
                        beat: "喘息".into(),
                        intent: "原声".into(),
                        edit_hint: "留白".into(),
                        pace: "calm".into(),
                        preserve_pause: true,
                        music_profile: "silence".into(),
                        intensity: 0,
                        music_reason: "保留原声".into(),
                        ..Default::default()
                    }),
                },
                crate::editor_core::script_context::ScriptScene {
                    position: 9333,
                    scene_position: None,
                    cue_id: None,
                    location: None,
                    time_of_day: None,
                    title: "碎尾段".into(),
                    mood: "悬疑".into(),
                    direction: Some(crate::editor_core::script_context::SceneDirection {
                        beat: "尾".into(),
                        intent: "收束".into(),
                        edit_hint: "收".into(),
                        pace: "calm".into(),
                        preserve_pause: false,
                        music_profile: "suspense".into(),
                        intensity: 50,
                        music_reason: "只有3秒".into(),
                        ..Default::default()
                    }),
                },
            ],
        });
        let tmp = tempfile::tempdir().unwrap();
        let plan = plan_episode_cloud_score_with_lib(
            tmp.path(),
            None,
            &proj,
            &ScoringConfig::default(),
            &json!({"provider": "huimeng_cloud", "reuse_mode": "fresh"}),
            Some(HuimengCloudScoreStatus {
                available: true,
                base_url: "https://example.invalid".into(),
                has_api_key: true,
                auth_source: "test".into(),
                account_username: Some("u".into()),
                mode_name: Some("Seed".into()),
                min_seconds: 2,
                max_seconds: 30,
                credits_per_second: Some(1.0),
                max_prompt_chars: 3000,
                message: String::new(),
            }),
        )
        .unwrap();
        let cues = plan["cues"].as_array().unwrap();
        let adds: Vec<&Value> = cues.iter().filter(|c| c["action"] == "add").collect();
        assert_eq!(adds.len(), 2, "3秒留白后碎尾段应并入留白：{cues:?}");
        assert_eq!(adds[0]["cut_tail"], true);
        assert_eq!(adds[1]["transition"], "break");
        let p0 = adds[0]["prompt_text"].as_str().unwrap();
        let p1 = adds[1]["prompt_text"].as_str().unwrap();
        assert!(!p0.contains("适合同场无缝衔接延展。"));
        assert!(!p0.contains("古琴") && !p1.contains("琵琶"));
        assert!(p1.contains("打戏去旋律化"));
        assert!(p1.contains("纯器乐背景音乐"), "p1 lost header: {p1}");
        assert!(p1.contains("主题："), "p1 lost palette theme: {p1}");
        assert!(p1.contains("本段剧情：突发遇袭"), "p1 lost scene title: {p1}");
        assert!(p1.contains("影视合奏配器："), "p1 lost arrangement marker: {p1}");
        assert!(p1.contains("暗色低音骤入"), "p1 missing ambush colour phrase: {p1}");
    }

    #[test]
    fn import_scoring_job_aligns_short_take_and_extracts_reference_bpm() {
        let Ok(tools) = super::super::ffmpeg::resolve_ffmpeg_tools() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let sr = 44_100usize;
        let len = sr * 24 / 10; // 2.4s @ 120 BPM (500ms period)
        let mut samples = vec![0.0_f32; len];
        for beat in 0..5 {
            let start = beat * sr / 2;
            let burst = (sr * 35) / 1000;
            for k in 0..burst {
                if start + k >= len {
                    break;
                }
                let env = (1.0 - (k as f32 / burst as f32)).powi(2);
                let t = k as f32 / sr as f32;
                samples[start + k] = 0.65 * env * (2.0 * std::f32::consts::PI * 220.0 * t).sin();
            }
        }
        let job_id = "align_e2e_job_01";
        let wav_path = dir.path().join(format!("{job_id}.wav"));
        super::super::separation::write_pcm16_stereo_wav(&wav_path, &samples, &samples).unwrap();

        let receipt = ScoringJobReceipt {
            job_id: job_id.into(),
            provider: "seed_audio_1_5".into(),
            model: "test".into(),
            status: "done".into(),
            fingerprint: "fp_align_test".into(),
            prompt_preview: "test".into(),
            start_ms: 0,
            duration_s: 4,
            upstream_id: None,
            log_id: None,
            download_url: None,
            output_wav_path: Some(wav_path.display().to_string()),
            imported_clip_id: None,
            message: None,
            series_key: None,
            palette_hash: None,
            profile_id: Some("suspense".into()),
            tension: Some("tense".into()),
            title: None,
            created_at: now_iso(),
            updated_at: now_iso(),
        };
        write_receipt_atomic(&dir.path().join(format!("{job_id}.json")), &receipt).unwrap();

        let asset = MediaAsset {
            media_id: "m_align".into(),
            path: "/tmp/align_demo.mp4".into(),
            duration_ms: 6000,
            width: 1280,
            height: 720,
            fps: 30.0,
            has_audio: true,
            size_bytes: 1000,
            sha256_prefix: "deadbeef".into(),
            preview: None,
        };
        let mut proj = init_project_from_media(Some("AlignTest".into()), asset);
        proj.markers.push(TimelineMarker {
            marker_id: "mk1".into(),
            at_ms: 1000,
            label: "转折点".into(),
            color: "#f59e0b".into(),
        });

        let cue_sheet = build_project_cue_sheet(
            &proj,
            &json!({
                "duration_s": 5,
                "reference_music_path": wav_path.display().to_string(),
            }),
        )
        .unwrap();
        let ref_bpm = cue_sheet["reference_bpm"]
            .as_f64()
            .expect("expected reference_bpm extracted");
        assert!(
            (ref_bpm - 120.0).abs() <= 6.0,
            "expected reference_bpm near 120, got {ref_bpm}"
        );

        let res = import_scoring_job_in_dir(
            dir.path(),
            &tools,
            &mut proj,
            &json!({ "job_id": job_id, "track_id": "a3", "target_bpm": 120.0 }),
        )
        .unwrap();
        assert!(wav_path.is_file(), "original wav must remain untouched");
        assert_eq!(res["align_report"]["extended"], true);
        let clip_dur = res["clip"]["duration_ms"].as_u64().unwrap();
        assert!(
            (3400..=4300).contains(&clip_dur),
            "expected aligned clip duration near 4000ms, got {clip_dur}"
        );
    }
}
