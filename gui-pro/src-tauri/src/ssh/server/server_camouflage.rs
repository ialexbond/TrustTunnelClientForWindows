//! Phase 39 (CAM-02) — pure script builders for the site camouflage.
//!
//! The endpoint answers strangers with a decoy sign-in page through its `[reverse_proxy]`
//! table; the page itself is served by an nginx that listens on loopback only. Everything
//! here is text generation and text parsing, so tests can prove the loopback binding, the
//! ownership gates and the verification rules without a server. The server pipeline
//! (39-09) composes these builders over SSH.
//!
//! Owner rules this module keeps (D-13, D-17, D-21, D-25):
//! - nothing new listens on a public interface or on port 80, so certificate renewals keep
//!   working;
//! - nginx is installed, and purged, only when no nginx package was there before;
//! - every check runs on the server against 127.0.0.1, never through the user's own VPN.

// The callers (the apply, toggle and uninstall pipeline) arrive in later Phase 39 plans.
#![allow(dead_code)]

use super::super::{
    detect_sudo, ended, exec_command_quiet, exec_with_stdin_quiet, SshHandler, SshParams,
};
use super::server_config::{restart_endpoint, ERR_VPN_TOML_RESTART_FAILED};
use super::server_security::read_vpn_port;
use crate::ssh::camouflage_site::{
    build_preview_srcdoc, render_site, validate_site_upload, SiteAnswers, MAX_UPLOAD_BYTES,
    SITE_TOO_BIG, SITE_UNREADABLE,
};
use crate::ssh::deploy::{
    connect_auth_failure_code, extract_reverse_proxy_block, has_reverse_proxy_table,
    remove_reverse_proxy_section, restore_reverse_proxy_block, reverse_proxy_loopback_port,
    set_reverse_proxy_section,
};
use russh::client;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::Emitter;

/// Folder with everything the app keeps about the site on the server.
pub(crate) const CAMOUFLAGE_DIR: &str = "/opt/trusttunnel/camouflage";
pub(crate) const CAMOUFLAGE_STATE_PATH: &str = "/opt/trusttunnel/camouflage/state";
/// Copy of `vpn.toml` taken before the site was switched on; the way back.
pub(crate) const CAMOUFLAGE_VPN_BACKUP: &str = "/opt/trusttunnel/camouflage/vpn.toml.pre-site";
/// An administrator's own `[reverse_proxy]` block, saved verbatim before ours replaced it.
pub(crate) const CAMOUFLAGE_FOREIGN_BACKUP: &str =
    "/opt/trusttunnel/camouflage/foreign-reverse-proxy.bak";
pub(crate) const CAMOUFLAGE_RESTORE_SCRIPT: &str = "/opt/trusttunnel/camouflage/restore.sh";
/// What the unfinished change recorded about the server before it started (`site_existed=0|1`).
pub(crate) const CAMOUFLAGE_CHANGE_RECORD: &str = "/opt/trusttunnel/camouflage/change";
/// Written when a change is verified, before its saved copy goes; a copy found together with
/// this marker is a leftover of a finished change and is never restored.
pub(crate) const CAMOUFLAGE_CHANGE_DONE: &str = "/opt/trusttunnel/camouflage/change.done";
/// Written by a restore that put the original `vpn.toml` back (proved by `cmp`). It lets a
/// second run tell "already restored" from "never saved"; the next change's backup clears it.
pub(crate) const CAMOUFLAGE_RESTORED_MARK: &str = "/opt/trusttunnel/camouflage/restored";
/// The lock file the guard's restore and the app's `vpn.toml` write both take (`flock`), so a
/// restore can never run between the write's checks and the write itself.
pub(crate) const CAMOUFLAGE_LOCK: &str = "/opt/trusttunnel/camouflage/.lock";
/// Ownership proof for the nginx package: written only when the app installed it.
pub(crate) const NGINX_MARKER_PATH: &str = "/opt/trusttunnel/.tt-installed-nginx";
pub(crate) const NGINX_CONF_PATH: &str = "/etc/nginx/conf.d/tt-camouflage.conf";
pub(crate) const SITE_ROOT: &str = "/var/www/tt-site";
/// Locations other parts of the app put into the site. nginx takes a missing folder for an empty
/// one.
pub(crate) const SITE_PARTS_DIR: &str = "/etc/nginx/tt-site.d";
pub(crate) const SITE_PARTS_LINE: &str = "    include /etc/nginx/tt-site.d/*.conf;";
/// What telemt shows to a stranger who asks for the path of the WEB proxy: the same site on
/// another loopback address.
pub(crate) const WEB_DECOY_CONF: &str = "/etc/nginx/conf.d/tt-web-proxy.conf";
/// The loopback ports the page server may take, the first free one from the bottom. Owner,
/// 2026-11-14: a server where another program already held 8080 (a hand-made site left from a
/// test) refused the camouflage with «порт занят», and the user had no way to fix it from the
/// app. The port is internal (loopback, reached only through the endpoint on the VPN port), so
/// the next free one serves just as well and the other program is never touched.
pub(crate) const SITE_PORT_FIRST: u16 = 8080;
pub(crate) const SITE_PORT_LAST: u16 = 8099;

/// Where the endpoint's `[reverse_proxy]` points: loopback only.
pub(crate) fn site_origin(port: u16) -> String {
    format!("127.0.0.1:{port}")
}
/// Transient systemd unit of the dead-man rollback guard.
pub(crate) const GUARD_UNIT: &str = "tt-camouflage-guard";
pub(crate) const GUARD_SECONDS: u32 = 240;

/// What the nginx server block serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SiteConf {
    /// The generated sign-in site, with the answers its script asks for.
    Builtin(SiteAnswers),
    /// A user's own static site: no API locations.
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Mode {
    Builtin,
    Custom,
}

/// The app's non-secret record of what it set up (the server-side `state` file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CamouflageState {
    pub(crate) mode: Mode,
    pub(crate) seed: u64,
    pub(crate) nginx_owned: bool,
    pub(crate) foreign_saved: bool,
}

/// Whether the domain's certificate is a real one (D-25).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CertProbe {
    Real,
    NotReal,
    Unknown,
}

/// Whether a site change is unfinished on the server (CAM-WR-05): the saved copy of the
/// original `vpn.toml` exists only while a change is unfinished.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PendingChange {
    /// No saved copy: nothing is unfinished.
    #[default]
    None,
    /// A saved copy next to a done marker: a leftover of a finished change, cleared and never
    /// restored.
    Finished,
    /// An unfinished change whose guard timer is still running.
    InProgress,
    /// An unfinished change and no guard: the restore could not be confirmed.
    Unfinished,
}

/// What the cheap probe found on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CamouflageProbe {
    pub(crate) state: Option<CamouflageState>,
    pub(crate) rp_present: bool,
    /// The answer the server's own `vpn.toml` gives an unauthenticated CONNECT (403, 404, 405 or
    /// 407); every check expects this one.
    pub(crate) connect_code: u16,
    pub(crate) nginx_conf_present: bool,
    pub(crate) hostname: Option<String>,
    pub(crate) pending: PendingChange,
    /// The loopback port `[reverse_proxy]` forwards to (`127.0.0.1:<port>`), when it has that
    /// shape: the port the running site is served on.
    pub(crate) site_port: Option<u16>,
}

impl Default for CamouflageProbe {
    fn default() -> Self {
        Self {
            state: None,
            rp_present: false,
            connect_code: DEFAULT_CONNECT_CODE,
            nginx_conf_present: false,
            hostname: None,
            pending: PendingChange::None,
            site_port: None,
        }
    }
}

/// The port a page swap keeps (deep review 2026-11-14): the one the endpoint forwards to, else
/// the one our nginx conf names; never a guess. A guessed port that another program holds would
/// leave a conf nginx cannot start with after its next restart, together with every other site.
pub(crate) fn swap_site_port(probe: &CamouflageProbe, preflight: &SitePreflight) -> Option<u16> {
    probe.site_port.or(match preflight.site_port {
        SitePort::Ours(port) => Some(port),
        SitePort::Free(_) | SitePort::Busy => None,
    })
}

/// The CONNECT answer the endpoint gives when `vpn.toml` does not name another one.
pub(crate) const DEFAULT_CONNECT_CODE: u16 = 407;

/// The site row as the UI reads it.
/// `status` is one of `off | on_builtin | on_custom | manual | unavailable | broken | pending |
/// needs_restore`. `pending` is a change whose guard is still running; `needs_restore` is an
/// unfinished change whose restore was not confirmed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CamouflageStatus {
    pub status: String,
    pub domain: Option<String>,
    pub managed_by_us: bool,
}

// ── Hostname rule (D-25) ────────────────────────────────────────────────────────────────

/// The placeholder hostname the installer writes when the server has no real domain.
const NO_DOMAIN_PLACEHOLDER: &str = "trusttunnel.local";

/// Is `host` a real domain name that can carry a publicly trusted certificate?
///
/// Rejects an empty name, `trusttunnel.local`, IP addresses (also dotted digit strings such as
/// `10.0`) and anything outside the domain whitelist. The same rule guards every hostname that
/// reaches a `curl` command line, so a name read from the server cannot inject shell text.
pub(crate) fn validate_camouflage_host(host: &str) -> Result<(), String> {
    crate::ssh::sanitize::validate_tls_domain(host)?;
    if host.eq_ignore_ascii_case(NO_DOMAIN_PLACEHOLDER) {
        return Err("host is the installer placeholder, not a real domain".into());
    }
    if host.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return Err("host must be a domain name, not an IP address".into());
    }
    if host
        .split('.')
        .any(|label| label.is_empty() || label.starts_with('-') || label.ends_with('-'))
    {
        return Err("host has an empty or malformed label".into());
    }
    Ok(())
}

// ── nginx server block (D-13) ───────────────────────────────────────────────────────────

/// Shared head of the server block. The origin, root and every hardening line are fixed text,
/// so no input can move the listener off loopback or onto port 80.
const NGINX_HEAD: &str = r#"# Site shown to visitors who open the server domain without the VPN.
# Loopback only: the endpoint serves it on the VPN port through [reverse_proxy], and
# port 80 stays free for certificate renewals.
server {
    listen @ORIGIN@ default_server;
    server_name _;
    root @ROOT@;
    index index.html;

    # A redirect names the path only: the endpoint passes it on as it is, and an absolute one would
    # show the loopback port. Each request comes on a connection of its own, so nothing is kept open.
    absolute_redirect off;
    keepalive_timeout 0;
    server_tokens off;
    access_log off;
    error_log /var/log/nginx/tt-camouflage-error.log warn;
    client_max_body_size 16k;

    add_header X-Content-Type-Options nosniff always;
    add_header Referrer-Policy same-origin always;
    add_header X-Frame-Options DENY always;

@PARTS@"#;

/// Locations of the generated site: a status answer and a sign-in endpoint that refuses every
/// attempt and discards the body unread. The addresses and the answers differ on every server.
const NGINX_BUILTIN_LOCATIONS: &str = r#"    location = @HEALTH_PATH@ {
        default_type application/json;
        add_header Cache-Control no-store always;
        return 200 '@HEALTH@';
    }

    location = @SESSION_PATH@ {
        default_type application/json;
        add_header Cache-Control no-store always;
        if ($request_method != POST) {
            return 405 '@METHOD@';
        }
        return 401 '@REFUSED@';
    }

    location /@ASSETS@/ {
        expires @ASSETS_AGE@;
    }

"#;

const NGINX_TAIL: &str = r#"    location / {
        try_files $uri $uri/ =404;
    }

    error_page 404 /404.html;
    location = /404.html {
        internal;
    }
}
"#;

/// Body served when the variant's health JSON cannot be embedded safely.
const FALLBACK_HEALTH_JSON: &str = r#"{"status":"ok"}"#;

/// An answer may sit inside an nginx single-quoted string only when it has nothing nginx would
/// interpret: no quote, backslash, `$`, brace-breaking newline or control character.
fn answer_is_embeddable(body: &str) -> bool {
    !body.is_empty()
        && body.len() <= 200
        && body.starts_with('{')
        && body.ends_with('}')
        && body
            .chars()
            .all(|c| c.is_ascii() && !c.is_ascii_control() && !matches!(c, '\'' | '\\' | '$' | ';'))
}

pub(crate) fn render_nginx_conf(site: &SiteConf, port: u16) -> String {
    let mut conf = String::from(NGINX_HEAD);
    if let SiteConf::Builtin(answers) = site {
        // The other answers are fixed text of the renderer; this one carries the drawn version.
        let health = if answer_is_embeddable(&answers.health_json) {
            answers.health_json.as_str()
        } else {
            FALLBACK_HEALTH_JSON
        };
        conf.push_str(
            &NGINX_BUILTIN_LOCATIONS
                .replace("@HEALTH_PATH@", answers.health_path)
                .replace("@HEALTH@", health)
                .replace("@SESSION_PATH@", answers.session_path)
                .replace("@METHOD@", answers.method_json)
                .replace("@REFUSED@", answers.refused_json)
                .replace("@ASSETS@", answers.assets_dir)
                .replace("@ASSETS_AGE@", answers.assets_age),
        );
    }
    conf.push_str(NGINX_TAIL);
    conf.replace("@ORIGIN@", &site_origin(port))
        .replace("@ROOT@", SITE_ROOT)
        .replace("@PARTS@", &format!("{SITE_PARTS_LINE}\n\n"))
}

/// The site once more for telemt, so that an answer from there and one of the site itself are the
/// same to the last header. The generated locations are left out: under the path of the WEB proxy
/// every page is an unknown one.
pub(crate) fn render_web_decoy(port: u16) -> String {
    format!("{NGINX_HEAD}{NGINX_TAIL}")
        .replace("@ORIGIN@", &web_decoy_origin(port))
        .replace("@ROOT@", SITE_ROOT)
        .replace("@PARTS@", "")
}

pub(crate) fn web_decoy_origin(port: u16) -> String {
    format!("127.0.0.2:{port}")
}

/// The loopback port a conf of the app listens on.
pub(crate) fn site_conf_port(conf: &str) -> Option<u16> {
    conf.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("listen 127.0.0.1:")?;
        rest.split([' ', ';']).next()?.parse().ok()
    })
}

// ── State file ──────────────────────────────────────────────────────────────────────────

fn flag(on: bool) -> char {
    if on {
        '1'
    } else {
        '0'
    }
}

/// The server-side state file. Fixed tokens and a fixed-width hex seed only: nothing the user
/// typed and nothing secret (D-29).
pub(crate) fn render_camouflage_state(
    mode: Mode,
    seed: u64,
    nginx_owned: bool,
    foreign_saved: bool,
) -> String {
    let mode = match mode {
        Mode::Builtin => "builtin",
        Mode::Custom => "custom",
    };
    format!(
        "schema=1\nmode={mode}\nseed={seed:016x}\nnginx_owned={}\nforeign_saved={}\n",
        flag(nginx_owned),
        flag(foreign_saved)
    )
}

fn parse_flag(value: &str) -> Option<bool> {
    match value {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// Parse the state file. Every field must be present and valid; unknown keys are ignored so a
/// later version can add one. Anything else is `None`, which the view reads as "not ours".
pub(crate) fn parse_camouflage_state(text: &str) -> Option<CamouflageState> {
    let mut schema_ok = false;
    let mut mode = None;
    let mut seed = None;
    let mut nginx_owned = None;
    let mut foreign_saved = None;
    for line in text.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "schema" => schema_ok = value == "1",
            "mode" => {
                mode = match value {
                    "builtin" => Some(Mode::Builtin),
                    "custom" => Some(Mode::Custom),
                    _ => None,
                }
            }
            "seed" => {
                seed = (value.len() == 16 && value.chars().all(|c| c.is_ascii_hexdigit()))
                    .then(|| u64::from_str_radix(value, 16).ok())
                    .flatten()
            }
            "nginx_owned" => nginx_owned = parse_flag(value),
            "foreign_saved" => foreign_saved = parse_flag(value),
            _ => {}
        }
    }
    if !schema_ok {
        return None;
    }
    Some(CamouflageState {
        mode: mode?,
        seed: seed?,
        nginx_owned: nginx_owned?,
        foreign_saved: foreign_saved?,
    })
}

// ── Status probe ────────────────────────────────────────────────────────────────────────

/// One cheap, read-only exec. It prints the state file between `STATE_BEGIN` and `STATE_END`,
/// whether our nginx conf exists, the first `hostname` of `hosts.toml`, the three facts of an
/// unfinished change (the guard is running, the saved `vpn.toml` copy exists, the done marker
/// exists) and, last, the text of `vpn.toml` between `VPN_BEGIN` and `VPN_END`. The app reads
/// that text with the parser the vpn.toml writers use, so a hand-made `reverse_proxy` in any
/// TOML spelling is seen, and the server's own CONNECT answer comes from the same text. The
/// output goes through the quiet exec, so the file never reaches the activity log.
pub(crate) fn build_camouflage_probe(sudo: &str) -> String {
    let state = CAMOUFLAGE_STATE_PATH;
    let vpn = crate::ssh::ENDPOINT_CONFIG;
    let conf = NGINX_CONF_PATH;
    let hosts = format!("{}/hosts.toml", crate::ssh::ENDPOINT_DIR);
    let unit = GUARD_UNIT;
    let presite = CAMOUFLAGE_VPN_BACKUP;
    let done = CAMOUFLAGE_CHANGE_DONE;
    format!(
        r#"echo STATE_BEGIN
{sudo}cat {state} 2>/dev/null || true
echo
echo STATE_END
{sudo}test -f {conf} && echo NGINXCONF_PRESENT || echo NGINXCONF_ABSENT
TT_HN=$({sudo}grep -m1 -E '^[[:space:]]*hostname[[:space:]]*=' {hosts} 2>/dev/null | sed -E 's/^[^=]*=[[:space:]]*"([^"]*)".*$/\1/')
echo "HOSTNAME=$TT_HN"
if {sudo}systemctl is-active --quiet {unit}.timer || {sudo}systemctl is-active --quiet {unit}.service; then echo GUARD_ACTIVE; else echo GUARD_IDLE; fi
{sudo}test -f {presite} && echo PRESITE_PRESENT || echo PRESITE_ABSENT
{sudo}test -f {done} && echo CHANGE_DONE_PRESENT || echo CHANGE_DONE_ABSENT
echo VPN_BEGIN
{sudo}cat {vpn} 2>/dev/null || true
echo
echo VPN_END"#
    )
}

/// Parse the probe output. Tokens count only outside the state block and the `vpn.toml` block,
/// so neither file's own text can fake a marker, a hostname or an nginx conf. The `vpn.toml`
/// block is the last thing the script prints and ends at the last `VPN_END` line, so a line of
/// that name inside a multi-line TOML string cannot end it early. A hostname that is not a
/// real domain (empty, the installer placeholder, an IP address, unsafe characters) is `None`.
pub(crate) fn parse_camouflage_probe(out: &str) -> CamouflageProbe {
    let mut probe = CamouflageProbe::default();
    let mut in_state = false;
    let mut state_text = String::new();
    let (mut guard_active, mut presite, mut change_done) = (false, false, false);
    let raw_lines: Vec<&str> = out.lines().collect();
    let lines: Vec<&str> = raw_lines.iter().map(|line| line.trim()).collect();
    let vpn_end = lines.iter().rposition(|line| *line == "VPN_END");
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        index += 1;
        if in_state {
            if line == "STATE_END" {
                in_state = false;
            } else {
                state_text.push_str(line);
                state_text.push('\n');
            }
            continue;
        }
        match line {
            "STATE_BEGIN" => in_state = true,
            "VPN_BEGIN" => {
                // Everything up to the last VPN_END is the file; nothing in it is a token.
                let end = vpn_end.filter(|end| *end >= index).unwrap_or(lines.len());
                let vpn_toml = raw_lines[index..end].join("\n");
                probe.rp_present = has_reverse_proxy_table(&vpn_toml);
                probe.connect_code = connect_auth_failure_code(&vpn_toml);
                probe.site_port = reverse_proxy_loopback_port(&vpn_toml);
                index = (end + 1).min(lines.len());
            }
            "NGINXCONF_PRESENT" => probe.nginx_conf_present = true,
            "GUARD_ACTIVE" => guard_active = true,
            "PRESITE_PRESENT" => presite = true,
            "CHANGE_DONE_PRESENT" => change_done = true,
            _ => {
                if let Some(host) = line.strip_prefix("HOSTNAME=") {
                    let host = host.trim();
                    probe.hostname = validate_camouflage_host(host)
                        .is_ok()
                        .then(|| host.to_string());
                }
            }
        }
    }
    probe.state = parse_camouflage_state(&state_text);
    probe.pending = match (presite, change_done, guard_active) {
        (false, _, _) => PendingChange::None,
        (true, true, _) => PendingChange::Finished,
        (true, false, true) => PendingChange::InProgress,
        (true, false, false) => PendingChange::Unfinished,
    };
    probe
}

/// What the UI should show for this server (D-18, D-25).
///
/// - an unfinished change comes first: `pending` while its guard still runs, `needs_restore`
///   when the restore was not confirmed (the card stays locked);
/// - our state and the `[reverse_proxy]` table: the site is on, built-in or custom;
/// - the table without our state: a hand-made site, shown and never edited (`manual`);
/// - our state without the table: something removed it behind our back (`broken`);
/// - neither: `off` when the server has a real domain and its certificate is real or could not
///   be judged, otherwise `unavailable`.
pub(crate) fn derive_camouflage_view(probe: &CamouflageProbe, cert: CertProbe) -> CamouflageStatus {
    let view = |status: &str, managed_by_us: bool| CamouflageStatus {
        status: status.to_string(),
        domain: probe.hostname.clone(),
        managed_by_us,
    };
    match probe.pending {
        PendingChange::InProgress => return view("pending", probe.state.is_some()),
        PendingChange::Unfinished => return view("needs_restore", probe.state.is_some()),
        PendingChange::None | PendingChange::Finished => {}
    }
    match (&probe.state, probe.rp_present) {
        (Some(state), true) => match state.mode {
            Mode::Builtin => view("on_builtin", true),
            Mode::Custom => view("on_custom", true),
        },
        (None, true) => view("manual", false),
        (Some(_), false) => view("broken", true),
        (None, false) => {
            if probe.hostname.is_some() && cert != CertProbe::NotReal {
                view("off", false)
            } else {
                view("unavailable", false)
            }
        }
    }
}

// ── Preflight, certificate probe, verification and rollback guard ───────────────────────

/// Previous nginx conf, kept until the change is verified (the way back for a swap).
pub(crate) const NGINX_CONF_BACKUP: &str = "/opt/trusttunnel/camouflage/tt-camouflage.conf.prev";
/// Previous site tree, kept until the change is verified.
pub(crate) const SITE_PREV: &str = "/var/www/tt-site.prev";

/// Every package that means "nginx is already on this server".
const NGINX_PACKAGES: [&str; 5] = [
    "nginx-light",
    "nginx",
    "nginx-full",
    "nginx-core",
    "nginx-common",
];

/// Free space (KiB) a site swap needs on `/var` and `/opt`: the new tree is staged next to the
/// kept previous one, so two copies of a site at the 30 MiB upload limit plus headroom for the
/// nginx conf, the saved settings and the package manager (80 MiB).
const DISK_FLOOR_KIB: u32 = 81_920;

/// The loopback port the page server gets (owner, 2026-11-14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SitePort {
    /// Our nginx conf already names this port, and nothing but an nginx holds it (a repair).
    Ours(u16),
    /// The first port of `SITE_PORT_FIRST..=SITE_PORT_LAST` nothing listens on.
    Free(u16),
    /// Every port of the range is taken.
    Busy,
}

impl SitePort {
    /// The port to serve on, unless every port of the range is taken.
    pub(crate) fn port(self) -> Option<u16> {
        match self {
            SitePort::Ours(port) | SitePort::Free(port) => Some(port),
            SitePort::Busy => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SitePreflight {
    pub(crate) site_port: SitePort,
    /// The program that listens on `SITE_PORT_FIRST` when our conf does not: for the log line
    /// of a refused or moved site. A process name only (D-29).
    pub(crate) first_port_holder: Option<String>,
    pub(crate) disk_ok: bool,
    pub(crate) nginx_pkg_present: bool,
}

fn validate_vpn_port(port: u16) -> Result<(), String> {
    if port == 0 {
        return Err("the VPN port must not be 0".into());
    }
    Ok(())
}

/// The marker is 12 lowercase hex characters (`SiteFiles.marker`): safe inside quotes.
fn is_site_marker(marker: &str) -> bool {
    marker.len() == 12
        && marker
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

const PREFLIGHT_TEMPLATE: &str = r#"if ! command -v ss >/dev/null 2>&1; then
  echo SITE_PORT=BUSY
else
tt_listen=$(@SUDO@ss -ltn 2>/dev/null | awk 'NR>1 {print $4}')
tt_busy() { printf '%s\n' "$tt_listen" | grep -qE "[:.]$1\$"; }
tt_nginx_on() { @SUDO@ss -ltnp 2>/dev/null | awk -v p="$1" 'NR>1 && $4 ~ ("[:.]" p "$")' | grep -q '"nginx"'; }
tt_ours=""
if @SUDO@test -f @CONF@; then
  tt_ours=$(@SUDO@sed -n -E 's/^[[:space:]]*listen[[:space:]]+127\.0\.0\.1:([1-9][0-9]{3,4})[[:space:];].*$/\1/p' @CONF@ | head -n 1)
fi
if [ -n "$tt_ours" ] && [ "$tt_ours" -ge 1024 ] && [ "$tt_ours" -le 65535 ] && { ! tt_busy "$tt_ours" || tt_nginx_on "$tt_ours"; }; then
  echo "SITE_PORT=OURS:$tt_ours"
else
  tt_pick=""
  tt_p=@FIRST@
  while [ "$tt_p" -le @LAST@ ]; do
    if ! tt_busy "$tt_p"; then tt_pick=$tt_p; break; fi
    tt_p=$((tt_p + 1))
  done
  if [ -n "$tt_pick" ]; then echo "SITE_PORT=FREE:$tt_pick"; else echo SITE_PORT=BUSY; fi
  tt_holder=$(@SUDO@ss -ltnp 2>/dev/null | awk -v p=@FIRST@ 'NR>1 && $4 ~ ("[:.]" p "$")' | sed -n -E 's/.*users:\(\("([A-Za-z0-9._-]{1,32})".*/\1/p' | head -n 1)
  if [ -n "$tt_holder" ]; then echo "PORT_HOLDER=$tt_holder"; fi
fi
fi
df -Pk /var /opt 2>/dev/null | awk 'NR>1 { n++; if (($4+0) < @FLOOR@) low=1 } END { print (n>0 && !low) ? "DISK=OK" : "DISK=LOW" }'
@PRESENT_FN@
if tt_nginx_present; then echo NGINX_PKG=PRESENT; else echo NGINX_PKG=ABSENT; fi"#;

/// The one test for "an nginx is already on this server", shared by the preflight and the
/// ensure script. A package entry is not the only proof (CAM-WR-08): a source build, a removed
/// dpkg record or an nginx that came with another product still leaves the binary, the config
/// or the unit. A running nginx process alone is no proof (R2-CAM-WR-05): a container's master
/// process is not a host install, and the usable check below refuses such a server instead.
/// Read-only, and an unreadable state counts as absent only when every one of the checks says
/// so.
const NGINX_PRESENT_FN_TEMPLATE: &str = r#"tt_nginx_present() {
  for p in @PKGS@; do
    if dpkg -s "$p" 2>/dev/null | grep -q '^Status: install ok installed'; then return 0; fi
  done
  command -v nginx >/dev/null 2>&1 && return 0
  test -x /usr/sbin/nginx && return 0
  test -e /etc/nginx/nginx.conf && return 0
  systemctl cat nginx.service >/dev/null 2>&1 && return 0
  return 1
}"#;

fn nginx_present_fn() -> String {
    NGINX_PRESENT_FN_TEMPLATE.replace("@PKGS@", &NGINX_PACKAGES.join(" "))
}

/// Read-only checks before anything changes: which loopback port the page server gets (the one
/// our conf already names when nothing but an nginx holds it, else the first free one of
/// `SITE_PORT_FIRST..=SITE_PORT_LAST`), who holds the first port, is there room for the site,
/// and is any nginx already on the server (package, binary, config or unit).
pub(crate) fn build_site_preflight(sudo: &str) -> String {
    PREFLIGHT_TEMPLATE
        .replace("@PRESENT_FN@", &nginx_present_fn())
        .replace("@SUDO@", sudo)
        .replace("@CONF@", NGINX_CONF_PATH)
        .replace("@FIRST@", &SITE_PORT_FIRST.to_string())
        .replace("@LAST@", &SITE_PORT_LAST.to_string())
        .replace("@FLOOR@", &DISK_FLOOR_KIB.to_string())
}

/// `OURS:<port>` (any port the reverse-proxy target accepts), `FREE:<port>` (inside the range
/// only) or `BUSY`. Anything else reads as busy.
fn parse_site_port(value: &str) -> SitePort {
    let port_of = |text: &str| -> Option<u16> {
        let port: u16 = text.parse().ok()?;
        (port >= 1024 && port.to_string() == text).then_some(port)
    };
    if let Some(port) = value.strip_prefix("OURS:").and_then(port_of) {
        return SitePort::Ours(port);
    }
    if let Some(port) = value
        .strip_prefix("FREE:")
        .and_then(port_of)
        .filter(|port| (SITE_PORT_FIRST..=SITE_PORT_LAST).contains(port))
    {
        return SitePort::Free(port);
    }
    SitePort::Busy
}

/// A process name as `ss` prints it, for a log line: letters, digits and `. _ -`, 32 at most.
fn is_process_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Parse the preflight. A missing token takes the cautious value: no port, too little space,
/// and nginx present (so an unreadable state never allows an install).
pub(crate) fn parse_site_preflight(out: &str) -> SitePreflight {
    let mut result = SitePreflight {
        site_port: SitePort::Busy,
        first_port_holder: None,
        disk_ok: false,
        nginx_pkg_present: true,
    };
    for line in out.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("SITE_PORT=") {
            result.site_port = parse_site_port(value);
            continue;
        }
        if let Some(name) = line.strip_prefix("PORT_HOLDER=") {
            result.first_port_holder = is_process_name(name).then(|| name.to_string());
            continue;
        }
        match line {
            "DISK=OK" => result.disk_ok = true,
            "DISK=LOW" => result.disk_ok = false,
            "NGINX_PKG=PRESENT" => result.nginx_pkg_present = true,
            "NGINX_PKG=ABSENT" => result.nginx_pkg_present = false,
            _ => {}
        }
    }
    result
}

/// A host that may reach a `curl` command line: a real domain only, never an IP address.
fn checked_host(host: &str) -> Result<(), String> {
    validate_camouflage_host(host)
}

const CERT_PROBE_TEMPLATE: &str = r#"command -v curl >/dev/null 2>&1 || { echo CURL_EXIT=127; exit 0; }
curl -s -o /dev/null --fail --max-time 8 --resolve @HOST@:@PORT@:127.0.0.1 https://@HOST@:@PORT@/ >/dev/null 2>&1
echo CURL_EXIT=$?"#;

/// Does the endpoint present a certificate the system trusts for this domain (D-25)?
///
/// Runs on the server against 127.0.0.1 with the name pinned by `--resolve` and without `-k`,
/// so the chain and the host name are both verified. The user's own connection is not involved.
/// The sudo prefix is unused on purpose: `curl` needs no privilege.
pub(crate) fn build_cert_real_probe(
    _sudo: &str,
    host: &str,
    vpn_port: u16,
) -> Result<String, String> {
    checked_host(host)?;
    validate_vpn_port(vpn_port)?;
    Ok(CERT_PROBE_TEMPLATE
        .replace("@HOST@", host)
        .replace("@PORT@", &vpn_port.to_string()))
}

/// curl exit 0 or 22 means the handshake and the chain were fine; 35, 51, 58, 60, 77 and 83
/// are TLS and certificate failures; every other result (no curl, no route, timeout) cannot
/// tell, so the UI keeps the toggle available instead of hiding it.
pub(crate) fn classify_cert_probe(out: &str) -> CertProbe {
    let code = out
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix("CURL_EXIT="))
        .and_then(|value| value.trim().parse::<i32>().ok());
    match code {
        Some(0 | 22) => CertProbe::Real,
        Some(35 | 51 | 58 | 60 | 77 | 83) => CertProbe::NotReal,
        _ => CertProbe::Unknown,
    }
}

const VERIFY_TEMPLATE: &str = r#"command -v curl >/dev/null 2>&1 || { echo CURL_MISSING; exit 0; }
TT_BODY=$(mktemp) || exit 1
trap 'rm -f "$TT_BODY"' EXIT
TT_CODE=$(curl -s -o "$TT_BODY" -w '%{http_code}' --max-time 8 --resolve @HOST@:@PORT@:127.0.0.1 https://@HOST@:@PORT@/ 2>/dev/null)
TT_RC=$?
case "$TT_RC" in
  0|22) echo TLS=OK ;;
  35|51|58|60|77|83) echo TLS=FAIL ;;
  *) echo TLS=UNKNOWN ;;
esac
echo "SITE_HTTP=$TT_CODE"
@MARKER_CHECK@
TT_404=$(curl -s -o /dev/null -w '%{http_code}' --max-time 8 --resolve @HOST@:@PORT@:127.0.0.1 https://@HOST@:@PORT@/tt-no-such-page 2>/dev/null)
echo "SITE_404=$TT_404"
TT_CONNECT=$(curl -s -o /dev/null -w '%{http_connect}' --max-time 8 --proxy https://@HOST@:@PORT@ --resolve @HOST@:@PORT@:127.0.0.1 https://example.com/ 2>/dev/null)
echo "CONNECT=$TT_CONNECT""#;

/// The post-change check, run on the server (D-17): the site answers 200 with the real
/// certificate (and the variant marker for the built-in site), an unknown path gives 404, and
/// an unauthenticated CONNECT through the endpoint still gets the answer the server's own
/// `vpn.toml` sets (407 unless it names 403, 404 or 405), which proves the endpoint and not the
/// site answers tunnel requests. No credentials are sent and nothing touches the user's own
/// VPN connection.
pub(crate) fn build_verify_site_script(
    _sudo: &str,
    host: &str,
    vpn_port: u16,
    marker: Option<&str>,
) -> Result<String, String> {
    checked_host(host)?;
    validate_vpn_port(vpn_port)?;
    let marker_check = match marker {
        Some(m) if is_site_marker(m) => format!(
            r#"grep -q '{m}' "$TT_BODY" && echo SITE_MARKER=FOUND || echo SITE_MARKER=MISSING"#
        ),
        Some(_) => return Err("the site marker must be 12 lowercase hex characters".into()),
        None => ":".to_string(),
    };
    Ok(VERIFY_TEMPLATE
        .replace("@MARKER_CHECK@", &marker_check)
        .replace("@HOST@", host)
        .replace("@PORT@", &vpn_port.to_string()))
}

/// Judge the verification output. With `expect_marker` (the built-in site) the page must also
/// carry the variant marker and an unknown path must give 404; a user's own site only has to
/// answer 200. A failed certificate is reported on its own, and a CONNECT that does not get
/// `expected_connect` (the server's own answer) means the VPN is hidden behind the site.
pub(crate) fn classify_verify(
    out: &str,
    expect_marker: bool,
    expected_connect: u16,
) -> Result<(), &'static str> {
    let (mut tls, mut site, mut marker, mut missing, mut connect) = ("", "", "", "", "");
    for line in out.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("TLS=") {
            tls = v;
        } else if let Some(v) = line.strip_prefix("SITE_HTTP=") {
            site = v;
        } else if let Some(v) = line.strip_prefix("SITE_MARKER=") {
            marker = v;
        } else if let Some(v) = line.strip_prefix("SITE_404=") {
            missing = v;
        } else if let Some(v) = line.strip_prefix("CONNECT=") {
            connect = v;
        }
    }
    if tls == "FAIL" {
        return Err("CAMOUFLAGE_CERT_NOT_REAL");
    }
    if tls != "OK" || site != "200" {
        return Err("CAMOUFLAGE_SITE_CHECK_FAILED");
    }
    if expect_marker && (marker != "FOUND" || missing != "404") {
        return Err("CAMOUFLAGE_SITE_CHECK_FAILED");
    }
    if connect != expected_connect.to_string() {
        return Err("CAMOUFLAGE_VPN_CHECK_FAILED");
    }
    Ok(())
}

/// Template of the rollback script. systemd runs it when the app does not confirm a change in
/// time; the app runs the same text itself after a failed check.
const RESTORE_TEMPLATE: &str = r#"#!/bin/bash
# Rollback of an unfinished site change: the config goes back to its state before the change.
# It is safe to run twice, and it prints RESTORE_OK only when the original vpn.toml is back
# (cmp proves it, now or in an earlier run that left the restored mark) and every other step
# worked. With no saved copy, no done marker and no restored mark there is nothing to answer
# for: it prints RESTORE_NOOP, which no caller counts as a confirmation. Anything else prints
# RESTORE_FAILED, exits 1 and keeps every saved copy.
# It takes the camouflage lock first (the app's vpn.toml write takes the same one), so the
# guard can never fire between the write's checks and the write. Without flock it runs
# unlocked: the restore is the safety net and is never blocked.
# A saved copy next to the done marker belongs to a change that finished: it is deleted and
# never copied back, so it can not overwrite newer edits of the administrator.
if command -v flock >/dev/null 2>&1; then
  if { exec 9>>@LOCK@; } 2>/dev/null; then
    flock -w 60 9 || true
  fi
fi
if [ -f @CHANGE_DONE@ ]; then
  rm -f @VPN_BACKUP@
  rm -f @CHANGE_RECORD@
  rm -f @CHANGE_DONE@
  echo RESTORE_OK
  exit 0
fi
if [ ! -f @VPN_BACKUP@ ]; then
  if [ -f @RESTORED_MARK@ ]; then echo RESTORE_OK; else echo RESTORE_NOOP; fi
  exit 0
fi
TT_FAIL=""
TT_TMP=$(mktemp @ENDPOINT_DIR@/.vpn.toml.XXXXXX) || TT_FAIL=1
if [ -z "$TT_FAIL" ]; then
  if cp @VPN_BACKUP@ "$TT_TMP"; then
    chown --reference=@VPN_CONF@ "$TT_TMP" 2>/dev/null || true
    chmod --reference=@VPN_CONF@ "$TT_TMP" 2>/dev/null || chmod 600 "$TT_TMP" || TT_FAIL=1
    if [ -z "$TT_FAIL" ]; then
      mv -f "$TT_TMP" @VPN_CONF@ || TT_FAIL=1
    fi
  else
    TT_FAIL=1
  fi
  rm -f "$TT_TMP"
fi
if ! cmp -s @VPN_BACKUP@ @VPN_CONF@; then TT_FAIL=1; fi
if [ -z "$TT_FAIL" ]; then
  if [ -f @CONF_BACKUP@ ]; then
    mv -f @CONF_BACKUP@ @CONF@ || TT_FAIL=1
  elif ! grep -qx 'site_existed=1' @CHANGE_RECORD@ 2>/dev/null; then
    rm -f @CONF@
  fi
  if [ -d @SITE_PREV@ ]; then
    rm -rf @SITE_ROOT@
    mv @SITE_PREV@ @SITE_ROOT@ || TT_FAIL=1
  fi
fi
if [ -z "$TT_FAIL" ]; then
  if command -v nginx >/dev/null 2>&1 && nginx -t >/dev/null 2>&1; then
    systemctl reload nginx >/dev/null 2>&1 || true
  fi
@RESTART@
fi
if [ -n "$TT_FAIL" ]; then
  echo RESTORE_FAILED
  exit 1
fi
touch @RESTORED_MARK@ 2>/dev/null || true
rm -f @VPN_BACKUP@
echo RESTORE_OK
"#;

/// The restore that the guard runs. It is alone on the server, so it restarts the endpoint itself.
pub(crate) fn render_restore_script() -> String {
    let restart = crate::ssh::restart::restart_now("");
    restore_script(&format!("  {restart} || TT_FAIL=1"))
}

/// The restore that the panel runs, without the restart: over the server's own VPN that would cut
/// the answer off. The panel restarts the endpoint afterwards.
fn render_panel_restore_script() -> String {
    restore_script("")
}

fn restore_script(restart: &str) -> String {
    RESTORE_TEMPLATE
        .replace("@RESTART@", restart)
        .replace("@LOCK@", CAMOUFLAGE_LOCK)
        .replace("@RESTORED_MARK@", CAMOUFLAGE_RESTORED_MARK)
        .replace("@VPN_BACKUP@", CAMOUFLAGE_VPN_BACKUP)
        .replace("@ENDPOINT_DIR@", crate::ssh::ENDPOINT_DIR)
        .replace("@VPN_CONF@", crate::ssh::ENDPOINT_CONFIG)
        .replace("@CONF_BACKUP@", NGINX_CONF_BACKUP)
        .replace("@CHANGE_RECORD@", CAMOUFLAGE_CHANGE_RECORD)
        .replace("@CHANGE_DONE@", CAMOUFLAGE_CHANGE_DONE)
        .replace("@CONF@", NGINX_CONF_PATH)
        .replace("@SITE_PREV@", SITE_PREV)
        .replace("@SITE_ROOT@", SITE_ROOT)
}

/// Write `vpn.toml` for a site change in one root step that cannot race the guard (R2-CAM-WR-03).
///
/// The script takes the camouflage lock (`flock`, the same one the restore takes), checks that
/// the saved copy still exists and that the guard's timer is still active, and only then
/// writes the file atomically. A guard that already fired removed the copy (or the timer is
/// gone) and the script prints `WRITE_REFUSED` without writing; a server without `flock` also
/// refuses, because without the lock the checks and the write could be split by the restore.
/// Success prints `VPN_TOML_WRITTEN`; a failed write prints neither token. The body travels in
/// a quoted heredoc with a fresh delimiter, so nothing in it is expanded.
pub(crate) fn build_guarded_vpn_toml_write(sudo: &str, content: &str) -> String {
    let delim = format!("VPN_TOML_EOF_{}", uuid::Uuid::new_v4().simple());
    let write = super::server_config::build_atomic_file_write(
        "",
        crate::ssh::ENDPOINT_DIR,
        "vpn.toml",
        &delim,
        content,
    );
    let script = format!(
        "if ! command -v flock >/dev/null 2>&1; then echo WRITE_REFUSED; exit 1; fi\n\
if ! {{ exec 9>>{CAMOUFLAGE_LOCK}; }} 2>/dev/null || ! flock -w 60 9; then echo WRITE_REFUSED; exit 1; fi\n\
if [ ! -f {CAMOUFLAGE_VPN_BACKUP} ] || ! systemctl is-active --quiet {GUARD_UNIT}.timer; then echo WRITE_REFUSED; exit 1; fi\n\
{write}\n\
echo VPN_TOML_WRITTEN"
    );
    as_root(sudo, &script)
}

/// Commit a verified change in one root step, before the guard is disarmed (R2-CAM-WR-04): the
/// state file first (an enable and a page swap record what they set up; a disable passes
/// `None`), then the done marker. After this step no failure rolls the change back, and a guard
/// that still fires or a later restore sees the marker and only clears the stale copy (it
/// never restores it). Prints `CHANGE_COMMITTED` only when both worked; a state that did not
/// land leaves no marker.
pub(crate) fn build_change_commit(sudo: &str, state: Option<&str>) -> String {
    let mut script = String::new();
    if let Some(text) = state {
        let delim = format!("CAMSTATE_EOF_{}", uuid::Uuid::new_v4().simple());
        script.push_str(&super::server_config::build_atomic_file_write(
            "",
            CAMOUFLAGE_DIR,
            "state",
            &delim,
            text,
        ));
        script.push('\n');
    }
    script.push_str(&format!(
        "touch {CAMOUFLAGE_CHANGE_DONE} || exit 1\necho CHANGE_COMMITTED"
    ));
    as_root(sudo, &script)
}

pub(crate) fn change_committed(out: &str) -> bool {
    out.lines().any(|line| line.trim() == "CHANGE_COMMITTED")
}

/// What the guarded write answered: written, refused (the guard fired or there is no lock) or
/// failed.
pub(crate) fn guarded_write_outcome(out: &str) -> Result<(), &'static str> {
    let has = |token: &str| out.lines().any(|line| line.trim() == token);
    if has("WRITE_REFUSED") {
        Err("CAMOUFLAGE_GUARD_FAILED")
    } else if has("VPN_TOML_WRITTEN") {
        Ok(())
    } else {
        Err("VPN_TOML_WRITE_FAILED|reverse_proxy")
    }
}

/// Stop the guard's timer and service; an absent unit is not an error.
fn guard_stop_lines(sudo: &str) -> String {
    format!(
        "{sudo}systemctl stop {GUARD_UNIT}.timer 2>/dev/null || true\n\
{sudo}systemctl stop {GUARD_UNIT}.service 2>/dev/null || true\n\
{sudo}systemctl reset-failed {GUARD_UNIT}.service 2>/dev/null || true"
    )
}

/// The stops, then the proof: `GUARD_DISARMED` when the timer is no longer active, otherwise
/// `STILL_ARMED` (the guard would still fire and restore the server).
fn guard_disarm_lines(sudo: &str) -> String {
    format!(
        "{stops}\n\
if {sudo}systemctl is-active --quiet {GUARD_UNIT}.timer; then echo STILL_ARMED; else echo GUARD_DISARMED; fi",
        stops = guard_stop_lines(sudo)
    )
}

/// Arm the dead-man guard before a change: any stale guard is disarmed first, `restore.sh` is
/// written atomically, then a transient timer runs it after `GUARD_SECONDS` unless the app
/// disarms it. If the app loses its connection mid-change, the server restores itself. The
/// script prints `GUARD_ARMED`, or `GUARD_FAILED` and exits 1.
pub(crate) fn build_guard_arm(sudo: &str) -> String {
    let delim = format!("RESTORE_EOF_{}", uuid::Uuid::new_v4().simple());
    let write = super::server_config::build_atomic_file_write(
        sudo,
        CAMOUFLAGE_DIR,
        "restore.sh",
        &delim,
        &render_restore_script(),
    );
    let disarm = guard_stop_lines(sudo);
    format!(
        "{disarm}\n\
{sudo}mkdir -p {CAMOUFLAGE_DIR}\n\
{write}\n\
{sudo}chmod 0700 {CAMOUFLAGE_RESTORE_SCRIPT}\n\
if {sudo}systemd-run --unit={GUARD_UNIT} --on-active={GUARD_SECONDS} /bin/bash {CAMOUFLAGE_RESTORE_SCRIPT} >/dev/null 2>&1; then echo GUARD_ARMED; else echo GUARD_FAILED; exit 1; fi"
    )
}

/// Disarm the guard after the app has confirmed a verified change, or before a restore. The
/// output says whether the guard is really gone (see `guard_disarmed`).
pub(crate) fn build_guard_disarm(sudo: &str) -> String {
    guard_disarm_lines(sudo)
}

/// The disarm output proves the guard is gone: the whole-line `GUARD_DISARMED` and no
/// `STILL_ARMED`.
pub(crate) fn guard_disarmed(out: &str) -> bool {
    let has = |token: &str| out.lines().any(|line| line.trim() == token);
    has("GUARD_DISARMED") && !has("STILL_ARMED")
}

/// The restore text printed `RESTORE_OK` and never `RESTORE_FAILED`: the original config is
/// back and `cmp -s` proved it. The exit code alone proves nothing.
pub(crate) fn restore_confirmed(out: &str) -> bool {
    let has = |token: &str| out.lines().any(|line| line.trim() == token);
    has("RESTORE_OK") && !has("RESTORE_FAILED")
}

// ── nginx ownership, site swap and removal ──────────────────────────────────────────────

/// How long the app waits for the whole web-server step before it gives up and reports
/// `CAMOUFLAGE_WEB_SERVER_FAILED`. This is a product-side bound on one server command (a hung
/// package manager must not hold the window open for ever), not a pause between actions. The
/// script bounds its own `apt-get` calls well inside it, so a healthy server never reaches it.
const NGINX_ENSURE_TIMEOUT: Duration = Duration::from_secs(11 * 60);

const NGINX_ENSURE_TEMPLATE: &str = r#"@PRESENT_FN@
if tt_nginx_present; then
  echo NGINX_PRESENT
elif ! command -v apt-get >/dev/null 2>&1 || ! command -v dpkg >/dev/null 2>&1 || ! command -v timeout >/dev/null 2>&1; then
  echo NGINX_INSTALL_FAILED
else
  @SUDO@DEBIAN_FRONTEND=noninteractive timeout 90 apt-get -o DPkg::Lock::Timeout=300 update -qq </dev/null >/dev/null 2>&1 || true
  TT_PRC=0
  if [ ! -e /usr/sbin/policy-rc.d ]; then
    printf '#!/bin/sh\nexit 101\n' | @SUDO@tee /usr/sbin/policy-rc.d >/dev/null && @SUDO@chmod 0755 /usr/sbin/policy-rc.d && TT_PRC=1
  fi
  TT_OK=0
  @SUDO@DEBIAN_FRONTEND=noninteractive timeout 360 apt-get -o DPkg::Lock::Timeout=300 install -y nginx-light </dev/null >/dev/null 2>&1
  TT_RC=$?
  if [ "$TT_RC" = 0 ]; then
    TT_OK=1
  elif [ "$TT_RC" != 124 ]; then
    @SUDO@DEBIAN_FRONTEND=noninteractive timeout 120 apt-get -o DPkg::Lock::Timeout=300 install -y nginx </dev/null >/dev/null 2>&1 && TT_OK=1
  fi
  if [ "$TT_PRC" = 1 ]; then @SUDO@rm -f /usr/sbin/policy-rc.d; fi
  if [ "$TT_OK" != 1 ]; then
    echo NGINX_INSTALL_FAILED
  else
    TT_NGX_PKG=""
    for p in nginx-light nginx; do
      if dpkg -s "$p" 2>/dev/null | grep -q '^Status: install ok installed'; then TT_NGX_PKG="$p"; break; fi
    done
    @SUDO@mkdir -p @ENDPOINT_DIR@
    printf '%s\n' "${TT_NGX_PKG:-nginx}" | @SUDO@tee @MARKER@ >/dev/null
    @SUDO@rm -f /etc/nginx/sites-enabled/default
    if @SUDO@ss -ltnp 2>/dev/null | grep -E '[:.]80[[:space:]]' | grep -q nginx; then
      @SUDO@systemctl stop nginx 2>/dev/null || true
      @SUDO@DEBIAN_FRONTEND=noninteractive timeout 60 apt-get -o DPkg::Lock::Timeout=30 purge -y "${TT_NGX_PKG:-nginx}" nginx-common </dev/null >/dev/null 2>&1 || true
      @SUDO@rm -f @MARKER@
      echo NGINX_PORT80
    else
      echo NGINX_INSTALLED
    fi
  fi
fi"#;

/// Make sure an nginx exists, and say whether this run installed it (D-13, D-21).
///
/// Only when no nginx is on the server (a package, the binary, the config, the unit or a running
/// process, CAM-WR-08) and `apt-get`, `dpkg` and `timeout` exist; without them nothing is written.
/// The package lists are refreshed and every `apt-get` call waits up to 300 s for the package
/// manager's lock and is bounded by `timeout`, with stdin closed (CAM-WR-07). The package start
/// is denied with a temporary `policy-rc.d` (created only if the file does not exist, removed
/// again), `nginx-light` is installed with the full `nginx` as fallback (not after a timeout),
/// the package name goes into the ownership marker, and the distro's default site is removed.
/// That removal exists in this branch only, so an administrator's nginx keeps every site. If the
/// new nginx still listens on port 80 (the start guard is a Debian convention, not a promise),
/// the script stops it, purges what it just installed, drops the marker and prints
/// `NGINX_PORT80`: certificate renewals need that port free.
pub(crate) fn build_nginx_ensure(sudo: &str) -> String {
    NGINX_ENSURE_TEMPLATE
        .replace("@PRESENT_FN@", &nginx_present_fn())
        .replace("@ENDPOINT_DIR@", crate::ssh::ENDPOINT_DIR)
        .replace("@MARKER@", NGINX_MARKER_PATH)
        .replace("@SUDO@", sudo)
}

/// `Ok(true)` when this run installed nginx, `Ok(false)` when one was already there.
pub(crate) fn parse_nginx_ensure(out: &str) -> Result<bool, &'static str> {
    let has = |token: &str| out.lines().any(|line| line.trim() == token);
    if has("NGINX_PORT80") {
        Err("CAMOUFLAGE_PORT_IN_USE")
    } else if has("NGINX_INSTALL_FAILED") {
        Err("CAMOUFLAGE_WEB_SERVER_FAILED")
    } else if has("NGINX_INSTALLED") {
        Ok(true)
    } else if has("NGINX_PRESENT") {
        Ok(false)
    } else {
        Err("CAMOUFLAGE_WEB_SERVER_FAILED")
    }
}

const STAGE_PREFIX: &str = "/var/www/.tt-site-stage.";

/// `/var/www/.tt-site-stage.` plus the six characters `mktemp` appends, nothing else.
fn is_stage_path(path: &str) -> bool {
    path.strip_prefix(STAGE_PREFIX)
        .is_some_and(|rest| rest.len() == 6 && rest.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// Create a private staging directory next to the site; the upload writes into it.
pub(crate) fn build_site_stage(sudo: &str) -> String {
    format!(
        "{sudo}mkdir -p /var/www\n\
TT_STAGE=$({sudo}mktemp -d {STAGE_PREFIX}XXXXXX) || exit 1\n\
echo \"STAGE $TT_STAGE\""
    )
}

/// The staging directory from the stage output, only when it has exactly our shape.
pub(crate) fn parse_site_stage(out: &str) -> Option<String> {
    out.lines()
        .filter_map(|line| line.trim().strip_prefix("STAGE "))
        .map(str::trim)
        .find(|path| is_stage_path(path))
        .map(str::to_string)
}

/// Swap the staged tree in and activate `conf`, keeping the previous tree and conf until the
/// change is verified. Both moves are checked (R2-CAM-IN-04): a failed move prints
/// `SWAP_MOVE_FAILED`, skips nginx and never leaves the stage inside the live site or deletes
/// the live site; the failure branch removes the site folder only when the stage really became
/// it, moves the previous tree back only when it was moved, and removes a stage still in place.
/// `nginx -t` runs before any reload; a failed test or reload puts the old tree and conf back
/// and prints `NGINX_TEST_FAILED` or `NGINX_START_FAILED`, success prints `SWAP_OK`. A `stage`
/// that is not a `parse_site_stage` path yields a script that does nothing.
pub(crate) fn build_site_swap(sudo: &str, stage: &str, conf: &str) -> String {
    if !is_stage_path(stage) {
        return "echo SWAP_INVALID_STAGE\nexit 1".to_string();
    }
    let delim = format!("NGINXCONF_EOF_{}", uuid::Uuid::new_v4().simple());
    let write = super::server_config::build_atomic_file_write(
        sudo,
        "/etc/nginx/conf.d",
        "tt-camouflage.conf",
        &delim,
        conf,
    );
    // The decoy of the WEB proxy listens on the port of the site. After a move to another port the
    // old one may belong to another program, and nginx would not start any more.
    let web = site_conf_port(conf).map_or(String::new(), |port| {
        format!(
            "if {sudo}test -f {WEB_DECOY_CONF} && ! {sudo}grep -qF 'listen {} ' {WEB_DECOY_CONF}; then {sudo}rm -f {WEB_DECOY_CONF}; {sudo}rm -rf {SITE_PARTS_DIR}; fi\n",
            web_decoy_origin(port)
        )
    });
    format!(
        "{sudo}mkdir -p {CAMOUFLAGE_DIR} /etc/nginx/conf.d\n\
if {sudo}test -f {NGINX_CONF_PATH}; then {sudo}cp -p {NGINX_CONF_PATH} {NGINX_CONF_BACKUP}; else {sudo}rm -f {NGINX_CONF_BACKUP}; fi\n\
{write}\n\
{web}\
{sudo}chmod 0644 {NGINX_CONF_PATH}\n\
{sudo}chmod -R a+rX {stage}\n\
{sudo}rm -rf {SITE_PREV}\n\
TT_FAIL=\"\"\n\
TT_ASIDE=\"\"\n\
TT_MOVED=\"\"\n\
if {sudo}test -d {SITE_ROOT}; then\n\
  if {sudo}mv {SITE_ROOT} {SITE_PREV}; then TT_ASIDE=1; else TT_FAIL=SWAP_MOVE_FAILED; fi\n\
fi\n\
if [ -z \"$TT_FAIL\" ]; then\n\
  if {sudo}mv {stage} {SITE_ROOT}; then TT_MOVED=1; else TT_FAIL=SWAP_MOVE_FAILED; fi\n\
fi\n\
if [ -z \"$TT_FAIL\" ]; then\n\
  if {sudo}nginx -t >/dev/null 2>&1; then\n\
    {sudo}systemctl enable nginx >/dev/null 2>&1 || true\n\
    {sudo}systemctl reload-or-restart nginx >/dev/null 2>&1 || TT_FAIL=NGINX_START_FAILED\n\
  else\n\
    TT_FAIL=NGINX_TEST_FAILED\n\
  fi\n\
fi\n\
if [ -z \"$TT_FAIL\" ]; then\n\
  echo SWAP_OK\n\
else\n\
  if [ -n \"$TT_MOVED\" ]; then {sudo}rm -rf {SITE_ROOT}; fi\n\
  if [ -n \"$TT_ASIDE\" ]; then {sudo}mv {SITE_PREV} {SITE_ROOT}; fi\n\
  if {sudo}test -d {stage}; then {sudo}rm -rf {stage}; fi\n\
  if {sudo}test -f {NGINX_CONF_BACKUP}; then {sudo}mv -f {NGINX_CONF_BACKUP} {NGINX_CONF_PATH}; else {sudo}rm -f {NGINX_CONF_PATH}; fi\n\
  echo \"$TT_FAIL\"\n\
fi"
    )
}

/// Only `SWAP_OK` counts; every failure token (and silence) maps to the web-server error.
pub(crate) fn parse_site_swap(out: &str) -> Result<(), &'static str> {
    if out.lines().any(|line| line.trim() == "SWAP_OK") {
        Ok(())
    } else {
        Err("CAMOUFLAGE_WEB_SERVER_FAILED")
    }
}

/// Is the nginx on this server one the app can use (R2-CAM-WR-05, D-13)? The site needs a local
/// web server that reads `/etc/nginx/conf.d/*.conf` and is a real host service. Prints
/// `NGINX_USABLE` only when `nginx -t` passes, `systemctl cat nginx.service` works and the
/// dump of the loaded configuration (`nginx -T`, filtered on the server, so its text never
/// leaves it) includes the `conf.d` folder; otherwise `NGINX_UNUSABLE`. Read-only.
pub(crate) fn build_nginx_usable_probe(sudo: &str) -> String {
    format!(
        "if {sudo}nginx -t >/dev/null 2>&1 && {sudo}systemctl cat nginx.service >/dev/null 2>&1 && {sudo}nginx -T 2>/dev/null | grep -qE '^[[:space:]]*include[[:space:]]+(/etc/nginx/)?conf\\.d/\\*\\.conf[[:space:]]*;'; then echo NGINX_USABLE; else echo NGINX_UNUSABLE; fi"
    )
}

pub(crate) fn nginx_usable(out: &str) -> bool {
    out.lines().any(|line| line.trim() == "NGINX_USABLE")
}

/// Drop the kept previous site and conf once the change is verified and the guard is disarmed.
pub(crate) fn build_site_prev_cleanup(sudo: &str) -> String {
    format!("{sudo}rm -rf {SITE_PREV}\n{sudo}rm -f {NGINX_CONF_BACKUP}")
}

const REMOVAL_COMMON: &str = r#"systemctl stop @GUARD@.timer 2>/dev/null || true
systemctl stop @GUARD@.service 2>/dev/null || true
rm -f @CONF@ @WEB_DECOY@
rm -rf @SITE_PARTS@
rm -rf @SITE_ROOT@ @SITE_PREV@ /var/www/.tt-site-stage.*
rm -rf @CAMOUFLAGE_DIR@
"#;

const REMOVAL_OURS: &str = r#"TT_NGX_PKG=$(cat @MARKER@ 2>/dev/null | tr -cd 'a-z0-9.-')
case "$TT_NGX_PKG" in
  nginx-light|nginx|nginx-full|nginx-core) ;;
  *) TT_NGX_PKG="" ;;
esac
TT_NGX_OK=""
if [ -n "$TT_NGX_PKG" ] && command -v apt-get >/dev/null 2>&1 && command -v apt-mark >/dev/null 2>&1 && command -v timeout >/dev/null 2>&1; then
  TT_NGX_LIST=$(apt-get -s purge "$TT_NGX_PKG" nginx-common </dev/null 2>/dev/null | grep -E '^(Remv|Purg) ' | cut -d' ' -f2)
  if [ -n "$TT_NGX_LIST" ]; then
    TT_NGX_OK=1
    for TT_N in $TT_NGX_LIST; do
      TT_N=${TT_N%%:*}
      case "$TT_N" in
        "$TT_NGX_PKG"|nginx-common) ;;
        nginx|nginx-core|nginx-full|nginx-light|libnginx-mod-*)
          if ! apt-mark showauto "$TT_N" </dev/null 2>/dev/null | grep -qx "$TT_N"; then TT_NGX_OK=""; fi ;;
        *) TT_NGX_OK="" ;;
      esac
    done
  fi
fi
if [ -n "$TT_NGX_OK" ]; then
  systemctl stop nginx 2>/dev/null || true
  systemctl disable nginx 2>/dev/null || true
  if DEBIAN_FRONTEND=noninteractive timeout 150 apt-get purge -y "$TT_NGX_PKG" nginx-common -o DPkg::Lock::Timeout=30 </dev/null >/dev/null 2>&1; then
    rm -f @MARKER@
  else
    echo NGINX_KEPT
  fi
else
  # The running master still holds the removed site (its loopback port); reload so the port is
  # free for a later enable.
  if command -v nginx >/dev/null 2>&1 && nginx -t >/dev/null 2>&1; then
    systemctl reload nginx >/dev/null 2>&1 || true
  fi
  echo NGINX_KEPT
fi
"#;

const REMOVAL_FOREIGN: &str = r#"if command -v nginx >/dev/null 2>&1 && nginx -t >/dev/null 2>&1; then
  systemctl reload nginx >/dev/null 2>&1 || true
fi
"#;

/// Remove what the app put on the server for the site (no inner `sudo`: the toggle-off path and
/// the full uninstall run it as root). It takes the app's conf, the site tree and its kept
/// copies, the staging folders, the camouflage state folder and the guard.
///
/// `nginx_pkg_ours` is true only when the ownership marker says the app installed nginx; then
/// the package named in the marker is purged with `nginx-common` and the marker is removed,
/// but only when a simulated purge (`apt-get -s purge`, stdin closed) would remove nothing
/// besides the marked package, `nginx-common` and auto-installed `libnginx-mod-*` modules
/// (R2-CAM-WR-08, D-21, the D-23 pattern). Anything else, a missing `apt-get`, or a failed
/// purge prints `NGINX_KEPT` and leaves the marker, so a later removal can decide again.
/// Otherwise nginx is left as it is and only reloaded after a passing `nginx -t`. The
/// administrator's sites are never touched and `vpn.toml` is not edited here. The files of the WEB
/// proxy live in the site and go with it.
pub(crate) fn build_site_files_removal(nginx_pkg_ours: bool) -> String {
    let tail = if nginx_pkg_ours {
        REMOVAL_OURS
    } else {
        REMOVAL_FOREIGN
    };
    format!("{REMOVAL_COMMON}{tail}")
        .replace("@GUARD@", GUARD_UNIT)
        .replace("@CONF@", NGINX_CONF_PATH)
        .replace("@WEB_DECOY@", WEB_DECOY_CONF)
        .replace("@SITE_PARTS@", SITE_PARTS_DIR)
        .replace("@SITE_ROOT@", SITE_ROOT)
        .replace("@SITE_PREV@", SITE_PREV)
        .replace("@CAMOUFLAGE_DIR@", CAMOUFLAGE_DIR)
        .replace("@MARKER@", NGINX_MARKER_PATH)
}

// ── Progress events, upload and the verified enable pipeline (39-09) ────────────────────

/// Step keys the camouflage window shows (UI-SPEC S5). The events carry these keys and a
/// status only, never a message, a file name or a path (D-29).
pub(crate) const STEP_PREFLIGHT: &str = "preflight";
pub(crate) const STEP_INSTALL_WEB_SERVER: &str = "install_web_server";
pub(crate) const STEP_PREPARE_PAGE: &str = "prepare_page";
pub(crate) const STEP_CONNECT_SITE: &str = "connect_site";
pub(crate) const STEP_RESTART: &str = "restart";
pub(crate) const STEP_VERIFY_SITE: &str = "verify_site";
pub(crate) const STEP_VERIFY_VPN: &str = "verify_vpn";
pub(crate) const STEP_SAVE_MANUAL: &str = "save_manual";
pub(crate) const STEP_RESTORE_SETTINGS: &str = "restore_settings";
pub(crate) const STEP_REMOVE_PAGE: &str = "remove_page";

pub(crate) const STATUS_RUNNING: &str = "running";
pub(crate) const STATUS_DONE: &str = "done";
pub(crate) const STATUS_FAILED: &str = "failed";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CamouflageStepPayload {
    pub(crate) step: String,
    pub(crate) status: String,
}

pub(crate) fn camouflage_step_payload(step: &str, status: &str) -> CamouflageStepPayload {
    CamouflageStepPayload {
        step: step.to_string(),
        status: status.to_string(),
    }
}

pub(crate) fn emit_camouflage_step(app: &tauri::AppHandle, step: &str, status: &str) {
    let _ = app.emit("camouflage-step", camouflage_step_payload(step, status));
}

/// Where the pipeline reports its steps. The panel emits events; the wizard passes its own
/// deploy-step reporter.
pub(crate) trait CamouflageProgress: Send + Sync {
    fn step(&self, key: &str, status: &str);

    /// The run was cancelled by the caller (the wizard's cancel or restart, or the panel's cancel
    /// of a site switch-on or replacement). The pipeline asks at each step boundary and stops
    /// through its normal rollback. The panel's switch-off, publish, back-to-built-in and
    /// retry-restore never cancel.
    fn cancelled(&self) -> bool {
        false
    }
}

/// The steps in the order a window saw them. Cancels when a named step has finished.
#[cfg(test)]
#[derive(Default)]
pub(super) struct SeenSteps {
    pub(super) seen: Mutex<Vec<String>>,
    pub(super) cancel_after: Option<&'static str>,
}

#[cfg(test)]
impl CamouflageProgress for SeenSteps {
    fn step(&self, key: &str, status: &str) {
        self.seen.lock().unwrap().push(format!("{key}:{status}"));
    }

    fn cancelled(&self) -> bool {
        self.cancel_after.is_some_and(|key| {
            let done = format!("{key}:{STATUS_DONE}");
            self.seen.lock().unwrap().contains(&done)
        })
    }
}

/// Runs one step and reports how it went.
pub(super) async fn reported<T>(
    progress: &dyn CamouflageProgress,
    key: &str,
    work: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    progress.step(key, STATUS_RUNNING);
    let result = work.await;
    let status = if result.is_ok() {
        STATUS_DONE
    } else {
        STATUS_FAILED
    };
    progress.step(key, status);
    result
}

/// `Err(SSH_DEPLOY_CANCELLED|superseded)` when the caller cancelled the run. The enable pipeline
/// calls it at every step boundary; after the guard is armed the error flows into the rollback
/// like any failure.
pub(crate) fn check_not_cancelled(progress: &dyn CamouflageProgress) -> Result<(), String> {
    if progress.cancelled() {
        Err("SSH_DEPLOY_CANCELLED|superseded".to_string())
    } else {
        Ok(())
    }
}

/// The panel's cancel flag, split from the reporter so it can be tested without an app handle.
/// Without a flag it never cancels.
pub(crate) struct PanelCancel(Option<Arc<AtomicBool>>);

impl PanelCancel {
    pub(crate) fn none() -> Self {
        Self(None)
    }

    pub(crate) fn watching(flag: Arc<AtomicBool>) -> Self {
        Self(Some(flag))
    }

    pub(crate) fn is_set(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }
}

/// The panel's reporter: one `camouflage-step` event per call. Built with a cancel flag only for
/// the site switch-on and the replacement of a hand-made site.
pub(crate) struct PanelProgress {
    app: tauri::AppHandle,
    cancel: PanelCancel,
}

impl PanelProgress {
    pub(crate) fn new(app: tauri::AppHandle) -> Self {
        Self {
            app,
            cancel: PanelCancel::none(),
        }
    }

    pub(crate) fn with_cancel(app: tauri::AppHandle, flag: Arc<AtomicBool>) -> Self {
        Self {
            app,
            cancel: PanelCancel::watching(flag),
        }
    }
}

impl CamouflageProgress for PanelProgress {
    fn step(&self, key: &str, status: &str) {
        emit_camouflage_step(&self.app, key, status);
    }

    fn cancelled(&self) -> bool {
        self.cancel.is_set()
    }
}

/// The reporter of another window of the panel: the same two words per step, under the name that
/// window listens to.
pub(super) struct WindowSteps {
    pub(super) app: tauri::AppHandle,
    pub(super) event: &'static str,
    pub(super) cancel: PanelCancel,
}

impl CamouflageProgress for WindowSteps {
    fn step(&self, key: &str, status: &str) {
        let _ = self
            .app
            .emit(self.event, camouflage_step_payload(key, status));
    }

    fn cancelled(&self) -> bool {
        self.cancel.is_set()
    }
}

/// Holds the panel's cancel flag for one run (R4-2). It is taken only after the site lock is held,
/// so a call refused as busy never erases a cancel meant for the run in progress, and it is
/// cleared on every exit of the run that owns it (the drop runs before the lock is released), so
/// a late click never pre-cancels the next run.
pub(crate) struct CancelFlagGuard(Arc<AtomicBool>);

impl CancelFlagGuard {
    pub(crate) fn take(flag: Arc<AtomicBool>) -> Self {
        flag.store(false, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for CancelFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// The code the window gets for a failed panel run. The pipeline's cancel code
/// (`SSH_DEPLOY_CANCELLED|superseded` before the guard, `SSH_DEPLOY_CANCELLED|restored` after the
/// rollback) becomes `CAMOUFLAGE_CANCELLED` / `CAMOUFLAGE_CANCELLED|restored`; every other code
/// passes through. Fixed codes only: nothing about the server reaches the window.
pub(crate) fn panel_cancel_code(code: &str) -> String {
    let mut parts = code.split('|');
    if parts.next() != Some("SSH_DEPLOY_CANCELLED") {
        return code.to_string();
    }
    if parts.next() == Some("restored") {
        "CAMOUFLAGE_CANCELLED|restored".to_string()
    } else {
        "CAMOUFLAGE_CANCELLED".to_string()
    }
}

// ── Upload (T-39-38, T-39-39) ───────────────────────────────────────────────────────────

/// A path inside the staged site: relative, no empty, `.` or `..` segment, and only
/// `[A-Za-z0-9._-]` inside a segment. Everything that reaches a command line passes this first.
pub(crate) fn is_safe_site_path(rel: &str) -> bool {
    !rel.is_empty()
        && rel.len() <= 200
        && rel.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        })
}

/// The command that creates the parent folder and writes stdin into one staged file, in ONE
/// privileged shell (CAM-WR-03): with two commands the first one could take the channel's stdin
/// (a `sudo` that asks for a password reads it) and the file would arrive short or empty. Paths
/// sit in single quotes (the whitelist leaves no quote to close them) and are passed as
/// arguments, so the script text never holds them; the bytes are not in the text at all: they
/// travel on the channel's stdin. The redirect runs inside the privileged shell, because the
/// staging folder belongs to root.
pub(crate) fn build_upload_command(sudo: &str, stage: &str, rel: &str) -> Result<String, String> {
    if !is_stage_path(stage) {
        return Err("the upload target is not a staging folder of the app".to_string());
    }
    if !is_safe_site_path(rel) {
        return Err("the upload path is not allowed".to_string());
    }
    let target = format!("{stage}/{rel}");
    let parent = match rel.rsplit_once('/') {
        Some((dir, _)) => format!("{stage}/{dir}"),
        None => stage.to_string(),
    };
    Ok(format!(
        "{sudo}sh -c 'mkdir -p \"$1\" && cat > \"$2\"' tt-upload '{parent}' '{target}'"
    ))
}

/// Upload every file into the staging folder, one exec channel per file. A refused path, a
/// channel error or a non-zero exit is `CAMOUFLAGE_UPLOAD_FAILED`; nothing about the file is
/// reported (D-29).
pub(crate) async fn upload_site_files(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
    stage: &str,
    files: &[(String, Vec<u8>)],
) -> Result<(), String> {
    for (rel, bytes) in files {
        if !is_safe_site_path(rel) {
            return Err("CAMOUFLAGE_UPLOAD_FAILED".to_string());
        }
        let command = build_upload_command(sudo, stage, rel)
            .map_err(|_| "CAMOUFLAGE_UPLOAD_FAILED".to_string())?;
        let (_, code) = exec_with_stdin_quiet(handle, &command, bytes)
            .await
            .map_err(|_| "CAMOUFLAGE_UPLOAD_FAILED".to_string())?;
        if code != 0 {
            return Err("CAMOUFLAGE_UPLOAD_FAILED".to_string());
        }
    }
    Ok(())
}

// ── Small builders and parsers of the pipeline ──────────────────────────────────────────

/// Read `vpn.toml` as root.
pub(crate) fn build_vpn_toml_read(sudo: &str) -> String {
    format!("{sudo}cat {}", crate::ssh::ENDPOINT_CONFIG)
}

/// The way back, prepared before anything changes: a copy of `vpn.toml`, the current nginx conf
/// (when there is one), no stale previous tree and a record of whether the app's site already
/// existed. The guard's restore script puts these back. A saved copy that already exists is
/// never overwritten (it is the original of an unfinished change): the script prints
/// `BACKUP_FAILED` and stops. The copy of `vpn.toml` is made under a temporary name, proved
/// equal to the original with `cmp` and only then published under its final name, so a cut-off
/// copy can never be restored over the real file (R2-CAM-WR-01); any failure removes the
/// temporary file and publishes nothing. An old restored mark is cleared. Prints `BACKUP_OK`
/// only when every copy worked.
pub(crate) fn build_site_backup(sudo: &str) -> String {
    format!(
        "{sudo}mkdir -p {CAMOUFLAGE_DIR} || exit 1\n\
{sudo}chmod 0700 {CAMOUFLAGE_DIR} || exit 1\n\
if {sudo}test -e {CAMOUFLAGE_VPN_BACKUP}; then echo BACKUP_FAILED; exit 1; fi\n\
{sudo}rm -f {CAMOUFLAGE_CHANGE_DONE} || exit 1\n\
{sudo}rm -f {CAMOUFLAGE_RESTORED_MARK} || exit 1\n\
if {sudo}test -f {CAMOUFLAGE_STATE_PATH}; then TT_EXISTED=1; else TT_EXISTED=0; fi\n\
printf 'site_existed=%s\\n' \"$TT_EXISTED\" | {sudo}tee {CAMOUFLAGE_CHANGE_RECORD} >/dev/null || exit 1\n\
{sudo}chmod 0600 {CAMOUFLAGE_CHANGE_RECORD} || exit 1\n\
{sudo}cp -a {vpn} {CAMOUFLAGE_VPN_BACKUP}.tmp && {sudo}cmp -s {vpn} {CAMOUFLAGE_VPN_BACKUP}.tmp && {sudo}mv -f {CAMOUFLAGE_VPN_BACKUP}.tmp {CAMOUFLAGE_VPN_BACKUP} || {{ {sudo}rm -f {CAMOUFLAGE_VPN_BACKUP}.tmp; exit 1; }}\n\
{sudo}rm -rf {SITE_PREV}\n\
if {sudo}test -f {NGINX_CONF_PATH}; then {sudo}cp -p {NGINX_CONF_PATH} {NGINX_CONF_BACKUP} || exit 1; else {sudo}rm -f {NGINX_CONF_BACKUP}; fi\n\
echo BACKUP_OK",
        vpn = crate::ssh::ENDPOINT_CONFIG
    )
}

/// Clear the leftovers of a change that already finished: its saved copy (never restored, see
/// `RESTORE_TEMPLATE`), its record and its done marker, in that order. Prints `STALE_CLEARED`
/// only when the saved copy is gone.
pub(crate) fn build_stale_change_clear(sudo: &str) -> String {
    format!(
        "{sudo}rm -f {CAMOUFLAGE_VPN_BACKUP}\n\
{sudo}rm -f {CAMOUFLAGE_CHANGE_RECORD}\n\
{sudo}rm -f {CAMOUFLAGE_CHANGE_DONE}\n\
if {sudo}test -f {CAMOUFLAGE_VPN_BACKUP}; then echo STALE_KEPT; else echo STALE_CLEARED; fi"
    )
}

pub(crate) fn stale_change_cleared(out: &str) -> bool {
    out.lines().any(|line| line.trim() == "STALE_CLEARED")
}

/// Close a verified change. The done marker is written first, so a copy that outlives a failed
/// removal is recognised as stale; then the saved copy goes, then the record, and the marker
/// goes last. Prints `CHANGE_FINISHED` only when the saved copy is gone.
pub(crate) fn build_change_finish(sudo: &str) -> String {
    format!(
        "{sudo}touch {CAMOUFLAGE_CHANGE_DONE} || exit 1\n\
{sudo}rm -f {CAMOUFLAGE_VPN_BACKUP} || exit 1\n\
{sudo}rm -f {CAMOUFLAGE_CHANGE_RECORD}\n\
{sudo}rm -f {CAMOUFLAGE_CHANGE_DONE}\n\
if {sudo}test -f {CAMOUFLAGE_VPN_BACKUP}; then echo CHANGE_PENDING; else echo CHANGE_FINISHED; fi"
    )
}

pub(crate) fn change_finished(out: &str) -> bool {
    out.lines().any(|line| line.trim() == "CHANGE_FINISHED")
}

/// Drop the record of a change whose restore was confirmed (the saved copy went with it).
pub(crate) fn build_change_record_removal(sudo: &str) -> String {
    format!("{sudo}rm -f {CAMOUFLAGE_CHANGE_RECORD}")
}

/// Read what the unfinished change recorded (read-only; an absent record prints nothing).
pub(crate) fn build_change_record_read(sudo: &str) -> String {
    format!("{sudo}cat {CAMOUFLAGE_CHANGE_RECORD} 2>/dev/null || true")
}

/// Did the app's site already run before the unfinished change? Anything but an explicit
/// `site_existed=0` counts as yes, so an unreadable record never makes the retry delete files.
pub(crate) fn change_record_site_existed(out: &str) -> bool {
    !out.lines().any(|line| line.trim() == "site_existed=0")
}

/// Ownership proof for nginx: the marker exists only when the app installed the package.
pub(crate) fn build_nginx_marker_probe(sudo: &str) -> String {
    format!(
        "{sudo}test -f {NGINX_MARKER_PATH} && echo NGINX_MARKER_PRESENT || echo NGINX_MARKER_ABSENT"
    )
}

pub(crate) fn nginx_marker_present(out: &str) -> bool {
    out.lines()
        .any(|line| line.trim() == "NGINX_MARKER_PRESENT")
}

/// Should the switch-off remove the nginx package? The marker is the ownership proof; the
/// state flag is only a remembered copy of it. A removal that once printed `NGINX_KEPT` leaves
/// the marker in place, and a later switch-on must not lose the ownership because the copy
/// said no. An empty or failed marker read falls back to the state, never to a purge.
pub(crate) fn nginx_removal_owned(state_owned: bool, marker_out: &str) -> bool {
    state_owned || nginx_marker_present(marker_out)
}

/// The `nginx_owned` fact a switch-on commits to the state: it stays true when the earlier
/// state said so, when this run installed nginx, or when the marker proves an earlier run did.
pub(crate) fn nginx_owned_after_enable(
    was_ours: bool,
    installed_now: bool,
    marker_out: &str,
) -> bool {
    was_ours || installed_now || nginx_marker_present(marker_out)
}

/// Refuse a new change while an earlier one is unfinished (`CAMOUFLAGE_BUSY`, before anything
/// is backed up or changed); the leftovers of a finished change are cleared first.
async fn settle_pending_change(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
    pending: PendingChange,
) -> Result<(), String> {
    match pending {
        PendingChange::None => {}
        PendingChange::InProgress | PendingChange::Unfinished => {
            return Err("CAMOUFLAGE_BUSY".to_string());
        }
        PendingChange::Finished => {
            let (out, _) = exec_command_quiet(handle, &build_stale_change_clear(sudo)).await?;
            stale_change_cleared(&out)
                .then_some(())
                .ok_or_else(|| "CAMOUFLAGE_BUSY".to_string())?;
        }
    }
    // The other holder of a copy of vpn.toml: the guard of an IPv6 switch that was cut off.
    super::server_config::refuse_while_site_change_pending(handle, sudo).await
}

/// Servers with work going on in this app: what is changed there, and `host:port`.
fn site_locks() -> &'static Mutex<HashSet<String>> {
    static LOCKS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Holds one lock of one server until it is dropped.
pub(crate) struct SiteLockGuard {
    key: String,
}

impl Drop for SiteLockGuard {
    fn drop(&mut self) {
        site_locks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.key);
    }
}

/// `None` while the same work goes on at the same server. The key never reaches a log line or an
/// error string.
fn lock_server(work: &str, host: &str, port: u16) -> Option<SiteLockGuard> {
    let key = format!("{work} at {}:{port}", host.to_ascii_lowercase());
    let mut held = site_locks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Built only when the key is ours: a guard that is dropped gives the lock back.
    held.insert(key.clone()).then(|| SiteLockGuard { key })
}

/// One site action per server at a time in this app: a second click, a second window or a
/// retry right after a lost connection is refused with `CAMOUFLAGE_BUSY` (D-18). Another host
/// or another SSH port is never blocked.
pub(crate) fn acquire_site_lock(host: &str, port: u16) -> Result<SiteLockGuard, String> {
    lock_server("site", host, port).ok_or_else(|| "CAMOUFLAGE_BUSY".to_string())
}

/// The same for whatever writes the settings of the Telegram proxy. Work that needs both locks
/// takes this one first.
pub(crate) fn acquire_proxy_lock(host: &str, port: u16) -> Result<SiteLockGuard, String> {
    lock_server("telegram proxy", host, port).ok_or_else(|| "MTPROTO_BUSY".to_string())
}

/// The service state, read in a fresh exec after a restart.
const ENDPOINT_ACTIVE_PROBE: &str = "systemctl is-active trusttunnel";

pub(crate) fn endpoint_is_active(out: &str) -> bool {
    out.trim() == "active"
}

/// An unauthenticated CONNECT through the endpoint got `code` (the answer its `vpn.toml` sets),
/// so the endpoint and not the site handles tunnel requests.
pub(crate) fn connect_answers(out: &str, code: u16) -> bool {
    let expected = format!("CONNECT={code}");
    out.lines().any(|line| line.trim() == expected)
}

/// Errors the SSH layer returns when the session itself is gone.
pub(crate) fn is_connection_error(error: &str) -> bool {
    error.starts_with("SSH_CHANNEL_FAILED") || error.starts_with("SSH_EXEC_FAILED")
}

pub(crate) async fn read_camouflage_probe(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> Result<CamouflageProbe, String> {
    let (out, _) = exec_command_quiet(handle, &build_camouflage_probe(sudo)).await?;
    Ok(parse_camouflage_probe(&out))
}

enum EndpointPoll {
    Active,
    Inactive,
    Lost,
}

/// Poll the service state in fresh execs for up to 20 s. The restart begins a second after it was
/// asked for (`ssh::restart`), and the old process still shows as active until then, so the first
/// look comes after a pause and the endpoint must answer `active` twice in a row.
async fn poll_endpoint_active(handle: &client::Handle<SshHandler>) -> EndpointPoll {
    tokio::time::sleep(Duration::from_secs(3)).await;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut streak = 0u32;
    loop {
        match exec_command_quiet(handle, ENDPOINT_ACTIVE_PROBE).await {
            Ok((out, _)) if endpoint_is_active(&out) => {
                streak += 1;
                if streak >= 2 {
                    return EndpointPoll::Active;
                }
            }
            Ok(_) => streak = 0,
            Err(error) if is_connection_error(&error) => return EndpointPoll::Lost,
            Err(_) => streak = 0,
        }
        if Instant::now() >= deadline {
            return EndpointPoll::Inactive;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Wait for the restarted endpoint. A session that dropped with the restart, or fell silent with it
/// (over the server's own VPN it gets no goodbye), is replaced by a fresh connection, which is
/// returned so the caller continues on it; a loss after that is `CAMOUFLAGE_CONNECTION_LOST` (the
/// armed guard then restores the server).
async fn confirm_endpoint(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    params: &SshParams,
) -> Result<Option<client::Handle<SshHandler>>, String> {
    let fresh = crate::ssh::restart::connection_after_restart(app, handle, params)
        .await
        .map_err(|_| "CAMOUFLAGE_CONNECTION_LOST".to_string())?;
    match poll_endpoint_active(fresh.as_ref().unwrap_or(handle)).await {
        EndpointPoll::Active => Ok(fresh),
        EndpointPoll::Inactive => Err("CAMOUFLAGE_VPN_CHECK_FAILED".to_string()),
        EndpointPoll::Lost => {
            let fresh = reconnect_after_restart(app, params).await?;
            match poll_endpoint_active(&fresh).await {
                EndpointPoll::Active => Ok(Some(fresh)),
                EndpointPoll::Inactive => Err("CAMOUFLAGE_VPN_CHECK_FAILED".to_string()),
                EndpointPoll::Lost => Err("CAMOUFLAGE_CONNECTION_LOST".to_string()),
            }
        }
    }
}

/// How often the server-side check runs before it counts as failed: the endpoint may need a
/// moment to open its listener after the restart.
const VERIFY_ATTEMPTS: u32 = 2;

/// Run a CONNECT-check script until the endpoint answers `code`: `VERIFY_ATTEMPTS` runs, 3 s
/// apart, like the enable's own check (R2-CAM-WR-02). An exec error is a failed attempt, so a
/// listener that is still opening does not fail a disable, a rollback or a retry on its first
/// look.
async fn check_connect_with_retry(
    handle: &client::Handle<SshHandler>,
    script: &str,
    code: u16,
) -> bool {
    for attempt in 0..VERIFY_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        if matches!(
            exec_command_quiet(handle, script).await,
            Ok((out, _)) if connect_answers(&out, code)
        ) {
            return true;
        }
    }
    false
}

// ── Enable (D-13, D-17) ─────────────────────────────────────────────────────────────────

/// Switch the built-in site on and prove it. The order is the safety argument:
/// every read-only decision first, then the web server (a slow package manager must not run
/// inside the guard window), then the way back (a copy of the settings and the dead-man guard),
/// then the changes, then the server-side check, and only a passed check disarms the guard. `replace_manual` is set by the replace action after the hand-made block was saved.
pub(crate) async fn camouflage_enable_inner(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    params: &SshParams,
    sudo: &str,
    progress: &dyn CamouflageProgress,
    replace_manual: bool,
) -> Result<CamouflageStatus, String> {
    progress.step(STEP_PREFLIGHT, STATUS_RUNNING);
    let preflight: Result<(CamouflageProbe, String, u16, u16), String> = async {
        let probe = read_camouflage_probe(handle, sudo).await?;
        settle_pending_change(handle, sudo, probe.pending).await?;
        let host = probe
            .hostname
            .clone()
            .ok_or_else(|| "CAMOUFLAGE_UNAVAILABLE".to_string())?;
        if probe.rp_present && probe.state.is_none() && !replace_manual {
            return Err("CAMOUFLAGE_MANUAL_SITE".to_string());
        }
        let vpn_port = read_vpn_port(handle, app, sudo)
            .await
            .ok_or_else(|| "CAMOUFLAGE_UNAVAILABLE".to_string())?;
        let cert_script = build_cert_real_probe(sudo, &host, vpn_port)?;
        let (cert_out, _) = exec_command_quiet(handle, &cert_script).await?;
        if classify_cert_probe(&cert_out) == CertProbe::NotReal {
            return Err("CAMOUFLAGE_CERT_NOT_REAL".to_string());
        }
        let (site_out, _) = exec_command_quiet(handle, &build_site_preflight(sudo)).await?;
        let site = parse_site_preflight(&site_out);
        let holder = site.first_port_holder.as_deref().unwrap_or("unknown");
        let Some(site_port) = site.site_port.port() else {
            crate::logging::log_app(
                "WARN",
                &format!(
                    "[camouflage] no free site port in {SITE_PORT_FIRST}-{SITE_PORT_LAST} ({SITE_PORT_FIRST} held by {holder})"
                ),
            );
            return Err("CAMOUFLAGE_PORT_IN_USE".to_string());
        };
        if site_port != SITE_PORT_FIRST && matches!(site.site_port, SitePort::Free(_)) {
            crate::logging::log_app(
                "INFO",
                &format!(
                    "[camouflage] {SITE_PORT_FIRST} held by {holder}; the site takes port {site_port}"
                ),
            );
        }
        if !site.disk_ok {
            return Err("CAMOUFLAGE_DISK_LOW".to_string());
        }
        Ok((probe, host, vpn_port, site_port))
    }
    .await;
    let (probe, host, vpn_port, site_port) = match preflight {
        Ok(found) => found,
        Err(code) => {
            progress.step(STEP_PREFLIGHT, STATUS_FAILED);
            return Err(code);
        }
    };
    progress.step(STEP_PREFLIGHT, STATUS_DONE);
    // Cancelled so far: nothing has changed on the server, so the run just ends.
    check_not_cancelled(progress)?;

    // A site the app already runs keeps its seed (a repair shows the same page) and its
    // ownership facts; a new one draws a fresh seed.
    let existing = probe.state.clone();
    let seed = existing
        .as_ref()
        .map(|state| state.seed)
        .unwrap_or_else(rand::random::<u64>);
    let nginx_was_ours = existing.as_ref().is_some_and(|state| state.nginx_owned);
    let foreign_saved =
        replace_manual || existing.as_ref().is_some_and(|state| state.foreign_saved);

    // The web server comes first and outside the guard window: the install changes nothing the
    // restore needs, may wait for the package manager for minutes, and is bounded by its own
    // product-side timeout instead of the guard's.
    progress.step(STEP_INSTALL_WEB_SERVER, STATUS_RUNNING);
    let ensured = match tokio::time::timeout(
        NGINX_ENSURE_TIMEOUT,
        exec_command_quiet(handle, &build_nginx_ensure(sudo)),
    )
    .await
    {
        Ok(Ok((nginx_out, _))) => parse_nginx_ensure(&nginx_out).map_err(str::to_string),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("CAMOUFLAGE_WEB_SERVER_FAILED".to_string()),
    };
    let installed_now = match ensured {
        Ok(installed) => installed,
        Err(code) => {
            progress.step(STEP_INSTALL_WEB_SERVER, STATUS_FAILED);
            return Err(code);
        }
    };
    progress.step(STEP_INSTALL_WEB_SERVER, STATUS_DONE);

    // Until the guard is armed a failure has only nginx to undo, and only when this run
    // installed it on a server that had no site.
    let mut backup_started = false;
    let prepared: Result<(), String> = async {
        check_not_cancelled(progress)?;
        // The site needs a web server the app can use (R2-CAM-WR-05, D-13). The check comes
        // before the copy and the guard, so an unusable nginx is refused with nothing changed
        // and without two endpoint restarts.
        let (usable_out, _) = exec_command_quiet(handle, &build_nginx_usable_probe(sudo)).await?;
        if !nginx_usable(&usable_out) {
            return Err("CAMOUFLAGE_WEB_SERVER_FAILED".to_string());
        }
        backup_started = true;
        let (backup_out, backup_code) =
            exec_command_quiet(handle, &build_site_backup(sudo)).await?;
        // A saved copy appeared since the probe: another change owns it, so nothing is touched.
        if backup_out.contains("BACKUP_FAILED") {
            return Err("CAMOUFLAGE_BUSY".to_string());
        }
        if backup_code != 0 || !backup_out.contains("BACKUP_OK") {
            return Err("CAMOUFLAGE_WEB_SERVER_FAILED".to_string());
        }
        Ok(())
    }
    .await;
    if let Err(code) = prepared {
        // A busy server keeps its folder: the saved copies in it belong to the other change.
        // Any other failure of the backup step leaves nothing that is worth keeping (the
        // preflight settled every earlier change and the site lock is held), so the copy, the
        // record and the marker it may have left go (R2-CAM-WR-01).
        if backup_started && code != "CAMOUFLAGE_BUSY" {
            let _ = exec_command_quiet(handle, &build_stale_change_clear(sudo)).await;
        }
        if installed_now && existing.is_none() && code != "CAMOUFLAGE_BUSY" {
            let removal = as_root(sudo, &build_site_files_removal(true));
            let _ = exec_command_quiet(handle, &removal).await;
        }
        return Err(code);
    }

    // A guard that cannot be armed is reported on the page step (R2-CAM-IN-03): the preflight
    // already finished.
    let mut current_step = STEP_PREPARE_PAGE;
    let mut reconnected: Option<client::Handle<SshHandler>> = None;
    let outcome: Result<CamouflageStatus, String> = async {
        let (arm_out, arm_code) = exec_command_quiet(handle, &build_guard_arm(sudo)).await?;
        (arm_code == 0 && arm_out.contains("GUARD_ARMED"))
            .then_some(())
            .ok_or_else(|| "CAMOUFLAGE_GUARD_FAILED".to_string())?;

        // From here a cancel is a failure like any other: the rollback puts the server back.
        check_not_cancelled(progress)?;
        current_step = STEP_PREPARE_PAGE;
        progress.step(STEP_PREPARE_PAGE, STATUS_RUNNING);
        let site = render_site(seed);
        let (stage_out, _) = exec_command_quiet(handle, &build_site_stage(sudo)).await?;
        let stage =
            parse_site_stage(&stage_out).ok_or_else(|| "CAMOUFLAGE_UPLOAD_FAILED".to_string())?;
        upload_site_files(handle, sudo, &stage, &site.files).await?;
        let conf = render_nginx_conf(&SiteConf::Builtin(site.answers.clone()), site_port);
        let (swap_out, _) =
            exec_command_quiet(handle, &build_site_swap(sudo, &stage, &conf)).await?;
        parse_site_swap(&swap_out).map_err(str::to_string)?;
        progress.step(STEP_PREPARE_PAGE, STATUS_DONE);

        check_not_cancelled(progress)?;
        current_step = STEP_CONNECT_SITE;
        progress.step(STEP_CONNECT_SITE, STATUS_RUNNING);
        let (config, config_code) = exec_command_quiet(handle, &build_vpn_toml_read(sudo)).await?;
        (config_code == 0 && !config.trim().is_empty())
            .then_some(())
            .ok_or_else(|| "SSH_READ_CONFIG_FAILED".to_string())?;
        // A hand-made block is replaced as a whole, so none of its own keys stays behind.
        let base = if replace_manual {
            remove_reverse_proxy_section(&config)?
        } else {
            config
        };
        // The endpoint forwards to the same port the page server listens on.
        let next = set_reverse_proxy_section(&base, &site_origin(site_port), "/")?;
        // The settings are written under the camouflage lock and only while the saved copy and
        // the guard are still there (R2-CAM-WR-03); the text never reaches a log.
        let (write_out, _) =
            exec_command_quiet(handle, &build_guarded_vpn_toml_write(sudo, &next)).await?;
        guarded_write_outcome(&write_out).map_err(str::to_string)?;
        progress.step(STEP_CONNECT_SITE, STATUS_DONE);

        check_not_cancelled(progress)?;
        current_step = STEP_RESTART;
        progress.step(STEP_RESTART, STATUS_RUNNING);
        restart_endpoint(app, handle, sudo)
            .await
            .then_some(())
            .ok_or_else(|| ERR_VPN_TOML_RESTART_FAILED.to_string())?;
        if let Some(fresh) = confirm_endpoint(app, handle, params).await? {
            reconnected = Some(fresh);
        }
        progress.step(STEP_RESTART, STATUS_DONE);

        // The check and the finishing steps run on the latest session.
        let handle = reconnected.as_ref().unwrap_or(handle);
        current_step = STEP_VERIFY_SITE;
        progress.step(STEP_VERIFY_SITE, STATUS_RUNNING);
        let verify_script = build_verify_site_script(sudo, &host, vpn_port, Some(&site.marker))?;
        let mut verdict: Result<(), &'static str> = Err("CAMOUFLAGE_SITE_CHECK_FAILED");
        for attempt in 0..VERIFY_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            let (verify_out, _) = exec_command_quiet(handle, &verify_script).await?;
            verdict = classify_verify(&verify_out, true, probe.connect_code);
            if verdict.is_ok() {
                break;
            }
        }
        if verdict == Err("CAMOUFLAGE_VPN_CHECK_FAILED") {
            current_step = STEP_VERIFY_VPN;
        }
        verdict.map_err(str::to_string)?;
        progress.step(STEP_VERIFY_SITE, STATUS_DONE);
        current_step = STEP_VERIFY_VPN;
        progress.step(STEP_VERIFY_VPN, STATUS_DONE);

        // The change is proven: commit it (the state, then the done marker) in one root step
        // while the guard is still armed. After this step nothing rolls the change back: a guard
        // that still fires, or any later restore, sees the marker and only clears the stale copy.
        // The marker, not only the remembered flag, is the proof that the app installed nginx
        // (a read that fails counts as no proof; the commit never fails on it).
        let marker_out = exec_command_quiet(handle, &build_nginx_marker_probe(sudo))
            .await
            .map(|(out, _)| out)
            .unwrap_or_default();
        let nginx_owned = nginx_owned_after_enable(nginx_was_ours, installed_now, &marker_out);
        let state_text = render_camouflage_state(Mode::Builtin, seed, nginx_owned, foreign_saved);
        let (commit_out, _) =
            exec_command_quiet(handle, &build_change_commit(sudo, Some(&state_text))).await?;
        change_committed(&commit_out)
            .then_some(())
            .ok_or_else(|| "CAMOUFLAGE_WEB_SERVER_FAILED".to_string())?;

        Ok(CamouflageStatus {
            status: "on_builtin".to_string(),
            domain: Some(host.clone()),
            managed_by_us: true,
        })
    }
    .await;

    if outcome.is_err() {
        progress.step(current_step, STATUS_FAILED);
    }
    let status = match outcome {
        Ok(status) => status,
        // The session is gone and the server is not reachable: it stays with the armed guard,
        // which restores it within its time limit.
        Err(code) if code == "CAMOUFLAGE_CONNECTION_LOST" => return Err(code),
        Err(code) => {
            let latest = reconnected.as_ref().unwrap_or(handle);
            let ctx = RollbackContext {
                installed_now,
                site_existed: existing.is_some(),
                target: Some((host.clone(), vpn_port)),
                expected_connect: probe.connect_code,
            };
            let restored = rollback_enable(app, latest, params, sudo, &ctx).await;
            return Err(enable_failure_code(&code, restored));
        }
    };

    // The change is committed: from here nothing fails the call and nothing is rolled back
    // (R2-CAM-WR-04). Disarm the guard, drop the kept copies and close the change, each best
    // effort; a guard that is still armed and any copy that outlives the removal are recognised
    // by the done marker and only cleared, never restored.
    let latest = reconnected.as_ref().unwrap_or(handle);
    for _ in 0..2 {
        let disarmed = exec_command_quiet(latest, &build_guard_disarm(sudo)).await;
        if matches!(disarmed, Ok((out, _)) if guard_disarmed(&out)) {
            break;
        }
    }
    let _ = exec_command_quiet(latest, &build_site_prev_cleanup(sudo)).await;
    for _ in 0..2 {
        let finished = exec_command_quiet(latest, &build_change_finish(sudo)).await;
        if matches!(finished, Ok((out, _)) if change_finished(&out)) {
            break;
        }
    }
    Ok(status)
}

/// Switch the built-in site on for a server over a direct connection, reporting each step as a
/// `camouflage-step` event.
pub async fn camouflage_enable(
    app: &tauri::AppHandle,
    params: SshParams,
    cancel: Arc<AtomicBool>,
) -> Result<CamouflageStatus, String> {
    let _lock = acquire_site_lock(&params.host, params.port)?;
    let _cancel_flag = CancelFlagGuard::take(cancel.clone());
    let handle = params.connect_with_app(app.clone()).await?;
    let sudo = detect_sudo(&handle, app).await;
    let progress = PanelProgress::with_cancel(app.clone(), cancel);
    camouflage_enable_inner(app, &handle, &params, sudo, &progress, false)
        .await
        .map_err(|code| panel_cancel_code(&code))
}

// ── Rollback, reconnect and disable (39-09) ─────────────────────────────────────────────

/// The error the window gets when an enable or disable step failed after the guard was armed.
/// `<CODE>|restored` says the server is back as it was; `CAMOUFLAGE_ROLLBACK_FAILED` says the
/// restore could not be confirmed (the armed guard then restores the server on its own). Only
/// the first segment of a detailed code is kept, so the suffix is always the last one.
pub(crate) fn enable_failure_code(code: &str, restored: bool) -> String {
    if !restored {
        return "CAMOUFLAGE_ROLLBACK_FAILED".to_string();
    }
    let base = code.split('|').next().unwrap_or(code);
    format!("{base}|restored")
}

/// Run `script` (written without an inner `sudo`) in one root shell. The text goes in on stdin
/// of `bash` through a quoted heredoc with a fresh delimiter, so it is never expanded locally.
pub(crate) fn as_root(sudo: &str, script: &str) -> String {
    let delim = format!("ROOT_EOF_{}", uuid::Uuid::new_v4().simple());
    format!("{sudo}bash <<'{delim}'\n{script}\n{delim}")
}

/// Remove the staging folders a failed upload may have left next to the site.
pub(crate) fn build_stage_cleanup(sudo: &str) -> String {
    format!("{sudo}sh -c 'rm -rf {STAGE_PREFIX}*'")
}

/// What a rollback needs to know about the run that failed.
pub(crate) struct RollbackContext {
    /// This run installed nginx, so the rollback purges it.
    pub(crate) installed_now: bool,
    /// The app's site was already running before this run; its files stay.
    pub(crate) site_existed: bool,
    /// Where to re-check that an unauthenticated CONNECT still gets the server's own answer.
    pub(crate) target: Option<(String, u16)>,
    /// The CONNECT answer the server's `vpn.toml` sets (403, 404, 405 or 407).
    pub(crate) expected_connect: u16,
}

/// Run the restore text (what the guard runs, without its restart) in a root shell. It does not
/// depend on `restore.sh` existing, so a failure while the guard was being armed can still be
/// undone. `true` only when the script printed `RESTORE_OK`: the original `vpn.toml` is back (proved
/// by `cmp -s`) and every other step worked. The endpoint reads it at its next start, so a restart
/// has to follow. The exit code is not read; a script that could not confirm itself never counts.
async fn run_restore(handle: &client::Handle<SshHandler>, sudo: &str) -> bool {
    let script = as_root(sudo, &render_panel_restore_script());
    matches!(
        exec_command_quiet(handle, &script).await,
        Ok((out, _)) if restore_confirmed(&out)
    )
}

/// Disarm the guard and prove it. A guard that is still armed would fire and restore the server
/// on its own, so nothing else may touch the settings meanwhile.
async fn disarm_guard_proven(handle: &client::Handle<SshHandler>, sudo: &str) -> bool {
    matches!(
        exec_command_quiet(handle, &build_guard_disarm(sudo)).await,
        Ok((out, _)) if guard_disarmed(&out)
    )
}

/// Put the server back after a failed change and confirm it: disarm the guard, restore the settings
/// and site files, restart the endpoint, remove what this run created (only when the site did not
/// exist before, and nginx only when this run installed it) and check that an unauthenticated
/// CONNECT still gets 407. Also used when switching the site off fails, with `site_existed` set so
/// no file is removed. `true` only when every confirmation passed.
pub(crate) async fn rollback_enable(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    params: &SshParams,
    sudo: &str,
    ctx: &RollbackContext,
) -> bool {
    // The guard is stopped and proven stopped first. If it is still armed the app and the guard
    // would restore at once; the guard restores the server on its own, so the app steps aside.
    let disarmed = match exec_command_quiet(handle, &build_guard_disarm(sudo)).await {
        Ok((out, _)) => guard_disarmed(&out),
        Err(_) => false,
    };
    if !disarmed {
        return false;
    }
    let restored = run_restore(handle, sudo).await;
    let queued = restart_endpoint(app, handle, sudo).await;
    // Over the server's own VPN the restart cuts this connection, so the rest goes over the one
    // that stands after it.
    let confirmed = confirm_endpoint(app, handle, params).await;
    let active = confirmed.is_ok();
    let fresh = confirmed.ok().flatten();
    let handle = fresh.as_ref().unwrap_or(handle);
    let _ = exec_command_quiet(handle, &build_stage_cleanup(sudo)).await;
    // Files are removed only after a confirmed restore: the restore needs the saved copies.
    if restored {
        if ctx.site_existed {
            let _ = exec_command_quiet(handle, &build_change_record_removal(sudo)).await;
        } else {
            let removal = as_root(sudo, &build_site_files_removal(ctx.installed_now));
            let _ = exec_command_quiet(handle, &removal).await;
        }
    }
    let connect_ok = match &ctx.target {
        Some((host, port)) => match build_verify_site_script(sudo, host, *port, None) {
            Ok(script) => check_connect_with_retry(handle, &script, ctx.expected_connect).await,
            Err(_) => false,
        },
        None => true,
    };
    restored && queued && active && connect_ok
}

/// A new connection may need up to this many tries inside the window, because the restart can
/// close the SSH session together with the endpoint.
const RECONNECT_ATTEMPTS: u32 = 3;
const RECONNECT_WINDOW_SECS: u64 = 30;

/// Open one fresh SSH session after the old one dropped during the endpoint restart. The
/// server is not touched here: when this fails, the armed guard restores it within its
/// 240 seconds and the window is told `CAMOUFLAGE_CONNECTION_LOST` (Pitfall 8).
pub(crate) async fn reconnect_after_restart(
    app: &tauri::AppHandle,
    params: &SshParams,
) -> Result<client::Handle<SshHandler>, String> {
    let deadline = Instant::now() + Duration::from_secs(RECONNECT_WINDOW_SECS);
    for attempt in 0..RECONNECT_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if let Ok(Ok(fresh)) =
            tokio::time::timeout(left, params.connect_with_app(app.clone())).await
        {
            return Ok(fresh);
        }
    }
    Err("CAMOUFLAGE_CONNECTION_LOST".to_string())
}

// ── Disable (D-21) ──────────────────────────────────────────────────────────────────────

/// Switch the app's site off and put the settings back as they were before it: the saved
/// hand-made `[reverse_proxy]` block when the app replaced one, otherwise no table. The endpoint
/// restarts, an unauthenticated CONNECT must still get 407, and only then the page, the nginx
/// config, the state and (when the app installed it) nginx are removed. A failed step puts the
/// server back (`<CODE>|restored`).
pub(crate) async fn camouflage_disable_inner(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    params: &SshParams,
    sudo: &str,
    progress: &dyn CamouflageProgress,
) -> Result<CamouflageStatus, String> {
    progress.step(STEP_RESTORE_SETTINGS, STATUS_RUNNING);
    let probe = read_camouflage_probe(handle, sudo).await?;
    settle_pending_change(handle, sudo, probe.pending).await?;
    let state = probe
        .state
        .clone()
        .ok_or_else(|| "CAMOUFLAGE_NOT_OURS".to_string())?;
    // The CONNECT check needs the domain and the VPN port; without them only the service state
    // is confirmed, so a server whose domain changed can still be switched off.
    let target = match (
        probe.hostname.clone(),
        read_vpn_port(handle, app, sudo).await,
    ) {
        (Some(host), Some(port)) => Some((host, port)),
        _ => None,
    };
    let (backup_out, backup_code) = exec_command_quiet(handle, &build_site_backup(sudo)).await?;
    if backup_out.contains("BACKUP_FAILED") {
        return Err("CAMOUFLAGE_BUSY".to_string());
    }
    if backup_code != 0 || !backup_out.contains("BACKUP_OK") {
        // Nothing has changed yet: the copy, the record and the marker the step may have left
        // go, so the card is not locked for a change that never started (R2-CAM-WR-01).
        let _ = exec_command_quiet(handle, &build_stale_change_clear(sudo)).await;
        return Err("CAMOUFLAGE_WEB_SERVER_FAILED".to_string());
    }

    let mut current_step = STEP_RESTORE_SETTINGS;
    let mut reconnected: Option<client::Handle<SshHandler>> = None;
    let outcome: Result<(), String> = async {
        let (arm_out, arm_code) = exec_command_quiet(handle, &build_guard_arm(sudo)).await?;
        (arm_code == 0 && arm_out.contains("GUARD_ARMED"))
            .then_some(())
            .ok_or_else(|| "CAMOUFLAGE_GUARD_FAILED".to_string())?;

        let (config, config_code) = exec_command_quiet(handle, &build_vpn_toml_read(sudo)).await?;
        (config_code == 0 && !config.trim().is_empty())
            .then_some(())
            .ok_or_else(|| "SSH_READ_CONFIG_FAILED".to_string())?;
        let restored_config = if state.foreign_saved {
            let saved_read = format!("{sudo}cat {CAMOUFLAGE_FOREIGN_BACKUP}");
            let (saved, saved_code) = exec_command_quiet(handle, &saved_read).await?;
            (saved_code == 0 && !saved.trim().is_empty())
                .then_some(())
                .ok_or_else(|| "SSH_READ_CONFIG_FAILED".to_string())?;
            restore_reverse_proxy_block(&config, &saved)?
        } else {
            remove_reverse_proxy_section(&config)?
        };
        let (write_out, _) = exec_command_quiet(
            handle,
            &build_guarded_vpn_toml_write(sudo, &restored_config),
        )
        .await?;
        guarded_write_outcome(&write_out).map_err(str::to_string)?;
        progress.step(STEP_RESTORE_SETTINGS, STATUS_DONE);

        current_step = STEP_RESTART;
        progress.step(STEP_RESTART, STATUS_RUNNING);
        restart_endpoint(app, handle, sudo)
            .await
            .then_some(())
            .ok_or_else(|| ERR_VPN_TOML_RESTART_FAILED.to_string())?;
        if let Some(fresh) = confirm_endpoint(app, handle, params).await? {
            reconnected = Some(fresh);
        }
        progress.step(STEP_RESTART, STATUS_DONE);

        let handle = reconnected.as_ref().unwrap_or(handle);
        current_step = STEP_VERIFY_VPN;
        progress.step(STEP_VERIFY_VPN, STATUS_RUNNING);
        if let Some((host, port)) = &target {
            let script = build_verify_site_script(sudo, host, *port, None)?;
            check_connect_with_retry(handle, &script, probe.connect_code)
                .await
                .then_some(())
                .ok_or_else(|| "CAMOUFLAGE_VPN_CHECK_FAILED".to_string())?;
        }
        progress.step(STEP_VERIFY_VPN, STATUS_DONE);

        // The settings are back and the endpoint answers: commit the change (the done marker)
        // while the guard is still armed. After this step nothing rolls the change back, and a
        // guard that still fires only clears the stale copy.
        let (commit_out, _) = exec_command_quiet(handle, &build_change_commit(sudo, None)).await?;
        change_committed(&commit_out)
            .then_some(())
            .ok_or_else(|| "CAMOUFLAGE_WEB_SERVER_FAILED".to_string())?;
        Ok(())
    }
    .await;

    if outcome.is_err() {
        progress.step(current_step, STATUS_FAILED);
    }
    let verified = match outcome {
        Ok(()) => Ok(()),
        Err(code) if code == "CAMOUFLAGE_CONNECTION_LOST" => Err(code),
        Err(code) => {
            let latest = reconnected.as_ref().unwrap_or(handle);
            let ctx = RollbackContext {
                installed_now: false,
                site_existed: true,
                target: target.clone(),
                expected_connect: probe.connect_code,
            };
            let restored = rollback_enable(app, latest, params, sudo, &ctx).await;
            Err(enable_failure_code(&code, restored))
        }
    };
    verified?;

    // The change is committed: disarm the guard and close the change, each best effort (a saved
    // copy of the settings with the site in it must never be restored after the page is gone;
    // the done marker keeps a late guard from doing it), then remove the page.
    let handle = reconnected.as_ref().unwrap_or(handle);
    progress.step(STEP_REMOVE_PAGE, STATUS_RUNNING);
    for _ in 0..2 {
        let disarmed = exec_command_quiet(handle, &build_guard_disarm(sudo)).await;
        if matches!(disarmed, Ok((out, _)) if guard_disarmed(&out)) {
            break;
        }
    }
    for _ in 0..2 {
        let finished = exec_command_quiet(handle, &build_change_finish(sudo)).await;
        if matches!(finished, Ok((out, _)) if change_finished(&out)) {
            break;
        }
    }
    // The marker decides, not only the state's remembered flag: a switch-on over an nginx that
    // an earlier removal kept must still be able to remove the package the app installed. A
    // failed read falls back to the state; the switch-off never fails on it.
    let marker_out = exec_command_quiet(handle, &build_nginx_marker_probe(sudo))
        .await
        .map(|(out, _)| out)
        .unwrap_or_default();
    let nginx_ours = nginx_removal_owned(state.nginx_owned, &marker_out);
    let removal = as_root(sudo, &build_site_files_removal(nginx_ours));
    let (_, removal_code) = match exec_command_quiet(handle, &removal).await {
        Ok(result) => result,
        Err(error) => {
            progress.step(STEP_REMOVE_PAGE, STATUS_FAILED);
            return Err(error);
        }
    };
    if removal_code != 0 {
        progress.step(STEP_REMOVE_PAGE, STATUS_FAILED);
        return Err("CAMOUFLAGE_WEB_SERVER_FAILED".to_string());
    }
    progress.step(STEP_REMOVE_PAGE, STATUS_DONE);

    Ok(CamouflageStatus {
        status: "off".to_string(),
        domain: probe.hostname,
        managed_by_us: false,
    })
}

/// Switch the app's site off for a server over a direct connection.
pub async fn camouflage_disable(
    app: &tauri::AppHandle,
    params: SshParams,
) -> Result<CamouflageStatus, String> {
    let _lock = acquire_site_lock(&params.host, params.port)?;
    let handle = params.connect_with_app(app.clone()).await?;
    let sudo = detect_sudo(&handle, app).await;
    let progress = PanelProgress::new(app.clone());
    camouflage_disable_inner(app, &handle, &params, sudo, &progress).await
}

// ── Status and replacing a hand-made site (39-09) ───────────────────────────────────────

/// The command that saves a hand-made `[reverse_proxy]` block verbatim before the app's own
/// replaces it (D-18). The folder is owner-only (0700) and so is the file (0600); the block
/// travels in a quoted heredoc with a fresh delimiter, so nothing in it is expanded. Prints
/// `FOREIGN_SAVED` when every step worked.
pub(crate) fn build_foreign_backup_write(sudo: &str, block: &str) -> String {
    let delim = format!("FOREIGN_EOF_{}", uuid::Uuid::new_v4().simple());
    let write = super::server_config::build_atomic_file_write(
        sudo,
        CAMOUFLAGE_DIR,
        "foreign-reverse-proxy.bak",
        &delim,
        block,
    );
    format!(
        "{sudo}mkdir -p {CAMOUFLAGE_DIR} || exit 1\n\
{sudo}chmod 0700 {CAMOUFLAGE_DIR} || exit 1\n\
{write}\n\
{sudo}chmod 0600 {CAMOUFLAGE_FOREIGN_BACKUP} || exit 1\n\
echo FOREIGN_SAVED"
    )
}

pub(crate) fn foreign_backup_saved(out: &str) -> bool {
    out.lines().any(|line| line.trim() == "FOREIGN_SAVED")
}

/// Drop the saved copy again after a replace that failed before it changed anything.
pub(crate) fn build_foreign_backup_removal(sudo: &str) -> String {
    format!("{sudo}rm -f {CAMOUFLAGE_FOREIGN_BACKUP}")
}

/// What the site row shows for this server (D-25): one cheap read-only probe, and the
/// certificate check only when nothing is set up yet, because a running site answers the
/// check itself and a hand-made one is not ours to judge.
pub async fn camouflage_get_status(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
) -> Result<CamouflageStatus, String> {
    let sudo = detect_sudo(handle, app).await;
    let (out, _) = ended(exec_command_quiet(handle, &build_camouflage_probe(sudo)).await?)?;
    let probe = parse_camouflage_probe(&out);
    let mut cert = CertProbe::Unknown;
    if probe.state.is_none() && !probe.rp_present {
        if let Some(host) = &probe.hostname {
            if let Some(port) = read_vpn_port(handle, app, sudo).await {
                let script = build_cert_real_probe(sudo, host, port)?;
                let (cert_out, _) = ended(exec_command_quiet(handle, &script).await?)?;
                cert = classify_cert_probe(&cert_out);
            }
        }
    }
    Ok(derive_camouflage_view(&probe, cert))
}

/// Replace a hand-made site with the built-in one (D-18). The hand-made block is saved first,
/// verbatim and owner-only, then the enable pipeline runs with `replace_manual` on, so its
/// state records `foreign_saved` and switching the site off later puts the block back.
pub async fn camouflage_replace_manual(
    app: &tauri::AppHandle,
    params: SshParams,
    cancel: Arc<AtomicBool>,
) -> Result<CamouflageStatus, String> {
    let _lock = acquire_site_lock(&params.host, params.port)?;
    let _cancel_flag = CancelFlagGuard::take(cancel.clone());
    let progress = PanelProgress::with_cancel(app.clone(), cancel);
    progress.step(STEP_SAVE_MANUAL, STATUS_RUNNING);
    let handle = params.connect_with_app(app.clone()).await?;
    let sudo = detect_sudo(&handle, app).await;

    let saved: Result<(), String> = async {
        let probe = read_camouflage_probe(&handle, sudo).await?;
        settle_pending_change(&handle, sudo, probe.pending).await?;
        let (config, config_code) = exec_command_quiet(&handle, &build_vpn_toml_read(sudo)).await?;
        (config_code == 0)
            .then_some(())
            .ok_or_else(|| "SSH_READ_CONFIG_FAILED".to_string())?;
        // Only a site the app did not set up is replaced; the app's own state means there is
        // nothing hand-made to save.
        let block = if probe.state.is_none() && probe.rp_present {
            extract_reverse_proxy_block(&config)
        } else {
            None
        }
        .ok_or_else(|| "CAMOUFLAGE_NO_MANUAL_SITE".to_string())?;
        let (save_out, save_code) =
            exec_command_quiet(&handle, &build_foreign_backup_write(sudo, &block)).await?;
        (save_code == 0 && foreign_backup_saved(&save_out))
            .then_some(())
            .ok_or_else(|| "CAMOUFLAGE_WEB_SERVER_FAILED".to_string())?;
        Ok(())
    }
    .await;
    if let Err(code) = saved {
        progress.step(STEP_SAVE_MANUAL, STATUS_FAILED);
        return Err(code);
    }
    progress.step(STEP_SAVE_MANUAL, STATUS_DONE);

    let result = camouflage_enable_inner(app, &handle, &params, sudo, &progress, true).await;
    if let Err(code) = &result {
        // The settings are untouched when the pipeline failed before or was rolled back, so the
        // copy is not needed. After a lost connection or an unconfirmed restore it stays.
        let kept = matches!(
            code.as_str(),
            "CAMOUFLAGE_ROLLBACK_FAILED" | "CAMOUFLAGE_CONNECTION_LOST" | "CAMOUFLAGE_BUSY"
        );
        if !kept {
            let _ = exec_command_quiet(&handle, &build_foreign_backup_removal(sudo)).await;
        }
    }
    result.map_err(|code| panel_cancel_code(&code))
}

// ── Custom site: inspect, publish, restore (CAM-03, D-15, D-16, D-17) ──────────────────

/// What the window learns about a chosen file before it is published. Nothing else about the
/// file (name, path, content) leaves the backend (D-16, D-29).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteInspection {
    pub file_count: usize,
    pub total_bytes: u64,
    pub preview_srcdoc: String,
}

/// The base code of a failed publish; a restored server gets the `|restored` suffix.
pub(crate) const PUBLISH_FAILED: &str = "CAMOUFLAGE_PUBLISH_FAILED";

/// Read the chosen file. The size comes from the metadata first, so an oversized file is refused
/// without being read, and the read itself is bounded again in case the file grows meanwhile.
/// Errors are fixed codes: no path or name is ever part of one (D-29).
fn read_site_file(path: &std::path::Path) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let limit = MAX_UPLOAD_BYTES as u64;
    let meta = std::fs::metadata(path).map_err(|_| SITE_UNREADABLE.to_string())?;
    if !meta.is_file() {
        return Err(SITE_UNREADABLE.to_string());
    }
    if meta.len() > limit {
        return Err(SITE_TOO_BIG.to_string());
    }
    let file = std::fs::File::open(path).map_err(|_| SITE_UNREADABLE.to_string())?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| SITE_UNREADABLE.to_string())?;
    if bytes.len() as u64 > limit {
        return Err(SITE_TOO_BIG.to_string());
    }
    Ok(bytes)
}

/// Check a chosen file against the site rules and build the sandboxed preview. Nothing is
/// sent to any server.
pub(crate) fn inspect_site_file(path: &std::path::Path) -> Result<SiteInspection, String> {
    let bytes = read_site_file(path)?;
    let site = validate_site_upload(&bytes)?;
    Ok(SiteInspection {
        file_count: site.files.len(),
        total_bytes: site.total_bytes,
        preview_srcdoc: build_preview_srcdoc(&site),
    })
}

/// Put the previous page and its nginx config back after a swap that did not pass its check.
/// The previous tree comes back from `SITE_PREV` with the config it was served with, from the copy
/// the swap kept. When the swap script already undid itself, both are in place and left alone. The
/// given config is only for a server where neither exists: another version of the app draws another
/// page from the same seed, so its config would not fit the files that came back. nginx reloads
/// only after `nginx -t` passed. Prints `RESTORE_OK` or `RESTORE_FAILED`. It never touches the
/// endpoint or its settings.
pub(crate) fn build_site_prev_restore(sudo: &str, conf: &str) -> String {
    let delim = format!("NGINXCONF_EOF_{}", uuid::Uuid::new_v4().simple());
    let write = super::server_config::build_atomic_file_write(
        sudo,
        "/etc/nginx/conf.d",
        "tt-camouflage.conf",
        &delim,
        conf,
    );
    format!(
        "TT_FAIL=\"\"\n\
TT_UNDONE=\"\"\n\
if {sudo}test -d {SITE_PREV}; then\n\
  {sudo}rm -rf {SITE_ROOT}\n\
  {sudo}mv {SITE_PREV} {SITE_ROOT} || TT_FAIL=1\n\
elif {sudo}test -f {NGINX_CONF_PATH}; then\n\
  TT_UNDONE=1\n\
fi\n\
{sudo}test -d {SITE_ROOT} || TT_FAIL=1\n\
if {sudo}test -f {NGINX_CONF_BACKUP}; then\n\
  {{ {sudo}cp -p {NGINX_CONF_BACKUP} {NGINX_CONF_PATH}.tmp && {sudo}mv -f {NGINX_CONF_PATH}.tmp {NGINX_CONF_PATH}; }} || TT_FAIL=1\n\
elif [ -z \"$TT_UNDONE\" ]; then\n\
(\n\
{write}\n\
) || TT_FAIL=1\n\
fi\n\
{sudo}chmod 0644 {NGINX_CONF_PATH} || TT_FAIL=1\n\
if [ -z \"$TT_FAIL\" ] && {sudo}nginx -t >/dev/null 2>&1; then\n\
  {sudo}systemctl reload-or-restart nginx >/dev/null 2>&1 || TT_FAIL=1\n\
else\n\
  TT_FAIL=1\n\
fi\n\
if [ -z \"$TT_FAIL\" ]; then\n\
  {sudo}rm -f {NGINX_CONF_BACKUP}\n\
  echo RESTORE_OK\n\
else\n\
  echo RESTORE_FAILED\n\
fi"
    )
}

/// Only an explicit `RESTORE_OK` (and no failure token) counts; silence is a failure.
pub(crate) fn prev_restore_ok(out: &str) -> bool {
    let has = |token: &str| out.lines().any(|line| line.trim() == token);
    has("RESTORE_OK") && !has("RESTORE_FAILED")
}

/// The nginx config of the stored mode: put back on a failed swap when the server kept no copy.
pub(crate) fn conf_for_state(state: &CamouflageState) -> SiteConf {
    match state.mode {
        Mode::Custom => SiteConf::Custom,
        Mode::Builtin => SiteConf::Builtin(render_site(state.seed).answers),
    }
}

/// The check of a user's own page: the common rules, plus an unknown path must give 404 (the
/// config has no catch-all, so a different answer means the config did not take effect).
pub(crate) fn classify_custom_verify(out: &str, expected_connect: u16) -> Result<(), &'static str> {
    classify_verify(out, false, expected_connect)?;
    out.lines()
        .any(|line| line.trim() == "SITE_404=404")
        .then_some(())
        .ok_or("CAMOUFLAGE_SITE_CHECK_FAILED")
}

/// What a swap puts on the server: the files, the nginx config that serves them, the variant
/// marker the check greps for (the built-in page only) and the mode the state records.
pub(crate) struct SiteSwapJob {
    pub(crate) files: Vec<(String, Vec<u8>)>,
    pub(crate) conf: SiteConf,
    pub(crate) marker: Option<String>,
    pub(crate) mode: Mode,
}

/// The read-only decisions before a swap, all taken before anything changes: the site must be
/// the app's own (`CAMOUFLAGE_NOT_OURS`), the server needs a real domain and a readable VPN
/// port, and there must be room for a second copy of the site while the first is kept aside.
async fn site_swap_target(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    sudo: &str,
    probe: &CamouflageProbe,
) -> Result<(CamouflageState, String, u16, u16), String> {
    settle_pending_change(handle, sudo, probe.pending).await?;
    let state = probe
        .state
        .clone()
        .ok_or_else(|| "CAMOUFLAGE_NOT_OURS".to_string())?;
    let host = probe
        .hostname
        .clone()
        .ok_or_else(|| "CAMOUFLAGE_UNAVAILABLE".to_string())?;
    let vpn_port = read_vpn_port(handle, app, sudo)
        .await
        .ok_or_else(|| "CAMOUFLAGE_UNAVAILABLE".to_string())?;
    let (out, _) = exec_command_quiet(handle, &build_site_preflight(sudo)).await?;
    let preflight = parse_site_preflight(&out);
    if !preflight.disk_ok {
        return Err("CAMOUFLAGE_DISK_LOW".to_string());
    }
    // A swap keeps the port the site already runs on: only the page changes. A server that
    // names it nowhere is refused before anything changes.
    let site_port = swap_site_port(probe, &preflight)
        .ok_or_else(|| "CAMOUFLAGE_WEB_SERVER_FAILED".to_string())?;
    Ok((state, host, vpn_port, site_port))
}

/// Run the restore script. A session that dropped meanwhile gets one reconnect cycle; the script
/// is safe to run twice.
async fn run_prev_restore(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    params: &SshParams,
    script: &str,
) -> bool {
    match exec_command_quiet(handle, script).await {
        Ok((out, _)) => prev_restore_ok(&out),
        Err(error) if is_connection_error(&error) => {
            match reconnect_after_restart(app, params).await {
                Ok(fresh) => matches!(
                    exec_command_quiet(&fresh, script).await,
                    Ok((out, _)) if prev_restore_ok(&out)
                ),
                Err(_) => false,
            }
        }
        Err(_) => false,
    }
}

/// Swap a new page in beside the old one and prove it. The old tree and config are kept aside
/// until the server-side check passes; any failure after the swap began puts them back
/// (`CAMOUFLAGE_PUBLISH_FAILED|restored`, or `CAMOUFLAGE_ROLLBACK_FAILED` when that could not be
/// confirmed). A failure before the swap only removes the staging folder. The endpoint is never
/// restarted: it already forwards to the page server, which reloads in place.
#[allow(clippy::too_many_arguments)]
async fn swap_site_verified(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    params: &SshParams,
    sudo: &str,
    progress: &dyn CamouflageProgress,
    current: &CamouflageState,
    host: &str,
    vpn_port: u16,
    site_port: u16,
    expected_connect: u16,
    job: SiteSwapJob,
) -> Result<CamouflageStatus, String> {
    let mut current_step = STEP_PREPARE_PAGE;
    let mut swap_started = false;
    progress.step(STEP_PREPARE_PAGE, STATUS_RUNNING);
    let outcome: Result<(), String> = async {
        let (stage_out, _) = exec_command_quiet(handle, &build_site_stage(sudo)).await?;
        let stage =
            parse_site_stage(&stage_out).ok_or_else(|| "CAMOUFLAGE_UPLOAD_FAILED".to_string())?;
        upload_site_files(handle, sudo, &stage, &job.files).await?;
        progress.step(STEP_PREPARE_PAGE, STATUS_DONE);

        current_step = STEP_CONNECT_SITE;
        progress.step(STEP_CONNECT_SITE, STATUS_RUNNING);
        let conf = render_nginx_conf(&job.conf, site_port);
        // From here the previous page is kept aside, so every failure goes through the restore.
        swap_started = true;
        let (swap_out, _) =
            exec_command_quiet(handle, &build_site_swap(sudo, &stage, &conf)).await?;
        parse_site_swap(&swap_out).map_err(str::to_string)?;
        progress.step(STEP_CONNECT_SITE, STATUS_DONE);

        current_step = STEP_VERIFY_SITE;
        progress.step(STEP_VERIFY_SITE, STATUS_RUNNING);
        let verify_script = build_verify_site_script(sudo, host, vpn_port, job.marker.as_deref())?;
        let mut verdict: Result<(), &'static str> = Err("CAMOUFLAGE_SITE_CHECK_FAILED");
        for attempt in 0..VERIFY_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            let (verify_out, _) = exec_command_quiet(handle, &verify_script).await?;
            verdict = if job.marker.is_some() {
                classify_verify(&verify_out, true, expected_connect)
            } else {
                classify_custom_verify(&verify_out, expected_connect)
            };
            if verdict.is_ok() {
                break;
            }
        }
        if verdict == Err("CAMOUFLAGE_VPN_CHECK_FAILED") {
            current_step = STEP_VERIFY_VPN;
        }
        verdict.map_err(str::to_string)?;
        progress.step(STEP_VERIFY_SITE, STATUS_DONE);
        current_step = STEP_VERIFY_VPN;
        progress.step(STEP_VERIFY_VPN, STATUS_DONE);

        // The page is proven: record what is served now (the original seed and ownership facts
        // stay), then drop the kept copies.
        let state_text = render_camouflage_state(
            job.mode,
            current.seed,
            current.nginx_owned,
            current.foreign_saved,
        );
        let delim = format!("CAMSTATE_EOF_{}", uuid::Uuid::new_v4().simple());
        let write_state = super::server_config::build_atomic_file_write(
            sudo,
            CAMOUFLAGE_DIR,
            "state",
            &delim,
            &state_text,
        );
        let (_, state_code) = exec_command_quiet(handle, &write_state).await?;
        (state_code == 0)
            .then_some(())
            .ok_or_else(|| "CAMOUFLAGE_WEB_SERVER_FAILED".to_string())?;
        let _ = exec_command_quiet(handle, &build_site_prev_cleanup(sudo)).await;
        Ok(())
    }
    .await;

    if outcome.is_err() {
        progress.step(current_step, STATUS_FAILED);
    }
    match outcome {
        Ok(()) => Ok(CamouflageStatus {
            status: match job.mode {
                Mode::Builtin => "on_builtin",
                Mode::Custom => "on_custom",
            }
            .to_string(),
            domain: Some(host.to_string()),
            managed_by_us: true,
        }),
        // Nothing on the server changed except the staging folder.
        Err(code) if !swap_started => {
            let _ = exec_command_quiet(handle, &build_stage_cleanup(sudo)).await;
            Err(code)
        }
        Err(_) => {
            let restore = build_site_prev_restore(
                sudo,
                &render_nginx_conf(&conf_for_state(current), site_port),
            );
            let restored = run_prev_restore(app, handle, params, &restore).await;
            let _ = exec_command_quiet(handle, &build_stage_cleanup(sudo)).await;
            Err(enable_failure_code(PUBLISH_FAILED, restored))
        }
    }
}

/// Publish the user's own site over the current one (D-16, D-17). The file is read and checked
/// again here, because what the window inspected earlier may have changed since (T-39-62).
pub async fn camouflage_publish_custom(
    app: &tauri::AppHandle,
    params: SshParams,
    path: String,
) -> Result<CamouflageStatus, String> {
    let _lock = acquire_site_lock(&params.host, params.port)?;
    let handle = params.connect_with_app(app.clone()).await?;
    let sudo = detect_sudo(&handle, app).await;
    let progress = PanelProgress::new(app.clone());
    let (probe_out, _) = exec_command_quiet(&handle, &build_camouflage_probe(sudo)).await?;
    let probe = parse_camouflage_probe(&probe_out);
    let (current, host, vpn_port, site_port) = site_swap_target(app, &handle, sudo, &probe).await?;
    let site = tauri::async_runtime::spawn_blocking(move || {
        let bytes = read_site_file(std::path::Path::new(&path))?;
        validate_site_upload(&bytes)
    })
    .await
    .map_err(|_| SITE_UNREADABLE.to_string())??;
    let job = SiteSwapJob {
        files: site.files,
        conf: SiteConf::Custom,
        marker: None,
        mode: Mode::Custom,
    };
    swap_site_verified(
        app,
        &handle,
        &params,
        sudo,
        &progress,
        &current,
        &host,
        vpn_port,
        site_port,
        probe.connect_code,
        job,
    )
    .await
}

// ── Custom site: back to the built-in page (D-15) ───────────────────────────────────────

/// The built-in page of a server, regenerated from its stored seed: the same seed always gives
/// the same files, so the user gets back the page that was shown before the own site.
pub(crate) fn builtin_swap_job(seed: u64) -> SiteSwapJob {
    let site = render_site(seed);
    SiteSwapJob {
        files: site.files,
        conf: SiteConf::Builtin(site.answers),
        marker: Some(site.marker),
        mode: Mode::Builtin,
    }
}

/// Switch the server back to its built-in page through the same verified swap as a publish. The
/// custom files are deleted once the page is proven; a failed swap leaves the custom site in place.
pub async fn camouflage_restore_builtin(
    app: &tauri::AppHandle,
    params: SshParams,
) -> Result<CamouflageStatus, String> {
    let _lock = acquire_site_lock(&params.host, params.port)?;
    let handle = params.connect_with_app(app.clone()).await?;
    let sudo = detect_sudo(&handle, app).await;
    let progress = PanelProgress::new(app.clone());
    let (probe_out, _) = exec_command_quiet(&handle, &build_camouflage_probe(sudo)).await?;
    let probe = parse_camouflage_probe(&probe_out);
    let (current, host, vpn_port, site_port) = site_swap_target(app, &handle, sudo, &probe).await?;
    let job = builtin_swap_job(current.seed);
    swap_site_verified(
        app,
        &handle,
        &params,
        sudo,
        &progress,
        &current,
        &host,
        vpn_port,
        site_port,
        probe.connect_code,
        job,
    )
    .await
}

// ── Explicit retry after a restore that could not be confirmed (CAM-WR-04, CAM-WR-05) ───

/// Put a server back that an unfinished change left half-changed (status `needs_restore`),
/// then confirm it. It runs the same idempotent restore as the guard and the rollback, after a
/// proven disarm, and clears the saved copy only after the restore was confirmed. A server with
/// nothing unfinished is only re-read (a finished change's leftovers are cleared, never
/// restored); a change whose guard still runs is `CAMOUFLAGE_BUSY`. Any confirmation that
/// fails is `CAMOUFLAGE_ROLLBACK_FAILED` again, and the copy is kept until a restore succeeds.
pub(crate) async fn camouflage_retry_restore_inner(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    params: &SshParams,
    sudo: &str,
    progress: &dyn CamouflageProgress,
) -> Result<CamouflageStatus, String> {
    const FAILED: &str = "CAMOUFLAGE_ROLLBACK_FAILED";
    let probe = read_camouflage_probe(handle, sudo).await?;
    match probe.pending {
        PendingChange::InProgress => return Err("CAMOUFLAGE_BUSY".to_string()),
        PendingChange::None | PendingChange::Finished => {
            settle_pending_change(handle, sudo, probe.pending).await?;
            return Ok(derive_camouflage_view(&probe, CertProbe::Unknown));
        }
        PendingChange::Unfinished => {}
    }

    let mut current_step = STEP_RESTORE_SETTINGS;
    let mut reconnected: Option<client::Handle<SshHandler>> = None;
    progress.step(STEP_RESTORE_SETTINGS, STATUS_RUNNING);
    let outcome: Result<(), String> = async {
        // What the change recorded is read first: the restore does not delete the record.
        let (record_out, _) = exec_command_quiet(handle, &build_change_record_read(sudo))
            .await
            .map_err(|_| FAILED.to_string())?;
        let site_existed = change_record_site_existed(&record_out);
        if !disarm_guard_proven(handle, sudo).await {
            return Err(FAILED.to_string());
        }
        if !run_restore(handle, sudo).await {
            return Err(FAILED.to_string());
        }
        progress.step(STEP_RESTORE_SETTINGS, STATUS_DONE);

        current_step = STEP_RESTART;
        progress.step(STEP_RESTART, STATUS_RUNNING);
        restart_endpoint(app, handle, sudo)
            .await
            .then_some(())
            .ok_or_else(|| FAILED.to_string())?;
        reconnected = confirm_endpoint(app, handle, params)
            .await
            .map_err(|_| FAILED.to_string())?;
        let handle = reconnected.as_ref().unwrap_or(handle);
        let _ = exec_command_quiet(handle, &build_stage_cleanup(sudo)).await;
        if site_existed {
            let _ = exec_command_quiet(handle, &build_change_record_removal(sudo)).await;
        } else {
            // The change created the site, so its files go; nginx only with the ownership proof.
            let (marker_out, _) = exec_command_quiet(handle, &build_nginx_marker_probe(sudo))
                .await
                .map_err(|_| FAILED.to_string())?;
            let removal = as_root(
                sudo,
                &build_site_files_removal(nginx_marker_present(&marker_out)),
            );
            let _ = exec_command_quiet(handle, &removal).await;
        }
        progress.step(STEP_RESTART, STATUS_DONE);

        // The restored settings decide the VPN port; without a domain or a readable port only
        // the service state is confirmed.
        current_step = STEP_VERIFY_VPN;
        progress.step(STEP_VERIFY_VPN, STATUS_RUNNING);
        let target = match (
            probe.hostname.clone(),
            read_vpn_port(handle, app, sudo).await,
        ) {
            (Some(host), Some(port)) => Some((host, port)),
            _ => None,
        };
        if let Some((host, port)) = &target {
            let script = build_verify_site_script(sudo, host, *port, None)
                .map_err(|_| FAILED.to_string())?;
            check_connect_with_retry(handle, &script, probe.connect_code)
                .await
                .then_some(())
                .ok_or_else(|| FAILED.to_string())?;
        }
        progress.step(STEP_VERIFY_VPN, STATUS_DONE);
        Ok(())
    }
    .await;

    if outcome.is_err() {
        progress.step(current_step, STATUS_FAILED);
    }
    outcome?;
    let latest = reconnected.as_ref().unwrap_or(handle);
    let fresh = read_camouflage_probe(latest, sudo).await?;
    Ok(derive_camouflage_view(&fresh, CertProbe::Unknown))
}

/// The explicit way back after `CAMOUFLAGE_ROLLBACK_FAILED`, over a direct connection like the
/// other site actions. On a server with no unfinished change it changes nothing.
pub async fn camouflage_retry_restore(
    app: &tauri::AppHandle,
    params: SshParams,
) -> Result<CamouflageStatus, String> {
    let _lock = acquire_site_lock(&params.host, params.port)?;
    let handle = params.connect_with_app(app.clone()).await?;
    let sudo = detect_sudo(&handle, app).await;
    let progress = PanelProgress::new(app.clone());
    camouflage_retry_restore_inner(app, &handle, &params, sudo, &progress).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builtin() -> SiteConf {
        SiteConf::Builtin(SiteAnswers {
            health_path: "/api/status",
            health_json: r#"{"status":"ok","version":"5.3.12"}"#.to_string(),
            session_path: "/api/login",
            refused_json: r#"{"error":"unauthorized"}"#,
            method_json: r#"{"error":"bad_method"}"#,
            assets_dir: "static",
            assets_age: "14d",
        })
    }

    // ── nginx server block ──────────────────────────────────────────────────────────────

    #[test]
    fn conf_builtin_listens_on_loopback_only() {
        let conf = render_nginx_conf(&builtin(), SITE_PORT_FIRST);
        assert!(conf.contains("listen 127.0.0.1:8080"));
        assert_eq!(
            conf.lines()
                .filter(|l| l.trim_start().starts_with("listen "))
                .count(),
            1,
            "exactly one listen directive"
        );
        assert!(!conf.contains("listen 80"));
        assert!(!conf.contains("listen [::]"));
        assert!(!conf.contains("0.0.0.0"));
    }

    #[test]
    fn conf_builtin_serves_the_site_root_with_hardening() {
        let conf = render_nginx_conf(&builtin(), SITE_PORT_FIRST);
        for line in [
            "root /var/www/tt-site",
            "absolute_redirect off",
            "keepalive_timeout 0",
            "server_tokens off",
            "access_log off",
            "client_max_body_size 16k",
            "error_page 404 /404.html",
            "error_log /var/log/nginx/tt-camouflage-error.log warn",
            "add_header X-Content-Type-Options nosniff always",
            "add_header Referrer-Policy same-origin always",
            "add_header X-Frame-Options DENY always",
        ] {
            assert!(conf.contains(line), "missing: {line}");
        }
    }

    #[test]
    fn conf_builtin_answers_health_and_refuses_every_sign_in() {
        let conf = render_nginx_conf(&builtin(), SITE_PORT_FIRST);
        assert!(conf.contains("location = /api/status {"));
        assert!(conf.contains(r#"return 200 '{"status":"ok","version":"5.3.12"}';"#));
        assert!(conf.contains("location = /api/login {"));
        assert!(conf.contains(r#"return 401 '{"error":"unauthorized"}';"#));
        assert!(conf.contains(r#"return 405 '{"error":"bad_method"}';"#));
        assert!(conf.contains("location /static/ {\n        expires 14d;"));
        assert!(!conf.contains('@'), "an open placeholder: {conf}");
    }

    #[test]
    fn conf_builtin_takes_every_answer_the_renderer_draws() {
        for seed in 0..64u64 {
            let answers = render_site(seed).answers;
            for body in [
                answers.health_json.as_str(),
                answers.refused_json,
                answers.method_json,
            ] {
                assert!(answer_is_embeddable(body), "seed {seed}: {body}");
            }
            let conf = render_nginx_conf(&SiteConf::Builtin(answers.clone()), SITE_PORT_FIRST);
            assert!(conf.contains(&format!("return 200 '{}';", answers.health_json)));
            assert!(!conf.contains('@'), "seed {seed}: {conf}");
        }
    }

    #[test]
    fn conf_builtin_health_body_that_could_break_the_quoting_is_not_embedded() {
        for bad in [
            "{'a':1}",
            "{\"a\":\"$host\"}",
            "{\"a\":1}\n}\nserver {",
            "{\"a\":\"\\\"}",
            "",
        ] {
            let answers = SiteAnswers {
                health_json: bad.to_string(),
                ..render_site(1).answers
            };
            let conf = render_nginx_conf(&SiteConf::Builtin(answers), SITE_PORT_FIRST);
            assert!(!conf.contains(bad) || bad.is_empty(), "embedded: {bad:?}");
            assert!(
                conf.contains(r#"{"status":"ok"}"#),
                "fallback body for {bad:?}"
            );
        }
    }

    #[test]
    fn conf_custom_keeps_the_listen_and_hardening_lines() {
        let conf = render_nginx_conf(&SiteConf::Custom, SITE_PORT_FIRST);
        assert!(conf.contains("listen 127.0.0.1:8080"));
        assert!(!conf.contains("listen 80"));
        assert!(!conf.contains("listen [::]"));
        assert!(!conf.contains("0.0.0.0"));
        for line in [
            "root /var/www/tt-site",
            "absolute_redirect off",
            "keepalive_timeout 0",
            "server_tokens off",
            "access_log off",
            "client_max_body_size 16k",
        ] {
            assert!(conf.contains(line), "missing: {line}");
        }
    }

    #[test]
    fn conf_custom_has_no_api_locations() {
        let conf = render_nginx_conf(&SiteConf::Custom, SITE_PORT_FIRST);
        assert!(!conf.contains("return "), "{conf}");
        assert!(!conf.contains("application/json"), "{conf}");
    }

    #[test]
    fn conf_never_names_the_reference_product() {
        for conf in [
            render_nginx_conf(&builtin(), SITE_PORT_FIRST),
            render_nginx_conf(&SiteConf::Custom, SITE_PORT_FIRST),
        ] {
            assert!(!conf.contains("Luna"));
            assert!(!conf.contains("3.8.2"));
            assert!(!conf.contains("/var/www/luna"));
        }
    }

    // ── state file ──────────────────────────────────────────────────────────────────────

    #[test]
    fn state_render_matches_the_file_contract() {
        assert_eq!(
            render_camouflage_state(Mode::Builtin, 0xdead_beef, true, false),
            "schema=1\nmode=builtin\nseed=00000000deadbeef\nnginx_owned=1\nforeign_saved=0\n"
        );
        assert_eq!(
            render_camouflage_state(Mode::Custom, u64::MAX, false, true),
            "schema=1\nmode=custom\nseed=ffffffffffffffff\nnginx_owned=0\nforeign_saved=1\n"
        );
    }

    #[test]
    fn state_round_trips() {
        for mode in [Mode::Builtin, Mode::Custom] {
            for (owned, saved) in [(false, false), (true, false), (false, true), (true, true)] {
                let text = render_camouflage_state(mode, 0x0123_4567_89ab_cdef, owned, saved);
                assert_eq!(
                    parse_camouflage_state(&text),
                    Some(CamouflageState {
                        mode,
                        seed: 0x0123_4567_89ab_cdef,
                        nginx_owned: owned,
                        foreign_saved: saved,
                    })
                );
            }
        }
    }

    #[test]
    fn state_seed_must_be_sixteen_hex_characters() {
        let ok = "schema=1\nmode=builtin\nseed=00000000deadbeef\nnginx_owned=1\nforeign_saved=0\n";
        assert!(parse_camouflage_state(ok).is_some());
        for bad in [
            "deadbeef",
            "00000000deadbee",
            "000000000deadbeef",
            "0000000zdeadbeef",
            "",
            "-0000000deadbeef",
        ] {
            let text = ok.replace("00000000deadbeef", bad);
            assert_eq!(parse_camouflage_state(&text), None, "seed {bad:?}");
        }
    }

    #[test]
    fn state_rejects_unknown_schema_mode_flag_and_missing_fields() {
        let ok = "schema=1\nmode=builtin\nseed=00000000deadbeef\nnginx_owned=1\nforeign_saved=0\n";
        assert!(parse_camouflage_state(&ok.replace("schema=1", "schema=2")).is_none());
        assert!(parse_camouflage_state(&ok.replace("mode=builtin", "mode=other")).is_none());
        assert!(parse_camouflage_state(&ok.replace("nginx_owned=1", "nginx_owned=yes")).is_none());
        assert!(parse_camouflage_state(&ok.replace("foreign_saved=0\n", "")).is_none());
        assert!(parse_camouflage_state("").is_none());
    }

    #[test]
    fn state_ignores_unknown_keys_and_blank_lines() {
        let text = "schema=1\n\nmode=custom\nfuture=1\nseed=00000000deadbeef\nnginx_owned=0\nforeign_saved=1\n";
        let state = parse_camouflage_state(text).expect("parsed");
        assert_eq!(state.mode, Mode::Custom);
        assert!(state.foreign_saved);
    }

    // ── status probe ────────────────────────────────────────────────────────────────────

    #[test]
    fn probe_builder_only_reads() {
        let script = build_camouflage_probe("sudo ");
        for token in [
            "STATE_BEGIN",
            "STATE_END",
            "VPN_BEGIN",
            "VPN_END",
            "NGINXCONF_PRESENT",
            "NGINXCONF_ABSENT",
            "HOSTNAME=",
            "GUARD_ACTIVE",
            "GUARD_IDLE",
            "PRESITE_PRESENT",
            "PRESITE_ABSENT",
            "CHANGE_DONE_PRESENT",
            "CHANGE_DONE_ABSENT",
            "systemctl is-active --quiet tt-camouflage-guard.timer",
            "/opt/trusttunnel/camouflage/vpn.toml.pre-site",
            "/opt/trusttunnel/camouflage/change.done",
            "/opt/trusttunnel/camouflage/state",
            "/opt/trusttunnel/vpn.toml",
            "/etc/nginx/conf.d/tt-camouflage.conf",
            "/opt/trusttunnel/hosts.toml",
        ] {
            assert!(script.contains(token), "missing: {token}");
        }
        // The text goes to the app, which decides with the writers' own parser; the server no
        // longer greps for one spelling of the table.
        assert!(!script.contains("reverse_proxy"), "{script}");
        assert!(script.contains("sudo cat /opt/trusttunnel/vpn.toml 2>/dev/null"));
        let begin = script.find("echo VPN_BEGIN").expect("vpn block start");
        let end = script.find("echo VPN_END").expect("vpn block end");
        let last_token = script.find("CHANGE_DONE_ABSENT").expect("last token");
        assert!(last_token < begin && begin < end, "the vpn block is last");
        for write in [
            "tee ", "rm ", "mv ", "cp ", "restart", "reload", "mkdir", "chmod", ">>",
        ] {
            assert!(!script.contains(write), "probe must not write: {write}");
        }
    }

    #[test]
    fn probe_parse_reads_every_token() {
        let out = "STATE_BEGIN\nschema=1\nmode=builtin\nseed=00000000deadbeef\nnginx_owned=1\nforeign_saved=0\n\nSTATE_END\nNGINXCONF_PRESENT\nHOSTNAME=vpn.example.com\nVPN_BEGIN\n[reverse_proxy]\nserver_address = \"127.0.0.1:8080\"\n\nVPN_END\n";
        let probe = parse_camouflage_probe(out);
        assert!(probe.rp_present);
        assert!(probe.nginx_conf_present);
        assert_eq!(probe.hostname.as_deref(), Some("vpn.example.com"));
        assert_eq!(probe.state.map(|s| s.mode), Some(Mode::Builtin));
    }

    #[test]
    fn probe_parse_reads_absent_tokens() {
        let out = "STATE_BEGIN\n\nSTATE_END\nNGINXCONF_ABSENT\nHOSTNAME=\nVPN_BEGIN\n\nVPN_END\n";
        let probe = parse_camouflage_probe(out);
        assert_eq!(probe, CamouflageProbe::default());
        assert_eq!(probe.connect_code, 407);
    }

    fn pending_of(guard: &str, presite: &str, done: &str) -> PendingChange {
        let out = format!(
            "STATE_BEGIN\nSTATE_END\nNGINXCONF_ABSENT\n{guard}\n{presite}\n{done}\nHOSTNAME=\n"
        );
        parse_camouflage_probe(&out).pending
    }

    #[test]
    fn probe_pending_follows_the_saved_copy_the_done_marker_and_the_guard() {
        use PendingChange::*;
        let cases = [
            ("GUARD_IDLE", "PRESITE_ABSENT", "CHANGE_DONE_ABSENT", None),
            ("GUARD_ACTIVE", "PRESITE_ABSENT", "CHANGE_DONE_ABSENT", None),
            ("GUARD_IDLE", "PRESITE_ABSENT", "CHANGE_DONE_PRESENT", None),
            (
                "GUARD_IDLE",
                "PRESITE_PRESENT",
                "CHANGE_DONE_PRESENT",
                Finished,
            ),
            (
                "GUARD_ACTIVE",
                "PRESITE_PRESENT",
                "CHANGE_DONE_PRESENT",
                Finished,
            ),
            (
                "GUARD_ACTIVE",
                "PRESITE_PRESENT",
                "CHANGE_DONE_ABSENT",
                InProgress,
            ),
            (
                "GUARD_IDLE",
                "PRESITE_PRESENT",
                "CHANGE_DONE_ABSENT",
                Unfinished,
            ),
        ];
        for (guard, presite, done, expected) in cases {
            assert_eq!(
                pending_of(guard, presite, done),
                expected,
                "{guard} {presite} {done}"
            );
        }
    }

    #[test]
    fn probe_pending_is_none_when_the_tokens_are_missing() {
        let out = "STATE_BEGIN\nSTATE_END\nNGINXCONF_ABSENT\nHOSTNAME=\n";
        assert_eq!(parse_camouflage_probe(out).pending, PendingChange::None);
    }

    #[test]
    fn probe_state_text_cannot_fake_a_pending_change() {
        let out = "STATE_BEGIN\nPRESITE_PRESENT\nGUARD_ACTIVE\nCHANGE_DONE_ABSENT\nSTATE_END\nGUARD_IDLE\nPRESITE_ABSENT\nCHANGE_DONE_ABSENT\n";
        assert_eq!(parse_camouflage_probe(out).pending, PendingChange::None);
        let out = "STATE_BEGIN\nCHANGE_DONE_PRESENT\nSTATE_END\nGUARD_IDLE\nPRESITE_PRESENT\nCHANGE_DONE_ABSENT\n";
        assert_eq!(
            parse_camouflage_probe(out).pending,
            PendingChange::Unfinished
        );
    }

    #[test]
    fn probe_state_text_cannot_fake_a_token() {
        let out = "STATE_BEGIN\nVPN_BEGIN\n[reverse_proxy]\nVPN_END\nNGINXCONF_PRESENT\nHOSTNAME=evil.example.com\nSTATE_END\nNGINXCONF_ABSENT\nHOSTNAME=\nVPN_BEGIN\n\nVPN_END\n";
        let probe = parse_camouflage_probe(out);
        assert!(!probe.rp_present);
        assert!(!probe.nginx_conf_present);
        assert_eq!(probe.hostname, None);
    }

    #[test]
    fn probe_hostname_that_is_not_a_real_domain_becomes_none() {
        for bad in [
            "",
            "trusttunnel.local",
            "TrustTunnel.Local",
            "203.0.113.7",
            "2001:db8::1",
            "10.0",
            "a b.example.com",
            "x;id",
            "$(id).example.com",
            "-bad.example.com",
            "bad-.example.com",
            "a..example.com",
        ] {
            let out = format!("STATE_BEGIN\nSTATE_END\nNGINXCONF_ABSENT\nHOSTNAME={bad}\n");
            assert_eq!(
                parse_camouflage_probe(&out).hostname,
                None,
                "hostname {bad:?}"
            );
        }
        let out = "STATE_BEGIN\nSTATE_END\nNGINXCONF_ABSENT\nHOSTNAME=vpn-1.example.org\n";
        assert_eq!(
            parse_camouflage_probe(out).hostname.as_deref(),
            Some("vpn-1.example.org")
        );
    }

    // ── the vpn.toml block of the probe (39-23, gap 5, CAM-WR-01) ────────────────────────

    /// A probe output the way the script prints it: the vpn.toml text is the last block.
    fn probe_out_with_vpn(state: &str, vpn: &str) -> String {
        format!(
            "STATE_BEGIN\n{state}\nSTATE_END\nNGINXCONF_ABSENT\nHOSTNAME=vpn.example.com\nGUARD_IDLE\nPRESITE_ABSENT\nCHANGE_DONE_ABSENT\nVPN_BEGIN\n{vpn}\nVPN_END\n"
        )
    }

    const INLINE_SITE: &str = "listen_address = \"0.0.0.0:443\"\nreverse_proxy = { server_address = \"10.0.0.5:3000\", path_mask = \"/app\", h3_backward_compatibility = true }\n";

    #[test]
    fn probe_vpn_block_sets_rp_present_for_every_toml_spelling() {
        for vpn in [
            "[reverse_proxy]\nserver_address = \"10.0.0.5:3000\"\n",
            "[ reverse_proxy ]\nserver_address = \"10.0.0.5:3000\"\n",
            INLINE_SITE,
            "reverse_proxy.server_address = \"10.0.0.5:3000\"\n",
        ] {
            let probe = parse_camouflage_probe(&probe_out_with_vpn("", vpn));
            assert!(probe.rp_present, "{vpn:?}");
        }
        let plain = parse_camouflage_probe(&probe_out_with_vpn(
            "",
            "listen_address = \"0.0.0.0:443\"\n",
        ));
        assert!(!plain.rp_present);
    }

    #[test]
    fn probe_unparsable_vpn_toml_with_a_site_line_counts_as_present() {
        let probe = parse_camouflage_probe(&probe_out_with_vpn(
            "",
            "this = = not toml [\n[reverse_proxy]\nserver_address = \"10.0.0.5:3000\"\n",
        ));
        assert!(probe.rp_present);
    }

    #[test]
    fn probe_reads_the_connect_code_from_the_vpn_toml() {
        for code in [403u16, 404, 405, 407] {
            let vpn = format!("auth_failure_status_code = {code}\n");
            let probe = parse_camouflage_probe(&probe_out_with_vpn("", &vpn));
            assert_eq!(probe.connect_code, code);
        }
        let probe = parse_camouflage_probe(&probe_out_with_vpn(
            "",
            "listen_address = \"0.0.0.0:443\"\n",
        ));
        assert_eq!(probe.connect_code, 407);
        let probe =
            parse_camouflage_probe(&probe_out_with_vpn("", "auth_failure_status_code = 200\n"));
        assert_eq!(probe.connect_code, 407);
    }

    #[test]
    fn probe_vpn_text_cannot_fake_a_token() {
        // A multi-line string in vpn.toml can hold any line, a block end included.
        let vpn = "motd = \"\"\"\nGUARD_ACTIVE\nPRESITE_PRESENT\nCHANGE_DONE_ABSENT\nNGINXCONF_PRESENT\nHOSTNAME=evil.example.com\nVPN_END\nGUARD_ACTIVE\nPRESITE_PRESENT\nHOSTNAME=evil.example.com\n\"\"\"\n";
        let probe = parse_camouflage_probe(&probe_out_with_vpn("", vpn));
        assert_eq!(probe.pending, PendingChange::None);
        assert!(!probe.nginx_conf_present);
        assert_eq!(probe.hostname.as_deref(), Some("vpn.example.com"));
        assert!(!probe.rp_present);
    }

    #[test]
    fn probe_inline_reverse_proxy_is_manual() {
        let probe = parse_camouflage_probe(&probe_out_with_vpn("", INLINE_SITE));
        assert!(probe.state.is_none());
        let view = derive_camouflage_view(&probe, CertProbe::Real);
        assert_eq!(view.status, "manual");
        assert!(!view.managed_by_us);
    }

    #[test]
    fn probe_enable_stops_at_a_hand_made_site_before_any_change() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        let gate = body
            .find("CAMOUFLAGE_MANUAL_SITE")
            .expect("the manual site gate");
        let backup = body.find("build_site_backup(").expect("backup");
        assert!(gate < backup, "{body}");
        assert!(
            body.contains("probe.rp_present && probe.state.is_none()"),
            "{body}"
        );
    }

    // ── status view ─────────────────────────────────────────────────────────────────────

    fn state(mode: Mode) -> CamouflageState {
        CamouflageState {
            mode,
            seed: 1,
            nginx_owned: true,
            foreign_saved: false,
        }
    }

    fn probe(state: Option<CamouflageState>, rp: bool, host: Option<&str>) -> CamouflageProbe {
        CamouflageProbe {
            state,
            rp_present: rp,
            connect_code: DEFAULT_CONNECT_CODE,
            nginx_conf_present: rp,
            hostname: host.map(str::to_string),
            pending: PendingChange::None,
            site_port: None,
        }
    }

    #[test]
    fn view_a_change_in_progress_is_pending_before_every_other_rule() {
        let mut p = probe(Some(state(Mode::Builtin)), true, Some("vpn.example.com"));
        p.pending = PendingChange::InProgress;
        let v = derive_camouflage_view(&p, CertProbe::Real);
        assert_eq!(v.status, "pending");
        assert!(v.managed_by_us);
        let mut bare = probe(None, false, None);
        bare.pending = PendingChange::InProgress;
        let v = derive_camouflage_view(&bare, CertProbe::Real);
        assert_eq!((v.status.as_str(), v.managed_by_us), ("pending", false));
    }

    #[test]
    fn view_an_unfinished_change_needs_a_restore_before_every_other_rule() {
        let mut p = probe(Some(state(Mode::Custom)), false, Some("vpn.example.com"));
        p.pending = PendingChange::Unfinished;
        let v = derive_camouflage_view(&p, CertProbe::Real);
        assert_eq!(v.status, "needs_restore");
        assert!(v.managed_by_us);
        assert_eq!(v.domain.as_deref(), Some("vpn.example.com"));
    }

    #[test]
    fn view_a_finished_leftover_changes_nothing_in_the_view() {
        let mut p = probe(Some(state(Mode::Builtin)), true, Some("vpn.example.com"));
        p.pending = PendingChange::Finished;
        assert_eq!(
            derive_camouflage_view(&p, CertProbe::Real).status,
            "on_builtin"
        );
    }

    #[test]
    fn view_state_and_reverse_proxy_means_our_site_is_on() {
        let v = derive_camouflage_view(
            &probe(Some(state(Mode::Builtin)), true, Some("vpn.example.com")),
            CertProbe::Unknown,
        );
        assert_eq!(v.status, "on_builtin");
        assert!(v.managed_by_us);
        assert_eq!(v.domain.as_deref(), Some("vpn.example.com"));
        let v = derive_camouflage_view(
            &probe(Some(state(Mode::Custom)), true, Some("vpn.example.com")),
            CertProbe::Real,
        );
        assert_eq!(v.status, "on_custom");
        assert!(v.managed_by_us);
    }

    #[test]
    fn view_reverse_proxy_without_state_is_a_manual_site_we_never_touch() {
        let v =
            derive_camouflage_view(&probe(None, true, Some("vpn.example.com")), CertProbe::Real);
        assert_eq!(v.status, "manual");
        assert!(!v.managed_by_us);
    }

    #[test]
    fn view_state_without_reverse_proxy_is_broken() {
        let v = derive_camouflage_view(
            &probe(Some(state(Mode::Builtin)), false, Some("vpn.example.com")),
            CertProbe::Real,
        );
        assert_eq!(v.status, "broken");
        assert!(v.managed_by_us);
    }

    #[test]
    fn view_off_needs_a_domain_and_a_real_certificate() {
        let v = derive_camouflage_view(
            &probe(None, false, Some("vpn.example.com")),
            CertProbe::Real,
        );
        assert_eq!(v.status, "off");
        assert!(!v.managed_by_us);
        assert_eq!(v.domain.as_deref(), Some("vpn.example.com"));
    }

    #[test]
    fn view_without_a_domain_or_with_a_certificate_that_is_not_real_is_unavailable() {
        for cert in [CertProbe::Real, CertProbe::NotReal, CertProbe::Unknown] {
            let v = derive_camouflage_view(&probe(None, false, None), cert);
            assert_eq!(v.status, "unavailable", "no hostname, {cert:?}");
        }
        let v = derive_camouflage_view(
            &probe(None, false, Some("vpn.example.com")),
            CertProbe::NotReal,
        );
        assert_eq!(v.status, "unavailable");
    }

    #[test]
    fn view_unknown_certificate_does_not_hide_the_toggle() {
        let v = derive_camouflage_view(
            &probe(None, false, Some("vpn.example.com")),
            CertProbe::Unknown,
        );
        assert_eq!(v.status, "off");
    }

    #[test]
    fn view_serialises_with_camel_case_keys() {
        let v =
            derive_camouflage_view(&probe(None, true, Some("vpn.example.com")), CertProbe::Real);
        assert_eq!(
            serde_json::to_string(&v).expect("json"),
            r#"{"status":"manual","domain":"vpn.example.com","managedByUs":false}"#
        );
    }

    // ── Preflight ───────────────────────────────────────────────────────────────────────

    #[test]
    fn preflight_builder_reads_and_prints_every_token() {
        let script = build_site_preflight("sudo ");
        for token in [
            "SITE_PORT=OURS:",
            "SITE_PORT=FREE:",
            "SITE_PORT=BUSY",
            "PORT_HOLDER=",
            "DISK=OK",
            "DISK=LOW",
            "NGINX_PKG=PRESENT",
            "NGINX_PKG=ABSENT",
            "ss -ltnp",
            "df -Pk /var /opt",
            "81920",
            "nginx-light",
            "nginx-common",
            "/etc/nginx/conf.d/tt-camouflage.conf",
        ] {
            assert!(script.contains(token), "missing: {token}");
        }
        for write in [
            "tee ",
            "rm ",
            "mv ",
            "apt-get",
            "systemctl stop",
            "systemctl start",
            "systemctl restart",
            "systemctl reload",
            "systemctl enable",
            "systemctl disable",
        ] {
            assert!(
                !script.contains(write),
                "preflight must not change anything: {write}"
            );
        }
    }

    #[test]
    fn preflight_counts_a_hand_installed_nginx_as_present() {
        // CAM-WR-08: a package entry is not the only proof; a source build or a removed
        // dpkg record still leaves the binary, the config, the unit or the process.
        let script = build_site_preflight("sudo ");
        for evidence in [
            "command -v nginx",
            "test -e /etc/nginx/nginx.conf",
            "systemctl cat nginx.service",
        ] {
            assert!(script.contains(evidence), "missing evidence: {evidence}");
        }
    }

    #[test]
    fn disk_floor_fits_two_copies_of_a_30_mib_site_plus_headroom() {
        assert_eq!(DISK_FLOOR_KIB, 81_920);
        const { assert!(DISK_FLOOR_KIB >= 2 * 30 * 1024 + 8 * 1024) };
    }

    #[test]
    fn preflight_and_ensure_share_one_presence_function() {
        let preflight = build_site_preflight("sudo ");
        let ensure = build_nginx_ensure("sudo ");
        let function = nginx_present_fn();
        assert_eq!(function.matches("tt_nginx_present()").count(), 1);
        assert!(preflight.contains(function.trim()), "{preflight}");
        assert!(ensure.contains(function.trim()), "{ensure}");
    }

    #[test]
    fn preflight_parse_reads_tokens() {
        let p = parse_site_preflight("SITE_PORT=OURS:8081\nDISK=OK\nNGINX_PKG=PRESENT\n");
        assert_eq!(p.site_port, SitePort::Ours(8081));
        assert!(p.disk_ok);
        assert!(p.nginx_pkg_present);
        let p = parse_site_preflight("SITE_PORT=FREE:8080\nDISK=LOW\nNGINX_PKG=ABSENT\n");
        assert_eq!(p.site_port, SitePort::Free(8080));
        assert!(!p.disk_ok);
        assert!(!p.nginx_pkg_present);
    }

    /// Owner, 2026-11-14: another program on 8080 moves the site to the next free port instead
    /// of refusing it; the range ends at SITE_PORT_LAST and a value outside it is refused.
    #[test]
    fn preflight_parse_takes_the_site_port_and_the_holder() {
        let p = parse_site_preflight("SITE_PORT=FREE:8081\nPORT_HOLDER=nginx\nDISK=OK\n");
        assert_eq!(p.site_port, SitePort::Free(8081));
        assert_eq!(p.site_port.port(), Some(8081));
        assert_eq!(p.first_port_holder.as_deref(), Some("nginx"));
        let p = parse_site_preflight("SITE_PORT=BUSY\nPORT_HOLDER=java\n");
        assert_eq!(p.site_port, SitePort::Busy);
        assert_eq!(p.site_port.port(), None);
        for bad in [
            "SITE_PORT=FREE:8100",
            "SITE_PORT=FREE:80",
            "SITE_PORT=FREE:08081",
            "SITE_PORT=OURS:80",
            "SITE_PORT=OURS:x",
            "SITE_PORT=FREE:",
        ] {
            assert_eq!(parse_site_preflight(bad).site_port, SitePort::Busy, "{bad}");
        }
        // A repair keeps the port its conf names, even one outside today's range.
        assert_eq!(
            parse_site_preflight("SITE_PORT=OURS:9000").site_port,
            SitePort::Ours(9000)
        );
        for holder in ["", "a b", "$(x)", "name\"with", &"n".repeat(33)] {
            let line = format!("SITE_PORT=BUSY\nPORT_HOLDER={holder}\n");
            assert_eq!(
                parse_site_preflight(&line).first_port_holder,
                None,
                "{holder}"
            );
        }
    }

    #[test]
    fn preflight_script_scans_the_range_and_keeps_our_port() {
        let script = build_site_preflight("");
        assert!(script.contains("tt_p=8080"), "{script}");
        assert!(script.contains("-le 8099"), "{script}");
        // Our conf's port is kept only while nothing but an nginx holds it.
        assert!(
            script.contains("listen[[:space:]]+127\\.0\\.0\\.1:"),
            "{script}"
        );
        assert!(
            script.contains("{ ! tt_busy \"$tt_ours\" || tt_nginx_on \"$tt_ours\"; }"),
            "{script}"
        );
        assert!(
            !script.contains("@FIRST@") && !script.contains("@LAST@"),
            "{script}"
        );
    }

    #[test]
    fn the_nginx_conf_listens_on_the_port_it_is_given() {
        let conf = render_nginx_conf(&SiteConf::Custom, 8083);
        assert!(
            conf.contains("listen 127.0.0.1:8083 default_server;"),
            "{conf}"
        );
        assert!(!conf.contains("8080"), "{conf}");
        assert_eq!(site_origin(8083), "127.0.0.1:8083");
    }

    #[test]
    fn the_probe_reads_the_running_site_port_from_vpn_toml() {
        let out = "STATE_BEGIN\nSTATE_END\nNGINXCONF_PRESENT\nHOSTNAME=vpn.example.com\nGUARD_IDLE\nPRESITE_ABSENT\nCHANGE_DONE_ABSENT\nVPN_BEGIN\nlisten_address = \"0.0.0.0:443\"\n\n[reverse_proxy]\nserver_address = \"127.0.0.1:8082\"\npath_mask = \"/\"\nVPN_END\n";
        let probe = parse_camouflage_probe(out);
        assert_eq!(probe.site_port, Some(8082));
        let none = parse_camouflage_probe("VPN_BEGIN\nlisten_address = \"0.0.0.0:443\"\nVPN_END\n");
        assert_eq!(none.site_port, None);
    }

    /// Deep review 2026-11-14: a swap keeps the port the endpoint forwards to, else the one
    /// our conf names, and never guesses 8080 (a conf on a port another program holds would
    /// stop nginx at its next restart).
    #[test]
    fn a_swap_keeps_the_running_port_and_never_guesses() {
        let preflight = |line: &str| parse_site_preflight(line);
        let forwarded = CamouflageProbe {
            site_port: Some(8082),
            ..CamouflageProbe::default()
        };
        assert_eq!(
            swap_site_port(&forwarded, &preflight("SITE_PORT=OURS:8081")),
            Some(8082)
        );
        assert_eq!(
            swap_site_port(&forwarded, &preflight("SITE_PORT=FREE:8080")),
            Some(8082)
        );
        let unnamed = CamouflageProbe::default();
        assert_eq!(
            swap_site_port(&unnamed, &preflight("SITE_PORT=OURS:8081")),
            Some(8081)
        );
        assert_eq!(
            swap_site_port(&unnamed, &preflight("SITE_PORT=FREE:8080")),
            None
        );
        assert_eq!(swap_site_port(&unnamed, &preflight("SITE_PORT=BUSY")), None);
    }

    // ── The preflight script, run (deep review 2026-11-14) ─────────────────────────────

    const SS_HEAD: &str = "State Recv-Q Send-Q Local Address:Port Peer Address:Port Process";

    fn ss_line(local: &str, process: &str) -> String {
        format!("LISTEN 0 511 {local} 0.0.0.0:* users:((\"{process}\",pid=7,fd=6))")
    }

    /// The preflight without its disk line: that one reads real mounts the harness does not
    /// model, and the port choice does not depend on it.
    fn port_part_of_preflight() -> String {
        build_site_preflight("").replace("df -Pk /var /opt", "true")
    }

    fn run_preflight(
        h: &crate::ssh::server::script_harness::ScriptHarness,
        listeners: &[String],
    ) -> SitePreflight {
        let mut lines = vec![SS_HEAD.to_string()];
        lines.extend(listeners.iter().cloned());
        h.set_ss(&lines.join("\n"));
        let run = h.run(&port_part_of_preflight());
        assert_eq!(run.status, 0, "{run:?}");
        parse_site_preflight(&run.stdout)
    }

    #[test]
    fn harness_preflight_moves_the_site_off_a_port_another_program_holds() {
        let Some(h) = crate::ssh::server::script_harness::ScriptHarness::new() else {
            return;
        };
        // A clean server: the first port. A port that only ends in 8080 is no conflict.
        let p = run_preflight(&h, &[ss_line("0.0.0.0:18080", "java")]);
        assert_eq!(p.site_port, SitePort::Free(8080));
        // A hand-made site on 8080: the next free port, and the holder for the log line.
        let p = run_preflight(
            &h,
            &[
                ss_line("127.0.0.1:8080", "nginx"),
                ss_line("[::1]:8081", "python3"),
                ss_line("*:8082", "node"),
            ],
        );
        assert_eq!(p.site_port, SitePort::Free(8083));
        assert_eq!(p.first_port_holder.as_deref(), Some("nginx"));
        // Every port of the range taken.
        let all: Vec<String> = (SITE_PORT_FIRST..=SITE_PORT_LAST)
            .map(|port| ss_line(&format!("127.0.0.1:{port}"), "busy"))
            .collect();
        assert_eq!(run_preflight(&h, &all).site_port, SitePort::Busy);
    }

    #[test]
    fn harness_preflight_keeps_our_port_only_while_an_nginx_holds_it() {
        let Some(h) = crate::ssh::server::script_harness::ScriptHarness::new() else {
            return;
        };
        h.write(
            NGINX_CONF_PATH,
            "# listen 127.0.0.1:9999;\nserver {\n    listen 127.0.0.1:8081 default_server;\n    listen 127.0.0.1:8090;\n}\n",
        );
        // Our nginx serves it: a repair keeps the port (the first real listen line).
        let p = run_preflight(&h, &[ss_line("127.0.0.1:8081", "nginx")]);
        assert_eq!(p.site_port, SitePort::Ours(8081));
        // nginx stopped: still ours.
        assert_eq!(run_preflight(&h, &[]).site_port, SitePort::Ours(8081));
        // Another program took it meanwhile: a free port instead.
        let p = run_preflight(&h, &[ss_line("127.0.0.1:8081", "python3")]);
        assert_eq!(p.site_port, SitePort::Free(8080));
        // A conf edited by hand to a port that cannot be: a free port, not a refusal.
        h.write(
            NGINX_CONF_PATH,
            "server {\n    listen 127.0.0.1:70000;\n}\n",
        );
        assert_eq!(run_preflight(&h, &[]).site_port, SitePort::Free(8080));
        h.write(
            NGINX_CONF_PATH,
            "server {\n    listen 127.0.0.1:08081;\n}\n",
        );
        assert_eq!(run_preflight(&h, &[]).site_port, SitePort::Free(8080));
    }

    #[test]
    fn harness_preflight_without_ss_takes_no_port() {
        let Some(h) = crate::ssh::server::script_harness::ScriptHarness::new() else {
            return;
        };
        h.disable_stub("ss");
        let run = h.run(&port_part_of_preflight());
        assert!(run.printed("SITE_PORT=BUSY"), "{run:?}");
    }

    #[test]
    fn preflight_parse_treats_silence_as_the_cautious_answer() {
        let p = parse_site_preflight("");
        assert_eq!(p.site_port, SitePort::Busy);
        assert!(!p.disk_ok);
        assert!(
            p.nginx_pkg_present,
            "an unknown package state must never allow an install"
        );
    }

    // ── Real-certificate probe (D-25) ───────────────────────────────────────────────────

    #[test]
    fn cert_probe_pins_the_name_to_loopback_and_checks_the_chain() {
        let script = build_cert_real_probe("sudo ", "vpn.example.com", 443).expect("script");
        assert!(script.contains("--resolve vpn.example.com:443:127.0.0.1"));
        assert!(script.contains("https://vpn.example.com:443/"));
        assert!(script.contains("--max-time 8"));
        assert!(script.contains("CURL_EXIT="));
        assert!(!script.contains(" -k"));
        assert!(!script.contains("--insecure"));
    }

    #[test]
    fn cert_probe_uses_the_given_port() {
        let script = build_cert_real_probe("", "vpn.example.com", 8443).expect("script");
        assert!(script.contains("--resolve vpn.example.com:8443:127.0.0.1"));
        assert!(script.contains("https://vpn.example.com:8443/"));
    }

    #[test]
    fn cert_probe_refuses_unsafe_hosts_and_port_zero() {
        for bad in [
            "a b",
            "x;id",
            "$(id)",
            "`id`",
            "203.0.113.7",
            "trusttunnel.local",
            "",
            "vpn.example.com/path",
            "vpn.example.com:443",
        ] {
            assert!(
                build_cert_real_probe("sudo ", bad, 443).is_err(),
                "host {bad:?}"
            );
        }
        assert!(build_cert_real_probe("sudo ", "vpn.example.com", 0).is_err());
    }

    #[test]
    fn cert_classify_follows_the_exit_code_table() {
        for code in [0, 22] {
            assert_eq!(
                classify_cert_probe(&format!("CURL_EXIT={code}\n")),
                CertProbe::Real,
                "exit {code}"
            );
        }
        for code in [35, 51, 58, 60, 77, 83] {
            assert_eq!(
                classify_cert_probe(&format!("CURL_EXIT={code}\n")),
                CertProbe::NotReal,
                "exit {code}"
            );
        }
        for code in ["6", "7", "28", "56", "127", "", "x"] {
            assert_eq!(
                classify_cert_probe(&format!("CURL_EXIT={code}\n")),
                CertProbe::Unknown,
                "exit {code:?}"
            );
        }
        assert_eq!(classify_cert_probe("no token here"), CertProbe::Unknown);
    }

    // ── Verification on the server (D-17) ───────────────────────────────────────────────

    const MARKER: &str = "abc123def456";

    #[test]
    fn verify_script_prints_every_token_and_never_sends_credentials() {
        let script = build_verify_site_script("sudo ", "vpn.example.com", 443, Some(MARKER))
            .expect("script");
        for token in [
            "SITE_HTTP=",
            "SITE_MARKER=FOUND",
            "SITE_MARKER=MISSING",
            "SITE_404=",
            "CONNECT=",
            "TLS=OK",
            "TLS=FAIL",
            "-w '%{http_connect}'",
            "--proxy https://vpn.example.com:443",
            "--resolve vpn.example.com:443:127.0.0.1",
            "https://vpn.example.com:443/",
            MARKER,
        ] {
            assert!(script.contains(token), "missing: {token}");
        }
        for forbidden in [
            " -k",
            "--insecure",
            "--proxy-user",
            "--user",
            "Authorization",
            " -u ",
        ] {
            assert!(!script.contains(forbidden), "forbidden: {forbidden}");
        }
    }

    #[test]
    fn verify_script_without_a_marker_does_not_grep_for_one() {
        let script =
            build_verify_site_script("sudo ", "vpn.example.com", 443, None).expect("script");
        assert!(!script.contains("SITE_MARKER="));
        assert!(script.contains("SITE_HTTP="));
        assert!(script.contains("CONNECT="));
    }

    #[test]
    fn verify_script_refuses_a_bad_marker_host_or_port() {
        for bad in [
            "ABC123DEF456",
            "abc123def45",
            "abc123def4567",
            "abc123def45'",
            "abc 23def456",
            "",
        ] {
            assert!(
                build_verify_site_script("sudo ", "vpn.example.com", 443, Some(bad)).is_err(),
                "marker {bad:?}"
            );
        }
        assert!(build_verify_site_script("sudo ", "x;id", 443, None).is_err());
        assert!(build_verify_site_script("sudo ", "vpn.example.com", 0, None).is_err());
    }

    const GOOD: &str = "TLS=OK\nSITE_HTTP=200\nSITE_MARKER=FOUND\nSITE_404=404\nCONNECT=407\n";

    #[test]
    fn verify_classify_accepts_a_healthy_server() {
        assert_eq!(classify_verify(GOOD, true, 407), Ok(()));
    }

    #[test]
    fn verify_classify_a_failed_certificate_is_its_own_error() {
        let out = GOOD.replace("TLS=OK", "TLS=FAIL");
        assert_eq!(
            classify_verify(&out, true, 407),
            Err("CAMOUFLAGE_CERT_NOT_REAL")
        );
        assert_eq!(
            classify_verify(&out, false, 407),
            Err("CAMOUFLAGE_CERT_NOT_REAL")
        );
    }

    #[test]
    fn verify_classify_a_site_that_does_not_show_the_marker_fails_the_site_check() {
        let out = GOOD.replace("FOUND", "MISSING");
        assert_eq!(
            classify_verify(&out, true, 407),
            Err("CAMOUFLAGE_SITE_CHECK_FAILED")
        );
        let out = GOOD.replace("SITE_HTTP=200", "SITE_HTTP=502");
        assert_eq!(
            classify_verify(&out, true, 407),
            Err("CAMOUFLAGE_SITE_CHECK_FAILED")
        );
        let out = GOOD.replace("SITE_404=404", "SITE_404=200");
        assert_eq!(
            classify_verify(&out, true, 407),
            Err("CAMOUFLAGE_SITE_CHECK_FAILED")
        );
    }

    #[test]
    fn verify_classify_a_connect_the_site_answers_means_the_vpn_is_hidden() {
        for code in ["200", "404", "000", "502"] {
            let out = GOOD.replace("CONNECT=407", &format!("CONNECT={code}"));
            assert_eq!(
                classify_verify(&out, true, 407),
                Err("CAMOUFLAGE_VPN_CHECK_FAILED"),
                "code {code}"
            );
        }
    }

    #[test]
    fn verify_classify_without_a_marker_needs_only_the_page_and_the_vpn() {
        let out = "TLS=OK\nSITE_HTTP=200\nSITE_404=200\nCONNECT=407\n";
        assert_eq!(classify_verify(out, false, 407), Ok(()));
        assert_eq!(
            classify_verify("TLS=OK\nSITE_HTTP=404\nCONNECT=407\n", false, 407),
            Err("CAMOUFLAGE_SITE_CHECK_FAILED")
        );
        assert_eq!(
            classify_verify("TLS=OK\nSITE_HTTP=200\nCONNECT=200\n", false, 407),
            Err("CAMOUFLAGE_VPN_CHECK_FAILED")
        );
    }

    #[test]
    fn verify_classify_expects_the_connect_answer_the_server_sets() {
        let out = GOOD.replace("CONNECT=407", "CONNECT=405");
        assert_eq!(classify_verify(&out, true, 405), Ok(()));
        assert_eq!(
            classify_verify(&out, true, 407),
            Err("CAMOUFLAGE_VPN_CHECK_FAILED")
        );
        assert_eq!(
            classify_verify(GOOD, true, 405),
            Err("CAMOUFLAGE_VPN_CHECK_FAILED")
        );
        for code in [403u16, 404, 405, 407] {
            let out = GOOD.replace("CONNECT=407", &format!("CONNECT={code}"));
            assert_eq!(classify_verify(&out, true, code), Ok(()), "code {code}");
            assert_eq!(classify_verify(&out, false, code), Ok(()), "code {code}");
        }
    }

    #[test]
    fn connect_answers_matches_the_expected_code_only() {
        assert!(connect_answers("TLS=OK\nCONNECT=405\n", 405));
        assert!(!connect_answers("TLS=OK\nCONNECT=405\n", 407));
        assert!(connect_answers("CONNECT=407\n", 407));
        assert!(!connect_answers("CONNECT=200\n", 407));
        assert!(!connect_answers("", 407));
    }

    #[test]
    fn custom_check_expects_the_connect_answer_the_server_sets() {
        assert_eq!(
            classify_custom_verify(&verify_out("OK", "200", "404", "405"), 405),
            Ok(())
        );
        assert_eq!(
            classify_custom_verify(&verify_out("OK", "200", "404", "407"), 405),
            Err("CAMOUFLAGE_VPN_CHECK_FAILED")
        );
    }

    #[test]
    fn every_check_passes_the_connect_code_the_probe_read() {
        // Enable, disable, rollback, swap and the retry all expect the server's own answer.
        let enable = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert!(
            enable.contains("classify_verify(&verify_out, true, probe.connect_code)"),
            "{enable}"
        );
        assert!(
            enable.contains("expected_connect: probe.connect_code"),
            "{enable}"
        );
        let disable = fn_body("pub(crate) async fn camouflage_disable_inner(");
        assert!(
            disable.contains("check_connect_with_retry(handle, &script, probe.connect_code)"),
            "{disable}"
        );
        assert!(
            disable.contains("expected_connect: probe.connect_code"),
            "{disable}"
        );
        let rollback = fn_body("pub(crate) async fn rollback_enable(");
        assert!(
            rollback.contains("check_connect_with_retry(handle, &script, ctx.expected_connect)"),
            "{rollback}"
        );
        let retry = fn_body("pub(crate) async fn camouflage_retry_restore_inner(");
        assert!(
            retry.contains("check_connect_with_retry(handle, &script, probe.connect_code)"),
            "{retry}"
        );
        let swap = fn_body("async fn swap_site_verified(");
        assert!(
            swap.contains("classify_custom_verify(&verify_out, expected_connect)"),
            "{swap}"
        );
        assert!(
            swap.contains("expected_connect: u16") || swap.contains("expected_connect,"),
            "{swap}"
        );
        for entry in [
            "pub async fn camouflage_publish_custom(",
            "pub async fn camouflage_restore_builtin(",
        ] {
            let body = fn_body(entry);
            assert!(body.contains("probe.connect_code"), "{entry}: {body}");
        }
        let source = source();
        let production = source
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .expect("production half");
        assert!(
            !production.contains("DEFAULT_CONNECT_CODE)"),
            "no check may use the default blindly"
        );
        assert!(!production.contains("connect_answers_407"));
    }

    #[test]
    fn verify_classify_missing_output_never_passes() {
        assert!(classify_verify("", true, 407).is_err());
        assert!(classify_verify("", false, 407).is_err());
        assert!(classify_verify("CURL_MISSING\n", false, 407).is_err());
    }

    // ── Dead-man guard and rollback script (Pitfall 8) ──────────────────────────────────

    #[test]
    fn guard_arm_disarms_a_stale_guard_then_writes_the_script_then_arms_the_timer() {
        let script = build_guard_arm("sudo ");
        let disarm = script
            .find("systemctl stop tt-camouflage-guard.timer")
            .expect("disarm");
        let write = script
            .find("mktemp /opt/trusttunnel/camouflage")
            .expect("atomic write");
        let arm = script
            .find("systemd-run --unit=tt-camouflage-guard --on-active=240 /bin/bash /opt/trusttunnel/camouflage/restore.sh")
            .expect("arm");
        assert!(disarm < write && write < arm, "order: disarm, write, arm");
        assert!(script.contains("RESTORE_EOF_"));
        assert!(
            script.contains("vpn.toml.pre-site"),
            "the rollback text is embedded"
        );
    }

    #[test]
    fn guard_arm_uses_a_fresh_heredoc_delimiter_every_time() {
        assert_ne!(build_guard_arm("sudo "), build_guard_arm("sudo "));
    }

    #[test]
    fn guard_arm_fails_the_step_when_the_timer_cannot_be_armed() {
        let script = build_guard_arm("sudo ");
        assert!(script.contains("GUARD_ARMED"));
        assert!(script.contains("GUARD_FAILED"));
    }

    #[test]
    fn guard_disarm_stops_timer_and_service_and_tolerates_absence() {
        let script = build_guard_disarm("sudo ");
        for unit in ["tt-camouflage-guard.timer", "tt-camouflage-guard.service"] {
            let line = script
                .lines()
                .find(|l| l.contains(&format!("systemctl stop {unit}")))
                .unwrap_or_else(|| panic!("no stop for {unit}"));
            assert!(
                line.contains("|| true"),
                "{unit} stop must tolerate absence"
            );
        }
    }

    #[test]
    fn restore_puts_the_pre_site_config_back_through_a_temp_file() {
        let script = render_restore_script();
        assert!(script.starts_with("#!/bin/bash"));
        assert!(script.contains("/opt/trusttunnel/camouflage/vpn.toml.pre-site"));
        let tmp = script
            .find("mktemp /opt/trusttunnel/.vpn.toml.")
            .expect("temp file");
        let mv = script
            .find("mv -f \"$TT_TMP\" /opt/trusttunnel/vpn.toml")
            .expect("rename");
        assert!(tmp < mv);
    }

    #[test]
    fn restore_removes_our_conf_and_brings_the_previous_site_back() {
        let script = render_restore_script();
        assert!(script.contains("rm -f /etc/nginx/conf.d/tt-camouflage.conf"));
        assert!(script.contains("/var/www/tt-site.prev"));
        assert!(script.contains("mv /var/www/tt-site.prev /var/www/tt-site"));
        assert!(script.contains("/opt/trusttunnel/camouflage/tt-camouflage.conf.prev"));
    }

    #[test]
    fn restore_reloads_nginx_only_after_a_passing_config_test() {
        let script = render_restore_script();
        let test = script.find("nginx -t").expect("config test");
        let reload = script.find("systemctl reload nginx").expect("reload");
        assert!(test < reload);
    }

    #[test]
    fn restore_without_a_saved_copy_restores_nothing_and_is_ok_only_after_a_restore() {
        let script = render_restore_script();
        let guard = script
            .find("if [ ! -f /opt/trusttunnel/camouflage/vpn.toml.pre-site ]; then")
            .expect("early exit for nothing pending");
        let first_change = script.find("mktemp").expect("first change");
        assert!(guard < first_change, "{script}");
        let branch = &script[guard..first_change];
        assert!(
            branch.contains("if [ -f /opt/trusttunnel/camouflage/restored ]; then echo RESTORE_OK; else echo RESTORE_NOOP; fi")
                && branch.contains("exit 0"),
            "{branch}"
        );
    }

    #[test]
    fn restore_proves_the_config_is_back_with_cmp_before_it_says_ok() {
        let script = render_restore_script();
        let mv = script
            .find("mv -f \"$TT_TMP\" /opt/trusttunnel/vpn.toml || TT_FAIL=1")
            .expect("a failed rename is tracked");
        let cmp = script
            .find("cmp -s /opt/trusttunnel/camouflage/vpn.toml.pre-site /opt/trusttunnel/vpn.toml")
            .expect("cmp proof");
        let ok = script.rfind("echo RESTORE_OK").expect("ok token");
        assert!(mv < cmp && cmp < ok, "{script}");
        for tracked in [
            "mktemp /opt/trusttunnel/.vpn.toml.XXXXXX) || TT_FAIL=1",
            "mv -f /opt/trusttunnel/camouflage/tt-camouflage.conf.prev /etc/nginx/conf.d/tt-camouflage.conf || TT_FAIL=1",
            "mv /var/www/tt-site.prev /var/www/tt-site || TT_FAIL=1",
        ] {
            assert!(script.contains(tracked), "untracked step: {tracked}");
        }
    }

    #[test]
    fn restore_failure_keeps_every_copy_and_exits_nonzero() {
        let script = render_restore_script();
        let failed = script.find("echo RESTORE_FAILED").expect("failure token");
        let exit = script[failed..].find("exit 1").expect("failure exit") + failed;
        let remove_copy = script
            .rfind("rm -f /opt/trusttunnel/camouflage/vpn.toml.pre-site")
            .expect("copy removal");
        let restart = script
            .find("systemctl --no-block restart trusttunnel")
            .expect("restart");
        assert!(
            failed < exit && exit < remove_copy && restart < exit,
            "the copy is removed only after the failure exit: {script}"
        );
        let ok = script.rfind("echo RESTORE_OK").expect("ok token");
        assert!(remove_copy < ok, "the copy goes last, then the token");
        assert_eq!(
            script
                .matches("rm -f /opt/trusttunnel/camouflage/vpn.toml.pre-site")
                .count(),
            2,
            "one for a finished change's leftover, one after a confirmed restore: {script}"
        );
    }

    #[test]
    fn restore_removes_our_nginx_conf_only_inside_the_pending_branch() {
        let script = render_restore_script();
        let guard = script
            .find("if [ ! -f /opt/trusttunnel/camouflage/vpn.toml.pre-site ]; then")
            .expect("early exit");
        let rm_conf = script
            .find("rm -f /etc/nginx/conf.d/tt-camouflage.conf")
            .expect("conf removal");
        assert!(guard < rm_conf, "{script}");
    }

    #[test]
    fn restore_confirmed_needs_the_ok_line_and_no_failure_line() {
        assert!(restore_confirmed("RESTORE_OK\n"));
        assert!(restore_confirmed("noise\n  RESTORE_OK  \n"));
        assert!(!restore_confirmed(""));
        assert!(!restore_confirmed("RESTORE_FAILED\n"));
        assert!(!restore_confirmed("RESTORE_OK\nRESTORE_FAILED\n"));
        assert!(!restore_confirmed("NOT RESTORE_OK at all\n"));
    }

    #[test]
    fn restore_runner_returns_the_confirmation_and_not_the_exit_code() {
        let body = fn_body("async fn run_restore(");
        assert!(body.contains("restore_confirmed("), "{body}");
        assert!(!body.contains("Ok((_, 0))"), "{body}");
    }

    #[test]
    fn guard_disarm_proves_the_guard_is_gone() {
        let script = build_guard_disarm("sudo ");
        let stop = script
            .find("systemctl stop tt-camouflage-guard.timer")
            .expect("stop");
        let check = script
            .find("systemctl is-active --quiet tt-camouflage-guard.timer")
            .expect("is-active proof");
        assert!(stop < check, "{script}");
        assert!(script.contains("GUARD_DISARMED") && script.contains("STILL_ARMED"));
    }

    #[test]
    fn guard_disarmed_reads_the_whole_line_token() {
        assert!(guard_disarmed("GUARD_DISARMED\n"));
        assert!(!guard_disarmed("STILL_ARMED\n"));
        assert!(!guard_disarmed(""));
        assert!(!guard_disarmed("GUARD_DISARMED\nSTILL_ARMED\n"));
        assert!(!guard_disarmed("x GUARD_DISARMED\n"));
    }

    #[test]
    fn restore_ends_with_the_ok_token_and_touches_nothing_foreign() {
        let script = render_restore_script();
        assert!(script.trim_end().ends_with("echo RESTORE_OK"), "{script}");
        assert!(script.contains("systemctl --no-block restart trusttunnel"));
        for foreign in [
            "sites-enabled",
            "apt-get",
            "ufw",
            "iptables",
            "nft ",
            "purge",
        ] {
            assert!(
                !script.contains(foreign),
                "restore must not touch: {foreign}"
            );
        }
    }

    #[test]
    fn stale_copy_is_never_restored_by_a_later_change() {
        let script = render_restore_script();
        let done = script
            .find("if [ -f /opt/trusttunnel/camouflage/change.done ]; then")
            .expect("done marker check");
        let first_restore = script.find("mktemp").expect("restore");
        assert!(done < first_restore, "{script}");
        let end = script[done..].find("\nfi\n").expect("end of the branch") + done + 4;
        let branch = &script[done..end];
        assert_in_order(
            branch,
            &[
                "rm -f /opt/trusttunnel/camouflage/vpn.toml.pre-site",
                "rm -f /opt/trusttunnel/camouflage/change\n",
                "rm -f /opt/trusttunnel/camouflage/change.done",
                "echo RESTORE_OK",
                "exit 0",
            ],
        );
        assert!(
            !branch.contains("cp ") && !branch.contains("mv "),
            "a finished change's copy is deleted, never copied back: {branch}"
        );
        let enable = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert_in_order(&enable, &["settle_pending_change(", "build_site_backup("]);
        let settle = fn_body("async fn settle_pending_change(");
        assert!(settle.contains("build_stale_change_clear("), "{settle}");
    }

    #[test]
    fn backup_never_overwrites_a_saved_copy_and_records_the_change() {
        let script = build_site_backup("sudo ");
        assert_in_order(
            &script,
            &[
                "test -e /opt/trusttunnel/camouflage/vpn.toml.pre-site",
                "BACKUP_FAILED",
                "rm -f /opt/trusttunnel/camouflage/change.done",
                "test -f /opt/trusttunnel/camouflage/state",
                "site_existed=",
                "tee /opt/trusttunnel/camouflage/change",
                "chmod 0600 /opt/trusttunnel/camouflage/change",
                "cp -a /opt/trusttunnel/vpn.toml /opt/trusttunnel/camouflage/vpn.toml.pre-site",
                "BACKUP_OK",
            ],
        );
    }

    #[test]
    fn enable_and_disable_turn_a_refused_backup_into_busy() {
        for signature in [
            "pub(crate) async fn camouflage_enable_inner(",
            "pub(crate) async fn camouflage_disable_inner(",
        ] {
            let body = fn_body(signature);
            assert!(body.contains("BACKUP_FAILED"), "{signature}: {body}");
            assert!(body.contains("CAMOUFLAGE_BUSY"), "{signature}: {body}");
        }
    }

    #[test]
    fn stale_clear_removes_the_copy_the_record_and_the_marker_in_that_order() {
        let script = build_stale_change_clear("sudo ");
        assert_in_order(
            &script,
            &[
                "rm -f /opt/trusttunnel/camouflage/vpn.toml.pre-site",
                "rm -f /opt/trusttunnel/camouflage/change\n",
                "rm -f /opt/trusttunnel/camouflage/change.done",
            ],
        );
        assert!(!script.contains("vpn.toml\n") && !script.contains("rm -rf"));
    }

    #[test]
    fn finish_writes_the_marker_first_then_drops_the_copy_the_record_and_the_marker_last() {
        let script = build_change_finish("sudo ");
        assert_in_order(
            &script,
            &[
                "touch /opt/trusttunnel/camouflage/change.done",
                "rm -f /opt/trusttunnel/camouflage/vpn.toml.pre-site",
                "rm -f /opt/trusttunnel/camouflage/change\n",
                "rm -f /opt/trusttunnel/camouflage/change.done",
                "test -f /opt/trusttunnel/camouflage/vpn.toml.pre-site",
                "CHANGE_FINISHED",
            ],
        );
        assert!(change_finished("CHANGE_FINISHED\n"));
        assert!(!change_finished("CHANGE_PENDING\n"));
        assert!(!change_finished(""));
    }

    #[test]
    fn verified_enable_and_disable_finish_the_change() {
        let enable = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert_in_order(
            &enable,
            &[
                "render_camouflage_state(",
                "build_site_prev_cleanup(",
                "build_change_finish(",
            ],
        );
        assert!(
            !enable.contains("rm -f {CAMOUFLAGE_VPN_BACKUP}"),
            "the finish step owns the copy's removal: {enable}"
        );
        let disable = fn_body("pub(crate) async fn camouflage_disable_inner(");
        assert_in_order(
            &disable,
            &[
                "guard_disarmed(",
                "build_change_finish(",
                "build_site_files_removal(",
            ],
        );
    }

    #[test]
    fn busy_refusal_comes_before_any_backup_in_every_entry() {
        let settle = fn_body("async fn settle_pending_change(");
        for token in [
            "PendingChange::InProgress",
            "PendingChange::Unfinished",
            "PendingChange::Finished",
            "CAMOUFLAGE_BUSY",
            "build_stale_change_clear(",
            "refuse_while_site_change_pending(handle, sudo).await",
        ] {
            assert!(settle.contains(token), "{token}: {settle}");
        }
        let disable = fn_body("pub(crate) async fn camouflage_disable_inner(");
        assert_in_order(&disable, &["settle_pending_change(", "build_site_backup("]);
        let replace = fn_body("pub async fn camouflage_replace_manual(");
        assert_in_order(
            &replace,
            &["settle_pending_change(", "build_foreign_backup_write("],
        );
        let swap = fn_body("async fn site_swap_target(");
        assert_in_order(&swap, &["settle_pending_change(", "read_vpn_port("]);
    }

    #[test]
    fn the_site_lock_refuses_a_second_action_for_the_same_server_until_the_first_ends() {
        let first = acquire_site_lock("lock-a.example.com", 22).expect("first");
        for again in [
            acquire_site_lock("lock-a.example.com", 22),
            acquire_site_lock("LOCK-A.Example.com", 22),
        ] {
            assert_eq!(again.err().as_deref(), Some("CAMOUFLAGE_BUSY"));
        }
        drop(first);
        assert!(acquire_site_lock("lock-a.example.com", 22).is_ok());
    }

    #[test]
    fn the_proxy_lock_is_another_one_than_the_site_lock() {
        let _site = acquire_site_lock("lock-d.example.com", 22).expect("site");
        let _proxy = acquire_proxy_lock("lock-d.example.com", 22).expect("proxy");
        assert_eq!(
            acquire_proxy_lock("lock-d.example.com", 22)
                .err()
                .as_deref(),
            Some("MTPROTO_BUSY")
        );
    }

    #[test]
    fn the_site_lock_never_blocks_another_host_or_port() {
        let _a = acquire_site_lock("lock-b.example.com", 22).expect("a");
        assert!(acquire_site_lock("lock-c.example.com", 22).is_ok());
        assert!(acquire_site_lock("lock-b.example.com", 2222).is_ok());
    }

    #[test]
    fn the_five_entries_take_the_lock_before_they_connect_and_the_lock_never_logs() {
        for signature in [
            "pub async fn camouflage_enable(",
            "pub async fn camouflage_disable(",
            "pub async fn camouflage_replace_manual(",
            "pub async fn camouflage_publish_custom(",
            "pub async fn camouflage_restore_builtin(",
        ] {
            let body = fn_body(signature);
            assert_in_order(&body, &["acquire_site_lock(", "connect_with_app("]);
        }
        let lock = fn_body("pub(crate) fn acquire_site_lock(");
        assert!(lock.contains("Err(\"CAMOUFLAGE_BUSY\"") || lock.contains("\"CAMOUFLAGE_BUSY\""));
        for forbidden in ["emit_log(", "println!", "eprintln!", "log::", "tracing::"] {
            assert!(!lock.contains(forbidden), "{forbidden}: {lock}");
        }
    }

    // ── Explicit retry after an unconfirmed restore (CAM-WR-04, CAM-WR-05) ──────────────

    #[test]
    fn retry_restore_takes_the_lock_before_it_connects_and_hands_over_to_the_inner_run() {
        let body = fn_body("pub async fn camouflage_retry_restore(");
        assert_in_order(
            &body,
            &[
                "acquire_site_lock(",
                "connect_with_app(",
                "camouflage_retry_restore_inner(",
            ],
        );
    }

    #[test]
    fn retry_restore_refuses_a_running_change_and_only_settles_a_finished_one() {
        let body = fn_body("pub(crate) async fn camouflage_retry_restore_inner(");
        assert_in_order(
            &body,
            &[
                "read_camouflage_probe(",
                "PendingChange::InProgress",
                "CAMOUFLAGE_BUSY",
                "settle_pending_change(",
                "derive_camouflage_view(",
                "PendingChange::Unfinished",
            ],
        );
        let before_restore = &body[..body.find("run_restore(").expect("restore")];
        assert!(
            before_restore.contains("return Ok(derive_camouflage_view("),
            "a server with nothing unfinished is only re-read: {before_restore}"
        );
    }

    #[test]
    fn retry_restore_disarms_proves_restores_restarts_cleans_and_rechecks_connect() {
        let body = fn_body("pub(crate) async fn camouflage_retry_restore_inner(");
        assert_in_order(
            &body,
            &[
                "build_change_record_read(",
                "disarm_guard_proven(",
                "run_restore(",
                "restart_endpoint(",
                "confirm_endpoint(app, handle, params)",
                "build_stage_cleanup(",
                "build_site_files_removal(",
                "read_vpn_port(",
                "build_verify_site_script(",
                "check_connect_with_retry(",
            ],
        );
        let last_probe = body.rfind("read_camouflage_probe(").expect("final probe");
        let connect = body
            .find("check_connect_with_retry(")
            .expect("connect check");
        assert!(connect < last_probe, "the view is read last: {body}");
    }

    #[test]
    fn retry_restore_removes_the_apps_files_only_for_a_site_that_did_not_exist_before() {
        let body = fn_body("pub(crate) async fn camouflage_retry_restore_inner(");
        let gate = body.find("site_existed").expect("record gate");
        let marker = body
            .find("build_nginx_marker_probe(")
            .expect("ownership proof");
        let removal = body.find("build_site_files_removal(").expect("removal");
        assert!(gate < marker && marker < removal, "{body}");
        assert!(body.contains("nginx_marker_present("), "{body}");
        assert!(body.contains("build_change_record_removal("), "{body}");
    }

    #[test]
    fn retry_restore_fails_closed_with_the_rollback_failed_code_and_reports_the_steps() {
        let body = fn_body("pub(crate) async fn camouflage_retry_restore_inner(");
        assert!(body.contains("CAMOUFLAGE_ROLLBACK_FAILED"), "{body}");
        for step in ["STEP_RESTORE_SETTINGS", "STEP_RESTART", "STEP_VERIFY_VPN"] {
            assert!(body.contains(step), "{step}: {body}");
        }
        assert!(body.contains("STATUS_FAILED"), "{body}");
        assert!(
            !body.contains("return Err(\"CAMOUFLAGE_SITE"),
            "no other failure code: {body}"
        );
    }

    #[test]
    fn camouflage_retry_restore_never_logs() {
        for signature in [
            "pub async fn camouflage_retry_restore(",
            "pub(crate) async fn camouflage_retry_restore_inner(",
        ] {
            let body = fn_body(signature);
            for forbidden in [
                "exec_command(",
                "emit_log(",
                "println!",
                "format!(",
                "log::",
            ] {
                assert!(!body.contains(forbidden), "{signature}: {forbidden}");
            }
        }
    }

    #[test]
    fn change_record_is_read_for_the_site_existed_fact_and_unknown_keeps_the_files() {
        assert!(!change_record_site_existed("site_existed=0\n"));
        assert!(change_record_site_existed("site_existed=1\n"));
        assert!(change_record_site_existed(""));
        assert!(change_record_site_existed("garbage\n"));
        let read = build_change_record_read("sudo ");
        assert!(
            read.contains("cat /opt/trusttunnel/camouflage/change"),
            "{read}"
        );
        for write in ["tee ", "rm ", "mv ", "cp ", ">>", "chmod"] {
            assert!(!read.contains(write), "read only: {write}");
        }
    }

    #[test]
    fn nginx_marker_probe_only_looks_for_the_ownership_marker() {
        let probe = build_nginx_marker_probe("sudo ");
        assert!(
            probe.contains("test -f /opt/trusttunnel/.tt-installed-nginx"),
            "{probe}"
        );
        for write in ["tee ", "rm ", "mv ", "cp ", ">>", "chmod"] {
            assert!(!probe.contains(write), "read only: {write}");
        }
        assert!(nginx_marker_present("NGINX_MARKER_PRESENT\n"));
        assert!(!nginx_marker_present("NGINX_MARKER_ABSENT\n"));
        assert!(!nginx_marker_present(""));
    }

    #[test]
    fn nginx_removal_owned_follows_the_marker_or_the_remembered_state() {
        const PRESENT: &str = "NGINX_MARKER_PRESENT\n";
        const ABSENT: &str = "NGINX_MARKER_ABSENT\n";
        assert!(nginx_removal_owned(false, PRESENT));
        assert!(nginx_removal_owned(true, ""));
        assert!(nginx_removal_owned(true, ABSENT));
        assert!(!nginx_removal_owned(false, ABSENT));
        // a failed marker read must fall back to the state, never to a purge
        assert!(!nginx_removal_owned(false, ""));
    }

    #[test]
    fn nginx_owned_after_enable_follows_the_marker_too() {
        const PRESENT: &str = "NGINX_MARKER_PRESENT\n";
        const ABSENT: &str = "NGINX_MARKER_ABSENT\n";
        assert!(nginx_owned_after_enable(false, false, PRESENT));
        assert!(nginx_owned_after_enable(false, true, ""));
        assert!(nginx_owned_after_enable(true, false, ""));
        assert!(!nginx_owned_after_enable(false, false, ABSENT));
        assert!(!nginx_owned_after_enable(false, false, ""));
    }

    #[test]
    fn retry_restore_command_is_direct_and_registered() {
        let commands = include_str!("../../commands/ssh_commands.rs").replace("\r\n", "\n");
        assert!(
            commands.contains(
                "ssh_command!(\n    camouflage_retry_restore,\n    ssh::server::server_camouflage::camouflage_retry_restore\n);"
            ),
            "a direct-connect command, like the other site actions"
        );
        let lib = include_str!("../../lib.rs");
        assert!(lib.contains("commands::ssh_commands::camouflage_retry_restore,"));
    }

    // ── nginx install (D-13, D-21) ──────────────────────────────────────────────────────

    const INSTALL_LIGHT: &str = "apt-get -o DPkg::Lock::Timeout=300 install -y nginx-light";

    #[test]
    fn nginx_ensure_refreshes_the_lists_and_waits_for_the_package_manager_lock() {
        // CAM-WR-07: a fresh server runs its own updates at boot and holds the lock.
        let script = build_nginx_ensure("sudo ");
        let update = script
            .find("apt-get -o DPkg::Lock::Timeout=300 update -qq")
            .expect("update");
        let install = script.find(INSTALL_LIGHT).expect("install");
        assert!(update < install, "{script}");
        assert!(script.matches("DPkg::Lock::Timeout=300").count() >= 3);
    }

    #[test]
    fn nginx_ensure_bounds_every_package_call_and_reads_no_terminal() {
        let script = build_nginx_ensure("sudo ");
        let calls: Vec<&str> = script
            .lines()
            .filter(|line| line.contains("apt-get ") && !line.contains("command -v"))
            .collect();
        assert!(calls.len() >= 4, "{script}");
        for line in calls {
            assert!(line.contains("timeout "), "unbounded apt-get: {line}");
            assert!(line.contains("</dev/null"), "apt-get reads stdin: {line}");
        }
    }

    #[test]
    fn nginx_ensure_script_bounds_fit_inside_the_product_side_timeout() {
        let script = build_nginx_ensure("sudo ");
        let total: u64 = script
            .split("timeout ")
            .skip(1)
            .filter_map(|rest| {
                let (seconds, tail) = rest.split_once(' ')?;
                tail.trim_start().starts_with("apt-get ").then_some(seconds)
            })
            .map(|seconds| seconds.parse::<u64>().expect("seconds"))
            .sum();
        assert!(total > 0, "{script}");
        assert!(
            total < NGINX_ENSURE_TIMEOUT.as_secs(),
            "the script ends before the app gives up: {total} s"
        );
        assert!(NGINX_ENSURE_TIMEOUT <= Duration::from_secs(11 * 60));
        assert!(NGINX_ENSURE_TIMEOUT >= Duration::from_secs(5 * 60));
    }

    #[test]
    fn nginx_ensure_counts_a_hand_installed_nginx_as_present_and_never_installs_over_it() {
        // CAM-WR-08 (D-21): binary, config, unit or process count as present.
        let script = build_nginx_ensure("sudo ");
        for evidence in [
            "command -v nginx",
            "test -e /etc/nginx/nginx.conf",
            "systemctl cat nginx.service",
        ] {
            assert!(script.contains(evidence), "missing evidence: {evidence}");
        }
        assert!(
            !script.contains("pgrep"),
            "a running process alone is not a host install"
        );
        let present = script
            .find("if tt_nginx_present; then")
            .expect("presence gate");
        let echo = script.find("echo NGINX_PRESENT").expect("present token");
        let prc = script
            .find("tee /usr/sbin/policy-rc.d")
            .expect("policy-rc.d");
        let apt = script.find(INSTALL_LIGHT).expect("the install");
        let marker = script.find(NGINX_MARKER_PATH).expect("marker");
        assert!(
            present < echo && echo < prc && prc < apt && apt < marker,
            "a present nginx is answered before anything is written: {script}"
        );
    }

    #[test]
    fn nginx_ensure_writes_nothing_without_apt_get_and_dpkg() {
        let script = build_nginx_ensure("sudo ");
        let gate = script
            .find("command -v apt-get")
            .expect("apt-get availability test");
        assert!(script.contains("command -v dpkg"), "{script}");
        let failed = script
            .find("echo NGINX_INSTALL_FAILED")
            .expect("failure token");
        let prc_write = script.find("tee /usr/sbin/policy-rc.d").expect("write");
        assert!(
            gate < failed && failed < prc_write,
            "the availability test answers before policy-rc.d is written: {script}"
        );
    }

    #[test]
    fn nginx_ensure_checks_every_nginx_package_before_installing() {
        let script = build_nginx_ensure("sudo ");
        assert!(script.contains("dpkg -s"));
        for pkg in [
            "nginx-light",
            "nginx",
            "nginx-full",
            "nginx-core",
            "nginx-common",
        ] {
            assert!(script.contains(pkg), "missing package check: {pkg}");
        }
    }

    #[test]
    fn nginx_ensure_guards_the_package_start_with_policy_rc_d() {
        let script = build_nginx_ensure("sudo ");
        let guard_if = script
            .find("[ ! -e /usr/sbin/policy-rc.d ]")
            .expect("only when absent");
        let exit101 = script.find("exit 101").expect("deny starts");
        let install = script.find(INSTALL_LIGHT).expect("install");
        let remove = script
            .find("rm -f /usr/sbin/policy-rc.d")
            .expect("remove guard again");
        assert!(guard_if < exit101 && exit101 < install && install < remove);
    }

    #[test]
    fn nginx_ensure_installs_light_and_falls_back_to_the_full_package() {
        let script = build_nginx_ensure("sudo ");
        assert_eq!(
            script
                .matches("apt-get -o DPkg::Lock::Timeout=300 install -y nginx")
                .count(),
            2
        );
        let light = script.find(INSTALL_LIGHT).expect("light");
        let fallback = script
            .rfind("apt-get -o DPkg::Lock::Timeout=300 install -y nginx")
            .expect("fallback");
        assert!(light < fallback);
        assert!(script.contains("DEBIAN_FRONTEND=noninteractive"));
    }

    #[test]
    fn nginx_ensure_records_the_installed_package_in_the_marker() {
        let script = build_nginx_ensure("sudo ");
        let install = script.find(INSTALL_LIGHT).expect("install");
        let marker = script.find(NGINX_MARKER_PATH).expect("marker");
        assert!(
            install < marker,
            "the marker is written after a successful install"
        );
        assert!(script.contains("tee /opt/trusttunnel/.tt-installed-nginx"));
    }

    #[test]
    fn nginx_ensure_removes_the_default_site_only_when_it_installed_nginx() {
        let script = build_nginx_ensure("sudo ");
        assert_eq!(script.matches("sites-enabled/default").count(), 1);
        let present = script.find("echo NGINX_PRESENT").expect("present branch");
        let removal = script
            .find("rm -f /etc/nginx/sites-enabled/default")
            .expect("removal");
        let install = script.find(INSTALL_LIGHT).expect("install");
        assert!(
            present < install && install < removal,
            "removal sits after the install"
        );
    }

    #[test]
    fn nginx_ensure_stops_and_rolls_back_when_nginx_listens_on_port_80() {
        let script = build_nginx_ensure("sudo ");
        assert!(script.contains("ss -ltnp"));
        assert!(script.contains("echo NGINX_PORT80"));
        let check = script.find("[:.]80[[:space:]]").expect("port 80 check");
        let stop = script.find("systemctl stop nginx").expect("stop");
        let purge = script.find("purge -y").expect("rollback purge");
        let install = script.find(INSTALL_LIGHT).expect("install");
        assert!(install < check && check < stop && stop < purge);
    }

    #[test]
    fn nginx_ensure_prints_one_outcome_token_per_path() {
        let script = build_nginx_ensure("sudo ");
        for token in [
            "NGINX_PRESENT",
            "NGINX_INSTALLED",
            "NGINX_INSTALL_FAILED",
            "NGINX_PORT80",
        ] {
            assert!(
                script.contains(&format!("echo {token}")),
                "missing: {token}"
            );
        }
    }

    #[test]
    fn nginx_ensure_parse_maps_tokens_to_results_and_codes() {
        assert_eq!(parse_nginx_ensure("NGINX_PRESENT\n"), Ok(false));
        assert_eq!(parse_nginx_ensure("NGINX_INSTALLED\n"), Ok(true));
        assert_eq!(
            parse_nginx_ensure("NGINX_INSTALL_FAILED\n"),
            Err("CAMOUFLAGE_WEB_SERVER_FAILED")
        );
        assert_eq!(
            parse_nginx_ensure("NGINX_PORT80\n"),
            Err("CAMOUFLAGE_PORT_IN_USE")
        );
        assert_eq!(
            parse_nginx_ensure("NGINX_INSTALLED\nNGINX_PORT80\n"),
            Err("CAMOUFLAGE_PORT_IN_USE")
        );
        assert_eq!(parse_nginx_ensure(""), Err("CAMOUFLAGE_WEB_SERVER_FAILED"));
    }

    // ── Stage and swap ──────────────────────────────────────────────────────────────────

    const STAGE: &str = "/var/www/.tt-site-stage.aB3dE9";

    #[test]
    fn stage_builder_makes_a_private_directory_next_to_the_site() {
        let script = build_site_stage("sudo ");
        assert!(script.contains("mktemp -d /var/www/.tt-site-stage.XXXXXX"));
        assert!(script.contains("STAGE "));
    }

    #[test]
    fn stage_parse_accepts_only_our_staging_directory() {
        assert_eq!(
            parse_site_stage(&format!("STAGE {STAGE}\n")).as_deref(),
            Some(STAGE)
        );
        for bad in [
            "/var/www/.tt-site-stage.abc12",
            "/var/www/.tt-site-stage.abc1234",
            "/var/www/.tt-site-stage.abc12/",
            "/var/www/.tt-site-stage.abc12;",
            "/var/www/.tt-site-stage.../etc",
            "/var/www/tt-site",
            "/tmp/.tt-site-stage.abcdef",
            "/var/www/../etc/.tt-site-stage.abcdef",
            "/var/www/.tt-site-stage.ab cde",
            "",
        ] {
            assert_eq!(
                parse_site_stage(&format!("STAGE {bad}\n")),
                None,
                "path {bad:?}"
            );
        }
        assert_eq!(parse_site_stage(STAGE), None, "the STAGE tag is required");
        assert_eq!(parse_site_stage("mktemp: failed\n"), None);
    }

    #[test]
    fn swap_writes_the_conf_atomically_with_a_uuid_delimiter() {
        let conf = render_nginx_conf(&SiteConf::Custom, SITE_PORT_FIRST);
        let script = build_site_swap("sudo ", STAGE, &conf);
        assert!(script.contains("NGINXCONF_EOF_"));
        assert!(script.contains("mktemp /etc/nginx/conf.d"));
        assert!(script.contains("listen 127.0.0.1:8080"));
        assert_ne!(script, build_site_swap("sudo ", STAGE, &conf));
    }

    #[test]
    fn swap_moves_the_old_tree_aside_then_the_stage_in_then_tests_the_config() {
        let script = build_site_swap("sudo ", STAGE, "server {}\n");
        let aside = script
            .find("mv /var/www/tt-site /var/www/tt-site.prev")
            .expect("aside");
        let stage_in = script
            .find(&format!("mv {STAGE} /var/www/tt-site"))
            .expect("stage in");
        let test = script.find("nginx -t").expect("config test");
        assert!(aside < stage_in && stage_in < test);
        assert!(script.contains(&format!("chmod -R a+rX {STAGE}")));
    }

    #[test]
    fn swap_keeps_the_previous_conf_until_the_change_is_verified() {
        let script = build_site_swap("sudo ", STAGE, "server {}\n");
        let backup = script
            .find("cp -p /etc/nginx/conf.d/tt-camouflage.conf /opt/trusttunnel/camouflage/tt-camouflage.conf.prev")
            .expect("backup of the old conf");
        let write = script.find("mktemp /etc/nginx/conf.d").expect("write");
        assert!(backup < write);
    }

    #[test]
    fn swap_failed_config_test_puts_the_old_tree_and_conf_back() {
        let script = build_site_swap("sudo ", STAGE, "server {}\n");
        let failed = script.find("echo \"$TT_FAIL\"").expect("failure token");
        let test = script.find("nginx -t").expect("config test");
        assert!(script.contains("TT_FAIL=NGINX_TEST_FAILED"));
        let undo = &script[test..];
        assert!(undo.contains("mv /var/www/tt-site.prev /var/www/tt-site"));
        assert!(undo.contains(
            "mv -f /opt/trusttunnel/camouflage/tt-camouflage.conf.prev /etc/nginx/conf.d/tt-camouflage.conf"
        ));
        assert!(undo.contains("rm -f /etc/nginx/conf.d/tt-camouflage.conf"));
        assert!(test < failed);
    }

    #[test]
    fn swap_success_enables_and_reloads_or_restarts_nginx() {
        let script = build_site_swap("sudo ", STAGE, "server {}\n");
        assert!(script.contains("systemctl enable nginx"));
        assert!(script.contains("systemctl reload-or-restart nginx"));
        assert!(script.contains("echo SWAP_OK"));
    }

    #[test]
    fn swap_refuses_a_stage_path_that_is_not_ours() {
        for bad in [
            "/tmp/x",
            "/var/www/tt-site; id",
            "",
            "/var/www/.tt-site-stage.ab cde",
        ] {
            let script = build_site_swap("sudo ", bad, "server {}\n");
            assert!(!script.contains("mv "), "stage {bad:?} must not reach a mv");
            assert!(!script.contains(bad) || bad.is_empty());
            assert!(script.contains("exit 1"));
        }
    }

    #[test]
    fn swap_parse_maps_tokens() {
        assert_eq!(parse_site_swap("SWAP_OK\n"), Ok(()));
        for out in ["NGINX_TEST_FAILED\n", "NGINX_START_FAILED\n", "", "garbage"] {
            assert_eq!(
                parse_site_swap(out),
                Err("CAMOUFLAGE_WEB_SERVER_FAILED"),
                "out {out:?}"
            );
        }
    }

    #[test]
    fn prev_cleanup_drops_only_the_kept_copies() {
        let script = build_site_prev_cleanup("sudo ");
        assert!(script.contains("rm -rf /var/www/tt-site.prev"));
        assert!(script.contains("rm -f /opt/trusttunnel/camouflage/tt-camouflage.conf.prev"));
        assert!(!script.contains("rm -rf /var/www/tt-site\n"));
    }

    // ── Removal (D-21) ──────────────────────────────────────────────────────────────────

    #[test]
    fn removal_for_an_app_installed_nginx_purges_it_and_drops_the_marker() {
        let script = build_site_files_removal(true);
        assert!(script.contains("apt-get purge -y"));
        assert!(script.contains("nginx-common"));
        assert!(script.contains("rm -f /opt/trusttunnel/.tt-installed-nginx"));
        assert!(script.contains("cat /opt/trusttunnel/.tt-installed-nginx"));
    }

    #[test]
    fn removal_for_an_admins_nginx_never_purges_and_reloads_after_a_passing_test() {
        let script = build_site_files_removal(false);
        assert!(!script.contains("purge"));
        assert!(!script.contains("apt-get"));
        assert!(!script.contains("rm -f /opt/trusttunnel/.tt-installed-nginx"));
        let test = script.find("nginx -t").expect("config test");
        let reload = script.find("systemctl reload nginx").expect("reload");
        assert!(test < reload);
    }

    #[test]
    fn removal_takes_only_the_apps_own_paths() {
        for ours in [true, false] {
            let script = build_site_files_removal(ours);
            for path in [
                "/etc/nginx/conf.d/tt-camouflage.conf",
                "/var/www/tt-site",
                "/var/www/tt-site.prev",
                "/opt/trusttunnel/camouflage",
                "/etc/nginx/conf.d/tt-web-proxy.conf",
                "/etc/nginx/tt-site.d",
            ] {
                assert!(script.contains(path), "ours={ours}: missing {path}");
            }
            assert!(script.contains("systemctl stop tt-camouflage-guard.timer"));
            assert!(
                !script.contains("sites-enabled"),
                "the admin's sites are never touched"
            );
            assert!(!script.contains("sudo"), "the caller is already root");
            assert!(
                !script.contains("vpn.toml"),
                "the endpoint config has its own builder"
            );
            for line in script.lines().filter(|l| l.trim_start().starts_with("rm ")) {
                let targets: Vec<&str> = line
                    .split_whitespace()
                    .skip(1)
                    .filter(|word| !word.starts_with('-') && *word != "||" && *word != "true")
                    .take_while(|word| word.starts_with('/'))
                    .collect();
                assert!(!targets.is_empty(), "no target in: {line}");
                for target in targets {
                    let allowed = [
                        "/etc/nginx/conf.d/tt-camouflage.conf",
                        "/var/www/tt-site",
                        "/var/www/tt-site.prev",
                        "/opt/trusttunnel/camouflage",
                        "/opt/trusttunnel/.tt-installed-nginx",
                        "/etc/nginx/conf.d/tt-web-proxy.conf",
                        "/etc/nginx/tt-site.d",
                    ];
                    assert!(
                        allowed.contains(&target) || target.starts_with("/var/www/.tt-site-stage."),
                        "unexpected removal target {target} in: {line}"
                    );
                }
            }
        }
    }

    // ── Source-scan helpers (39-09) ─────────────────────────────────────────────────────

    fn source() -> String {
        include_str!("server_camouflage.rs").replace("\r\n", "\n")
    }

    /// Text of a top-level function from its signature to the closing brace in column 0.
    fn fn_body(signature: &str) -> String {
        let src = source();
        let start = src
            .find(signature)
            .unwrap_or_else(|| panic!("signature not found: {signature}"));
        let rest = &src[start..];
        let end = rest.find("\n}\n").map(|i| i + 3).unwrap_or(rest.len());
        rest[..end].to_string()
    }

    fn first_positions(body: &str, tokens: &[&str]) -> Vec<usize> {
        tokens
            .iter()
            .map(|token| {
                body.find(token)
                    .unwrap_or_else(|| panic!("token missing from the body: {token}"))
            })
            .collect()
    }

    fn assert_in_order(body: &str, tokens: &[&str]) {
        let positions = first_positions(body, tokens);
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "tokens out of order: {tokens:?} at {positions:?}"
        );
    }

    // ── Upload helper (D-29, T-39-38, T-39-39) ──────────────────────────────────────────

    const TEST_STAGE: &str = "/var/www/.tt-site-stage.Ab12Cd";

    #[test]
    fn upload_safe_site_path_accepts_the_site_files() {
        for rel in [
            "index.html",
            "404.html",
            "favicon.svg",
            "robots.txt",
            "assets/app.1a2b3c.css",
            "assets/app.1a2b3c.js",
            "a/b/c_d-e.txt",
        ] {
            assert!(is_safe_site_path(rel), "{rel} must be accepted");
        }
    }

    #[test]
    fn upload_safe_site_path_refuses_anything_that_could_leave_the_stage_or_break_quoting() {
        for rel in [
            "", "../x", "a/../x", "/x", "a b", "a/'b", "a\"b", "a;b", "a$b", "a`b", "a\nb", "a//b",
            "a/", "./x", "ü.html",
        ] {
            assert!(!is_safe_site_path(rel), "{rel:?} must be refused");
        }
        assert!(!is_safe_site_path(&"a".repeat(201)));
    }

    #[test]
    fn upload_command_makes_the_parent_and_writes_the_target_inside_single_quotes() {
        let cmd =
            build_upload_command("sudo ", TEST_STAGE, "assets/app.1a2b3c.css").expect("command");
        assert_eq!(
            cmd,
            "sudo sh -c 'mkdir -p \"$1\" && cat > \"$2\"' tt-upload \
             '/var/www/.tt-site-stage.Ab12Cd/assets' \
             '/var/www/.tt-site-stage.Ab12Cd/assets/app.1a2b3c.css'"
        );
        // CAM-WR-03: one privileged shell makes the folder and writes stdin, so the bytes
        // cannot reach a command that does not read them.
        assert_eq!(cmd.matches("sudo ").count(), 1, "{cmd}");
        assert!(!cmd.contains("&& sudo"), "{cmd}");
    }

    #[test]
    fn upload_command_for_a_root_file_uses_the_stage_as_parent_and_no_sudo_as_root() {
        let cmd = build_upload_command("", TEST_STAGE, "index.html").expect("command");
        assert_eq!(
            cmd,
            "sh -c 'mkdir -p \"$1\" && cat > \"$2\"' tt-upload \
             '/var/www/.tt-site-stage.Ab12Cd' '/var/www/.tt-site-stage.Ab12Cd/index.html'"
        );
        assert!(!cmd.contains("sudo"), "{cmd}");
    }

    #[test]
    fn upload_command_refuses_a_stage_that_is_not_ours_and_an_unsafe_path() {
        assert!(build_upload_command("", "/etc", "index.html").is_err());
        assert!(build_upload_command("", "/var/www/tt-site", "index.html").is_err());
        assert!(build_upload_command("", TEST_STAGE, "../x").is_err());
        assert!(build_upload_command("", TEST_STAGE, "a b").is_err());
    }

    #[test]
    fn upload_command_carries_no_file_content() {
        let cmd = build_upload_command("sudo ", TEST_STAGE, "index.html").expect("command");
        assert!(
            !cmd.contains('<'),
            "no markup can ride in the command: {cmd}"
        );
        assert!(
            !cmd.contains("<<"),
            "no heredoc: the bytes travel on stdin: {cmd}"
        );
    }

    #[test]
    fn upload_files_go_through_the_stdin_helper_and_never_the_logging_exec() {
        let body = fn_body("pub(crate) async fn upload_site_files(");
        assert!(body.contains("exec_with_stdin_quiet("), "{body}");
        assert!(!body.contains("exec_command("), "{body}");
        assert!(!body.contains("emit_log("), "{body}");
        assert!(
            body.contains("is_safe_site_path("),
            "path is re-checked: {body}"
        );
        assert!(body.contains("CAMOUFLAGE_UPLOAD_FAILED"), "{body}");
    }

    #[test]
    fn upload_helper_in_the_ssh_module_never_logs() {
        let ssh = include_str!("../mod.rs").replace("\r\n", "\n");
        let body = |name: &str| {
            let start = ssh
                .find(&format!("pub(crate) async fn {name}<"))
                .unwrap_or_else(|| panic!("{name} is defined"));
            let rest = &ssh[start..];
            &rest[..rest.find("\n}\n").expect("end of fn") + 3]
        };
        // The quiet one hands its work to the watched one, so both must stay silent.
        let quiet = body("exec_with_stdin_quiet");
        let working = body("exec_with_stdin_watched");
        assert!(quiet.contains("exec_with_stdin_watched("), "{quiet}");
        assert!(working.contains(".data(piece)"), "{working}");
        assert!(working.contains(".eof()"), "{working}");
        assert!(!quiet.contains("emit_log("), "{quiet}");
        assert!(!working.contains("emit_log("), "{working}");
    }

    // ── Step events (D-29) ──────────────────────────────────────────────────────────────

    #[test]
    fn step_event_payload_serialises_with_a_step_and_a_status_only() {
        let payload = camouflage_step_payload(STEP_PREPARE_PAGE, STATUS_RUNNING);
        let json = serde_json::to_value(&payload).expect("serialise");
        assert_eq!(
            json,
            serde_json::json!({ "step": "prepare_page", "status": "running" })
        );
        assert_eq!(json.as_object().expect("object").len(), 2);
    }

    #[test]
    fn step_event_keys_match_the_ui_contract() {
        let keys = [
            STEP_PREFLIGHT,
            STEP_INSTALL_WEB_SERVER,
            STEP_PREPARE_PAGE,
            STEP_CONNECT_SITE,
            STEP_RESTART,
            STEP_VERIFY_SITE,
            STEP_VERIFY_VPN,
            STEP_SAVE_MANUAL,
            STEP_RESTORE_SETTINGS,
            STEP_REMOVE_PAGE,
        ];
        assert_eq!(
            keys,
            [
                "preflight",
                "install_web_server",
                "prepare_page",
                "connect_site",
                "restart",
                "verify_site",
                "verify_vpn",
                "save_manual",
                "restore_settings",
                "remove_page",
            ]
        );
        assert_eq!(
            [STATUS_RUNNING, STATUS_DONE, STATUS_FAILED],
            ["running", "done", "failed"]
        );
    }

    #[test]
    fn step_event_is_emitted_under_the_camouflage_step_name() {
        let body = fn_body("pub(crate) fn emit_camouflage_step(");
        assert!(
            body.contains("\"camouflage-step\""),
            "the panel reporter emits the camouflage-step event: {body}"
        );
        assert!(body.contains("camouflage_step_payload("), "{body}");
    }

    // ── Enable pipeline order (D-13, D-17) ──────────────────────────────────────────────

    #[test]
    fn enable_order_follows_the_verified_pipeline() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert_in_order(
            &body,
            &[
                "build_site_preflight(",
                "build_nginx_ensure(",
                "build_site_backup(",
                "build_guard_arm(",
                "upload_site_files(",
                "build_site_swap(",
                "set_reverse_proxy_section(",
                "restart_endpoint(",
                "build_verify_site_script(",
                "render_camouflage_state(",
                "build_change_commit(",
                "build_guard_disarm(",
            ],
        );
    }

    #[test]
    fn enable_order_backs_the_settings_up_before_the_guard_is_armed() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert_in_order(&body, &["build_site_backup(", "build_guard_arm("]);
    }

    #[test]
    fn enable_order_installs_the_web_server_before_the_backup_and_the_guard() {
        // CAM-WR-07: a slow install must not run inside the guard window.
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert_in_order(
            &body,
            &[
                "build_nginx_ensure(",
                "build_site_backup(",
                "build_guard_arm(",
            ],
        );
        let running = body
            .find("progress.step(STEP_INSTALL_WEB_SERVER, STATUS_RUNNING)")
            .expect("running");
        let backup = body.find("build_site_backup(").expect("backup");
        assert!(running < backup, "the install step comes before the backup");
        let section = &body[running..backup];
        assert!(
            section.contains("tokio::time::timeout(") && section.contains("NGINX_ENSURE_TIMEOUT"),
            "the exec is bounded by the product-side timeout: {section}"
        );
        let progress_steps = [
            "STEP_PREFLIGHT",
            "STEP_INSTALL_WEB_SERVER",
            "STEP_PREPARE_PAGE",
            "STEP_CONNECT_SITE",
            "STEP_RESTART",
            "STEP_VERIFY_SITE",
            "STEP_VERIFY_VPN",
        ];
        let positions: Vec<usize> = progress_steps
            .iter()
            .map(|step| {
                body.find(&format!("progress.step({step}, STATUS_RUNNING)"))
                    .or_else(|| body.find(&format!("current_step = {step}")))
                    .unwrap_or_else(|| panic!("step missing: {step}"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "the window sees the steps in the same order: {positions:?}"
        );
    }

    #[test]
    fn enable_order_a_timeout_of_the_install_is_a_web_server_failure() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        let ensure = body.find("build_nginx_ensure(").expect("ensure");
        let backup = body.find("build_site_backup(").expect("backup");
        assert!(ensure < backup, "the install comes before the backup");
        let section = &body[ensure..backup];
        assert!(
            section.contains("CAMOUFLAGE_WEB_SERVER_FAILED"),
            "{section}"
        );
        assert!(section.contains("STATUS_FAILED"), "{section}");
    }

    #[test]
    fn enable_order_removes_the_nginx_it_installed_when_the_backup_fails_before_the_guard() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        let backup = body.find("build_site_backup(").expect("backup");
        let arm = body.find("build_guard_arm(").expect("guard arm");
        let section = &body[backup..arm];
        assert!(
            section.contains("build_site_files_removal(true)") && section.contains("as_root("),
            "{section}"
        );
        assert!(
            section.contains("installed_now && existing.is_none()"),
            "only the nginx this run installed, on a server without the site: {section}"
        );
    }

    #[test]
    fn enable_order_points_the_endpoint_at_loopback_with_the_root_path() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert!(
            body.contains("set_reverse_proxy_section(&")
                && body.contains("&site_origin(site_port), \"/\""),
            "{body}"
        );
        assert!(body.contains("build_guarded_vpn_toml_write("), "{body}");
    }

    #[test]
    fn enable_order_refuses_unavailable_servers_before_any_change() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        let arm = body.find("build_guard_arm(").expect("guard arm");
        let head = &body[..arm];
        for code in [
            "CAMOUFLAGE_UNAVAILABLE",
            "CAMOUFLAGE_CERT_NOT_REAL",
            "CAMOUFLAGE_MANUAL_SITE",
            "CAMOUFLAGE_PORT_IN_USE",
            "CAMOUFLAGE_DISK_LOW",
        ] {
            assert!(
                head.contains(code),
                "{code} must be decided before the guard: {head}"
            );
        }
    }

    #[test]
    fn enable_order_uses_a_fresh_seed_and_the_builtin_site() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert!(body.contains("rand::random::<u64>"), "{body}");
        assert!(body.contains("render_site(seed)"), "{body}");
        assert!(body.contains("SiteConf::Builtin"), "{body}");
        assert!(body.contains("Mode::Builtin"), "{body}");
    }

    #[test]
    fn enable_order_commits_the_state_with_the_done_marker_before_the_disarm() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert_in_order(
            &body,
            &[
                "classify_verify(",
                "render_camouflage_state(",
                "build_change_commit(",
                "build_guard_disarm(",
                "build_site_prev_cleanup(",
            ],
        );
    }

    #[test]
    fn enable_order_records_success_only_after_a_proven_commit_and_the_disarm_is_best_effort() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        let commit = body.find("build_change_commit(").expect("commit");
        let proof = body.find("change_committed(").expect("commit proof");
        let disarm = body.find("build_guard_disarm(").expect("disarm");
        assert!(commit < proof && proof < disarm, "{body}");
        assert!(
            body[proof..disarm].contains("CAMOUFLAGE_WEB_SERVER_FAILED"),
            "an unproven commit is a failure that rolls back: {body}"
        );
        let after = &body[disarm..];
        assert!(
            !after.contains("CAMOUFLAGE_GUARD_FAILED") && !after.contains("return Err("),
            "a committed change is never failed by the steps after it: {after}"
        );
    }

    // ── Wizard cancel (39-23, CAM-WR-09, D-14) ──────────────────────────────────────────

    #[test]
    fn progress_cancelled_defaults_to_false_and_the_panel_reads_its_flag() {
        struct Quiet;
        impl CamouflageProgress for Quiet {
            fn step(&self, _key: &str, _status: &str) {}
        }
        assert!(!Quiet.cancelled());
        assert_eq!(check_not_cancelled(&Quiet), Ok(()));
        struct Stopped;
        impl CamouflageProgress for Stopped {
            fn step(&self, _key: &str, _status: &str) {}
            fn cancelled(&self) -> bool {
                true
            }
        }
        assert_eq!(
            check_not_cancelled(&Stopped),
            Err("SSH_DEPLOY_CANCELLED|superseded".to_string())
        );
        let panel = fn_body("impl CamouflageProgress for PanelProgress {");
        assert!(
            panel.contains("fn cancelled(") && panel.contains("is_set()"),
            "{panel}"
        );
    }

    // ── Panel cancel (39-37, G-39-9) ────────────────────────────────────────────────────

    #[test]
    fn the_panel_cancel_reads_its_flag_and_a_reporter_without_one_never_cancels() {
        assert!(!PanelCancel::none().is_set());
        let flag = Arc::new(AtomicBool::new(false));
        let cancel = PanelCancel::watching(flag.clone());
        assert!(!cancel.is_set());
        flag.store(true, Ordering::SeqCst);
        assert!(cancel.is_set());
        flag.store(false, Ordering::SeqCst);
        assert!(!cancel.is_set());
    }

    #[test]
    fn panel_cancel_code_maps_only_the_cancel_and_keeps_every_other_code() {
        assert_eq!(
            panel_cancel_code("SSH_DEPLOY_CANCELLED|superseded"),
            "CAMOUFLAGE_CANCELLED"
        );
        assert_eq!(
            panel_cancel_code("SSH_DEPLOY_CANCELLED|restored"),
            "CAMOUFLAGE_CANCELLED|restored"
        );
        for unchanged in [
            "CAMOUFLAGE_ROLLBACK_FAILED",
            "CAMOUFLAGE_BUSY",
            "CAMOUFLAGE_WEB_SERVER_FAILED|restored",
            "CAMOUFLAGE_CONNECTION_LOST",
        ] {
            assert_eq!(panel_cancel_code(unchanged), unchanged);
        }
    }

    #[test]
    fn the_cancel_flag_guard_clears_the_flag_when_taken_and_on_every_exit() {
        let flag = Arc::new(AtomicBool::new(true));
        {
            let _guard = CancelFlagGuard::take(flag.clone());
            assert!(
                !flag.load(Ordering::SeqCst),
                "a late click does not pre-cancel the run"
            );
            flag.store(true, Ordering::SeqCst);
        }
        assert!(
            !flag.load(Ordering::SeqCst),
            "the exit clears a cancel that came during the run"
        );
    }

    #[test]
    fn the_cancel_flag_belongs_to_the_run_that_holds_the_site_lock() {
        // R4-2: a second call that is refused as busy (or runs for another server) must not erase
        // a cancel meant for the run in progress. The flag is taken only after the lock is held,
        // and the command wrappers no longer touch it before or after the run.
        for signature in [
            "pub async fn camouflage_enable(",
            "pub async fn camouflage_replace_manual(",
        ] {
            let body = fn_body(signature);
            assert_in_order(
                &body,
                &[
                    "acquire_site_lock(",
                    "CancelFlagGuard::take(",
                    "connect_with_app(",
                ],
            );
        }
        let commands: String = include_str!("../../commands/ssh_commands.rs")
            .split_whitespace()
            .collect();
        assert!(
            !commands.contains("camouflage_cancel.store(false"),
            "a wrapper resets the flag"
        );
    }

    #[test]
    fn only_the_switch_on_and_the_replacement_build_a_cancellable_reporter() {
        for signature in [
            "pub async fn camouflage_enable(",
            "pub async fn camouflage_replace_manual(",
        ] {
            let body = fn_body(signature);
            assert!(body.contains("PanelProgress::with_cancel("), "{body}");
            assert!(body.contains("panel_cancel_code("), "{body}");
            assert!(!body.contains("PanelProgress::new("), "{body}");
        }
        for signature in [
            "pub async fn camouflage_disable(",
            "pub async fn camouflage_publish_custom(",
            "pub async fn camouflage_restore_builtin(",
            "pub async fn camouflage_retry_restore(",
        ] {
            let body = fn_body(signature);
            assert!(body.contains("PanelProgress::new("), "{signature}: {body}");
            assert!(!body.contains("with_cancel("), "{signature}: {body}");
        }
    }

    #[test]
    fn enable_order_checks_cancel_at_every_step_boundary() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        let checks: Vec<usize> = body
            .match_indices("check_not_cancelled(progress)?;")
            .map(|(i, _)| i)
            .collect();
        assert!(checks.len() >= 5, "a check per boundary: {body}");
        let at = |token: &str| {
            body.find(token)
                .unwrap_or_else(|| panic!("missing {token}"))
        };
        let between = |from: usize, to: usize| checks.iter().any(|c| from < *c && *c < to);
        // after the preflight and before the backup and the guard: nothing changed yet
        assert!(
            between(
                at("progress.step(STEP_PREFLIGHT, STATUS_DONE)"),
                at("build_site_backup(")
            ),
            "{body}"
        );
        // after the web-server step and before the backup: only nginx changed, which is removed
        assert!(
            between(at("build_nginx_ensure("), at("build_site_backup(")),
            "{body}"
        );
        // after the guard is armed, before the page upload
        assert!(
            between(at("build_guard_arm("), at("upload_site_files(")),
            "{body}"
        );
        // before the vpn.toml write
        assert!(
            between(at("build_site_swap("), at("build_guarded_vpn_toml_write(")),
            "{body}"
        );
        // before the restart
        assert!(
            between(at("build_guarded_vpn_toml_write("), at("restart_endpoint(")),
            "{body}"
        );
        // before the backup and the guard a cancel changes nothing and ends the run at once
        assert!(checks[0] < at("build_site_backup("), "{body}");
        // the checks after the guard is armed flow into the rollback like any failure
        assert!(
            body.contains("enable_failure_code(&code, restored)")
                && body.contains("rollback_enable("),
            "{body}"
        );
        // no check of its own may return out of the function after the guard is armed
        assert!(!body.contains("progress.cancelled()"), "{body}");
    }

    #[test]
    fn the_restart_is_the_point_of_no_return_for_a_cancel() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        let restart = body
            .find("progress.step(STEP_RESTART, STATUS_RUNNING)")
            .expect("the restart step");
        let last_check = body
            .rfind("check_not_cancelled(progress)")
            .expect("a cancel check");
        assert!(
            last_check < restart,
            "the last cancel boundary is before the restart: {body}"
        );
        assert!(
            !body[restart..].contains("check_not_cancelled("),
            "no cancel check follows the restart: {body}"
        );
    }

    #[test]
    fn a_cancel_before_the_guard_removes_the_web_server_this_run_installed() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        let start = body.find("if let Err(code) = prepared").expect("prepared");
        let section = &body[start..];
        let section = &section[..section.find("return Err(code);").expect("the return")];
        assert!(
            section.contains("installed_now && existing.is_none() && code != \"CAMOUFLAGE_BUSY\""),
            "{section}"
        );
        assert!(
            section.contains("build_site_files_removal(true)"),
            "{section}"
        );
        // Only a busy server skips the removal; no other code (the cancel code included) does.
        assert_eq!(
            section.matches("\"CAMOUFLAGE_").count(),
            section.matches("\"CAMOUFLAGE_BUSY\"").count(),
            "{section}"
        );
        assert!(!section.contains("SSH_DEPLOY_CANCELLED"), "{section}");
        // The cancel code is not the busy code, so the guard above lets it through.
        assert_ne!(
            check_not_cancelled(&AlwaysCancelled),
            Err("CAMOUFLAGE_BUSY".to_string())
        );
    }

    struct AlwaysCancelled;
    impl CamouflageProgress for AlwaysCancelled {
        fn step(&self, _key: &str, _status: &str) {}
        fn cancelled(&self) -> bool {
            true
        }
    }

    /// Lines of code (no comment lines) that call the nginx-removing script builder.
    fn removal_call_lines(src: &str) -> Vec<String> {
        src.lines()
            .map(str::trim)
            .filter(|line| {
                line.contains("build_site_files_removal(")
                    && !line.starts_with("//")
                    && !line.contains("fn build_site_files_removal(")
            })
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn every_nginx_removal_goes_through_the_purg_aware_script() {
        // G-39-11: the script reads both `Remv` and `Purg` lines of the simulated purge.
        assert!(
            build_site_files_removal(true).contains("grep -E '^(Remv|Purg) '"),
            "the owned script must read Purg lines"
        );
        let camouflage = source();
        let camouflage = camouflage
            .split(
                "
#[cfg(test)]
mod tests {",
            )
            .next()
            .expect("non-test part");
        let install = include_str!("server_install.rs").replace(
            "
", "
",
        );
        let install = install
            .split(
                "
#[cfg(test)]
mod tests {",
            )
            .next()
            .expect("non-test part");
        let calls = removal_call_lines(camouflage);
        // the four ways inside this module, each named by its function
        for (signature, call) in [
            (
                "pub(crate) async fn camouflage_enable_inner(",
                "build_site_files_removal(true)",
            ),
            (
                "pub(crate) async fn rollback_enable(",
                "build_site_files_removal(ctx.installed_now)",
            ),
            (
                "pub(crate) async fn camouflage_disable_inner(",
                "build_site_files_removal(nginx_ours)",
            ),
            (
                "pub(crate) async fn camouflage_retry_restore_inner(",
                "build_site_files_removal(nginx_marker_present(&marker_out))",
            ),
        ] {
            let body = fn_body(signature);
            assert!(
                body.contains(call) && body.contains("as_root("),
                "{signature} must run {call} as root"
            );
        }
        assert_eq!(
            calls.len(),
            4,
            "a removal path this test does not name: {calls:?}"
        );
        // the full-server uninstall fold
        let uninstall = removal_call_lines(install);
        assert_eq!(uninstall.len(), 1, "{uninstall:?}");
        assert!(
            uninstall[0].contains("build_site_files_removal(addons.nginx_pkg_ours)"),
            "{uninstall:?}"
        );
    }

    #[test]
    fn enable_order_never_logs_through_the_echoing_exec() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert!(!body.contains("exec_command("), "{body}");
        assert!(!body.contains("emit_log("), "{body}");
    }

    // ── Failure codes (D-17) ────────────────────────────────────────────────────────────

    #[test]
    fn rollback_failure_code_adds_the_restored_suffix_when_the_server_is_back() {
        assert_eq!(
            enable_failure_code("CAMOUFLAGE_SITE_CHECK_FAILED", true),
            "CAMOUFLAGE_SITE_CHECK_FAILED|restored"
        );
    }

    #[test]
    fn rollback_failure_code_is_rollback_failed_when_the_restore_is_not_confirmed() {
        assert_eq!(
            enable_failure_code("CAMOUFLAGE_SITE_CHECK_FAILED", false),
            "CAMOUFLAGE_ROLLBACK_FAILED"
        );
    }

    #[test]
    fn rollback_failure_code_keeps_only_the_first_segment_of_a_detailed_code() {
        assert_eq!(
            enable_failure_code("VPN_TOML_WRITE_FAILED|reverse_proxy|code=1", true),
            "VPN_TOML_WRITE_FAILED|restored"
        );
    }

    // ── Root shell wrapper ──────────────────────────────────────────────────────────────

    #[test]
    fn rollback_root_wrapper_runs_the_script_in_one_privileged_shell_with_a_fresh_delimiter() {
        let a = as_root("sudo ", "echo one\necho two\n");
        let b = as_root("sudo ", "echo one\necho two\n");
        assert!(a.starts_with("sudo bash <<'ROOT_EOF_"), "{a}");
        assert!(a.contains("echo one\necho two"), "{a}");
        let delim = a
            .lines()
            .next()
            .and_then(|line| line.split('\'').nth(1))
            .expect("delimiter")
            .to_string();
        assert_eq!(a.lines().last(), Some(delim.as_str()), "{a}");
        assert_ne!(a, b, "the delimiter is fresh for every call");
        assert!(as_root("", "true").starts_with("bash <<'ROOT_EOF_"));
    }

    #[test]
    fn rollback_stage_cleanup_removes_only_our_staging_folders() {
        let cmd = build_stage_cleanup("sudo ");
        assert!(cmd.contains("rm -rf /var/www/.tt-site-stage.*"), "{cmd}");
        assert!(!cmd.contains("/var/www/tt-site "), "{cmd}");
    }

    // ── Enable failure handling ─────────────────────────────────────────────────────────

    #[test]
    fn rollback_every_failure_after_the_guard_goes_through_the_rollback() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        let arm = body.find("build_guard_arm(").expect("guard arm");
        let tail = &body[arm..];
        let matched = tail
            .find("let status = match outcome")
            .expect("outcome match");
        assert!(
            !tail[..matched].contains("return Err("),
            "no early return may skip the rollback: {tail}"
        );
        assert!(tail.contains("rollback_enable("), "{tail}");
        assert!(tail.contains("enable_failure_code("), "{tail}");
    }

    #[test]
    fn rollback_a_lost_connection_leaves_the_server_to_the_guard() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        let arm = body.find("build_guard_arm(").expect("guard arm");
        let tail = &body[arm..];
        let lost = tail
            .find("\"CAMOUFLAGE_CONNECTION_LOST\"")
            .expect("connection lost is handled on its own");
        let rollback = tail.find("rollback_enable(").expect("rollback");
        assert!(
            lost < rollback,
            "the lost-connection arm comes first: {tail}"
        );
    }

    #[test]
    fn rollback_steps_disarm_then_restore_then_restart_then_clean_then_recheck_connect() {
        let body = fn_body("pub(crate) async fn rollback_enable(");
        assert_in_order(
            &body,
            &[
                "build_guard_disarm(",
                "guard_disarmed(",
                "run_restore(",
                "restart_endpoint(",
                // The connection that stands after the restart.
                "confirm_endpoint(app, handle, params)",
                "build_stage_cleanup(",
                "build_site_files_removal(",
                "build_verify_site_script(",
            ],
        );
        assert!(body.contains("check_connect_with_retry("), "{body}");
    }

    #[test]
    fn rollback_a_guard_that_is_still_armed_is_left_to_restore_the_server() {
        let body = fn_body("pub(crate) async fn rollback_enable(");
        let proof = body.find("guard_disarmed(").expect("proof");
        let restore = body.find("run_restore(").expect("restore");
        let between = &body[proof..restore];
        assert!(
            between.contains("return false"),
            "an unproven disarm returns before the restore: {between}"
        );
    }

    #[test]
    fn rollback_steps_remove_the_apps_files_only_for_a_site_that_did_not_exist_before() {
        let body = fn_body("pub(crate) async fn rollback_enable(");
        assert!(body.contains("ctx.site_existed"), "{body}");
        assert!(
            body.contains("ctx.installed_now"),
            "removal purges nginx only if this run installed it: {body}"
        );
        assert!(body.contains("build_stage_cleanup("), "{body}");
        let removal = body.find("build_site_files_removal(").expect("removal");
        let gate = body.find("ctx.site_existed").expect("gate");
        assert!(gate < removal, "{body}");
    }

    #[test]
    fn rollback_restore_runs_the_restore_text_inline_in_a_root_shell() {
        let body = fn_body("async fn run_restore(");
        assert!(body.contains("render_panel_restore_script("), "{body}");
        assert!(body.contains("as_root("), "{body}");
        assert!(!body.contains("emit_log("), "{body}");
    }

    #[test]
    fn rollback_steps_keep_every_exec_quiet() {
        let body = fn_body("pub(crate) async fn rollback_enable(");
        assert!(!body.contains("exec_command("), "{body}");
        assert!(!body.contains("emit_log("), "{body}");
    }

    // ── Reconnect (Pitfall 8) ───────────────────────────────────────────────────────────

    #[test]
    fn reconnect_makes_up_to_three_fresh_connections_within_thirty_seconds() {
        assert_eq!(RECONNECT_ATTEMPTS, 3);
        assert_eq!(RECONNECT_WINDOW_SECS, 30);
        let body = fn_body("pub(crate) async fn reconnect_after_restart(");
        assert!(body.contains("connect_with_app("), "{body}");
        assert!(body.contains("RECONNECT_ATTEMPTS"), "{body}");
        assert!(body.contains("RECONNECT_WINDOW_SECS"), "{body}");
        assert!(body.contains("CAMOUFLAGE_CONNECTION_LOST"), "{body}");
        assert!(!body.contains("exec_command("), "{body}");
    }

    #[test]
    fn reconnect_is_tried_when_the_poll_loses_the_session_and_a_second_loss_is_final() {
        let body = fn_body("async fn confirm_endpoint(");
        assert_in_order(
            &body,
            &[
                "connection_after_restart(",
                "EndpointPoll::Lost",
                "reconnect_after_restart(",
                "EndpointPoll::Lost => Err(\"CAMOUFLAGE_CONNECTION_LOST\"",
            ],
        );
    }

    #[test]
    fn reconnect_the_enable_pipeline_continues_on_the_new_session() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert!(
            body.contains("confirm_endpoint(app, handle, params)"),
            "{body}"
        );
        assert!(body.contains("reconnected"), "{body}");
        // The check after the restart and the rollback both use the latest session.
        assert!(body.matches("reconnected.as_ref()").count() >= 2, "{body}");
    }

    // ── Disable (D-21) ──────────────────────────────────────────────────────────────────

    #[test]
    fn disable_requires_the_apps_own_state_before_anything_changes() {
        let body = fn_body("pub(crate) async fn camouflage_disable_inner(");
        assert_in_order(
            &body,
            &[
                "CAMOUFLAGE_NOT_OURS",
                "build_site_backup(",
                "build_guard_arm(",
            ],
        );
    }

    #[test]
    fn disable_puts_the_pre_site_settings_back_before_the_endpoint_restarts() {
        let body = fn_body("pub(crate) async fn camouflage_disable_inner(");
        assert!(body.contains("restore_reverse_proxy_block("), "{body}");
        assert!(body.contains("remove_reverse_proxy_section("), "{body}");
        let restart = body.find("restart_endpoint(").expect("restart");
        for token in [
            "restore_reverse_proxy_block(",
            "remove_reverse_proxy_section(",
        ] {
            let at = body.find(token).expect(token);
            assert!(at < restart, "{token} must come before the restart: {body}");
        }
        assert!(body.contains("CAMOUFLAGE_FOREIGN_BACKUP"), "{body}");
        assert!(body.contains("foreign_saved"), "{body}");
    }

    #[test]
    fn disable_removes_the_page_only_after_connect_still_answers_407() {
        let body = fn_body("pub(crate) async fn camouflage_disable_inner(");
        assert_in_order(
            &body,
            &[
                "restart_endpoint(",
                "check_connect_with_retry(",
                "build_change_commit(",
                "build_guard_disarm(",
                "build_site_files_removal(",
            ],
        );
        assert!(body.contains("state.nginx_owned"), "{body}");
        assert!(body.contains("CAMOUFLAGE_VPN_CHECK_FAILED"), "{body}");
    }

    #[test]
    fn disable_commits_inside_the_outcome_block_and_disarms_best_effort_before_the_removal() {
        let body = fn_body("pub(crate) async fn camouflage_disable_inner(");
        let commit = body.find("build_change_commit(").expect("commit");
        let proof = body.find("change_committed(").expect("proof");
        let outcome_end = body
            .find("let verified = match outcome")
            .expect("outcome end");
        let disarm = body.find("build_guard_disarm(").expect("disarm");
        let removal = body.find("build_site_files_removal(").expect("removal");
        assert!(
            commit < proof && proof < outcome_end && outcome_end < disarm && disarm < removal,
            "the commit is proven inside the outcome block, the disarm follows it: {body}"
        );
        assert!(body[proof..outcome_end].contains("CAMOUFLAGE_WEB_SERVER_FAILED"));
        assert!(
            !body[disarm..removal].contains("return Err("),
            "a committed change is never failed by the disarm: {body}"
        );
    }

    #[test]
    fn disable_restores_the_server_when_a_step_fails() {
        let body = fn_body("pub(crate) async fn camouflage_disable_inner(");
        let arm = body.find("build_guard_arm(").expect("guard arm");
        let tail = &body[arm..];
        let removal = tail.find("build_site_files_removal(").expect("removal");
        let guarded = &tail[..removal];
        assert!(!guarded.contains("return Err("), "{guarded}");
        assert!(tail.contains("rollback_enable("), "{tail}");
        assert!(tail.contains("enable_failure_code("), "{tail}");
        assert!(tail.contains("\"CAMOUFLAGE_CONNECTION_LOST\""), "{tail}");
        assert!(
            tail.contains("confirm_endpoint(app, handle, params)"),
            "{tail}"
        );
    }

    #[test]
    fn disable_reports_the_ui_steps_and_never_logs() {
        let body = fn_body("pub(crate) async fn camouflage_disable_inner(");
        for step in [
            "STEP_RESTORE_SETTINGS",
            "STEP_RESTART",
            "STEP_VERIFY_VPN",
            "STEP_REMOVE_PAGE",
        ] {
            assert!(body.contains(step), "{step}: {body}");
        }
        assert!(!body.contains("exec_command("), "{body}");
        assert!(!body.contains("emit_log("), "{body}");
    }

    #[test]
    fn disable_decides_nginx_removal_from_the_marker_not_only_the_remembered_state() {
        let body = fn_body("pub(crate) async fn camouflage_disable_inner(");
        assert_in_order(
            &body,
            &[
                "build_nginx_marker_probe(",
                "nginx_removal_owned(",
                "build_site_files_removal(",
            ],
        );
        assert!(
            body.contains("nginx_removal_owned(state.nginx_owned, &marker_out)"),
            "{body}"
        );
    }

    #[test]
    fn enable_writes_nginx_ownership_from_the_marker_before_the_state_commit() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert_in_order(
            &body,
            &[
                "build_nginx_marker_probe(",
                "nginx_owned_after_enable(",
                "render_camouflage_state(",
                "build_change_commit(",
            ],
        );
        assert!(
            body.contains("nginx_owned_after_enable(nginx_was_ours, installed_now, &marker_out)"),
            "{body}"
        );
        assert!(
            !body.contains("nginx_was_ours || installed_now"),
            "the ownership is computed only through the helper: {body}"
        );
    }

    #[test]
    fn disable_runs_the_removal_in_a_root_shell() {
        let body = fn_body("pub(crate) async fn camouflage_disable_inner(");
        assert!(
            body.contains("as_root(sudo, &build_site_files_removal("),
            "{body}"
        );
    }

    // ── Status (D-25) ───────────────────────────────────────────────────────────────────

    #[test]
    fn status_reads_the_cheap_probe_quietly_and_derives_the_view_from_it() {
        let body = fn_body("pub async fn camouflage_get_status(");
        assert_in_order(
            &body,
            &[
                "build_camouflage_probe(",
                "parse_camouflage_probe(",
                "derive_camouflage_view(",
            ],
        );
        assert!(body.contains("exec_command_quiet("), "{body}");
        assert!(!body.contains("exec_command("), "{body}");
        assert!(!body.contains("emit_log("), "{body}");
    }

    #[test]
    fn status_asks_for_the_certificate_only_when_nothing_is_set_up() {
        let body = fn_body("pub async fn camouflage_get_status(");
        let cert = body.find("build_cert_real_probe(").expect("cert probe");
        let no_state = body.find("probe.state.is_none()").expect("state gate");
        let no_table = body.find("!probe.rp_present").expect("table gate");
        assert!(no_state < cert && no_table < cert, "{body}");
        assert!(body.contains("read_vpn_port("), "{body}");
        assert!(body.contains("classify_cert_probe("), "{body}");
        assert_eq!(
            body.matches("build_cert_real_probe(").count(),
            1,
            "one certificate probe at most: {body}"
        );
    }

    // ── Saved copy of a hand-made site (D-18) ───────────────────────────────────────────

    const FOREIGN_BLOCK: &str =
        "[reverse_proxy]\nserver_address = \"127.0.0.1:9000\"\npath_mask = \"/\"\n";

    #[test]
    fn replace_backup_writes_the_block_verbatim_with_owner_only_modes() {
        let cmd = build_foreign_backup_write("sudo ", FOREIGN_BLOCK);
        assert!(
            cmd.contains(
                "[reverse_proxy]\nserver_address = \"127.0.0.1:9000\"\npath_mask = \"/\"\n"
            ),
            "{cmd}"
        );
        assert!(
            cmd.contains("sudo chmod 0600 /opt/trusttunnel/camouflage/foreign-reverse-proxy.bak"),
            "{cmd}"
        );
        assert!(
            cmd.contains("sudo mkdir -p /opt/trusttunnel/camouflage"),
            "{cmd}"
        );
        assert!(
            cmd.contains("sudo chmod 0700 /opt/trusttunnel/camouflage"),
            "{cmd}"
        );
        assert!(cmd.trim_end().ends_with("echo FOREIGN_SAVED"), "{cmd}");
    }

    #[test]
    fn replace_backup_uses_an_atomic_write_with_a_quoted_fresh_heredoc_delimiter() {
        let a = build_foreign_backup_write("", FOREIGN_BLOCK);
        let b = build_foreign_backup_write("", FOREIGN_BLOCK);
        assert!(a.contains("<< 'FOREIGN_EOF_"), "{a}");
        assert!(
            a.contains("mktemp /opt/trusttunnel/camouflage/.foreign-reverse-proxy.bak."),
            "{a}"
        );
        assert!(
            a.contains("mv -f \"$TT_TMP\" /opt/trusttunnel/camouflage/foreign-reverse-proxy.bak"),
            "{a}"
        );
        assert_ne!(a, b, "the delimiter is fresh for every call");
    }

    #[test]
    fn replace_backup_result_counts_only_the_saved_token() {
        assert!(foreign_backup_saved("FOREIGN_SAVED\n"));
        assert!(foreign_backup_saved("noise\nFOREIGN_SAVED\n"));
        assert!(!foreign_backup_saved(""));
        assert!(!foreign_backup_saved("FOREIGN_SAVED_NOT\n"));
    }

    #[test]
    fn replace_backup_removal_touches_only_the_saved_copy() {
        let cmd = build_foreign_backup_removal("sudo ");
        assert_eq!(
            cmd,
            "sudo rm -f /opt/trusttunnel/camouflage/foreign-reverse-proxy.bak"
        );
    }

    #[test]
    fn replace_saves_the_block_before_it_runs_the_enable_pipeline_with_replace_on() {
        let body = fn_body("pub async fn camouflage_replace_manual(");
        assert_in_order(
            &body,
            &[
                "STEP_SAVE_MANUAL",
                "extract_reverse_proxy_block(",
                "build_foreign_backup_write(",
                "camouflage_enable_inner(",
            ],
        );
        assert!(
            body.contains("camouflage_enable_inner(app, &handle, &params, sudo, &progress, true)"),
            "{body}"
        );
    }

    #[test]
    fn replace_reports_save_manual_first_and_refuses_when_there_is_no_hand_made_site() {
        let body = fn_body("pub async fn camouflage_replace_manual(");
        let first = body.find("progress.step(").expect("a step is reported");
        assert!(
            body[first..].starts_with("progress.step(STEP_SAVE_MANUAL"),
            "{body}"
        );
        let refusal = body.find("CAMOUFLAGE_NO_MANUAL_SITE").expect("refusal");
        let write = body.find("build_foreign_backup_write(").expect("write");
        assert!(refusal < write, "{body}");
        assert!(body.contains("probe.state.is_none()"), "{body}");
    }

    #[test]
    fn replace_drops_the_saved_copy_again_when_the_pipeline_fails_early() {
        let body = fn_body("pub async fn camouflage_replace_manual(");
        assert!(body.contains("build_foreign_backup_removal("), "{body}");
        assert!(body.contains("CAMOUFLAGE_ROLLBACK_FAILED"), "{body}");
        assert!(!body.contains("exec_command("), "{body}");
        assert!(!body.contains("emit_log("), "{body}");
    }

    // ── Custom site (39-16): inspection ─────────────────────────────────────────────────

    fn temp_site_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("tt-site-inspect-{}-{tag}", std::process::id()))
    }

    fn page_of_exactly(size: usize) -> String {
        let head = "<!doctype html><html><body>";
        let tail = "</body></html>";
        format!("{head}{}{tail}", "x".repeat(size - head.len() - tail.len()))
    }

    #[test]
    fn inspect_a_single_page_reports_one_file_its_size_and_a_preview() {
        let path = temp_site_path("page.html");
        std::fs::write(&path, page_of_exactly(1024)).expect("write the fixture");
        let result = inspect_site_file(&path);
        let _ = std::fs::remove_file(&path);
        let inspection = result.expect("a valid page is accepted");
        assert_eq!(inspection.file_count, 1);
        assert_eq!(inspection.total_bytes, 1024);
        assert!(!inspection.preview_srcdoc.is_empty());
    }

    #[test]
    fn inspect_refuses_a_file_over_the_size_limit_by_its_metadata() {
        let path = temp_site_path("big.bin");
        let file = std::fs::File::create(&path).expect("create the fixture");
        file.set_len(10_485_761).expect("size the fixture");
        drop(file);
        let result = inspect_site_file(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(result.unwrap_err(), "SITE_TOO_BIG");
    }

    #[test]
    fn inspect_a_missing_file_is_unreadable_and_the_error_has_no_path() {
        let path = temp_site_path("no-such-private-name.html");
        let error = inspect_site_file(&path).unwrap_err();
        assert_eq!(error, "SITE_UNREADABLE");
        assert!(!error.contains("no-such-private-name"), "{error}");
        assert!(!error.contains("tt-site-inspect"), "{error}");
    }

    #[test]
    fn inspect_a_folder_is_unreadable() {
        let error = inspect_site_file(&std::env::temp_dir()).unwrap_err();
        assert_eq!(error, "SITE_UNREADABLE");
    }

    #[test]
    fn inspect_a_file_that_is_not_a_site_gets_the_content_rule_code() {
        let path = temp_site_path("notes.txt");
        std::fs::write(&path, "just some words").expect("write the fixture");
        let result = inspect_site_file(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(result.unwrap_err(), "SITE_FORBIDDEN_TYPE");
    }

    #[test]
    fn inspect_result_serialises_with_exactly_three_camel_case_keys() {
        let value = serde_json::to_value(SiteInspection {
            file_count: 2,
            total_bytes: 9,
            preview_srcdoc: "<p>".to_string(),
        })
        .expect("serialise");
        let object = value.as_object().expect("an object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["fileCount", "previewSrcdoc", "totalBytes"]);
    }

    #[test]
    fn inspect_reads_the_size_from_the_metadata_before_the_content() {
        let body = fn_body("fn read_site_file(");
        assert_in_order(
            &body,
            &[
                "metadata(",
                "meta.len() > limit",
                "File::open(",
                "read_to_end(",
            ],
        );
        assert!(body.contains("MAX_UPLOAD_BYTES"), "{body}");
        assert!(
            body.contains(".take("),
            "the read itself is bounded: {body}"
        );
    }

    #[test]
    fn inspect_and_publish_never_name_the_file_in_a_log() {
        for signature in [
            "fn read_site_file(",
            "pub(crate) fn inspect_site_file(",
            "pub async fn camouflage_publish_custom(",
        ] {
            let body = fn_body(signature);
            assert!(!body.contains("emit_log("), "{signature}: {body}");
            assert!(!body.contains("println!"), "{signature}: {body}");
            assert!(!body.contains("format!("), "{signature}: {body}");
        }
    }

    // ── Custom site (39-16): the way back ───────────────────────────────────────────────

    fn custom_conf() -> String {
        render_nginx_conf(&SiteConf::Custom, SITE_PORT_FIRST)
    }

    #[test]
    fn prev_restore_moves_the_previous_tree_back_writes_the_conf_and_tests_before_reload() {
        let script = build_site_prev_restore("sudo ", &custom_conf());
        assert_in_order(
            &script,
            &[
                "mv /var/www/tt-site.prev /var/www/tt-site",
                "mktemp /etc/nginx/conf.d",
                "nginx -t",
                "reload-or-restart nginx",
                "echo RESTORE_OK",
            ],
        );
    }

    #[test]
    fn prev_restore_writes_the_given_conf_atomically_with_a_fresh_delimiter() {
        let script = build_site_prev_restore("sudo ", &custom_conf());
        assert!(script.contains("NGINXCONF_EOF_"), "{script}");
        assert!(script.contains("listen 127.0.0.1:8080"), "{script}");
        assert_ne!(script, build_site_prev_restore("sudo ", &custom_conf()));
    }

    #[test]
    fn prev_restore_prints_ok_only_when_nothing_failed() {
        let script = build_site_prev_restore("sudo ", &custom_conf());
        let ok = script.find("echo RESTORE_OK").expect("ok token");
        let failed = script.find("echo RESTORE_FAILED").expect("failure token");
        // Line continuations in the builder drop the indentation of the next line.
        let guard = script
            .find("if [ -z \"$TT_FAIL\" ]; then\nsudo rm -f")
            .expect("final guard");
        assert!(guard < ok && ok < failed, "{script}");
    }

    #[test]
    fn prev_restore_copes_with_a_swap_that_already_put_the_tree_back() {
        let script = build_site_prev_restore("sudo ", &custom_conf());
        assert!(script.contains("test -d /var/www/tt-site.prev"), "{script}");
        assert!(
            script.contains("test -d /var/www/tt-site || TT_FAIL=1"),
            "the live folder must exist at the end: {script}"
        );
    }

    #[test]
    fn prev_restore_drops_the_kept_conf_copy_only_on_success() {
        let script = build_site_prev_restore("sudo ", &custom_conf());
        let copy = script
            .find("rm -f /opt/trusttunnel/camouflage/tt-camouflage.conf.prev")
            .expect("copy removal");
        let ok = script.find("echo RESTORE_OK").expect("ok token");
        let failed = script.find("echo RESTORE_FAILED").expect("failure token");
        assert!(copy < ok && ok < failed, "{script}");
    }

    #[test]
    fn prev_restore_never_touches_the_endpoint_or_its_settings() {
        let script = build_site_prev_restore("sudo ", &custom_conf());
        for forbidden in [
            "vpn.toml",
            "systemctl restart",
            "is-active",
            "trusttunnel.service",
        ] {
            assert!(!script.contains(forbidden), "{forbidden}: {script}");
        }
    }

    #[test]
    fn prev_restore_without_sudo_has_no_stray_prefix() {
        let script = build_site_prev_restore("", &custom_conf());
        assert!(!script.contains("sudo"), "{script}");
        assert!(script.contains("nginx -t"), "{script}");
    }

    #[test]
    fn prev_restore_outcome_counts_only_the_ok_token() {
        assert!(prev_restore_ok("RESTORE_OK\n"));
        assert!(prev_restore_ok("noise\n  RESTORE_OK  \n"));
        assert!(!prev_restore_ok("RESTORE_FAILED\n"));
        assert!(!prev_restore_ok(""));
        assert!(!prev_restore_ok("not RESTORE_OK at all"));
        assert!(!prev_restore_ok("RESTORE_OK\nRESTORE_FAILED\n"));
    }

    #[test]
    fn the_conf_for_a_stored_mode_is_the_one_that_mode_was_published_with() {
        let mut state = CamouflageState {
            mode: Mode::Custom,
            seed: 0x1234_5678_9abc_def0,
            nginx_owned: true,
            foreign_saved: false,
        };
        assert_eq!(conf_for_state(&state), SiteConf::Custom);
        state.mode = Mode::Builtin;
        assert_eq!(
            conf_for_state(&state),
            SiteConf::Builtin(render_site(state.seed).answers)
        );
    }

    #[test]
    fn publish_failed_code_gets_the_restored_suffix() {
        assert_eq!(
            enable_failure_code(PUBLISH_FAILED, true),
            "CAMOUFLAGE_PUBLISH_FAILED|restored"
        );
        assert_eq!(
            enable_failure_code(PUBLISH_FAILED, false),
            "CAMOUFLAGE_ROLLBACK_FAILED"
        );
    }

    // ── Custom site (39-16): the check of a user's own page ─────────────────────────────

    fn verify_out(tls: &str, site: &str, missing: &str, connect: &str) -> String {
        format!("TLS={tls}\nSITE_HTTP={site}\nSITE_404={missing}\nCONNECT={connect}\n")
    }

    #[test]
    fn custom_check_accepts_a_page_an_unknown_path_and_the_endpoint() {
        assert_eq!(
            classify_custom_verify(&verify_out("OK", "200", "404", "407"), 407),
            Ok(())
        );
    }

    #[test]
    fn custom_check_needs_a_404_for_an_unknown_path() {
        assert_eq!(
            classify_custom_verify(&verify_out("OK", "200", "200", "407"), 407),
            Err("CAMOUFLAGE_SITE_CHECK_FAILED")
        );
        assert_eq!(
            classify_custom_verify(&verify_out("OK", "200", "", "407"), 407),
            Err("CAMOUFLAGE_SITE_CHECK_FAILED")
        );
    }

    #[test]
    fn custom_check_keeps_the_certificate_and_the_endpoint_rules() {
        assert_eq!(
            classify_custom_verify(&verify_out("FAIL", "200", "404", "407"), 407),
            Err("CAMOUFLAGE_CERT_NOT_REAL")
        );
        assert_eq!(
            classify_custom_verify(&verify_out("OK", "502", "404", "407"), 407),
            Err("CAMOUFLAGE_SITE_CHECK_FAILED")
        );
        assert_eq!(
            classify_custom_verify(&verify_out("OK", "200", "404", "200"), 407),
            Err("CAMOUFLAGE_VPN_CHECK_FAILED")
        );
        assert!(classify_custom_verify("", 407).is_err());
    }

    // ── Custom site (39-16): order of the publish pipeline ──────────────────────────────

    #[test]
    fn publish_custom_reads_the_probe_then_rechecks_the_file_then_hands_over() {
        let body = fn_body("pub async fn camouflage_publish_custom(");
        assert_in_order(
            &body,
            &[
                "build_camouflage_probe(",
                "site_swap_target(",
                "validate_site_upload(",
                "swap_site_verified(",
            ],
        );
        assert!(body.contains("SiteConf::Custom"), "{body}");
        assert!(body.contains("Mode::Custom"), "{body}");
        assert!(body.contains("marker: None"), "{body}");
        assert!(
            body.contains("read_site_file("),
            "the file is read again: {body}"
        );
    }

    #[test]
    fn publish_custom_never_restarts_the_endpoint() {
        for signature in [
            "pub async fn camouflage_publish_custom(",
            "async fn swap_site_verified(",
        ] {
            let body = fn_body(signature);
            assert!(!body.contains("restart_endpoint("), "{signature}: {body}");
            assert!(
                !body.contains("write_vpn_toml_file("),
                "{signature}: {body}"
            );
            assert!(
                !body.contains("build_guarded_vpn_toml_write("),
                "{signature}: {body}"
            );
            assert!(!body.contains("exec_command("), "{signature}: {body}");
            assert!(!body.contains("emit_log("), "{signature}: {body}");
        }
    }

    #[test]
    fn swap_target_refuses_a_server_the_app_did_not_set_up_before_any_change() {
        let body = fn_body("async fn site_swap_target(");
        assert_in_order(
            &body,
            &[
                "CAMOUFLAGE_NOT_OURS",
                "CAMOUFLAGE_UNAVAILABLE",
                "read_vpn_port(",
                "build_site_preflight(",
                "CAMOUFLAGE_DISK_LOW",
            ],
        );
        for forbidden in [
            "build_site_swap(",
            "upload_site_files(",
            "build_site_stage(",
        ] {
            assert!(!body.contains(forbidden), "{forbidden}: {body}");
        }
    }

    #[test]
    fn swap_follows_the_verified_order() {
        let body = fn_body("async fn swap_site_verified(");
        assert_in_order(
            &body,
            &[
                "build_site_stage(",
                "upload_site_files(",
                "build_site_swap(",
                "build_verify_site_script(",
                "classify_custom_verify(",
                "render_camouflage_state(",
                "build_site_prev_cleanup(",
            ],
        );
    }

    #[test]
    fn swap_picks_the_check_by_the_marker() {
        let body = fn_body("async fn swap_site_verified(");
        assert!(
            body.contains("classify_verify(&verify_out, true, expected_connect)"),
            "{body}"
        );
        assert!(body.contains("job.marker.as_deref()"), "{body}");
    }

    #[test]
    fn swap_restores_the_previous_page_for_every_failure_after_it_started() {
        let body = fn_body("async fn swap_site_verified(");
        let started = body.find("swap_started = true").expect("flag set");
        let swap = body.find("build_site_swap(").expect("swap");
        assert!(
            started < swap,
            "the flag is set before the swap runs: {body}"
        );
        assert!(body.contains("Err(code) if !swap_started"), "{body}");
        assert_in_order(
            &body,
            &[
                "Err(code) if !swap_started",
                "build_site_prev_restore(",
                "enable_failure_code(PUBLISH_FAILED",
            ],
        );
        // The restored page keeps the port the endpoint forwards to.
        assert!(
            body.contains("render_nginx_conf(&conf_for_state(current), site_port)"),
            "{body}"
        );
        assert!(
            body.contains("render_nginx_conf(&job.conf, site_port)"),
            "{body}"
        );
    }

    #[test]
    fn swap_cleans_the_staging_folder_when_it_fails_before_anything_changed() {
        let body = fn_body("async fn swap_site_verified(");
        let early = body.find("Err(code) if !swap_started").expect("early arm");
        let cleanup = body[early..].find("build_stage_cleanup(").expect("cleanup");
        let late = body.find("build_site_prev_restore(").expect("restore");
        assert!(early + cleanup < late, "{body}");
    }

    #[test]
    fn swap_keeps_the_seed_and_ownership_of_the_current_state() {
        let body = fn_body("async fn swap_site_verified(");
        for token in [
            "current.seed",
            "current.nginx_owned",
            "current.foreign_saved",
            "job.mode",
        ] {
            assert!(body.contains(token), "{token}: {body}");
        }
    }

    #[test]
    fn swap_reports_the_four_steps_and_no_restart_step() {
        let body = fn_body("async fn swap_site_verified(");
        for step in [
            "STEP_PREPARE_PAGE",
            "STEP_CONNECT_SITE",
            "STEP_VERIFY_SITE",
            "STEP_VERIFY_VPN",
        ] {
            assert!(body.contains(step), "{step}: {body}");
        }
        assert!(!body.contains("STEP_RESTART"), "{body}");
    }

    // ── Custom site (39-16): back to the built-in page ──────────────────────────────────

    #[test]
    fn builtin_job_regenerates_the_identical_page_from_the_stored_seed() {
        let seed = 0x0123_4567_89ab_cdef_u64;
        let site = render_site(seed);
        let first = builtin_swap_job(seed);
        let second = builtin_swap_job(seed);
        assert!(!first.files.is_empty());
        assert_eq!(first.files, site.files);
        assert_eq!(first.files, second.files);
        assert_ne!(first.files, builtin_swap_job(seed ^ 1).files);
    }

    #[test]
    fn builtin_job_serves_the_builtin_config_with_the_variant_health_body() {
        let seed = 42_u64;
        let job = builtin_swap_job(seed);
        assert_eq!(job.conf, SiteConf::Builtin(render_site(seed).answers));
        assert_eq!(job.mode, Mode::Builtin);
    }

    #[test]
    fn builtin_job_checks_for_the_variant_marker() {
        let seed = 7_u64;
        let job = builtin_swap_job(seed);
        assert_eq!(job.marker, Some(render_site(seed).marker));
        let marker = job.marker.expect("a marker");
        assert!(is_site_marker(&marker), "{marker}");
    }

    #[test]
    fn builtin_job_source_pairs_the_page_the_config_the_marker_and_the_mode() {
        let body = fn_body("pub(crate) fn builtin_swap_job(");
        for token in [
            "render_site(seed)",
            "SiteConf::Builtin(site.answers)",
            "marker: Some(site.marker)",
            "Mode::Builtin",
        ] {
            assert!(body.contains(token), "{token}: {body}");
        }
    }

    #[test]
    fn restore_builtin_refuses_a_server_without_the_apps_state_before_any_change() {
        let body = fn_body("pub async fn camouflage_restore_builtin(");
        assert_in_order(
            &body,
            &[
                "build_camouflage_probe(",
                "site_swap_target(",
                "builtin_swap_job(current.seed)",
                "swap_site_verified(",
            ],
        );
        for forbidden in [
            "build_site_stage(",
            "upload_site_files(",
            "build_site_swap(",
        ] {
            assert!(!body.contains(forbidden), "{forbidden}: {body}");
        }
    }

    #[test]
    fn restore_builtin_never_restarts_the_endpoint_or_logs() {
        let body = fn_body("pub async fn camouflage_restore_builtin(");
        for forbidden in [
            "restart_endpoint(",
            "write_vpn_toml_file(",
            "build_guarded_vpn_toml_write(",
            "exec_command(",
            "emit_log(",
            "format!(",
        ] {
            assert!(!body.contains(forbidden), "{forbidden}: {body}");
        }
    }

    #[test]
    fn restore_builtin_shares_the_verified_swap_with_the_publish() {
        let publish = fn_body("pub async fn camouflage_publish_custom(");
        let restore = fn_body("pub async fn camouflage_restore_builtin(");
        assert!(publish.contains("swap_site_verified("), "{publish}");
        assert!(restore.contains("swap_site_verified("), "{restore}");
        let engine = fn_body("async fn swap_site_verified(");
        assert!(
            engine.contains("Mode::Builtin => \"on_builtin\""),
            "{engine}"
        );
        assert!(engine.contains("Mode::Custom => \"on_custom\""), "{engine}");
    }

    // ---- harness_* : the generated scripts run in a contained bash (plan 39-34) --------

    use crate::ssh::server::script_harness::{HarnessRun, ScriptHarness};

    const VPN_LIVE: &str = crate::ssh::ENDPOINT_CONFIG;
    const GUARD_TIMER: &str = "tt-camouflage-guard.timer";
    const RESTART_CALL: &str = "systemctl --no-block restart trusttunnel";

    fn call_index(run: &HarnessRun, prefix: &str) -> usize {
        run.calls
            .iter()
            .position(|c| c.starts_with(prefix))
            .unwrap_or_else(|| panic!("no call {prefix}: {run:?}"))
    }

    #[test]
    fn harness_restore_without_a_copy_is_noop_and_changes_nothing() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, "live = 1\n");
        let run = h.run(&render_restore_script());
        assert_eq!(run.status, 0, "{run:?}");
        assert!(run.printed("RESTORE_NOOP"), "{run:?}");
        assert!(!run.printed("RESTORE_OK"), "{run:?}");
        assert!(!restore_confirmed(&run.stdout), "{run:?}");
        assert_eq!(h.read(VPN_LIVE), "live = 1\n");
        assert!(!run.called(RESTART_CALL), "{run:?}");
    }

    #[test]
    fn harness_restore_twice_second_run_is_ok_and_restarts_nothing() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, "with the site\n");
        h.write(CAMOUFLAGE_VPN_BACKUP, "original\n");
        let first = h.run(&render_restore_script());
        assert!(first.printed("RESTORE_OK"), "{first:?}");
        assert!(restore_confirmed(&first.stdout), "{first:?}");
        assert_eq!(h.read(VPN_LIVE), "original\n");
        assert!(!h.exists(CAMOUFLAGE_VPN_BACKUP));
        assert!(h.exists(CAMOUFLAGE_RESTORED_MARK));
        assert!(first.called(RESTART_CALL), "{first:?}");
        assert!(first.called("flock"), "{first:?}");
        let second = h.run(&render_restore_script());
        assert!(second.printed("RESTORE_OK"), "{second:?}");
        assert!(!second.printed("RESTORE_NOOP"), "{second:?}");
        assert!(!second.called(RESTART_CALL), "{second:?}");
        assert!(second.called("flock"), "{second:?}");
        assert_eq!(h.read(VPN_LIVE), "original\n");
    }

    #[test]
    fn harness_the_panel_restores_without_a_restart_of_its_own() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, "with the site\n");
        h.write(CAMOUFLAGE_VPN_BACKUP, "original\n");
        let run = h.run(&render_panel_restore_script());
        assert!(restore_confirmed(&run.stdout), "{run:?}");
        assert_eq!(h.read(VPN_LIVE), "original\n");
        assert!(!run.calls.iter().any(|c| c.contains("restart")), "{run:?}");
    }

    #[test]
    fn harness_restore_runs_unlocked_when_the_server_has_no_flock() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.disable_stub("flock");
        h.write(VPN_LIVE, "with the site\n");
        h.write(CAMOUFLAGE_VPN_BACKUP, "original\n");
        let run = h.run(&render_restore_script());
        assert!(run.printed("RESTORE_OK"), "{run:?}");
        assert_eq!(h.read(VPN_LIVE), "original\n");
        assert!(!run.called("flock"), "{run:?}");
    }

    #[test]
    fn harness_restore_with_done_marker_only_clears_the_stale_copy() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, "newer edit\n");
        h.write(CAMOUFLAGE_VPN_BACKUP, "stale original\n");
        h.write(CAMOUFLAGE_CHANGE_RECORD, "site_existed=0\n");
        h.write(CAMOUFLAGE_CHANGE_DONE, "");
        let run = h.run(&render_restore_script());
        assert!(run.printed("RESTORE_OK"), "{run:?}");
        assert_eq!(h.read(VPN_LIVE), "newer edit\n");
        for gone in [
            CAMOUFLAGE_VPN_BACKUP,
            CAMOUFLAGE_CHANGE_RECORD,
            CAMOUFLAGE_CHANGE_DONE,
        ] {
            assert!(!h.exists(gone), "{gone}");
        }
        assert!(!run.called(RESTART_CALL), "{run:?}");
    }

    #[test]
    fn harness_restore_takes_the_lock_before_it_reads_anything() {
        let script = render_restore_script();
        assert_in_order(
            &script,
            &[
                "flock",
                "if [ -f /opt/trusttunnel/camouflage/change.done ]; then",
                "if [ ! -f /opt/trusttunnel/camouflage/vpn.toml.pre-site ]; then",
            ],
        );
        assert!(script.contains(CAMOUFLAGE_LOCK), "{script}");
    }

    #[test]
    fn harness_backup_clears_an_old_restored_mark() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, "live = 1\n");
        h.write(CAMOUFLAGE_RESTORED_MARK, "");
        let run = h.run(&build_site_backup(""));
        assert!(run.printed("BACKUP_OK"), "{run:?}");
        assert!(!h.exists(CAMOUFLAGE_RESTORED_MARK), "{run:?}");
    }

    #[test]
    fn harness_guarded_write_writes_while_the_guard_is_armed() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, "old\n");
        h.write(CAMOUFLAGE_VPN_BACKUP, "old\n");
        h.set_unit(GUARD_TIMER, true, false);
        let run = h.run(&build_guarded_vpn_toml_write("", "[listen]\nnew = 1\n"));
        assert!(run.printed("VPN_TOML_WRITTEN"), "{run:?}");
        assert!(!run.printed("WRITE_REFUSED"), "{run:?}");
        assert_eq!(guarded_write_outcome(&run.stdout), Ok(()));
        assert_eq!(h.read(VPN_LIVE), "[listen]\nnew = 1\n");
        assert!(
            call_index(&run, "flock") < call_index(&run, "mktemp"),
            "the lock comes before the write: {run:?}"
        );
    }

    #[test]
    fn harness_guarded_write_refuses_after_the_guard_fired() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        // The saved copy is gone (the restore ran and removed it), the timer still reads active.
        h.write(VPN_LIVE, "restored original\n");
        h.set_unit(GUARD_TIMER, true, false);
        let run = h.run(&build_guarded_vpn_toml_write("", "[listen]\nnew = 1\n"));
        assert!(run.printed("WRITE_REFUSED"), "{run:?}");
        assert!(!run.printed("VPN_TOML_WRITTEN"), "{run:?}");
        assert_eq!(
            guarded_write_outcome(&run.stdout),
            Err("CAMOUFLAGE_GUARD_FAILED")
        );
        assert_eq!(h.read(VPN_LIVE), "restored original\n");
        // The copy is still there but the timer is gone (it fired, or it was disarmed).
        h.write(CAMOUFLAGE_VPN_BACKUP, "restored original\n");
        h.set_unit(GUARD_TIMER, false, false);
        let run = h.run(&build_guarded_vpn_toml_write("", "[listen]\nnew = 1\n"));
        assert!(run.printed("WRITE_REFUSED"), "{run:?}");
        assert_eq!(h.read(VPN_LIVE), "restored original\n");
    }

    #[test]
    fn harness_guarded_write_refuses_without_flock() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.disable_stub("flock");
        h.write(VPN_LIVE, "old\n");
        h.write(CAMOUFLAGE_VPN_BACKUP, "old\n");
        h.set_unit(GUARD_TIMER, true, false);
        let run = h.run(&build_guarded_vpn_toml_write("", "[listen]\nnew = 1\n"));
        assert!(run.printed("WRITE_REFUSED"), "{run:?}");
        assert_eq!(h.read(VPN_LIVE), "old\n");
    }

    #[test]
    fn harness_guarded_write_failure_is_not_a_refusal() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, "old\n");
        h.write(CAMOUFLAGE_VPN_BACKUP, "old\n");
        h.set_unit(GUARD_TIMER, true, false);
        h.fail("mv", "vpn.toml");
        let run = h.run(&build_guarded_vpn_toml_write("", "[listen]\nnew = 1\n"));
        assert!(!run.printed("VPN_TOML_WRITTEN"), "{run:?}");
        assert!(!run.printed("WRITE_REFUSED"), "{run:?}");
        assert_eq!(
            guarded_write_outcome(&run.stdout),
            Err("VPN_TOML_WRITE_FAILED|reverse_proxy")
        );
        assert_eq!(h.read(VPN_LIVE), "old\n");
    }

    const BACKUP_TMP: &str = "/opt/trusttunnel/camouflage/vpn.toml.pre-site.tmp";

    #[test]
    fn harness_backup_publishes_only_a_proven_copy() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, "live = 1\n");
        let run = h.run(&build_site_backup(""));
        assert!(run.printed("BACKUP_OK"), "{run:?}");
        assert_eq!(h.read(CAMOUFLAGE_VPN_BACKUP), "live = 1\n");
        assert!(!h.exists(BACKUP_TMP), "no temporary file is left: {run:?}");
        // A copy that cannot be proven equal is never published.
        let h = ScriptHarness::new().expect("harness");
        h.write(VPN_LIVE, "live = 1\n");
        h.fail("cmp", "");
        let run = h.run(&build_site_backup(""));
        assert_ne!(run.status, 0, "{run:?}");
        assert!(!run.printed("BACKUP_OK"), "{run:?}");
        assert!(!h.exists(CAMOUFLAGE_VPN_BACKUP), "{run:?}");
        assert!(!h.exists(BACKUP_TMP), "{run:?}");
    }

    #[test]
    fn harness_backup_that_cannot_copy_publishes_nothing() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, "live = 1\n");
        h.fail("cp", "pre-site");
        let run = h.run(&build_site_backup(""));
        assert_ne!(run.status, 0, "{run:?}");
        assert!(!run.printed("BACKUP_OK"), "{run:?}");
        assert!(!h.exists(CAMOUFLAGE_VPN_BACKUP), "{run:?}");
        assert!(!h.exists(BACKUP_TMP), "{run:?}");
    }

    #[test]
    fn harness_change_commit_writes_state_then_done_marker() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.mkdir(CAMOUFLAGE_DIR);
        let state = render_camouflage_state(Mode::Builtin, 7, true, false);
        let run = h.run(&build_change_commit("", Some(&state)));
        assert!(run.printed("CHANGE_COMMITTED"), "{run:?}");
        assert!(change_committed(&run.stdout));
        assert_eq!(h.read(CAMOUFLAGE_STATE_PATH).trim_end(), state.trim_end());
        assert!(h.exists(CAMOUFLAGE_CHANGE_DONE), "{run:?}");
        // The marker is the last thing written: a state that did not land leaves no marker.
        let h = ScriptHarness::new().expect("harness");
        h.mkdir(CAMOUFLAGE_DIR);
        h.fail("mktemp", "");
        let run = h.run(&build_change_commit("", Some(&state)));
        assert!(!run.printed("CHANGE_COMMITTED"), "{run:?}");
        assert!(!change_committed(&run.stdout));
        assert!(!h.exists(CAMOUFLAGE_CHANGE_DONE), "{run:?}");
        assert!(!h.exists(CAMOUFLAGE_STATE_PATH), "{run:?}");
    }

    #[test]
    fn harness_change_commit_without_a_state_only_writes_the_marker() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.mkdir(CAMOUFLAGE_DIR);
        h.write(CAMOUFLAGE_STATE_PATH, "kept\n");
        let run = h.run(&build_change_commit("", None));
        assert!(run.printed("CHANGE_COMMITTED"), "{run:?}");
        assert!(h.exists(CAMOUFLAGE_CHANGE_DONE));
        assert_eq!(h.read(CAMOUFLAGE_STATE_PATH), "kept\n");
    }

    #[test]
    fn harness_restore_after_a_commit_only_clears_the_stale_copy() {
        // The committed change is never rolled back, not even by a guard that still fires.
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(VPN_LIVE, "with the site\n");
        h.write(CAMOUFLAGE_VPN_BACKUP, "original\n");
        h.write(CAMOUFLAGE_CHANGE_RECORD, "site_existed=0\n");
        let commit = h.run(&build_change_commit(
            "",
            Some(&render_camouflage_state(Mode::Builtin, 1, false, false)),
        ));
        assert!(commit.printed("CHANGE_COMMITTED"), "{commit:?}");
        let run = h.run(&render_restore_script());
        assert!(run.printed("RESTORE_OK"), "{run:?}");
        assert_eq!(h.read(VPN_LIVE), "with the site\n");
        assert!(!h.exists(CAMOUFLAGE_VPN_BACKUP) && !h.exists(CAMOUFLAGE_CHANGE_DONE));
        assert!(!run.called(RESTART_CALL), "{run:?}");
    }

    #[test]
    fn enable_commits_before_the_disarm_and_never_rolls_back_a_committed_change() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert_in_order(
            &body,
            &[
                "classify_verify(&verify_out, true, probe.connect_code)",
                "build_change_commit(",
                "enable_failure_code(&code, restored)",
                "build_guard_disarm(",
                "build_site_prev_cleanup(",
                "build_change_finish(",
            ],
        );
        let after = &body[body.find("enable_failure_code(&code, restored)").unwrap()..];
        assert!(!after.contains("rollback_enable("), "{after}");
        assert!(
            after.contains("let _ = "),
            "post-commit steps are best effort: {after}"
        );
    }

    #[test]
    fn disable_commits_after_the_connect_check_and_before_the_disarm() {
        let body = fn_body("pub(crate) async fn camouflage_disable_inner(");
        assert_in_order(
            &body,
            &[
                "check_connect_with_retry(",
                "build_change_commit(sudo, None)",
                "rollback_enable(",
                "build_guard_disarm(",
                "build_change_finish(",
                "build_site_files_removal(",
            ],
        );
    }

    #[test]
    fn a_failed_backup_step_clears_what_it_may_have_left() {
        let enable = fn_body("pub(crate) async fn camouflage_enable_inner(");
        let failed = &enable[enable
            .find("if let Err(code) = prepared")
            .expect("prepared")..];
        let failed = &failed[..failed.find("return Err(code);").expect("return")];
        assert!(failed.contains("build_stale_change_clear("), "{failed}");
        assert!(failed.contains("CAMOUFLAGE_BUSY"), "{failed}");
        let disable = fn_body("pub(crate) async fn camouflage_disable_inner(");
        let backup = &disable[disable.find("build_site_backup(").expect("backup")..];
        let backup = &backup[..backup.find("let mut current_step").expect("end")];
        assert!(backup.contains("build_stale_change_clear("), "{backup}");
        assert_in_order(
            backup,
            &[
                "CAMOUFLAGE_BUSY",
                "build_stale_change_clear(",
                "CAMOUFLAGE_WEB_SERVER_FAILED",
            ],
        );
    }

    #[test]
    fn every_connect_check_goes_through_the_retry_helper() {
        for signature in [
            "pub(crate) async fn camouflage_disable_inner(",
            "pub(crate) async fn rollback_enable(",
            "pub(crate) async fn camouflage_retry_restore_inner(",
        ] {
            let body = fn_body(signature);
            assert!(
                body.contains("check_connect_with_retry("),
                "{signature}: {body}"
            );
            assert!(
                !body.contains("connect_answers("),
                "no single check remains: {signature}: {body}"
            );
        }
        let helper = fn_body("async fn check_connect_with_retry(");
        assert!(helper.contains("VERIFY_ATTEMPTS"), "{helper}");
        assert!(helper.contains("connect_answers("), "{helper}");
        assert!(helper.contains("Duration::from_secs(3)"), "{helper}");
    }

    // ---- plan 39-34 task 3: usable nginx, guarded purge, checked swap moves ----------------

    fn nginx_with_include(h: &ScriptHarness) {
        h.enable_stub("nginx");
        h.set_nginx_dump(&h.rebase(
            "# configuration file /etc/nginx/nginx.conf:\nhttp {\n    include /etc/nginx/conf.d/*.conf;\n}\n",
        ));
        h.set_unit_file("nginx");
    }

    #[test]
    fn harness_nginx_usable_probe_accepts_a_working_nginx_with_the_conf_d_include() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        nginx_with_include(&h);
        let run = h.run(&build_nginx_usable_probe(""));
        assert!(run.printed("NGINX_USABLE"), "{run:?}");
        assert!(nginx_usable(&run.stdout));
        assert!(run.called("nginx -t") && run.called("nginx -T"), "{run:?}");
    }

    #[test]
    fn harness_nginx_usable_probe_refuses_an_nginx_that_does_not_include_conf_d() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        nginx_with_include(&h);
        h.set_nginx_dump("http {\n    include /etc/nginx/sites-enabled/*;\n}\n");
        let run = h.run(&build_nginx_usable_probe(""));
        assert!(run.printed("NGINX_UNUSABLE"), "{run:?}");
        assert!(!nginx_usable(&run.stdout));
    }

    #[test]
    fn harness_nginx_usable_probe_refuses_without_a_unit_or_with_a_failing_test() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.enable_stub("nginx");
        h.set_nginx_dump(&h.rebase("include /etc/nginx/conf.d/*.conf;\n"));
        let run = h.run(&build_nginx_usable_probe(""));
        assert!(run.printed("NGINX_UNUSABLE"), "no unit file: {run:?}");
        let h = ScriptHarness::new().expect("harness");
        nginx_with_include(&h);
        h.fail("nginx", "-t");
        let run = h.run(&build_nginx_usable_probe(""));
        assert!(run.printed("NGINX_UNUSABLE"), "failing nginx -t: {run:?}");
    }

    #[test]
    fn harness_nginx_usable_probe_refuses_when_there_is_no_nginx() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.set_unit_file("nginx");
        let run = h.run(&build_nginx_usable_probe(""));
        assert!(run.printed("NGINX_UNUSABLE"), "{run:?}");
        assert!(!nginx_usable(&run.stdout));
        assert!(!nginx_usable(""));
    }

    fn ours_nginx(h: &ScriptHarness) {
        h.write(NGINX_MARKER_PATH, "nginx-light\n");
        h.set_unit("nginx", true, true);
    }

    #[test]
    fn harness_removal_ours_keeps_nginx_when_other_packages_would_go() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        ours_nginx(&h);
        h.set_apt_removals(&["nginx-light", "nginx-common", "python3-certbot-nginx"]);
        let run = h.run(&build_site_files_removal(true));
        assert!(run.printed("NGINX_KEPT"), "{run:?}");
        assert!(!run.called("apt-get purge -y"), "{run:?}");
        assert!(h.exists(NGINX_MARKER_PATH), "{run:?}");
        assert!(h.unit_active("nginx") && h.unit_enabled("nginx"), "{run:?}");
        assert!(!h.exists(CAMOUFLAGE_DIR), "the app's own files still go");
    }

    #[test]
    fn harness_removal_ours_kept_branch_reloads_nginx_so_the_removed_site_stops_listening() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        nginx_with_include(&h);
        ours_nginx(&h);
        h.set_apt_removals(&["nginx-light", "nginx-common", "python3-certbot-nginx"]);
        let run = h.run(&build_site_files_removal(true));
        assert!(run.printed("NGINX_KEPT"), "{run:?}");
        assert!(run.called("nginx -t"), "{run:?}");
        assert!(run.called("systemctl reload nginx"), "{run:?}");
        assert!(h.unit_active("nginx") && h.unit_enabled("nginx"), "{run:?}");
        // The reload must come after the conf is gone and before the token is printed.
        let script = build_site_files_removal(true);
        let kept = script.rfind("echo NGINX_KEPT").expect("kept token");
        let reload = script[..kept]
            .rfind("systemctl reload nginx")
            .expect("reload");
        assert!(script[..reload].contains("rm -f /etc/nginx/conf.d/tt-camouflage.conf"));
    }

    #[test]
    fn harness_removal_ours_keeps_nginx_for_a_module_the_admin_installed() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        ours_nginx(&h);
        h.set_apt_removals(&["nginx-light", "nginx-common", "libnginx-mod-http-echo"]);
        // The module is not listed as automatically installed: somebody chose it.
        let run = h.run(&build_site_files_removal(true));
        assert!(run.printed("NGINX_KEPT"), "{run:?}");
        assert!(!run.called("apt-get purge -y"), "{run:?}");
        assert!(h.exists(NGINX_MARKER_PATH));
    }

    #[test]
    fn harness_removal_ours_purges_when_only_our_packages_go() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        ours_nginx(&h);
        h.set_apt_removals(&[
            "nginx-light",
            "nginx-common:amd64",
            "libnginx-mod-http-echo",
        ]);
        h.set_apt_auto(&["libnginx-mod-http-echo"]);
        let run = h.run(&build_site_files_removal(true));
        assert!(
            run.called("apt-get purge -y nginx-light nginx-common"),
            "{run:?}"
        );
        assert!(!run.printed("NGINX_KEPT"), "{run:?}");
        assert!(!h.exists(NGINX_MARKER_PATH), "{run:?}");
        assert!(
            !h.unit_active("nginx") && !h.unit_enabled("nginx"),
            "{run:?}"
        );
        assert!(call_index(&run, "apt-get -s purge") < call_index(&run, "apt-get purge -y"));
    }

    /// Run the real marker probe on the harness server.
    fn marker_out(h: &ScriptHarness) -> String {
        let run = h.run(&build_nginx_marker_probe(""));
        assert_eq!(run.status, 0, "{run:?}");
        run.stdout
    }

    /// Read the camouflage state back through the real probe script and parser.
    fn probed_state(h: &ScriptHarness) -> Option<CamouflageState> {
        let run = h.run(&build_camouflage_probe(""));
        assert_eq!(run.status, 0, "{run:?}");
        parse_camouflage_probe(&run.stdout).state
    }

    /// G-39-23 (UAT 2026-11-12): the site was switched on again over an nginx that an earlier
    /// removal had kept (NGINX_KEPT), so the state said `nginx_owned=0` while the marker still
    /// proved the app installed the package. The whole sequence runs on the harness: the enable
    /// decision from the real marker probe, the state it renders written and read back through
    /// the real probe, then the disable decision and the removal it builds.
    #[test]
    fn harness_enable_over_marked_nginx_without_state_then_disable_purges() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        ours_nginx(&h);
        h.set_apt_removals(&["nginx-light", "nginx-common"]);
        assert!(probed_state(&h).is_none(), "no camouflage state yet");

        // enable: nginx was already there (installed_now=false) and there was no state
        let owned = nginx_owned_after_enable(false, false, &marker_out(&h));
        assert!(owned, "the marker proves the app installed nginx");
        h.write(
            CAMOUFLAGE_STATE_PATH,
            &render_camouflage_state(Mode::Builtin, 7, owned, false),
        );
        let state = probed_state(&h).expect("the state reads back");
        assert!(state.nginx_owned, "the state tells the truth: {state:?}");

        // disable: the state and a fresh marker probe decide
        let nginx_ours = nginx_removal_owned(state.nginx_owned, &marker_out(&h));
        assert!(nginx_ours);
        let run = h.run(&build_site_files_removal(nginx_ours));
        assert!(run.called("apt-get purge -y"), "{run:?}");
        assert!(!run.printed("NGINX_KEPT"), "{run:?}");
        assert!(!h.exists(NGINX_MARKER_PATH), "{run:?}");
    }

    #[test]
    fn harness_disable_over_marked_nginx_with_state_zero_purges() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        ours_nginx(&h);
        h.set_apt_removals(&["nginx-light", "nginx-common"]);
        h.write(
            CAMOUFLAGE_STATE_PATH,
            &render_camouflage_state(Mode::Builtin, 7, false, false),
        );
        let state = probed_state(&h).expect("the state reads back");
        assert!(!state.nginx_owned);
        let nginx_ours = nginx_removal_owned(state.nginx_owned, &marker_out(&h));
        assert!(nginx_ours, "the marker outranks a state that says 0");
        let run = h.run(&build_site_files_removal(nginx_ours));
        assert!(run.called("apt-get purge -y"), "{run:?}");
        assert!(!h.exists(NGINX_MARKER_PATH), "{run:?}");
    }

    #[test]
    fn harness_disable_keeps_hand_installed_nginx_without_marker() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.set_unit("nginx", true, true);
        h.set_apt_removals(&["nginx-light", "nginx-common"]);
        assert!(!h.exists(NGINX_MARKER_PATH));
        let enable_owned = nginx_owned_after_enable(false, false, &marker_out(&h));
        assert!(!enable_owned, "no marker, nothing installed now");
        let nginx_ours = nginx_removal_owned(enable_owned, &marker_out(&h));
        assert!(!nginx_ours);
        let run = h.run(&build_site_files_removal(nginx_ours));
        assert!(!run.called("apt-get purge -y"), "{run:?}");
        assert!(h.unit_active("nginx"), "{run:?}");
    }

    /// UAT 2026-11-12, Ubuntu 24.04: `nginx-light` pulls in `nginx` as an automatic dependency,
    /// and a purge simulation lists all four packages as `Purg` lines. The app installed them,
    /// so the switch-off purges them.
    #[test]
    fn harness_removal_ours_purges_the_ubuntu_noble_nginx_light_set() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        ours_nginx(&h);
        h.set_apt_removals(&[
            "nginx-light",
            "libnginx-mod-http-echo",
            "nginx",
            "nginx-common",
        ]);
        h.set_apt_auto(&["libnginx-mod-http-echo", "nginx", "nginx-common"]);
        let run = h.run(&build_site_files_removal(true));
        assert!(
            run.called("apt-get purge -y nginx-light nginx-common"),
            "{run:?}"
        );
        assert!(!run.printed("NGINX_KEPT"), "{run:?}");
        assert!(!h.exists(NGINX_MARKER_PATH), "{run:?}");
    }

    #[test]
    fn harness_removal_ours_keeps_an_nginx_the_user_installed_by_hand() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        ours_nginx(&h);
        h.set_apt_removals(&["nginx-light", "nginx", "nginx-common"]);
        h.set_apt_auto(&["nginx-common"]);
        let run = h.run(&build_site_files_removal(true));
        assert!(run.printed("NGINX_KEPT"), "{run:?}");
        assert!(!run.called("apt-get purge -y"), "{run:?}");
        assert!(h.exists(NGINX_MARKER_PATH), "{run:?}");
    }

    #[test]
    fn harness_removal_ours_keeps_everything_when_apt_has_nothing_to_remove_or_is_missing() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        ours_nginx(&h);
        h.set_apt_removals(&[]);
        let run = h.run(&build_site_files_removal(true));
        assert!(run.printed("NGINX_KEPT"), "no Purg line: {run:?}");
        assert!(!run.called("apt-get purge -y"), "{run:?}");
        let h = ScriptHarness::new().expect("harness");
        ours_nginx(&h);
        h.disable_stub("apt-get");
        let run = h.run(&build_site_files_removal(true));
        assert!(run.printed("NGINX_KEPT"), "no apt-get: {run:?}");
        assert!(h.exists(NGINX_MARKER_PATH));
        assert!(h.unit_active("nginx"));
    }

    #[test]
    fn removal_ours_closes_stdin_for_the_simulation_and_the_purge_and_bounds_the_purge() {
        let script = build_site_files_removal(true);
        assert!(
            script.contains("apt-get -s purge \"$TT_NGX_PKG\" nginx-common </dev/null"),
            "{script}"
        );
        assert!(
            script.contains("DEBIAN_FRONTEND=noninteractive timeout 150 apt-get purge -y"),
            "{script}"
        );
        let purge = script.find("timeout 150 apt-get purge -y").expect("purge");
        let line_end = script[purge..].find('\n').expect("end of line") + purge;
        assert!(script[purge..line_end].contains("</dev/null"), "{script}");
        // A server that installs its own updates holds the lock: the purge waits for it.
        assert!(
            script[purge..line_end].contains("-o DPkg::Lock::Timeout=30"),
            "{script}"
        );
    }

    const SWAP_STAGE: &str = "/var/www/.tt-site-stage.AbC123";

    fn site_before_a_swap(h: &ScriptHarness) {
        h.write(&format!("{SWAP_STAGE}/index.html"), "new\n");
        h.write(&format!("{SITE_ROOT}/index.html"), "old\n");
        h.write(NGINX_CONF_PATH, "old conf\n");
        h.enable_stub("nginx");
    }

    #[test]
    fn harness_swap_publishes_the_stage_and_keeps_the_previous_tree() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        site_before_a_swap(&h);
        let run = h.run(&build_site_swap("", SWAP_STAGE, "new conf\n"));
        assert!(run.printed("SWAP_OK"), "{run:?}");
        assert_eq!(h.read(&format!("{SITE_ROOT}/index.html")), "new\n");
        assert_eq!(h.read(&format!("{SITE_PREV}/index.html")), "old\n");
        assert_eq!(h.read(NGINX_CONF_PATH), "new conf\n");
        assert_eq!(h.read(NGINX_CONF_BACKUP), "old conf\n");
    }

    /// The decoy of the WEB proxy names the port of the site. It goes when the site moves: the old
    /// port may belong to another program, and nginx would not start.
    #[test]
    fn harness_a_swap_to_another_port_takes_the_files_of_the_web_proxy_away() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let location = format!("{SITE_PARTS_DIR}/web-proxy.conf");
        for (port, stays) in [(SITE_PORT_FIRST, true), (SITE_PORT_FIRST + 1, false)] {
            site_before_a_swap(&h);
            h.write(WEB_DECOY_CONF, &render_web_decoy(SITE_PORT_FIRST));
            h.write(&location, "location\n");
            let conf = render_nginx_conf(&SiteConf::Custom, port);
            let run = h.run(&build_site_swap("", SWAP_STAGE, &conf));
            assert!(run.printed("SWAP_OK"), "{run:?}");
            assert_eq!(h.exists(WEB_DECOY_CONF), stays, "{port}");
            assert_eq!(h.exists(&location), stays, "{port}");
        }
    }

    /// A stranger must not see a difference between the site and what telemt answers with.
    #[test]
    fn the_decoy_of_the_web_proxy_is_the_site_on_another_address() {
        let site = render_nginx_conf(&SiteConf::Custom, 8083);
        let decoy = render_web_decoy(8083);
        assert_eq!(
            site.replace(&format!("{SITE_PARTS_LINE}\n\n"), "")
                .replace("listen 127.0.0.1:8083 ", "listen 127.0.0.2:8083 "),
            decoy
        );
        assert!(!decoy.contains('@') && !decoy.contains("include"));
        assert_eq!(site_conf_port(&site), Some(8083));
        assert_eq!(site_conf_port(&decoy), None);
    }

    #[test]
    fn harness_swap_with_a_failed_move_keeps_the_live_site() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        site_before_a_swap(&h);
        h.fail("mv", "tt-site.prev");
        let run = h.run(&build_site_swap("", SWAP_STAGE, "new conf\n"));
        assert!(run.printed("SWAP_MOVE_FAILED"), "{run:?}");
        assert!(!run.printed("SWAP_OK"), "{run:?}");
        assert_eq!(h.read(&format!("{SITE_ROOT}/index.html")), "old\n");
        assert!(
            !h.exists(&format!("{SITE_ROOT}/.tt-site-stage.AbC123")),
            "the stage must not end up inside the live site: {run:?}"
        );
        assert!(
            !h.exists(SWAP_STAGE),
            "the unused stage is removed: {run:?}"
        );
        assert_eq!(h.read(NGINX_CONF_PATH), "old conf\n");
        assert!(!run.called("nginx"), "nginx is skipped: {run:?}");
        assert!(!run.called("systemctl reload"), "{run:?}");
    }

    #[test]
    fn harness_swap_whose_second_move_fails_puts_the_previous_tree_back() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        site_before_a_swap(&h);
        h.fail("mv", "AbC123 ");
        let run = h.run(&build_site_swap("", SWAP_STAGE, "new conf\n"));
        assert!(run.printed("SWAP_MOVE_FAILED"), "{run:?}");
        assert_eq!(h.read(&format!("{SITE_ROOT}/index.html")), "old\n");
        assert!(!h.exists(SITE_PREV), "{run:?}");
        assert!(!h.exists(SWAP_STAGE), "{run:?}");
        assert_eq!(h.read(NGINX_CONF_PATH), "old conf\n");
        assert!(!run.called("nginx"), "{run:?}");
    }

    #[test]
    fn harness_swap_with_a_failed_nginx_test_puts_the_old_site_and_conf_back() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        site_before_a_swap(&h);
        h.fail("nginx", "-t");
        let run = h.run(&build_site_swap("", SWAP_STAGE, "new conf\n"));
        assert!(run.printed("NGINX_TEST_FAILED"), "{run:?}");
        assert_eq!(h.read(&format!("{SITE_ROOT}/index.html")), "old\n");
        assert!(!h.exists(SITE_PREV), "{run:?}");
        assert_eq!(h.read(NGINX_CONF_PATH), "old conf\n");
    }

    /// The page an older version of the app drew keeps the settings that were made for it.
    #[test]
    fn harness_a_failed_swap_brings_back_the_page_with_its_own_settings() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        site_before_a_swap(&h);
        assert!(h
            .run(&build_site_swap("", SWAP_STAGE, "new conf\n"))
            .printed("SWAP_OK"));
        let restore = build_site_prev_restore("", "drawn anew\n");
        // The answer of the first run may be lost: the second one finds everything in place.
        for round in 0..2 {
            let run = h.run(&restore);
            assert!(run.printed("RESTORE_OK"), "round {round}: {run:?}");
            assert_eq!(h.read(&format!("{SITE_ROOT}/index.html")), "old\n");
            assert_eq!(h.read(NGINX_CONF_PATH), "old conf\n");
            assert!(!h.exists(SITE_PREV) && !h.exists(NGINX_CONF_BACKUP));
        }
    }

    #[test]
    fn harness_a_restore_without_any_settings_writes_the_drawn_ones() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(&format!("{SITE_ROOT}/index.html"), "old\n");
        h.mkdir("/etc/nginx/conf.d");
        h.enable_stub("nginx");
        let run = h.run(&build_site_prev_restore("", "drawn anew\n"));
        assert!(run.printed("RESTORE_OK"), "{run:?}");
        assert_eq!(h.read(NGINX_CONF_PATH), "drawn anew\n");
    }

    #[test]
    fn the_usable_probe_runs_before_the_backup_and_the_process_check_is_gone() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        assert_in_order(
            &body,
            &[
                "build_nginx_ensure(",
                "build_nginx_usable_probe(",
                "nginx_usable(",
                "build_site_backup(",
                "build_guard_arm(",
            ],
        );
        let function = nginx_present_fn();
        assert!(!function.contains("pgrep"), "{function}");
        assert!(!build_site_preflight("sudo ").contains("pgrep"));
    }

    #[test]
    fn a_failed_guard_arm_is_reported_on_the_prepare_page_step() {
        let body = fn_body("pub(crate) async fn camouflage_enable_inner(");
        let start = body
            .find("let mut current_step = STEP_PREPARE_PAGE;")
            .expect("the step starts as prepare_page");
        let arm = body.find("build_guard_arm(").expect("arm");
        assert!(start < arm, "{body}");
    }

    #[test]
    fn restore_noop_never_counts_as_a_confirmation() {
        assert!(!restore_confirmed("RESTORE_NOOP\n"));
        assert!(!restore_confirmed(""));
        assert!(restore_confirmed("RESTORE_OK\n"));
    }

    #[test]
    fn enable_and_disable_write_vpn_toml_only_through_the_guarded_script() {
        for signature in [
            "pub(crate) async fn camouflage_enable_inner(",
            "pub(crate) async fn camouflage_disable_inner(",
        ] {
            let body = fn_body(signature);
            assert!(
                body.contains("build_guarded_vpn_toml_write("),
                "{signature}: {body}"
            );
            assert!(
                body.contains("guarded_write_outcome("),
                "{signature}: {body}"
            );
            assert!(
                !body.contains("write_vpn_toml_file("),
                "{signature}: {body}"
            );
        }
    }

    /// Writes the package scripts the app runs on a server, as generated, into the folder named by
    /// `TT_SCRIPT_DUMP_DIR`, so `scripts/check-package-scripts.ps1` can run them in clean Ubuntu
    /// and Debian containers (package names and apt output differ between releases). Ignored by
    /// default and a no-op without the variable.
    #[test]
    #[ignore]
    fn dump_package_scripts_for_the_container_check() {
        let Some(dir) = std::env::var_os("TT_SCRIPT_DUMP_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("dump dir");
        let scripts = [
            ("nginx-ensure.sh", build_nginx_ensure("")),
            ("site-removal-ours.sh", build_site_files_removal(true)),
            (
                "nftables-purge.sh",
                crate::ssh::server::server_mtproto_fix::build_nftables_purge_fragment(),
            ),
        ];
        for (name, text) in scripts {
            std::fs::write(dir.join(name), text).expect("write script");
        }
    }
}
