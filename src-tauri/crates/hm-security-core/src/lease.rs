//! 纯密码学 Ed25519 72h 离线租约验签、HKDF 密钥派生、AEAD 样式解封与 HMAC-SHA256 请求签名核心。

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::hkdf::{KeyType, Salt, HKDF_SHA256};
use ring::hmac;
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

pub const CLOCK_SKEW_TOLERANCE_SECS: i64 = 600;

struct Key32;
impl KeyType for Key32 {
    fn len(&self) -> usize {
        32
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopLease {
    pub lease_id: String,
    pub ver: u32,
    pub uid: i64,
    pub member_level: i64,
    pub features: Vec<String>,
    pub device_id_hash: String,
    pub min_client_ver: String,
    pub iat: i64,
    pub exp: i64,
    pub key_epoch: u32,
    #[serde(default)]
    pub asset_wrap_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedLeaseEnvelope {
    pub lease_payload_b64: String,
    pub lease_sig_b64: String,
    pub public_key_b64: String,
    pub key_epoch: u32,
    pub server_unix_ts: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseVerifyError {
    InvalidEncoding,
    InvalidSignature,
    DeviceMismatch,
    UpgradeRequired(String),
    ClockRollbackRequiresOnline,
    Expired,
    NotYetValid,
}

impl LeaseVerifyError {
    pub fn message(&self) -> &'static str {
        match self {
            Self::InvalidEncoding => "授权租约格式无效，请重新联网续签",
            Self::InvalidSignature => "授权租约签名校验失败，请重新登录",
            Self::DeviceMismatch => "授权租约与当前设备不匹配，请重新登录",
            Self::UpgradeRequired(_) => "当前客户端版本过低，请更新至最新版本",
            Self::ClockRollbackRequiresOnline => "检测到系统时间异常回拨，请联网校准后继续使用高级功能",
            Self::Expired => "离线授权已过期，请联网自动续签",
            Self::NotYetValid => "授权租约尚未生效，请校准系统时间或联网重试",
        }
    }
}

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().trim_start_matches('v');
    let mut parts = clean.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch_raw = parts.next()?;
    let patch_digits: String = patch_raw
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let patch = patch_digits.parse::<u64>().ok()?;
    Some((major, minor, patch))
}

pub fn semver_gte(actual: &str, minimum: &str) -> bool {
    let Some(min_v) = parse_semver(minimum) else {
        return true;
    };
    let Some(act_v) = parse_semver(actual) else {
        return false;
    };
    act_v >= min_v
}

pub fn hkdf_derive_32(ikm: &[u8], salt: &[u8], info: &[u8]) -> Result<[u8; 32], &'static str> {
    let salt_obj = Salt::new(HKDF_SHA256, salt);
    let prk = salt_obj.extract(ikm);
    let info_slice = [info];
    let okm = prk.expand(&info_slice, Key32).map_err(|_| "密钥派生失败")?;
    let mut out = [0u8; 32];
    okm.fill(&mut out).map_err(|_| "密钥填充失败")?;
    Ok(out)
}

pub fn verify_ed25519_lease_core(
    envelope: &SignedLeaseEnvelope,
    pubkey_32: &[u8; 32],
    expected_device_hash: &str,
    current_client_ver: &str,
    hwm_utc: i64,
    monotonic_est_utc: i64,
    now_utc: i64,
) -> Result<DesktopLease, LeaseVerifyError> {
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(envelope.lease_payload_b64.trim())
        .map_err(|_| LeaseVerifyError::InvalidEncoding)?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(envelope.lease_sig_b64.trim())
        .map_err(|_| LeaseVerifyError::InvalidEncoding)?;

    let verifier = UnparsedPublicKey::new(&ED25519, pubkey_32);
    verifier
        .verify(&payload_bytes, &sig_bytes)
        .map_err(|_| LeaseVerifyError::InvalidSignature)?;

    let lease: DesktopLease =
        serde_json::from_slice(&payload_bytes).map_err(|_| LeaseVerifyError::InvalidEncoding)?;

    if lease.device_id_hash != expected_device_hash {
        return Err(LeaseVerifyError::DeviceMismatch);
    }
    if !semver_gte(current_client_ver, &lease.min_client_ver) {
        return Err(LeaseVerifyError::UpgradeRequired(lease.min_client_ver));
    }

    if now_utc + CLOCK_SKEW_TOLERANCE_SECS < hwm_utc {
        return Err(LeaseVerifyError::ClockRollbackRequiresOnline);
    }

    let effective_now = now_utc
        .max(hwm_utc)
        .max(monotonic_est_utc.min(now_utc + 86_400 * 30));

    if lease.iat > effective_now + CLOCK_SKEW_TOLERANCE_SECS {
        return Err(LeaseVerifyError::NotYetValid);
    }
    if effective_now > lease.exp {
        return Err(LeaseVerifyError::Expired);
    }

    Ok(lease)
}

pub fn unwrap_asset_key_core(
    device_secret: &[u8],
    lease_id: &str,
    wrapped_b64: &str,
) -> Result<[u8; 32], &'static str> {
    let blob = URL_SAFE_NO_PAD
        .decode(wrapped_b64.trim())
        .map_err(|_| "样式密钥格式无效")?;
    if blob.len() < 12 + CHACHA20_POLY1305.tag_len() {
        return Err("样式密钥长度无效");
    }
    let nonce_bytes: [u8; 12] = blob[..12].try_into().map_err(|_| "样式密钥长度无效")?;
    let mut buf = blob[12..].to_vec();

    let mut wrap_key_bytes =
        hkdf_derive_32(device_secret, b"huimeng-asset-wrap-v1", lease_id.as_bytes())?;
    let unbound =
        UnboundKey::new(&CHACHA20_POLY1305, &wrap_key_bytes).map_err(|_| "初始化解封密钥失败")?;
    wrap_key_bytes.zeroize();
    let key = LessSafeKey::new(unbound);
    let aad = format!("hm-wrap-v1:{lease_id}");
    let plain = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(aad.as_bytes()),
            &mut buf,
        )
        .map_err(|_| "样式密钥解封失败")?;
    let out: [u8; 32] = plain.try_into().map_err(|_| "样式内容密钥长度无效")?;
    buf.zeroize();
    Ok(out)
}

pub fn decrypt_style_pack_core(
    cek: &[u8; 32],
    pack_code: &str,
    nonce_b64: &str,
    ciphertext_b64: &str,
) -> Result<Vec<u8>, &'static str> {
    let nonce_vec = URL_SAFE_NO_PAD
        .decode(nonce_b64.trim())
        .map_err(|_| "样式包随机数无效")?;
    let nonce_bytes: [u8; 12] = nonce_vec
        .try_into()
        .map_err(|_| "样式包随机数长度无效")?;
    let mut buf = URL_SAFE_NO_PAD
        .decode(ciphertext_b64.trim())
        .map_err(|_| "样式包密文无效")?;
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, cek).map_err(|_| "初始化样式包解密器失败")?;
    let key = LessSafeKey::new(unbound);
    let aad = format!("hm-style-pack-v1:{pack_code}");
    let plain = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(aad.as_bytes()),
            &mut buf,
        )
        .map_err(|_| "高级样式包解密失败")?;
    let out = plain.to_vec();
    buf.zeroize();
    Ok(out)
}

pub fn compute_request_signature_hex_core(
    device_secret: &[u8],
    device_id_hash: &str,
    method: &str,
    path: &str,
    body: &[u8],
    timestamp: &str,
    nonce: &str,
    client_ver: &str,
) -> Result<String, &'static str> {
    let mut sig_key_bytes = hkdf_derive_32(
        device_secret,
        b"huimeng-req-sig-v1",
        device_id_hash.as_bytes(),
    )?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, &sig_key_bytes);
    sig_key_bytes.zeroize();
    let body_hash = hex::encode(Sha256::digest(body));
    let canonical = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        path,
        body_hash,
        timestamp,
        nonce,
        client_ver
    );
    let tag = hmac::sign(&key, canonical.as_bytes());
    Ok(hex::encode(tag.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::{SecureRandom, SystemRandom};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    #[test]
    fn core_lease_aead_and_hmac_roundtrip() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let pub_arr: [u8; 32] = kp.public_key().as_ref().try_into().unwrap();
        let now = 1_800_000_000i64;
        let lease = DesktopLease {
            lease_id: "lease_core_1".into(),
            ver: 1,
            uid: 99,
            member_level: 4,
            features: vec!["export_clean_mp4".into()],
            device_id_hash: "sha256:coredev".into(),
            min_client_ver: "0.3.0".into(),
            iat: now - 10,
            exp: now + 3600,
            key_epoch: 1,
            asset_wrap_key: String::new(),
        };
        let payload = serde_json::to_vec(&lease).unwrap();
        let sig = kp.sign(&payload);
        use base64::engine::general_purpose::STANDARD;
        let env = SignedLeaseEnvelope {
            lease_payload_b64: URL_SAFE_NO_PAD.encode(&payload),
            lease_sig_b64: URL_SAFE_NO_PAD.encode(sig.as_ref()),
            public_key_b64: STANDARD.encode(kp.public_key().as_ref()),
            key_epoch: 1,
            server_unix_ts: now,
        };
        let ok = verify_ed25519_lease_core(&env, &pub_arr, "sha256:coredev", "0.3.1", now, now, now)
            .unwrap();
        assert_eq!(ok.uid, 99);
        assert_eq!(
            verify_ed25519_lease_core(&env, &pub_arr, "sha256:coredev", "0.3.1", now + 7200, now, now)
                .unwrap_err(),
            LeaseVerifyError::ClockRollbackRequiresOnline
        );

        let mut dev_secret = [0u8; 32];
        let mut cek = [0u8; 32];
        let mut nonce = [0u8; 12];
        rng.fill(&mut dev_secret).unwrap();
        rng.fill(&mut cek).unwrap();
        rng.fill(&mut nonce).unwrap();
        let wk = hkdf_derive_32(&dev_secret, b"huimeng-asset-wrap-v1", b"lease_core_1").unwrap();
        let k = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &wk).unwrap());
        let mut buf = cek.to_vec();
        k.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(b"hm-wrap-v1:lease_core_1"),
            &mut buf,
        )
        .unwrap();
        let mut full = nonce.to_vec();
        full.extend_from_slice(&buf);
        assert_eq!(
            unwrap_asset_key_core(&dev_secret, "lease_core_1", &URL_SAFE_NO_PAD.encode(full)).unwrap(),
            cek
        );
    }
}
