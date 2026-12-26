//! D-02: the second signal of the busy-line rule. A failed probe on a line that still receives
//! data is ignored only while name resolution through the tunnel works; this module asks the tunnel
//! one DNS question and classifies the reply.
//!
//! The question is a raw UDP datagram sent to the DNS address of the app's own TrustTunnel adapter.
//! The core installs that address as the system DNS (the app always starts it with
//! `change_system_dns = true`), and its DNS handler answers there. Going to the adapter's address
//! directly skips the Windows resolver and its cache, and the name is unique (`tt<12 hex>`): the
//! core's DNS proxy keeps a response cache of its own, so a repeated name could be answered
//! without the upstream path ever being used.
//!
//! There is no fallback address. With split routing a public resolver may be reached over the
//! physical network and answer while the tunnel is dead, which would turn a dead line into a pass.
//! Without an adapter DNS address the check sends nothing and says `no-tunnel-dns`.
//!
//! Wire format: RFC 1035 section 4.1 (header, one question).

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

/// How long the monitor waits for the answer to the question.
pub(crate) const DNS_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Result class of one check. The words of `as_text` are the only thing that reaches the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DnsCheck {
    Answer,
    NxDomain,
    ServFail,
    Refused,
    OtherRcode,
    Mismatch,
    Timeout,
    SendError,
    NoTunnelDns,
}

impl DnsCheck {
    pub(crate) fn as_text(self) -> &'static str {
        match self {
            DnsCheck::Answer => "answer",
            DnsCheck::NxDomain => "nxdomain",
            DnsCheck::ServFail => "servfail",
            DnsCheck::Refused => "refused",
            DnsCheck::OtherRcode => "other-rcode",
            DnsCheck::Mismatch => "mismatch",
            DnsCheck::Timeout => "timeout",
            DnsCheck::SendError => "send-error",
            DnsCheck::NoTunnelDns => "no-tunnel-dns",
        }
    }
}

/// Builds a standard recursive A query for `name`.
pub(crate) fn build_query(id: u16, name: &str) -> Vec<u8> {
    let mut q = Vec::with_capacity(12 + name.len() + 6);
    q.extend_from_slice(&id.to_be_bytes());
    // Flags: standard query, recursion desired. QDCOUNT 1, every other count 0.
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        // A label is under 64 bytes by construction (`check_name`).
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    // QTYPE A, QCLASS IN.
    q.extend_from_slice(&[0, 1, 0, 1]);
    q
}

/// Classifies a datagram received as the answer to the query with `id`. The checks are bounds-safe:
/// anything shorter than a header, with another id or without the QR bit is a mismatch.
pub(crate) fn classify_reply(id: u16, reply: &[u8]) -> DnsCheck {
    if reply.len() < 12 || reply[..2] != id.to_be_bytes() || reply[2] & 0x80 == 0 {
        return DnsCheck::Mismatch;
    }
    match reply[3] & 0x0F {
        0 => DnsCheck::Answer,
        3 => DnsCheck::NxDomain,
        2 => DnsCheck::ServFail,
        5 => DnsCheck::Refused,
        _ => DnsCheck::OtherRcode,
    }
}

/// A resolver that answers, or says the name does not exist, proves the path works.
pub(crate) fn passes(check: DnsCheck) -> bool {
    matches!(check, DnsCheck::Answer | DnsCheck::NxDomain)
}

/// A name no cache can hold: `tt` + 12 random lowercase hex digits under `example.com`.
pub(crate) fn check_name<R: rand::Rng>(rng: &mut R) -> String {
    let bits: u64 = rng.gen::<u64>() & 0x0000_FFFF_FFFF_FFFF;
    format!("tt{bits:012x}.example.com")
}

/// The part of the adapter's friendly name that marks the app's own adapter (the same identity the
/// VPN commands use to find it).
const OWN_ADAPTER_IDENTITY: &str = "trusttunnel";

/// What the choice of the target needs to know about an adapter.
struct AdapterDns {
    name: String,
    up: bool,
    dns: Vec<IpAddr>,
}

/// The first IPv4 DNS server of any adapter whose friendly name holds `trusttunnel`, port 53.
/// Every such adapter is searched: a leftover one (hard-killed core, failover to another server) can
/// be listed before the live one and must not hide it, whether it lost its DNS (WR-01) or still has
/// it. So an adapter that is up goes first.
/// IPv4 only: the core's DNS handler listens on the adapter's IPv4 address (DD-05). `None` when
/// there is no such adapter or none lists an IPv4 DNS server; another adapter's DNS is never used.
fn pick_tunnel_dns(adapters: &[AdapterDns]) -> Option<SocketAddr> {
    let first = |up: bool| {
        adapters
            .iter()
            .filter(|a| a.up == up && a.name.to_lowercase().contains(OWN_ADAPTER_IDENTITY))
            .find_map(|a| a.dns.iter().find(|ip| ip.is_ipv4()))
    };
    first(true)
        .or_else(|| first(false))
        .map(|ip| SocketAddr::new(*ip, 53))
}

/// Reads the adapters from the system and picks the target; an error reading them is no target.
/// Blocking: the enumeration is a system call.
fn read_tunnel_dns_target() -> Option<SocketAddr> {
    let adapters = ipconfig::get_adapters().ok()?;
    let adapters: Vec<AdapterDns> = adapters
        .iter()
        .map(|a| AdapterDns {
            name: a.friendly_name().to_string(),
            up: a.oper_status() == ipconfig::OperStatus::IfOperStatusUp,
            dns: a.dns_servers().to_vec(),
        })
        .collect();
    pick_tunnel_dns(&adapters)
}

/// The enumeration runs on the blocking pool so it never holds an async worker of the monitor task
/// (IN-02). A join error (the blocking task panicked) is the same class as a read failure: no target.
async fn tunnel_dns_target() -> Option<SocketAddr> {
    tokio::task::spawn_blocking(read_tunnel_dns_target)
        .await
        .ok()
        .flatten()
}

/// Sends one unique A question to the adapter's DNS address and classifies what comes back. With no
/// adapter DNS address nothing is bound or sent and the answer is `NoTunnelDns`.
pub(crate) async fn check() -> DnsCheck {
    let Some(target) = tunnel_dns_target().await else {
        return DnsCheck::NoTunnelDns;
    };
    // The generator is dropped before the first await (ThreadRng is not Send).
    let (id, name) = {
        use rand::Rng;
        let mut rng = rand::thread_rng();
        (rng.gen::<u16>(), check_name(&mut rng))
    };
    let query = build_query(id, &name);
    let Ok(socket) = tokio::net::UdpSocket::bind("0.0.0.0:0").await else {
        return DnsCheck::SendError;
    };
    if socket.send_to(&query, target).await.is_err() {
        return DnsCheck::SendError;
    }
    let wait = async {
        // A reply can exceed 512 bytes with EDNS; Windows fails a receive into a smaller buffer.
        let mut buf = [0u8; 4096];
        loop {
            match socket.recv_from(&mut buf).await {
                Ok((len, from)) if from == target => return classify_reply(id, &buf[..len]),
                // A datagram from anywhere else is not the answer; keep waiting.
                Ok(_) => continue,
                Err(_) => return DnsCheck::SendError,
            }
        }
    };
    tokio::time::timeout(DNS_CHECK_TIMEOUT, wait)
        .await
        .unwrap_or(DnsCheck::Timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    fn reply(id: u16, flags_lo: u8) -> Vec<u8> {
        let mut r = id.to_be_bytes().to_vec();
        r.extend_from_slice(&[0x81, flags_lo, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        r
    }

    #[test]
    fn the_query_has_the_known_wire_bytes() {
        assert_eq!(
            build_query(0x1234, "a.b"),
            vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0, 1, b'a', 1, b'b', 0, 0, 1, 0, 1]
        );
    }

    #[test]
    fn a_check_query_is_44_bytes() {
        let mut rng = StdRng::seed_from_u64(7);
        assert_eq!(build_query(1, &check_name(&mut rng)).len(), 44);
    }

    #[test]
    fn every_rcode_has_its_class() {
        let id = 0xBEEF;
        assert_eq!(classify_reply(id, &reply(id, 0)), DnsCheck::Answer);
        assert_eq!(classify_reply(id, &reply(id, 3)), DnsCheck::NxDomain);
        assert_eq!(classify_reply(id, &reply(id, 2)), DnsCheck::ServFail);
        assert_eq!(classify_reply(id, &reply(id, 5)), DnsCheck::Refused);
        for rcode in [1u8, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15] {
            assert_eq!(
                classify_reply(id, &reply(id, rcode)),
                DnsCheck::OtherRcode,
                "rcode {rcode}"
            );
        }
        // The upper flag bits do not change the RCODE.
        assert_eq!(classify_reply(id, &reply(id, 0x80)), DnsCheck::Answer);
    }

    #[test]
    fn a_bad_datagram_is_a_mismatch() {
        let id = 0x0102;
        assert_eq!(classify_reply(id, &reply(0x0103, 0)), DnsCheck::Mismatch);
        let mut no_qr = reply(id, 0);
        no_qr[2] = 0x01;
        assert_eq!(classify_reply(id, &no_qr), DnsCheck::Mismatch);
        assert_eq!(classify_reply(id, &[]), DnsCheck::Mismatch);
        assert_eq!(classify_reply(id, &[1, 2, 3]), DnsCheck::Mismatch);
        assert_eq!(classify_reply(id, &reply(id, 0)[..11]), DnsCheck::Mismatch);
    }

    #[test]
    fn only_an_answer_or_nxdomain_passes() {
        assert!(passes(DnsCheck::Answer));
        assert!(passes(DnsCheck::NxDomain));
        for failed in [
            DnsCheck::ServFail,
            DnsCheck::Refused,
            DnsCheck::OtherRcode,
            DnsCheck::Mismatch,
            DnsCheck::Timeout,
            DnsCheck::SendError,
            DnsCheck::NoTunnelDns,
        ] {
            assert!(!passes(failed), "{failed:?}");
        }
    }

    #[test]
    fn a_hostile_datagram_never_panics() {
        let id = 0x4242;
        assert_eq!(classify_reply(id, &[1, 2, 3]), DnsCheck::Mismatch);
        assert_eq!(classify_reply(id, &[0x42]), DnsCheck::Mismatch);
        assert_eq!(classify_reply(id, &reply(0x4243, 0)), DnsCheck::Mismatch);
        // Every length up to the buffer of the receive loop.
        for len in 0..=4096usize {
            let junk = vec![0xFFu8; len];
            let _ = classify_reply(id, &junk);
        }
    }

    #[test]
    fn the_receive_loop_takes_a_reply_from_the_queried_address_only() {
        // Pinned on the source: a datagram from another address keeps the loop waiting.
        let source = include_str!("./tunnel_dns.rs").replace("\r\n", "\n");
        let body: String = source
            .split("pub(crate) async fn check()")
            .nth(1)
            .expect("check()")
            .split_whitespace()
            .collect();
        assert!(body.contains("Ok((len,from))iffrom==target=>"));
        assert!(body.contains("Ok(_)=>continue,"));
    }

    #[test]
    fn the_adapter_enumeration_runs_off_the_async_worker() {
        // IN-02: `ipconfig::get_adapters()` is a blocking system call; it must not run inline in
        // the async check on the monitor task. Pinned on the source.
        let source = include_str!("./tunnel_dns.rs").replace(
            "
", "
",
        );
        let body: String = source
            .split("async fn tunnel_dns_target()")
            .nth(1)
            .expect("the async target lookup exists")
            .split(
                "
}
",
            )
            .next()
            .expect("its body")
            .split_whitespace()
            .collect();
        assert!(body.contains("tokio::task::spawn_blocking("), "{body}");
        // A join error is the same class as a read failure: no target.
        assert!(body.contains(".await.ok().flatten()"), "{body}");
    }

    #[test]
    fn the_name_is_unique_and_shaped() {
        let mut rng = StdRng::seed_from_u64(1);
        let a = check_name(&mut rng);
        let b = check_name(&mut rng);
        assert_ne!(a, b);
        for name in [&a, &b] {
            let label = name.strip_suffix(".example.com").expect("suffix");
            let hex = label.strip_prefix("tt").expect("prefix");
            assert_eq!(hex.len(), 12);
            assert!(hex
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
        }
    }

    fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::from([a, b, c, d])
    }

    fn adapter(name: &str, up: bool, dns: Vec<IpAddr>) -> AdapterDns {
        AdapterDns {
            name: name.to_string(),
            up,
            dns,
        }
    }

    #[test]
    fn the_target_is_the_own_adapters_first_ipv4_dns() {
        let own = vec![adapter("TrustTunnel", true, vec![v4(192, 0, 2, 53)])];
        assert_eq!(
            pick_tunnel_dns(&own),
            Some(SocketAddr::new(v4(192, 0, 2, 53), 53))
        );
        let mixed = vec![adapter(
            "trusttunnel adapter",
            true,
            vec!["2001:db8::1".parse().unwrap(), v4(192, 0, 2, 54)],
        )];
        assert_eq!(
            pick_tunnel_dns(&mixed),
            Some(SocketAddr::new(v4(192, 0, 2, 54), 53))
        );
    }

    #[test]
    fn a_leftover_own_adapter_without_dns_does_not_hide_the_live_one() {
        // WR-01: a hard-killed core can leave an own adapter with no DNS listed before the live one.
        let two = vec![
            adapter("TrustTunnel", true, vec![]),
            adapter("TrustTunnel #2", true, vec![v4(192, 0, 2, 53)]),
        ];
        assert_eq!(
            pick_tunnel_dns(&two),
            Some(SocketAddr::new(v4(192, 0, 2, 53), 53))
        );
        // An own adapter with an IPv6-only DNS is skipped the same way, and a foreign adapter in
        // between is still never used.
        let mixed = vec![
            adapter("trusttunnel", true, vec!["2001:db8::1".parse().unwrap()]),
            adapter("Ethernet", true, vec![v4(192, 0, 2, 1)]),
            adapter("trusttunnel #3", true, vec![v4(192, 0, 2, 55)]),
        ];
        assert_eq!(
            pick_tunnel_dns(&mixed),
            Some(SocketAddr::new(v4(192, 0, 2, 55), 53))
        );
    }

    #[test]
    fn an_own_adapter_that_is_up_goes_before_a_leftover_one() {
        let target = |ip| Some(SocketAddr::new(ip, 53));
        let old = || adapter("TrustTunnel", false, vec![v4(192, 0, 2, 53)]);
        let live = adapter("TrustTunnel #2", true, vec![v4(192, 0, 2, 54)]);
        assert_eq!(
            pick_tunnel_dns(&[old(), live]),
            target(v4(192, 0, 2, 54)),
            "the leftover adapter still names its DNS"
        );
        // Better an adapter that does not look up than no question at all.
        assert_eq!(pick_tunnel_dns(&[old()]), target(v4(192, 0, 2, 53)));
    }

    #[test]
    fn without_an_own_ipv4_dns_there_is_no_target() {
        assert_eq!(
            pick_tunnel_dns(&[adapter("TrustTunnel", true, vec![])]),
            None
        );
        assert_eq!(
            pick_tunnel_dns(&[adapter(
                "TrustTunnel",
                true,
                vec!["2001:db8::1".parse().unwrap()]
            )]),
            None
        );
        // Another adapter's DNS is never used.
        assert_eq!(
            pick_tunnel_dns(&[adapter("Ethernet", true, vec![v4(192, 0, 2, 1)])]),
            None
        );
        assert_eq!(pick_tunnel_dns(&[]), None);
    }

    #[test]
    fn the_class_words_are_fixed() {
        let words: Vec<&str> = [
            DnsCheck::Answer,
            DnsCheck::NxDomain,
            DnsCheck::ServFail,
            DnsCheck::Refused,
            DnsCheck::OtherRcode,
            DnsCheck::Mismatch,
            DnsCheck::Timeout,
            DnsCheck::SendError,
            DnsCheck::NoTunnelDns,
        ]
        .iter()
        .map(|c| c.as_text())
        .collect();
        assert_eq!(
            words,
            [
                "answer",
                "nxdomain",
                "servfail",
                "refused",
                "other-rcode",
                "mismatch",
                "timeout",
                "send-error",
                "no-tunnel-dns"
            ]
        );
    }
}
