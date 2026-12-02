//! Share identity and pinning: self-signed ECDSA P-256 cert (rcgen),
//! SHA256 SPKI fingerprints (`v2:sha256:<hex>`) and a pin-checking
//! TLS verifier with real handshake-signature verification (ring).

use std::sync::Arc;

use rcgen::{CertificateParams, DnType, KeyPair, PublicKeyData, SanType, PKCS_ECDSA_P256_SHA256};
use ring::signature::ED25519 as RING_ED25519;
use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1, ECDSA_P384_SHA384_ASN1};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::CertificateDer;
use rustls::{CertificateError, DigitallySignedStruct, Error as TlsError};
use x509_parser::certificate::X509Certificate;
use x509_parser::prelude::FromDer;

use crate::error::{codes, StableError};
use crate::share::state::ShareState;

pub const FINGERPRINT_PREFIX: &str = "v2:sha256:";

/// In-memory TLS identity: DER cert + PKCS#8 key + SPKI fingerprint.
#[derive(Clone, Debug)]
pub struct ServerIdentity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub fingerprint: String,
}

/// Output of [`generate_cert`].
pub struct GeneratedCert {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub fingerprint: String,
}

/// Generate a fresh self-signed ECDSA P-256 identity.
pub fn generate_cert() -> Result<GeneratedCert, StableError> {
    let fail =
        |what: &str, e: String| StableError::new(codes::INTERNAL, format!("{}: {}", what, e));
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|e| fail("share keygen", e.to_string()))?;
    let mut params =
        CertificateParams::new(vec!["vault-share".to_string(), "localhost".to_string()])
            .map_err(|e| fail("share cert params", e.to_string()))?;
    // Loopback IP SANs so the cert is well-formed for IP dialers. The
    // pinning verifiers check the SPKI fingerprint, not names, so the
    // peer's LAN IP is deliberately NOT embedded (DHCP can change it and
    // the pin stays valid regardless).
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    params
        .subject_alt_names
        .push(SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    params
        .subject_alt_names
        .push(SanType::IpAddress(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    params
        .distinguished_name
        .push(DnType::CommonName, "vault-share");
    let cert = params
        .self_signed(&key)
        .map_err(|e| fail("share self-sign", e.to_string()))?;
    Ok(GeneratedCert {
        cert_der: cert.der().to_vec(),
        key_der: key.serialize_der(),
        fingerprint: fingerprint(&key.subject_public_key_info()),
    })
}

/// `v2:sha256:<hex>` fingerprint of SPKI DER bytes.
pub fn fingerprint(spki_der: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{}{}",
        FINGERPRINT_PREFIX,
        hex_encode(&Sha256::digest(spki_der))
    )
}

/// Fingerprint of the SPKI inside a DER certificate.
pub fn spki_fingerprint_of_cert(cert_der: &[u8]) -> Result<String, StableError> {
    let (_, cert) = X509Certificate::from_der(cert_der)
        .map_err(|e| StableError::new(codes::INTERNAL, format!("parse peer certificate: {}", e)))?;
    Ok(fingerprint(cert.tbs_certificate.subject_pki.raw))
}

/// Normalize to `v2:sha256:<64 lowercase hex chars>`, rejecting anything else.
pub fn normalize_fingerprint(input: &str) -> Result<String, StableError> {
    let trimmed = input.trim();
    let hex = trimmed
        .strip_prefix(FINGERPRINT_PREFIX)
        .unwrap_or(trimmed)
        .to_lowercase();
    let valid = hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    if !valid {
        return Err(StableError::new(
            codes::INTERNAL,
            "invalid fingerprint: expected v2:sha256:<64 hex chars>",
        ));
    }
    Ok(format!("{}{}", FINGERPRINT_PREFIX, hex))
}

/// Return the cached identity, generating it on first use.
pub fn ensure_identity(state: &ShareState) -> Result<Arc<ServerIdentity>, StableError> {
    if let Some(id) = state.lock()?.identity.clone() {
        return Ok(id);
    }
    let gen = generate_cert()?;
    let mut inner = state.lock()?;
    if let Some(id) = inner.identity.clone() {
        return Ok(id);
    }
    let id = Arc::new(ServerIdentity {
        cert_der: gen.cert_der,
        key_der: gen.key_der,
        fingerprint: gen.fingerprint.clone(),
    });
    inner.fingerprint = gen.fingerprint;
    inner.identity = Some(id.clone());
    Ok(id)
}

pub(crate) fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Certificate verifier that pins the server SPKI fingerprint (TOFU).
#[derive(Debug, Clone)]
pub struct PinVerifier {
    expected: String,
}

impl PinVerifier {
    pub fn new(expected_fingerprint: &str) -> Result<Self, StableError> {
        Ok(Self {
            expected: normalize_fingerprint(expected_fingerprint)?,
        })
    }
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let actual = spki_fingerprint_of_cert(end_entity.as_ref())
            .map_err(|_| TlsError::InvalidCertificate(CertificateError::BadEncoding))?;
        if actual == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General(
                "share peer fingerprint mismatch".to_string(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_peer_signature(message, cert.as_ref(), dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_peer_signature(message, cert.as_ref(), dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        use rustls::SignatureScheme::*;
        vec![ECDSA_NISTP256_SHA256, ECDSA_NISTP384_SHA384, ED25519]
    }
}

pub(crate) fn verify_peer_signature(
    message: &[u8],
    cert_der: &[u8],
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, TlsError> {
    use rustls::SignatureScheme::*;
    let (_, cert) = X509Certificate::from_der(cert_der)
        .map_err(|_| TlsError::InvalidCertificate(CertificateError::BadEncoding))?;
    let spki = &cert.tbs_certificate.subject_pki;
    let key_oid = spki.algorithm.algorithm.to_id_string();
    let alg: &dyn ring::signature::VerificationAlgorithm = match dss.scheme {
        ECDSA_NISTP256_SHA256 if key_oid == "1.2.840.10045.2.1" => &ECDSA_P256_SHA256_ASN1,
        ECDSA_NISTP384_SHA384 if key_oid == "1.2.840.10045.2.1" => &ECDSA_P384_SHA384_ASN1,
        ED25519 if key_oid == "1.3.101.112" => &RING_ED25519,
        _ => {
            return Err(TlsError::General(format!(
                "share peer signature scheme unsupported: {:?}",
                dss.scheme
            )));
        }
    };
    UnparsedPublicKey::new(alg, spki.subject_public_key.as_ref())
        .verify(message, dss.signature())
        .map_err(|_| TlsError::General("share peer signature invalid".to_string()))?;
    Ok(HandshakeSignatureValid::assertion())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 15) as usize] as char);
    }
    out
}
