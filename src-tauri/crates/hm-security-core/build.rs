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

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let rng = SystemRandom::new();
    write_obf_seed(&out_dir, &rng);
}
