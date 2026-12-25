//! 编译期滚动 XOR 字符串混淆（阻止敏感字面量直接出现在 `.rodata`）。

use zeroize::Zeroizing;

pub mod seed {
    include!(concat!(env!("OUT_DIR"), "/obf_seed.rs"));
}

#[inline]
pub const fn next_mask_byte(state: u64) -> (u8, u64) {
    let mut x = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    ((x & 0xff) as u8, x)
}

pub const fn encrypt_bytes<const N: usize>(plain: &[u8], key: u64) -> [u8; N] {
    let mut out = [0u8; N];
    let mut state = key;
    let mut i = 0;
    while i < N {
        let (mask, next) = next_mask_byte(state);
        state = next;
        out[i] = plain[i] ^ mask;
        i += 1;
    }
    out
}

#[inline(never)]
pub fn decrypt_bytes<const N: usize>(enc: &[u8; N], key: u64) -> Zeroizing<String> {
    let enc_ref = std::hint::black_box(enc);
    let mut state = std::hint::black_box(key);
    let mut buf = Zeroizing::new(Vec::with_capacity(N));
    for &b in enc_ref {
        let (mask, next) = next_mask_byte(state);
        state = next;
        buf.push(b ^ mask);
    }
    let s = String::from_utf8(buf.to_vec()).unwrap_or_default();
    Zeroizing::new(s)
}

#[macro_export]
macro_rules! hm_obf {
    ($lit:literal) => {{
        const _PLAIN: &[u8] = ($lit).as_bytes();
        const _LEN: usize = _PLAIN.len();
        const _KEY: u64 = $crate::obf::seed::OBF_BUILD_SEED
            ^ ((line!() as u64).wrapping_mul(0x517c_c1b7_2722_0a95))
            ^ ((column!() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        const _ENC: [u8; _LEN] = $crate::obf::encrypt_bytes::<_LEN>(_PLAIN, _KEY);
        $crate::obf::decrypt_bytes::<_LEN>(&_ENC, _KEY)
    }};
}

#[cfg(test)]
mod tests {
    #[test]
    fn roundtrips_obfuscated_literals_and_masks_bytes() {
        let s = crate::hm_obf!("frida-agent");
        assert_eq!(s.as_str(), "frida-agent");

        const PLAIN: &[u8] = b"/api/v1/desktop/telemetry/integrity";
        const ENC: [u8; PLAIN.len()] = super::encrypt_bytes::<{ PLAIN.len() }>(PLAIN, 0x1234_5678);
        assert_ne!(&ENC[..], PLAIN);
        assert_eq!(super::decrypt_bytes(&ENC, 0x1234_5678).as_str(), "/api/v1/desktop/telemetry/integrity");
    }
}
