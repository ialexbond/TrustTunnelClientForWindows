/// T-22 B3 (boot guard): is the LOCAL physical network ready (adapter up + gateway
/// or HTTP reachable)?
///
/// Reuses the existing `connectivity::check_adapter_online` probe — the SAME one the
/// connectivity monitor and `vpn_connect`'s pre-flight use — so there is no second,
/// divergent "is the network up" notion. The auto-connect-on-launch path
/// (`useAutoConnect`) calls this to AVOID engaging the sidecar's fail-closed killswitch
/// at OS boot BEFORE the network stack is ready: a connect against a dead early-boot
/// network would install the all-traffic block with no working tunnel and could stall
/// boot / freeze Docker's WSL NAT (T-22 boot-stall leg).
///
/// Deliberately a WARNING-style gate, mirroring `vpn_connect`'s captive-network
/// philosophy (cross-AI: never PERMANENTLY block a connect — corporate / captive nets
/// can block the gateway while still allowing the VPN). The frontend uses this only to
/// WAIT a BOUNDED time for the network to come up, then connects regardless, unless the PC
/// has no way out at all (`network_way_out`): then it waits on. Returns `true` when the
/// adapter looks online, `false` otherwise.
#[tauri::command]
pub async fn network_ready() -> bool {
    crate::connectivity::check_adapter_online().await
}

/// AUTOCONNECT-NO-NET-01: is there a way out that a core would take? The core looks once, at its
/// start, and ends where it finds none, so a connect without one can only fail. The automatic
/// connect asks this when `network_ready` kept saying no: with a way out it connects anyway (a
/// captive network, a router that does not answer), without one it goes on waiting.
/// `config_path` is the profile it is going to connect: a server in the home network, or behind a
/// route of its own, is reached without a way out to anywhere else.
#[tauri::command]
pub async fn network_way_out(config_path: Option<String>) -> bool {
    let ask = move || {
        crate::connectivity::core_finds_a_way_out()
            || config_path.is_some_and(|path| crate::commands::ping::server_is_within_reach(&path))
    };
    // A question that could not be asked is no reason to wait.
    tokio::task::spawn_blocking(ask).await.unwrap_or(true)
}

/// Run a simple speed test using Cloudflare endpoints.
/// Returns { download_mbps, upload_mbps } or an error.
#[tauri::command]
pub async fn speedtest_run() -> Result<serde_json::Value, String> {
    use std::time::Instant;

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    // Download test: fetch 5MB from Cloudflare
    let dl_bytes: usize = 5_000_000;
    let dl_url = format!("https://speed.cloudflare.com/__down?bytes={dl_bytes}");
    let dl_start = Instant::now();
    let dl_resp = client
        .get(&dl_url)
        .send()
        .await
        .map_err(|e| format!("Download request failed: {e}"))?;
    let dl_data = dl_resp
        .bytes()
        .await
        .map_err(|e| format!("Download read failed: {e}"))?;
    let dl_elapsed = dl_start.elapsed().as_secs_f64();
    let dl_actual = dl_data.len() as f64;
    let download_mbps = if dl_elapsed > 0.0 {
        (dl_actual * 8.0) / (dl_elapsed * 1_000_000.0)
    } else {
        0.0
    };

    // Upload test: send 2MB to Cloudflare
    let ul_size: usize = 2_000_000;
    let ul_payload = vec![0u8; ul_size];
    let ul_start = Instant::now();
    let _ul_resp = client
        .post("https://speed.cloudflare.com/__up")
        .body(ul_payload)
        .send()
        .await
        .map_err(|e| format!("Upload request failed: {e}"))?;
    let ul_elapsed = ul_start.elapsed().as_secs_f64();
    let upload_mbps = if ul_elapsed > 0.0 {
        (ul_size as f64 * 8.0) / (ul_elapsed * 1_000_000.0)
    } else {
        0.0
    };

    Ok(serde_json::json!({
        "download_mbps": (download_mbps * 10.0).round() / 10.0,
        "upload_mbps": (upload_mbps * 10.0).round() / 10.0,
    }))
}

// ── Health check (SEC-02) ─────────────────────────────────────────────────────────────────
//
// `health_check` takes a connection id and nothing else: the profile (addresses, hostname,
// custom SNI, skip flag, pinned certificate) is read on the Rust side, so a compromised webview
// can neither switch verification off nor aim the check at an address of its choosing (D-06).
// The certificate is verified the way the paired core verifies it for the same profile:
// skip -> accept anything and say so, pinned certificate -> trust only that certificate (no
// system roots), otherwise the OS platform verifier.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::{rustls, TlsConnector};

const CODE_CONFIG_NOT_FOUND: &str = "HEALTH_CONFIG_NOT_FOUND";
const CODE_PROFILE_UNREADABLE: &str = "HEALTH_PROFILE_UNREADABLE";
const CODE_NO_ADDRESS: &str = "HEALTH_NO_ADDRESS";
const CODE_UNREACHABLE: &str = "HEALTH_UNREACHABLE";
const CODE_TIMEOUT: &str = "HEALTH_TIMEOUT";
const CODE_TLS_UNTRUSTED: &str = "HEALTH_TLS_UNTRUSTED";
const CODE_TLS_EXPIRED: &str = "HEALTH_TLS_EXPIRED";

/// One overall budget per call, so parallel checks of different profiles never wait on each
/// other's network (the profile lock is already released by then).
const TOTAL_BUDGET: Duration = Duration::from_secs(7);
/// Upper bound for one address inside the overall budget.
const PER_ADDRESS_BUDGET: Duration = Duration::from_secs(4);
/// Budget for the `/_check` request and status read after a verified handshake.
const STATUS_READ_BUDGET: Duration = Duration::from_millis(1500);

/// Which trust decision backed a completed handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CertKind {
    /// Chain verified by the OS platform verifier.
    Verified,
    /// Leaf verified against the profile's pinned certificate only.
    Pinned,
    /// The profile skips certificate verification; nothing was checked.
    Unverified,
}

impl CertKind {
    fn as_str(self) -> &'static str {
        match self {
            CertKind::Verified => "verified",
            CertKind::Pinned => "pinned",
            CertKind::Unverified => "unverified",
        }
    }
}

/// Result of one health check. Carries stable codes and an address index only: never an address,
/// a path or raw TLS library text (D-29).
#[derive(Debug, Serialize)]
pub struct HealthCheckResult {
    pub ok: bool,
    /// Milliseconds to a completed handshake and answer; -1 on failure.
    pub latency_ms: i64,
    /// HTTP status of `GET /_check`, when the endpoint answered one.
    pub status: Option<u16>,
    /// `"verified"`, `"pinned"` or `"unverified"` (profile skips verification).
    pub certificate: Option<&'static str>,
    /// Index into the profile's `addresses` of the address this result is about.
    pub address_index: Option<usize>,
    pub error_code: Option<&'static str>,
}

impl HealthCheckResult {
    fn failure(code: &'static str, address_index: Option<usize>) -> Self {
        Self {
            ok: false,
            latency_ms: -1,
            status: None,
            certificate: None,
            address_index,
            error_code: Some(code),
        }
    }
}

enum Mode {
    Skip {
        schemes: Vec<SignatureScheme>,
    },
    Pinned {
        inner: Arc<WebPkiServerVerifier>,
        pinned: Vec<CertificateDer<'static>>,
    },
    Platform(rustls_platform_verifier::Verifier),
}

/// Certificate verifier for the health check. The name checked is the one the profile implies
/// (`verify_name`), not the name sent as SNI, because the core verifies a different name than it
/// sends when `custom_sni` or `a|b` is configured.
struct HealthVerifier {
    mode: Mode,
    verify_name: ServerName<'static>,
}

impl std::fmt::Debug for HealthVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HealthVerifier")
            .field("kind", &self.kind())
            .finish()
    }
}

impl HealthVerifier {
    /// Mirror the core's choice for a profile: skip -> accept all; pinned certificate -> only that
    /// certificate is trusted; else the platform verifier. Errors are stable result codes.
    fn new(
        skip_verification: bool,
        pinned_pem: Option<&str>,
        verify_name: &str,
    ) -> Result<Self, &'static str> {
        let verify_name =
            ServerName::try_from(verify_name.to_string()).map_err(|_| CODE_PROFILE_UNREADABLE)?;
        let provider = crate::tls_provider::provider();
        let pinned_pem = pinned_pem.filter(|p| !p.trim().is_empty());
        let mode = if skip_verification {
            Mode::Skip {
                schemes: provider
                    .signature_verification_algorithms
                    .supported_schemes(),
            }
        } else if let Some(pem) = pinned_pem {
            let pinned = CertificateDer::pem_slice_iter(pem.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| CODE_PROFILE_UNREADABLE)?;
            if pinned.is_empty() {
                return Err(CODE_PROFILE_UNREADABLE);
            }
            let mut roots = RootCertStore::empty();
            for cert in &pinned {
                roots
                    .add(cert.clone())
                    .map_err(|_| CODE_PROFILE_UNREADABLE)?;
            }
            let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .map_err(|_| CODE_PROFILE_UNREADABLE)?;
            Mode::Pinned { inner, pinned }
        } else {
            Mode::Platform(
                rustls_platform_verifier::Verifier::new(provider)
                    .map_err(|_| CODE_TLS_UNTRUSTED)?,
            )
        };
        Ok(Self { mode, verify_name })
    }

    fn kind(&self) -> CertKind {
        match self.mode {
            Mode::Skip { .. } => CertKind::Unverified,
            Mode::Pinned { .. } => CertKind::Pinned,
            Mode::Platform(_) => CertKind::Verified,
        }
    }
}

impl ServerCertVerifier for HealthVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let name = &self.verify_name;
        match &self.mode {
            Mode::Skip { .. } => Ok(ServerCertVerified::assertion()),
            Mode::Pinned { inner, pinned } => {
                match inner.verify_server_cert(end_entity, intermediates, name, ocsp_response, now)
                {
                    // The core trusts the pinned certificate itself, but it still verifies the host
                    // name afterwards: `ssl_verify_callback` (core/src/vpn_manager.cpp) runs
                    // `tls_verify_cert_host_name` and then `tls_verify_cert_ip`, and
                    // `X509_check_host` uses ALWAYS_CHECK_SUBJECT (net/src/tls.cpp), so the host
                    // name matches against the SAN or the CN, and the dial IP is the second chance.
                    // This waiver is WIDER than the core: it accepts the byte-identical pinned leaf
                    // for any name error, and for a CA certificate used as the end entity (the web
                    // verifier is stricter on both). Narrowing it needs the certificate CN and is
                    // tracked in BACKLOG (owner accepted the deferral on 2026-10-25 because
                    // `health_check` has no UI caller); it must land before a caller ships.
                    // Expiry, an unknown issuer and every other failure are checked before or
                    // instead of these errors and stay failures; the handshake signature is still
                    // verified.
                    Err(e)
                        if is_waivable_for_pin(&e)
                            && pinned.iter().any(|p| p.as_ref() == end_entity.as_ref()) =>
                    {
                        Ok(ServerCertVerified::assertion())
                    }
                    other => other,
                }
            }
            Mode::Platform(v) => {
                v.verify_server_cert(end_entity, intermediates, name, ocsp_response, now)
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        match &self.mode {
            Mode::Skip { .. } => Ok(HandshakeSignatureValid::assertion()),
            Mode::Pinned { inner, .. } => inner.verify_tls12_signature(message, cert, dss),
            Mode::Platform(v) => v.verify_tls12_signature(message, cert, dss),
        }
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        match &self.mode {
            Mode::Skip { .. } => Ok(HandshakeSignatureValid::assertion()),
            Mode::Pinned { inner, .. } => inner.verify_tls13_signature(message, cert, dss),
            Mode::Platform(v) => v.verify_tls13_signature(message, cert, dss),
        }
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        match &self.mode {
            Mode::Skip { schemes } => schemes.clone(),
            Mode::Pinned { inner, .. } => inner.supported_verify_schemes(),
            Mode::Platform(v) => v.supported_verify_schemes(),
        }
    }
}

/// TLS client configuration for the check. No ALPN: the TrustTunnel endpoint aborts handshakes
/// that advertise `h2` / `http/1.1` (see `cert_probe.rs`, FIX-FF).
fn build_client_config(
    verifier: Arc<HealthVerifier>,
    provider: Arc<CryptoProvider>,
) -> Result<ClientConfig, rustls::Error> {
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = Vec::new();
    Ok(config)
}

/// The `[endpoint]` keys the check needs.
struct EndpointProfile {
    hostname: String,
    addresses: Vec<String>,
    custom_sni: Option<String>,
    skip_verification: bool,
    certificate: Option<String>,
}

fn parse_endpoint_profile(text: &str) -> Option<EndpointProfile> {
    let value: toml::Value = toml::from_str(text).ok()?;
    let endpoint = value.get("endpoint")?.as_table()?;
    let string = |key: &str| {
        endpoint
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let addresses = endpoint
        .get("addresses")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|a| a.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Some(EndpointProfile {
        hostname: string("hostname").unwrap_or_default(),
        addresses,
        custom_sni: string("custom_sni").filter(|s| !s.trim().is_empty()),
        skip_verification: endpoint
            .get("skip_verification")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        certificate: string("certificate"),
    })
}

/// `(sni, verify_name)` for a profile, as the core picks them: a `custom_sni` is sent as SNI while
/// the hostname is verified; a hostname `a|b` sends `a` and verifies `b`; otherwise one name does
/// both.
fn select_tls_names(hostname: &str, custom_sni: Option<&str>) -> (String, String) {
    let verify_part = hostname
        .split_once('|')
        .map_or(hostname, |(_, verify)| verify);
    if let Some(sni) = custom_sni.map(str::trim).filter(|s| !s.is_empty()) {
        return (sni.to_string(), verify_part.to_string());
    }
    match hostname.split_once('|') {
        Some((sni, verify)) => (sni.to_string(), verify.to_string()),
        None => (hostname.to_string(), hostname.to_string()),
    }
}

/// Split a profile address (`host`, `host:port`, `203.0.113.4:port`, `[v6]:port`) into a host without
/// brackets and a port; the port defaults to 443. A present but unparseable port is `None`.
fn split_dial_target(addr: &str) -> Option<(String, u16)> {
    let addr = addr.trim();
    let (host, port) = if let Some(rest) = addr.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = match tail {
            "" => 443,
            tail => tail.strip_prefix(':')?.parse().ok()?,
        };
        (host, port)
    } else {
        match addr.matches(':').count() {
            // Bare host, or a bracketless IPv6 literal that has no unambiguous port.
            0 | 2.. => (addr, 443),
            _ => {
                let (host, port) = addr.split_once(':')?;
                (host, port.parse().ok()?)
            }
        }
    };
    (!host.is_empty()).then(|| (host.to_string(), port))
}

/// Status code of an `HTTP/1.x NNN ...` status line.
fn parse_status_line(buf: &[u8]) -> Option<u16> {
    let line = buf.split(|b| *b == b'\r' || *b == b'\n').next()?;
    let text = std::str::from_utf8(line).ok()?;
    let rest = text.strip_prefix("HTTP/1.")?;
    let mut parts = rest.split(' ');
    let minor = parts.next()?;
    if minor.len() != 1 || !minor.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let code = parts.next()?;
    if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    code.parse().ok()
}

/// Failures the pinned-leaf fallback may waive: a name the certificate does not carry (legacy
/// CN-only certificate) and a CA certificate used as the end entity (the app's own server install
/// issues a self-signed `CA:TRUE` certificate, because the core needs that to use the pin as its
/// trust anchor).
fn is_waivable_for_pin(err: &rustls::Error) -> bool {
    use rustls::CertificateError as C;
    match err {
        rustls::Error::InvalidCertificate(C::NotValidForName)
        | rustls::Error::InvalidCertificate(C::NotValidForNameContext { .. }) => true,
        // `Other` hides the webpki error behind a trait object; its Debug text names the variant.
        // If a rustls or webpki upgrade renames it, the match goes silent and the app's own
        // certificate stops being accepted when pinned; the tripwire is the test
        // `a_certificate_deployed_by_the_app_is_accepted_when_pinned`, which then fails.
        rustls::Error::InvalidCertificate(C::Other(other)) => {
            format!("{other:?}").contains("CaUsedAsEndEntity")
        }
        _ => false,
    }
}

/// Stable code for a certificate or handshake error raised by rustls.
fn certificate_failure_code(err: &rustls::Error) -> &'static str {
    use rustls::CertificateError as C;
    match err {
        rustls::Error::InvalidCertificate(
            C::Expired | C::ExpiredContext { .. } | C::NotValidYet | C::NotValidYetContext { .. },
        ) => CODE_TLS_EXPIRED,
        rustls::Error::InvalidCertificate(_) | rustls::Error::General(_) => CODE_TLS_UNTRUSTED,
        _ => CODE_UNREACHABLE,
    }
}

/// Map a handshake failure to a stable code.
fn handshake_failure_code(err: &std::io::Error) -> &'static str {
    match err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
    {
        Some(e) => certificate_failure_code(e),
        None => CODE_UNREACHABLE,
    }
}

enum Attempt {
    Alive { status: Option<u16>, kind: CertKind },
    Failed(&'static str),
}

/// Send `GET /_check` and read the status line, within `budget`. Returns None on a timeout, an
/// I/O error, a close without data or an unparsable line: callers treat the status as optional.
async fn read_status_bounded<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    host_header: &str,
    budget: Duration,
) -> Option<u16> {
    let request =
        format!("GET /_check HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n");
    let exchange = async {
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut buf = [0u8; 1024];
        let mut filled = 0;
        while filled < buf.len() {
            match stream.read(&mut buf[filled..]).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    filled += n;
                    if buf[..filled].windows(2).any(|w| w == b"\r\n") {
                        break;
                    }
                }
            }
        }
        parse_status_line(&buf[..filled])
    };
    tokio::time::timeout(budget, exchange).await.ok().flatten()
}

async fn probe_address(profile: &EndpointProfile, addr: &str) -> Attempt {
    let Some((host, port)) = split_dial_target(addr) else {
        return Attempt::Failed(CODE_UNREACHABLE);
    };
    let name_source = if profile.hostname.is_empty() {
        host.as_str()
    } else {
        profile.hostname.as_str()
    };
    let (sni, verify_name) = select_tls_names(name_source, profile.custom_sni.as_deref());
    let verifier = match HealthVerifier::new(
        profile.skip_verification,
        profile.certificate.as_deref(),
        &verify_name,
    ) {
        Ok(v) => v,
        Err(code) => return Attempt::Failed(code),
    };
    let kind = verifier.kind();
    let provider = crate::tls_provider::provider();
    let Ok(config) = build_client_config(Arc::new(verifier), provider) else {
        return Attempt::Failed(CODE_TLS_UNTRUSTED);
    };
    let Ok(sni_name) = ServerName::try_from(sni) else {
        return Attempt::Failed(CODE_PROFILE_UNREADABLE);
    };
    let host_header = sni_name.to_str().into_owned();

    let Ok(tcp) = TcpStream::connect((host.as_str(), port)).await else {
        return Attempt::Failed(CODE_UNREACHABLE);
    };
    let mut tls = match TlsConnector::from(Arc::new(config))
        .connect(sni_name, tcp)
        .await
    {
        Ok(tls) => tls,
        Err(e) => return Attempt::Failed(handshake_failure_code(&e)),
    };

    // The verified handshake is the liveness proof; the status is a bonus. Any status line counts
    // (404 and 403 included): the endpoint answered. The status read has its own short budget so
    // an endpoint that completes TLS and then never answers `/_check` is still reported alive
    // instead of consuming the whole per-address timeout and turning into a failure.
    let status = read_status_bounded(&mut tls, &host_header, STATUS_READ_BUDGET).await;
    Attempt::Alive { status, kind }
}

/// Failure that is most useful to report when no address answered: a certificate problem beats a
/// timeout, which beats plain unreachability.
fn failure_rank(code: &str) -> u8 {
    match code {
        CODE_UNREACHABLE => 0,
        CODE_TIMEOUT => 1,
        _ => 2,
    }
}

async fn probe_all(profile: &EndpointProfile, started: Instant) -> HealthCheckResult {
    probe_all_with(
        profile.addresses.len(),
        started,
        TOTAL_BUDGET,
        PER_ADDRESS_BUDGET,
        |index| probe_address(profile, &profile.addresses[index]),
    )
    .await
}

/// Walk `count` addresses in order, each within `min(per_address, what is left of total)`, and
/// stop when the overall budget is spent. The walk owns the overall budget (instead of an outer
/// timeout that would drop everything collected) so the most useful failure seen so far, and its
/// address index, is still reported when a later address hangs.
async fn probe_all_with<F, Fut>(
    count: usize,
    started: Instant,
    total: Duration,
    per_address: Duration,
    mut probe: F,
) -> HealthCheckResult
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Attempt>,
{
    let mut worst: Option<(usize, &'static str)> = None;
    let mut budget_spent = false;
    for index in 0..count {
        let remaining = total.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            budget_spent = true;
            break;
        }
        let attempt = match tokio::time::timeout(per_address.min(remaining), probe(index)).await {
            Ok(attempt) => attempt,
            Err(_) => Attempt::Failed(CODE_TIMEOUT),
        };
        match attempt {
            Attempt::Alive { status, kind } => {
                return HealthCheckResult {
                    ok: true,
                    latency_ms: started.elapsed().as_millis() as i64,
                    status,
                    certificate: Some(kind.as_str()),
                    address_index: Some(index),
                    error_code: None,
                };
            }
            Attempt::Failed(code) => {
                if worst.is_none_or(|(_, w)| failure_rank(code) > failure_rank(w)) {
                    worst = Some((index, code));
                }
            }
        }
    }
    match worst {
        Some((index, code)) => HealthCheckResult::failure(code, Some(index)),
        // The budget was gone before any address was tried.
        None if budget_spent => HealthCheckResult::failure(CODE_TIMEOUT, None),
        None => HealthCheckResult::failure(CODE_NO_ADDRESS, None),
    }
}

async fn run_health_check(dir: &Path, config_id: &str) -> HealthCheckResult {
    let started = Instant::now();
    let entry = match super::manifest::read_manifest(dir) {
        Ok(m) => m.configs.into_iter().find(|c| c.id == config_id),
        Err(_) => None,
    };
    let Some(entry) = entry else {
        return HealthCheckResult::failure(CODE_CONFIG_NOT_FOUND, None);
    };
    // The profile lock is held only inside this read and released before any socket is opened.
    let Ok(text) = crate::profile_store::read_text(Path::new(&entry.path)) else {
        return HealthCheckResult::failure(CODE_PROFILE_UNREADABLE, None);
    };
    let Some(profile) = parse_endpoint_profile(&text) else {
        return HealthCheckResult::failure(CODE_PROFILE_UNREADABLE, None);
    };
    if profile.addresses.is_empty() {
        return HealthCheckResult::failure(CODE_NO_ADDRESS, None);
    }
    // `probe_all` enforces TOTAL_BUDGET itself; this outer timeout is only a backstop for a probe
    // that ignores its own deadline, so it must sit a little above the inner budget.
    match tokio::time::timeout(
        TOTAL_BUDGET + Duration::from_millis(500),
        probe_all(&profile, started),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => HealthCheckResult::failure(CODE_TIMEOUT, None),
    }
}

/// HTTP-based health check using the TrustTunnel `_check` endpoint, with the server certificate
/// verified like the core verifies it for the same profile (SEC-02).
///
/// Takes only a connection id; the profile is read here (D-06). There is no frontend caller in
/// this phase. The result never contains an address, a path or raw TLS text.
#[tauri::command]
pub async fn health_check(config_id: String) -> HealthCheckResult {
    run_health_check(&crate::ssh::user_data_dir(), &config_id).await
}

/// The round trip to a port of a server in milliseconds, measured past the VPN; -1 when the port
/// stayed silent to a few questions, -2 when it could not be asked.
#[tauri::command]
pub async fn ping_endpoint(host: String, port: u16) -> i64 {
    match super::ping::ask_endpoint(&host, port).await {
        super::ping::PingResult::Ok { ms } => ms as i64,
        super::ping::PingResult::Unreachable => -1,
        super::ping::PingResult::NoData => -2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::manifest::{write_manifest_atomic, ConfigEntry, Manifest};
    use rustls::pki_types::pem::PemObject;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// A moment inside the validity window of the checked-in fixtures (generated 2026-10-24,
    /// valid for 3650 days).
    const NOW_VALID: u64 = 1_793_059_200;

    /// Read a fixture relative to the crate root (cargo test sets cwd = src-tauri/).
    fn read_fixture(name: &str) -> String {
        let path = format!("tests/fixtures/{name}");
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("fixture {name} unreadable from cwd: {e}"))
    }

    fn leaf_der(pem: &str) -> CertificateDer<'static> {
        CertificateDer::from_pem_slice(pem.as_bytes()).expect("fixture parses")
    }

    fn at(secs: u64) -> UnixTime {
        UnixTime::since_unix_epoch(Duration::from_secs(secs))
    }

    /// A fresh folder inside the sandbox data root holding the manifest and the profiles, so the
    /// profile store accepts the profile paths and no other test sees the manifest.
    fn sandbox_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            crate::ssh::user_data_dir().join(format!("health-tests-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Register `id` in a manifest under `dir`; the profile file is written only when `body` is set.
    fn add_profile(dir: &Path, id: &str, body: Option<&str>) {
        let path = dir.join(format!("{id}.toml"));
        if let Some(body) = body {
            std::fs::write(&path, body).unwrap();
        }
        let mut manifest = Manifest::default();
        manifest.configs.push(ConfigEntry {
            id: id.to_string(),
            name: "Health".into(),
            path: path.to_string_lossy().to_string(),
            order: 0,
            last_used: false,
            copy: false,
        });
        write_manifest_atomic(dir, &manifest).unwrap();
    }

    #[tokio::test]
    async fn unknown_connection_id_is_config_not_found() {
        let dir = sandbox_dir();
        add_profile(&dir, "present", None);
        let r = run_health_check(&dir, "no-such-id").await;
        assert!(!r.ok);
        assert_eq!(r.error_code, Some("HEALTH_CONFIG_NOT_FOUND"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn missing_profile_file_is_profile_unreadable() {
        let dir = sandbox_dir();
        add_profile(&dir, "gone", None);
        let r = run_health_check(&dir, "gone").await;
        assert!(!r.ok);
        assert_eq!(r.error_code, Some("HEALTH_PROFILE_UNREADABLE"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn closed_port_is_unreachable_without_leaking_address_or_path() {
        let dir = sandbox_dir();
        // Bind and drop: the port is known to be free, so nothing listens on it.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let body = format!(
            "[endpoint]
hostname = \"health.test\"
addresses = [\"127.0.0.1:{port}\"]
"
        );
        add_profile(&dir, "closed", Some(&body));
        let r = run_health_check(&dir, "closed").await;
        assert!(!r.ok);
        assert_eq!(r.error_code, Some("HEALTH_UNREACHABLE"));
        assert_eq!(r.address_index, Some(0));
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.contains("127.0.0.1"), "address leaked: {json}");
        assert!(!json.contains("health-tests"), "path leaked: {json}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pinned_certificate_is_accepted_for_its_own_name() {
        let pem = read_fixture("health_san.pem");
        let v = HealthVerifier::new(false, Some(&pem), "health.test").expect("verifier builds");
        let name = ServerName::try_from("health.test").unwrap();
        v.verify_server_cert(&leaf_der(&pem), &[], &name, &[], at(NOW_VALID))
            .expect("the pinned leaf is trusted");
        assert_eq!(v.kind(), CertKind::Pinned);
    }

    // ── Verifier matrix (no sockets: verify_server_cert is driven with an explicit time) ─────────

    /// Four thousand days past the fixtures' issue date: beyond the 3650-day validity.
    const NOW_EXPIRED: u64 = NOW_VALID + 4000 * 86_400;

    fn verify(
        v: &HealthVerifier,
        leaf_pem: &str,
        now: u64,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let name = ServerName::try_from("health.test").unwrap();
        v.verify_server_cert(&leaf_der(leaf_pem), &[], &name, &[], at(now))
    }

    #[test]
    fn a_different_certificate_is_rejected_when_another_is_pinned() {
        let pinned = read_fixture("health_san.pem");
        let v = HealthVerifier::new(false, Some(&pinned), "health.test").unwrap();
        let err = verify(&v, &read_fixture("health_other.pem"), NOW_VALID).unwrap_err();
        assert_eq!(certificate_failure_code(&err), "HEALTH_TLS_UNTRUSTED");
    }

    #[test]
    fn a_pinned_certificate_without_san_is_accepted_when_the_leaf_is_byte_identical() {
        let pem = read_fixture("health_cn_only.pem");
        let v = HealthVerifier::new(false, Some(&pem), "health.test").unwrap();
        verify(&v, &pem, NOW_VALID).expect("a CN-only pin matches the core, which reads the CN");
        assert_eq!(v.kind(), CertKind::Pinned);
    }

    #[test]
    fn the_cn_fallback_does_not_rescue_a_different_leaf() {
        let pinned = read_fixture("health_cn_only.pem");
        let v = HealthVerifier::new(false, Some(&pinned), "health.test").unwrap();
        // The other leaf also fails on the name, but it is not the pinned certificate.
        assert!(verify(&v, &read_fixture("health_other.pem"), NOW_VALID).is_err());
    }

    #[test]
    fn a_certificate_deployed_by_the_app_is_accepted_when_pinned() {
        // The app's own server install issues a self-signed CA:TRUE certificate (the core needs it
        // to use the pin as its trust anchor); the strict web verifier calls that a CA used as an
        // end entity.
        let pem = read_fixture("health_deployed.pem");
        let v = HealthVerifier::new(false, Some(&pem), "health.test").unwrap();
        verify(&v, &pem, NOW_VALID).expect("the pinned deployed certificate is trusted");
    }

    #[test]
    fn the_fallback_never_rescues_expiry() {
        for fixture in [
            "health_san.pem",
            "health_cn_only.pem",
            "health_deployed.pem",
        ] {
            let pem = read_fixture(fixture);
            let v = HealthVerifier::new(false, Some(&pem), "health.test").unwrap();
            let err = verify(&v, &pem, NOW_EXPIRED).expect_err(fixture);
            assert_eq!(
                certificate_failure_code(&err),
                "HEALTH_TLS_EXPIRED",
                "{fixture}"
            );
        }
    }

    #[test]
    fn the_platform_verifier_rejects_an_unknown_self_signed_certificate() {
        let v = HealthVerifier::new(false, None, "health.test").unwrap();
        assert_eq!(v.kind(), CertKind::Verified);
        let err = verify(&v, &read_fixture("health_san.pem"), NOW_VALID).unwrap_err();
        assert_eq!(certificate_failure_code(&err), "HEALTH_TLS_UNTRUSTED");
    }

    #[test]
    fn a_blank_certificate_value_means_no_pin() {
        let v = HealthVerifier::new(false, Some("  \n"), "health.test").unwrap();
        assert_eq!(v.kind(), CertKind::Verified);
    }

    #[test]
    fn skip_verification_accepts_anything_and_says_unverified() {
        // The profile's own switch wins over a pinned certificate, like in the core.
        let pinned = read_fixture("health_san.pem");
        let v = HealthVerifier::new(true, Some(&pinned), "elsewhere.test").unwrap();
        verify(&v, &read_fixture("health_other.pem"), NOW_VALID).expect("skip accepts any leaf");
        assert_eq!(v.kind(), CertKind::Unverified);
        assert_eq!(v.kind().as_str(), "unverified");
    }

    #[test]
    fn the_name_the_handshake_passes_is_ignored_in_favour_of_the_profile_name() {
        let pem = read_fixture("health_san.pem");
        let v = HealthVerifier::new(false, Some(&pem), "health.test").unwrap();
        // With SNI custom the handshake carries the SNI name, not the name the core verifies.
        let sni_name = ServerName::try_from("front.example").unwrap();
        v.verify_server_cert(&leaf_der(&pem), &[], &sni_name, &[], at(NOW_VALID))
            .expect("the verifier checks its own verify name");
    }

    // ── Names, dial targets, status lines ───────────────────────────────────────────────────────

    #[test]
    fn custom_sni_is_sent_and_the_hostname_is_verified() {
        assert_eq!(
            select_tls_names("h.test", Some("s.test")),
            ("s.test".to_string(), "h.test".to_string())
        );
    }

    #[test]
    fn a_pipe_in_the_hostname_splits_sni_from_the_verify_name() {
        assert_eq!(
            select_tls_names("a.test|b.test", None),
            ("a.test".to_string(), "b.test".to_string())
        );
    }

    #[test]
    fn a_plain_hostname_is_both_sni_and_verify_name() {
        assert_eq!(
            select_tls_names("h.test", None),
            ("h.test".to_string(), "h.test".to_string())
        );
    }

    #[test]
    fn dial_targets_handle_ipv6_ipv4_and_a_missing_port() {
        assert_eq!(
            split_dial_target("[2001:db8::1]:443"),
            Some(("2001:db8::1".to_string(), 443))
        );
        assert_eq!(
            split_dial_target("203.0.113.4:8443"),
            Some(("203.0.113.4".to_string(), 8443))
        );
        assert_eq!(
            split_dial_target("host.test"),
            Some(("host.test".to_string(), 443))
        );
        assert_eq!(
            split_dial_target("[2001:db8::1]"),
            Some(("2001:db8::1".to_string(), 443))
        );
        assert_eq!(split_dial_target("host.test:notaport"), None);
    }

    /// 40-25 (E-16): the addresses a profile carries once the wizard writes an IPv6 entry after
    /// the IPv4 one. Documentation-range values only.
    const TWO_ADDRESSES: [&str; 2] = ["203.0.113.10:443", "[2001:db8::10]:443"];

    #[test]
    fn split_dial_target_reads_every_two_address_shape() {
        for (addr, host, port) in [
            ("[2001:db8::10]:443", "2001:db8::10", 443),
            ("203.0.113.10:443", "203.0.113.10", 443),
            ("vpn.example.com:443", "vpn.example.com", 443),
        ] {
            assert_eq!(
                split_dial_target(addr),
                Some((host.to_string(), port)),
                "{addr}"
            );
        }
    }

    #[test]
    fn two_addresses_stay_in_file_order() {
        let both = format!(
            "[endpoint]
hostname = \"trusttunnel.local\"
addresses = [\"{}\", \"{}\"]
",
            TWO_ADDRESSES[0], TWO_ADDRESSES[1]
        );
        let parsed = parse_endpoint_profile(&both).expect("a profile with two addresses parses");
        assert_eq!(parsed.addresses, TWO_ADDRESSES);

        let swapped = format!(
            "[endpoint]
hostname = \"trusttunnel.local\"
addresses = [\"{}\", \"{}\"]
",
            TWO_ADDRESSES[1], TWO_ADDRESSES[0]
        );
        let parsed = parse_endpoint_profile(&swapped).expect("the swapped order parses");
        assert_eq!(parsed.addresses, [TWO_ADDRESSES[1], TWO_ADDRESSES[0]]);
    }

    #[test]
    fn any_http_status_line_counts() {
        assert_eq!(
            parse_status_line(b"HTTP/1.1 404 Not Found\r\nServer: x\r\n\r\n"),
            Some(404)
        );
        assert_eq!(parse_status_line(b"HTTP/1.1 403 Forbidden\r\n"), Some(403));
        assert_eq!(
            parse_status_line(b"HTTP/1.0 407 Proxy Authentication Required\r\n"),
            Some(407)
        );
        assert_eq!(parse_status_line(b"HTTP/1.1 200 OK\r\n"), Some(200));
        assert_eq!(parse_status_line(b"garbage\r\n"), None);
        assert_eq!(parse_status_line(b"HTTP/1.1 20 OK\r\n"), None);
        assert_eq!(parse_status_line(b""), None);
    }

    #[test]
    fn the_client_config_offers_no_alpn() {
        let provider = crate::tls_provider::provider();
        let verifier = Arc::new(HealthVerifier::new(true, None, "health.test").unwrap());
        let config = build_client_config(verifier, provider).unwrap();
        assert!(config.alpn_protocols.is_empty());
    }

    #[test]
    fn the_command_takes_only_a_connection_id_and_no_unverified_client_remains() {
        // D-06: the webview cannot pass a certificate, a skip flag or an address.
        let source = include_str!("network.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        assert!(production
            .contains("pub async fn health_check(config_id: String) -> HealthCheckResult"));
        let unverified_client = ["danger_accept", "_invalid_certs"].concat();
        assert!(!production.contains(&unverified_client));
    }

    #[tokio::test]
    async fn a_peer_that_never_answers_gives_no_status_within_the_budget() {
        // WR-04: the verified handshake already proved the endpoint alive; a silent `/_check`
        // must cost one short budget, not the whole per-address timeout.
        let (mut client, _peer) = tokio::io::duplex(1024);
        let started = Instant::now();
        let status =
            read_status_bounded(&mut client, "health.test", Duration::from_millis(100)).await;
        assert_eq!(status, None);
        assert!(started.elapsed() < Duration::from_millis(600));
    }

    #[tokio::test]
    async fn the_status_line_of_the_peer_is_returned() {
        let (mut client, mut peer) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let mut request = vec![0u8; 512];
            let n = peer.read(&mut request).await.unwrap();
            peer.write_all(b"HTTP/1.1 404 Not Found\r\n\r\n")
                .await
                .unwrap();
            request.truncate(n);
            request
        });
        let status = read_status_bounded(&mut client, "health.test", Duration::from_secs(2)).await;
        assert_eq!(status, Some(404));
        let request = String::from_utf8(server.await.unwrap()).unwrap();
        assert_eq!(
            request,
            "GET /_check HTTP/1.1\r\nHost: health.test\r\nConnection: close\r\n\r\n"
        );
    }

    #[tokio::test]
    async fn a_peer_that_closes_without_writing_gives_no_status() {
        let (mut client, peer) = tokio::io::duplex(1024);
        drop(peer);
        let status = read_status_bounded(&mut client, "health.test", Duration::from_secs(2)).await;
        assert_eq!(status, None);
    }

    /// A probe that never finishes, like an address that swallows packets.
    async fn hang() -> Attempt {
        std::future::pending::<Attempt>().await
    }

    #[tokio::test]
    async fn the_best_failure_survives_when_the_overall_budget_runs_out() {
        // WR-04 issue 2: a certificate failure on address 0 must not be replaced by a bare
        // timeout because addresses 1 and 2 hang past the overall budget.
        let started = Instant::now();
        let r = probe_all_with(
            3,
            started,
            Duration::from_millis(300),
            Duration::from_millis(200),
            |i| async move {
                match i {
                    0 => Attempt::Failed(CODE_TLS_UNTRUSTED),
                    _ => hang().await,
                }
            },
        )
        .await;
        assert!(!r.ok);
        assert_eq!(r.error_code, Some(CODE_TLS_UNTRUSTED));
        assert_eq!(r.address_index, Some(0));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_hanging_address_times_out_and_the_next_one_can_still_answer() {
        let r = probe_all_with(
            2,
            Instant::now(),
            Duration::from_millis(400),
            Duration::from_millis(150),
            |i| async move {
                match i {
                    0 => hang().await,
                    _ => Attempt::Alive {
                        status: Some(404),
                        kind: CertKind::Verified,
                    },
                }
            },
        )
        .await;
        assert!(r.ok);
        assert_eq!(r.address_index, Some(1));
        assert_eq!(r.status, Some(404));
        assert_eq!(r.certificate, Some("verified"));
        assert_eq!(r.error_code, None);
    }

    /// 40-25 (E-16): a server that answers only on its IPv6 address is still found. The walk goes
    /// in file order with the production budgets, no socket is opened.
    #[tokio::test]
    async fn ipv4_fails_ipv6_answers() {
        let r = probe_all_with(
            TWO_ADDRESSES.len(),
            Instant::now(),
            TOTAL_BUDGET,
            PER_ADDRESS_BUDGET,
            |i| async move {
                match i {
                    0 => Attempt::Failed(CODE_UNREACHABLE),
                    _ => Attempt::Alive {
                        status: Some(404),
                        kind: CertKind::Verified,
                    },
                }
            },
        )
        .await;
        assert!(r.ok);
        assert_eq!(r.address_index, Some(1));
        assert_eq!(r.error_code, None);

        // Both fail: the most useful code (a timeout beats unreachable) and its index are reported.
        let r = probe_all_with(
            TWO_ADDRESSES.len(),
            Instant::now(),
            TOTAL_BUDGET,
            PER_ADDRESS_BUDGET,
            |i| async move {
                match i {
                    0 => Attempt::Failed(CODE_UNREACHABLE),
                    _ => Attempt::Failed(CODE_TIMEOUT),
                }
            },
        )
        .await;
        assert!(!r.ok);
        assert_eq!(r.error_code, Some(CODE_TIMEOUT));
        assert_eq!(r.address_index, Some(1));
    }

    #[tokio::test]
    async fn when_every_address_hangs_the_first_timeout_is_reported() {
        let started = Instant::now();
        let r = probe_all_with(
            3,
            started,
            Duration::from_millis(300),
            Duration::from_millis(200),
            |_| hang(),
        )
        .await;
        assert!(!r.ok);
        assert_eq!(r.error_code, Some(CODE_TIMEOUT));
        assert_eq!(r.address_index, Some(0));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn the_profile_lock_is_free_while_the_network_wait_runs() {
        let dir = sandbox_dir();
        // A local listener that accepts and stays silent until the test lets it go, so the TLS
        // handshake stalls as long as the test needs, however busy the machine is.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted, connected) = std::sync::mpsc::channel::<()>();
        let (let_go, silent) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let held = listener.accept();
            let _ = accepted.send(());
            let _ = silent.recv();
            drop(held);
        });
        let body =
            format!("[endpoint]\nhostname = \"health.test\"\naddresses = [\"127.0.0.1:{port}\"]\n");
        add_profile(&dir, "stalled", Some(&body));
        let profile_path = dir.join("stalled.toml");

        let dir_for_check = dir.clone();
        let check = tokio::spawn(async move { run_health_check(&dir_for_check, "stalled").await });
        tokio::task::spawn_blocking(move || connected.recv_timeout(Duration::from_secs(20)))
            .await
            .unwrap()
            .expect("the check connects");

        let got = tokio::task::spawn_blocking(move || {
            crate::profile_store::lock(&profile_path).map(|_guard| ())
        })
        .await
        .unwrap();
        assert!(got.is_ok());
        // The lock was free while the check waited, not because the check gave up: a check that had
        // held it would be over within a moment of letting go.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !check.is_finished(),
            "the profile lock must not be held during network I/O"
        );

        check.abort();
        drop(let_go);
        holder.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }
}
