//! Phase 42 (RELAY-02): scripts, parsers and texts of a relay in front of a server the app manages.
//!
//! The relay is a second server. HAProxy on it passes the encrypted stream on to the main server
//! and never opens it; the main server answers under the relay's own domain with a certificate
//! of its own for that domain. So the relay holds no password, no key and no user, and a link
//! through it names the relay only.
//!
//! That is the relay the app sets up. Whoever controls its hosting can still get a certificate for
//! the relay's name, answer there himself and read the logins. So the way through the relay is
//! compared with the key the main server shows to itself (`build_route_check`).
//!
//! Everything here is text generation and text parsing. `server_relay_flow.rs` runs it over two
//! SSH sessions. Rules this module keeps:
//! - what reaches a script is an IP address, a port number or a domain of the whitelist; every
//!   other text travels as base64;
//! - `hosts.toml` keeps the main name first, because every other reader takes the first name;
//! - the endpoint ends itself on a `hosts.toml` it cannot read, so that file is changed by one
//!   script that checks the service afterwards and puts the old file back without the app;
//! - every script runs inside `root_script::wrap`, so a session that broke in between is never
//!   read as an answer, and every script can run twice.

use super::root_script::{has, is_complete, value};
use super::server_camouflage::validate_camouflage_host;
use crate::ssh::deploy::{
    build_renewal_hook, open_in_ufw, CERTBOT_TIMERS, RENEWAL_HOOK_PATH, RENEWAL_PATH,
};
use crate::ssh::ENDPOINT_DIR;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// What the app keeps on the relay.
pub(crate) const RELAY_DIR: &str = "/etc/tt-relay";
pub(crate) const RELAY_UNIT: &str = "tt-relay";
/// What the app keeps about the relay on the main server.
pub(crate) const MAIN_RELAY_DIR: &str = "/opt/trusttunnel/relay";
pub(crate) const MAIN_RELAY_STATE: &str = "/opt/trusttunnel/relay/state";
/// Tag of the firewall rules on the relay; a removal deletes by this tag and nothing else.
const RELAY_RULE_TAG: &str = "trusttunnel-relay";

/// The nightly renewal of the relay's certificate on a main server where nothing else renews. It
/// has a name of its own: the app's job of a main server with Let's Encrypt says that the app got
/// the certificate of that server.
pub(crate) const RELAY_RENEWAL_JOB: &str = "/etc/cron.d/trusttunnel-relay-renew";

fn b64(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
}

fn unb64(text: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// The domain of a relay: the whitelist of the camouflage, in lower case, with a dot in it.
pub(crate) fn normalize_relay_domain(domain: &str) -> Result<String, &'static str> {
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if validate_camouflage_host(&domain).is_err() || !domain.contains('.') {
        return Err("RELAY_DOMAIN_INVALID");
    }
    Ok(domain)
}

/// Can a stranger reach this address over the Internet?
pub(crate) fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || a >= 240
        // Addresses a provider shares between its customers.
        || (a == 100 && (64..128).contains(&b)))
}

// ── hosts.toml of the main server (D-13) ────────────────────────────────────────────────

const HOST_LISTS: [&str; 4] = [
    "main_hosts",
    "ping_hosts",
    "speedtest_hosts",
    "reverse_proxy_hosts",
];

fn cert_paths(domain: &str) -> (String, String) {
    (
        format!("/etc/letsencrypt/live/{domain}/fullchain.pem"),
        format!("/etc/letsencrypt/live/{domain}/privkey.pem"),
    )
}

fn parse_hosts(hosts_toml: &str) -> Result<toml_edit::DocumentMut, &'static str> {
    hosts_toml
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| "RELAY_MAIN_UNREADABLE")
}

fn table_name(table: &toml_edit::Table) -> Option<&str> {
    table.get("hostname").and_then(toml_edit::Item::as_str)
}

/// The names of `hosts.toml` that belong to the main server itself: the first one, and whether
/// its certificate comes from Let's Encrypt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MainName {
    pub(crate) hostname: String,
    pub(crate) lets_encrypt: bool,
}

pub(crate) fn main_name(hosts_toml: &str) -> Result<MainName, &'static str> {
    let doc = parse_hosts(hosts_toml)?;
    let first = doc
        .get("main_hosts")
        .and_then(toml_edit::Item::as_array_of_tables)
        .and_then(|tables| tables.get(0))
        .ok_or("RELAY_MAIN_UNREADABLE")?;
    let hostname = table_name(first)
        .filter(|name| !name.trim().is_empty())
        .ok_or("RELAY_MAIN_UNREADABLE")?;
    Ok(MainName {
        hostname: hostname.to_string(),
        lets_encrypt: first
            .get("cert_chain_path")
            .and_then(toml_edit::Item::as_str)
            .is_some_and(|path| path.starts_with("/etc/letsencrypt/live/")),
    })
}

/// Is `domain` an entry after the first one that points at its own Let's Encrypt certificate?
/// Only such an entry was written by the app.
pub(crate) fn has_relay_host(hosts_toml: &str, domain: &str) -> bool {
    let Ok(doc) = parse_hosts(hosts_toml) else {
        return false;
    };
    let (chain, _) = cert_paths(domain);
    doc.get("main_hosts")
        .and_then(toml_edit::Item::as_array_of_tables)
        .is_some_and(|tables| {
            tables.iter().skip(1).any(|table| {
                table_name(table).is_some_and(|name| name.eq_ignore_ascii_case(domain))
                    && table.get("cert_chain_path").and_then(|v| v.as_str()) == Some(&chain)
            })
        })
}

/// Is there any entry for `domain`, in whatever list, that the app did not write?
pub(crate) fn name_is_taken(hosts_toml: &str, domain: &str) -> bool {
    let Ok(doc) = parse_hosts(hosts_toml) else {
        return true;
    };
    let named = HOST_LISTS.iter().any(|list| {
        doc.get(list)
            .and_then(toml_edit::Item::as_array_of_tables)
            .is_some_and(|tables| {
                tables
                    .iter()
                    .any(|t| table_name(t).is_some_and(|name| name.eq_ignore_ascii_case(domain)))
            })
    });
    named && !has_relay_host(hosts_toml, domain)
}

/// `hosts.toml` with the relay's name after the main one. The endpoint refuses a name that is
/// there twice and ends itself, so a name that is taken is an error here. The rest of the file
/// keeps its text. An entry the app wrote before is left as it is.
pub(crate) fn add_relay_host(hosts_toml: &str, domain: &str) -> Result<String, &'static str> {
    main_name(hosts_toml)?;
    if has_relay_host(hosts_toml, domain) {
        return Ok(hosts_toml.to_string());
    }
    if name_is_taken(hosts_toml, domain) {
        return Err("RELAY_DOMAIN_TAKEN");
    }
    let mut doc = parse_hosts(hosts_toml)?;
    let (chain, key) = cert_paths(domain);
    let mut entry = toml_edit::Table::new();
    entry.insert("hostname", toml_edit::value(domain));
    entry.insert("cert_chain_path", toml_edit::value(chain));
    entry.insert("private_key_path", toml_edit::value(key));
    entry.decor_mut().set_prefix("\n");
    let last_position = doc["main_hosts"]
        .as_array_of_tables()
        .and_then(|tables| tables.iter().last())
        .and_then(toml_edit::Table::position);
    if let Some(position) = last_position {
        entry.set_position(position);
    }
    doc["main_hosts"]
        .as_array_of_tables_mut()
        .ok_or("RELAY_MAIN_UNREADABLE")?
        .push(entry);
    let mut text = doc.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    // Read back: a second name nobody can see would be found out only by the endpoint.
    if has_relay_host(&text, domain) && main_name(&text) == main_name(hosts_toml) {
        Ok(text)
    } else {
        Err("RELAY_MAIN_UNREADABLE")
    }
}

/// `hosts.toml` without the entry the app wrote for `domain`. The first name is never removed.
pub(crate) fn remove_relay_host(hosts_toml: &str, domain: &str) -> Result<String, &'static str> {
    if !has_relay_host(hosts_toml, domain) {
        return Ok(hosts_toml.to_string());
    }
    let mut doc = parse_hosts(hosts_toml)?;
    let (chain, _) = cert_paths(domain);
    let tables = doc["main_hosts"]
        .as_array_of_tables_mut()
        .ok_or("RELAY_MAIN_UNREADABLE")?;
    let ours = |table: &toml_edit::Table| {
        table_name(table).is_some_and(|name| name.eq_ignore_ascii_case(domain))
            && table.get("cert_chain_path").and_then(|v| v.as_str()) == Some(&chain)
    };
    let mut index = 1;
    while index < tables.len() {
        if tables.get(index).is_some_and(ours) {
            tables.remove(index);
        } else {
            index += 1;
        }
    }
    Ok(doc.to_string())
}

/// The names after the first one that carry a Let's Encrypt certificate of their own. A
/// reinstall keeps them and an uninstall deletes their certificates.
pub(crate) fn relay_domains(hosts_toml: &str) -> Vec<String> {
    let Ok(doc) = parse_hosts(hosts_toml) else {
        return Vec::new();
    };
    let Some(tables) = doc
        .get("main_hosts")
        .and_then(toml_edit::Item::as_array_of_tables)
    else {
        return Vec::new();
    };
    tables
        .iter()
        .skip(1)
        .filter_map(table_name)
        .filter_map(|name| normalize_relay_domain(name).ok())
        .filter(|name| has_relay_host(hosts_toml, name))
        .collect()
}

// ── State (what the app remembers on the main server) ───────────────────────────────────

/// The relay as the main server remembers it. Written before the first change on the main
/// server with `ready=0`, and again with `ready=1` after the proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelayState {
    pub(crate) domain: String,
    pub(crate) address: Ipv4Addr,
    pub(crate) port: u16,
    pub(crate) ready: bool,
    /// The app asked Let's Encrypt for the certificate; a removal deletes only such a one.
    pub(crate) cert_issued: bool,
}

pub(crate) fn render_state(state: &RelayState) -> String {
    format!(
        "version=1\ndomain={}\naddress={}\nport={}\nready={}\ncert={}\n",
        state.domain,
        state.address,
        state.port,
        u8::from(state.ready),
        if state.cert_issued {
            "issued"
        } else {
            "existing"
        },
    )
}

/// Every value passes the same whitelist as on the way in; anything else reads as "no state".
pub(crate) fn parse_state(text: &str) -> Option<RelayState> {
    let get = |key: &str| {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(key)?.strip_prefix('='))
            .map(str::trim)
    };
    if get("version")? != "1" {
        return None;
    }
    Some(RelayState {
        domain: normalize_relay_domain(get("domain")?).ok()?,
        address: get("address")?.parse().ok()?,
        port: get("port")?.parse().ok().filter(|port| *port != 0)?,
        ready: get("ready")? == "1",
        cert_issued: get("cert")? == "issued",
    })
}

// ── The relay's own files (D-10) ────────────────────────────────────────────────────────

/// Where the relay sends the stream: the addresses that answered from the relay, the better one
/// first, and the endpoint's port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Forward {
    pub(crate) addresses: Vec<IpAddr>,
    pub(crate) main_port: u16,
    pub(crate) relay_port: u16,
    /// The relay has an IPv6 stack, so it can listen on both families with one socket.
    pub(crate) dual_stack: bool,
}

fn server_lines(addresses: &[IpAddr], port: u16) -> String {
    // A single address stands there twice: a retry then goes to "another" server at once
    // instead of waiting a second for the same one.
    let list: Vec<IpAddr> = match addresses {
        [only] => vec![*only, *only],
        many => many.to_vec(),
    };
    list.iter()
        .enumerate()
        .map(|(index, ip)| {
            let target = match ip {
                IpAddr::V4(v4) => format!("{v4}:{port}"),
                IpAddr::V6(v6) => format!("[{v6}]:{port}"),
            };
            format!("    server main{} {target}\n", index + 1)
        })
        .collect()
}

/// HAProxy from 2.0 on. An older one refuses the word, and has nothing to switch off.
const ONLY_HTTP1: &str = "option disable-h2-upgrade";

/// The settings of HAProxy. Chosen and measured in `42-LAB-HAPROXY.md`: every try opens a new
/// connection, `option redispatch 1` moves to the next line after one failure and
/// `balance first` keeps the order of the list. No health checks (they would be traffic of
/// their own) and no log: the relay writes down nobody's address.
///
/// Port 80 answers like any web site, with a redirect to HTTPS, and hands only the questions of
/// Let's Encrypt to the main server, which gets and renews the certificate. An answer of its own is
/// empty: the pages HAProxy brings along name the program. It speaks HTTP/1 only: nobody asks a web
/// site for HTTP/2 there, and the code for it need not be open to the internet.
pub(crate) fn render_haproxy_cfg(forward: &Forward) -> String {
    let bind = |port: u16| {
        if forward.dual_stack {
            format!("bind :::{port} v4v6")
        } else {
            format!("bind *:{port}")
        }
    };
    format!(
        r#"# Written by TrustTunnel Client Pro. The relay passes the encrypted stream on and reads nothing.
global
    maxconn 8000

defaults
    timeout connect 500ms
    timeout client 2m
    timeout server 2m
    timeout tunnel 24h
    timeout client-fin 30s
    timeout server-fin 30s
    timeout http-request 10s
    retries 9
    option redispatch 1

frontend tls
    mode tcp
    {bind_tls}
    option clitcpka
    default_backend main_tls

backend main_tls
    mode tcp
    balance first
    option srvtcpka
{tls_servers}
frontend web
    mode http
    {bind_web}
    {ONLY_HTTP1}
    http-request redirect scheme https code 301 unless {{ path_beg /.well-known/acme-challenge/ }}
    errorfile 400 /dev/null
    errorfile 408 /dev/null
    errorfile 502 {RELAY_DIR}/404.http
    errorfile 503 {RELAY_DIR}/404.http
    errorfile 504 {RELAY_DIR}/404.http
    default_backend main_web

backend main_web
    mode http
    balance first
{web_servers}"#,
        bind_tls = bind(forward.relay_port),
        bind_web = bind(80),
        tls_servers = server_lines(&forward.addresses, forward.main_port),
        web_servers = server_lines(&forward.addresses, 80),
    )
}

/// The unit. It runs without root in a user of its own that exists only while it runs, holds the
/// one right to listen on a port below 1024, and opens its ports again on every start, because
/// a firewall rule set by hand does not survive a reboot.
pub(crate) const RELAY_UNIT_TEXT: &str = "[Unit]
Description=TrustTunnel relay
After=network-online.target
Wants=network-online.target

[Service]
ExecStartPre=+-/bin/sh /etc/tt-relay/ports.sh open
ExecStart=/usr/sbin/haproxy -db -f /etc/tt-relay/haproxy.cfg
Restart=always
RestartSec=2
DynamicUser=yes
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
NoNewPrivileges=yes
ProtectHome=yes
LimitNOFILE=65536
SuccessExitStatus=143

[Install]
WantedBy=multi-user.target
";

/// Opens or closes the relay's ports in its firewall. `ufw` is touched only while it is active
/// and only for a port no rule settles for everybody yet, so a rule of the administrator is neither
/// changed nor removed. The other rules carry the tag they are deleted by.
pub(crate) fn render_ports_script(relay_port: u16) -> String {
    format!(
        r#"#!/bin/sh
# Written by TrustTunnel Client Pro: the ports of the relay in this server's firewall.
T={RELAY_RULE_TAG}
case "$1" in
  open)
    for p in {relay_port} 80; do
{open}      for x in iptables ip6tables; do
        command -v "$x" >/dev/null 2>&1 || continue
        "$x" -C INPUT -p tcp --dport "$p" -m comment --comment "$T" -j ACCEPT 2>/dev/null ||
          "$x" -I INPUT 1 -p tcp --dport "$p" -m comment --comment "$T" -j ACCEPT 2>/dev/null
      done
    done
    ;;
  close)
    if LANGUAGE=C ufw status 2>/dev/null | head -n 1 | grep -qw active; then
      i=0
      while [ "$i" -lt 10 ]; do
        i=$((i+1))
        n=$(LANGUAGE=C ufw status numbered 2>/dev/null | grep -F "$T" | tail -n 1 | sed -n 's/^\[ *\([0-9][0-9]*\)\].*/\1/p')
        [ -n "$n" ] || break
        ufw --force delete "$n" >/dev/null 2>&1 || break
      done
    fi
    for p in {relay_port} 80; do
      for x in iptables ip6tables; do
        command -v "$x" >/dev/null 2>&1 || continue
        while "$x" -D INPUT -p tcp --dport "$p" -m comment --comment "$T" -j ACCEPT 2>/dev/null; do :; done
      done
    done
    ;;
esac
exit 0
"#,
        open = open_in_ufw("$p", "$T"),
    )
}

// ── Reading (nothing below this line changes a server) ──────────────────────────────────

/// Is the whole answer there?
fn words<T: std::str::FromStr>(out: &str, key: &str) -> Vec<T> {
    value(out, key)
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|word| word.parse().ok())
        .collect()
}

/// The main server: service, both settings files, what the app remembers, the address its
/// packets leave with, and what the name service answers for the relay's domain. The domain is
/// looked up here and never on the relay's network.
pub(crate) fn build_main_probe(domain: Option<&str>) -> String {
    let dns = domain
        .map(|d| {
            format!(
                r#"echo "DNS4=$(getent ahostsv4 {d} 2>/dev/null | awk '{{print $1}}' | sort -u | tr '\n' ' ')"
echo "DNS6=$(getent ahostsv6 {d} 2>/dev/null | awk '{{print $1}}' | grep -v '^::ffff:' | sort -u | tr '\n' ' ')"
"#
            )
        })
        .unwrap_or_default();
    format!(
        r#"b() {{ [ -f "$1" ] && printf '%s=%s\n' "$2" "$(base64 < "$1" | tr -d '\n')"; }}
echo "ACTIVE=$(systemctl is-active trusttunnel 2>/dev/null)"
b {ENDPOINT_DIR}/hosts.toml HOSTS
b {ENDPOINT_DIR}/vpn.toml VPN
b {MAIN_RELAY_STATE} STATE
echo "SRC4=$(ip -4 route get 1.1.1.1 2>/dev/null | head -n 1 | sed -n 's/.* src \([0-9.]*\).*/\1/p')"
{dns}"#
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct MainProbe {
    pub(crate) active: bool,
    pub(crate) hosts_toml: String,
    pub(crate) vpn_toml: String,
    pub(crate) state: Option<RelayState>,
    pub(crate) source_v4: Option<Ipv4Addr>,
    pub(crate) domain_v4: Vec<Ipv4Addr>,
    pub(crate) domain_v6: Vec<Ipv6Addr>,
}

pub(crate) fn parse_main_probe(out: &str) -> Result<MainProbe, &'static str> {
    if !is_complete(out) {
        return Err("RELAY_CHECK_FAILED");
    }
    let file = |key: &str| value(out, key).and_then(unb64);
    Ok(MainProbe {
        active: value(out, "ACTIVE") == Some("active"),
        hosts_toml: file("HOSTS").ok_or("RELAY_MAIN_UNREADABLE")?,
        vpn_toml: file("VPN").ok_or("RELAY_MAIN_UNREADABLE")?,
        state: file("STATE").as_deref().and_then(parse_state),
        source_v4: value(out, "SRC4").and_then(|ip| ip.parse().ok()),
        domain_v4: words(out, "DNS4"),
        domain_v6: words(out, "DNS6"),
    })
}

fn listen_address(vpn_toml: &str) -> Result<String, &'static str> {
    let doc = vpn_toml
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| "RELAY_MAIN_UNREADABLE")?;
    let listen = doc.get("listen_address").and_then(toml_edit::Item::as_str);
    Ok(listen.unwrap_or("0.0.0.0:443").to_string())
}

/// The port the endpoint listens on, from its settings.
pub(crate) fn main_listen_port(vpn_toml: &str) -> Result<u16, &'static str> {
    crate::ssh::sanitize::validate_export_port(&listen_address(vpn_toml)?)
        .map_err(|_| "RELAY_MAIN_UNREADABLE")
}

/// Where the endpoint answers on its own server. One that listens on `[::]` takes IPv4 too, and
/// `::1` is missing where somebody switched IPv6 off, so both are named.
pub(crate) fn own_doors(vpn_toml: &str) -> Result<Vec<SocketAddr>, &'static str> {
    let port = main_listen_port(vpn_toml)?;
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listen = listen_address(vpn_toml)?.trim().parse::<SocketAddr>();
    Ok(match listen.map(|at| at.ip()) {
        Ok(ip) if !ip.is_unspecified() => vec![SocketAddr::new(ip, port)],
        Ok(IpAddr::V6(_)) => vec![v4, SocketAddr::from((Ipv6Addr::LOCALHOST, port))],
        _ => vec![v4],
    })
}

/// The IPv4 address strangers reach the main server at: the one the app itself connects to, or
/// the one its packets leave with. A private address behind a provider's translation is no use.
pub(crate) fn main_address_v4(ssh_host: &str, probe: &MainProbe) -> Option<Ipv4Addr> {
    ssh_host
        .trim()
        .parse::<Ipv4Addr>()
        .ok()
        .filter(|ip| is_public_v4(*ip))
        .or_else(|| probe.source_v4.filter(|ip| is_public_v4(*ip)))
}

/// The relay before the first change: rights, system, package manager, what listens on the two
/// ports, addresses, an enabled VPN server, free space.
pub(crate) fn build_relay_probe(relay_port: u16) -> String {
    format!(
        r#"echo "UID0=$(id -u)"
[ -d /run/systemd/system ] && echo SYSTEMD
for m in apt-get dnf yum; do command -v "$m" >/dev/null 2>&1 && {{ echo "PKG=$m"; break; }}; done
[ -x /usr/sbin/haproxy ] && echo HAPROXY
if systemctl is-active --quiet trusttunnel 2>/dev/null || systemctl is-enabled --quiet trusttunnel 2>/dev/null; then echo VPN_SERVER; fi
OWN=$(systemctl show {RELAY_UNIT} -p MainPID --value 2>/dev/null)
port() {{
  command -v ss >/dev/null 2>&1 || return
  l=$(ss -Hltnp "sport = :$1" 2>/dev/null)
  if [ -z "$l" ]; then echo "PORT_$2=free"; return; fi
  if [ -n "$OWN" ] && [ "$OWN" != 0 ] && ! echo "$l" | grep -qv "pid=$OWN,"; then echo "PORT_$2=own"; return; fi
  echo "PORT_$2=busy $(echo "$l" | sed -n 's/.*users:(("\([A-Za-z0-9._-]*\)".*/\1/p' | head -n 1)"
}}
port {relay_port} TLS
port 80 WEB
echo "ADDR4=$(ip -4 -o addr show scope global 2>/dev/null | awk '{{print $4}}' | cut -d/ -f1 | tr '\n' ' ')"
echo "ADDR6=$(ip -6 -o addr show scope global 2>/dev/null | awk '{{print $4}}' | cut -d/ -f1 | tr '\n' ' ')"
[ -r /proc/net/if_inet6 ] && echo V6_STACK
echo "DISK=$(df -Pm / 2>/dev/null | awk 'NR==2{{print $4}}')"
[ -e {RELAY_DIR} ] && echo "SERVES=$(head -n 1 {RELAY_DIR}/domain 2>/dev/null)""#
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PortUse {
    Free,
    /// The app's own relay listens there: the run repairs it.
    Own,
    /// Another program, with its name when the server told it.
    Busy(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelayProbe {
    pub(crate) root: bool,
    pub(crate) systemd: bool,
    pub(crate) package_manager: bool,
    pub(crate) haproxy: bool,
    pub(crate) vpn_server: bool,
    pub(crate) tls_port: PortUse,
    pub(crate) web_port: PortUse,
    pub(crate) v4: Vec<Ipv4Addr>,
    pub(crate) v6: Vec<Ipv6Addr>,
    pub(crate) v6_stack: bool,
    pub(crate) disk_mb: u64,
    /// The domain of the relay the app set up here before, finished or not.
    pub(crate) serves: Option<String>,
}

pub(crate) fn parse_relay_probe(out: &str) -> Result<RelayProbe, &'static str> {
    if !is_complete(out) {
        return Err("RELAY_CHECK_FAILED");
    }
    let port = |key: &str| {
        let text = value(out, key)?;
        Some(match text {
            "free" => PortUse::Free,
            "own" => PortUse::Own,
            _ => PortUse::Busy(
                text.strip_prefix("busy")?
                    .trim()
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                    .take(32)
                    .collect(),
            ),
        })
    };
    Ok(RelayProbe {
        root: value(out, "UID0") == Some("0"),
        systemd: has(out, "SYSTEMD"),
        package_manager: value(out, "PKG").is_some(),
        haproxy: has(out, "HAPROXY"),
        vpn_server: has(out, "VPN_SERVER"),
        tls_port: port("PORT_TLS").ok_or("RELAY_CHECK_FAILED")?,
        web_port: port("PORT_WEB").ok_or("RELAY_CHECK_FAILED")?,
        v4: words(out, "ADDR4"),
        v6: words(out, "ADDR6"),
        v6_stack: has(out, "V6_STACK"),
        disk_mb: value(out, "DISK")
            .and_then(|mb| mb.parse().ok())
            .unwrap_or(0),
        serves: value(out, "SERVES").and_then(|name| normalize_relay_domain(name).ok()),
    })
}

/// Free space the package and its data need, with room to spare.
const RELAY_MIN_DISK_MB: u64 = 300;

/// Can this server become the relay (D-09)? The first reason against it wins; nothing was
/// changed yet. `RELAY_PORT_BUSY` names the port and the program that holds it.
pub(crate) fn judge_relay(probe: &RelayProbe, domain: &str, relay_port: u16) -> Result<(), String> {
    if !probe.root {
        return Err("RELAY_NO_ROOT".into());
    }
    if !probe.systemd || (!probe.package_manager && !probe.haproxy) {
        return Err("RELAY_SYSTEM_UNSUPPORTED".into());
    }
    if probe.vpn_server {
        return Err("RELAY_HAS_VPN".into());
    }
    // A relay of another main server: its settings would be overwritten.
    if probe.serves.as_deref().is_some_and(|name| name != domain) {
        return Err("RELAY_SERVES_ANOTHER".into());
    }
    for (port, used) in [(relay_port, &probe.tls_port), (80, &probe.web_port)] {
        if let PortUse::Busy(program) = used {
            return Err(format!("RELAY_PORT_BUSY|{port}|{program}"));
        }
    }
    if !probe.haproxy && probe.disk_mb < RELAY_MIN_DISK_MB {
        return Err("RELAY_NO_SPACE".into());
    }
    Ok(())
}

/// The relay's address as strangers see it, proved by its domain (D-08): the domain has to point
/// at this server and at nothing else, otherwise Let's Encrypt asks somebody else.
pub(crate) fn relay_address(
    ssh_host: &str,
    domain: &str,
    main: &MainProbe,
    relay: &RelayProbe,
) -> Result<Ipv4Addr, &'static str> {
    if main.domain_v4.is_empty() {
        return Err("RELAY_DOMAIN_NO_ADDRESS");
    }
    let ssh_host = ssh_host.trim();
    let mut own: BTreeSet<Ipv4Addr> = relay.v4.iter().copied().collect();
    own.extend(ssh_host.parse::<Ipv4Addr>().ok());
    // The app reached the server under this very name, so the name leads there.
    let same_name = ssh_host.eq_ignore_ascii_case(domain) && main.domain_v4.len() == 1;
    if !same_name && !main.domain_v4.iter().all(|ip| own.contains(ip)) {
        return Err("RELAY_DOMAIN_ELSEWHERE");
    }
    if !main.domain_v6.iter().all(|ip| relay.v6.contains(ip)) {
        return Err("RELAY_DOMAIN_IPV6_ELSEWHERE");
    }
    main.domain_v4
        .iter()
        .copied()
        .find(|ip| is_public_v4(*ip))
        .ok_or("RELAY_DOMAIN_NO_ADDRESS")
}

const REACH_TRIES: u32 = 10;

/// From the relay: how many of ten new connections reach the main server at each address. Some
/// networks let only a part of them through, so one try says nothing.
pub(crate) fn build_reach_probe(addresses: &[IpAddr], main_port: u16) -> String {
    let mut script = format!(
        r#"try() {{
  i=0
  while [ "$i" -lt {REACH_TRIES} ]; do
    i=$((i+1))
    ( timeout 3 bash -c "exec 3<>/dev/tcp/$1/{main_port}" 2>/dev/null && echo hit ) &
  done
  wait
}}
"#
    );
    for (index, ip) in addresses.iter().enumerate() {
        script.push_str(&format!(
            "echo \"REACH_{index}=$(try {ip} | grep -c hit)\"\n"
        ));
    }
    script
}

/// The addresses that answered, the better one first; with the same result the order given
/// stays. None means the relay cannot reach the main server at all.
pub(crate) fn parse_reach(out: &str, addresses: &[IpAddr]) -> Result<Vec<IpAddr>, &'static str> {
    if !is_complete(out) {
        return Err("RELAY_CHECK_FAILED");
    }
    let mut answered: Vec<(u32, IpAddr)> = addresses
        .iter()
        .enumerate()
        .filter_map(|(index, ip)| {
            let hits: u32 = value(out, &format!("REACH_{index}"))?.parse().ok()?;
            (hits > 0).then_some((hits, *ip))
        })
        .collect();
    if answered.is_empty() {
        return Err("RELAY_MAIN_UNREACHABLE");
    }
    answered.sort_by_key(|(hits, _)| std::cmp::Reverse(*hits));
    Ok(answered.into_iter().map(|(_, ip)| ip).collect())
}

const SELF_TRIES: u32 = 6;

/// On a server whose VPN does not run: is it a relay, does the relay run, and does the main server
/// answer from here now? New connections, because an old one may stand on a path that is long gone;
/// several, because some networks let only a part of them through.
pub(crate) fn build_self_probe() -> String {
    format!(
        r#"C={RELAY_DIR}/haproxy.cfg
[ -s "$C" ] || exit 0
echo RELAY
systemctl is-active --quiet {RELAY_UNIT} && echo ACTIVE
awk '$1=="frontend"{{f=($2=="tls")}} f&&$1=="bind"{{n=split($2,x,":"); print "PORT=" x[n]; exit}}' "$C"
ask() {{
  i=0
  while [ "$i" -lt {SELF_TRIES} ]; do
    i=$((i+1))
    ( timeout 2 bash -c "exec 3<>/dev/tcp/$1/$2" 2>/dev/null && echo hit ) &
  done
  wait
}}
n=0
for t in $(awk '$1=="frontend"{{b=0}} $1=="backend"{{b=($2=="main_tls")}} b&&$1=="server"&&$3~/^[][0-9A-Fa-f.:]+$/&&!s[$3]++{{print $3}}' "$C"); do
  n=$((n+1))
  a=${{t%:*}}; a=${{a#[}}; a=${{a%]}}
  ( if ask "$a" "${{t##*:}}" | grep -q hit; then echo "MAIN_$n=yes $a"; else echo "MAIN_$n=no $a"; fi ) &
done
wait"#
    )
}

/// One address of the main server as the relay knows it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct RelayTarget {
    pub(crate) address: IpAddr,
    pub(crate) answers: bool,
}

/// What a relay says about itself. The addresses go to the window and never to a log (D-29).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct RelaySelf {
    pub(crate) active: bool,
    pub(crate) port: u16,
    /// In the order the relay tries them.
    pub(crate) targets: Vec<RelayTarget>,
}

/// `None` is a server that is no relay. Half an answer of a relay is an error: "does not answer"
/// must never be said about an address that was not asked.
pub(crate) fn parse_self_probe(out: &str) -> Result<Option<RelaySelf>, &'static str> {
    if !has(out, "RELAY") {
        return Ok(None);
    }
    if !is_complete(out) {
        return Err("RELAY_CHECK_FAILED");
    }
    let targets = (1..)
        .map_while(|n| value(out, &format!("MAIN_{n}")))
        .filter_map(|line| {
            let (answers, address) = line.split_once(' ')?;
            Some(RelayTarget {
                address: address.parse().ok()?,
                answers: answers == "yes",
            })
        })
        .collect();
    Ok(Some(RelaySelf {
        active: has(out, "ACTIVE"),
        port: value(out, "PORT")
            .and_then(|port| port.parse().ok())
            .unwrap_or(443),
        targets,
    }))
}

/// From the main server: do the relay's two ports answer? A firewall of the provider in front of
/// the relay is found here, before Let's Encrypt is asked.
pub(crate) fn build_ports_probe(address: Ipv4Addr, relay_port: u16) -> String {
    format!(
        r#"open() {{
  for i in 1 2 3 4 5 6; do timeout 3 bash -c "exec 3<>/dev/tcp/{address}/$1" 2>/dev/null && return 0; done
  return 1
}}
open {relay_port} && echo TLS_OPEN
open 80 && echo WEB_OPEN"#
    )
}

pub(crate) fn parse_ports_probe(out: &str, relay_port: u16) -> Result<(), String> {
    if !is_complete(out) {
        return Err("RELAY_CHECK_FAILED".into());
    }
    for (token, port) in [("TLS_OPEN", relay_port), ("WEB_OPEN", 80)] {
        if !has(out, token) {
            return Err(format!("RELAY_PORT_CLOSED|{port}"));
        }
    }
    Ok(())
}

/// What the main server sees when it goes through the relay like a stranger does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteView {
    /// The relay's certificate is valid and the tunnel answers as the server's settings say.
    Works,
    /// Nobody answers at the relay's address.
    RelaySilent,
    /// The relay answers and cannot pass on: the main server does not answer it.
    MainSilent,
    /// The name is served with a wrong or expired certificate.
    BadCertificate,
    /// The certificate is valid for the name and is not the one of the main server: somebody at the
    /// relay got one and can read what goes through it.
    ForeignCertificate,
    /// The certificate is right, the tunnel does not answer.
    NoTunnel,
}

/// Go through the relay from the main server: the certificate against the system's own list and
/// against the key the endpoint shows to its own server at that moment (`own_doors`), then a tunnel
/// request without a login, which has to get the refusal of the server's own settings. The key is
/// not taken from the file: a renewed certificate may lie there and not be served yet. `tries`
/// covers a network that drops a part of the new connections: many short looks, because a connection
/// whose first packet was dropped does not come through later either. A wrong certificate is claimed
/// only when two looks in a row say so: one of them may have met a renewal.
pub(crate) fn build_route_check(
    domain: &str,
    address: Ipv4Addr,
    relay_port: u16,
    own_doors: &[SocketAddr],
    tries: u32,
) -> String {
    let at = format!("--resolve {domain}:{relay_port}:{address}");
    let doors: Vec<String> = own_doors.iter().map(|at| format!("\"{at}\"")).collect();
    let doors = doors.join(" ");
    format!(
        r#"command -v curl >/dev/null 2>&1 || {{ echo NO_CURL; exit 0; }}
own_key() {{
  for a in {doors}; do
    k=$(timeout 5 openssl s_client -connect "$a" -servername {domain} -alpn h2,http/1.1 </dev/null 2>/dev/null |
      openssl x509 -noout -pubkey 2>/dev/null | openssl pkey -pubin -outform der 2>/dev/null | base64 | tr -d '\n')
    [ -n "$k" ] || continue
    printf '%s' "$k" | base64 -d | openssl dgst -sha256 -binary | base64
    return
  done
}}
i=0
B=
while [ "$i" -lt {tries} ]; do
  i=$((i+1))
  K=$(own_key)
  curl -s -o /dev/null --noproxy '*' --connect-timeout 3 --max-time 12 ${{K:+--pinnedpubkey "sha256//$K"}} {at} https://{domain}:{relay_port}/ 2>/dev/null
  R=$?
  case "$R" in
    0|22) [ -n "$K" ] && break; sleep 1 ;;
    60|90) [ "$R" = "$B" ] && break; [ "$i" -lt {tries} ] || R=28; sleep 1 ;;
  esac
  B=$R
done
[ -n "$K" ] && echo KEY_COMPARED
echo "TLS_RC=$R"
C=000
if [ "$R" = 0 ] || [ "$R" = 22 ]; then
  i=0
  while [ "$i" -lt {tries} ]; do
    i=$((i+1))
    C=$(curl -s -o /dev/null -w '%{{http_connect}}' --connect-timeout 3 --max-time 12 --proxy https://{domain}:{relay_port} {at} https://example.com/ 2>/dev/null)
    [ "$C" = 000 ] || break
  done
else
  for i in 1 2 3 4; do
    timeout 3 bash -c "exec 3<>/dev/tcp/{address}/{relay_port}" 2>/dev/null && {{ echo RELAY_OPEN; break; }}
  done
fi
echo "CONNECT=$C""#
    )
}

pub(crate) fn parse_route_check(
    out: &str,
    expected_connect: u16,
) -> Result<RouteView, &'static str> {
    if !is_complete(out) || has(out, "NO_CURL") {
        return Err("RELAY_CHECK_FAILED");
    }
    let code: u32 = value(out, "TLS_RC")
        .and_then(|code| code.parse().ok())
        .ok_or("RELAY_CHECK_FAILED")?;
    Ok(match code {
        90 => RouteView::ForeignCertificate,
        // There was nothing to compare with, so nothing is claimed.
        0 | 22 if !has(out, "KEY_COMPARED") => return Err("RELAY_CHECK_FAILED"),
        0 | 22 if value(out, "CONNECT") == Some(expected_connect.to_string().as_str()) => {
            RouteView::Works
        }
        0 | 22 => RouteView::NoTunnel,
        51 | 58 | 60 | 77 | 83 => RouteView::BadCertificate,
        _ if has(out, "RELAY_OPEN") => RouteView::MainSilent,
        _ => RouteView::RelaySilent,
    })
}

// ── Changing the relay ──────────────────────────────────────────────────────────────────

/// A line every 20 seconds: the app's SSH session ends itself after five silent minutes, and a
/// package manager that waits for its lock says nothing.
/// `sleep` gets no output of its own, otherwise it would hold the session open after the end.
const HEARTBEAT: &str = r#"( while sleep 20 >/dev/null 2>&1; do echo .; done ) &
HB=$!
trap 'kill "$HB" 2>/dev/null' EXIT"#;

/// Put HAProxy on the relay when it is not there. The package's own service never starts, and
/// the marker says the app brought the package, so only then a removal takes it away again.
pub(crate) fn build_haproxy_install() -> String {
    format!(
        r#"if [ -x /usr/sbin/haproxy ]; then echo HAPROXY_READY; exit 0; fi
{HEARTBEAT}
export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a
if command -v apt-get >/dev/null 2>&1; then
  timeout 120 apt-get -o DPkg::Lock::Timeout=100 update -qq >/dev/null 2>&1
  P=0
  if [ ! -e /usr/sbin/policy-rc.d ]; then
    printf '#!/bin/sh\nexit 101\n' > /usr/sbin/policy-rc.d && chmod 0755 /usr/sbin/policy-rc.d && P=1
  fi
  timeout 360 apt-get -o DPkg::Lock::Timeout=240 install -y --no-install-recommends haproxy >/dev/null 2>&1
  [ "$P" = 1 ] && rm -f /usr/sbin/policy-rc.d
elif command -v dnf >/dev/null 2>&1; then
  timeout 360 dnf install -y -q haproxy >/dev/null 2>&1
elif command -v yum >/dev/null 2>&1; then
  timeout 360 yum install -y -q haproxy >/dev/null 2>&1
fi
[ -x /usr/sbin/haproxy ] || {{ echo HAPROXY_FAILED; exit 0; }}
systemctl disable --now haproxy >/dev/null 2>&1
mkdir -p {RELAY_DIR} && echo haproxy > {RELAY_DIR}/installed
echo HAPROXY_READY"#
    )
}

/// Write the relay's files and start it. The settings are checked by HAProxy itself first; the
/// rules of an older port list are closed before the new list replaces it.
pub(crate) fn build_relay_start(forward: &Forward, domain: &str) -> String {
    let cfg = b64(&render_haproxy_cfg(forward));
    let ports = b64(&render_ports_script(forward.relay_port));
    let unit = b64(RELAY_UNIT_TEXT);
    let port = forward.relay_port;
    format!(
        r#"umask 022
D={RELAY_DIR}
put() {{ printf '%s' "$2" | base64 -d > "$1.new" && mv -f "$1.new" "$1"; }}
mkdir -p "$D" || {{ echo RELAY_WRITE_FAILED; exit 0; }}
printf 'HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n' > "$D/404.http"
N="$D/haproxy.cfg.new"
fits() {{ /usr/sbin/haproxy -c -f "$N" >/dev/null 2>&1; }}
printf '%s' '{cfg}' | base64 -d > "$N"
fits || {{ sed -i '/{ONLY_HTTP1}/d' "$N"; fits; }} || {{ rm -f "$N"; echo RELAY_CONFIG_REFUSED; exit 0; }}
[ -f "$D/ports.sh" ] && sh "$D/ports.sh" close
echo {domain} > "$D/domain"
mv -f "$N" "$D/haproxy.cfg" && put "$D/ports.sh" '{ports}' && put /etc/systemd/system/{RELAY_UNIT}.service '{unit}' || {{ echo RELAY_WRITE_FAILED; exit 0; }}
systemctl daemon-reload
systemctl enable {RELAY_UNIT} >/dev/null 2>&1
systemctl reset-failed {RELAY_UNIT} >/dev/null 2>&1
systemctl restart {RELAY_UNIT} >/dev/null 2>&1
i=0
while [ "$i" -lt 10 ]; do
  i=$((i+1))
  sleep 1
  systemctl is-active --quiet {RELAY_UNIT} || continue
  timeout 2 bash -c 'exec 3<>/dev/tcp/127.0.0.1/{port}' 2>/dev/null || continue
  timeout 2 bash -c 'exec 3<>/dev/tcp/127.0.0.1/80' 2>/dev/null || continue
  echo RELAY_RUNNING
  exit 0
done
echo RELAY_NOT_RUNNING"#
    )
}

/// Take away everything the app put on the relay. The package goes only when the app brought it
/// and nobody uses its own service since. A relay of another domain is left alone: the access may
/// have been typed for the wrong server.
pub(crate) fn build_relay_removal(domain: &str) -> String {
    format!(
        r#"served=$(head -n 1 {RELAY_DIR}/domain 2>/dev/null)
[ -n "$served" ] && [ "$served" != '{domain}' ] && {{ echo RELAY_OF_ANOTHER; exit 0; }}
systemctl disable --now {RELAY_UNIT} >/dev/null 2>&1
[ -f {RELAY_DIR}/ports.sh ] && sh {RELAY_DIR}/ports.sh close
rm -f /etc/systemd/system/{RELAY_UNIT}.service
systemctl daemon-reload
systemctl reset-failed {RELAY_UNIT} >/dev/null 2>&1
if [ -f {RELAY_DIR}/installed ] && ! systemctl is-active --quiet haproxy && ! systemctl is-enabled --quiet haproxy 2>/dev/null; then
{HEARTBEAT}
export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a
if command -v apt-get >/dev/null 2>&1; then
  timeout 280 apt-get -o DPkg::Lock::Timeout=200 purge -y haproxy >/dev/null 2>&1
elif command -v dnf >/dev/null 2>&1; then
  timeout 280 dnf remove -y -q haproxy >/dev/null 2>&1
elif command -v yum >/dev/null 2>&1; then
  timeout 280 yum remove -y -q haproxy >/dev/null 2>&1
fi
fi
rm -rf {RELAY_DIR}
[ ! -e {RELAY_DIR} ] && ! systemctl is-active --quiet {RELAY_UNIT} && echo RELAY_REMOVED"#
    )
}

// ── Changing the main server ────────────────────────────────────────────────────────────

/// Remember the relay on the main server. The folder is readable by root only.
pub(crate) fn build_state_write(state: &RelayState) -> String {
    format!(
        r#"umask 077
mkdir -p {MAIN_RELAY_DIR} && printf '%s' '{text}' | base64 -d > {MAIN_RELAY_STATE}.new && mv -f {MAIN_RELAY_STATE}.new {MAIN_RELAY_STATE} && echo STATE_SAVED"#,
        text = b64(&render_state(state)),
    )
}

/// A renewed certificate reaches the running endpoint: the unit can reload, and every renewal
/// asks for it.
fn build_reload_setup() -> String {
    let unit = b64("[Service]\nExecReload=/bin/kill -HUP $MAINPID\n");
    format!(
        r#"if [ -z "$(systemctl show trusttunnel -p ExecReload --value 2>/dev/null)" ]; then
  mkdir -p /etc/systemd/system/trusttunnel.service.d
  printf '%s' '{unit}' | base64 -d > /etc/systemd/system/trusttunnel.service.d/10-execreload.conf
  systemctl daemon-reload
fi
{hook}"#,
        hook = build_renewal_hook(""),
    )
}

/// Get the certificate for the relay's domain on the main server. Let's Encrypt asks at the
/// relay's port 80, which hands its questions on to port 80 here. An issued certificate that is
/// still good is kept, so a repair costs no new one. A rule that refuses port 80 is the
/// administrator's word: behind it the certificate could not be renewed, so it is named at once.
pub(crate) fn build_certificate(domain: &str) -> String {
    let hook = build_reload_setup();
    let job = b64(&format!(
        "# Written by TrustTunnel Client Pro: the certificate of the relay.\nPATH={RENEWAL_PATH}\n0 4 * * * root certbot renew --quiet --cert-name {domain}\n"
    ));
    format!(
        r#"L=/etc/letsencrypt/live/{domain}
[ -e "$L" ] && echo CERT_WAS_THERE
if LANGUAGE=C ufw status 2>/dev/null | grep -m 1 -E '^80/?(tcp)?[[:space:]]+(ALLOW|LIMIT|DENY|REJECT)[[:space:]]+Anywhere' | grep -qE 'DENY|REJECT'; then
  echo CERT_FAILED=firewall
  exit 0
fi
{HEARTBEAT}
export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a
if ! command -v certbot >/dev/null 2>&1; then
  if command -v apt-get >/dev/null 2>&1; then
    timeout 120 apt-get -o DPkg::Lock::Timeout=100 update -qq >/dev/null 2>&1
    timeout 360 apt-get -y -qq -o DPkg::Lock::Timeout=240 install certbot >/dev/null 2>&1
  elif command -v dnf >/dev/null 2>&1; then
    timeout 120 dnf install -y -q epel-release >/dev/null 2>&1
    timeout 360 dnf install -y -q certbot >/dev/null 2>&1
  elif command -v yum >/dev/null 2>&1; then
    timeout 120 yum install -y -q epel-release >/dev/null 2>&1
    timeout 360 yum install -y -q certbot >/dev/null 2>&1
  fi
fi
command -v certbot >/dev/null 2>&1 || {{ echo CERT_FAILED=certbot; exit 0; }}
{open}for x in iptables ip6tables; do
  command -v "$x" >/dev/null 2>&1 || continue
  "$x" -C INPUT -p tcp --dport 80 -j ACCEPT -m comment --comment trusttunnel-managed 2>/dev/null ||
    "$x" -I INPUT 1 -p tcp --dport 80 -j ACCEPT -m comment --comment trusttunnel-managed 2>/dev/null
done
{hook}R=
for t in {CERTBOT_TIMERS}; do
  systemctl cat "$t" >/dev/null 2>&1 && systemctl enable --now "$t" >/dev/null 2>&1 && R=1 && break
done
if [ -z "$R" ] && [ ! -e /etc/cron.d/trusttunnel-cert-renew ] && [ -d /etc/cron.d ]; then
  printf '%s' '{job}' | base64 -d > {RELAY_RENEWAL_JOB}
fi
i=0
while pgrep -x certbot >/dev/null 2>&1 && [ "$i" -lt 45 ]; do i=$((i+1)); sleep 2; done
ask() {{ timeout 180 certbot certonly "$@" --cert-name {domain} -d {domain} --non-interactive --agree-tos --register-unsafely-without-email --keep-until-expiring 2>&1; }}
if ss -Hltn 'sport = :80' 2>/dev/null | grep -q .; then
  O=
  for w in /var/www/html /usr/share/nginx/html; do
    [ -d "$w" ] || continue
    O=$(ask --webroot -w "$w") && break
  done
  B=port80
else
  O=$(ask --standalone)
  B=other
fi
if [ -s "$L/fullchain.pem" ] && [ -s "$L/privkey.pem" ] && openssl x509 -checkend 86400 -noout -in "$L/fullchain.pem" >/dev/null 2>&1; then
  echo CERT_READY
  exit 0
fi
case "$O" in
  *"too many"*|*rateLimited*|*"rate limit"*) B=limit ;;
  *"DNS problem"*|*NXDOMAIN*|*SERVFAIL*) B=dns ;;
  *"Timeout during connect"*|*"Connection refused"*|*"Connection reset"*|*unauthorized*) B=unreachable ;;
  *"Could not bind"*) B=port80 ;;
esac
echo "CERT_FAILED=$B""#,
        open = open_in_ufw("80", "trusttunnel-acme"),
    )
}

/// `Ok(true)` when this run got the certificate, `Ok(false)` when one was there before.
pub(crate) fn parse_certificate(out: &str) -> Result<bool, String> {
    if !is_complete(out) {
        return Err("RELAY_CONNECTION_LOST".into());
    }
    if has(out, "CERT_READY") {
        return Ok(!has(out, "CERT_WAS_THERE"));
    }
    let reason = value(out, "CERT_FAILED")
        .filter(|reason| {
            [
                "certbot",
                "firewall",
                "limit",
                "dns",
                "unreachable",
                "port80",
            ]
            .contains(reason)
        })
        .unwrap_or("other");
    Err(format!("RELAY_CERT_FAILED|{reason}"))
}

fn sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// Replace `hosts.toml` and let the running endpoint read it, without a restart and without a
/// closed connection.
///
/// The endpoint ends itself on a file it cannot use, and then does not start again. So this
/// script does not need the app after it began: it ignores a lost session, compares the file
/// with the text the app has read, keeps a copy, and when the service is not the same process a
/// few seconds later it puts the copy back and starts the service again.
pub(crate) fn build_hosts_change(
    old: &str,
    new: &str,
    needs_certificate_of: Option<&str>,
) -> String {
    let certificate = needs_certificate_of
        .map(|domain| {
            let (chain, key) = cert_paths(domain);
            format!("[ -s {chain} ] && [ -s {key} ] || {{ echo HOSTS_NO_CERTIFICATE; exit 0; }}\n")
        })
        .unwrap_or_default();
    format!(
        r#"trap '' HUP PIPE
F={ENDPOINT_DIR}/hosts.toml
K={MAIN_RELAY_DIR}
O={old_sum}
N={new_sum}
sum() {{ sha256sum "$1" 2>/dev/null | cut -d' ' -f1; }}
pid() {{ systemctl show trusttunnel -p MainPID --value 2>/dev/null; }}
up() {{ systemctl is-active --quiet trusttunnel; }}
up || {{ echo HOSTS_SERVICE_DOWN; exit 0; }}
C=$(sum "$F")
[ "$C" = "$O" ] || [ "$C" = "$N" ] || {{ echo HOSTS_CHANGED_MEANWHILE; exit 0; }}
{certificate}umask 077
mkdir -p "$K" || {{ echo HOSTS_WRITE_FAILED; exit 0; }}
if [ "$C" != "$N" ]; then
  T=$(mktemp {ENDPOINT_DIR}/.hosts.XXXXXX) || {{ echo HOSTS_WRITE_FAILED; exit 0; }}
  printf '%s' '{text}' | base64 -d > "$T"
  if [ "$(sum "$T")" != "$N" ] || ! cp -p "$F" "$K/hosts.toml.before" || ! chown --reference="$F" "$T" || ! chmod --reference="$F" "$T" || ! mv -f "$T" "$F"; then
    rm -f "$T"
    echo HOSTS_WRITE_FAILED
    exit 0
  fi
fi
P=$(pid)
if [ -n "$(systemctl show trusttunnel -p ExecReload --value 2>/dev/null)" ]; then
  systemctl reload trusttunnel >/dev/null 2>&1
elif [ -n "$P" ] && [ "$P" -gt 0 ] 2>/dev/null; then
  kill -HUP "$P"
fi
i=0
while [ "$i" -lt 5 ]; do
  i=$((i+1))
  sleep 1
  up && [ "$(pid)" = "$P" ] || {{ i=99; }}
done
if [ "$i" != 99 ]; then echo HOSTS_APPLIED; exit 0; fi
[ -f "$K/hosts.toml.before" ] && cp -p "$K/hosts.toml.before" "$F"
systemctl reset-failed trusttunnel >/dev/null 2>&1
systemctl restart trusttunnel >/dev/null 2>&1
i=0
while [ "$i" -lt 10 ]; do i=$((i+1)); sleep 2; up && {{ echo HOSTS_RESTORED; exit 0; }}; done
echo HOSTS_RESTORE_FAILED"#,
        old_sum = sha256(old),
        new_sum = sha256(new),
        text = b64(new),
    )
}

pub(crate) fn parse_hosts_change(out: &str) -> Result<(), &'static str> {
    if !is_complete(out) {
        return Err("RELAY_CONNECTION_LOST");
    }
    if has(out, "HOSTS_APPLIED") {
        Ok(())
    } else if has(out, "HOSTS_RESTORE_FAILED") {
        Err("RELAY_MAIN_DOWN")
    } else if has(out, "HOSTS_SERVICE_DOWN") {
        Err("RELAY_MAIN_STOPPED")
    } else if has(out, "HOSTS_NO_CERTIFICATE") {
        Err("RELAY_CERT_FAILED|other")
    } else {
        Err("RELAY_CONNECT_FAILED")
    }
}

/// Take away what the relay left on the main server besides its entry in `hosts.toml`: the
/// certificate the app asked for and the app's notes. A main server with a certificate of
/// Let's Encrypt keeps port 80, the reload and the hook: its own renewal needs them.
pub(crate) fn build_main_cleanup(
    domain: &str,
    cert_issued: bool,
    main_lets_encrypt: bool,
) -> String {
    let certificate = if cert_issued {
        format!(
            r#"i=0
while pgrep -x certbot >/dev/null 2>&1 && [ "$i" -lt 30 ]; do i=$((i+1)); sleep 2; done
certbot delete --cert-name {domain} --non-interactive >/dev/null 2>&1
rm -rf /etc/letsencrypt/live/{domain} /etc/letsencrypt/archive/{domain} /etc/letsencrypt/renewal/{domain}.conf
"#
        )
    } else {
        String::new()
    };
    let helpers = if main_lets_encrypt {
        String::new()
    } else {
        format!(
            r#"rm -f {RENEWAL_HOOK_PATH} /etc/systemd/system/trusttunnel.service.d/10-execreload.conf
rmdir /etc/systemd/system/trusttunnel.service.d 2>/dev/null
systemctl daemon-reload
for x in iptables ip6tables; do
  command -v "$x" >/dev/null 2>&1 || continue
  while "$x" -D INPUT -p tcp --dport 80 -j ACCEPT -m comment --comment trusttunnel-managed 2>/dev/null; do :; done
done
if command -v ufw >/dev/null 2>&1; then
  i=0
  while [ "$i" -lt 4 ]; do
    i=$((i+1))
    n=$(LANGUAGE=C ufw status numbered 2>/dev/null | grep -E '\] 80/tcp' | grep -F 'trusttunnel-acme' | tail -n 1 | sed -n 's/^\[ *\([0-9][0-9]*\)\].*/\1/p')
    [ -n "$n" ] || break
    ufw --force delete "$n" >/dev/null 2>&1 || break
  done
fi
"#
        )
    };
    format!(
        r#"{certificate}{helpers}rm -f {RELAY_RENEWAL_JOB}
rm -rf {MAIN_RELAY_DIR}
[ ! -e {MAIN_RELAY_DIR} ] && echo MAIN_CLEAN"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::server::root_script::{wrap, END_TOKEN};

    const ONE_NAME: &str = "# written by the installer\n[[main_hosts]]\nhostname = \"main.example.com\"\ncert_chain_path = \"/etc/letsencrypt/live/main.example.com/fullchain.pem\"\nprivate_key_path = \"/etc/letsencrypt/live/main.example.com/privkey.pem\"";
    const RELAY: &str = "relay.example.net";

    fn forward(addresses: &[&str]) -> Forward {
        Forward {
            addresses: addresses.iter().map(|ip| ip.parse().unwrap()).collect(),
            main_port: 443,
            relay_port: 443,
            dual_stack: true,
        }
    }

    fn end(body: &str) -> String {
        format!("{body}\n{END_TOKEN}\n")
    }

    #[test]
    fn a_domain_is_a_name_with_a_dot_in_lower_case() {
        assert_eq!(
            normalize_relay_domain(" Relay.Example.NET. ").as_deref(),
            Ok(RELAY)
        );
        for bad in [
            "",
            "relay",
            "10.0.0.1",
            "a b.example",
            "x;reboot.example",
            "-a.com",
            "a..com",
            "$(id).com",
            "пример.рф",
            "trusttunnel.local",
        ] {
            assert_eq!(
                normalize_relay_domain(bad),
                Err("RELAY_DOMAIN_INVALID"),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_relay_tells_whether_it_runs_and_which_address_of_the_main_server_answers() {
        let Some(h) = crate::ssh::server::script_harness::ScriptHarness::new() else {
            return;
        };
        // No connection leaves this machine: `timeout` stands in for it.
        let script = wrap(&build_self_probe()).replace("/dev/tcp/", "tcp:");
        let ask = |answering: &str| {
            let run = h.run(&format!(
                "timeout() {{ case \"$*\" in *{answering}*) return 0;; esac; return 1; }}\n{script}"
            ));
            assert_eq!(run.status, 0, "{run:?}");
            parse_self_probe(&run.stdout).unwrap()
        };
        assert_eq!(ask("203.0.113.5"), None);

        let cfg = "/etc/tt-relay/haproxy.cfg";
        h.write(
            cfg,
            &render_haproxy_cfg(&forward(&["2001:db8::5", "203.0.113.5"])),
        );
        let target = |address: &str, answers| RelayTarget {
            address: address.parse().unwrap(),
            answers,
        };
        assert_eq!(
            ask("203.0.113.5"),
            Some(RelaySelf {
                active: false,
                port: 443,
                targets: vec![target("2001:db8::5", false), target("203.0.113.5", true)],
            })
        );
        h.set_unit("tt-relay", true, true);
        assert!(ask("2001:db8::5").unwrap().active);

        // A single address stands in the file twice and is asked once.
        let other_port = Forward {
            relay_port: 8443,
            dual_stack: false,
            ..forward(&["203.0.113.5"])
        };
        h.write(cfg, &render_haproxy_cfg(&other_port));
        let one = ask("2001:db8::5").unwrap();
        assert_eq!(one.port, 8443);
        assert_eq!(one.targets, vec![target("203.0.113.5", false)]);

        assert_eq!(
            parse_self_probe("RELAY\nACTIVE\nMAIN_1=yes 203.0.113.5\n"),
            Err("RELAY_CHECK_FAILED"),
            "a cut answer"
        );
    }

    #[test]
    fn only_addresses_a_stranger_can_reach_are_public() {
        // The last two stand right beside a private range.
        for ip in [
            "8.8.8.8",
            "9.9.9.9",
            "100.63.0.1", // pii-gate-allow: the neighbour of a private range, nobody's server
            "172.32.0.1", // pii-gate-allow: the neighbour of a private range, nobody's server
        ] {
            assert!(is_public_v4(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "10.0.0.1",
            "192.168.1.1",
            "172.16.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "240.0.0.1",
            "203.0.113.7",
        ] {
            assert!(!is_public_v4(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn the_second_name_goes_after_the_main_one_and_comes_out_without_a_trace() {
        let added = add_relay_host(ONE_NAME, RELAY).unwrap();
        assert!(added.starts_with(ONE_NAME), "the old text stays: {added}");
        assert!(has_relay_host(&added, RELAY));
        assert_eq!(main_name(&added).unwrap().hostname, "main.example.com");
        assert_eq!(relay_domains(&added), vec![RELAY.to_string()]);
        // A second run changes nothing.
        assert_eq!(add_relay_host(&added, RELAY).unwrap(), added);
        let removed = remove_relay_host(&added, RELAY).unwrap();
        assert_eq!(removed.trim_end(), ONE_NAME);
        assert_eq!(remove_relay_host(ONE_NAME, RELAY).unwrap(), ONE_NAME);
    }

    #[test]
    fn other_lists_of_the_file_stay_where_they_are() {
        let text = format!(
            "{ONE_NAME}\n\n[[ping_hosts]]\nhostname = \"ping.example.com\"\ncert_chain_path = \"a\"\nprivate_key_path = \"b\"\n"
        );
        let added = add_relay_host(&text, RELAY).unwrap();
        let parsed: toml::Value = toml::from_str(&added).unwrap();
        assert_eq!(parsed["main_hosts"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["ping_hosts"].as_array().unwrap().len(), 1);
        assert_eq!(remove_relay_host(&added, RELAY).unwrap(), text);
    }

    #[test]
    fn a_name_that_is_there_already_is_never_added_twice() {
        // The endpoint ends itself on a name it finds twice.
        assert_eq!(
            add_relay_host(ONE_NAME, "main.example.com"),
            Err("RELAY_DOMAIN_TAKEN")
        );
        let ping = format!(
            "{ONE_NAME}\n[[ping_hosts]]\nhostname = \"Relay.Example.net\"\ncert_chain_path = \"a\"\nprivate_key_path = \"b\"\n"
        );
        assert_eq!(add_relay_host(&ping, RELAY), Err("RELAY_DOMAIN_TAKEN"));
        assert!(name_is_taken(&ping, RELAY));
        // An entry of somebody else with another certificate is not ours: neither used nor removed.
        let foreign = format!(
            "{ONE_NAME}\n[[main_hosts]]\nhostname = \"{RELAY}\"\ncert_chain_path = \"/root/own.pem\"\nprivate_key_path = \"/root/own.key\"\n"
        );
        assert_eq!(add_relay_host(&foreign, RELAY), Err("RELAY_DOMAIN_TAKEN"));
        assert_eq!(remove_relay_host(&foreign, RELAY).unwrap(), foreign);
        assert!(relay_domains(&foreign).is_empty());
    }

    #[test]
    fn a_file_without_a_main_name_is_refused() {
        for text in [
            "",
            "main_hosts = []",
            "not toml [",
            "[[main_hosts]]\nhostname = \"\"\n",
        ] {
            assert_eq!(
                add_relay_host(text, RELAY),
                Err("RELAY_MAIN_UNREADABLE"),
                "{text}"
            );
        }
    }

    #[test]
    fn state_goes_there_and_back_and_a_strange_one_reads_as_none() {
        let state = RelayState {
            domain: RELAY.into(),
            address: "198.51.100.7".parse().unwrap(),
            port: 8443,
            ready: true,
            cert_issued: false,
        };
        let text = render_state(&state);
        assert_eq!(parse_state(&text), Some(state));
        for (from, to) in [
            ("version=1", "version=9"),
            ("domain=relay.example.net", "domain=x;reboot"),
            ("address=198.51.100.7", "address=here"),
            ("port=8443", "port=0"),
        ] {
            assert_eq!(parse_state(&text.replace(from, to)), None, "{to}");
        }
    }

    #[test]
    fn haproxy_gets_the_answering_addresses_in_order() {
        let cfg = render_haproxy_cfg(&forward(&["2001:db8::1", "198.51.100.7"]));
        let tls = cfg.split("\nbackend main_tls").nth(1).unwrap();
        let first = tls.find("server main1 [2001:db8::1]:443").unwrap();
        let second = tls.find("server main2 198.51.100.7:443").unwrap();
        assert!(first < second);
        assert!(cfg.contains("server main1 [2001:db8::1]:80"));
        assert!(cfg.contains("bind :::443 v4v6"));
        // Nothing about visitors is written down and nothing is asked on its own.
        assert!(!cfg.contains("log ") && !cfg.contains("check"));
    }

    #[test]
    fn a_single_address_is_listed_twice_so_a_retry_does_not_wait() {
        let cfg = render_haproxy_cfg(&Forward {
            dual_stack: false,
            relay_port: 8443,
            main_port: 9443,
            ..forward(&["198.51.100.7"])
        });
        assert_eq!(cfg.matches("198.51.100.7:9443").count(), 2);
        assert!(cfg.contains("bind *:8443") && cfg.contains("bind *:80"));
    }

    #[test]
    fn a_cut_off_answer_is_never_read() {
        assert!(is_complete(&end("X=1")));
        for out in ["", "X=1", "TT_SCRIPT_END\nmore"] {
            assert!(!is_complete(out), "{out}");
        }
        assert_eq!(parse_main_probe("ACTIVE=active"), Err("RELAY_CHECK_FAILED"));
        assert_eq!(parse_relay_probe("UID0=0"), Err("RELAY_CHECK_FAILED"));
        assert_eq!(parse_reach("REACH_0=9", &[]), Err("RELAY_CHECK_FAILED"));
        assert_eq!(
            parse_certificate("CERT_READY"),
            Err("RELAY_CONNECTION_LOST".into())
        );
        assert_eq!(
            parse_hosts_change("HOSTS_APPLIED"),
            Err("RELAY_CONNECTION_LOST")
        );
    }

    fn main_probe(dns4: &[&str], dns6: &[&str]) -> MainProbe {
        MainProbe {
            active: true,
            domain_v4: dns4.iter().map(|ip| ip.parse().unwrap()).collect(),
            domain_v6: dns6.iter().map(|ip| ip.parse().unwrap()).collect(),
            ..MainProbe::default()
        }
    }

    fn good_relay() -> RelayProbe {
        parse_relay_probe(&end(
            "UID0=0\nSYSTEMD\nPKG=apt-get\nPORT_TLS=free\nPORT_WEB=free\nADDR4=8.8.4.4 \nADDR6=2001:4860:4860::8844 \nV6_STACK\nDISK=9000",
        ))
        .unwrap()
    }

    #[test]
    fn main_probe_reads_both_files_and_the_domain() {
        let out = end(&format!(
            "ACTIVE=active\nHOSTS={}\nVPN={}\nSRC4=8.8.8.8\nDNS4=8.8.4.4 \nDNS6=",
            b64(ONE_NAME),
            b64("listen_address = \"[::]:8443\"\n"),
        ));
        let probe = parse_main_probe(&out).unwrap();
        assert!(probe.active && probe.state.is_none());
        assert_eq!(probe.hosts_toml, ONE_NAME);
        assert_eq!(main_listen_port(&probe.vpn_toml), Ok(8443));
        assert_eq!(
            probe.domain_v4,
            vec!["8.8.4.4".parse::<Ipv4Addr>().unwrap()]
        );
        assert!(probe.domain_v6.is_empty());
        assert_eq!(
            parse_main_probe(&end("ACTIVE=active")),
            Err("RELAY_MAIN_UNREADABLE")
        );
        assert_eq!(main_listen_port("x = 1"), Ok(443));
    }

    #[test]
    fn the_main_address_is_the_one_strangers_reach() {
        let mut probe = main_probe(&[], &[]);
        probe.source_v4 = Some("8.8.8.8".parse().unwrap());
        let at =
            |host: &str, probe: &MainProbe| main_address_v4(host, probe).map(|ip| ip.to_string());
        assert_eq!(at("9.9.9.9", &probe).as_deref(), Some("9.9.9.9"));
        assert_eq!(at("main.example.com", &probe).as_deref(), Some("8.8.8.8"));
        assert_eq!(at("192.168.0.5", &probe).as_deref(), Some("8.8.8.8"));
        probe.source_v4 = Some("10.0.0.2".parse().unwrap());
        assert_eq!(at("main.example.com", &probe), None);
    }

    #[test]
    fn a_relay_that_is_not_free_is_refused_with_the_reason() {
        let judge = |probe: &RelayProbe| judge_relay(probe, RELAY, 443);
        let good = good_relay();
        assert_eq!(judge(&good), Ok(()));
        let with = |change: &dyn Fn(&mut RelayProbe)| {
            let mut probe = good.clone();
            change(&mut probe);
            judge(&probe).unwrap_err()
        };
        assert_eq!(with(&|p| p.root = false), "RELAY_NO_ROOT");
        assert_eq!(with(&|p| p.systemd = false), "RELAY_SYSTEM_UNSUPPORTED");
        assert_eq!(
            with(&|p| p.package_manager = false),
            "RELAY_SYSTEM_UNSUPPORTED"
        );
        assert_eq!(with(&|p| p.vpn_server = true), "RELAY_HAS_VPN");
        assert_eq!(
            with(&|p| p.serves = Some("other.example.org".into())),
            "RELAY_SERVES_ANOTHER"
        );
        assert_eq!(
            with(&|p| p.tls_port = PortUse::Busy("nginx".into())),
            "RELAY_PORT_BUSY|443|nginx"
        );
        assert_eq!(
            with(&|p| p.web_port = PortUse::Busy(String::new())),
            "RELAY_PORT_BUSY|80|"
        );
        assert_eq!(with(&|p| p.disk_mb = 10), "RELAY_NO_SPACE");
        // The app's own relay is repaired, not refused.
        let mut own = good.clone();
        own.tls_port = PortUse::Own;
        own.web_port = PortUse::Own;
        own.serves = Some(RELAY.into());
        assert_eq!(judge(&own), Ok(()));
    }

    #[test]
    fn a_program_name_from_the_server_is_cut_down_to_harmless_characters() {
        let probe =
            parse_relay_probe(&end("UID0=0\nPORT_TLS=busy ng|inx\"; rm\nPORT_WEB=free")).unwrap();
        assert_eq!(probe.tls_port, PortUse::Busy("nginxrm".into()));
        assert_eq!(
            parse_relay_probe(&end("UID0=0\nPORT_TLS=free")),
            Err("RELAY_CHECK_FAILED")
        );
    }

    #[test]
    fn the_domain_has_to_point_at_the_relay_and_nowhere_else() {
        let relay = good_relay();
        let address = |host: &str, main: &MainProbe| {
            relay_address(host, RELAY, main, &relay).map(|ip| ip.to_string())
        };
        let right = main_probe(&["8.8.4.4"], &[]);
        assert_eq!(address("8.8.4.4", &right).as_deref(), Ok("8.8.4.4"));
        assert_eq!(address(RELAY, &right).as_deref(), Ok("8.8.4.4"));
        assert_eq!(
            address(
                "8.8.4.4",
                &main_probe(&["8.8.4.4"], &["2001:4860:4860::8844"])
            )
            .as_deref(),
            Ok("8.8.4.4")
        );
        assert_eq!(
            address("8.8.4.4", &main_probe(&[], &[])),
            Err("RELAY_DOMAIN_NO_ADDRESS")
        );
        assert_eq!(
            address("8.8.4.4", &main_probe(&["9.9.9.9"], &[])),
            Err("RELAY_DOMAIN_ELSEWHERE")
        );
        assert_eq!(
            address("8.8.4.4", &main_probe(&["8.8.4.4", "9.9.9.9"], &[])),
            Err("RELAY_DOMAIN_ELSEWHERE")
        );
        assert_eq!(
            address(
                "8.8.4.4",
                &main_probe(&["8.8.4.4"], &["2001:4860:4860::8888"])
            ),
            Err("RELAY_DOMAIN_IPV6_ELSEWHERE")
        );
    }

    #[test]
    fn a_relay_behind_address_translation_is_known_by_the_address_the_app_uses() {
        let mut relay = good_relay();
        relay.v4 = vec!["10.0.0.4".parse().unwrap()];
        let main = main_probe(&["8.8.4.4"], &[]);
        assert_eq!(
            relay_address("8.8.4.4", RELAY, &main, &relay),
            Ok("8.8.4.4".parse().unwrap())
        );
        // Its private address in the name service is no address for strangers.
        assert_eq!(
            relay_address("8.8.4.4", RELAY, &main_probe(&["10.0.0.4"], &[]), &relay),
            Err("RELAY_DOMAIN_NO_ADDRESS")
        );
    }

    #[test]
    fn the_better_address_comes_first_and_a_silent_one_is_left_out() {
        let ips: Vec<IpAddr> = ["198.51.100.7", "2001:db8::1"]
            .iter()
            .map(|ip| ip.parse().unwrap())
            .collect();
        let order = |out: &str| {
            parse_reach(&end(out), &ips)
                .map(|list| list.iter().map(|ip| ip.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(
            order("REACH_0=5\nREACH_1=10").unwrap(),
            ["2001:db8::1", "198.51.100.7"]
        );
        assert_eq!(
            order("REACH_0=10\nREACH_1=10").unwrap(),
            ["198.51.100.7", "2001:db8::1"]
        );
        assert_eq!(order("REACH_0=4\nREACH_1=0").unwrap(), ["198.51.100.7"]);
        assert_eq!(order("REACH_0=0\nREACH_1=0"), Err("RELAY_MAIN_UNREACHABLE"));
    }

    #[test]
    fn a_closed_port_of_the_relay_is_named() {
        assert_eq!(parse_ports_probe(&end("TLS_OPEN\nWEB_OPEN"), 443), Ok(()));
        assert_eq!(
            parse_ports_probe(&end("WEB_OPEN"), 8443),
            Err("RELAY_PORT_CLOSED|8443".into())
        );
        assert_eq!(
            parse_ports_probe(&end("TLS_OPEN"), 443),
            Err("RELAY_PORT_CLOSED|80".into())
        );
    }

    #[test]
    fn the_way_through_says_which_server_is_silent() {
        let view = |answer: &str| {
            parse_route_check(&end(&format!("KEY_COMPARED\n{answer}")), 407).unwrap()
        };
        assert_eq!(view("TLS_RC=0\nCONNECT=407"), RouteView::Works);
        assert_eq!(view("TLS_RC=0\nCONNECT=000"), RouteView::NoTunnel);
        assert_eq!(view("TLS_RC=0\nCONNECT=200"), RouteView::NoTunnel);
        assert_eq!(
            view("TLS_RC=60\nRELAY_OPEN\nCONNECT=000"),
            RouteView::BadCertificate
        );
        // curl says 28 both for a relay that is gone and for one that waits for the main server.
        for code in [7, 28, 35] {
            let answer = format!("TLS_RC={code}\nCONNECT=000");
            assert_eq!(view(&answer), RouteView::RelaySilent, "{code}");
            let answer = format!("TLS_RC={code}\nRELAY_OPEN\nCONNECT=000");
            assert_eq!(view(&answer), RouteView::MainSilent, "{code}");
        }
        assert_eq!(
            parse_route_check(&end("NO_CURL"), 407),
            Err("RELAY_CHECK_FAILED")
        );
    }

    #[test]
    fn a_valid_certificate_of_somebody_else_is_told_from_the_main_servers() {
        assert_eq!(
            parse_route_check(&end("KEY_COMPARED\nTLS_RC=90\nCONNECT=000"), 407),
            Ok(RouteView::ForeignCertificate)
        );
        // Without the key of the main server the way through counts as not checked.
        assert_eq!(
            parse_route_check(&end("TLS_RC=0\nCONNECT=407"), 407),
            Err("RELAY_CHECK_FAILED")
        );
        let doors = |listen: &str| -> Vec<String> {
            own_doors(&format!("listen_address = \"{listen}\"\n"))
                .unwrap()
                .iter()
                .map(SocketAddr::to_string)
                .collect()
        };
        assert_eq!(doors("0.0.0.0:443"), ["127.0.0.1:443"]);
        assert_eq!(doors("[::]:8443"), ["127.0.0.1:8443", "[::1]:8443"]);
        assert_eq!(doors("198.51.100.7:443"), ["198.51.100.7:443"]);
        assert_eq!(doors("example.org:443"), ["127.0.0.1:443"]);
        let script = build_route_check(
            RELAY,
            "198.51.100.7".parse().unwrap(),
            443,
            &own_doors("listen_address = \"[::]:443\"\n").unwrap(),
            3,
        );
        assert!(script.contains("for a in \"127.0.0.1:443\" \"[::1]:443\"; do"));
        let key = script.find("K=$(own_key)").unwrap();
        let through = script.find("--pinnedpubkey \"sha256//$K\"").unwrap();
        assert!(key < through);
    }

    #[test]
    fn certificate_answers_are_known_codes_only() {
        assert_eq!(parse_certificate(&end("CERT_READY")), Ok(true));
        assert_eq!(
            parse_certificate(&end("CERT_WAS_THERE\nCERT_READY")),
            Ok(false)
        );
        for (out, code) in [
            ("CERT_FAILED=firewall", "firewall"),
            ("CERT_FAILED=limit", "limit"),
            ("CERT_FAILED=dns", "dns"),
            ("CERT_FAILED=secret text", "other"),
            ("", "other"),
        ] {
            assert_eq!(
                parse_certificate(&end(out)),
                Err(format!("RELAY_CERT_FAILED|{code}"))
            );
        }
    }

    #[test]
    fn the_hosts_change_puts_the_old_file_back_without_the_app() {
        let new = add_relay_host(ONE_NAME, RELAY).unwrap();
        let script = build_hosts_change(ONE_NAME, &new, Some(RELAY));
        assert!(script.starts_with("trap '' HUP PIPE"));
        let certificate = script.find("HOSTS_NO_CERTIFICATE").unwrap();
        let copy = script.find(r#"cp -p "$F" "$K/hosts.toml.before""#).unwrap();
        let replace = script.find(r#"mv -f "$T" "$F""#).unwrap();
        let reload = script.find("systemctl reload trusttunnel").unwrap();
        let back = script
            .rfind(r#"cp -p "$K/hosts.toml.before" "$F""#)
            .unwrap();
        assert!(certificate < copy && copy < replace && replace < reload && reload < back);
        assert!(script.contains(&sha256(ONE_NAME)) && script.contains(&sha256(&new)));
        assert!(!build_hosts_change(&new, ONE_NAME, None).contains("HOSTS_NO_CERTIFICATE"));
        assert_eq!(parse_hosts_change(&end("HOSTS_APPLIED")), Ok(()));
        for (out, code) in [
            ("HOSTS_RESTORED", "RELAY_CONNECT_FAILED"),
            ("HOSTS_RESTORE_FAILED", "RELAY_MAIN_DOWN"),
            ("HOSTS_SERVICE_DOWN", "RELAY_MAIN_STOPPED"),
            ("HOSTS_CHANGED_MEANWHILE", "RELAY_CONNECT_FAILED"),
        ] {
            assert_eq!(parse_hosts_change(&end(out)), Err(code));
        }
    }

    /// certbot from pip brings no timer, so nobody would renew the certificate of the relay.
    #[test]
    fn harness_a_server_without_a_timer_renews_the_relay_every_night() {
        for (timer, own_job, wanted) in [
            (false, false, true),
            (true, false, false),
            (false, true, false),
        ] {
            let Some(h) = crate::ssh::server::script_harness::ScriptHarness::new() else {
                return;
            };
            h.mkdir("/etc/cron.d");
            if timer {
                h.set_unit_file("snap.certbot.renew.timer");
            }
            if own_job {
                h.write("/etc/cron.d/trusttunnel-cert-renew", "");
            }
            let script = build_certificate(RELAY);
            let from = script.find("R=\n").expect("the look for a timer");
            let to = script
                .find("i=0\nwhile pgrep -x certbot")
                .expect("the wait");
            let run = h.run(&script[from..to]);
            assert_eq!(
                h.exists(RELAY_RENEWAL_JOB),
                wanted,
                "{timer} {own_job} {run:?}"
            );
            if wanted {
                let job = h.read(RELAY_RENEWAL_JOB);
                assert!(
                    job.contains("/usr/local/bin") && job.contains("/snap/bin"),
                    "{job}"
                );
                assert!(job.ends_with(&format!(
                    "0 4 * * * root certbot renew --quiet --cert-name {RELAY}\n"
                )));
            }
        }
    }

    /// The relay's comment on a rule means that a removal deletes it, so it never comes to stand on a
    /// rule of the administrator.
    #[test]
    fn harness_the_relay_opens_its_ports_beside_the_rules_of_the_administrator() {
        let Some(h) = crate::ssh::server::script_harness::ScriptHarness::new() else {
            return;
        };
        h.set_ufw_status(
            "Status: active\n\n443/tcp  ALLOW  Anywhere\n80/tcp (v6)  ALLOW  Anywhere (v6)\n",
        );
        let script = format!("set -- open\n{}", render_ports_script(443));
        let run = h.run(&script);
        let opened: Vec<_> = run
            .calls
            .iter()
            .filter(|call| call.starts_with("ufw allow"))
            .collect();
        assert_eq!(
            opened,
            ["ufw allow proto tcp from 0.0.0.0/0 to any port 80 comment trusttunnel-relay"],
            "{run:?}"
        );
    }

    /// The certificate would be issued once and never renewed: only the rule outlives a restart.
    #[test]
    fn harness_a_refused_port_80_is_named_before_anything_is_changed() {
        let Some(h) = crate::ssh::server::script_harness::ScriptHarness::new() else {
            return;
        };
        let refused = "80/tcp  DENY  Anywhere\n";
        // What comes after the answer names folders that the harness does not give away.
        let script = build_certificate(RELAY);
        let answered = script.find("exit 0\nfi\n").expect("the answer") + "exit 0\nfi\n".len();
        assert!(!script[..answered].contains("certbot "), "{script}");
        for (rules, named) in [
            (refused.to_string(), true),
            // The firewall goes by the first rule that fits.
            (format!("80  ALLOW  Anywhere\n{refused}"), false),
            (format!("{refused}80  ALLOW  Anywhere\n"), true),
            ("80/tcp  DENY  203.0.113.7\n".to_string(), false),
        ] {
            h.set_ufw_status(&format!("Status: active\n\n{rules}"));
            let run = h.run(&script[..answered]);
            assert_eq!(run.printed("CERT_FAILED=firewall"), named, "{run:?}");
            assert_eq!(run.calls, ["ufw status"], "{run:?}");
        }
    }

    #[test]
    fn a_removal_deletes_only_what_the_app_made() {
        let kept = build_main_cleanup(RELAY, false, true);
        assert!(!kept.contains("certbot delete") && !kept.contains("iptables"));
        let issued = build_main_cleanup(RELAY, true, true);
        assert!(issued.contains(&format!("certbot delete --cert-name {RELAY}")));
        assert!(!issued.contains(RENEWAL_HOOK_PATH));
        assert!(build_main_cleanup(RELAY, true, false).contains(RENEWAL_HOOK_PATH));
        assert!(kept.contains(&format!("rm -f {RELAY_RENEWAL_JOB}\n")));
        let relay = build_relay_removal(RELAY);
        let marker = relay.find("/etc/tt-relay/installed").unwrap();
        assert!(marker < relay.find("purge -y haproxy").unwrap());
    }

    #[test]
    fn harness_the_relay_of_another_main_server_is_left_alone() {
        const DOMAIN_FILE: &str = "/etc/tt-relay/domain";
        for (served, removed) in [
            (Some(RELAY), true),
            (Some("other.example.net"), false),
            // A second try after a removal that failed on the main server finds nothing here.
            (None, true),
        ] {
            let Some(h) = super::super::script_harness::ScriptHarness::new() else {
                return;
            };
            if let Some(served) = served {
                h.write(DOMAIN_FILE, &format!("{served}\n"));
                h.set_unit(RELAY_UNIT, true, true);
            }
            let run = h.run(&build_relay_removal(RELAY));
            assert_eq!(run.printed("RELAY_REMOVED"), removed, "{served:?}: {run:?}");
            assert_eq!(run.printed("RELAY_OF_ANOTHER"), !removed, "{run:?}");
            assert_eq!(h.exists(DOMAIN_FILE), !removed, "{run:?}");
            assert_eq!(h.unit_active(RELAY_UNIT), !removed, "{run:?}");
        }
    }

    #[test]
    fn every_script_is_valid_shell_text() {
        let Some(bash) = std::env::var_os("PATH")
            .and_then(|path| super::super::script_harness::find_bash(&path, None))
        else {
            return;
        };
        let hosts = add_relay_host(ONE_NAME, RELAY).unwrap();
        let state = RelayState {
            domain: RELAY.into(),
            address: "198.51.100.7".parse().unwrap(),
            port: 443,
            ready: false,
            cert_issued: true,
        };
        let two = forward(&["198.51.100.7", "2001:db8::1"]);
        for script in [
            build_main_probe(Some(RELAY)),
            build_main_probe(None),
            build_relay_probe(443),
            build_reach_probe(&two.addresses, 443),
            build_ports_probe(state.address, 443),
            build_route_check(
                RELAY,
                state.address,
                443,
                &own_doors("listen_address = \"[::]:443\"\n").unwrap(),
                3,
            ),
            build_haproxy_install(),
            build_relay_start(&two, RELAY),
            build_relay_removal(RELAY),
            build_state_write(&state),
            build_certificate(RELAY),
            build_hosts_change(ONE_NAME, &hosts, Some(RELAY)),
            build_main_cleanup(RELAY, true, false),
            render_ports_script(8443),
        ] {
            use std::io::Write;
            let mut child = std::process::Command::new(&bash)
                .args(["--noprofile", "--norc", "-n"])
                .stdin(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(wrap(&script).as_bytes())
                .unwrap();
            let result = child.wait_with_output().unwrap();
            let errors = String::from_utf8_lossy(&result.stderr).to_string();
            assert!(
                result.status.success() && errors.is_empty(),
                "{errors}\n{script}"
            );
        }
    }
}
