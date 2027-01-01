//! Endpoint reachability as direct TCP handshake RTT, measured by a one-shot native
//! core helper bound to physical egress. The helper never starts a VPN session.
//!
//! A GUI TcpStream::connect is unsuitable while the TUN is active: early TCP
//! acknowledgement can complete locally before the real server answers. The core
//! executable already has the active Kill Switch's application permission; binding
//! a GUI socket alone would instead be denied. Missing helper capability yields
//! NoData rather than an unprotected or synthetic fallback.
//!
//! Config targets are read from path-validated application TOML files. Probe
//! arguments contain only a numeric destination and timeout, never credentials.
//! The metric is endpoint TCP RTT, not latency of traffic carried by the VPN.

use serde::{Deserialize, Serialize};
use std::time::Duration;

// `std::path::Path` is only used by the test fixtures below (the production validator moved to
// commands::paths in WR-03), so import it inside the test module to keep the lib build clean.

/// Default endpoint port when a config's `addresses` entry carries no explicit `:port`.
/// TrustTunnel endpoints listen on 443 (TLS-camouflage) by convention (deploy.rs).
const DEFAULT_ENDPOINT_PORT: u16 = 443;

/// The result of one endpoint-reachability probe (D-16). Serde-tagged so the frontend
/// gets a clean discriminated union: `{ "status": "ok", "ms": 42 }` /
/// `{ "status": "unreachable" }` / `{ "status": "no-data" }`. The frontend maps the
/// numeric ms into the green/yellow/red bands; `unreachable` → «Недоступен»; `no-data`
/// → «—» (never red).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum PingResult {
    /// A physical TCP handshake succeeded; `ms` is its native measured round-trip.
    Ok { ms: u64 },
    /// The connect was refused, reset, or timed out — the endpoint is not reachable.
    Unreachable,
    /// No measurement is available (e.g. the config has no usable host). NEVER red.
    NoData,
}

// ─── Host validation (mirrors ssh::sanitize whitelist validators) ────────────

/// Validate a ping target host as a hostname / IPv4 / IPv6 literal using the SAME
/// whitelist spirit as `ssh::sanitize::validate_ssh_host` / `validate_tls_domain`: only
/// ASCII alphanumerics + `- . : [ ]` (the union of hostname / IPv4 / IPv6 chars). Every
/// shell metacharacter is rejected by omission. Even though the host is read Rust-side
/// from the trusted config (not frontend-supplied), we validate it before the TCP connect
/// as defense-in-depth (T-11-06) and to fail fast on a corrupt config.
fn validate_ping_host(host: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err("Ping host must not be empty".into());
    }
    if host.len() > 253 {
        return Err("Ping host too long (max 253 chars)".into());
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':' | '[' | ']'))
    {
        return Err("Ping host contains invalid characters".into());
    }
    Ok(())
}

// WR-03: path-traversal validation now lives in one shared place (commands::paths) instead of
// three byte-similar copies. Re-export under the local name so this module's call sites read
// unchanged (T-11-06: the ping path must be a real config inside the portable data dir).
use crate::commands::paths::validate_app_path;

// ─── host:port extraction from the config's own .toml ────────────────────────

/// Read the endpoint host + port from a config `.toml`'s `[endpoint]` section Rust-side.
///
/// The endpoint section carries `hostname` (the TLS-SNI name) and `addresses` (an array of
/// `"ip:port"` strings — see `ssh/deploy.rs` export + `ssh/mod.rs::build_client_config`).
///
/// 16-12 gap PING-IP: prefer the DIAL TARGET — the host of the first `addresses` entry
/// (the real IP) — over `hostname`. For a self-hosted server `hostname` is a FAKE TLS-SNI
/// name (`trusttunnel.local`) that does not resolve in DNS, so probing it read
/// «Недоступен» even when the IP server was reachable. The endpoint actually DIALS
/// `addresses[0]`, so that is what the reachability probe must hit. `hostname` is used only
/// as the fallback when there is no address (a pure-domain config where `hostname` == the
/// dial target anyway, so behavior is unchanged). The PORT always comes from the first
/// `addresses` entry's `:port` suffix, defaulting to 443 when absent. NEVER reads
/// `endpoint.password` (D-29).
pub(crate) fn read_endpoint_host_port(content: &str) -> Result<(String, u16), String> {
    let v: toml::Value =
        toml::from_str(content).map_err(|e| format!("Failed to parse config: {e}"))?;
    let ep = v
        .get("endpoint")
        .and_then(|e| e.as_table())
        .ok_or("Config has no [endpoint] section")?;

    // The address entry to read, "host:port" — used for the port, and for the host when there is
    // no named hostname. The first IPv4 literal when the list has one, else the first entry:
    // profiles made by the app list [IPv4, IPv6], but a profile made on the server may list IPv6
    // first, and on a network without IPv6 probing that entry reads «Недоступен» although the core
    // connects over IPv4. The egress guard (`config_dial_ip`) shares this choice, and IPv4 is also
    // the family it prefers for a resolved name.
    let entries: Vec<&str> = ep
        .get("addresses")
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|s| s.as_str()).collect())
        .unwrap_or_default();
    let first_addr = entries
        .iter()
        .copied()
        .find(|entry| {
            host_from_addr(entry).is_some_and(|host| host.parse::<std::net::Ipv4Addr>().is_ok())
        })
        .or_else(|| entries.first().copied());

    // Port: parse the `:port` suffix of the first address. WR-04: a PRESENT-but-invalid port
    // (`:99999`, `:abc`) is a corrupt config — surface it as an error (the command maps that to
    // NoData «—») rather than silently probing the 443 default and showing a result for the
    // wrong port. An ABSENT port keeps the 443 default (the connect convention).
    let port = match first_addr.map(parse_port_from_addr) {
        Some(PortParse::Invalid) => {
            return Err("Config endpoint address has an invalid port".into());
        }
        Some(PortParse::Port(p)) => p,
        // No address, or an address with no `:port` suffix → the 443 default.
        Some(PortParse::Absent) | None => DEFAULT_ENDPOINT_PORT,
    };

    // Host: 16-12 gap PING-IP — prefer the DIAL IP from addresses[0] (the real target the
    // endpoint connects to), else fall back to the named hostname. A self-hosted server
    // carries a fake, unresolvable `trusttunnel.local` hostname over a real bare-IP
    // addresses[0]; probing the .local name read a false «Недоступен». For a pure-domain
    // config there is no addresses entry (or it equals the domain), so this falls back to
    // hostname and behavior is unchanged.
    let addr_host = first_addr.and_then(host_from_addr);
    let hostname = ep
        .get("hostname")
        .and_then(|h| h.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let host = addr_host
        .or(hostname)
        .ok_or("Config endpoint has no hostname or address")?;

    Ok((host, port))
}

/// Every host a profile's endpoint can be reached by: the `[endpoint]` hostname and the host of
/// every `addresses` entry, lowercased, without the port or IPv6 brackets, in file order and
/// without repeats. Used to match a VPN profile to saved SSH access and to the live session.
/// Never reads the endpoint password (D-29). An unreadable profile has no hosts.
pub(crate) fn profile_endpoint_hosts(content: &str) -> Vec<String> {
    let Ok(profile) = toml::from_str::<toml::Value>(content) else {
        return Vec::new();
    };
    let Some(endpoint) = profile.get("endpoint").and_then(|e| e.as_table()) else {
        return Vec::new();
    };
    let mut hosts: Vec<String> = Vec::new();
    let mut push = |host: &str| {
        let host = host
            .trim()
            .trim_matches(|c| c == '[' || c == ']')
            .to_ascii_lowercase();
        if !host.is_empty() && !hosts.contains(&host) {
            hosts.push(host);
        }
    };
    if let Some(name) = endpoint.get("hostname").and_then(|h| h.as_str()) {
        push(name);
    }
    if let Some(addresses) = endpoint.get("addresses").and_then(|a| a.as_array()) {
        for address in addresses.iter().filter_map(|a| a.as_str()) {
            if let Some(host) = host_from_addr(address) {
                push(&host);
            }
        }
    }
    hosts
}

/// How long a DNS lookup of the endpoint hostname may take before the egress guard gives up and
/// connects with no override. Short on purpose: this sits on the connect path, and a stalled
/// resolver must never hold the connect hostage — losing the override only costs the guard, which
/// is exactly the pre-guard behaviour.
const DIAL_RESOLVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The server's DIAL IP as an `IpAddr`, read from a config file — the destination the egress guard
/// asks Windows to route towards (`net_egress::decide`).
///
/// Reuses the same `[endpoint]` reader the reachability probe uses, so "which address do we dial"
/// has ONE definition. A literal IP is used as-is; a HOSTNAME is resolved.
///
/// Resolving is not optional. An earlier revision returned `None` for a hostname, on the assumption
/// that configs generated by this app always dial a bare IP in `addresses[0]`. That assumption was
/// WRONG: real configs in the field carry a domain there (`vpn.example.com:443`,
/// `cdn.example.com:443`), so the guard computed no destination, made no override, and was
/// silently inert on exactly the machines it exists to rescue — the field log read
/// `os-best-route if=n/a (server unknown) -> no override`.
///
/// The two original objections do not survive contact with that fact. "It duplicates the core's
/// resolution" — we do not need the core's exact peer, only which interface egresses towards it, and
/// any A/AAAA record of that host resolves to the same egress. "A poisoned resolver could answer
/// wrongly" — this runs in OUR process through the OS resolver before the tunnel is up, not through
/// the core's broken interface pick; and if resolution fails we simply return `None` and behave as
/// before. Bounded by `DIAL_RESOLVE_TIMEOUT` on a detached thread so a hung resolver cannot stall
/// the connect.
pub(crate) fn config_dial_ip(config_path: &str) -> Option<std::net::IpAddr> {
    servers().looked_up = None;
    let (ip, name) = look_up_server(config_path)?;
    servers().looked_up = name.map(|name| (name, ip));
    Some(ip)
}

/// AUTOCONNECT-NO-NET-01: would the start of a core for this profile name it an adapter to take
/// ([`crate::net_egress::decide`])? For a question before any start: nothing is written down.
pub(crate) fn server_is_within_reach(config_path: &str) -> bool {
    validate_app_path(config_path).is_ok()
        && crate::net_egress::leads_to(|| look_up_server(config_path).map(|(ip, _)| ip))
}

/// The address a profile dials, and the name it was looked up by.
fn look_up_server(config_path: &str) -> Option<(std::net::IpAddr, Option<String>)> {
    let content = std::fs::read_to_string(config_path).ok()?;
    let (host, port) = read_endpoint_host_port(&content).ok()?;
    // Strip brackets off a literal IPv6 (`[::1]`) before parsing.
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        return Some((ip, None));
    }
    let ip = resolve_host_bounded(trimmed, port)?;
    Some((ip, Some(trimmed.to_string())))
}

/// A server by its name, and the address it had. A dead tunnel takes the system resolver with it,
/// so the server of a lost session cannot be found by its name any more. Memory only.
pub(crate) type KnownServer = (String, std::net::IpAddr);

struct Servers {
    /// What the lookup before the newest start of a core found; nothing for a server that the
    /// profile gives by its address.
    looked_up: Option<KnownServer>,
    /// The same of the last core that connected. A lookup alone proves nothing: the login page of
    /// a hotel network answers for every name.
    connected_to: Option<KnownServer>,
}

static SERVERS: std::sync::Mutex<Servers> = std::sync::Mutex::new(Servers {
    looked_up: None,
    connected_to: None,
});

fn servers() -> std::sync::MutexGuard<'static, Servers> {
    SERVERS.lock().unwrap_or_else(|e| e.into_inner())
}

impl Servers {
    fn note_connected(&mut self) {
        if self.looked_up.is_some() {
            self.connected_to.clone_from(&self.looked_up);
        }
    }

    /// The server a core last connected to, when `host` is its name.
    fn known(&self, host: &str) -> Option<KnownServer> {
        let same = |(name, _): &&KnownServer| name.eq_ignore_ascii_case(host);
        self.connected_to.as_ref().filter(same).cloned()
    }
}

/// The newest core has connected.
pub(crate) fn note_server_connected() {
    servers().note_connected();
}

/// A name that cannot be looked up now, and the address it had for the core that last connected.
pub(crate) type LostName = (String, Option<std::net::IpAddr>);

/// The names this profile dials.
fn dialled_names(content: &str) -> Vec<String> {
    let Ok(profile) = toml::from_str::<toml::Value>(content) else {
        return Vec::new();
    };
    let addresses = profile.get("endpoint").and_then(|e| e.get("addresses"));
    let mut names: Vec<String> = Vec::new();
    for entry in addresses
        .and_then(|a| a.as_array())
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str())
    {
        // The core marks an entry that is a relay this way.
        let host = host_from_addr(entry.strip_prefix('|').unwrap_or(entry))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let literal = host.trim_matches(|c| c == '[' || c == ']');
        if !literal.is_empty()
            && literal.parse::<std::net::IpAddr>().is_err()
            && !names.contains(&host)
        {
            names.push(host);
        }
    }
    names
}

/// Every name of this profile that cannot be looked up now. All are asked at once, so this takes no
/// longer than one lookup.
pub(crate) fn lost_names(config_path: &str) -> Vec<LostName> {
    let content = std::fs::read_to_string(config_path).unwrap_or_default();
    let lookups: Vec<_> = dialled_names(&content)
        .into_iter()
        .map(|name| {
            std::thread::spawn(move || {
                let found = resolve_host_bounded(&name, DEFAULT_ENDPOINT_PORT).is_some();
                (found, name)
            })
        })
        .collect();
    lookups
        .into_iter()
        .filter_map(|lookup| lookup.join().ok())
        .filter(|(found, _)| !found)
        .map(|(_, name)| {
            let address = servers().known(&name).map(|(_, ip)| ip);
            (name, address)
        })
        .collect()
}

/// Resolve `host:port` to a single address, giving up after `DIAL_RESOLVE_TIMEOUT`.
///
/// `to_socket_addrs` is blocking with no timeout of its own, so it runs on a detached thread and we
/// wait on a channel instead — a resolver that never answers leaks one short-lived thread rather
/// than freezing the connect. Prefers IPv4: the endpoint list is IPv4 in practice, and asking for a
/// route to an address family the machine cannot actually egress would pick the wrong interface.
fn resolve_host_bounded(host: &str, port: u16) -> Option<std::net::IpAddr> {
    use std::net::ToSocketAddrs;
    let (tx, rx) = std::sync::mpsc::channel();
    let target = format!("{host}:{port}");
    std::thread::spawn(move || {
        let resolved = target
            .to_socket_addrs()
            .ok()
            .map(|it| it.collect::<Vec<_>>());
        // The receiver may already have timed out and gone away — that is fine, drop the result.
        let _ = tx.send(resolved);
    });
    let addrs = rx.recv_timeout(DIAL_RESOLVE_TIMEOUT).ok()??;
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .map(|a| a.ip())
}

/// WR-04: the tri-state result of reading the `:port` suffix off an address. The old
/// `Option<u16>` conflated "no port present" (None → the 443 default is correct) with "a port
/// IS present but does not parse" (`:99999` out of u16 range, `:abc`) — both became None, so a
/// CORRUPT port silently probed 443 and showed a reachability result for the WRONG port with no
/// signal it was wrong. We now distinguish the three cases so a corrupt port reads honest
/// NoData «—» instead of a misleading green/red against 443.
enum PortParse {
    /// No `:port` suffix at all — the caller's 443 default applies.
    Absent,
    /// A `:port` suffix is present but unparseable / out of u16 range — caller → NoData.
    Invalid,
    /// A valid port.
    Port(u16),
}

/// Parse the `:port` suffix out of an `"ip:port"` / `"host:port"` / bracketed-IPv6
/// `"[::1]:port"` address into the tri-state `PortParse` (WR-04).
fn parse_port_from_addr(addr: &str) -> PortParse {
    // Bracketed IPv6 literal: the port (if any) follows the closing `]`.
    if let Some(close) = addr.rfind(']') {
        return match addr[close + 1..].strip_prefix(':') {
            // A `:` suffix is present → it MUST parse, else it is Invalid (not the default).
            Some(p) => p.parse::<u16>().map_or(PortParse::Invalid, PortParse::Port),
            None => PortParse::Absent,
        };
    }
    // host:port — split on the LAST colon. A bare IPv6 with no brackets (many colons)
    // has no unambiguous port, so only treat the tail as a port when there is exactly
    // one colon (an IPv4/hostname address).
    if addr.matches(':').count() == 1 {
        return match addr.rsplit(':').next() {
            // The colon is present, so an unparseable tail is Invalid, not Absent.
            Some(p) => p.parse::<u16>().map_or(PortParse::Invalid, PortParse::Port),
            None => PortParse::Absent,
        };
    }
    // No single-colon `:port` form (bare host, or a bracketless IPv6) → no port present.
    PortParse::Absent
}

/// Extract the host part of an `"ip:port"` / `"[ipv6]:port"` address (the value used when
/// the config has no named `hostname`).
///
/// `pub(crate)` so the card summary path (`manifest.rs::derive_display_host`, 16-07) can SHARE
/// this exact host-derivation instead of copying it. Both the ping reader
/// (`read_endpoint_host_port`) and the card display value must extract the address host the same
/// way — a second copy would drift (the 16-UAT round-3 5a root_cause explicitly requires reuse).
pub(crate) fn host_from_addr(addr: &str) -> Option<String> {
    // Bracketed IPv6 literal: keep the brackets — `TcpStream::connect` accepts `[::1]`.
    if let Some(close) = addr.rfind(']') {
        return Some(addr[..=close].to_string());
    }
    if addr.matches(':').count() == 1 {
        return addr.rsplit_once(':').map(|(h, _)| h.to_string());
    }
    // Bare IPv6 or plain host without a port — use as-is.
    Some(addr.to_string())
}

// ─── DIAG-01: per-probe telemetry ───
//
// WHY this exists. The tri-state verdict (`Ok{ms}` / `Unreachable` / `NoData`) is exactly what
// the card pill needs and useless for diagnosing the intermittent-degradation report:
// a refused port, a dropped SYN, a DNS miss and a handshake that merely ran PAST the budget all
// collapse into the one word «Недоступен». When every card goes red at once while the browser
// still loads pages, the verdict alone cannot say whether the servers went away or whether a
// slow network simply pushed the TCP handshake past `timeout_ms`. Those two have opposite fixes,
// so guessing between them is worthless — measure first, diagnose second.
//
// Every probe therefore also yields a `ProbeSample`: how long it actually took and WHY it ended.
// Samples never reach the UI; `ping_config_endpoint` writes one line per measurement to
// `activity.log`, so a degradation window can be read back as numbers. D-29/D-13 hold: the line
// carries host:port and timings only — never `.toml` content, never the password — and the
// activity-log writer masks addresses on the way out.

/// Why a single TCP probe ended, at a finer grain than the tri-state verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeOutcome {
    /// The TCP handshake completed inside the budget.
    Connected,
    /// The native helper confirmed that a physical connection failed.
    Failed(String),
    /// The protected native measurement is unavailable; never guess from a local SYN-ACK.
    Unavailable,
}

/// One probe's measurement. `elapsed_ms` is wall time for THIS probe alone, not the sweep.
#[derive(Debug, Clone)]
struct ProbeSample {
    outcome: ProbeOutcome,
    elapsed_ms: u64,
}

impl ProbeSample {
    /// Compact one-token rendering: `ok/71`, `no-data/3001`, `ConnectFailed/2`. Kept terse because a sweep writes one of these per card.
    fn render(&self) -> String {
        match &self.outcome {
            ProbeOutcome::Connected => format!("ok/{}", self.elapsed_ms),
            ProbeOutcome::Failed(kind) => format!("{}/{}", kind, self.elapsed_ms),
            ProbeOutcome::Unavailable => format!("no-data/{}", self.elapsed_ms),
        }
    }
}

// ─── The probe ───────────────────────────────────────────────────────────────

/// The bounded TCP-connect probe, factored out of the command so tests can drive it with
/// a `(host, port)` directly. Always returns within `timeout_ms` — `tokio::time::timeout`
/// caps the connect; a refused/reset connect resolves immediately as `Unreachable`. Raw
/// TCP only: no redirect-following, no protocol handshake.
async fn sample_measurement(
    measurement: impl std::future::Future<Output = PingResult>,
    timeout_ms: u64,
) -> (PingResult, ProbeSample) {
    let start = std::time::Instant::now();
    let outcome = tokio::time::timeout(Duration::from_millis(timeout_ms), measurement).await;
    let elapsed_ms = start.elapsed().as_millis() as u64;

    match outcome {
        Ok(PingResult::Ok { ms }) => (
            PingResult::Ok { ms },
            ProbeSample {
                outcome: ProbeOutcome::Connected,
                elapsed_ms,
            },
        ),
        // A completed native socket measurement confirmed a connection failure.
        Ok(PingResult::Unreachable) => (
            PingResult::Unreachable,
            ProbeSample {
                outcome: ProbeOutcome::Failed("ConnectFailed".into()),
                elapsed_ms,
            },
        ),
        Ok(PingResult::NoData) => (
            PingResult::NoData,
            ProbeSample {
                outcome: ProbeOutcome::Unavailable,
                elapsed_ms,
            },
        ),
        // A helper/startup/capability/DNS deadline does not prove a dead server.
        Err(_) => (
            PingResult::NoData,
            ProbeSample {
                outcome: ProbeOutcome::Unavailable,
                elapsed_ms,
            },
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeProbeReply {
    version: u8,
    status: String,
    ms: Option<u64>,
    reason: Option<String>,
}

fn parse_native_probe_reply(output: &[u8], timeout_ms: u64) -> PingResult {
    if output.len() > 4096 {
        return PingResult::NoData;
    }
    let Ok(reply) = serde_json::from_slice::<NativeProbeReply>(output) else {
        return PingResult::NoData;
    };
    if reply.version != 1 {
        return PingResult::NoData;
    }
    match reply.status.as_str() {
        "ok" if reply.reason.is_none() => match reply.ms {
            Some(ms) if ms <= timeout_ms => PingResult::Ok { ms },
            _ => PingResult::NoData,
        },
        "unreachable" if reply.ms.is_none() => PingResult::Unreachable,
        _ => PingResult::NoData,
    }
}

fn native_probe_help_supported(exit: Option<i32>, stdout: &[u8]) -> bool {
    matches!(exit, Some(0 | 1))
        && std::str::from_utf8(stdout).is_ok_and(|text| {
            text.split_whitespace()
                .any(|word| word == "--endpoint-probe-version")
                && text
                    .split_whitespace()
                    .any(|word| word == "--probe-endpoint")
        })
}

fn native_probe_binary() -> Option<std::path::PathBuf> {
    #[cfg(test)]
    if let Some(path) = std::env::var_os("TT_TEST_ENDPOINT_PROBE_BINARY") {
        return Some(path.into());
    }
    std::env::current_exe().ok().map(|exe| {
        exe.with_file_name(if cfg!(windows) {
            "trusttunnel_client.exe"
        } else {
            "trusttunnel_client"
        })
    })
}

trait ProbeExecutor: Send + Sync {
    fn run(
        &self,
        args: &[&str],
    ) -> impl std::future::Future<Output = Option<std::process::Output>> + Send;
}

struct NativeProbeExecutor(std::path::PathBuf);

impl ProbeExecutor for NativeProbeExecutor {
    async fn run(&self, args: &[&str]) -> Option<std::process::Output> {
        let mut command = tokio::process::Command::new(&self.0);
        command.args(args).kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(crate::sidecar::CREATE_NO_WINDOW);
        command.output().await.ok()
    }
}

/// Numeric RTT comes only from a socket pinned to physical egress in the SAME
/// core executable permitted by the active Kill Switch. No GUI TCP fallback:
/// TUN early acknowledgement can finish that connect before a remote SYN exists.
async fn native_tcp_measurement(
    executor: &impl ProbeExecutor,
    host: &str,
    port: u16,
    timeout_ms: u64,
) -> PingResult {
    let started = std::time::Instant::now();
    if port == 0 {
        return PingResult::NoData;
    }
    if validate_ping_host(host).is_err() || !native_probe_supported(executor).await {
        return PingResult::NoData;
    }
    let remaining = timeout_ms.saturating_sub(started.elapsed().as_millis() as u64);
    native_tcp_probe(executor, host, port, remaining).await
}

async fn native_probe_supported(executor: &impl ProbeExecutor) -> bool {
    // Old cores may start a default config when given an unknown flag. Only the
    // standard --help is safe before capability advertisement has been verified.
    let Some(help) = executor.run(&["--help"]).await else {
        return false;
    };
    if !native_probe_help_supported(help.status.code(), &help.stdout) {
        return false;
    }
    let Some(version) = executor.run(&["--endpoint-probe-version"]).await else {
        return false;
    };
    version.status.success() && (version.stdout == b"1\n" || version.stdout == b"1\r\n")
}

/// Call it only for a valid host and a core that supports the probe.
async fn native_tcp_probe(
    executor: &impl ProbeExecutor,
    host: &str,
    port: u16,
    timeout_ms: u64,
) -> PingResult {
    let started = std::time::Instant::now();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let Ok(addresses) = tokio::net::lookup_host((host, port)).await else {
        return PingResult::NoData;
    };
    let mut addresses: Vec<_> = addresses.collect();
    addresses.sort_by_key(|address| !address.is_ipv4());
    addresses.dedup();
    let mut verdict = PingResult::NoData;
    for address in addresses.into_iter().take(8) {
        let address = address.to_string();
        // Leave time for process startup/exit inside the outer deadline. This is
        // a timeout allowance only; measured RTT is never adjusted or clamped.
        let remaining = timeout_ms.saturating_sub(started.elapsed().as_millis() as u64);
        let native_budget = remaining.saturating_sub(100).min(10000);
        if native_budget == 0 {
            return PingResult::NoData;
        }
        let budget = native_budget.to_string();
        let Some(output) = executor
            .run(&["--probe-endpoint", &address, "--probe-timeout-ms", &budget])
            .await
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        match parse_native_probe_reply(&output.stdout, native_budget) {
            ok @ PingResult::Ok { .. } => return ok,
            PingResult::Unreachable => verdict = PingResult::Unreachable,
            PingResult::NoData => {}
        }
    }
    verdict
}

async fn probe_tcp_sampled_with_executor(
    executor: &impl ProbeExecutor,
    host: &str,
    port: u16,
    timeout_ms: u64,
) -> (PingResult, ProbeSample) {
    if timeout_ms == 0 {
        return (
            PingResult::NoData,
            ProbeSample {
                outcome: ProbeOutcome::Unavailable,
                elapsed_ms: 0,
            },
        );
    }
    sample_measurement(
        native_tcp_measurement(executor, host, port, timeout_ms),
        timeout_ms,
    )
    .await
}

/// How long a server may take to answer. The silent server of a dead session delays the switch to
/// another one by no more than this.
const SERVER_ANSWER_TIMEOUT_MS: u64 = 3000;

/// How much earlier each question ends, so that its verdict still arrives in time on a busy computer.
const SERVER_VERDICT_MARGIN_MS: u64 = 400;

/// How many times a server is asked, one question this long after another. A filter on the way
/// may leave a connection without an answer for good, whatever is repeated on it, and let the next
/// one pass, so every question goes over a connection of its own.
const SERVER_QUESTIONS: u32 = 4;
const SERVER_QUESTION_GAP: Duration = Duration::from_millis(500);

/// A question with less time than this says nothing by its silence: starting the core program can
/// eat the time on a busy computer.
const SERVER_FAIR_TIME_MS: u64 = 900;

/// Ask the server of a dead session directly, past the tunnel, whether it still answers.
pub(crate) async fn ask_lost_server(config_path: &str) -> PingResult {
    let endpoint = std::fs::read_to_string(config_path)
        .map_err(|_| String::new())
        .and_then(|content| read_endpoint_host_port(&content));
    let Ok((host, port)) = endpoint else {
        return PingResult::NoData;
    };
    let known = servers().known(&host);
    let host = known.map_or(host, |(_, ip)| ip.to_string());
    ask_endpoint(&host, port).await
}

/// Ask a server past the tunnel whether it answers on `port`, and how fast.
pub(crate) async fn ask_endpoint(host: &str, port: u16) -> PingResult {
    match native_probe_binary() {
        Some(binary) => ask_server(&NativeProbeExecutor(binary), host, port).await,
        None => PingResult::NoData,
    }
}

async fn ask_server(executor: &impl ProbeExecutor, host: &str, port: u16) -> PingResult {
    if port == 0 || validate_ping_host(host).is_err() {
        return PingResult::NoData;
    }
    let started = std::time::Instant::now();
    let questions = async {
        if !native_probe_supported(executor).await {
            return PingResult::NoData;
        }
        first_answer(SERVER_QUESTION_GAP, || async {
            let budget = (SERVER_ANSWER_TIMEOUT_MS - SERVER_VERDICT_MARGIN_MS)
                .saturating_sub(started.elapsed().as_millis() as u64);
            fair_answer(native_tcp_probe(executor, host, port, budget).await, budget)
        })
        .await
    };
    sample_measurement(questions, SERVER_ANSWER_TIMEOUT_MS)
        .await
        .0
}

/// What the answer to a question that had `budget_ms` says about the server.
fn fair_answer(answer: PingResult, budget_ms: u64) -> PingResult {
    match answer {
        PingResult::Unreachable if budget_ms < SERVER_FAIR_TIME_MS => PingResult::NoData,
        answer => answer,
    }
}

/// Ask `SERVER_QUESTIONS` times, `gap` apart, and take the first answer. With none, a server
/// that stayed silent counts more than a question that could not be put.
async fn first_answer<F, Q>(gap: Duration, ask: F) -> PingResult
where
    F: Fn() -> Q,
    Q: std::future::Future<Output = PingResult>,
{
    use futures_util::stream::{FuturesUnordered, StreamExt};
    let ask = &ask;
    let mut questions: FuturesUnordered<_> = (0..SERVER_QUESTIONS)
        .map(|n| async move {
            tokio::time::sleep(gap * n).await;
            ask().await
        })
        .collect();
    let mut verdict = PingResult::NoData;
    while let Some(answer) = questions.next().await {
        match answer {
            PingResult::Ok { .. } => return answer,
            PingResult::Unreachable => verdict = PingResult::Unreachable,
            PingResult::NoData => {}
        }
    }
    verdict
}

// ─── D-04: truthful steady-state measurement (discard-first warm-up + min-of-2) ──────────

/// D-04 (17-02): how many REAL (post-warm-up) samples the steady-state measurement takes.
/// The recommendation (17-RESEARCH §Open-Q1) is «discard-first warm-up + min-of-2»: one
/// throwaway connect to warm the OS DNS/TCP state, then the MIN of two real probes. Two is
/// the cheapest count that survives a single unlucky sample (a stray GC/scheduler blip on
/// one of the two reals is discarded by the min); a higher N buys little and costs a connect.
const STEADY_STATE_REAL_SAMPLES: usize = 2;

/// D-04 (17-02): pick the honest steady-state ms from a batch of per-probe samples where the
/// FIRST entry is a cold / idle-inflated warm-up read.
///
/// Root cause (verified 17-RESEARCH §D-04): each native probe opens a fresh physical TCP socket
/// every call with no pool. The first connect after idle pays cold OS DNS resolution + a cold
/// TCP handshake, so a warm ~70 ms endpoint reads ~210 ms on the first «Обновить пинг». That
/// cold-inflated number then poisons BOTH the displayed pill AND — critically — the frozen
/// pre-connect band the auto-switch engine reads (PA-2), so an honest low endpoint could be
/// judged "too slow" off one cold sample.
///
/// The fix is a MEASUREMENT strategy, not a connection pool (rejected — the sidecar owns the
/// real connection; a pooled probe socket adds lifecycle complexity and still can't measure
/// tunnel RTT): DISCARD the cold first sample, then report the MIN of the remaining REAL
/// samples (min, not mean — a single stray slow real sample must not inflate the truth).
///
/// Contract (pinned by the 17-01 RED test):
///   - `[cold, a, b]`   → `Some(min(a, b))`   (never the cold first, never the non-min real)
///   - `[cold, only]`   → `Some(only)`        (one real sample after the warm-up)
///   - `[cold]` / `[]`  → `None`              (no real sample → honest «—»/no-data, NEVER a
///     cold-inflated number surfaced as truth)
///
/// Pure + total (no I/O), so it is unit-testable without the network.
fn steady_state_ms(samples: &[u64]) -> Option<u64> {
    // The first sample is the warm-up throwaway; the honest value is the min of the rest.
    samples.get(1..).and_then(|real| real.iter().copied().min())
}

/// D-04 (17-02): the truthful per-endpoint measurement the card pill + the frozen pre-connect
/// band (PA-2) both consume. Does ONE throwaway `probe_tcp` to warm the OS DNS/TCP state
/// (result discarded, never banded), then takes `STEADY_STATE_REAL_SAMPLES` real probes and
/// returns the MIN via `steady_state_ms`.
///
/// Non-`Ok` handling:
///   - if the FIRST real probe reads `Unreachable`/`NoData`, there is no number to show → return it
///     verbatim (a refused/filtered endpoint stays `Unreachable`, an unusable one stays `NoData`).
///   - a later one that is lost takes nothing away: the endpoint has answered, and the min of the
///     samples that came back is reported.
///
/// TIMEOUT BUDGET (F8, 17-review): `timeout_ms` is the OVERALL budget, NOT a per-probe cap. The
/// warm-up runs FIRST and its result is inspected: if it is non-`Ok` (the endpoint refused /
/// filtered / timed out), we return it IMMEDIATELY without running the two real probes. An
/// endpoint whose warm-up connect times out will not answer the reals either, so running them
/// would only burn another 2× `timeout_ms` for the same verdict — that is the regression F8
/// caught: a SYN-dropping / probe-hostile (D-02-class) endpoint made the AWAITED pre-connect
/// probe paths (App.tsx manual-connect slow path, useAutoConnect launch, usePerConfigPing sweep)
/// stall connect ~3× the timeout instead of ~1×. Early-returning on a non-Ok warm-up bounds a
/// probe-hostile server to ~1× `timeout_ms` while a REACHABLE server's warm-up succeeds fast,
/// leaving budget for the two reals — so the discard-first + min-of-2 honesty (D-04) is fully
/// preserved for exactly the endpoints that can answer.
///
/// The warm-up connect adds ~1 extra connect of latency per card per MANUAL refresh for a
/// reachable endpoint — acceptable because the refresh is manual (the «Обновить пинг» button),
/// never an interval (17-RESEARCH §Open-Q1). SSRF invariant unchanged: `host`/`port` are still
/// read Rust-side by the caller (`ping_config_endpoint` → `read_endpoint_host_port` +
/// `validate_ping_host`); this fn never takes a frontend-supplied host. The native helper
/// never starts a VPN session.
async fn probe_tcp_steady_state_sampled(
    host: &str,
    port: u16,
    timeout_ms: u64,
) -> (PingResult, Vec<ProbeSample>) {
    let Some(binary) = native_probe_binary() else {
        return (
            PingResult::NoData,
            vec![ProbeSample {
                outcome: ProbeOutcome::Unavailable,
                elapsed_ms: 0,
            }],
        );
    };
    probe_tcp_steady_state_with_executor(&NativeProbeExecutor(binary), host, port, timeout_ms).await
}

async fn probe_tcp_steady_state_with_executor(
    executor: &impl ProbeExecutor,
    host: &str,
    port: u16,
    timeout_ms: u64,
) -> (PingResult, Vec<ProbeSample>) {
    let started = std::time::Instant::now();
    // Warm-up: warms OS DNS + the TCP path so the cold-first inflation does not ride into the
    // reported number. On a REACHABLE endpoint its numeric result is deliberately discarded (never
    // banded — D-04). On a NON-reachable endpoint (Unreachable/NoData) we return that verdict
    // straight away: the reals would only re-confirm it at another 2× the timeout (F8 budget fix).
    // DIAG-01: samples accumulate across the warm-up and both reals so the log line shows the
    // WHOLE shape of a measurement — including the F8 early-return, where a single entry proves
    // the reals were skipped rather than silently failing.
    let mut samples: Vec<ProbeSample> = Vec::with_capacity(STEADY_STATE_REAL_SAMPLES + 1);

    let (warm_verdict, warm_sample) =
        probe_tcp_sampled_with_executor(executor, host, port, timeout_ms).await;
    samples.push(warm_sample);
    match warm_verdict {
        PingResult::Ok { .. } => {} // warmed — fall through to the real samples (result discarded)
        not_reachable => return (not_reachable, samples),
    }

    // Real samples. Without one there is nothing to show, so the first failure is the verdict; a
    // failure after a good sample only ends the sampling.
    let mut real_ms: Vec<u64> = Vec::with_capacity(STEADY_STATE_REAL_SAMPLES);
    for _ in 0..STEADY_STATE_REAL_SAMPLES {
        let remaining = timeout_ms.saturating_sub(started.elapsed().as_millis() as u64);
        let (verdict, sample) =
            probe_tcp_sampled_with_executor(executor, host, port, remaining).await;
        samples.push(sample);
        match verdict {
            PingResult::Ok { ms } => real_ms.push(ms),
            other if real_ms.is_empty() => return (other, samples),
            _ => break,
        }
    }

    // The honest steady-state is the min of the good samples (the warm-up is prefixed
    // so `steady_state_ms` discards it consistently with the pure-fn contract the RED test pins).
    let mut with_warmup = Vec::with_capacity(real_ms.len() + 1);
    with_warmup.push(0); // placeholder for the discarded warm-up slot
    with_warmup.extend_from_slice(&real_ms);
    let verdict = match steady_state_ms(&with_warmup) {
        Some(ms) => PingResult::Ok { ms },
        // Structurally unreachable (real_ms is non-empty when we reach here), but map to NoData
        // rather than panic — the tri-state's honest «—» for "no measurement".
        None => PingResult::NoData,
    };
    (verdict, samples)
}

/// Phase 13 (13-08): the endpoint address as a DISPLAY string `"host:port"` from a config's TOML
/// CONTENT — the value the CONNECT notification plate shows in its address row. The host is the one the
/// card of the server shows (`manifest::derive_display_host`): the domain when the server has one, its
/// IP address otherwise. It may differ from the host the ping dials, which is `addresses[0]` first.
/// `None` when the endpoint is missing / unparseable / has a metachar host. D-29: reads ONLY host +
/// port — NEVER the password.
fn endpoint_address_from_content(content: &str) -> Option<String> {
    let (dialed, port) = read_endpoint_host_port(content).ok()?;
    let v: toml::Value = toml::from_str(content).ok()?;
    let hostname = v.get("endpoint")?.get("hostname").and_then(|h| h.as_str());
    let host =
        crate::commands::manifest::derive_display_host(hostname.unwrap_or_default(), Some(&dialed));
    // Whitelist-validate the host before displaying it (defense-in-depth; a corrupt config fails
    // closed rather than surfacing a metachar host on the plate).
    validate_ping_host(&host).ok()?;
    Some(format!("{host}:{port}"))
}

/// Phase 13 (13-08): the endpoint address `"host:port"` for a config PATH — the plate address row.
/// Path-validates to the data dir (defense-in-depth, like the ping command), reads the `.toml`, then
/// delegates to the pure `endpoint_address_from_content`. `None` on an invalid/unreadable path or a
/// config with no usable endpoint (the plate then omits the address row). D-29: never the password.
pub fn endpoint_address_for_config(config_path: &str) -> Option<String> {
    validate_app_path(config_path).ok()?;
    let content = std::fs::read_to_string(config_path).ok()?;
    endpoint_address_from_content(&content)
}

/// The first half of the `PING-DIAG` line: which server was measured, without naming it.
fn ping_diag_message(server: Option<&str>, port: u16) -> String {
    format!("server={} port={port}", server.unwrap_or("unlisted"))
}

/// Ping a config's endpoint for reachability (D-16). Reads host:port Rust-side from the
/// config's own `.toml` (path-validated to the data dir, host whitelist-validated, port
/// range-checked), then does a bounded TCP connect. Returns a numeric-ms / unreachable /
/// no-data `PingResult`. Independent of the VPN tunnel — touches no VPN-core state.
#[tauri::command]
pub async fn ping_config_endpoint(
    config_path: String,
    timeout_ms: u64,
) -> Result<PingResult, String> {
    // T-11-06: the path must be a real config inside the portable data dir — never an
    // arbitrary frontend-supplied file or host.
    validate_app_path(&config_path)?;
    let content =
        std::fs::read_to_string(&config_path).map_err(|e| format!("Failed to read config: {e}"))?;

    // host:port come from the config's own [endpoint] — not from frontend input.
    let (host, port) = match read_endpoint_host_port(&content) {
        Ok(hp) => hp,
        // A config with no usable endpoint reads honest no-data «—» (never red), rather
        // than surfacing a hard error to the card.
        Err(_) => return Ok(PingResult::NoData),
    };

    // Defense-in-depth: whitelist-validate the host before the connect (T-11-06). A corrupt
    // config with a metachar host fails closed rather than reaching the network stack.
    validate_ping_host(&host)?;
    // port is already a u16 from parsing — range is structurally bounded; 0 is not a
    // connectable port, so treat it as no-data.
    if port == 0 {
        return Ok(PingResult::NoData);
    }

    // D-04 (17-02): the truthful steady-state measurement (discard-first warm-up + min-of-2) so
    // the first «Обновить пинг» after idle is not cold-inflated. The same honest number feeds both
    // the displayed card pill and the frozen pre-connect band the cards fall back to while the
    // tunnel is up (PA-2) — one measurement, so the pill and the frozen band can never disagree.
    let (verdict, samples) = probe_tcp_steady_state_sampled(&host, port, timeout_ms).await;

    // DIAG-01: record the measurement's SHAPE, not just its verdict. Without this line an
    // «Недоступен» sweep is indistinguishable from a slow-network sweep, and the
    // intermittent-degradation report cannot be diagnosed at all — only guessed at. The server is
    // named by its reference in the drop journal (D-29): the wizard calls the file of a profile
    // after the VPN login, and the host may be a domain, which no mask of the writer hides.
    let server = crate::drop_journal::reference_of_profile(&config_path);
    let rendered: Vec<String> = samples.iter().map(ProbeSample::render).collect();
    let verdict_token = match &verdict {
        PingResult::Ok { ms } => format!("ok/{ms}"),
        PingResult::Unreachable => "unreachable".to_string(),
        PingResult::NoData => "no-data".to_string(),
    };
    let _ = crate::commands::activity_log::write_activity_log(
        "PING-DIAG".to_string(),
        ping_diag_message(server.as_deref(), port),
        Some(format!(
            "metric=physical-tcp-rtt budget={timeout_ms}ms verdict={verdict_token} probes=[{}]",
            rendered.join(" ")
        )),
    );

    Ok(verdict)
}

// ─── Tunnel-latency probe (F23) — REMOVED (F11, 17-review) ───────────────────
//
// `probe_tunnel_latency` (F23), its `TUNNEL_REFERENCE_HOSTS` table and the `best_reference_rtt`
// helper were DELETED here, and NOTHING should reintroduce them.
//
// The reason is a property of this process, not of any one caller: a latency probe started from the
// app cannot be made to travel through the tunnel. The prebuilt C++ core owns routing and the
// killswitch and exposes no in-tunnel RTT, so depending on the user's split-tunnel mode a probe to a
// reference host either rides the tunnel or goes straight out to the internet — and the app cannot
// tell which. F26 caught exactly that: connected, the probe read 14 ms while the server's DIRECT
// pre-connect RTT was ~69 ms. A through-tunnel path is bounded BELOW by the client→server leg, so
// 14 < 69 is proof the probe bypassed the tunnel. There is no honest live tunnel number to show, so
// the app shows the frozen pre-connect band instead (`useConfigPingSource`).
//
// The command had ZERO frontend callers yet stayed registered in lib.rs, so any webview
// `invoke("probe_tunnel_latency")` could still fire outbound TCP probes to hardcoded hosts. F11
// completes the dead-contract sweep the PA-4 scope missed, mirroring the earlier `check_vpn_status`
// removal. (Plan 28-09: this note used to add that a frontend test asserted the auto-switch tick
// never invoked the probe. That engine and its test suite are deleted — failover is decided in Rust
// on a real loss of the tunnel — so the clause was dropped rather than left citing absent evidence.)

// ═══════════════════════════════════════════════════════════════
//   Tests
// ═══════════════════════════════════════════════════════════════

#[cfg(test)]
mod probe_test_support {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };

    pub(super) struct FakeExecutor {
        pub calls: Mutex<Vec<Vec<String>>>,
        pub help: &'static str,
        pub delay: Duration,
        pub peer_response: bool,
        replies: Vec<PingResult>,
        next: AtomicUsize,
    }

    impl FakeExecutor {
        pub fn new(replies: Vec<PingResult>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                help: "--endpoint-probe-version --probe-endpoint",
                delay: Duration::ZERO,
                peer_response: false,
                replies,
                next: AtomicUsize::new(0),
            }
        }
    }

    fn output(code: i32, stdout: Vec<u8>) -> std::process::Output {
        #[cfg(windows)]
        let status = {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code as u32)
        };
        #[cfg(not(windows))]
        let status = {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code << 8)
        };
        std::process::Output {
            status,
            stdout,
            stderr: Vec::new(),
        }
    }

    impl ProbeExecutor for FakeExecutor {
        async fn run(&self, args: &[&str]) -> Option<std::process::Output> {
            self.calls
                .lock()
                .unwrap()
                .push(args.iter().map(|arg| arg.to_string()).collect());
            match args[0] {
                "--help" => Some(output(1, self.help.as_bytes().to_vec())),
                "--endpoint-probe-version" => Some(output(0, b"1\n".to_vec())),
                "--probe-endpoint" if self.peer_response => {
                    use tokio::io::AsyncReadExt;
                    // Model an immediately accepted local connection whose actual
                    // peer measurement arrives later, as with synthetic TUN ACKs.
                    let mut stream = tokio::net::TcpStream::connect(args[1]).await.ok()?;
                    let mut bytes = Vec::new();
                    stream.read_to_end(&mut bytes).await.ok()?;
                    Some(output(0, bytes))
                }
                "--probe-endpoint" => {
                    tokio::time::sleep(self.delay).await;
                    let index = self.next.fetch_add(1, Ordering::SeqCst);
                    let reply = self.replies.get(index).or(self.replies.last())?;
                    let mut value = serde_json::to_value(reply).unwrap();
                    value["version"] = 1.into();
                    Some(output(0, serde_json::to_vec(&value).unwrap()))
                }
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spy: the file name of a profile carries the VPN login, so the line names the server only by
    /// the reference the journal of drops uses.
    #[test]
    fn the_diag_line_names_neither_the_profile_nor_the_host() {
        assert_eq!(ping_diag_message(None, 443), "server=unlisted port=443");
        assert_eq!(
            ping_diag_message(Some("s1a2"), 8443),
            "server=s1a2 port=8443"
        );
        let source: String = include_str!("ping.rs")
            .split("mod tests {")
            .next()
            .expect("the production half")
            .split_whitespace()
            .collect();
        assert!(source.contains("letserver=crate::drop_journal::reference_of_profile("));
        assert!(source.contains("ping_diag_message(server.as_deref(),port)"));
    }
    use std::io::Write as _;
    use std::path::Path;

    /// A minimal config `.toml` with a given endpoint host + address (carrying a port).
    /// Includes a password so a future leak test would catch it; the ping path never
    /// reads it (D-29).
    fn sample_config(hostname: &str, address: &str) -> String {
        format!(
            "# TrustTunnel Client Configuration\n\
             loglevel = \"info\"\n\n\
             [endpoint]\n\
             hostname = \"{hostname}\"\n\
             addresses = [\"{address}\"]\n\
             username = \"swift-fox\"\n\
             password = \"SUPER-SECRET-XYZ\"\n\n\
             [listener.tun]\n\
             mtu_size = 1280\n"
        )
    }

    fn write_toml(dir: &Path, file: &str, content: &str) -> std::path::PathBuf {
        let p = dir.join(file);
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        p
    }

    fn tempdir() -> std::path::PathBuf {
        let base = std::env::temp_dir();
        let unique = format!(
            "tt_ping_test_{}_{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        );
        let dir = base.join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn protected_native_reply_returns_its_measured_ms() {
        let executor = probe_test_support::FakeExecutor::new(vec![PingResult::Ok { ms: 67 }]);
        let (result, _) = probe_tcp_sampled_with_executor(&executor, "127.0.0.1", 443, 2000).await;
        assert_eq!(result, PingResult::Ok { ms: 67 });
    }

    #[tokio::test]
    async fn native_connection_failure_is_unreachable() {
        let executor = probe_test_support::FakeExecutor::new(vec![PingResult::Unreachable]);
        let (result, _) = probe_tcp_sampled_with_executor(&executor, "127.0.0.1", 443, 1500).await;
        assert_eq!(result, PingResult::Unreachable);
    }

    #[tokio::test]
    async fn steady_state_early_returns_on_unreachable_warmup() {
        let executor = probe_test_support::FakeExecutor::new(vec![PingResult::Unreachable]);
        let (result, samples) =
            probe_tcp_steady_state_with_executor(&executor, "127.0.0.1", 443, 1500).await;
        assert_eq!(result, PingResult::Unreachable);
        assert_eq!(samples.len(), 1);
        assert_eq!(
            executor
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|args| args[0] == "--probe-endpoint")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn steady_state_measures_reachable_endpoint() {
        let executor = probe_test_support::FakeExecutor::new(vec![
            PingResult::Ok { ms: 190 },
            PingResult::Ok { ms: 70 },
            PingResult::Ok { ms: 65 },
        ]);
        let (result, samples) =
            probe_tcp_steady_state_with_executor(&executor, "127.0.0.1", 443, 2000).await;
        assert_eq!(result, PingResult::Ok { ms: 65 });
        assert_eq!(samples.len(), 3);
    }

    #[tokio::test]
    async fn a_sample_lost_after_a_good_one_does_not_hide_it() {
        for lost in [PingResult::NoData, PingResult::Unreachable] {
            let executor = probe_test_support::FakeExecutor::new(vec![
                PingResult::Ok { ms: 149 },
                PingResult::Ok { ms: 155 },
                lost,
            ]);
            let (result, samples) =
                probe_tcp_steady_state_with_executor(&executor, "127.0.0.1", 443, 2000).await;
            assert_eq!(result, PingResult::Ok { ms: 155 });
            assert_eq!(samples.len(), 3);
        }
        // The warm-up alone is no measurement.
        let executor = probe_test_support::FakeExecutor::new(vec![
            PingResult::Ok { ms: 149 },
            PingResult::Unreachable,
        ]);
        let (result, _) =
            probe_tcp_steady_state_with_executor(&executor, "127.0.0.1", 443, 2000).await;
        assert_eq!(result, PingResult::Unreachable);
    }

    /// Truth: a config with a shell-metachar host is rejected by the validator before any
    /// network access (T-11-06 SSRF/abuse guard). The host is read Rust-side; a corrupt
    /// one fails closed.
    #[test]
    fn ping_rejects_bad_host() {
        // Validate the host extracted from a config — a metachar host must be rejected.
        // 16-12 PING-IP: the dial host now comes from addresses[0], so put the metachar
        // there (no valid address) to exercise the verbatim-read + reject path.
        let content =
            "[endpoint]\nhostname = \"evil;rm -rf /\"\nusername = \"u\"\npassword = \"p\"\n";
        let (host, _port) = read_endpoint_host_port(content).unwrap();
        assert_eq!(
            host, "evil;rm -rf /",
            "host is read verbatim from the config"
        );
        assert!(
            validate_ping_host(&host).is_err(),
            "a shell-metachar host must be rejected by the whitelist validator"
        );
        // A clean host passes.
        assert!(validate_ping_host("de1.example.com").is_ok());
        assert!(validate_ping_host("203.0.113.10").is_ok());
    }

    /// 16-12 gap PING-IP: the ping target is the DIAL IP from addresses[0], NOT the fake
    /// .local SNI hostname. A self-hosted server carries hostname="trusttunnel.local" (which
    /// does not resolve) over addresses[0]="203.0.113.141:443"; probing the .local name read
    /// a false «Недоступен». The reader must now return the real reachable IP + port.
    #[test]
    fn read_endpoint_host_port_prefers_address_ip_over_fake_sni() {
        let content = sample_config("trusttunnel.local", "203.0.113.141:443");
        let (host, port) = read_endpoint_host_port(&content).unwrap();
        assert_eq!(
            host, "203.0.113.141",
            "ping must target the real dial IP, not the .local SNI"
        );
        assert_eq!(port, 443);

        // A domain config: hostname == addresses host, so the target is unchanged.
        let domain = sample_config("de1.example.com", "de1.example.com:8443");
        let (dhost, dport) = read_endpoint_host_port(&domain).unwrap();
        assert_eq!(dhost, "de1.example.com");
        assert_eq!(dport, 8443);
    }

    /// The egress guard is useless without a destination, so `config_dial_ip` must yield one for a
    /// DOMAIN endpoint, not only a literal IP.
    ///
    /// Regression guard for a shipped defect: the first version returned `None` for any hostname on
    /// the assumption that real configs dial a bare IP. They do not — every config on the
    /// machine carries a domain in `addresses[0]` — so the guard computed no destination and was
    /// silently inert on exactly the machines it exists to rescue (`server unknown -> no override`
    /// in the field log). `localhost` keeps this offline-safe and deterministic.
    #[test]
    fn config_dial_ip_resolves_a_domain_endpoint_not_just_a_literal_ip() {
        let tmp = std::env::temp_dir().join(format!("tt_dial_ip_{}.toml", std::process::id()));

        // Literal IP in addresses[0] — used verbatim.
        std::fs::write(&tmp, sample_config("sni.example.com", "203.0.113.141:443")).unwrap();
        assert_eq!(
            config_dial_ip(&tmp.to_string_lossy()),
            Some("203.0.113.141".parse().unwrap()),
            "a literal dial IP must be taken as-is",
        );

        // Domain in addresses[0] — must RESOLVE, not fall through to None.
        std::fs::write(&tmp, sample_config("localhost", "localhost:443")).unwrap();
        let resolved = config_dial_ip(&tmp.to_string_lossy());
        assert!(
            resolved.is_some(),
            "a domain endpoint must resolve to an address — otherwise the egress guard never runs",
        );
        assert!(
            resolved.unwrap().is_loopback(),
            "localhost must resolve to loopback"
        );

        let _ = std::fs::remove_file(&tmp);
    }

    /// A lost session's server is asked, and held, by the address a core has connected to.
    #[test]
    fn a_server_is_known_by_the_address_a_core_connected_to() {
        let server = |name: &str, ip: &str| Some((name.to_string(), ip.parse().unwrap()));
        let vpn = || server("vpn.example.com", "203.0.113.7");
        let mut servers = Servers {
            looked_up: vpn(),
            connected_to: None,
        };
        assert_eq!(servers.known("vpn.example.com"), None, "only looked up");
        servers.note_connected();
        assert_eq!(servers.known("VPN.example.com"), vpn());
        assert_eq!(servers.known("cdn.example.com"), None);
        assert_eq!(servers.known("203.0.113.9"), None);

        // The network at a hotel answers for the name, and the attempt fails.
        servers.looked_up = server("vpn.example.com", "192.0.2.1");
        assert_eq!(servers.known("vpn.example.com"), vpn());
        // A server that its profile gives by the address connects: nothing to learn from it.
        servers.looked_up = None;
        servers.note_connected();
        assert_eq!(servers.known("vpn.example.com"), vpn());
    }

    #[tokio::test]
    async fn a_lost_server_is_asked_again_when_the_first_question_gets_no_answer() {
        let gap = Duration::from_millis(5);
        // The first question hangs for good, the third is the first to pass.
        let asked = std::sync::atomic::AtomicU64::new(0);
        let asked = &asked;
        let answer = first_answer(gap, || async move {
            let ms = asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if ms < 2 {
                std::future::pending::<()>().await;
            }
            PingResult::Ok { ms }
        });
        assert_eq!(answer.await, PingResult::Ok { ms: 2 });

        // The last question still has time for an answer from the other side of the world.
        assert!(
            SERVER_QUESTION_GAP * (SERVER_QUESTIONS - 1) + Duration::from_secs(1)
                <= Duration::from_millis(SERVER_ANSWER_TIMEOUT_MS - SERVER_VERDICT_MARGIN_MS)
        );
    }

    #[tokio::test]
    async fn a_silent_lost_server_is_told_apart_from_one_that_could_not_be_asked() {
        // One question that could not be put does not hide the silence of the others, and the core
        // is asked what it can do only once.
        let executor = probe_test_support::FakeExecutor::new(vec![
            PingResult::Unreachable,
            PingResult::NoData,
        ]);
        assert_eq!(
            ask_server(&executor, "127.0.0.1", 443).await,
            PingResult::Unreachable
        );
        let calls = executor.calls.lock().unwrap().clone();
        let count = |flag: &str| calls.iter().filter(|args| args[0] == flag).count();
        assert_eq!(count("--help"), 1);
        assert_eq!(count("--probe-endpoint"), SERVER_QUESTIONS as usize);

        let mut old_core = probe_test_support::FakeExecutor::new(vec![]);
        old_core.help = "--help --version";
        assert_eq!(
            ask_server(&old_core, "127.0.0.1", 443).await,
            PingResult::NoData
        );
        assert_eq!(old_core.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn the_silence_of_a_question_without_time_says_nothing_about_the_server() {
        let short = SERVER_FAIR_TIME_MS - 1;
        let silent = PingResult::Unreachable;
        assert_eq!(fair_answer(silent.clone(), short), PingResult::NoData);
        assert_eq!(fair_answer(silent.clone(), SERVER_FAIR_TIME_MS), silent);
        let answered = PingResult::Ok { ms: 60 };
        assert_eq!(fair_answer(answered.clone(), short), answered);
    }

    #[tokio::test]
    async fn an_unreadable_profile_gives_no_answer_for_its_server() {
        assert_eq!(
            ask_lost_server("Z:/no-such-folder/none.toml").await,
            PingResult::NoData
        );
    }

    /// An unresolvable host must degrade to "no destination" (and therefore no override) rather than
    /// hanging the connect. The bounded resolve is what keeps this fast.
    #[test]
    fn config_dial_ip_gives_up_on_an_unresolvable_host() {
        let tmp = std::env::temp_dir().join(format!("tt_dial_ip_bad_{}.toml", std::process::id()));
        std::fs::write(
            &tmp,
            sample_config("x", "this-host-does-not-exist.invalid:443"),
        )
        .unwrap();
        let started = std::time::Instant::now();
        assert_eq!(config_dial_ip(&tmp.to_string_lossy()), None);
        assert!(
            started.elapsed() < DIAL_RESOLVE_TIMEOUT + std::time::Duration::from_secs(3),
            "resolution must be bounded so a dead resolver cannot stall the connect",
        );
        let _ = std::fs::remove_file(&tmp);
    }

    /// The core gives up over one name that nobody can look up, wherever it stands in the list.
    #[test]
    fn every_name_that_cannot_be_looked_up_is_found() {
        let tmp = std::env::temp_dir().join(format!("tt_lost_{}.toml", std::process::id()));
        std::fs::write(
            &tmp,
            "[endpoint]\nhostname = \"sni.invalid\"\naddresses = [\"203.0.113.9:443\", \
             \"[2001:db8::1]:443\", \"localhost:443\", \"First.invalid:443\", \"second.invalid\", \
             \"first.invalid:8443\", \"|203.0.113.5:443\", \"|relay.invalid:443\"]\n",
        )
        .unwrap();
        let started = std::time::Instant::now();
        assert_eq!(
            lost_names(&tmp.to_string_lossy()),
            [
                ("first.invalid".to_string(), None),
                ("second.invalid".to_string(), None),
                ("relay.invalid".to_string(), None)
            ]
        );
        assert!(started.elapsed() < DIAL_RESOLVE_TIMEOUT + std::time::Duration::from_secs(3));
        let _ = std::fs::remove_file(&tmp);
    }

    /// The host:port extraction reads the dial IP from the first address entry + its port
    /// (16-12 PING-IP: addresses[0] host wins over the SNI hostname); the password is never
    /// touched.
    #[test]
    fn read_endpoint_host_port_prefers_address_ip_and_address_port() {
        let content = sample_config("de1.example.com", "203.0.113.10:8443");
        let (host, port) = read_endpoint_host_port(&content).unwrap();
        assert_eq!(
            host, "203.0.113.10",
            "the dial IP from addresses[0] is the probe target"
        );
        assert_eq!(port, 8443);
    }

    /// With no named hostname, the host falls back to the IP of the first address; with no
    /// port suffix the default 443 is used.
    #[test]
    fn read_endpoint_host_port_falls_back_to_address_ip_and_default_port() {
        let content =
            "[endpoint]\naddresses = [\"203.0.113.10\"]\nusername = \"u\"\npassword = \"p\"\n";
        let (host, port) = read_endpoint_host_port(content).unwrap();
        assert_eq!(host, "203.0.113.10");
        assert_eq!(port, DEFAULT_ENDPOINT_PORT);
    }

    /// WR-04: a PRESENT-but-invalid port must NOT silently fall back to 443. An out-of-range
    /// `:99999` and a non-numeric `:abc` both make read_endpoint_host_port return an error (the
    /// command maps that to NoData «—»), so the card never shows a reachability result against
    /// the wrong port.
    #[test]
    fn read_endpoint_host_port_rejects_invalid_present_port() {
        for bad in ["203.0.113.10:99999", "203.0.113.10:abc", "de.example:0x1f"] {
            let content = format!(
                "[endpoint]\naddresses = [\"{bad}\"]\nusername = \"u\"\npassword = \"p\"\n"
            );
            assert!(
                read_endpoint_host_port(&content).is_err(),
                "an invalid present port ({bad}) must error, not default to 443"
            );
        }
    }

    /// WR-04 (complement): an ABSENT port still defaults to 443 (the connect convention) — only
    /// a present-but-corrupt port errors.
    #[test]
    fn read_endpoint_host_port_absent_port_keeps_default() {
        let content =
            "[endpoint]\naddresses = [\"203.0.113.10\"]\nusername = \"u\"\npassword = \"p\"\n";
        let (_host, port) = read_endpoint_host_port(content).unwrap();
        assert_eq!(port, DEFAULT_ENDPOINT_PORT);
    }

    /// A config with a usable host but the file is read end-to-end via
    /// ping_config_endpoint's internal path-reading proves the command takes a config_path
    /// (not a raw host):
    /// the fixture .toml is read and its endpoint parsed.
    #[test]
    fn config_path_drives_the_target_not_a_raw_host() {
        let tmp = tempdir();
        let cfg = write_toml(
            &tmp,
            "TrustTunnel_swift-fox.toml",
            &sample_config("de1.example.com", "203.0.113.10:443"),
        );
        let content = std::fs::read_to_string(&cfg).unwrap();
        let (host, port) = read_endpoint_host_port(&content).unwrap();
        // 16-12 PING-IP: the dial IP from addresses[0] is the probe target.
        assert_eq!(host, "203.0.113.10");
        assert_eq!(port, 443);
        // D-29: the parsed host/port never carry the password.
        assert!(!host.contains("SECRET"));
        cleanup(&tmp);
    }

    /// Phase 13 (13-08): the plate address helper formats `"host:port"` from a config's content: the
    /// domain when the server has one, else its IP address, + the address port. It NEVER carries the
    /// password (D-29). This is the exact display string the CONNECT plate shows in its address row.
    #[test]
    fn endpoint_address_from_content_formats_host_port_and_never_the_password() {
        // The profiles the app makes dial an IP address and name the domain beside it.
        let content = sample_config("de-fra.example.com", "203.0.113.42:8443");
        let addr = endpoint_address_from_content(&content).expect("a usable endpoint → an address");
        assert_eq!(addr, "de-fra.example.com:8443");
        // A server without a domain: the placeholder and a repeated IP address are no name.
        for hostname in ["trusttunnel.local", "203.0.113.42", ""] {
            assert_eq!(
                endpoint_address_from_content(&sample_config(hostname, "203.0.113.42:8443"))
                    .as_deref(),
                Some("203.0.113.42:8443"),
                "{hostname}"
            );
        }
        // An IPv6 address keeps the brackets that part it from the port.
        assert_eq!(
            endpoint_address_from_content(&sample_config("trusttunnel.local", "[2001:db8::1]:443"))
                .as_deref(),
            Some("[2001:db8::1]:443")
        );
        // The domain stands in the address.
        assert_eq!(
            endpoint_address_from_content(&sample_config("de1.example.com", "de1.example.com:443"))
                .as_deref(),
            Some("de1.example.com:443")
        );
        // D-29: the address must never carry the fixture password.
        assert!(
            !addr.contains("SUPER-SECRET-XYZ"),
            "the plate address must never carry the config password (D-29)"
        );

        // No named hostname → falls back to the bare IP; no port suffix → the 443 default.
        let content_ip =
            "[endpoint]\naddresses = [\"203.0.113.42\"]\nusername = \"u\"\npassword = \"p\"\n";
        assert_eq!(
            endpoint_address_from_content(content_ip).as_deref(),
            Some("203.0.113.42:443"),
        );

        // A metachar host fails closed (None) rather than surfacing on the plate. 16-12
        // PING-IP: the dial host is addresses[0], so a metachar in the address (no valid
        // dial host) is what must fail closed.
        let content_bad =
            "[endpoint]\nhostname = \"evil;rm -rf /\"\nusername = \"u\"\npassword = \"p\"\n";
        assert!(endpoint_address_from_content(content_bad).is_none());

        // A config with no [endpoint] at all → None (the plate omits the address row).
        assert!(endpoint_address_from_content("loglevel = \"info\"\n").is_none());
    }

    /// D-29 spy (canonical): prove — not by static grep, but by EXERCISING the ping path —
    /// that the config password NEVER rides along into the ping target. Unlike the SSH/deploy
    /// path, this module has NO log sink of its own (no `emit_log`/`eprintln!`/`println!` —
    /// see the module doc): the ONLY thing the ping derives from the config is the connect
    /// target `(host, port)`. So the faithful D-29 guard here is a regression guard that the
    /// derived target carries no credential. The fixture config carries a real, distinctive
    /// password (`SUPER-SECRET-XYZ`); we drive `read_endpoint_host_port` (the sole consumer of
    /// config content on the ping path) and assert the secret reaches neither the host nor the
    /// stringified port — and that `read_endpoint_host_port` never even names the `password`
    /// field. If a future refactor ever folds the password into the target (or adds a log line
    /// that interpolates config content), this test fails loudly.
    #[test]
    fn ping_target_never_carries_the_config_password() {
        const SECRET: &str = "SUPER-SECRET-XYZ";

        // The fixture config embeds the password right next to the endpoint fields — exactly
        // the on-disk shape the ping path reads (sample_config writes `password = "SUPER-SECRET-XYZ"`).
        let content = sample_config("de1.example.com", "203.0.113.10:8443");
        assert!(
            content.contains(SECRET),
            "fixture must actually contain the secret, else the guard is vacuous"
        );

        // Exercise the ONE config-consuming step of the ping path.
        let (host, port) = read_endpoint_host_port(&content).unwrap();

        // The derived connect target is the endpoint dial IP (16-12 PING-IP) — and carries
        // NO credential.
        assert_eq!(host, "203.0.113.10");
        assert_eq!(port, 8443);
        assert!(
            !host.contains(SECRET) && !host.to_lowercase().contains("password"),
            "the ping host must never carry the config password (D-29): {host}"
        );
        // The port is a u16 derived purely from the address suffix — its rendering can never
        // contain the secret, but pin it so a future string-typed port can't regress.
        assert!(
            !port.to_string().contains(SECRET),
            "the ping port must never carry the config password (D-29)"
        );

        // Defense-in-depth: the host that actually reaches the validator (the last gate before
        // the raw TCP connect) is likewise secret-free.
        assert!(validate_ping_host(&host).is_ok());
        assert!(!host.contains(SECRET));
    }

    // F11 (17-review): the `best_reference_rtt_picks_fastest_ok_else_unreachable` test was
    // removed here alongside the `best_reference_rtt` helper + `probe_tunnel_latency` command it
    // was the only exerciser of (the through-tunnel probe is retired — see the F11 note above).
}

// ─── Phase 17 (17-02) — GREEN: the D-04 measurement pure fn ───────────────────────────────
//
// Was a 17-01 Wave-0 RED scaffold (gated behind `wave0_red`, referencing the not-yet-existing
// `steady_state_ms`); 17-02 defines `steady_state_ms` above and deletes the gate so this runs
// GREEN under the default `cargo test --lib`.
//
// D-04 contract (RESEARCH §Open-Q1 «discard-first warm-up + min-of-2»): given a batch of
// per-probe samples where the FIRST is a cold/idle-inflated warm-up read, the reported
// steady-state value is the MIN of the REAL (post-warm-up) samples — NEVER the cold first.
// This is the honest number that must feed PA-2's frozen band (D-04 + PA-2 = one thread).
#[cfg(test)]
mod wave0_d04_measurement {
    use super::*;

    /// RED (GREEN by 17-02): `steady_state_ms(samples)` discards the cold first sample and
    /// returns the MIN of the remaining real probes. Given `[cold=210, a=70, b=85]` the
    /// reported value is `70` (never the cold 210, never the non-min 85).
    #[test]
    fn steady_state_discards_cold_first_and_takes_min_of_the_rest() {
        // The cold first read (210) is a warm-up throwaway; the honest steady-state is the
        // min of the two real probes (70).
        assert_eq!(steady_state_ms(&[210, 70, 85]), Some(70));
        // Order-independent: the min of the real samples wins regardless of position.
        assert_eq!(steady_state_ms(&[300, 90, 40, 55]), Some(40));
        // A single real sample after the warm-up throwaway → that sample.
        assert_eq!(steady_state_ms(&[500, 120]), Some(120));
        // Only the cold warm-up, no real sample → no honest measurement (None → «—»/no-data,
        // never a cold-inflated number surfaced as truth).
        assert_eq!(steady_state_ms(&[210]), None);
        assert_eq!(steady_state_ms(&[]), None);
    }
}

// ───────────────────────────────────────────────────────────────────────────────────────────
// DIAG-01 tests. These pin the INSTRUMENT, not the verdict: the point of the instrument is
// that two failures which look identical on the card must look different in the log. A test
// that only re-checked the tri-state would prove nothing new — that is the "delivery vs
// effect" trap this codebase has been burned by before.
// ───────────────────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod diag01_tests {
    use super::*;

    #[test]
    fn native_protocol_rejects_missing_or_unbounded_measurements() {
        for invalid in [
            br#"{"version":1,"status":"ok"}"#.as_slice(),
            br#"{"version":1,"status":"ok","ms":3001}"#.as_slice(),
            br#"{"version":2,"status":"ok","ms":60}"#.as_slice(),
            br#"{"version":1,"status":"ok","ms":60,"password":"fixture"}"#.as_slice(),
            b"unexpected output".as_slice(),
        ] {
            assert_eq!(parse_native_probe_reply(invalid, 3000), PingResult::NoData);
        }
        assert_eq!(
            parse_native_probe_reply(br#"{"version":1,"status":"ok","ms":67}"#, 3000),
            PingResult::Ok { ms: 67 }
        );
    }

    #[tokio::test]
    async fn immediate_resolution_failure_is_no_data_without_a_socket_measurement() {
        let executor = probe_test_support::FakeExecutor::new(vec![]);
        let (verdict, sample) =
            probe_tcp_sampled_with_executor(&executor, "[::invalid]", 443, 1000).await;
        assert_eq!(verdict, PingResult::NoData);
        assert_eq!(sample.outcome, ProbeOutcome::Unavailable);
        assert!(executor
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|args| args[0] != "--probe-endpoint"));
    }

    #[tokio::test]
    async fn old_core_never_receives_an_unknown_probe_flag_or_tcp_fallback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut executor = probe_test_support::FakeExecutor::new(vec![]);
        executor.help = "--help --version --routing-policy-version";
        let (verdict, sample) = probe_tcp_sampled_with_executor(
            &executor,
            "127.0.0.1",
            listener.local_addr().unwrap().port(),
            1000,
        )
        .await;
        assert_eq!(verdict, PingResult::NoData);
        assert_eq!(sample.outcome, ProbeOutcome::Unavailable);
        assert_eq!(
            *executor.calls.lock().unwrap(),
            vec![vec!["--help".to_string()]]
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err(),
            "a raw GUI fallback would produce another false local ACK"
        );
    }

    #[tokio::test]
    async fn synthetic_fast_accept_cannot_replace_a_delayed_real_measurement() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            stream
                .write_all(br#"{"version":1,"status":"ok","ms":67}"#)
                .await
                .unwrap();
            // Close with a FIN and keep the socket until the reader is done. Dropping a Windows
            // socket right after the write can reset the connection, and the reader's
            // read_to_end then fails with ConnectionReset although every byte arrived.
            stream.shutdown().await.unwrap();
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest).await;
        });
        let mut executor = probe_test_support::FakeExecutor::new(vec![]);
        executor.peer_response = true;
        let (verdict, sample) =
            probe_tcp_sampled_with_executor(&executor, "127.0.0.1", port, 1000).await;
        server.await.unwrap();
        assert_eq!(verdict, PingResult::Ok { ms: 67 });
        assert!(
            sample.elapsed_ms >= 100,
            "must wait for the measurement, not use the immediate local connect"
        );
    }

    #[tokio::test]
    async fn warmup_and_reals_share_one_total_process_budget() {
        let mut executor = probe_test_support::FakeExecutor::new(vec![PingResult::Ok { ms: 20 }]);
        executor.delay = Duration::from_millis(250);
        let start = std::time::Instant::now();
        let (verdict, samples) =
            probe_tcp_steady_state_with_executor(&executor, "127.0.0.1", 443, 400).await;
        assert_eq!(verdict, PingResult::NoData);
        assert_eq!(samples.len(), 2);
        assert!(start.elapsed() < Duration::from_millis(550));
    }

    /// Truth: the log token distinguishes the three outcomes. If `timeout/3001` and
    /// `ConnectionRefused/2` rendered the same, the whole instrument would be pointless.
    #[test]
    fn render_distinguishes_the_three_outcomes() {
        let ok = ProbeSample {
            outcome: ProbeOutcome::Connected,
            elapsed_ms: 71,
        };
        let slow = ProbeSample {
            outcome: ProbeOutcome::Unavailable,
            elapsed_ms: 3001,
        };
        let refused = ProbeSample {
            outcome: ProbeOutcome::Failed("ConnectionRefused".to_string()),
            elapsed_ms: 2,
        };

        assert_eq!(ok.render(), "ok/71");
        assert_eq!(slow.render(), "no-data/3001");
        assert_eq!(refused.render(), "ConnectionRefused/2");

        // The three renderings must be mutually distinct — this is the entire diagnostic value.
        assert_ne!(slow.render(), refused.render());
    }

    #[tokio::test]
    async fn outcome_label_always_matches_the_elapsed_time() {
        for budget_ms in [200u64, 500, 4000] {
            let executor = probe_test_support::FakeExecutor::new(vec![PingResult::Unreachable]);
            let (verdict, sample) =
                probe_tcp_sampled_with_executor(&executor, "127.0.0.1", 443, budget_ms).await;
            assert_eq!(verdict, PingResult::Unreachable);
            assert_eq!(sample.outcome, ProbeOutcome::Failed("ConnectFailed".into()));
            assert!(sample.elapsed_ms < budget_ms);
        }
    }

    #[tokio::test]
    async fn expired_helper_budget_is_no_data_never_a_peer_refusal() {
        let mut executor = probe_test_support::FakeExecutor::new(vec![PingResult::Ok { ms: 70 }]);
        executor.delay = Duration::from_secs(1);
        let (verdict, sample) =
            probe_tcp_sampled_with_executor(&executor, "127.0.0.1", 443, 200).await;
        assert_eq!(verdict, PingResult::NoData);
        assert_eq!(sample.outcome, ProbeOutcome::Unavailable);
        assert!(sample.elapsed_ms >= 200);
    }

    #[tokio::test]
    async fn reachable_endpoint_records_warmup_plus_two_reals() {
        let executor = probe_test_support::FakeExecutor::new(vec![PingResult::Ok { ms: 64 }]);
        let (verdict, samples) =
            probe_tcp_steady_state_with_executor(&executor, "127.0.0.1", 443, 2000).await;
        assert_eq!(verdict, PingResult::Ok { ms: 64 });
        assert_eq!(samples.len(), STEADY_STATE_REAL_SAMPLES + 1);
        assert!(samples
            .iter()
            .all(|sample| sample.outcome == ProbeOutcome::Connected));
    }

    #[tokio::test]
    async fn unreachable_endpoint_records_exactly_one_probe() {
        let executor = probe_test_support::FakeExecutor::new(vec![PingResult::Unreachable]);
        let (verdict, samples) =
            probe_tcp_steady_state_with_executor(&executor, "127.0.0.1", 443, 1500).await;
        assert_eq!(verdict, PingResult::Unreachable);
        assert_eq!(samples.len(), 1);
    }
}

#[cfg(test)]
mod endpoint_hosts_tests {
    use super::*;

    #[test]
    fn hostname_and_address_hosts_are_both_listed_lowercased_without_the_port() {
        let text = "[endpoint]\nhostname = \"VPN.Example.com\"\naddresses = [\"203.0.113.5:443\"]\npassword = \"secret\"\n";
        assert_eq!(
            profile_endpoint_hosts(text),
            vec!["vpn.example.com".to_string(), "203.0.113.5".to_string()]
        );
    }

    #[test]
    fn every_address_counts_and_repeats_are_dropped() {
        let text = "[endpoint]\nhostname = \"a.example.com\"\naddresses = [\"a.example.com:443\", \"198.51.100.7:8443\", \"198.51.100.7\"]\n";
        assert_eq!(
            profile_endpoint_hosts(text),
            vec!["a.example.com".to_string(), "198.51.100.7".to_string()]
        );
    }

    #[test]
    fn bracketed_ipv6_loses_its_brackets_and_port() {
        let text = "[endpoint]\nhostname = \"\"\naddresses = [\"[2001:DB8::7]:443\"]\n";
        assert_eq!(
            profile_endpoint_hosts(text),
            vec!["2001:db8::7".to_string()]
        );
    }

    #[test]
    fn an_unreadable_profile_or_one_without_an_endpoint_has_no_hosts() {
        assert!(profile_endpoint_hosts("not toml [").is_empty());
        assert!(profile_endpoint_hosts("loglevel = \"info\"\n").is_empty());
        assert!(profile_endpoint_hosts("[endpoint]\nhostname = \"  \"\n").is_empty());
    }

    /// 40-25 (D-25, E-16): the five shapes of `[endpoint] addresses` a profile may carry once the
    /// wizard writes a second, IPv6 address. Documentation-range values only. Columns: shape name,
    /// hostname, addresses, `read_endpoint_host_port` host (brackets kept), `profile_endpoint_hosts`,
    /// dial IP (`None` = a name, resolved over the network, so not asserted here).
    #[allow(clippy::type_complexity)]
    const TWO_ADDRESS_SHAPES: &[(&str, &str, &[&str], &str, &[&str], Option<&str>)] = &[
        (
            "A [IPv4, IPv6]",
            "trusttunnel.local",
            &["203.0.113.10:443", "[2001:db8::10]:443"],
            "203.0.113.10",
            &["trusttunnel.local", "203.0.113.10", "2001:db8::10"],
            Some("203.0.113.10"),
        ),
        (
            "B [IPv6, IPv4]",
            "trusttunnel.local",
            &["[2001:db8::10]:443", "203.0.113.10:443"],
            "203.0.113.10",
            &["trusttunnel.local", "2001:db8::10", "203.0.113.10"],
            Some("203.0.113.10"),
        ),
        (
            "C [IPv6]",
            "trusttunnel.local",
            &["[2001:db8::10]:443"],
            "[2001:db8::10]",
            &["trusttunnel.local", "2001:db8::10"],
            Some("2001:db8::10"),
        ),
        (
            "D [name]",
            "vpn.example.com",
            &["vpn.example.com:443"],
            "vpn.example.com",
            &["vpn.example.com"],
            None,
        ),
        (
            "E [IPv4]",
            "trusttunnel.local",
            &["203.0.113.10:443"],
            "203.0.113.10",
            &["trusttunnel.local", "203.0.113.10"],
            Some("203.0.113.10"),
        ),
    ];

    /// A profile text for one shape. No password line: the readers under test never need it.
    fn shape_profile(hostname: &str, addresses: &[&str]) -> String {
        let list = addresses
            .iter()
            .map(|a| format!("\"{a}\""))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "[endpoint]
hostname = \"{hostname}\"
addresses = [{list}]
username = \"swift-fox\"
"
        )
    }

    /// The reachability reader takes the first IPv4 entry when the list has one, else the first
    /// entry: the host (brackets kept on an IPv6 literal) and the port from that same entry. A
    /// profile made outside the app may list IPv6 first; on a network without IPv6 the probe of that
    /// entry fails although the core connects over IPv4, so the card read «Недоступен».
    #[test]
    fn two_address_profiles_ping_their_ipv4_entry() {
        for (shape, hostname, addresses, host, _, _) in TWO_ADDRESS_SHAPES {
            assert_eq!(
                read_endpoint_host_port(&shape_profile(hostname, addresses)),
                Ok((host.to_string(), 443)),
                "ping target, shape {shape}"
            );
        }
    }

    /// Endpoint-host matching lists the hostname and every address host in file order, so a profile
    /// with two addresses still matches its saved SSH access and the live session on either one.
    #[test]
    fn two_address_profiles_list_every_host_in_file_order() {
        for (shape, hostname, addresses, _, hosts, _) in TWO_ADDRESS_SHAPES {
            let expected: Vec<String> = hosts.iter().map(|h| h.to_string()).collect();
            assert_eq!(
                profile_endpoint_hosts(&shape_profile(hostname, addresses)),
                expected,
                "endpoint hosts, shape {shape}"
            );
        }
    }

    /// The egress guard dials the same entry the probe reads: the IPv4 one when present, else the
    /// first (a bracketed IPv6 loses its brackets for the parse). A name is resolved over the network,
    /// so that shape is skipped (network-free).
    #[test]
    fn two_address_profiles_dial_the_ipv4_entry() {
        for (index, (shape, hostname, addresses, _, _, dial)) in
            TWO_ADDRESS_SHAPES.iter().enumerate()
        {
            let Some(dial) = dial else { continue };
            let tmp = std::env::temp_dir().join(format!(
                "tt_two_addr_dial_{}_{index}.toml",
                std::process::id()
            ));
            std::fs::write(&tmp, shape_profile(hostname, addresses)).unwrap();
            let ip = config_dial_ip(&tmp.to_string_lossy());
            let _ = std::fs::remove_file(&tmp);
            assert_eq!(
                ip,
                Some(dial.parse::<std::net::IpAddr>().unwrap()),
                "dial IP, shape {shape}"
            );
        }
    }

    /// The port comes from the chosen IPv4 entry, not from the IPv6 entry listed before it.
    #[test]
    fn ipv6_first_profile_pings_the_ipv4_entry_with_its_own_port() {
        let text = shape_profile(
            "relay.example.com",
            &["[2001:db8::10]:8443", "203.0.113.10:443"],
        );
        assert_eq!(
            read_endpoint_host_port(&text),
            Ok(("203.0.113.10".to_string(), 443))
        );
    }

    #[test]
    fn the_endpoint_reader_is_visible_to_the_crate() {
        let text = "[endpoint]\nhostname = \"h.example.com\"\naddresses = [\"203.0.113.5:8443\"]\n";
        assert_eq!(
            read_endpoint_host_port(text),
            Ok(("203.0.113.5".to_string(), 8443))
        );
    }
}
