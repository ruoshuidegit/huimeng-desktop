use std::env;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;

use flate2::write::DeflateEncoder;
use flate2::Compression;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};

fn encrypt_styles_snapshot() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let styles_path = manifest_dir.join("../src/timelineStyles.json");
    println!("cargo:rerun-if-changed={}", styles_path.display());

    let plain = fs::read(&styles_path).expect("读取 timelineStyles.json 失败");
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&plain).expect("压缩样式快照失败");
    let mut payload = encoder.finish().expect("结束样式快照压缩失败");

    let rng = SystemRandom::new();
    let mut key_bytes = [0u8; 32];
    let mut mask_a = [0u8; 32];
    let mut nonce_bytes = [0u8; 12];
    rng.fill(&mut key_bytes).expect("生成样式加密密钥失败");
    rng.fill(&mut mask_a).expect("生成样式密钥掩码失败");
    rng.fill(&mut nonce_bytes).expect("生成样式加密随机数失败");

    let mut mask_b = [0u8; 32];
    for i in 0..32 {
        mask_b[i] = key_bytes[i] ^ mask_a[i];
    }

    let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key_bytes).expect("初始化样式加密器失败");
    let key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    key.seal_in_place_append_tag(nonce, Aad::from(b"hm-styles-v1"), &mut payload)
        .expect("加密样式快照失败");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    fs::write(out_dir.join("timeline_styles.enc"), &payload).expect("写入加密样式快照失败");

    let key_rs = format!(
        "const STYLE_KEY_MASK_A: [u8; 32] = {mask_a:?};\n\
         const STYLE_KEY_MASK_B: [u8; 32] = {mask_b:?};\n\
         const STYLE_NONCE: [u8; 12] = {nonce_bytes:?};\n"
    );
    fs::write(out_dir.join("timeline_styles_key.rs"), key_rs).expect("写入样式密钥分片失败");
}

fn encrypt_score_rules_snapshot() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let rules_path = manifest_dir.join("src/editor_core/score_rules.json");
    println!("cargo:rerun-if-changed={}", rules_path.display());

    let plain = fs::read(&rules_path).expect("读取 score_rules.json 失败");
    let rules_json: serde_json::Value =
        serde_json::from_slice(&plain).expect("解析 score_rules.json 失败");
    let profile_ids: std::collections::HashSet<&str> = rules_json["profiles"]
        .as_array()
        .expect("score_rules.json 缺少 profiles 数组")
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect();
    for req_id in ["daily", "resolve", "reversal", "standoff", "ambush", "vigilance"] {
        assert!(
            profile_ids.contains(req_id),
            "score_rules.json 缺少必需配乐模板: {req_id}"
        );
    }
    assert!(
        rules_json["genre_arrangements"]["fallback"].is_object(),
        "score_rules.json 缺少 genre_arrangements.fallback"
    );
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&plain).expect("压缩配乐规则快照失败");
    let mut payload = encoder.finish().expect("结束配乐规则快照压缩失败");

    let rng = SystemRandom::new();
    let mut key_bytes = [0u8; 32];
    let mut mask_a = [0u8; 32];
    let mut nonce_bytes = [0u8; 12];
    rng.fill(&mut key_bytes).expect("生成配乐规则加密密钥失败");
    rng.fill(&mut mask_a).expect("生成配乐规则密钥掩码失败");
    rng.fill(&mut nonce_bytes).expect("生成配乐规则加密随机数失败");

    let mut mask_b = [0u8; 32];
    for i in 0..32 {
        mask_b[i] = key_bytes[i] ^ mask_a[i];
    }

    let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key_bytes).expect("初始化配乐规则加密器失败");
    let key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    key.seal_in_place_append_tag(nonce, Aad::from(b"hm-score-rules-v1"), &mut payload)
        .expect("加密配乐规则快照失败");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    fs::write(out_dir.join("score_rules.enc"), &payload).expect("写入加密配乐规则快照失败");

    let key_rs = format!(
        "const SCORE_RULES_KEY_MASK_A: [u8; 32] = {mask_a:?};\n\
         const SCORE_RULES_KEY_MASK_B: [u8; 32] = {mask_b:?};\n\
         const SCORE_RULES_NONCE: [u8; 12] = {nonce_bytes:?};\n"
    );
    fs::write(out_dir.join("score_rules_key.rs"), key_rs).expect("写入配乐规则密钥分片失败");
}

fn validate_sha256_hex(raw: &str, name: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    assert!(
        trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()),
        "{name} 必须是 64 位十六进制 SHA-256"
    );
    trimmed
}

fn sha256_file(path: &PathBuf) -> String {
    let mut file = File::open(path).expect("读取随包媒体引擎文件失败");
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file.read(&mut buf).expect("计算随包媒体引擎哈希失败");
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    hex::encode(hasher.finalize())
}

fn resolve_manifest_hash(env_name: &str, exe_base: &str) -> Option<String> {
    println!("cargo:rerun-if-env-changed={env_name}");
    if let Ok(val) = env::var(env_name) {
        if !val.trim().is_empty() {
            return Some(validate_sha256_hex(&val, env_name));
        }
    }
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let file_name = if target_os == "windows" {
        format!("{exe_base}.exe")
    } else {
        exe_base.to_string()
    };
    let bundled = manifest_dir.join("resources").join("bin").join(&file_name);
    if bundled.is_file() {
        println!("cargo:rerun-if-changed={}", bundled.display());
        return Some(sha256_file(&bundled));
    }
    None
}

fn generate_ffmpeg_manifest() {
    let ffmpeg_hash = resolve_manifest_hash("HM_FFMPEG_SHA256", "ffmpeg");
    let ffprobe_hash = resolve_manifest_hash("HM_FFPROBE_SHA256", "ffprobe");
    let fmt_opt = |opt: Option<String>| match opt {
        Some(h) => format!("Some(\"{h}\")"),
        None => "None".to_string(),
    };
    let content = format!(
        "pub const BUNDLED_FFMPEG_SHA256: Option<&str> = {};\n\
         pub const BUNDLED_FFPROBE_SHA256: Option<&str> = {};\n",
        fmt_opt(ffmpeg_hash),
        fmt_opt(ffprobe_hash),
    );
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    fs::write(out_dir.join("ffmpeg_manifest.rs"), content).expect("写入 FFmpeg 哈希清单失败");
}

fn generate_security_manifest() {
    use base64::Engine;
    println!("cargo:rerun-if-env-changed=HM_TLS_SPKI_PINS");
    println!("cargo:rerun-if-env-changed=HM_LEASE_PUBKEY_B64");
    println!("cargo:rerun-if-env-changed=HM_LEASE_KEY_EPOCH");
    println!("cargo:rerun-if-env-changed=HM_REQUIRE_RELEASE_ANCHORS");

    let mut pins = Vec::new();
    if let Ok(raw) = env::var("HM_TLS_SPKI_PINS") {
        for part in raw.split(',') {
            let clean = part.trim();
            if clean.is_empty() {
                continue;
            }
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(clean)
                .expect("HM_TLS_SPKI_PINS 必须是合法 Base64");
            assert!(decoded.len() == 32, "每个 SPKI Pin 必须是 32 字节 SHA-256 摘要");
            pins.push(format!("\"{clean}\""));
        }
    }

    let epoch: u32 = env::var("HM_LEASE_KEY_EPOCH")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(1);

    let mut has_pubkey = false;
    let pubkey_section = if let Ok(raw_pk) = env::var("HM_LEASE_PUBKEY_B64") {
        let clean = raw_pk.trim();
        if clean.is_empty() {
            "pub const HAS_EMBEDDED_LEASE_PUBKEY: bool = false;\n\
             pub const LEASE_KEY_EPOCH: u32 = 1;\n\
             pub const LEASE_PUBKEY_MASK_A: [u8; 32] = [0u8; 32];\n\
             pub const LEASE_PUBKEY_MASK_B: [u8; 32] = [0u8; 32];\n"
                .to_string()
        } else {
            let pk_bytes = base64::engine::general_purpose::STANDARD
                .decode(clean)
                .expect("HM_LEASE_PUBKEY_B64 必须是合法 Base64");
            assert!(pk_bytes.len() == 32, "Ed25519 公钥必须是 32 字节");
            has_pubkey = true;
            let rng = SystemRandom::new();
            let mut mask_a = [0u8; 32];
            rng.fill(&mut mask_a).expect("生成租约公钥掩码失败");
            let mut mask_b = [0u8; 32];
            for i in 0..32 {
                mask_b[i] = pk_bytes[i] ^ mask_a[i];
            }
            format!(
                "pub const HAS_EMBEDDED_LEASE_PUBKEY: bool = true;\n\
                 pub const LEASE_KEY_EPOCH: u32 = {epoch};\n\
                 pub const LEASE_PUBKEY_MASK_A: [u8; 32] = {mask_a:?};\n\
                 pub const LEASE_PUBKEY_MASK_B: [u8; 32] = {mask_b:?};\n"
            )
        }
    } else {
        "pub const HAS_EMBEDDED_LEASE_PUBKEY: bool = false;\n\
         pub const LEASE_KEY_EPOCH: u32 = 1;\n\
         pub const LEASE_PUBKEY_MASK_A: [u8; 32] = [0u8; 32];\n\
         pub const LEASE_PUBKEY_MASK_B: [u8; 32] = [0u8; 32];\n"
            .to_string()
    };

    if env::var("HM_REQUIRE_RELEASE_ANCHORS").ok().as_deref() == Some("1") {
        // 域名经 Cloudflare 代理并启用 Universal SSL 自动换证，HM_TLS_SPKI_PINS 保持可选以避免 CA 轮换断网；
        // 应用层 Ed25519 租约验签公钥为强必选项。
        let _ = pins.is_empty();
        assert!(
            has_pubkey,
            "HM_REQUIRE_RELEASE_ANCHORS=1 时必须配置 HM_LEASE_PUBKEY_B64"
        );
    }

    let content = format!(
        "pub const PINNED_SPKI_SHA256_B64: &[&str] = &[{}];\n{pubkey_section}",
        pins.join(", ")
    );
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    fs::write(out_dir.join("security_manifest.rs"), content).expect("写入安全清单失败");
}

fn main() {
    encrypt_styles_snapshot();
    encrypt_score_rules_snapshot();
    generate_ffmpeg_manifest();
    generate_security_manifest();
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/editor_core/intro_vision.m");
        cc::Build::new()
            .file("src/editor_core/intro_vision.m")
            .flag("-fobjc-arc")
            .compile("hm_intro_vision");
        for framework in ["Vision", "CoreGraphics", "Foundation"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
    tauri_build::build()
}
