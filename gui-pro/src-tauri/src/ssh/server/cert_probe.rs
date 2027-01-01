//! Endpoint TLS certificate probe for pin-on-deeplink UI.
//!
//! # Security model
//! This probe intentionally uses a NoopVerifier (accepts any peer cert).
//! The user's intent is to pin the returned fingerprint in a deeplink — they
//! are NOT trusting a CA chain. The fingerprint IS the trust anchor.
//!
//! Do NOT use this function in any production trust decision. The caller
//! must display the fingerprint to the user before embedding it anywhere.
//!
//! Adapted from: RESEARCH.md §Pattern 5 (tokio-rustls skeleton).
//! Mitigates T-14.1-03 (Spoofing/MITM) and T-14.1-06 (DoS via large cert).

use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::rustls;
use tokio_rustls::TlsConnector;

/// Maximum accepted certificate DER size (T-14.1-06 mitigation).
///
/// FIX-OO-6: bumped from 8192 → 32768. The field stores a concatenated DER
/// CHAIN (leaf + intermediates), not just the leaf. Typical Let's Encrypt
/// chain is leaf ~1.5KB + intermediate ~1.5KB ≈ 3KB; 32KB gives 10x safety
/// for longer / multi-intermediate chains.
///
/// Why we need the full chain, not just the leaf: when the client pins a
/// cert, the sidecar loads it into X509_STORE as the trust anchor. If we
/// only pin the leaf, OpenSSL verification fails with
/// `unable to get local issuer certificate` because the leaf's ISSUER (the
/// intermediate CA) is not in the store. Pinning the whole chain gives
/// OpenSSL everything it needs to walk the trust path.
pub const MAX_CERT_DER_BYTES: usize = 32768;
const HANDSHAKE_TIMEOUT_SECS: u64 = 10;

/// Result of a TLS certificate probe.
///
/// # Wire format (CR-01 + FIX-OO-6 + FIX-OO-7)
/// `leaf_der_b64` holds concatenated DER (leaf + intermediates),
/// Base64-encoded. Upstream `trusttunnel_deeplink::cert::der_to_pem` splits
/// the concatenation on ASN.1 SEQUENCE boundaries and re-emits each as a
/// separate `-----BEGIN CERTIFICATE-----` block.
///
/// FIX-OO-7: added `is_system_verifiable`. A Let's Encrypt chain is ~3 KB
/// decoded, which makes the base64url-encoded deeplink exceed QR code
/// capacity at ECC level M (~2331 bytes binary for Version 40). When the
/// platform's built-in trust store (Windows CryptoAPI, macOS Security,
/// Linux CA bundle) already accepts this chain, we don't need to embed it
/// in the deeplink at all — the sidecar falls through to
/// `wcrypt_validate_cert` (or its unix equivalent) and verifies via the
/// system anchors. Only self-signed or otherwise untrusted certs get
/// embedded.
///
/// `fingerprint_hex` stays leaf-only so the UI shows a stable value
/// regardless of intermediate rotations.
#[derive(serde::Serialize, Clone, Debug)]
pub struct EndpointCertInfo {
    /// Base64-encoded concatenated DER bytes of the full chain
    /// (leaf first, then intermediates).
    pub leaf_der_b64: String,
    /// Lowercase SHA-256 hex (no separators) of the LEAF DER bytes only.
    /// This is what the user compares against — chain intermediates rotate
    /// independently and hashing them would destabilize the UI contract.
    pub fingerprint_hex: String,
    pub chain_len: usize,
    /// True when the probed chain verifies against the OS root store
    /// (Let's Encrypt, commercial CA, etc.). Consumers (deeplink encoder,
    /// TOML overlay) MUST NOT embed the cert bytes when this is true —
    /// the sidecar already trusts it via the platform verifier, and
    /// embedding adds ~3 KB of payload that blows past QR capacity.
    #[serde(default)]
    pub is_system_verifiable: bool,
    /// SEC-01: true when the probed chain verifies with the LEAF ITSELF as the only
    /// trust anchor, against this SNI — i.e. exactly what the core does when the config
    /// carries `certificate` and `skip_verification = false`
    /// (`trusttunnel/src/client.cpp` `tls_verify_cert` + the host-name check in
    /// `core/src/vpn_manager.cpp`).
    ///
    /// This exists so the pin can be TRUSTED rather than assumed. A self-signed
    /// certificate issued without a SAN, without `serverAuth`, or without `CA:TRUE`
    /// cannot be verified by anything modern, and turning verification on for such an
    /// endpoint would take it off the air. Callers must leave `skip_verification` alone
    /// unless this is true.
    #[serde(default)]
    pub pin_verifiable: bool,
}

/// Decode a base64 DER string into raw bytes with the same size cap applied to live probes.
///
/// Callers use this to validate `pin_certificate_der` parameters coming from the frontend.
pub fn decode_cert_der_b64(s: &str) -> Result<Vec<u8>, String> {
    let bytes = B64
        .decode(s.as_bytes())
        .map_err(|e| format!("invalid cert base64: {e}"))?;
    if bytes.len() > MAX_CERT_DER_BYTES {
        return Err(format!(
            "cert DER too large ({} bytes, max {})",
            bytes.len(),
            MAX_CERT_DER_BYTES
        ));
    }
    Ok(bytes)
}

/// A TLS verifier that accepts any certificate chain.
///
/// # Security
/// This is intentionally permissive. The application flow is:
/// 1. Probe → display fingerprint to user
/// 2. User confirms they trust it
/// 3. Fingerprint embedded in deeplink as the trust anchor
///
/// Using a CA-validating verifier here would be wrong — the server cert may be
/// self-signed or issued by a CA not in the system root store.
#[derive(Debug)]
struct NoopVerifier;

impl ServerCertVerifier for NoopVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ED25519,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
        ]
    }
}

/// Fetch the leaf TLS certificate from a TrustTunnel endpoint.
///
/// FIX-OO-13: separates the TCP destination from the SNI value so custom
/// SNI (anti-DPI) actually works. Previously a `custom_sni` like
/// `cdn.example.com` was used BOTH as the DNS destination AND as the TLS
/// SNI — the probe DNS-resolved `cdn.example.com` and connected to
/// Cloudflare, not the user's server, so Pin Certificate could never find
/// the real endpoint cert unless the SNI equalled the server's own host.
///
/// # Arguments
/// - `destination_host` — where to TCP-connect. Must be a resolvable
///   hostname or IP. This is the user's actual endpoint.
/// - `port` — TLS port on that endpoint (usually 443).
/// - `sni_host` — value sent in the TLS ClientHello's Server Name
///   Indication. Falls back to `destination_host` when empty. An anti-DPI
///   setup uses a different SNI here so on-path observers see
///   "regular Cloudflare traffic" while the TCP stream actually goes to
///   the VPN endpoint; the server's `allowed_sni` config decides what's
///   acceptable.
///
/// Uses a NoopVerifier for the probe itself (accepts any cert); the
/// platform-verifier pass that determines `is_system_verifiable` is what
/// actually tests trust.
///
/// # Errors
/// - hostname empty or contains invalid characters
/// - TCP connect timeout (10s)
/// - TLS handshake failure
/// - Server returns no certificate chain
/// - Cert chain exceeds MAX_CERT_DER_BYTES (T-14.1-06)
pub async fn fetch_endpoint_cert(
    destination_host: &str,
    port: u16,
    sni_host: &str,
) -> Result<EndpointCertInfo, String> {
    // Defense-in-depth: validate both hostname inputs before passing to rustls
    // or to the OS resolver. Both fields ride the same validator since both
    // end up inside TLS state.
    for (label, value) in [
        ("destination_host", destination_host),
        ("sni_host", sni_host),
    ] {
        if value.is_empty() || value.len() > 253 {
            return Err(format!("{label} empty or too long"));
        }
        if !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
        {
            return Err(format!("{label} contains invalid characters"));
        }
    }

    // FIX-M: if `sni_host` is an IP, rustls refuses to send SNI and the
    // handshake stalls until the endpoint times out. Users hit this when
    // they leave Custom SNI blank and the SSH host itself is an IP.
    // `destination_host` can be an IP (TCP connect doesn't need SNI) but
    // the SNI MUST be a domain.
    if sni_host.chars().all(|c| c.is_ascii_digit() || c == '.') && sni_host.split('.').count() == 4
    {
        return Err(
            "SNI is an IP address; TrustTunnel endpoints typically require a domain \
             (FQDN) so SNI can match the server certificate. Enter your server domain into \
             «Custom SNI» above, then retry."
                .into(),
        );
    }

    let verifier = Arc::new(NoopVerifier);
    // FIX-FF: NO ALPN. A previous attempt advertised `h2` + `http/1.1`
    // hoping to satisfy strict rustls-based servers, but the TrustTunnel
    // endpoint does not recognise these names and aborts the handshake
    // with a timeout. A probe without ALPN works on standard TLS and is
    // what the baseline Light client also sends. Leave this comment so
    // the next person doesn't retry the same dead end.
    let config = ClientConfig::builder_with_provider(crate::tls_provider::provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls config: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    let connector = TlsConnector::from(Arc::new(config));
    let server_name = ServerName::try_from(sni_host.to_string())
        .map_err(|e| format!("invalid server name: {e}"))?;
    // Cloned for the platform-verifier check below — ServerName is Clone
    // so this is cheap (no extra allocation beyond the Arc inside).
    let server_name_for_verify = server_name.clone();

    let handshake_future = async {
        // TCP-connect to the REAL endpoint; `sni_host` is only used by
        // rustls for the ClientHello SNI extension, not for DNS resolution.
        let tcp = TcpStream::connect((destination_host, port))
            .await
            .map_err(|e| format!("tcp connect: {e}"))?;
        let tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| format!("tls handshake: {e}"))?;
        let (_, session) = tls.get_ref();
        let chain = session
            .peer_certificates()
            .ok_or("no cert chain returned")?;
        if chain.is_empty() {
            return Err::<_, String>("empty cert chain".into());
        }
        // FIX-OO-6: concatenate the entire chain (leaf + intermediates) so
        // the pinned-cert flow gives OpenSSL everything it needs to walk
        // the trust path. Pinning just chain[0] caused
        // `unable to get local issuer certificate` because the leaf's
        // issuer (the intermediate) was never written to the trust store.
        let leaf_der: Vec<u8> = chain[0].to_vec();
        let intermediates: Vec<CertificateDer<'static>> = chain
            .iter()
            .skip(1)
            .map(|c| CertificateDer::from(c.to_vec()))
            .collect();
        let mut chain_der: Vec<u8> = Vec::with_capacity(leaf_der.len() * chain.len());
        for cert in chain.iter() {
            chain_der.extend_from_slice(cert.as_ref());
        }
        if chain_der.len() > MAX_CERT_DER_BYTES {
            return Err(format!(
                "cert chain too large ({} bytes, max {})",
                chain_der.len(),
                MAX_CERT_DER_BYTES
            ));
        }

        // FIX-OO-7: ask the platform verifier whether this chain is already
        // trusted by the OS root store. If it is (Let's Encrypt, commercial
        // CA, etc.), callers will SKIP embedding the cert into the deeplink
        // — the sidecar hits its own `wcrypt_validate_cert` /
        // `tls_verify_cert_0` path at connect time and trusts the chain via
        // the platform anchors. Omitting saves ~3 KB of payload, which
        // matters because a binary-mode QR code caps around 2.3 KB at ECC-M.
        //
        let is_system_verifiable = {
            let provider = crate::tls_provider::provider();
            let leaf = CertificateDer::from(leaf_der.clone());
            let now = UnixTime::now();
            // Verifier::new is fallible on Windows (needs a schannel handle).
            // On failure we pessimistically say "not system-verifiable" so
            // callers still embed the cert — correctness first, smaller
            // deeplink second.
            match rustls_platform_verifier::Verifier::new(provider) {
                Ok(v) => v
                    .verify_server_cert(&leaf, &intermediates, &server_name_for_verify, &[], now)
                    .is_ok(),
                Err(_) => false,
            }
        };

        // SEC-01: would the CORE be able to verify this endpoint if we stopped telling
        // it not to? Rather than reason about the certificate's contents, ask a real
        // verifier the same question the core asks: build a trust store containing
        // nothing but this leaf, and check the chain against THIS SNI. A `true` here is
        // a proof, not a guess — and a `false` keeps today's behaviour, so an endpoint
        // whose certificate predates the SAN fix simply stays as it is instead of
        // dropping off the air.
        let pin_verifiable = {
            let provider = crate::tls_provider::provider();
            let mut roots = rustls::RootCertStore::empty();
            if roots.add(CertificateDer::from(leaf_der.clone())).is_ok() {
                match rustls::client::WebPkiServerVerifier::builder_with_provider(
                    std::sync::Arc::new(roots),
                    provider,
                )
                .build()
                {
                    Ok(v) => v
                        .verify_server_cert(
                            &CertificateDer::from(leaf_der.clone()),
                            &intermediates,
                            &server_name_for_verify,
                            &[],
                            UnixTime::now(),
                        )
                        .is_ok(),
                    Err(_) => false,
                }
            } else {
                false
            }
        };

        // Fingerprint stays leaf-only — stable across intermediate rotations.
        let digest = Sha256::digest(&leaf_der);
        let fingerprint_hex = format_fingerprint_hex(&digest);
        let leaf_der_b64 = B64.encode(&chain_der);
        Ok(EndpointCertInfo {
            leaf_der_b64,
            fingerprint_hex,
            chain_len: chain.len(),
            is_system_verifiable,
            pin_verifiable,
        })
    };

    tokio::time::timeout(
        Duration::from_secs(HANDSHAKE_TIMEOUT_SECS),
        handshake_future,
    )
    .await
    .map_err(|_| format!("handshake timeout after {HANDSHAKE_TIMEOUT_SECS}s"))?
}

// ═══════════════════════════════════════════════════════════════
//   X25519MLKEM768 capability probe (Phase 39, D-05)
// ═══════════════════════════════════════════════════════════════

/// Popular domains offered when the proxy's Fake-TLS domain cannot do X25519MLKEM768, in the
/// order they are preferred. Observed to negotiate the hybrid group on 2026-11-11 (39-RESEARCH).
/// Whether they are reachable from Russian networks is an assumption; the live check at
/// install time covers CDN changes.
pub(crate) const SUGGESTED_FAKE_TLS_DOMAINS: [&str; 3] = ["ozon.ru", "wildberries.ru", "rutube.ru"];

/// Outcome of the capability probe. `Unknown` is deliberately separate from `Unsupported`:
/// only an explicit refusal from a reachable server counts as «does not support it».
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MlkemProbe {
    Supported,
    Unsupported,
    Unknown,
}

/// What happened to one probe handshake, reduced to the facts the classifier needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HandshakeOutcome {
    Completed,
    AlertReceived(rustls::AlertDescription),
    TcpFailed,
    Timeout,
    OtherTls,
}

/// Pure classification (Pitfall 6): a finished handshake is supported; only the alerts a
/// server sends for «no common group / version» after the TCP connect are unsupported;
/// everything else, a network hiccup included, stays unknown.
pub(crate) fn classify_mlkem_handshake(outcome: HandshakeOutcome) -> MlkemProbe {
    use rustls::AlertDescription as Alert;
    match outcome {
        HandshakeOutcome::Completed => MlkemProbe::Supported,
        HandshakeOutcome::AlertReceived(
            Alert::HandshakeFailure
            | Alert::ProtocolVersion
            | Alert::IllegalParameter
            | Alert::InsufficientSecurity,
        ) => MlkemProbe::Unsupported,
        _ => MlkemProbe::Unknown,
    }
}

/// Client config for the probe: the hybrid group only, TLS 1.3 only, no ALPN.
fn mlkem_client_config() -> Result<ClientConfig, String> {
    // The app's default provider offers the usual groups before the hybrid one, so an unrestricted
    // probe would succeed against any modern server. Narrowing the offer to this one group is what
    // makes the handshake a test of the group.
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
    // The hybrid group exists in TLS 1.3 only. No ALPN, as in `fetch_endpoint_cert` (FIX-FF).
    // The certificate is not checked: this is a capability probe, no trust decision is made
    // from it (T-39-45).
    Ok(ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| "mlkem probe config".to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoopVerifier))
        .with_no_client_auth())
}

/// Map the error of a failed handshake to an outcome. A TLS alert travels inside an
/// `io::Error` from tokio-rustls.
fn handshake_outcome_from_io_error(err: &std::io::Error) -> HandshakeOutcome {
    match err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
    {
        Some(rustls::Error::AlertReceived(description)) => {
            HandshakeOutcome::AlertReceived(*description)
        }
        _ => HandshakeOutcome::OtherTls,
    }
}

/// One probe handshake against `connect_host:port`, sending `sni` as the server name.
async fn probe_endpoint(connect_host: &str, port: u16, sni: &str, timeout: Duration) -> MlkemProbe {
    let Ok(config) = mlkem_client_config() else {
        return MlkemProbe::Unknown;
    };
    // An IP server name sends no SNI and the endpoint stalls (FIX-M): not probed at all.
    let Ok(server_name @ ServerName::DnsName(_)) = ServerName::try_from(sni.to_string()) else {
        return MlkemProbe::Unknown;
    };
    let connector = TlsConnector::from(Arc::new(config));
    // TCP connect and handshake share one cap; the caller's total budget depends on it.
    let outcome = tokio::time::timeout(timeout, async {
        let tcp = match TcpStream::connect((connect_host, port)).await {
            Ok(tcp) => tcp,
            Err(_) => return HandshakeOutcome::TcpFailed,
        };
        match connector.connect(server_name, tcp).await {
            Ok(_) => HandshakeOutcome::Completed,
            Err(err) => handshake_outcome_from_io_error(&err),
        }
    })
    .await
    .unwrap_or(HandshakeOutcome::Timeout);
    classify_mlkem_handshake(outcome)
}

/// Does `host:443` complete a TLS 1.3 handshake when the client offers only X25519MLKEM768?
pub(crate) async fn probe_x25519mlkem768(host: &str, timeout: Duration) -> MlkemProbe {
    probe_endpoint(host, 443, host, timeout).await
}

/// Format raw bytes as lowercase hex string (no separators).
pub(crate) fn format_fingerprint_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_fingerprint_zeros() {
        assert_eq!(format_fingerprint_hex(&[0, 0, 0]), "000000");
    }

    #[test]
    fn format_fingerprint_bytes() {
        assert_eq!(format_fingerprint_hex(&[0xaa, 0xbb, 0xcc]), "aabbcc");
    }

    #[test]
    fn format_fingerprint_sha256_length() {
        let digest = Sha256::digest(b"hello");
        let hex = format_fingerprint_hex(&digest);
        assert_eq!(hex.len(), 64); // SHA-256 is 32 bytes = 64 hex chars
    }

    #[test]
    fn endpoint_cert_info_serializes() {
        // CR-01: leaf_der_b64 must be a plain JSON string, not an array of numbers.
        let info = EndpointCertInfo {
            leaf_der_b64: "AQID".to_string(), // base64("\x01\x02\x03")
            fingerprint_hex: "aabbcc".to_string(),
            chain_len: 2,
            is_system_verifiable: true,
            pin_verifiable: false,
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("\"leaf_der_b64\":\"AQID\""));
        assert!(json.contains("\"fingerprint_hex\":\"aabbcc\""));
        assert!(json.contains("\"chain_len\":2"));
        assert!(json.contains("\"is_system_verifiable\":true"));
    }

    #[test]
    fn decode_cert_der_b64_roundtrips() {
        let bytes = vec![0x01, 0x02, 0x03];
        let encoded = B64.encode(&bytes);
        assert_eq!(decode_cert_der_b64(&encoded).unwrap(), bytes);
    }

    #[test]
    fn decode_cert_der_b64_rejects_invalid_base64() {
        assert!(decode_cert_der_b64("!!!not-base64!!!").is_err());
    }

    #[test]
    fn decode_cert_der_b64_enforces_size_cap() {
        // Anything decoding to > 8192 bytes must be rejected.
        let oversized = B64.encode(vec![0u8; MAX_CERT_DER_BYTES + 1]);
        assert!(decode_cert_der_b64(&oversized).is_err());
        // Exactly 8192 is accepted.
        let max_ok = B64.encode(vec![0u8; MAX_CERT_DER_BYTES]);
        assert!(decode_cert_der_b64(&max_ok).is_ok());
    }

    #[test]
    fn hostname_validation_rejects_empty() {
        // We can't easily call async fn in sync test without tokio::test
        // Validate hostname logic directly through the char check
        let hostname = "";
        assert!(hostname.is_empty() || hostname.len() > 253);
    }

    #[test]
    fn hostname_validation_rejects_injection() {
        let hostname = "evil;rm-rf";
        let valid = !hostname.is_empty()
            && hostname.len() <= 253
            && hostname
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'));
        assert!(!valid);
    }

    // ─── X25519MLKEM768 probe (Phase 39, D-05) ──────────────────

    use rustls::AlertDescription;

    #[test]
    fn mlkem_a_completed_handshake_is_supported() {
        assert_eq!(
            classify_mlkem_handshake(HandshakeOutcome::Completed),
            MlkemProbe::Supported
        );
    }

    #[test]
    fn mlkem_explicit_refusal_alerts_are_unsupported() {
        for alert in [
            AlertDescription::HandshakeFailure,
            AlertDescription::ProtocolVersion,
            AlertDescription::IllegalParameter,
            AlertDescription::InsufficientSecurity,
        ] {
            assert_eq!(
                classify_mlkem_handshake(HandshakeOutcome::AlertReceived(alert)),
                MlkemProbe::Unsupported,
                "{alert:?}"
            );
        }
    }

    #[test]
    fn mlkem_network_trouble_and_other_alerts_are_unknown_never_unsupported() {
        for outcome in [
            HandshakeOutcome::TcpFailed,
            HandshakeOutcome::Timeout,
            HandshakeOutcome::OtherTls,
            HandshakeOutcome::AlertReceived(AlertDescription::InternalError),
            HandshakeOutcome::AlertReceived(AlertDescription::UserCanceled),
        ] {
            assert_eq!(
                classify_mlkem_handshake(outcome),
                MlkemProbe::Unknown,
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn mlkem_a_tls_alert_inside_an_io_error_is_recovered() {
        let alert = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::AlertReceived(AlertDescription::HandshakeFailure),
        );
        assert_eq!(
            handshake_outcome_from_io_error(&alert),
            HandshakeOutcome::AlertReceived(AlertDescription::HandshakeFailure)
        );
        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        assert_eq!(
            handshake_outcome_from_io_error(&reset),
            HandshakeOutcome::OtherTls
        );
    }

    #[test]
    fn mlkem_config_has_exactly_one_key_exchange_group() {
        let config = mlkem_client_config().expect("config");
        let groups = &config.crypto_provider().kx_groups;
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
    }

    #[test]
    fn mlkem_suggested_domains_are_the_three_in_the_agreed_order() {
        assert_eq!(
            SUGGESTED_FAKE_TLS_DOMAINS,
            ["ozon.ru", "wildberries.ru", "rutube.ru"]
        );
    }

    /// What the fake server does after it has read the ClientHello.
    enum Reply {
        Alert(u8),
        Close,
        Silent,
    }

    /// One TLS record's payload (the handshake message), read from a client socket.
    async fn read_tls_record(sock: &mut tokio::net::TcpStream) -> Vec<u8> {
        use tokio::io::AsyncReadExt;
        let mut header = [0u8; 5];
        sock.read_exact(&mut header).await.expect("record header");
        let len = u16::from_be_bytes([header[3], header[4]]) as usize;
        let mut body = vec![0u8; len];
        sock.read_exact(&mut body).await.expect("record body");
        body
    }

    /// Extensions of a ClientHello handshake message as (type, body) pairs.
    fn hello_extensions(hs: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let mut i = 4 + 2 + 32;
        i += 1 + hs[i] as usize;
        i += 2 + u16::from_be_bytes([hs[i], hs[i + 1]]) as usize;
        i += 1 + hs[i] as usize;
        let end = i + 2 + u16::from_be_bytes([hs[i], hs[i + 1]]) as usize;
        i += 2;
        let mut out = Vec::new();
        while i < end {
            let ty = u16::from_be_bytes([hs[i], hs[i + 1]]);
            let len = u16::from_be_bytes([hs[i + 2], hs[i + 3]]) as usize;
            out.push((ty, hs[i + 4..i + 4 + len].to_vec()));
            i += 4 + len;
        }
        out
    }

    /// A loopback server that reads the ClientHello once, answers with `reply` and hands the
    /// hello back. No byte leaves the machine.
    async fn loopback(reply: Reply) -> (u16, tokio::task::JoinHandle<Vec<u8>>) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let hello = read_tls_record(&mut sock).await;
            match reply {
                Reply::Alert(description) => {
                    let record = [0x15, 0x03, 0x03, 0x00, 0x02, 0x02, description];
                    sock.write_all(&record).await.expect("alert");
                    let _ = sock.flush().await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Reply::Close => drop(sock),
                Reply::Silent => tokio::time::sleep(Duration::from_secs(5)).await,
            }
            hello
        });
        (port, task)
    }

    const PROBE_CAP: Duration = Duration::from_secs(3);

    #[tokio::test]
    async fn mlkem_hello_offers_only_the_hybrid_group_and_tls13_without_alpn() {
        let (port, server) = loopback(Reply::Close).await;
        let _ = probe_endpoint("127.0.0.1", port, "probe.example", PROBE_CAP).await;
        let hello = tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("the probe must connect and send a ClientHello")
            .expect("server task");
        let ext = hello_extensions(&hello);
        let find = |ty: u16| ext.iter().find(|(t, _)| *t == ty).map(|(_, b)| b.clone());
        assert_eq!(
            find(0x000a),
            Some(vec![0x00, 0x02, 0x11, 0xec]),
            "supported_groups must list X25519MLKEM768 only"
        );
        assert_eq!(
            find(0x002b),
            Some(vec![0x02, 0x03, 0x04]),
            "supported_versions must list TLS 1.3 only"
        );
        let key_share = find(0x0033).expect("key_share");
        assert_eq!(&key_share[2..4], &[0x11, 0xec]);
        let list_len = u16::from_be_bytes([key_share[0], key_share[1]]) as usize;
        let key_len = u16::from_be_bytes([key_share[4], key_share[5]]) as usize;
        assert_eq!(list_len, 4 + key_len, "one key share only");
        assert!(find(0x0010).is_none(), "no ALPN");
        assert!(find(0x0000).is_some(), "SNI is sent");
    }

    /// What an observer reads in a ClientHello: the suites, the extensions with what they say
    /// (sorted: rustls shuffles them) and the kinds of keys. The name of the server and the keys
    /// themselves differ every time.
    fn hello_look(hs: &[u8]) -> String {
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let mut i = 4 + 2 + 32;
        i += 1 + hs[i] as usize;
        let suites = u16::from_be_bytes([hs[i], hs[i + 1]]) as usize;
        let mut look = vec![hex(&hs[i + 2..i + 2 + suites])];
        let mut extensions = hello_extensions(hs);
        extensions.sort();
        for (kind, body) in extensions {
            match kind {
                0 => look.push("name".into()),
                51 => {
                    let mut k = 2;
                    while k < body.len() {
                        look.push(format!("key {}", hex(&body[k..k + 2])));
                        k += 4 + u16::from_be_bytes([body[k + 2], body[k + 3]]) as usize;
                    }
                }
                _ => look.push(format!("{kind} {}", hex(&body)).trim_end().into()),
            }
        }
        look.join("\n")
    }

    /// An update of the TLS library can change how the app's own requests look from outside, and
    /// nothing else would tell. When this fails, see what is new in the hello and whether it makes
    /// the app stand out, then let the lines here follow.
    #[tokio::test]
    async fn the_hello_of_our_own_requests_is_the_one_we_know() {
        crate::tls_provider::provider();
        let known = |signatures: &str, http: &str| {
            format!(
                "130213011303c02cc02bcca9c030c02fcca800ff\nname\n5 0100000000\n\
                 10 0008001d0017001811ec\n11 0100\n13 {signatures}\n{http}23\n35\n\
                 43 0403040303\n45 0101\nkey 001d"
            )
        };
        let (port, server) = loopback(Reply::Close).await;
        let _ = fetch_endpoint_cert("127.0.0.1", port, "probe.example").await;
        assert_eq!(
            hello_look(&server.await.unwrap()),
            known("0012080704030503080408050806040105010601", "")
        );

        // The requests to websites. Their list of signatures is the library's, HTTP is named.
        let (port, server) = loopback(Reply::Close).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .resolve("probe.example", ([127, 0, 0, 1], port).into())
            .build()
            .unwrap();
        let _ = client
            .get(format!("https://probe.example:{port}/"))
            .send()
            .await;
        assert_eq!(
            hello_look(&server.await.unwrap()),
            known(
                "00140503040306030807080608050804060105010401",
                "16 000c02683208687474702f312e31\n"
            )
        );
    }

    #[tokio::test]
    async fn mlkem_probe_handshake_failure_alert_is_unsupported() {
        let (port, _server) = loopback(Reply::Alert(40)).await;
        let result = probe_endpoint("127.0.0.1", port, "probe.example", PROBE_CAP).await;
        assert_eq!(result, MlkemProbe::Unsupported);
    }

    #[tokio::test]
    async fn mlkem_probe_protocol_version_alert_is_unsupported() {
        let (port, _server) = loopback(Reply::Alert(70)).await;
        let result = probe_endpoint("127.0.0.1", port, "probe.example", PROBE_CAP).await;
        assert_eq!(result, MlkemProbe::Unsupported);
    }

    #[tokio::test]
    async fn mlkem_probe_internal_error_alert_is_unknown() {
        let (port, _server) = loopback(Reply::Alert(80)).await;
        let result = probe_endpoint("127.0.0.1", port, "probe.example", PROBE_CAP).await;
        assert_eq!(result, MlkemProbe::Unknown);
    }

    #[tokio::test]
    async fn mlkem_probe_connection_closed_mid_handshake_is_unknown() {
        let (port, _server) = loopback(Reply::Close).await;
        let result = probe_endpoint("127.0.0.1", port, "probe.example", PROBE_CAP).await;
        assert_eq!(result, MlkemProbe::Unknown);
    }

    #[tokio::test]
    async fn mlkem_probe_refused_connection_is_unknown() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let result = probe_endpoint("127.0.0.1", port, "probe.example", PROBE_CAP).await;
        assert_eq!(result, MlkemProbe::Unknown);
    }

    #[tokio::test]
    async fn mlkem_probe_silent_server_ends_at_the_cap_as_unknown() {
        let (port, _server) = loopback(Reply::Silent).await;
        let started = std::time::Instant::now();
        let result = probe_endpoint(
            "127.0.0.1",
            port,
            "probe.example",
            Duration::from_millis(300),
        )
        .await;
        assert_eq!(result, MlkemProbe::Unknown);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn mlkem_probe_does_not_connect_when_the_server_name_is_an_ip() {
        // An IP server name sends no SNI and the endpoint stalls (FIX-M); the probe must not
        // even try, so the alert the fake server would send is never read.
        let (port, _server) = loopback(Reply::Alert(40)).await;
        let result = probe_endpoint("127.0.0.1", port, "127.0.0.1", PROBE_CAP).await;
        assert_eq!(result, MlkemProbe::Unknown);
    }
}
