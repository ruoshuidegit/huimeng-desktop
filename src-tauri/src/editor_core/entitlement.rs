//! 设备指纹、Ed25519 72h 离线授权租约、单调高水位防时钟回拨、AEAD 样式解封、HMAC 请求签名与静默降级策略。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use hm_security_core::{hm_obf, lease as core_lease, taint};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::model::{editor_data_root, EditorError};
use super::secure_store;

pub use core_lease::{
    parse_semver, semver_gte, DesktopLease, LeaseVerifyError, SignedLeaseEnvelope,
};

const LEASE_FILE_NAME: &str = "entitlement-lease.enc";
const CLOCK_HWM_FILE_NAME: &str = "clock-hwm.enc";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClockWatermark {
    high_water_utc: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntitlementSnapshot {
    pub active: bool,
    pub reason: String,
    pub member_level: i64,
    pub features: Vec<String>,
    pub expires_at_unix: Option<i64>,
    pub clock_rollback_detected: bool,
    pub device_id_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSecurityPolicy {
    pub add_trial_watermark: bool,
    pub trace_id: Option<String>,
}

static SERVER_CLOCK_OFFSET_SECS: AtomicI64 = AtomicI64::new(0);

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn update_server_clock_offset(server_unix_ts: i64) {
    if server_unix_ts > 0 {
        SERVER_CLOCK_OFFSET_SECS.store(server_unix_ts.saturating_sub(unix_now_secs()), Ordering::SeqCst);
    }
}

pub fn calibrated_unix_now_secs() -> i64 {
    unix_now_secs().saturating_add(SERVER_CLOCK_OFFSET_SECS.load(Ordering::SeqCst))
}

fn process_clock_anchor() -> &'static (Instant, i64) {
    static ANCHOR: OnceLock<(Instant, i64)> = OnceLock::new();
    ANCHOR.get_or_init(|| (Instant::now(), unix_now_secs()))
}

pub fn current_device_id_hash() -> String {
    let anchor = secure_store::read_machine_anchor_pub();
    let mut hasher = Sha256::new();
    let salt = hm_obf!("huimeng-device-id-v1|");
    hasher.update(salt.as_bytes());
    hasher.update(anchor.as_bytes());
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

pub fn current_platform_label() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "macos_arm64"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "macos_x64"
    } else if cfg!(target_os = "windows") {
        "windows_x64"
    } else {
        "linux_x64"
    }
}

fn lease_path() -> Result<PathBuf, EditorError> {
    Ok(editor_data_root()?.join(LEASE_FILE_NAME))
}

fn clock_hwm_path() -> Result<PathBuf, EditorError> {
    Ok(editor_data_root()?.join(CLOCK_HWM_FILE_NAME))
}

pub fn save_signed_lease(envelope: &SignedLeaseEnvelope) -> Result<(), EditorError> {
    let path = lease_path()?;
    secure_store::save_encrypted_json(&path, None, "entitlement-lease", envelope)?;
    if envelope.server_unix_ts > 0 {
        if let Ok(hwm_p) = clock_hwm_path() {
            record_server_clock_at(&hwm_p, envelope.server_unix_ts);
        }
    }
    Ok(())
}

pub fn load_signed_lease() -> Option<SignedLeaseEnvelope> {
    let path = lease_path().ok()?;
    secure_store::load_encrypted_or_migrate_json(&path, None, "entitlement-lease")
}

pub fn clear_signed_lease() {
    if let Ok(path) = lease_path() {
        secure_store::secure_delete_file(&path);
    }
}

pub fn record_server_clock_at(hwm_path: &Path, server_unix_ts: i64) {
    if server_unix_ts <= 0 {
        return;
    }
    let prev = secure_store::load_encrypted_or_migrate_json::<ClockWatermark>(
        hwm_path,
        None,
        "clock-hwm",
    )
    .map(|w| w.high_water_utc)
    .unwrap_or(0);
    if server_unix_ts > prev {
        let _ = secure_store::save_encrypted_json(
            hwm_path,
            None,
            "clock-hwm",
            &ClockWatermark {
                high_water_utc: server_unix_ts,
            },
        );
    }
}

pub fn record_server_clock(server_unix_ts: i64) {
    update_server_clock_offset(server_unix_ts);
    if let Ok(hwm_p) = clock_hwm_path() {
        record_server_clock_at(&hwm_p, server_unix_ts);
    }
}

pub fn verify_signed_lease_at(
    envelope: &SignedLeaseEnvelope,
    pubkey_32: &[u8; 32],
    expected_device_hash: &str,
    current_client_ver: &str,
    hwm_path: Option<&Path>,
    now_utc: i64,
) -> Result<DesktopLease, LeaseVerifyError> {
    let mut hwm = 0i64;
    if let Some(p) = hwm_path {
        hwm = secure_store::load_encrypted_or_migrate_json::<ClockWatermark>(p, None, "clock-hwm")
            .map(|w| w.high_water_utc)
            .unwrap_or(0);
    }
    let (inst, base_utc) = process_clock_anchor();
    let monotonic_est = base_utc.saturating_add(inst.elapsed().as_secs() as i64);
    let lease = core_lease::verify_ed25519_lease_core(
        envelope,
        pubkey_32,
        expected_device_hash,
        current_client_ver,
        hwm,
        monotonic_est,
        now_utc,
    )?;
    if let Some(p) = hwm_path {
        if now_utc > hwm {
            let _ = secure_store::save_encrypted_json(
                p,
                None,
                "clock-hwm",
                &ClockWatermark {
                    high_water_utc: now_utc,
                },
            );
        }
    }
    Ok(lease)
}

fn resolve_pubkey_for_envelope(envelope: &SignedLeaseEnvelope) -> Option<[u8; 32]> {
    if let Some((epoch, embedded)) = super::tls_pinning::embedded_lease_pubkey() {
        if envelope.key_epoch == epoch {
            return Some(embedded);
        }
    }
    // 商业发布包强制要求编译期内置公钥，杜绝被替换响应公钥。
    if cfg!(feature = "commercial-gui") {
        return None;
    }
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    let raw = STANDARD.decode(envelope.public_key_b64.trim()).ok()?;
    raw.try_into().ok()
}

pub fn load_verified_active_lease() -> Result<DesktopLease, LeaseVerifyError> {
    let envelope = load_signed_lease().ok_or(LeaseVerifyError::Expired)?;
    let pubkey = resolve_pubkey_for_envelope(&envelope).ok_or(LeaseVerifyError::InvalidSignature)?;
    let dev_hash = current_device_id_hash();
    let hwm_p = clock_hwm_path().ok();
    verify_signed_lease_at(
        &envelope,
        &pubkey,
        &dev_hash,
        env!("CARGO_PKG_VERSION"),
        hwm_p.as_deref(),
        unix_now_secs(),
    )
}

pub fn current_entitlement_snapshot() -> EntitlementSnapshot {
    let dev_hash = current_device_id_hash();
    match load_verified_active_lease() {
        Ok(lease) => EntitlementSnapshot {
            active: true,
            reason: "ok".into(),
            member_level: lease.member_level,
            features: lease.features,
            expires_at_unix: Some(lease.exp),
            clock_rollback_detected: false,
            device_id_hash: dev_hash,
        },
        Err(err) => EntitlementSnapshot {
            active: false,
            reason: err.message().into(),
            member_level: 1,
            features: Vec::new(),
            expires_at_unix: None,
            clock_rollback_detected: matches!(err, LeaseVerifyError::ClockRollbackRequiresOnline),
            device_id_hash: dev_hash,
        },
    }
}

pub fn require_commercial_feature(feature: &str) -> Result<(), EditorError> {
    if !cfg!(feature = "commercial-gui") {
        return Ok(());
    }
    let lease = load_verified_active_lease()
        .map_err(|e| EditorError::new("ENTITLEMENT_REQUIRED", 403, e.message()))?;
    if !lease.features.iter().any(|f| f == feature) {
        return Err(EditorError::new(
            "ENTITLEMENT_REQUIRED",
            403,
            "当前账号未开通该高级权益，请升级会员后重试",
        ));
    }
    Ok(())
}

/// 纯函数：按三态解析导出水印与追踪码策略。
/// - 污点态：可见试用水印 + 不可逆非 PII 追踪码
/// - 商业版免费态（未持有 `export_clean_mp4`）：可见试用水印 + 无追踪码
/// - 正常会员态 / 开发构建：无水印无追踪码
pub fn resolve_export_policy_for(
    tainted: bool,
    commercial_gui: bool,
    has_clean_mp4: bool,
    uid: i64,
    dev_hash: &str,
    lease_id: &str,
) -> ExportSecurityPolicy {
    if tainted {
        return ExportSecurityPolicy {
            add_trial_watermark: true,
            trace_id: Some(taint::compute_export_trace_id(uid, dev_hash, lease_id)),
        };
    }
    if commercial_gui && !has_clean_mp4 {
        return ExportSecurityPolicy {
            add_trial_watermark: true,
            trace_id: None,
        };
    }
    ExportSecurityPolicy {
        add_trial_watermark: false,
        trace_id: None,
    }
}

/// 导出安全策略：正常会员与开发态洁净导出；免费商业版叠加可见试用水印；污点态叠加水印与不可逆追踪码。
pub fn resolve_export_security_policy() -> ExportSecurityPolicy {
    let tainted = taint::should_degrade_silently();
    let dev_hash = if tainted {
        current_device_id_hash()
    } else {
        String::new()
    };
    let lease_opt = if tainted || cfg!(feature = "commercial-gui") {
        load_verified_active_lease().ok()
    } else {
        None
    };
    let has_clean_mp4 = lease_opt
        .as_ref()
        .is_some_and(|l| l.features.iter().any(|f| f == "export_clean_mp4"));
    let (uid, lease_id) = lease_opt
        .map(|l| (l.uid, l.lease_id))
        .unwrap_or((0, "none".to_string()));
    resolve_export_policy_for(
        tainted,
        cfg!(feature = "commercial-gui"),
        has_clean_mp4,
        uid,
        &dev_hash,
        &lease_id,
    )
}

pub fn unwrap_asset_key(
    device_secret: &[u8],
    lease_id: &str,
    wrapped_b64: &str,
) -> Result<[u8; 32], EditorError> {
    core_lease::unwrap_asset_key_core(device_secret, lease_id, wrapped_b64)
        .map_err(|msg| EditorError::new("ASSET_KEY_INVALID", 403, msg))
}

pub fn decrypt_style_pack_json(
    cek: &[u8; 32],
    pack_code: &str,
    nonce_b64: &str,
    ciphertext_b64: &str,
) -> Result<Vec<u8>, EditorError> {
    core_lease::decrypt_style_pack_core(cek, pack_code, nonce_b64, ciphertext_b64)
        .map_err(|msg| EditorError::new("STYLE_DECRYPT_FAILED", 403, msg))
}

pub fn compute_request_signature_hex(
    device_secret: &[u8],
    device_id_hash: &str,
    method: &str,
    path: &str,
    body: &[u8],
    timestamp: &str,
    nonce: &str,
    client_ver: &str,
) -> Result<String, EditorError> {
    core_lease::compute_request_signature_hex_core(
        device_secret,
        device_id_hash,
        method,
        path,
        body,
        timestamp,
        nonce,
        client_ver,
    )
    .map_err(EditorError::io_error)
}

pub fn build_signed_headers(
    device_secret: &[u8],
    device_id_hash: &str,
    client_ver: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<Vec<(String, String)>, EditorError> {
    let ts = calibrated_unix_now_secs().to_string();
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let sig = compute_request_signature_hex(
        device_secret,
        device_id_hash,
        method,
        path,
        body,
        &ts,
        &nonce,
        client_ver,
    )?;
    Ok(vec![
        (hm_obf!("X-HM-Client-Ver").to_string(), client_ver.to_string()),
        (hm_obf!("X-HM-Device-Id").to_string(), device_id_hash.to_string()),
        (hm_obf!("X-HM-Timestamp").to_string(), ts),
        (hm_obf!("X-HM-Nonce").to_string(), nonce),
        (hm_obf!("X-HM-Sig").to_string(), sig),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    use base64::Engine;
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
    use ring::rand::{SecureRandom, SystemRandom};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn sign_lease(keypair: &Ed25519KeyPair, lease: &DesktopLease, now: i64) -> SignedLeaseEnvelope {
        let payload = serde_json::to_vec(lease).unwrap();
        let sig = keypair.sign(&payload);
        SignedLeaseEnvelope {
            lease_payload_b64: URL_SAFE_NO_PAD.encode(&payload),
            lease_sig_b64: URL_SAFE_NO_PAD.encode(sig.as_ref()),
            public_key_b64: STANDARD.encode(keypair.public_key().as_ref()),
            key_epoch: lease.key_epoch,
            server_unix_ts: now,
        }
    }

    #[test]
    fn ed25519_lease_verification_tamper_device_version_and_clock_rollback() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let pub_arr: [u8; 32] = kp.public_key().as_ref().try_into().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let hwm = dir.path().join("clock-hwm.enc");
        let now = unix_now_secs();
        let dev_hash = "sha256:device_test_001";

        let lease = DesktopLease {
            lease_id: "lease_test_1".into(),
            ver: 1,
            uid: 42,
            member_level: 4,
            features: vec!["export_clean_mp4".into(), "style_pack_pro".into()],
            device_id_hash: dev_hash.into(),
            min_client_ver: "0.3.0".into(),
            iat: now - 60,
            exp: now + 72 * 3600,
            key_epoch: 1,
            asset_wrap_key: String::new(),
        };
        let env = sign_lease(&kp, &lease, now);

        let ok = verify_signed_lease_at(&env, &pub_arr, dev_hash, "0.3.1", Some(&hwm), now).unwrap();
        assert_eq!(ok.uid, 42);

        assert_eq!(
            verify_signed_lease_at(&env, &pub_arr, "sha256:other", "0.3.1", Some(&hwm), now)
                .unwrap_err(),
            LeaseVerifyError::DeviceMismatch
        );

        assert!(matches!(
            verify_signed_lease_at(&env, &pub_arr, dev_hash, "0.2.9", Some(&hwm), now),
            Err(LeaseVerifyError::UpgradeRequired(_))
        ));

        let mut tampered = env.clone();
        let mut raw = URL_SAFE_NO_PAD.decode(&tampered.lease_payload_b64).unwrap();
        raw[0] ^= 0x01;
        tampered.lease_payload_b64 = URL_SAFE_NO_PAD.encode(raw);
        assert_eq!(
            verify_signed_lease_at(&tampered, &pub_arr, dev_hash, "0.3.1", Some(&hwm), now)
                .unwrap_err(),
            LeaseVerifyError::InvalidSignature
        );

        record_server_clock_at(&hwm, now + 3600);
        assert_eq!(
            verify_signed_lease_at(&env, &pub_arr, dev_hash, "0.3.1", Some(&hwm), now - 172_800)
                .unwrap_err(),
            LeaseVerifyError::ClockRollbackRequiresOnline
        );
    }

    #[test]
    fn unwrap_key_decrypt_style_pack_and_hmac_headers_work() {
        let rng = SystemRandom::new();
        let mut dev_secret = [0u8; 32];
        let mut cek = [0u8; 32];
        let mut wrap_nonce = [0u8; 12];
        let mut pack_nonce = [0u8; 12];
        rng.fill(&mut dev_secret).unwrap();
        rng.fill(&mut cek).unwrap();
        rng.fill(&mut wrap_nonce).unwrap();
        rng.fill(&mut pack_nonce).unwrap();

        let wrap_key_bytes =
            core_lease::hkdf_derive_32(&dev_secret, b"huimeng-asset-wrap-v1", b"lease_abc").unwrap();
        let wrap_key =
            LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &wrap_key_bytes).unwrap());
        let mut wrapped_buf = cek.to_vec();
        wrap_key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(wrap_nonce),
                Aad::from(b"hm-wrap-v1:lease_abc"),
                &mut wrapped_buf,
            )
            .unwrap();
        let mut full_wrap = wrap_nonce.to_vec();
        full_wrap.extend_from_slice(&wrapped_buf);
        let wrapped_b64 = URL_SAFE_NO_PAD.encode(full_wrap);

        let unwrapped = unwrap_asset_key(&dev_secret, "lease_abc", &wrapped_b64).unwrap();
        assert_eq!(unwrapped, cek);

        let pack_key = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &cek).unwrap());
        let mut ct = br#"{"pack_code":"gufeng_ink"}"#.to_vec();
        pack_key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(pack_nonce),
                Aad::from(b"hm-style-pack-v1:gufeng_ink"),
                &mut ct,
            )
            .unwrap();
        let nonce_b64 = URL_SAFE_NO_PAD.encode(pack_nonce);
        let ct_b64 = URL_SAFE_NO_PAD.encode(&ct);

        let plain = decrypt_style_pack_json(&unwrapped, "gufeng_ink", &nonce_b64, &ct_b64).unwrap();
        assert_eq!(plain, br#"{"pack_code":"gufeng_ink"}"#);
        assert!(decrypt_style_pack_json(&unwrapped, "modern_urban", &nonce_b64, &ct_b64).is_err());

        let hdrs = build_signed_headers(
            &dev_secret,
            "sha256:abc",
            "0.3.1",
            "POST",
            "/api/v1/desktop/entitlement/lease",
            b"{}",
        )
        .unwrap();
        assert_eq!(hdrs.len(), 5);
        assert_eq!(hdrs[0].0, "X-HM-Client-Ver");
        let sig1 = compute_request_signature_hex(
            &dev_secret,
            "sha256:abc",
            "POST",
            "/p",
            b"{}",
            "100",
            "n1",
            "0.3.1",
        )
        .unwrap();
        let sig2 = compute_request_signature_hex(
            &dev_secret,
            "sha256:abc",
            "POST",
            "/p",
            b"{\"x\":1}",
            "100",
            "n1",
            "0.3.1",
        )
        .unwrap();
        assert_ne!(sig1, sig2);
    }

    #[test]
    fn clean_export_policy_has_no_watermark_or_trace_id() {
        let member = resolve_export_policy_for(false, true, true, 7, "sha256:dev", "lease_1");
        assert!(!member.add_trial_watermark);
        assert!(member.trace_id.is_none());

        let free_commercial = resolve_export_policy_for(false, true, false, 0, "sha256:dev", "none");
        assert!(free_commercial.add_trial_watermark);
        assert!(free_commercial.trace_id.is_none());

        let tainted = resolve_export_policy_for(true, true, true, 7, "sha256:dev", "lease_1");
        assert!(tainted.add_trial_watermark);
        assert!(tainted.trace_id.as_deref().is_some_and(|s| s.starts_with("hm-tr-")));

        let dev_build = resolve_export_policy_for(false, false, false, 0, "", "none");
        assert!(!dev_build.add_trial_watermark);
        assert!(dev_build.trace_id.is_none());
    }
}
