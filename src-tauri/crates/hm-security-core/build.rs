use std::env;
use std::fs;
use std::path::PathBuf;

use ring::rand::{SecureRandom, SystemRandom};

fn write_obf_seed(out_dir: &PathBuf, rng: &SystemRandom) {
    let mut seed_bytes = [0u8; 8];
    rng.fill(&mut seed_bytes).expect("生成混淆种子失败");
    let seed = u64::from_le_bytes(seed_bytes);
    let content = format!("pub const OBF_BUILD_SEED: u64 = 0x{seed:016x}u64;\n");
    fs::write(out_dir.join("obf_seed.rs"), content).expect("写入 obf_seed.rs 失败");
}

fn xor_mask_block(bytes: &[u8], rng: &SystemRandom) -> (Vec<u8>, Vec<u8>) {
    let mut mask_a = vec![0u8; bytes.len()];
    rng.fill(&mut mask_a).expect("生成签名锚点掩码失败");
    let mask_b: Vec<u8> = bytes
        .iter()
        .zip(mask_a.iter())
        .map(|(p, a)| p ^ a)
        .collect();
    (mask_a, mask_b)
}

fn write_signing_anchor(out_dir: &PathBuf, rng: &SystemRandom) {
    println!("cargo:rerun-if-env-changed=HM_APPLE_TEAM_ID");
    println!("cargo:rerun-if-env-changed=HM_WINDOWS_PUBLISHER_SHA256");

    let apple_team = env::var("HM_APPLE_TEAM_ID").unwrap_or_default();
    let apple_team = apple_team.trim();
    let apple_section = if apple_team.is_empty() {
        "pub const APPLE_TEAM_MASK_A: &[u8] = &[];\n\
         pub const APPLE_TEAM_MASK_B: &[u8] = &[];\n"
            .to_string()
    } else {
        assert!(
            apple_team.len() == 10 && apple_team.bytes().all(|b| b.is_ascii_alphanumeric()),
            "HM_APPLE_TEAM_ID 必须为 10 位 ASCII 字母数字"
        );
        let (ma, mb) = xor_mask_block(apple_team.as_bytes(), rng);
        format!(
            "pub const APPLE_TEAM_MASK_A: &[u8] = &{ma:?};\n\
             pub const APPLE_TEAM_MASK_B: &[u8] = &{mb:?};\n"
        )
    };

    let win_fp = env::var("HM_WINDOWS_PUBLISHER_SHA256").unwrap_or_default();
    let win_fp = win_fp.trim().to_ascii_lowercase();
    let win_section = if win_fp.is_empty() {
        "pub const WIN_PUB_MASK_A: &[u8] = &[];\n\
         pub const WIN_PUB_MASK_B: &[u8] = &[];\n"
            .to_string()
    } else {
        assert!(
            win_fp.len() == 64 && win_fp.bytes().all(|b| b.is_ascii_hexdigit()),
            "HM_WINDOWS_PUBLISHER_SHA256 必须为 64 位十六进制字符串"
        );
        let (ma, mb) = xor_mask_block(win_fp.as_bytes(), rng);
        format!(
            "pub const WIN_PUB_MASK_A: &[u8] = &{ma:?};\n\
             pub const WIN_PUB_MASK_B: &[u8] = &{mb:?};\n"
        )
    };

    fs::write(
        out_dir.join("signing_anchor.rs"),
        format!("{apple_section}{win_section}"),
    )
    .expect("写入 signing_anchor.rs 失败");
}

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let rng = SystemRandom::new();
    write_obf_seed(&out_dir, &rng);
    write_signing_anchor(&out_dir, &rng);

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-lib=framework=Security");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
    }
}
