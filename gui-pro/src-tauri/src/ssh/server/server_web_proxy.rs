//! Phase 47 (TG-01, TG-02, TG-03): the two kinds of the Telegram proxy, MTProto and WEB.
//!
//! WEB is telemt inside the site the server shows to strangers: one path of the server's own
//! domain that nobody can guess, through the port of the VPN. The provider sees visits to a
//! website, and somebody who tries the path gets the page that does not exist.
//!
//! Everything here is text generation and text parsing. `server_web_proxy_flow.rs` runs it over
//! SSH. Rules this module keeps:
//! - `/etc/telemt/telemt.toml` is the only record of the kinds;
//! - "on" is written after it was proven: the settings script opens a session of the WEB proxy the
//!   way Telegram does, and puts everything back when that fails;
//! - what was read from the server passes the same checks as what the app draws itself, before it
//!   gets into a script;
//! - the key and the path never stand in a log or on the command line of a program.

use super::root_script::{b64, has, is_complete, sha256, unb64, value};
use super::server_camouflage::{
    build_camouflage_probe, derive_camouflage_view, parse_camouflage_probe, render_web_decoy,
    site_conf_port, web_decoy_origin, CamouflageProbe, CertProbe, Mode, NGINX_CONF_PATH,
    SITE_PARTS_DIR, SITE_PARTS_LINE, WEB_DECOY_CONF,
};
use super::server_mtproto::{
    is_valid_hex_secret, merge_set, merge_table, parse_telemt_toml_minimal, place_tables_last,
    LEGACY_MTPROTO_MARKER_PATH, MTPROTO_MARKER_PATH,
};
use super::server_mtproto_fix::telemt_settle_body;
use super::server_relay::{
    has_relay_host, is_public_v4, main_listen_port, main_name, normalize_relay_domain, own_doors,
    parse_state, RelayState, MAIN_RELAY_STATE,
};
use crate::ssh::endpoint_release::{shipped_for, ServerVersion, OWN_VERSION, WEB_SINCE};
use crate::ssh::ENDPOINT_DIR;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;
use std::net::{IpAddr, Ipv4Addr};
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, Value};

const TELEMT_TOML: &str = "/etc/telemt/telemt.toml";
/// The path of the WEB proxy inside the site.
pub(crate) const WEB_LOCATION_CONF: &str = "/etc/nginx/tt-site.d/web-proxy.conf";
/// Copies of the last state that was proven, kept while the settings change.
pub(crate) const KINDS_CHANGE_DIR: &str = "/var/lib/tt-mtproto/.kinds-change";

/// The user of telemt whose key the app hands out.
const PROXY_USER: &str = "trusttunnel";
/// A WEB link carries no port: Telegram always asks 443.
pub(crate) const WEB_PORT: u16 = 443;
/// Loopback ports for telemt's WEB listener, the first free one from the bottom.
const LISTENER_FIRST: u16 = 18080;
const LISTENER_LAST: u16 = 18099;

// ── The kinds in telemt.toml ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Kinds {
    pub(crate) mtproto: bool,
    pub(crate) web: bool,
}

/// Where the WEB proxy lives. It stays in the file when WEB is switched off, so a link that was
/// handed out works again later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WebRoute {
    pub(crate) path: String,
    pub(crate) listener: u16,
    pub(crate) names: Vec<String>,
    pub(crate) site_port: Option<u16>,
}

/// One segment that needs no escaping in a URL, in nginx or in a shell.
fn is_web_path(path: &str) -> bool {
    path.len() <= 64
        && path.starts_with(|c: char| c.is_ascii_alphanumeric())
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Twenty characters: more than a hundred bits, and it reads like any other address of a site.
pub(crate) fn draw_web_path() -> String {
    use rand::Rng;
    const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut random = rand::thread_rng();
    (0..20)
        .map(|_| char::from(LETTERS[random.gen_range(0..LETTERS.len())]))
        .collect()
}

fn text<'a>(table: &'a toml::Value, key: &str) -> Option<&'a str> {
    table.get(key)?.as_str()
}

/// The entries under `key`, written inline or as tables of their own.
fn list<'a>(table: Option<&'a toml::Value>, key: &str) -> &'a [toml::Value] {
    table
        .and_then(|table| table.get(key)?.as_array())
        .map_or(&[], Vec::as_slice)
}

fn is_loopback(ip: &str) -> bool {
    ip.trim()
        .parse::<IpAddr>()
        .is_ok_and(|address| address.is_loopback())
}

fn vhost_is_ours(vhost: &toml::Value) -> bool {
    list(Some(vhost), "profiles")
        .iter()
        .any(|profile| text(profile, "user") == Some(PROXY_USER))
}

fn vhost_names(vhost: &toml::Value) -> Vec<String> {
    list(Some(vhost), "hosts")
        .iter()
        .filter_map(toml::Value::as_str)
        .chain(text(vhost, "host"))
        .filter_map(|name| normalize_relay_domain(name).ok())
        .collect()
}

/// Which kinds a `telemt.toml` switches on, and where WEB lives or lived. Without a table of
/// listeners telemt opens `[server] port` to everybody: that is the file of 3.3.0. MTProto that is
/// off listens on loopback only.
pub(crate) fn read_kinds(telemt_toml: &str) -> (Kinds, Option<WebRoute>) {
    let Ok(doc) = telemt_toml.parse::<toml::Value>() else {
        return (
            Kinds {
                mtproto: true,
                web: false,
            },
            None,
        );
    };
    let listeners = list(doc.get("server"), "listeners");
    let is_web = |table: &toml::Value| text(table, "transport") == Some("web");
    let is_local = |table: &toml::Value| text(table, "ip").is_some_and(is_loopback);
    let listener = listeners
        .iter()
        .find(|table| is_web(table) && is_local(table))
        .and_then(|table| u16::try_from(table.get("port")?.as_integer()?).ok());
    let web = doc.get("web");
    let kinds = Kinds {
        mtproto: listeners.is_empty()
            || listeners
                .iter()
                .any(|table| !is_web(table) && !is_local(table)),
        web: listener.is_some() && web.and_then(|web| web.get("enabled")?.as_bool()) == Some(true),
    };
    let route = list(web, "vhosts")
        .iter()
        .find(|vhost| vhost_is_ours(vhost))
        .and_then(|vhost| {
            Some(WebRoute {
                path: text(vhost, "base_path")
                    .filter(|path| is_web_path(path))?
                    .to_string(),
                listener: listener?,
                names: vhost_names(vhost),
                site_port: vhost
                    .get("decoy")
                    .and_then(|decoy| text(decoy, "upstream"))
                    .and_then(|url| url.strip_prefix("http://127.0.0.2:")?.parse().ok()),
            })
        });
    (kinds, route)
}

/// The port of the first listener everybody reaches MTProto on. For a file without a port in
/// `[server]`: somebody else wrote it.
pub(crate) fn public_listener_port(telemt_toml: &str) -> Option<u16> {
    let doc = telemt_toml.parse::<toml::Value>().ok()?;
    list(doc.get("server"), "listeners")
        .iter()
        .filter(|table| {
            text(table, "transport") != Some("web") && !text(table, "ip").is_some_and(is_loopback)
        })
        .find_map(|table| u16::try_from(table.get("port")?.as_integer()?).ok())
}

/// Everything `telemt.toml` says about a WEB proxy that is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WebSettings {
    pub(crate) path: String,
    pub(crate) listener: u16,
    pub(crate) names: Vec<String>,
    pub(crate) address: Ipv4Addr,
    pub(crate) site_port: u16,
}

/// The file cannot be read as settings of telemt. Never carries any of its text: it holds keys.
pub(crate) const CONFIG_ERROR: &str = "WEB_CONFIG_UNREADABLE";

/// Take the tables under `key` out of `table`, however they are written.
fn take_tables(table: &mut Table, key: &str) -> Result<ArrayOfTables, String> {
    match table.remove(key) {
        None => Ok(ArrayOfTables::new()),
        Some(Item::Value(Value::Array(list))) if list.is_empty() => Ok(ArrayOfTables::new()),
        Some(item) => item
            .into_array_of_tables()
            .map_err(|_| CONFIG_ERROR.to_string()),
    }
}

fn table_of(values: &[(&str, Value)]) -> Table {
    let mut table = Table::new();
    for (key, value) in values {
        table.insert(key, Item::Value(value.clone()));
    }
    table
}

/// Write the kinds into the text of a `telemt.toml` and keep everything else in it. The file of a
/// server that never had WEB stays as it is while only MTProto is wanted.
///
/// Without MTProto its port stays, on loopback only: the port, the key and the connection fix come
/// back as they were. Without WEB the listener, the path and the names stay, for the same reason.
pub(crate) fn apply_kinds(
    telemt_toml: &str,
    mtproto: bool,
    web: Option<&WebSettings>,
) -> Result<String, String> {
    let mut doc = telemt_toml
        .parse::<DocumentMut>()
        .map_err(|_| CONFIG_ERROR.to_string())?;
    let (port, _) = parse_telemt_toml_minimal(telemt_toml);
    if port == 0 {
        return Err(CONFIG_ERROR.to_string());
    }
    let has_listeners = doc
        .get("server")
        .and_then(|server| server.get("listeners"))
        .is_some();
    if mtproto && web.is_none() && !has_listeners && doc.get("web").is_none() {
        return Ok(telemt_toml.to_string());
    }
    let root = doc.as_table_mut();
    let unreadable = |_| CONFIG_ERROR.to_string();

    let server = merge_table(root, "server").map_err(unreadable)?;
    let mut listeners = take_tables(server, "listeners")?;
    let text = |table: &Table, key: &str| table.get(key).and_then(Item::as_str).map(str::to_string);
    let is_web = |table: &Table| text(table, "transport").as_deref() == Some("web");
    let is_local = |table: &Table| text(table, "ip").is_some_and(|ip| is_loopback(&ip));
    let on_own_port = |table: &Table| {
        table
            .get("port")
            .and_then(Item::as_integer)
            .is_none_or(|own| own == i64::from(port))
    };
    let own = |ip: &str| table_of(&[("ip", ip.into()), ("port", i64::from(port).into())]);
    if mtproto {
        listeners.retain(|table| is_web(table) || !is_local(table) || !on_own_port(table));
        // A listener somebody tuned by hand stays; the app adds its own where none has the port of
        // the proxy: that one is in the links and in the firewall.
        if !listeners
            .iter()
            .any(|table| !is_web(table) && !is_local(table) && on_own_port(table))
        {
            listeners.push(own("0.0.0.0"));
            listeners.push(own("::"));
        }
    } else {
        listeners.retain(|table| is_web(table) || (is_local(table) && !on_own_port(table)));
        listeners.push(own("127.0.0.1"));
    }
    if let Some(web) = web {
        let ours = listeners
            .iter()
            .position(|table| is_web(table) && is_local(table));
        if let Some(index) = ours {
            listeners.remove(index);
        }
        listeners.push(table_of(&[
            ("ip", "127.0.0.1".into()),
            ("port", i64::from(web.listener).into()),
            ("transport", "web".into()),
            ("proxy_protocol", false.into()),
            ("web_client_ip_source", "x_forwarded_for".into()),
            (
                "web_trusted_proxy_cidrs",
                Array::from_iter(["127.0.0.1/32"]).into(),
            ),
        ]));
    }
    server.insert("listeners", Item::ArrayOfTables(listeners));

    let before: toml::Value = telemt_toml.parse().map_err(|_| CONFIG_ERROR)?;
    if let Some(web) = web {
        // telemt refuses a name that stands in two of them.
        let replaced: Vec<bool> = list(before.get("web"), "vhosts")
            .iter()
            .map(|vhost| {
                vhost_is_ours(vhost) || vhost_names(vhost).iter().any(|n| web.names.contains(n))
            })
            .collect();
        write_web(
            merge_table(root, "web").map_err(unreadable)?,
            web,
            &replaced,
        )?;
    } else if root.contains_key("web") {
        let table = merge_table(root, "web").map_err(unreadable)?;
        merge_set(table, "enabled", false.into());
    }

    place_tables_last(&mut doc);
    let mut text = doc.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    // The same settings in another order are no reason for a restart.
    if text
        .parse::<toml::Value>()
        .is_ok_and(|after| after == before)
    {
        return Ok(telemt_toml.to_string());
    }
    Ok(text)
}

fn write_web(table: &mut Table, web: &WebSettings, replaced: &[bool]) -> Result<(), String> {
    merge_set(table, "enabled", true.into());
    // The one way that works in every Telegram: iOS knows no other.
    merge_set(table, "carrier", "https".into());
    merge_set(table, "carriers", Array::from_iter(["websocket"]).into());
    merge_set(table, "carrier_learning", false.into());
    let limits = merge_table(table, "limits").map_err(|_| CONFIG_ERROR.to_string())?;
    if !limits.contains_key("max_sessions_per_ip") {
        // Everybody behind one home router, or behind the relay, has one address. telemt's own
        // 16 would be used up by a family.
        merge_set(limits, "max_sessions_per_ip", 128.into());
    }

    let mut vhosts = take_tables(table, "vhosts")?;
    let mut replaced = replaced.iter();
    vhosts.retain(|_| replaced.next() != Some(&true));
    let mut vhost = table_of(&[
        (
            "hosts",
            Array::from_iter(web.names.iter().map(String::as_str)).into(),
        ),
        ("base_path", web.path.as_str().into()),
        ("public_addr", format!("{}:{WEB_PORT}", web.address).into()),
    ]);
    vhost.insert(
        "decoy",
        Item::Table(table_of(&[
            ("mode", "http_upstream".into()),
            (
                "upstream",
                format!("http://{}", web_decoy_origin(web.site_port)).into(),
            ),
        ])),
    );
    let mut profiles = ArrayOfTables::new();
    profiles.push(table_of(&[
        ("user", PROXY_USER.into()),
        ("secret_mode", "dd".into()),
    ]));
    vhost.insert("profiles", Item::ArrayOfTables(profiles));
    vhosts.push(vhost);
    table.insert("vhosts", Item::ArrayOfTables(vhosts));
    Ok(())
}

/// Can the kinds be written into this file at all? Asked before anything on the server changes.
pub(crate) fn kinds_can_change(telemt_toml: &str) -> bool {
    let any = WebSettings {
        path: "a".into(),
        listener: LISTENER_FIRST,
        names: vec!["site.example".into()],
        address: Ipv4Addr::LOCALHOST,
        site_port: LISTENER_LAST,
    };
    apply_kinds(telemt_toml, true, Some(&any)).is_ok()
}

/// The kinds of the old file in the text of a new one: a forced reinstall and a new domain of
/// Fake-TLS write `telemt.toml` anew. The path of a WEB proxy that is off is carried over too.
pub(crate) fn carry_kinds(old: &str, new: &str) -> Result<String, String> {
    let (kinds, route) = read_kinds(old);
    let settings = route.and_then(|route| {
        Some(WebSettings {
            address: public_address(old).unwrap_or(Ipv4Addr::LOCALHOST),
            path: route.path,
            listener: route.listener,
            names: route.names,
            site_port: route.site_port?,
        })
    });
    let new = apply_kinds(new, kinds.mtproto, settings.as_ref())?;
    if kinds.web {
        Ok(new)
    } else {
        apply_kinds(&new, kinds.mtproto, None)
    }
}

/// The address of our vhost, as the old file has it.
fn public_address(telemt_toml: &str) -> Option<Ipv4Addr> {
    let doc = telemt_toml.parse::<toml::Value>().ok()?;
    let ours = list(doc.get("web"), "vhosts")
        .iter()
        .find(|vhost| vhost_is_ours(vhost))?;
    text(ours, "public_addr")?.rsplit_once(':')?.0.parse().ok()
}

// ── The link and the page Telegram opens ────────────────────────────────────────────────

fn secret_bytes(secret: &str) -> Option<Vec<u8>> {
    if !is_valid_hex_secret(secret) {
        return None;
    }
    (0..secret.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&secret[at..at + 2], 16).ok())
        .collect()
}

fn url_b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The link telemt prints into its own log at start; its API never returns it.
pub(crate) fn web_link(name: &str, path: &str, secret: &str) -> Option<String> {
    let mut packed = vec![0x70, 0xdd];
    packed.extend(secret_bytes(secret)?);
    Some(format!(
        "tg://webproxy?server={name}%2F{path}&secret={}",
        url_b64(&packed)
    ))
}

/// What Telegram adds to the address of the page to show that it knows the key.
pub(crate) fn capability(secret: &str, name: &str, path: &str) -> Option<String> {
    let mut key = vec![0xdd];
    key.extend(secret_bytes(secret)?);
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).ok()?;
    mac.update(format!("tdesktop-web-proxy-bridge-v2\n{name}\n{path}").as_bytes());
    Some(url_b64(&mac.finalize().into_bytes()))
}

// ── nginx ───────────────────────────────────────────────────────────────────────────────

const LOCATION: &str = r#"# Written by TrustTunnel Client Pro: the WEB proxy for Telegram inside the site.
# The path without the slash is a page that does not exist, like every other one.
location = /@PATH@ {
    try_files $uri $uri/ =404;
}
location ^~ /@PATH@/ {
    proxy_pass http://127.0.0.1:@LISTENER@;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $http_x_forwarded_for;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection $http_connection;
    proxy_connect_timeout 5s;
    proxy_send_timeout 65s;
    proxy_read_timeout 65s;
    proxy_request_buffering off;
    proxy_buffering off;
    proxy_next_upstream off;
    client_max_body_size 4m;
    # Any header here keeps the headers of the site out: telemt sends its own, and those of the
    # site it repeats come from the site.
    add_header X-Frame-Options "";
    # The address of the page holds a proof of the key.
    error_log /dev/null;
}
"#;

pub(crate) fn render_web_location(path: &str, listener: u16) -> String {
    LOCATION
        .replace("@PATH@", path)
        .replace("@LISTENER@", &listener.to_string())
}

/// The site's file with the line that lets the path in. A file of 3.3.0 does not have it. It is
/// put behind `root`; the rest of the file stays, because an older app drew other addresses into
/// it. A file somebody rebuilt by hand is refused.
pub(crate) fn with_site_parts(conf: &str) -> Result<String, &'static str> {
    let lines = |wanted: &dyn Fn(&str) -> bool| conf.lines().filter(|l| wanted(l.trim())).count();
    if lines(&|line| line == SITE_PARTS_LINE.trim()) == 1 {
        return Ok(conf.to_string());
    }
    let is_root = |line: &str| line.starts_with("root ") && line.ends_with(';');
    if lines(&|line| line == "server {") != 1 || lines(&is_root) != 1 {
        return Err("WEB_SITE_CHANGED");
    }
    let mut out = String::new();
    for line in conf.split_inclusive('\n') {
        out.push_str(line);
        if is_root(line.trim()) {
            if !line.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(SITE_PARTS_LINE);
            out.push('\n');
        }
    }
    Ok(out)
}

// ── What the server says ────────────────────────────────────────────────────────────────

/// One root shell that only reads. The answer holds the key, so it is run quietly. The part of
/// the site comes first: its reader takes everything up to the last `VPN_END`.
pub(crate) fn build_web_probe() -> String {
    let site = build_camouflage_probe("");
    format!(
        r#"{site}
b() {{ [ -f "$1" ] && printf '%s=%s\n' "$2" "$(base64 < "$1" | tr -d '\n')"; }}
echo "MACHINE=$(uname -m 2>/dev/null)"
echo "PROGRAM=$({ENDPOINT_DIR}/trusttunnel_endpoint --version 2>/dev/null | head -n 1)"
if [ -f {MTPROTO_MARKER_PATH} ] || [ -f {LEGACY_MTPROTO_MARKER_PATH} ]; then echo PROXY_IS_OURS; fi
systemctl is-active --quiet telemt 2>/dev/null && echo PROXY_RUNS
systemctl is-active --quiet trusttunnel 2>/dev/null && echo VPN_RUNS
[ -s {KINDS_CHANGE_DIR}/pending ] && echo KINDS_PENDING
b {TELEMT_TOML} PROXY
b {ENDPOINT_DIR}/hosts.toml HOSTS
b {ENDPOINT_DIR}/vpn.toml VPN
b {MAIN_RELAY_STATE} RELAY
b {NGINX_CONF_PATH} SITE
b {WEB_LOCATION_CONF} LOCATION
b {WEB_DECOY_CONF} DECOY
echo "SRC4=$(ip -4 route get 1.1.1.1 2>/dev/null | head -n 1 | sed -n 's/.* src \([0-9.]*\).*/\1/p')"
echo "PORTS=$(ss -ltnp 2>/dev/null | awk 'NR > 1 && !index($0, "((\"telemt\"") {{ sub(".*[:.]", "", $4); print $4 }}' | sort -un | tr '\n' ' ')""#
    )
}

/// Everything the app has to know about the server before it offers or changes a kind. It holds
/// the key of the proxy, so it has no `Debug`.
#[derive(Clone, Default)]
pub(crate) struct WebProbe {
    pub(crate) site: CamouflageProbe,
    pub(crate) machine: String,
    pub(crate) program: Option<ServerVersion>,
    pub(crate) proxy_is_ours: bool,
    pub(crate) proxy_runs: bool,
    pub(crate) vpn_runs: bool,
    /// The server lost power in the middle of a change of the kinds.
    pub(crate) unfinished: bool,
    pub(crate) proxy_toml: Option<String>,
    pub(crate) hosts_toml: String,
    pub(crate) vpn_toml: String,
    pub(crate) relay: Option<RelayState>,
    pub(crate) site_conf: Option<String>,
    pub(crate) location: Option<String>,
    pub(crate) decoy: Option<String>,
    pub(crate) source_v4: Option<Ipv4Addr>,
    /// Ports somebody else than telemt listens on.
    pub(crate) busy_ports: Vec<u16>,
}

pub(crate) fn parse_web_probe(out: &str) -> Result<WebProbe, String> {
    let own = out
        .rsplit_once("VPN_END")
        .map(|(_, own)| own)
        .filter(|_| is_complete(out))
        .ok_or("WEB_CHECK_FAILED")?;
    let file = |key: &str| value(own, key).and_then(unb64);
    Ok(WebProbe {
        site: parse_camouflage_probe(out),
        machine: value(own, "MACHINE").unwrap_or_default().to_string(),
        program: value(own, "PROGRAM").and_then(ServerVersion::parse),
        proxy_is_ours: has(own, "PROXY_IS_OURS"),
        proxy_runs: has(own, "PROXY_RUNS"),
        vpn_runs: has(own, "VPN_RUNS"),
        unfinished: has(own, "KINDS_PENDING"),
        proxy_toml: file("PROXY"),
        hosts_toml: file("HOSTS").unwrap_or_default(),
        vpn_toml: file("VPN").unwrap_or_default(),
        relay: file("RELAY").as_deref().and_then(parse_state),
        site_conf: file("SITE"),
        location: file("LOCATION"),
        decoy: file("DECOY"),
        source_v4: value(own, "SRC4").and_then(|ip| ip.parse().ok()),
        busy_ports: value(own, "PORTS")
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|port| port.parse().ok())
            .collect(),
    })
}

impl WebProbe {
    /// The names a WEB link may carry: the server's own domain first, then the relay's when the
    /// relay is set up, listens where Telegram asks and the server answers under its name.
    pub(crate) fn names(&self) -> Vec<String> {
        let Some(main) = main_name(&self.hosts_toml)
            .ok()
            .and_then(|main| normalize_relay_domain(&main.hostname).ok())
        else {
            return Vec::new();
        };
        let relay = self
            .relay
            .as_ref()
            .filter(|relay| relay.ready && relay.port == WEB_PORT)
            .map(|relay| relay.domain.clone())
            .filter(|name| *name != main && has_relay_host(&self.hosts_toml, name));
        std::iter::once(main).chain(relay).collect()
    }

    fn on_web_port(&self) -> bool {
        main_listen_port(&self.vpn_toml) == Ok(WEB_PORT)
    }

    /// A build of ours that carries WEB: the official program drops the headers it needs.
    fn program_fits(&self) -> bool {
        self.program.is_some_and(|installed| {
            installed.is_own()
                && ServerVersion::parse(WEB_SINCE)
                    .is_some_and(|first| !first.is_newer_than(installed))
        })
    }

    fn site_is_on(&self) -> bool {
        let view = derive_camouflage_view(&self.site, CertProbe::Unknown);
        view.status.starts_with("on_") && self.site_conf.is_some()
    }

    pub(crate) fn needs_program(&self) -> bool {
        !self.program_fits()
    }

    pub(crate) fn needs_site(&self) -> bool {
        !self.site_is_on()
    }

    /// A free loopback port for telemt's WEB listener; the one it had when nobody took it.
    fn listener(&self, route: Option<&WebRoute>, proxy_port: u16) -> Option<u16> {
        let free = |port: &u16| !self.busy_ports.contains(port) && *port != proxy_port;
        route
            .map(|route| route.listener)
            .filter(|port| *port >= 1024 && free(port))
            .or_else(|| (LISTENER_FIRST..=LISTENER_LAST).find(free))
    }

    /// The address strangers reach the server at, as far as it is known. telemt only uses it in a
    /// mode the app does not switch on, but wants to have one.
    fn address(&self, ssh_host: &str) -> Ipv4Addr {
        ssh_host
            .trim()
            .parse()
            .ok()
            .filter(|ip| is_public_v4(*ip))
            .or(self.source_v4)
            .unwrap_or(Ipv4Addr::LOCALHOST)
    }
}

/// Why WEB cannot be switched on here. Only what is certain counts: the last word has the check
/// at the end of the change.
pub(crate) fn web_block(probe: &WebProbe, cert: CertProbe) -> Option<&'static str> {
    if probe.names().is_empty() || cert == CertProbe::NotReal {
        return Some("no_domain");
    }
    // Strangers and Telegram come through the VPN's own port.
    if !probe.vpn_runs {
        return Some("vpn_stopped");
    }
    if !probe.on_web_port() {
        return Some("port");
    }
    if probe.needs_program() && !shipped_for(&probe.machine).contains(&OWN_VERSION) {
        return Some("processor");
    }
    match derive_camouflage_view(&probe.site, cert).status.as_str() {
        "manual" => return Some("own_site"),
        "pending" | "needs_restore" => return Some("site_busy"),
        "unavailable" => return Some("no_domain"),
        _ => {}
    }
    // Switching the site on again draws the app's own page: pages of the user would be gone.
    let own_pages = |mode: &Mode| matches!(mode, Mode::Custom);
    let broken = probe.needs_site();
    if broken
        && probe
            .site
            .state
            .as_ref()
            .is_some_and(|s| own_pages(&s.mode))
    {
        return Some("site_changed");
    }
    match &probe.site_conf {
        Some(conf) if !broken && with_site_parts(conf).is_err() => Some("site_changed"),
        _ => None,
    }
}

/// The code of a reason of [`web_block`]: the window has one text for both.
pub(crate) fn block_code(reason: &str) -> &'static str {
    match reason {
        "vpn_stopped" => "WEB_VPN_STOPPED",
        "port" => "WEB_PORT",
        "processor" => "WEB_PROCESSOR",
        "own_site" => "WEB_OWN_SITE",
        "site_busy" => "WEB_SITE_BUSY",
        "site_changed" => "WEB_SITE_CHANGED",
        _ => "WEB_NO_DOMAIN",
    }
}

/// WEB is on in the settings: what of it is gone, if anything.
fn web_lost(probe: &WebProbe, route: Option<&WebRoute>) -> Option<&'static str> {
    if !probe.on_web_port() {
        return Some("port");
    }
    let names = probe.names();
    let Some(main) = names.first() else {
        return Some("domain");
    };
    if route.is_some_and(|route| !route.names.contains(main)) {
        return Some("domain");
    }
    if probe.needs_program() {
        return Some("program");
    }
    if probe.needs_site() {
        return Some("site");
    }
    let whole = route.is_some_and(|route| {
        let line = |text: &Option<String>, wanted: String| {
            text.as_ref()
                .is_some_and(|text| text.lines().any(|line| line.trim().starts_with(&wanted)))
        };
        let site_port = probe.site_conf.as_deref().and_then(site_conf_port);
        line(&probe.location, format!("location ^~ /{}/ {{", route.path))
            && line(
                &probe.location,
                format!("proxy_pass http://127.0.0.1:{};", route.listener),
            )
            && line(&probe.site_conf, SITE_PARTS_LINE.trim().to_string())
            && site_port.is_some()
            && site_port == route.site_port
            && site_port.is_some_and(|port| {
                line(&probe.decoy, format!("listen {} ", web_decoy_origin(port)))
            })
    });
    (probe.unfinished || !whole).then_some("files")
}

/// The WEB part of what the window shows.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebView {
    pub on: bool,
    pub link: Option<String>,
    /// Why it cannot be switched on: `no_domain`, `vpn_stopped`, `port`, `processor`, `own_site`,
    /// `site_busy`, `site_changed`, or `unread` when the server gave no answer.
    pub block: Option<&'static str>,
    /// What switching it on would add: `program`, `site`.
    pub needs: Vec<&'static str>,
    /// It is on in the settings but does not work: `port`, `domain`, `program`, `site`, `files`.
    pub lost: Option<&'static str>,
}

impl WebView {
    pub(crate) fn unread() -> Self {
        Self {
            block: Some("unread"),
            ..Self::default()
        }
    }
}

impl WebProbe {
    /// Is the certificate worth asking for? It costs a request of its own, and only a WEB proxy
    /// that could be switched on depends on it.
    pub(crate) fn cert_matters(&self) -> bool {
        let view = self.view(CertProbe::Unknown);
        !view.on && view.block.is_none()
    }

    /// The kinds of the installed proxy; without one nothing is on.
    pub(crate) fn kinds(&self) -> (Kinds, Option<WebRoute>) {
        self.proxy_toml.as_deref().map_or(
            (
                Kinds {
                    mtproto: false,
                    web: false,
                },
                None,
            ),
            read_kinds,
        )
    }

    pub(crate) fn view(&self, cert: CertProbe) -> WebView {
        let (kinds, route) = self.kinds();
        let lost = kinds.web.then(|| web_lost(self, route.as_ref())).flatten();
        if kinds.web && lost.is_none() {
            return WebView {
                on: true,
                link: route.and_then(|route| self.link(&route)),
                ..WebView::default()
            };
        }
        let mut needs = Vec::new();
        if self.needs_program() {
            needs.push("program");
        }
        if self.needs_site() {
            needs.push("site");
        }
        WebView {
            block: web_block(self, cert),
            needs,
            lost,
            ..WebView::default()
        }
    }

    /// The relay's name when the server has a relay: it exists because the direct address may be
    /// cut off, and WEB goes through it.
    fn link(&self, route: &WebRoute) -> Option<String> {
        if !self.proxy_runs {
            return None;
        }
        let (_, secret) = parse_telemt_toml_minimal(self.proxy_toml.as_deref()?);
        let names = self.names();
        let name = names.iter().rfind(|name| route.names.contains(name))?;
        web_link(name, &route.path, &secret)
    }
}

// ── The change ──────────────────────────────────────────────────────────────────────────

/// One change of the kinds: the settings of telemt before and after, and the files of nginx.
pub(crate) struct KindsChange {
    old: String,
    new: String,
    port: u16,
    web: Option<WebFiles>,
}

struct WebFiles {
    site_old: String,
    site_new: String,
    location: String,
    decoy: String,
    site_port: u16,
    path: String,
    /// `host:443:address` for curl: the server asks itself.
    checks: Vec<(String, String, String)>,
}

impl KindsChange {
    /// The port of MTProto, which stays the same.
    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

/// Work the change out from what the server says now. For WEB the program and the site are there
/// already: the chain put them in place before.
pub(crate) fn plan_kinds(
    probe: &WebProbe,
    wanted: Kinds,
    ssh_host: &str,
) -> Result<KindsChange, String> {
    let old = probe.proxy_toml.clone().ok_or(CONFIG_ERROR)?;
    let (port, secret) = parse_telemt_toml_minimal(&old);
    if !wanted.web {
        let new = apply_kinds(&old, wanted.mtproto, None)?;
        return Ok(KindsChange {
            old,
            new,
            port,
            web: None,
        });
    }
    let (_, route) = probe.kinds();
    let site_old = probe.site_conf.clone().ok_or("WEB_SITE_CHANGED")?;
    let site_new = with_site_parts(&site_old)?;
    let settings = WebSettings {
        listener: probe
            .listener(route.as_ref(), port)
            .ok_or("WEB_START_FAILED")?,
        path: route.map_or_else(draw_web_path, |route| route.path),
        names: probe.names(),
        address: probe.address(ssh_host),
        site_port: site_conf_port(&site_old).ok_or("WEB_SITE_CHANGED")?,
    };
    let door = own_doors(&probe.vpn_toml)
        .map_err(|_| "WEB_CHECK_FAILED")?
        .first()
        .map(|door| match door.ip() {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        })
        .ok_or("WEB_CHECK_FAILED")?;
    let checks = settings
        .names
        .iter()
        .map(|name| {
            let proof = capability(&secret, name, &settings.path)?;
            Some((name.clone(), proof, format!("{name}:{WEB_PORT}:{door}")))
        })
        .collect::<Option<Vec<_>>>()
        .filter(|checks| !checks.is_empty())
        .ok_or(CONFIG_ERROR)?;
    Ok(KindsChange {
        new: apply_kinds(&old, wanted.mtproto, Some(&settings))?,
        old,
        port,
        web: Some(WebFiles {
            site_old,
            site_new,
            location: render_web_location(&settings.path, settings.listener),
            decoy: render_web_decoy(settings.site_port),
            site_port: settings.site_port,
            path: settings.path,
            checks,
        }),
    })
}

/// The common part: the lock, the copies of the last proven state, the way back.
const CHANGE_HEAD: &str = r#"trap '' HUP PIPE
umask 077
H=/var/lib/tt-mtproto
K=@CHANGE_DIR@
F=@TELEMT_TOML@
S=@SITE_CONF@
L=@LOCATION@
D=@DECOY@
OLD=@OLD_SUM@
NEW=@NEW_SUM@
mkdir -p "$H" 2>/dev/null
if ! { exec 9>>"$H/.kinds.lock"; } 2>/dev/null || ! flock -w 150 9; then echo KINDS_BUSY; exit 0; fi
sum() { sha256sum "$1" 2>/dev/null | cut -d' ' -f1; }
now=$(sum "$F")
if [ "$now" != "$OLD" ] && [ "$now" != "$NEW" ]; then echo KINDS_CHANGED_MEANWHILE; exit 0; fi
@SITE_GUARD@
# The copies of a change that lost its power in the middle are the last state that was proven; the
# files it left behind are not.
if [ -s "$K/pending" ] && [ -f "$K/telemt.toml" ] && { [ "$now" = "$(sum "$K/telemt.toml")" ] || [ "$now" = "$(cat "$K/pending")" ]; }; then
  :
else
  rm -rf "$K"
  if ! mkdir -p "$K" || ! cp -p "$F" "$K/telemt.toml" || { [ -f "$L" ] && ! cp -p "$L" "$K/location.conf"; } || { [ -f "$D" ] && ! cp -p "$D" "$K/decoy.conf"; }; then
    rm -rf "$K"
    echo KINDS_NOT_WRITTEN
    exit 0
  fi
fi
if ! printf '%s\n' "$NEW" > "$K/pending"; then rm -rf "$K"; echo KINDS_NOT_WRITTEN; exit 0; fi
site_changed=
nginx_changed=
put() {
  [ "$(sum "$1")" = "$2" ] && return 0
  t=$(mktemp "$1.XXXXXX") || return 1
  printf '%s' "$3" | base64 -d > "$t"
  if [ "$(sum "$t")" = "$2" ] && { [ ! -f "$1" ] || { chown --reference="$1" "$t" && chmod --reference="$1" "$t"; }; } && mv -f "$t" "$1"; then return 0; fi
  rm -f "$t"
  return 1
}
reload_nginx() { nginx -t >/dev/null 2>&1 && systemctl reload-or-restart nginx >/dev/null 2>&1; }
settled() {
  (
@SETTLE@
  ) | grep -qx TELEMT_SETTLED
}
start_proxy() {
  systemctl reset-failed telemt >/dev/null 2>&1
  systemctl restart telemt >/dev/null 2>&1
  settled
}
back() {
  if [ -f "$K/$2" ]; then cp -p "$K/$2" "$1.old" && mv -f "$1.old" "$1"; else rm -f "$1"; fi
}
give_back() {
  # An update or a new domain of the proxy removes the copies: what it wrote since then stays.
  if [ ! -f "$K/telemt.toml" ]; then echo KINDS_CHANGED_MEANWHILE; exit 0; fi
  bad=
  if [ -n "$site_changed" ]; then mv -f "$K/site.before" "$S" || bad=1; fi
  if [ -n "$nginx_changed" ]; then
    back "$L" location.conf || bad=1
    back "$D" decoy.conf || bad=1
    # The site may have moved since the copy was made. nginx does not start on a port of another
    # program.
    if [ -f "$D" ] && ! grep -qF "listen @DECOY_ORIGIN@ " "$D"; then rm -f "$L" "$D"; fi
    reload_nginx || bad=1
  fi
  if ! cmp -s "$K/telemt.toml" "$F"; then
    back "$F" telemt.toml || bad=1
    start_proxy || bad=1
  fi
  if [ -n "$bad" ]; then echo KINDS_RESTORE_FAILED; exit 0; fi
  rm -rf "$K"
  echo "KINDS_RESTORED=$1"
  exit 0
}
"#;

const CHANGE_NGINX: &str = r#"nginx_changed=1
if [ "$(sum "$S")" != "@SITE_NEW_SUM@" ]; then
  cp -p "$S" "$K/site.before" || give_back start
  site_changed=1
  put "$S" @SITE_NEW_SUM@ '@SITE_NEW@' || give_back start
fi
mkdir -p @PARTS_DIR@ || give_back start
put "$L" @LOCATION_SUM@ '@LOCATION_TEXT@' || give_back start
put "$D" @DECOY_SUM@ '@DECOY_TEXT@' || give_back start
reload_nginx || give_back start
"#;

const CHANGE_PROXY: &str = r#"if [ "$now" != "$NEW" ]; then
  put "$F" "$NEW" '@NEW@' || give_back start
  start_proxy || give_back start
elif ! systemctl is-active --quiet telemt; then
  start_proxy || give_back start
fi
"#;

/// The proof: the page Telegram opens, and a session of the WEB proxy with the token out of it,
/// through the front door of the server. telemt opens its WEB listener some seconds after the
/// start, so the check asks again for a while.
const CHANGE_CHECK: &str = r#"command -v curl >/dev/null 2>&1 || give_back check
C=$(mktemp -d) || give_back check
trap 'rm -rf "$C"' EXIT
printf '\020\000\000\000\000\000\000\001\001' > "$C/hello"
ask() {
  { printf 'silent\nnoproxy = "*"\nmax-time = 8\nurl = "%s"\nresolve = "%s"\n' "$1" "$2"; cat; } > "$C/ask"
  : > "$C/body"
  curl -K "$C/ask" -o "$C/body" -w '%{http_code}' 2>/dev/null
}
works() {
  [ "$(ask "https://$1/@PATH@/?bridge=$2" "$3" </dev/null)" = 200 ] || return 1
  for token in $(tr -c 'A-Za-z0-9_-' '\n' < "$C/body" | grep -E '^[A-Za-z0-9_-]{43}$' | grep -vxF -e "$2" | sort -u | head -n 8); do
    code=$(printf 'header = "Authorization: Bearer %s"\nheader = "Content-Type: application/octet-stream"\nheader = "Origin: https://%s"\ndata-binary = "@%s"\n' "$token" "$1" "$C/hello" | ask "https://$1/@PATH@/api/v1/session" "$3")
    if [ "$code" = 200 ] && [ "$(base64 < "$C/body" | tr -d '\n')" = EQAAAAAAAAA= ]; then return 0; fi
  done
  return 1
}
prove() {
  i=0
  began=$SECONDS
  until works "$@"; do
    i=$((i + 1))
    if [ "$i" -ge 40 ] || [ $((SECONDS - began)) -ge 90 ]; then give_back check; fi
    sleep 2
  done
}
"#;

/// The files of the WEB proxy leave the site. A reload that fails changes nothing for the site:
/// nginx goes on with the settings it has.
const FILES_REMOVAL: &str = r#"if [ -e @LOCATION@ ] || [ -e @DECOY@ ]; then
  rm -f @LOCATION@ @DECOY@
  rmdir @PARTS_DIR@ 2>/dev/null
  if command -v nginx >/dev/null 2>&1 && nginx -t >/dev/null 2>&1; then systemctl reload nginx >/dev/null 2>&1; fi
fi
"#;

/// Change the kinds in one run that does not need the app any more after it began. It can run
/// twice: a second run finds its own result, or the state from before it. `door` opens or closes
/// the port of MTProto in the firewall.
pub(crate) fn build_kinds_change(change: &KindsChange, door: &str) -> String {
    let mut script = String::from(CHANGE_HEAD);
    let guard = change.web.as_ref().map(|web| {
        format!(
            "site=$(sum \"$S\")\nif [ \"$site\" != {} ] && [ \"$site\" != {} ]; then echo KINDS_CHANGED_MEANWHILE; exit 0; fi\nif ! nginx -t >/dev/null 2>&1; then echo KINDS_NGINX_BROKEN; exit 0; fi",
            sha256(&web.site_old),
            sha256(&web.site_new),
        )
    });
    if let Some(web) = &change.web {
        script.push_str(
            &CHANGE_NGINX
                .replace("@SITE_NEW_SUM@", &sha256(&web.site_new))
                .replace("@SITE_NEW@", &b64(&web.site_new))
                .replace("@LOCATION_SUM@", &sha256(&web.location))
                .replace("@LOCATION_TEXT@", &b64(&web.location))
                .replace("@DECOY_SUM@", &sha256(&web.decoy))
                .replace("@DECOY_TEXT@", &b64(&web.decoy)),
        );
    }
    script.push_str(&CHANGE_PROXY.replace("@NEW@", &b64(&change.new)));
    match &change.web {
        Some(web) => {
            script.push_str(&CHANGE_CHECK.replace("@PATH@", &web.path));
            for (name, proof, door) in &web.checks {
                script.push_str(&format!("prove '{name}' '{proof}' '{door}'\n"));
            }
        }
        None => script.push_str(FILES_REMOVAL),
    }
    // The settings are proven: a firewall that says no does not undo them. What it says may find
    // nobody who listens any more.
    script.push_str(&format!("(\n{}\n) >/dev/null 2>&1\n", door.trim_end()));
    script.push_str("rm -rf \"$K\"\necho KINDS_APPLIED");
    script
        .replace("@SITE_GUARD@", &guard.unwrap_or_default())
        .replace("@CHANGE_DIR@", KINDS_CHANGE_DIR)
        .replace("@TELEMT_TOML@", TELEMT_TOML)
        .replace("@SITE_CONF@", NGINX_CONF_PATH)
        .replace("@LOCATION@", WEB_LOCATION_CONF)
        .replace("@DECOY@", WEB_DECOY_CONF)
        .replace("@PARTS_DIR@", SITE_PARTS_DIR)
        .replace("@OLD_SUM@", &sha256(&change.old))
        .replace("@NEW_SUM@", &sha256(&change.new))
        .replace("@SETTLE@", telemt_settle_body(Some(change.port)).trim_end())
        .replace(
            "@DECOY_ORIGIN@",
            &web_decoy_origin(change.web.as_ref().map_or(0, |web| web.site_port)),
        )
}

/// `<CODE>|restored` says that the server is back as it was.
pub(crate) fn parse_kinds_change(out: &str) -> Result<(), String> {
    if !is_complete(out) {
        return Err("WEB_CONNECTION_LOST".into());
    }
    if has(out, "KINDS_APPLIED") {
        return Ok(());
    }
    Err(match value(out, "KINDS_RESTORED") {
        Some("check") => "WEB_CHECK_FAILED|restored",
        Some(_) => "WEB_START_FAILED|restored",
        None if has(out, "KINDS_BUSY") => "WEB_BUSY",
        None if has(out, "KINDS_CHANGED_MEANWHILE") => "WEB_CHANGED_MEANWHILE",
        None if has(out, "KINDS_NGINX_BROKEN") => "WEB_NGINX_BROKEN",
        None if has(out, "KINDS_NOT_WRITTEN") => "WEB_START_FAILED|restored",
        None => "WEB_ROLLBACK_FAILED",
    }
    .into())
}

/// The proxy goes: what WEB left in the site goes with it, the site itself stays. For a script
/// that runs as root.
pub(crate) fn build_web_files_removal() -> String {
    format!("{FILES_REMOVAL}rm -rf {KINDS_CHANGE_DIR}\n")
        .replace("@LOCATION@", WEB_LOCATION_CONF)
        .replace("@DECOY@", WEB_DECOY_CONF)
        .replace("@PARTS_DIR@", SITE_PARTS_DIR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::server::root_script::wrap;
    use crate::ssh::server::script_harness::{HarnessRun, ScriptHarness};
    use crate::ssh::server::server_camouflage::{render_nginx_conf, CamouflageState, SiteConf};
    use crate::ssh::server::server_mtproto::{
        build_telemt_firewall_open, merge_telemt_toml, render_telemt_toml,
    };
    use crate::ssh::server::server_relay::{add_relay_host, render_state};

    const SECRET: &str = "000102030405060708090a0b0c0d0e0f";
    const PATH: &str = "a1b2c3d4e5f6g7h8i9j0";
    const MAIN: &str = "main.example.com";
    const RELAY: &str = "relay.example.net";

    const MTPROTO: Kinds = Kinds {
        mtproto: true,
        web: false,
    };
    const WEB: Kinds = Kinds {
        mtproto: false,
        web: true,
    };
    const BOTH: Kinds = Kinds {
        mtproto: true,
        web: true,
    };

    fn plain() -> String {
        render_telemt_toml(8443, SECRET, "www.example.org")
    }

    fn settings() -> WebSettings {
        WebSettings {
            path: PATH.into(),
            listener: 18080,
            names: vec![MAIN.into()],
            address: Ipv4Addr::new(203, 0, 113, 10),
            site_port: 8080,
        }
    }

    fn with(text: &str, kinds: Kinds) -> String {
        let web = settings();
        apply_kinds(text, kinds.mtproto, kinds.web.then_some(&web)).unwrap()
    }

    // ── telemt.toml ─────────────────────────────────────────────────────────────────

    #[test]
    fn a_server_that_never_had_web_keeps_its_file() {
        assert_eq!(read_kinds(&plain()), (MTPROTO, None));
        assert_eq!(with(&plain(), MTPROTO), plain());
        // A file nobody can read says nothing about WEB.
        assert_eq!(read_kinds("[server"), (MTPROTO, None));
    }

    #[test]
    fn what_was_written_is_read_back_from_every_state() {
        let route = WebRoute {
            path: PATH.into(),
            listener: 18080,
            names: vec![MAIN.into()],
            site_port: Some(8080),
        };
        for first in [MTPROTO, WEB, BOTH] {
            for second in [MTPROTO, WEB, BOTH] {
                let text = with(&with(&plain(), first), second);
                let (kinds, found) = read_kinds(&text);
                assert_eq!(kinds, second, "{first:?}, {second:?}: {text}");
                let had_web = first.web || second.web;
                assert_eq!(found, had_web.then(|| route.clone()), "{text}");
                assert_eq!(
                    parse_telemt_toml_minimal(&text),
                    (8443, SECRET.to_string()),
                    "the port and the key never move: {text}"
                );
                // The same change again changes nothing.
                assert_eq!(with(&text, second), text);
            }
        }
    }

    #[test]
    fn the_file_of_both_kinds_reads_like_one_a_person_wrote() {
        let added = with(&plain(), BOTH).replace(&plain(), "");
        assert_eq!(
            added,
            r#"
[[server.listeners]]
ip = "0.0.0.0"
port = 8443

[[server.listeners]]
ip = "::"
port = 8443

[[server.listeners]]
ip = "127.0.0.1"
port = 18080
transport = "web"
proxy_protocol = false
web_client_ip_source = "x_forwarded_for"
web_trusted_proxy_cidrs = ["127.0.0.1/32"]

[web]
enabled = true
carrier = "https"
carriers = ["websocket"]
carrier_learning = false

[web.limits]
max_sessions_per_ip = 128

[[web.vhosts]]
hosts = ["main.example.com"]
base_path = "a1b2c3d4e5f6g7h8i9j0"
public_addr = "203.0.113.10:443"

[web.vhosts.decoy]
mode = "http_upstream"
upstream = "http://127.0.0.2:8080"

[[web.vhosts.profiles]]
user = "trusttunnel"
secret_mode = "dd"
"#
        );
    }

    #[test]
    fn mtproto_that_is_off_listens_on_loopback_only() {
        let text = with(&plain(), WEB);
        let doc: toml::Value = text.parse().unwrap();
        let listeners = doc["server"]["listeners"].as_array().unwrap();
        assert_eq!(listeners.len(), 2, "{text}");
        assert!(listeners
            .iter()
            .all(|listener| listener["ip"].as_str() == Some("127.0.0.1")));
        assert!(listeners
            .iter()
            .any(|listener| listener["port"].as_integer() == Some(8443)));
    }

    #[test]
    fn what_somebody_wrote_by_hand_stays() {
        let text = plain().replace(
            "[access.users]\n",
            "[access.users] # the family\nmother = \"ffffffffffffffffffffffffffffffff\"\n",
        ) + r#"
[[server.listeners]]
ip = "198.51.100.7"
port = 8443
announce = "198.51.100.7" # the second address

[web]
enabled = false
carrier = "auto"

[web.limits]
max_sessions_per_ip = 3

[[web.vhosts]]
host = "other.example.com"
base_path = "mine"
profiles = [{ user = "mother", secret_mode = "plain" }]
"#;
        let both = with(&text, BOTH);
        for kept in [
            "# the family",
            "mother = \"ffffffffffffffffffffffffffffffff\"",
            "announce = \"198.51.100.7\" # the second address",
            "max_sessions_per_ip = 3",
            "host = \"other.example.com\"",
            "profiles = [{ user = \"mother\", secret_mode = \"plain\" }]",
        ] {
            assert!(both.contains(kept), "{kept} is gone: {both}");
        }
        assert!(!both.contains("ip = \"0.0.0.0\""), "{both}");
        assert!(!both.contains("max_sessions_per_ip = 128"), "{both}");
        assert_eq!(read_kinds(&both).0, BOTH);
        // MTProto that is switched off is not left open on any address.
        assert_eq!(read_kinds(&with(&both, WEB)).0, WEB);
        // On another port it stays beside the listeners the links lead to.
        let elsewhere = with(
            &text.replace(
                "ip = \"198.51.100.7\"\nport = 8443",
                "ip = \"198.51.100.7\"\nport = 9443",
            ),
            BOTH,
        );
        for ip in ["198.51.100.7", "0.0.0.0", "::"] {
            assert!(elsewhere.contains(&format!("ip = \"{ip}\"")), "{elsewhere}");
        }
    }

    #[test]
    fn a_vhost_with_our_key_or_our_name_is_replaced() {
        for by_hand in [
            "vhosts = [{ host = \"old.example.com\", base_path = \"old\", profiles = [{ user = \"trusttunnel\" }] }]\n",
            "[[web.vhosts]]\nhosts = [\"x.example.com\", \"MAIN.example.com\"]\n[[web.vhosts.profiles]]\nuser = \"mother\"\n",
            "[[web.vhosts]]\nhost = \"main.example.com\"\n[[web.vhosts.profiles]]\nuser = \"mother\"\n",
        ] {
            let text = with(&format!("{}\n[web]\nenabled = false\n{by_hand}", plain()), BOTH);
            let doc: toml::Value = text.parse().unwrap();
            assert_eq!(doc["web"]["vhosts"].as_array().unwrap().len(), 1, "{text}");
            assert_eq!(read_kinds(&text).1.unwrap().names, [MAIN]);
        }
    }

    #[test]
    fn listeners_written_inline_are_understood() {
        let text = plain().replace(
            "port = 8443\n",
            "port = 8443\nlisteners = [{ ip = \"0.0.0.0\", port = 8443 }]\n",
        );
        assert_eq!(read_kinds(&text), (MTPROTO, None));
        assert_eq!(read_kinds(&with(&text, WEB)).0, WEB);
        assert_eq!(read_kinds(&with(&text, BOTH)).0, BOTH);
        let empty = plain().replace("port = 8443\n", "port = 8443\nlisteners = []\n");
        assert_eq!(read_kinds(&with(&empty, BOTH)).0, BOTH);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_refused_without_a_word_of_it() {
        for text in [
            "trusttunnel = \"0001",
            "[access.users]\ntrusttunnel = \"0001\"\n",
            "[server]\nport = 8443\nlisteners = 5\n",
            "web = 7\n[server]\nport = 8443\n",
        ] {
            assert_eq!(
                apply_kinds(text, true, Some(&settings())),
                Err(CONFIG_ERROR.to_string()),
                "{text}"
            );
        }
    }

    /// The update of telemt merges the app's own keys into the file. The kinds are no part of
    /// them, so they stay, and the port of the proxy is still found first.
    #[test]
    fn an_update_of_the_proxy_keeps_the_kinds() {
        for kinds in [WEB, BOTH] {
            let text = with(&plain(), kinds);
            let merged = merge_telemt_toml(&text, 8443, SECRET, "www.example.org").unwrap();
            assert_eq!(read_kinds(&merged), read_kinds(&text));
            let server = merged.find("[server]\nport = 8443").unwrap();
            assert!(server < merged.find("[[server.listeners]]").unwrap());
        }
    }

    #[test]
    fn a_file_written_anew_gets_the_kinds_of_the_old_one() {
        let other_key = "f".repeat(32);
        let new = render_telemt_toml(9443, &other_key, "www.example.com");
        assert_eq!(carry_kinds(&plain(), &new).unwrap(), new);
        for kinds in [WEB, BOTH] {
            let carried = carry_kinds(&with(&plain(), kinds), &new).unwrap();
            assert_eq!(read_kinds(&carried), read_kinds(&with(&plain(), kinds)));
            assert_eq!(
                parse_telemt_toml_minimal(&carried),
                (9443, other_key.clone())
            );
            assert!(carried.contains("public_addr = \"203.0.113.10:443\""));
        }
        // The path of a WEB proxy that is off comes back with it later.
        let off = with(&with(&plain(), BOTH), MTPROTO);
        let carried = carry_kinds(&off, &new).unwrap();
        assert_eq!(read_kinds(&carried), read_kinds(&off));
        assert!(read_kinds(&carried).1.is_some());
    }

    // ── Link, path, nginx ───────────────────────────────────────────────────────────

    /// The link is the one telemt 3.5.17 prints, the proof is the one it accepts: both forms were
    /// tried against the real program with keys of their own.
    #[test]
    fn the_link_and_the_proof_have_the_form_telegram_knows() {
        assert_eq!(
            web_link("proxy.example.com", PATH, SECRET).unwrap(),
            "tg://webproxy?server=proxy.example.com%2Fa1b2c3d4e5f6g7h8i9j0&secret=cN0AAQIDBAUGBwgJCgsMDQ4P"
        );
        assert_eq!(
            capability(SECRET, "proxy.example.com", PATH).unwrap(),
            "GH0NS0OsRwfzc2xkmiLNbf8CxyJGUWivjMlih7YIF4E"
        );
        for bad in ["", "xyz", "00 1", &"g".repeat(32)] {
            assert_eq!(web_link(MAIN, PATH, bad), None);
            assert_eq!(capability(bad, MAIN, PATH), None);
        }
    }

    #[test]
    fn a_path_from_the_server_passes_the_same_check_as_a_drawn_one() {
        let (one, two) = (draw_web_path(), draw_web_path());
        assert!(one.len() == 20 && is_web_path(&one) && one != two);
        for good in ["a", "Telegram-web_2"] {
            assert!(is_web_path(good));
        }
        for bad in [
            "",
            "-a",
            "_a",
            "a/b",
            "a b",
            "a;b",
            "a'b",
            "a$b",
            "{",
            "ё",
            &"a".repeat(65),
        ] {
            assert!(!is_web_path(bad), "{bad}");
            let text = with(&plain(), BOTH).replace(PATH, bad);
            assert_eq!(read_kinds(&text).1, None, "{bad}");
        }
    }

    #[test]
    fn the_site_lets_the_path_in_and_keeps_the_rest_of_its_file() {
        let new = render_nginx_conf(&SiteConf::Custom, 8080);
        assert_eq!(with_site_parts(&new).unwrap(), new);
        // The site of 3.3.0 does not have the line yet.
        let old = new.replace(&format!("{SITE_PARTS_LINE}\n\n"), "");
        let changed = with_site_parts(&old).unwrap();
        assert_eq!(changed.replace(&format!("{SITE_PARTS_LINE}\n"), ""), old);
        assert!(changed.contains(&format!("root /var/www/tt-site;\n{SITE_PARTS_LINE}\n")));
        assert_eq!(with_site_parts(&changed).unwrap(), changed);
        for by_hand in [
            String::new(),
            old.replace("root /var/www/tt-site;", ""),
            format!("{old}{old}"),
            old.replace("location / {", "location / {\n root /srv;"),
        ] {
            assert_eq!(with_site_parts(&by_hand), Err("WEB_SITE_CHANGED"));
        }
    }

    #[test]
    fn the_location_names_the_path_and_the_listener_only_where_they_belong() {
        let text = render_web_location(PATH, 18085);
        assert!(!text.contains('@'));
        assert!(text.contains(&format!("location = /{PATH} {{\n    try_files")));
        assert!(text.contains(&format!(
            "location ^~ /{PATH}/ {{\n    proxy_pass http://127.0.0.1:18085;"
        )));
        // The query holds the proof of the key.
        assert!(text.contains("error_log /dev/null;"));
    }

    // ── What the window shows ───────────────────────────────────────────────────────

    fn hosts() -> String {
        format!("[[main_hosts]]\nhostname = \"{MAIN}\"\ncert_chain_path = \"/etc/letsencrypt/live/{MAIN}/fullchain.pem\"\nprivate_key_path = \"/etc/letsencrypt/live/{MAIN}/privkey.pem\"\n")
    }

    /// A server where WEB can be switched on right away.
    fn server() -> WebProbe {
        WebProbe {
            site: CamouflageProbe {
                state: Some(CamouflageState {
                    mode: Mode::Builtin,
                    seed: 7,
                    nginx_owned: true,
                    foreign_saved: false,
                }),
                rp_present: true,
                nginx_conf_present: true,
                hostname: Some(MAIN.into()),
                site_port: Some(8080),
                ..CamouflageProbe::default()
            },
            machine: "x86_64".into(),
            program: ServerVersion::parse(OWN_VERSION),
            proxy_is_ours: true,
            proxy_runs: true,
            vpn_runs: true,
            proxy_toml: Some(plain()),
            hosts_toml: hosts(),
            vpn_toml: "listen_address = \"[::]:443\"\n".into(),
            site_conf: Some(render_nginx_conf(&SiteConf::Custom, 8080)),
            source_v4: Some(Ipv4Addr::new(10, 0, 0, 5)),
            ..WebProbe::default()
        }
    }

    /// The same server with WEB on.
    fn serving() -> WebProbe {
        WebProbe {
            proxy_toml: Some(with(&plain(), BOTH)),
            location: Some(render_web_location(PATH, 18080)),
            decoy: Some(render_web_decoy(8080)),
            ..server()
        }
    }

    fn relay(ready: bool, port: u16) -> RelayState {
        RelayState {
            domain: RELAY.into(),
            address: "198.51.100.20".parse().unwrap(),
            port,
            ready,
            cert_issued: true,
        }
    }

    fn view(change: impl Fn(&mut WebProbe)) -> WebView {
        let mut probe = server();
        change(&mut probe);
        probe.view(CertProbe::Unknown)
    }

    #[test]
    fn a_ready_server_offers_web_and_needs_nothing() {
        assert_eq!(view(|_| {}), WebView::default());
        assert!(server().cert_matters());
        // The same before any proxy is there.
        assert_eq!(view(|probe| probe.proxy_toml = None), WebView::default());
    }

    #[test]
    fn what_is_missing_is_named_and_can_be_added() {
        assert_eq!(
            view(|probe| probe.program = ServerVersion::parse("1.3.1")).needs,
            ["program"]
        );
        assert_eq!(
            view(|probe| probe.program = ServerVersion::parse("1.3.1-mod.3")).needs,
            ["program"]
        );
        let bare = view(|probe| {
            probe.program = None;
            probe.site = CamouflageProbe {
                hostname: Some(MAIN.into()),
                ..CamouflageProbe::default()
            };
            probe.site_conf = None;
        });
        assert_eq!((bare.needs, bare.block), (vec!["program", "site"], None));
        // A later build of ours stays.
        assert!(
            view(|probe| probe.program = ServerVersion::parse(WEB_SINCE))
                .needs
                .is_empty(),
            "a later pin does not break a server that works"
        );
        assert!(
            view(|probe| probe.program = ServerVersion::parse("1.4.0-mod.1"))
                .needs
                .is_empty()
        );
        // The site's own switch says "on", but nginx has no file of it any more.
        assert_eq!(view(|probe| probe.site_conf = None).needs, ["site"]);
    }

    #[test]
    fn what_stands_in_the_way_is_named() {
        let block = |change: fn(&mut WebProbe)| {
            let reason = view(change).block;
            // A refused change says the same as the switch.
            if let Some(reason) = reason {
                assert_eq!(
                    block_code(reason),
                    format!("WEB_{}", reason.to_ascii_uppercase())
                );
            }
            reason
        };
        assert_eq!(
            block(|probe| probe.hosts_toml = String::new()),
            Some("no_domain")
        );
        assert_eq!(
            block(|probe| {
                probe.hosts_toml = hosts().replace(MAIN, "trusttunnel.local");
                probe.site = CamouflageProbe::default();
            }),
            Some("no_domain")
        );
        assert_eq!(block(|probe| probe.vpn_runs = false), Some("vpn_stopped"));
        assert_eq!(
            block(|probe| probe.vpn_toml = "listen_address = \"0.0.0.0:8443\"\n".into()),
            Some("port")
        );
        assert_eq!(
            block(|probe| {
                probe.machine = "aarch64".into();
                probe.program = ServerVersion::parse("1.3.1");
            }),
            Some("processor")
        );
        // Somebody built our program for that machine: it is there, so nothing is missing.
        assert_eq!(block(|probe| probe.machine = "aarch64".into()), None);
        assert_eq!(
            block(|probe| probe.site.state = None),
            Some("own_site"),
            "a site of the user is not replaced on the way"
        );
        use crate::ssh::server::server_camouflage::PendingChange;
        assert_eq!(
            block(|probe| probe.site.pending = PendingChange::InProgress),
            Some("site_busy")
        );
        assert_eq!(
            block(|probe| probe.site_conf = Some("server {\n}\n".into())),
            Some("site_changed")
        );
        // The pages of the user would be gone when the app draws the site again.
        assert_eq!(
            block(|probe| {
                probe.site_conf = None;
                probe.site.state.as_mut().unwrap().mode = Mode::Custom;
            }),
            Some("site_changed")
        );
        let mut probe = server();
        assert_eq!(probe.view(CertProbe::NotReal).block, Some("no_domain"));
        probe.vpn_toml = "listen_address = \"0.0.0.0:8443\"\n".into();
        assert!(!probe.cert_matters(), "a blocked server is not asked");
    }

    #[test]
    fn a_web_proxy_that_works_shows_its_link() {
        let shown = serving().view(CertProbe::Unknown);
        assert_eq!(
            shown,
            WebView {
                on: true,
                link: web_link(MAIN, PATH, SECRET),
                ..WebView::default()
            }
        );
        assert!(!serving().cert_matters());
        let stopped = WebProbe {
            proxy_runs: false,
            ..serving()
        };
        let shown = stopped.view(CertProbe::Unknown);
        assert!(shown.on && shown.link.is_none());
    }

    #[test]
    fn a_web_proxy_that_lost_a_part_says_which_one() {
        let lost = |change: fn(&mut WebProbe)| {
            let mut probe = serving();
            change(&mut probe);
            let view = probe.view(CertProbe::Unknown);
            assert!(!view.on && view.link.is_none());
            view.lost
        };
        assert_eq!(
            lost(|probe| probe.vpn_toml = "listen_address = \"[::]:8443\"\n".into()),
            Some("port")
        );
        assert_eq!(
            lost(|probe| probe.hosts_toml = hosts().replace(MAIN, "new.example.com")),
            Some("domain")
        );
        assert_eq!(
            lost(|probe| probe.program = ServerVersion::parse("1.3.1")),
            Some("program")
        );
        assert_eq!(lost(|probe| probe.site.rp_present = false), Some("site"));
        assert_eq!(lost(|probe| probe.site_conf = None), Some("site"));
        assert_eq!(lost(|probe| probe.location = None), Some("files"));
        assert_eq!(lost(|probe| probe.decoy = None), Some("files"));
        assert_eq!(
            lost(|probe| probe.location = Some(render_web_location(PATH, 18081))),
            Some("files")
        );
        assert_eq!(lost(|probe| probe.unfinished = true), Some("files"));
        assert_eq!(
            lost(|probe| {
                let conf = probe.site_conf.take().unwrap();
                probe.site_conf = Some(conf.replace(SITE_PARTS_LINE, ""));
            }),
            Some("files")
        );
        assert_eq!(
            lost(|probe| {
                // The site moved to another port.
                probe.site_conf = Some(render_nginx_conf(&SiteConf::Custom, 8081));
            }),
            Some("files")
        );
        // A later app may write the files with other words around the same facts.
        let mut probe = serving();
        probe.location = probe.location.map(|text| text.replace("65s", "120s"));
        assert!(probe.view(CertProbe::Unknown).on);
    }

    #[test]
    fn the_link_goes_through_a_relay_that_works() {
        let relayed = |state: RelayState, in_vhost: bool| {
            let mut probe = serving();
            probe.hosts_toml = add_relay_host(&hosts(), RELAY).unwrap();
            probe.relay = Some(state);
            let mut web = settings();
            if in_vhost {
                web.names.push(RELAY.into());
            }
            probe.proxy_toml = Some(apply_kinds(&plain(), true, Some(&web)).unwrap());
            probe
        };
        let link = |probe: WebProbe| probe.view(CertProbe::Unknown).link;
        let ready = relayed(relay(true, 443), true);
        assert_eq!(ready.names(), [MAIN, RELAY]);
        assert_eq!(link(ready), web_link(RELAY, PATH, SECRET));
        let main = web_link(MAIN, PATH, SECRET);
        // A relay the proxy does not know yet, one on another port and one that is not finished.
        assert_eq!(link(relayed(relay(true, 443), false)), main);
        assert_eq!(link(relayed(relay(true, 8443), true)), main);
        assert_eq!(link(relayed(relay(false, 443), true)), main);
        // The relay is gone: the server's own name still works.
        let gone = WebProbe {
            relay: None,
            ..relayed(relay(true, 443), true)
        };
        assert_eq!(link(gone), main);
    }

    #[test]
    fn the_answer_of_the_server_is_read_whole_or_not_at_all() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let proxy = with(&plain(), BOTH);
        h.write("/etc/telemt/telemt.toml", &proxy);
        h.write("/opt/trusttunnel/hosts.toml", &hosts());
        h.write(
            "/opt/trusttunnel/vpn.toml",
            "listen_address = \"[::]:443\"\n# PROXY=no\n",
        );
        h.write(
            "/opt/trusttunnel/relay/state",
            &render_state(&relay(true, 443)),
        );
        h.write(NGINX_CONF_PATH, "server {\n}\n");
        h.write("/var/lib/tt-mtproto/.tt-installed-mtproto", "");
        h.set_unit("telemt", true, true);
        h.set_ss("State Recv-Q Send-Q Local Peer Process\nLISTEN 0 128 0.0.0.0:22 0.0.0.0:* users:((\"sshd\",pid=1,fd=3))\nLISTEN 0 128 127.0.0.1:18080 0.0.0.0:* users:((\"telemt\",pid=2,fd=9))\nLISTEN 0 128 [::]:443 [::]:* users:((\"trusttunnel_end\",pid=3,fd=4))");
        let run = h.run(&wrap(&build_web_probe()));
        let probe = parse_web_probe(&run.stdout).unwrap();
        assert_eq!(probe.proxy_toml.as_deref(), Some(proxy.as_str()));
        assert_eq!(probe.hosts_toml, hosts());
        assert_eq!(probe.site_conf.as_deref(), Some("server {\n}\n"));
        assert_eq!(probe.relay, Some(relay(true, 443)));
        assert_eq!(probe.site.hostname.as_deref(), Some(MAIN));
        assert!(probe.proxy_runs && probe.proxy_is_ours && !probe.unfinished);
        assert!(!probe.vpn_runs, "the unit does not exist here");
        assert!(probe.location.is_none() && probe.decoy.is_none() && probe.program.is_none());
        assert_eq!(
            probe.busy_ports,
            [22, 443],
            "telemt's own port is free for it"
        );
        let cut = run.stdout.rsplit_once("TT_SCRIPT_END").unwrap().0;
        assert_eq!(
            parse_web_probe(cut).err().as_deref(),
            Some("WEB_CHECK_FAILED")
        );
    }

    // ── The change on the server ────────────────────────────────────────────────────

    const TOKEN: &str = "TTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTT";

    fn change(probe: &WebProbe, wanted: Kinds) -> KindsChange {
        plan_kinds(probe, wanted, "203.0.113.10").unwrap()
    }

    /// The server on disk, with a Telegram proxy that answers while telemt has WEB on and nginx
    /// has the location.
    fn on_disk(probe: &WebProbe) -> Option<ScriptHarness> {
        let h = ScriptHarness::new()?;
        h.enable_stub("nginx");
        h.write(TELEMT_TOML, probe.proxy_toml.as_deref().unwrap());
        for (path, text) in [
            (NGINX_CONF_PATH, &probe.site_conf),
            (WEB_LOCATION_CONF, &probe.location),
            (WEB_DECOY_CONF, &probe.decoy),
        ] {
            if let Some(text) = text {
                h.write(path, text);
            }
        }
        h.set_unit("telemt", true, true);
        h.set_ss("LISTEN 0 128 0.0.0.0:8443 0.0.0.0:* users:((\"telemt\",pid=2,fd=9))");
        let page = format!(
            "<html><body data-a=\"{}\" data-t=\"{TOKEN}\">",
            "a".repeat(44)
        );
        h.curl_answers(
            "/?bridge=",
            (TELEMT_TOML, "transport = \"web\""),
            200,
            page.as_bytes(),
        );
        h.curl_answers(
            &format!("Bearer {TOKEN}"),
            (WEB_LOCATION_CONF, "proxy_pass"),
            200,
            &[0x11, 0, 0, 0, 0, 0, 0, 0],
        );
        Some(h)
    }

    const DOOR: &str = "ufw allow 8443/tcp";

    fn run(h: &ScriptHarness, change: &KindsChange) -> (HarnessRun, Result<(), String>) {
        let door = build_telemt_firewall_open("", change.port());
        let run = h.run(&wrap(&build_kinds_change(change, &door)));
        let result = parse_kinds_change(&run.stdout);
        (run, result)
    }

    fn restarts(run: &HarnessRun) -> usize {
        run.calls
            .iter()
            .filter(|call| *call == "systemctl restart telemt")
            .count()
    }

    #[test]
    fn harness_web_is_switched_on_and_proven() {
        // The site of 3.3.0, without the line for the path.
        let mut probe = server();
        probe.site_conf = probe
            .site_conf
            .map(|conf| conf.replace(&format!("{SITE_PARTS_LINE}\n\n"), ""));
        let Some(h) = on_disk(&probe) else {
            return;
        };
        let change = change(&probe, BOTH);
        let (first, result) = run(&h, &change);
        assert_eq!(result, Ok(()), "{first:?}");
        assert_eq!(restarts(&first), 1);
        assert!(first.called("systemctl reload-or-restart nginx"));
        assert!(first.called(DOOR), "{first:?}");
        assert_eq!(h.read(TELEMT_TOML), change.new);
        let (kinds, route) = read_kinds(&h.read(TELEMT_TOML));
        let route = route.unwrap();
        assert_eq!(kinds, BOTH);
        assert_eq!(
            h.read(WEB_LOCATION_CONF),
            render_web_location(&route.path, 18080)
        );
        assert_eq!(h.read(WEB_DECOY_CONF), render_web_decoy(8080));
        assert!(h.read(NGINX_CONF_PATH).contains(SITE_PARTS_LINE));
        assert!(!h.exists(KINDS_CHANGE_DIR));
        // What the window would show now.
        let after = WebProbe {
            proxy_toml: h.try_read(TELEMT_TOML),
            site_conf: h.try_read(NGINX_CONF_PATH),
            location: h.try_read(WEB_LOCATION_CONF),
            decoy: h.try_read(WEB_DECOY_CONF),
            ..server()
        };
        assert!(after.view(CertProbe::Unknown).on);
        // Neither the key nor its proof was on a command line.
        let proof = capability(SECRET, MAIN, &route.path).unwrap();
        for call in &first.calls {
            for hidden in [SECRET, &proof, TOKEN, &route.path] {
                assert!(!call.contains(hidden), "{call}");
            }
        }
        // The answer of the first run may be lost: the second one finds its result and only
        // proves it again. A firewall that says no does not undo a proxy that works.
        h.fail("ufw", "allow");
        let (second, result) = run(&h, &change);
        assert_eq!(result, Ok(()), "{second:?}");
        assert_eq!(restarts(&second), 0);
        assert!(second.called(DOOR));
    }

    #[test]
    fn harness_a_check_that_fails_puts_everything_back() {
        let mut probe = server();
        probe.site_conf = probe
            .site_conf
            .map(|conf| conf.replace(&format!("{SITE_PARTS_LINE}\n\n"), ""));
        let Some(h) = on_disk(&probe) else {
            return;
        };
        // Telegram's token is refused.
        h.curl_answers("Bearer", (TELEMT_TOML, "port"), 403, b"no");
        let (out, result) = run(&h, &change(&probe, BOTH));
        assert_eq!(
            result,
            Err("WEB_CHECK_FAILED|restored".to_string()),
            "{out:?}"
        );
        assert!(!out.called(DOOR), "nothing changed");
        assert_eq!(h.read(TELEMT_TOML), plain());
        assert_eq!(h.try_read(NGINX_CONF_PATH), probe.site_conf);
        assert!(!h.exists(WEB_LOCATION_CONF) && !h.exists(WEB_DECOY_CONF));
        assert!(!h.exists(KINDS_CHANGE_DIR));
        assert_eq!(restarts(&out), 2);
    }

    #[test]
    fn harness_a_proxy_that_does_not_start_goes_back_to_the_old_settings() {
        let probe = serving();
        let Some(h) = on_disk(&probe) else {
            return;
        };
        // Only the old file has a listener for everybody.
        h.start_needs("telemt", TELEMT_TOML, "ip = \"0.0.0.0\"");
        let (out, result) = run(&h, &change(&probe, WEB));
        assert_eq!(
            result,
            Err("WEB_START_FAILED|restored".to_string()),
            "{out:?}"
        );
        assert_eq!(h.try_read(TELEMT_TOML), probe.proxy_toml);
        assert_eq!(h.try_read(WEB_LOCATION_CONF), probe.location);
        assert_eq!(restarts(&out), 2);
        assert!(!h.exists(KINDS_CHANGE_DIR));
        // telemt starts with neither text: that is said, and the copies stay.
        h.start_needs("telemt", TELEMT_TOML, "in no file");
        let (out, result) = run(&h, &change(&probe, MTPROTO));
        assert_eq!(result, Err("WEB_ROLLBACK_FAILED".to_string()), "{out:?}");
        assert!(h.exists(&format!("{KINDS_CHANGE_DIR}/pending")));
        assert_eq!(h.try_read(TELEMT_TOML), probe.proxy_toml);
        // The next run starts from the state that was proven, and telemt starts again.
        h.start_needs("telemt", TELEMT_TOML, "[server]");
        let (out, result) = run(&h, &change(&probe, MTPROTO));
        assert_eq!(result, Ok(()), "{out:?}");
        assert_eq!(read_kinds(&h.read(TELEMT_TOML)).0, MTPROTO);
        // WEB left the site.
        assert!(!h.exists(WEB_LOCATION_CONF) && !h.exists(WEB_DECOY_CONF));
        assert!(h.exists(NGINX_CONF_PATH));
        assert!(!h.exists(KINDS_CHANGE_DIR));
    }

    #[test]
    fn harness_a_change_that_lost_its_power_goes_back_to_what_was_proven() {
        let Some(h) = on_disk(&server()) else {
            return;
        };
        // The power went after the files were written: the new text is there, unproven.
        let first = change(&server(), BOTH);
        h.write(TELEMT_TOML, &first.new);
        h.write(WEB_LOCATION_CONF, "half\n");
        h.write(&format!("{KINDS_CHANGE_DIR}/telemt.toml"), &plain());
        h.write(
            &format!("{KINDS_CHANGE_DIR}/pending"),
            &format!("{}\n", sha256(&first.new)),
        );
        let found = WebProbe {
            proxy_toml: Some(first.new.clone()),
            unfinished: true,
            location: Some("half\n".into()),
            ..server()
        };
        assert_eq!(found.view(CertProbe::Unknown).lost, Some("files"));
        h.curl_answers("Bearer", (TELEMT_TOML, "port"), 403, b"no");
        let (out, result) = run(&h, &change(&found, BOTH));
        assert_eq!(
            result,
            Err("WEB_CHECK_FAILED|restored".to_string()),
            "{out:?}"
        );
        assert_eq!(h.read(TELEMT_TOML), plain());
        assert!(!h.exists(WEB_LOCATION_CONF) && !h.exists(WEB_DECOY_CONF));
    }

    #[test]
    fn harness_settings_somebody_wrote_during_the_check_stay() {
        let probe = server();
        let Some(h) = on_disk(&probe) else {
            return;
        };
        h.curl_answers("Bearer", (TELEMT_TOML, "port"), 403, b"no");
        let change = change(&probe, BOTH);
        let script = build_kinds_change(&change, DOOR).replace("prove '", "rm -rf \"$K\"\nprove '");
        assert!(script.contains("rm -rf \"$K\"\nprove"));
        let out = h.run(&wrap(&script));
        assert_eq!(
            parse_kinds_change(&out.stdout),
            Err("WEB_CHANGED_MEANWHILE".to_string()),
            "{out:?}"
        );
        assert_eq!(h.read(TELEMT_TOML), change.new);
        assert!(h.exists(WEB_LOCATION_CONF) && h.exists(WEB_DECOY_CONF));
        assert_eq!(restarts(&out), 1);
    }

    #[test]
    fn harness_files_somebody_changed_meanwhile_are_left_alone() {
        let probe = server();
        let Some(h) = on_disk(&probe) else {
            return;
        };
        let change = change(&probe, BOTH);
        for (path, other) in [
            (TELEMT_TOML, "[server]\nport = 1\n"),
            (NGINX_CONF_PATH, "server {}\n"),
        ] {
            let was = h.read(path);
            h.write(path, other);
            let (out, result) = run(&h, &change);
            assert_eq!(
                result,
                Err("WEB_CHANGED_MEANWHILE".to_string()),
                "{path}: {out:?}"
            );
            assert_eq!(h.read(path), other);
            assert!(!h.exists(KINDS_CHANGE_DIR) && !h.exists(WEB_LOCATION_CONF));
            assert_eq!(restarts(&out), 0);
            h.write(path, &was);
        }
        // An nginx that refuses its own settings would refuse ours too, and the way back.
        h.fail("nginx", "-t");
        let (out, result) = run(&h, &change);
        assert_eq!(result, Err("WEB_NGINX_BROKEN".to_string()), "{out:?}");
        assert_eq!(h.read(TELEMT_TOML), plain());
    }

    #[test]
    fn harness_a_site_file_nginx_refuses_comes_back() {
        let probe = server();
        let Some(h) = on_disk(&probe) else {
            return;
        };
        h.fail_while_exists("nginx", WEB_DECOY_CONF);
        let (out, result) = run(&h, &change(&probe, BOTH));
        assert_eq!(
            result,
            Err("WEB_START_FAILED|restored".to_string()),
            "{out:?}"
        );
        assert_eq!(restarts(&out), 0, "telemt was not touched");
        assert_eq!(h.read(TELEMT_TOML), plain());
        assert!(!h.exists(WEB_LOCATION_CONF) && !h.exists(WEB_DECOY_CONF));
    }

    #[test]
    fn harness_switching_web_off_needs_no_site_and_leaves_no_file() {
        // The site is gone already, and nginx with it.
        let probe = WebProbe {
            site_conf: None,
            ..serving()
        };
        let Some(h) = on_disk(&probe) else {
            return;
        };
        h.disable_stub("nginx");
        let (out, result) = run(&h, &change(&probe, MTPROTO));
        assert_eq!(result, Ok(()), "{out:?}");
        assert!(!h.exists(WEB_LOCATION_CONF) && !h.exists(WEB_DECOY_CONF));
        assert_eq!(read_kinds(&h.read(TELEMT_TOML)).0, MTPROTO);
        assert!(read_kinds(&h.read(TELEMT_TOML)).1.is_some());
        // The proxy itself goes: a second round finds nothing to do.
        for _ in 0..2 {
            let run = h.run(&build_web_files_removal());
            assert_eq!(run.status, 0, "{run:?}");
        }
        assert!(!h.exists(SITE_PARTS_DIR));
    }

    #[test]
    fn a_new_change_keeps_the_path_and_avoids_a_taken_port() {
        let mut probe = serving();
        let route = |probe: &WebProbe| {
            read_kinds(&change(probe, BOTH).new)
                .1
                .expect("a route after the change")
        };
        assert_eq!(route(&probe).path, PATH);
        assert_eq!(route(&probe).listener, 18080);
        probe.busy_ports = vec![18080, 18081];
        assert_eq!(route(&probe).path, PATH);
        assert_eq!(route(&probe).listener, 18082);
        probe.busy_ports = (LISTENER_FIRST..=LISTENER_LAST).collect();
        assert_eq!(
            plan_kinds(&probe, BOTH, "").err().as_deref(),
            Some("WEB_START_FAILED")
        );
        // The address strangers see: the one the app connects to when it is one.
        for (ssh_host, address) in [
            ("203.0.113.10", "10.0.0.5"),
            ("8.8.8.8", "8.8.8.8"),
            ("main.example.com", "10.0.0.5"),
        ] {
            let text = plan_kinds(&server(), BOTH, ssh_host).unwrap().new;
            assert!(
                text.contains(&format!("public_addr = \"{address}:443\"")),
                "{ssh_host}: {text}"
            );
        }
    }

    #[test]
    fn an_answer_that_was_cut_off_is_no_result() {
        for (out, code) in [
            ("KINDS_APPLIED\n", "WEB_CONNECTION_LOST"),
            ("KINDS_BUSY\nTT_SCRIPT_END\n", "WEB_BUSY"),
            (
                "KINDS_RESTORED=start\nTT_SCRIPT_END\n",
                "WEB_START_FAILED|restored",
            ),
            (
                "KINDS_RESTORE_FAILED\nTT_SCRIPT_END\n",
                "WEB_ROLLBACK_FAILED",
            ),
            ("TT_SCRIPT_END\n", "WEB_ROLLBACK_FAILED"),
        ] {
            assert_eq!(parse_kinds_change(out), Err(code.to_string()));
        }
        assert_eq!(parse_kinds_change("KINDS_APPLIED\nTT_SCRIPT_END\n"), Ok(()));
    }
}
