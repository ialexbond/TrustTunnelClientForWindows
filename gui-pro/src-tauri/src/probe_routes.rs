//! Which answers of the app's own probes came through the VPN.
//!
//! The probes ask a few well-known servers (`connectivity::DNS_FREE_PROBES`, `HOST_PROBES`). The
//! user's rules can send some of them past the VPN: the Russian «Напрямую» list holds the Yandex
//! one. Its answer comes first and proves nothing about the tunnel, so «Подключено» must not wait
//! for that one.
//!
//! The check is one-sided on purpose. It reads the entries that send something past the VPN and
//! skips the ones that bring a part of it back, so it needs no second copy of the core's matcher. A
//! server that is wrongly taken for a direct one is only not counted, and when the rules leave none
//! of the pinned ones inside the VPN, every answer counts as before.

use std::net::IpAddr;
use std::sync::{Arc, RwLock};

/// The entries of the routing policy that concern the probes, read when the policy is written.
#[derive(Debug, Default)]
pub(crate) struct DirectRules {
    /// Only what the rules name goes through the VPN, or the app itself goes past it.
    everything: bool,
    /// The probe hosts that a rule names.
    hosts: Vec<&'static str>,
    /// Every excluded address or range; a host that is not pinned is judged by who answered.
    nets: Vec<(IpAddr, u8)>,
    /// What the rules say about the name of the site that has the lists.
    list_site: ByName,
    /// The addresses and ranges the user typed as direct: they beat an exception for a name.
    typed_nets: Vec<(IpAddr, u8)>,
}

/// What the rules say about one host by its name alone.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ByName {
    /// Nothing. It goes through the VPN unless its address lies in a direct range.
    #[default]
    Silent,
    /// An exception (`!`) keeps it inside, unless the user typed its address as direct.
    Exception,
    /// Through the VPN, whatever its address is.
    Inside,
    /// Past the VPN.
    Direct,
}

/// The policy of the newest core. Nothing noted yet: nothing is direct.
static RULES: RwLock<Option<Arc<DirectRules>>> = RwLock::new(None);

/// Called when a core is about to start with these rules. Lists that are refreshed or edited later
/// are written to the same files, but the running core goes on with what it has read.
pub(crate) fn adopt(rules: DirectRules) {
    *RULES.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(rules));
}

fn lists_this_app(programs: &[String]) -> bool {
    let app = std::env::current_exe().ok();
    let name = app.as_deref().and_then(std::path::Path::file_name);
    name.is_some_and(|name| programs.iter().any(|p| name.eq_ignore_ascii_case(p.trim())))
}

pub(crate) fn current() -> Arc<DirectRules> {
    RULES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

impl DirectRules {
    /// `policy` comes from `routing_policy::build_policy`, `direct_programs` go past the VPN.
    pub(crate) fn of_policy(mode: &str, policy: &[String], direct_programs: &[String]) -> Self {
        let own = lists_this_app(direct_programs);
        let everything = mode == "selective" || own;
        let mut rules = Self::read(everything, policy, &crate::connectivity::probe_hosts());
        rules.list_site = if own {
            ByName::Direct
        } else {
            by_name(mode, policy, crate::geodata::IPLIST_HOST, 443)
        };
        rules.typed_nets = policy
            .iter()
            .filter_map(|entry| parse_net(entry.strip_prefix('+')?))
            .collect();
        rules
    }

    /// Would the app's own request to the site that has the lists go past the VPN? `addresses` are
    /// the ones its name resolves to.
    pub(crate) fn sends_list_site_direct(&self, addresses: &[IpAddr]) -> bool {
        let within = |nets: &[(IpAddr, u8)]| {
            addresses
                .iter()
                .any(|&a| nets.iter().any(|&(net, bits)| covers(net, bits, a)))
        };
        match self.list_site {
            ByName::Inside => false,
            ByName::Direct => true,
            ByName::Exception => within(&self.typed_nets),
            ByName::Silent => within(&self.nets),
        }
    }

    pub(crate) fn read(everything: bool, policy: &[String], hosts: &[(&'static str, u16)]) -> Self {
        if everything {
            return Self {
                everything,
                ..Self::default()
            };
        }
        let hosts: Vec<(&'static str, Vec<String>)> = hosts
            .iter()
            .map(|&(host, port)| (host, spellings(host, port)))
            .collect();
        let mut rules = Self::default();
        for entry in policy {
            // `!` and `^` give an entry back to the VPN, `+` is a direct entry the user typed.
            if entry.starts_with(['!', '^']) {
                continue;
            }
            let entry = entry.strip_prefix('+').unwrap_or(entry);
            if let Some(net) = parse_net(entry) {
                rules.nets.push(net);
                continue;
            }
            for (host, spellings) in &hosts {
                if spellings.iter().any(|s| s.eq_ignore_ascii_case(entry))
                    && !rules.hosts.contains(host)
                {
                    rules.hosts.push(host);
                }
            }
        }
        rules
    }

    /// Does an answer of `host`, or of the server at `address`, come past the VPN?
    pub(crate) fn sends_direct(&self, host: &str, address: Option<IpAddr>) -> bool {
        self.everything
            || self.hosts.contains(&host)
            || address.is_some_and(|a| self.nets.iter().any(|&(net, bits)| covers(net, bits, a)))
    }
}

/// The core (`core/src/domain_filter.cpp`) asks what the user typed first (`+` off the usual route,
/// `^` the usual route), then the exceptions (`!`), then the plain entries. The usual route is the
/// VPN, except in the mode for chosen sites. Two typed entries that both match are read as direct:
/// the core weighs their length, and here only the safe side matters.
fn by_name(mode: &str, policy: &[String], host: &str, port: u16) -> ByName {
    let spellings = spellings(host, port);
    let named = |mark: Option<char>| {
        policy.iter().any(|entry| {
            let name = match mark {
                Some(mark) => entry.strip_prefix(mark),
                None => Some(entry.as_str()).filter(|e| !e.starts_with(['!', '+', '^'])),
            };
            name.is_some_and(|name| spellings.iter().any(|s| s.eq_ignore_ascii_case(name)))
        })
    };
    let (off_route, on_route) = (named(Some('+')), named(Some('^')));
    let (exception, plain) = (named(Some('!')), named(None));
    if mode == "selective" {
        let chosen = off_route || (plain && !exception);
        return if chosen && !on_route {
            ByName::Inside
        } else {
            ByName::Direct
        };
    }
    if off_route {
        ByName::Direct
    } else if on_route {
        ByName::Inside
    } else if exception {
        ByName::Exception
    } else if plain {
        ByName::Direct
    } else {
        ByName::Silent
    }
}

/// Every way an entry can name `host`, in the terms of the core's matcher
/// (`core/src/domain_filter.cpp`): the name and its `www.` twin, `*.` before each parent, and
/// everything on its port.
fn spellings(host: &str, port: u16) -> Vec<String> {
    let base = host.strip_prefix("www.").unwrap_or(host);
    let mut out = vec![base.to_string(), format!("www.{base}"), format!("*:{port}")];
    let mut parent = host;
    while let Some((_, rest)) = parent.split_once('.') {
        out.push(format!("*.{rest}"));
        parent = rest;
    }
    out
}

/// `address`, `address:port` or `address/bits`. A port is not looked at: the whole address then
/// counts as direct.
fn parse_net(entry: &str) -> Option<(IpAddr, u8)> {
    // Almost every entry of a country list is a name or a range, so the cheap look comes first.
    if !entry.starts_with(|c: char| c.is_ascii_hexdigit() || c == ':' || c == '[') {
        return None;
    }
    if let Some((address, bits)) = entry.split_once('/') {
        return Some((address.parse().ok()?, bits.parse().ok()?));
    }
    let address: IpAddr = entry
        .parse()
        .or_else(|_| entry.parse().map(|a: std::net::SocketAddr| a.ip()))
        .ok()?;
    Some((address, if address.is_ipv4() { 32 } else { 128 }))
}

fn covers(net: IpAddr, bits: u8, address: IpAddr) -> bool {
    let same = |net: u128, address: u128, width: u32| {
        let rest = width.saturating_sub(u32::from(bits));
        net.checked_shr(rest).unwrap_or(0) == address.checked_shr(rest).unwrap_or(0)
    };
    match (net, address.to_canonical()) {
        (IpAddr::V4(net), IpAddr::V4(address)) => {
            same(net.to_bits().into(), address.to_bits().into(), 32)
        }
        (IpAddr::V6(net), IpAddr::V6(address)) => same(net.to_bits(), address.to_bits(), 128),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain_scope::core_matcher::core_match_domain;

    const HOSTS: [(&str, u16); 3] = [
        ("dns.example.net", 443),
        ("www.example.com", 80),
        ("cp.example.org", 443),
    ];

    fn read(policy: &[&str]) -> DirectRules {
        let policy: Vec<String> = policy.iter().map(|e| e.to_string()).collect();
        DirectRules::read(false, &policy, &HOSTS)
    }

    fn ip(text: &str) -> Option<IpAddr> {
        Some(text.parse().expect("an address"))
    }

    #[test]
    fn without_rules_every_answer_comes_through_the_vpn() {
        let rules = DirectRules::default();
        assert!(!rules.sends_direct("dns.example.net", ip("192.0.2.1")));
        assert!(!read(&[]).sends_direct("dns.example.net", None));
    }

    #[test]
    fn a_range_of_a_country_list_makes_its_servers_direct() {
        let rules = read(&["198.51.100.0/25", "2001:db8:1::/48", "203.0.113.7"]);
        for direct in ["198.51.100.8", "2001:db8:1::53", "203.0.113.7"] {
            assert!(
                rules.sends_direct("dns.example.net", ip(direct)),
                "{direct}"
            );
        }
        for inside in ["198.51.100.200", "2001:db8:2::53", "203.0.113.8"] {
            assert!(
                !rules.sends_direct("dns.example.net", ip(inside)),
                "{inside}"
            );
        }
        // An address that arrives in the IPv6 form of an IPv4 socket is the same address.
        assert!(rules.sends_direct("dns.example.net", ip("::ffff:198.51.100.8")));
        // The edges of a range: one address, and everything.
        assert!(!read(&["192.0.2.1/32"]).sends_direct("x", ip("192.0.2.2")));
        assert!(read(&["0.0.0.0/0"]).sends_direct("x", ip("192.0.2.2")));
        assert!(read(&["::/0"]).sends_direct("x", ip("2001:db8::1")));
        assert!(!read(&["0.0.0.0/0"]).sends_direct("x", ip("2001:db8::1")));
    }

    /// The names are read as the core reads them.
    #[test]
    fn a_name_counts_exactly_when_the_core_matches_it() {
        for entry in [
            "dns.example.net",
            "DNS.Example.Net",
            "www.dns.example.net",
            "*.example.net",
            "*.net",
            "*.dns.example.net",
            "example.net",
            "net",
            "example.com",
            "www.example.com",
            "*.example.com",
            "*.com",
            "other.example.org",
        ] {
            let rules = read(&[entry]);
            for (host, _) in HOSTS {
                assert_eq!(
                    rules.sends_direct(host, None),
                    core_match_domain(&entry.to_ascii_lowercase(), host),
                    "{entry} against {host}"
                );
            }
        }
    }

    #[test]
    fn an_entry_that_gives_something_back_to_the_vpn_makes_nothing_direct() {
        let rules = read(&["!dns.example.net", "^cp.example.org", "!192.0.2.0/24"]);
        assert!(!rules.sends_direct("dns.example.net", ip("192.0.2.1")));
        assert!(!rules.sends_direct("cp.example.org", None));
        // The direct half of such a pair stays direct: not counted is the safe side.
        let both = read(&["192.0.2.0/24", "!192.0.2.1"]);
        assert!(both.sends_direct("dns.example.net", ip("192.0.2.1")));
        // What the user typed is written with a plus.
        let typed = read(&["+cp.example.org", "+192.0.2.0/24"]);
        assert!(typed.sends_direct("cp.example.org", None));
        assert!(typed.sends_direct("dns.example.net", ip("192.0.2.1")));
    }

    #[test]
    fn a_rule_for_a_port_makes_every_server_on_it_direct() {
        let rules = read(&["*:443"]);
        assert!(rules.sends_direct("dns.example.net", None));
        assert!(rules.sends_direct("cp.example.org", None));
        assert!(!rules.sends_direct("www.example.com", None), "port 80");
        assert!(read(&["192.0.2.1:443"]).sends_direct("x", ip("192.0.2.1")));
        assert!(read(&["[2001:db8::1]:443"]).sends_direct("x", ip("2001:db8::1")));
    }

    #[test]
    fn when_the_app_itself_goes_past_the_vpn_no_answer_counts() {
        let rules = DirectRules::read(true, &[], &HOSTS);
        assert!(rules.sends_direct("dns.example.net", None));

        let exe = std::env::current_exe().expect("the test program");
        let own = exe.file_name().expect("a name").to_string_lossy();
        let lists = |programs: &[&str]| {
            let programs: Vec<String> = programs.iter().map(|p| p.to_string()).collect();
            lists_this_app(&programs)
        };
        assert!(lists(&["other.exe", &format!(" {} ", own.to_uppercase())]));
        assert!(!lists(&["other.exe"]));
        assert!(!lists(&[]));
    }

    #[test]
    fn the_site_with_the_lists_is_asked_through_the_vpn_or_not_at_all() {
        let host = crate::geodata::IPLIST_HOST;
        let direct = |mode: &str, entries: &[String], address: &str| {
            DirectRules::of_policy(mode, entries, &[])
                .sends_list_site_direct(&[ip(address).expect("an address")])
        };
        let own = |entries: &[&str], mode: &str| {
            let mut policy: Vec<String> = entries.iter().map(|e| e.to_string()).collect();
            crate::routing_policy::keep_inside(mode, &mut policy, host);
            policy
        };
        // Everything through the VPN: inside, unless its address lies in a direct range.
        assert!(!direct("general", &own(&[], "general"), "192.0.2.1"));
        let range = own(&["192.0.2.0/24"], "general");
        assert!(direct("general", &range, "192.0.2.1"));
        assert!(!direct("general", &range, "198.51.100.1"));
        // With an exception in the policy the name goes ahead of the range.
        let mixed = own(&["192.0.2.0/24", "!video.example"], "general");
        assert!(!direct("general", &mixed, "192.0.2.1"));
        // An address the user typed as direct beats the exception of a name.
        let typed = own(&["+192.0.2.0/24", "!video.example"], "general");
        assert!(direct("general", &typed, "192.0.2.1"));
        assert!(!direct("general", &typed, "198.51.100.1"));
        // Two typed entries that contradict each other: the safe side.
        let both = own(&[&format!("+{host}"), &format!("^{host}")], "general");
        assert!(direct("general", &both, "198.51.100.1"));
        // What the user typed about the name wins over the app's own entry.
        let typed = own(&[&format!("+{host}"), "!video.example"], "general");
        assert!(direct("general", &typed, "198.51.100.1"));
        // Chosen sites only: the policy names it, and an older policy without it sends it direct.
        assert!(!direct("selective", &own(&[], "selective"), "192.0.2.1"));
        assert!(direct("selective", &[], "192.0.2.1"));
        let typed = own(&[&format!("^{host}")], "selective");
        assert!(direct("selective", &typed, "192.0.2.1"));
        // An app that goes past the VPN itself, and nothing noted yet.
        let exe = std::env::current_exe().expect("the test program");
        let own_name = exe
            .file_name()
            .expect("a name")
            .to_string_lossy()
            .to_string();
        assert!(DirectRules::of_policy("general", &[], &[own_name]).sends_list_site_direct(&[]));
        assert!(!DirectRules::default().sends_list_site_direct(&[]));
    }

    #[test]
    fn a_line_that_is_no_address_and_no_known_name_is_passed_over() {
        let rules = read(&[
            "",
            "/",
            "192.0.2.0/",
            "a/24",
            "192.0.2.0/x",
            "example",
            ":",
            "[",
        ]);
        assert!(!rules.sends_direct("dns.example.net", ip("192.0.2.1")));
    }

    /// A country list has tens of thousands of lines and is read before every connect.
    #[test]
    fn a_long_list_is_read_quickly() {
        let policy: Vec<String> = (0..150_000u32)
            .map(|n| match n % 3 {
                0 => format!("{}.{}.{}.0/24", 11 + n % 90, n % 251, n % 241),
                1 => format!("site-{n}.example"),
                _ => format!("*.site-{n}.example"),
            })
            .collect();
        let started = std::time::Instant::now();
        let rules = DirectRules::read(false, &policy, &HOSTS);
        let took = started.elapsed();
        assert_eq!(rules.nets.len(), 50_000);
        // An unoptimised build on a busy machine; the shipped one needs a few milliseconds.
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    }
}
