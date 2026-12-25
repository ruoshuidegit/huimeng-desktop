//! `rustls` SPKI 主备双 Pin 校验器（兼容 HTTP/SOCKS5 正向代理透传，拦截 MITM 伪造根证书）。

use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error, SignatureScheme};
use sha2::{Digest, Sha256};

mod manifest {
    include!(concat!(env!("OUT_DIR"), "/security_manifest.rs"));
}

pub fn configured_pins() -> &'static [&'static str] {
    manifest::PINNED_SPKI_SHA256_B64
}

pub fn embedded_lease_pubkey() -> Option<(u32, [u8; 32])> {
    if !manifest::HAS_EMBEDDED_LEASE_PUBKEY {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = manifest::LEASE_PUBKEY_MASK_A[i] ^ manifest::LEASE_PUBKEY_MASK_B[i];
    }
    Some((manifest::LEASE_KEY_EPOCH, out))
}

fn read_der_tlv(bytes: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    if bytes.len() < 2 {
        return None;
    }
    let tag = bytes[0];
    let len_byte = bytes[1];
    let (hdr_len, content_len) = if len_byte & 0x80 == 0 {
        (2usize, len_byte as usize)
    } else {
        let num_bytes = (len_byte & 0x7f) as usize;
        if num_bytes == 0 || num_bytes > 4 || bytes.len() < 2 + num_bytes {
            return None;
        }
        let mut len = 0usize;
        for &b in &bytes[2..2 + num_bytes] {
            len = (len << 8) | (b as usize);
        }
        (2 + num_bytes, len)
    };
    let end = hdr_len.checked_add(content_len)?;
    if end > bytes.len() {
        return None;
    }
    Some((tag, &bytes[..end], &bytes[hdr_len..end]))
}

/// 从 X.509 DER 证书中提取完整 `SubjectPublicKeyInfo` TLV 切片。
pub fn extract_spki_der(cert_der: &[u8]) -> Option<&[u8]> {
    let (cert_tag, _, cert_body) = read_der_tlv(cert_der)?;
    if cert_tag != 0x30 {
        return None;
    }
    let (tbs_tag, _, mut cursor) = read_der_tlv(cert_body)?;
    if tbs_tag != 0x30 {
        return None;
    }
    // 可选显式版本号 [0] EXPLICIT
    if cursor.first() == Some(&0xA0) {
        let (_, full, _) = read_der_tlv(cursor)?;
        cursor = &cursor[full.len()..];
    }
    // 依次跳过：serialNumber, signature, issuer, validity, subject
    for _ in 0..5 {
        let (_, full, _) = read_der_tlv(cursor)?;
        cursor = &cursor[full.len()..];
    }
    // 下一项即 SubjectPublicKeyInfo SEQUENCE
    let (spki_tag, spki_full, _) = read_der_tlv(cursor)?;
    if spki_tag != 0x30 {
        return None;
    }
    Some(spki_full)
}

pub fn spki_sha256_b64(cert_der: &[u8]) -> Option<String> {
    let spki = extract_spki_der(cert_der)?;
    let digest = Sha256::digest(spki);
    Some(STANDARD.encode(digest))
}

pub fn chain_matches_pins<'a>(
    end_entity: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    pins: &'a [&'a str],
) -> bool {
    if pins.is_empty() {
        return true;
    }
    for cert in std::iter::once(end_entity).chain(intermediates.iter()) {
        if let Some(pin) = spki_sha256_b64(cert.as_ref()) {
            if pins.iter().any(|expected| expected.trim() == pin) {
                return true;
            }
        }
    }
    false
}

#[derive(Debug)]
pub struct SpkiPinningVerifier {
    inner: Arc<dyn ServerCertVerifier>,
    pinned_hosts: Vec<String>,
    pins: Vec<String>,
}

impl SpkiPinningVerifier {
    pub fn new(
        provider: Arc<CryptoProvider>,
        pinned_hosts: Vec<String>,
        pins: Vec<String>,
    ) -> Result<Self, Error> {
        let inner = Arc::new(rustls_platform_verifier::Verifier::new(provider)?);
        Ok(Self {
            inner,
            pinned_hosts,
            pins,
        })
    }

    fn host_is_pinned(&self, server_name: &ServerName<'_>) -> bool {
        if self.pins.is_empty() {
            return false;
        }
        match server_name {
            ServerName::DnsName(dns) => {
                let host = dns.as_ref().trim_end_matches('.').to_ascii_lowercase();
                self.pinned_hosts.iter().any(|p| p == &host)
            }
            _ => false,
        }
    }
}

impl ServerCertVerifier for SpkiPinningVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let verified = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        if self.host_is_pinned(server_name) {
            let pin_refs: Vec<&str> = self.pins.iter().map(String::as_str).collect();
            if !chain_matches_pins(end_entity, intermediates, &pin_refs) {
                return Err(Error::General("TLS certificate SPKI pin mismatch".into()));
            }
        }
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

pub fn build_pinned_tls_config(target_host: &str) -> Option<rustls::ClientConfig> {
    let pins = configured_pins();
    if pins.is_empty() {
        return None;
    }
    let clean_host = target_host.trim().trim_end_matches('.').to_ascii_lowercase();
    if !matches!(clean_host.as_str(), "tapxflow.com" | "www.tapxflow.com") {
        return None;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = SpkiPinningVerifier::new(
        Arc::clone(&provider),
        vec![clean_host],
        pins.iter().map(|s| s.to_string()).collect(),
    )
    .ok()?;
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .ok()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Some(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn der_wrap(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if body.len() < 128 {
            out.push(body.len() as u8);
        } else {
            out.push(0x81);
            out.push(body.len() as u8);
        }
        out.extend_from_slice(body);
        out
    }

    fn synthetic_cert(spki_payload: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let version = der_wrap(0xA0, &der_wrap(0x02, &[2]));
        let serial = der_wrap(0x02, &[1]);
        let sig_alg = der_wrap(0x30, &[0x06, 0x01, 0x2A]);
        let issuer = der_wrap(0x30, &[]);
        let validity = der_wrap(0x30, &[]);
        let subject = der_wrap(0x30, &[]);
        let spki = der_wrap(0x30, spki_payload);

        let mut tbs_body = Vec::new();
        for part in [&version, &serial, &sig_alg, &issuer, &validity, &subject, &spki] {
            tbs_body.extend_from_slice(part);
        }
        let tbs = der_wrap(0x30, &tbs_body);
        let sig_val = der_wrap(0x03, &[0, 0xAA, 0xBB]);
        let mut cert_body = Vec::new();
        cert_body.extend_from_slice(&tbs);
        cert_body.extend_from_slice(&sig_alg);
        cert_body.extend_from_slice(&sig_val);
        (der_wrap(0x30, &cert_body), spki)
    }

    #[test]
    fn extracts_spki_and_enforces_primary_backup_pins() {
        let (leaf_der, leaf_spki) = synthetic_cert(&[0x03, 0x05, 0x00, 1, 2, 3, 4]);
        let (inter_der, _) = synthetic_cert(&[0x03, 0x05, 0x00, 9, 8, 7, 6]);
        let (evil_der, _) = synthetic_cert(&[0x03, 0x05, 0x00, 5, 5, 5, 5]);

        assert_eq!(extract_spki_der(&leaf_der), Some(leaf_spki.as_slice()));
        let primary_pin = spki_sha256_b64(&leaf_der).unwrap();
        let backup_pin = spki_sha256_b64(&inter_der).unwrap();
        let pins = [primary_pin.as_str(), backup_pin.as_str()];

        let leaf = CertificateDer::from(leaf_der);
        let inter = CertificateDer::from(inter_der);
        let evil = CertificateDer::from(evil_der);

        assert!(chain_matches_pins(&leaf, &[], &pins));
        assert!(chain_matches_pins(&evil, &[inter], &pins));
        assert!(!chain_matches_pins(&evil, &[], &pins));
    }
}
