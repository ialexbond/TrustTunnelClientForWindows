use super::super::sanitize::validate_tls_domain;
use super::super::*;
use super::cert_probe::{probe_x25519mlkem768, MlkemProbe, SUGGESTED_FAKE_TLS_DOMAINS};
use super::server_camouflage::acquire_proxy_lock;
use super::server_mtproto_fix::{
    backup_set_aside, build_backup_cleanup, build_backup_commit, build_backup_set_aside,
    build_fix_apply, build_leftover_backup_probe, build_meko_leftover_probe,
    build_meko_leftover_removal, build_mtproto_home_migration_command, build_mtproto_state_write,
    build_mtproto_upgrade_probe, build_telemt_backup, build_telemt_restore,
    build_telemt_settle_check, fix_only_upgrade, needs_upgrade, parse_fix_apply_output,
    parse_leftover_backup, parse_meko_leftovers, parse_mtproto_home_migration,
    parse_mtproto_upgrade_probe, parse_telemt_settle, render_mtproto_state, validate_mtproto_port,
    FixApplyOutcome, FixState, LeftoverBackup, MtProtoServerState, NotAppliedReason, UpgradeProbe,
};
use super::server_security::read_vpn_port;
use super::server_web_proxy::{
    apply_kinds, build_web_files_removal, carry_kinds, public_listener_port, read_kinds, WebView,
    KINDS_CHANGE_DIR,
};
use super::server_web_proxy_flow::web_status;
use russh::client;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// UAT 2026-05-20 — cancel checkpoint for MTProto install.
///
/// Returns `Err("MTPROTO_INSTALL_CANCELLED")` if the cancel flag is set.
/// Called between each `exec_command` step in `mtproto_install` so the user's
/// «Отменить» click during install reacts as soon as the current ssh command
/// returns (typical latency: ≤ duration of one step like `apt-get install`).
#[inline]
fn check_cancel(flag: &AtomicBool) -> Result<(), String> {
    if flag.load(Ordering::SeqCst) {
        Err("MTPROTO_INSTALL_CANCELLED".into())
    } else {
        Ok(())
    }
}

// ═══════════════════════════════════════════════════════════════
//   Data structures (mirrored on TS side)
// ═══════════════════════════════════════════════════════════════

#[derive(Clone, Serialize)]
pub struct MtProtoStatus {
    pub installed: bool,
    pub active: bool,
    pub port: u16,
    pub secret: String,
    pub proxy_link: String,
    /// Phase 18 (18-09) — POSITIVE proof that OUR install created this telemt/MTProto
    /// proxy (the `/opt/trusttunnel/.tt-installed-mtproto` marker is present). Lets the
    /// frontend offer «Удалить протокол» → MTProto removal for a LEGACY server that has
    /// no pre-install snapshot. An admin's own pre-existing telemt never carries the
    /// marker, so it is never flagged as ours (D-05). serde camelCase → `managedByUs`.
    #[serde(rename = "managedByUs")]
    pub managed_by_us: bool,
    /// Phase 39 (MTP-03) — proxy version recorded in the app's state file, `None` when the
    /// file is absent or carries no plain `x.y.z`. Non-secret.
    #[serde(rename = "telemtVersion")]
    pub telemt_version: Option<String>,
    /// Phase 39 (D-06) — `"on"` | `"off"` | `"not_applied"` | `"unknown"` (no state file).
    #[serde(rename = "fixState")]
    pub fix_state: String,
    /// Why the fix is `not_applied`: `"nft_missing"` | `"apply_failed"`, otherwise `None`.
    #[serde(rename = "fixReason")]
    pub fix_reason: Option<String>,
    /// Phase 39 (D-07) — an upgrade of an app-installed proxy is due. Read-only signal.
    #[serde(rename = "needsUpgrade")]
    pub needs_upgrade: bool,
    /// `[censorship] tls_domain` from telemt.toml (non-secret), empty when unknown.
    #[serde(rename = "tlsDomain")]
    pub tls_domain: String,
    /// The proxy found is the official MTProxy (`/opt/MTProxy`, `MTProxy.service`), not a
    /// telemt. The app did not install it (D-09), so it reads as installed, not ours. Its link
    /// is shown when it is clear which one it serves (TG-04).
    #[serde(rename = "legacyMtproxy")]
    pub legacy_mtproxy: bool,
    /// Phase 47 (TG-01) — the proxy takes MTProto from everybody. Without it the proxy carries WEB
    /// alone and there is no `proxy_link`.
    #[serde(rename = "mtprotoOn")]
    pub mtproto_on: bool,
    /// Phase 47 — WEB on this server, or what stands in its way. `unread` next to a proxy the app
    /// did not install: it has to be replaced first.
    pub web: WebView,
}

impl MtProtoStatus {
    /// Status of a server without the proxy: nothing to be ours, no fix, no upgrade.
    fn not_installed() -> Self {
        MtProtoStatus {
            installed: false,
            active: false,
            port: 0,
            secret: String::new(),
            proxy_link: String::new(),
            managed_by_us: false,
            telemt_version: None,
            fix_state: "unknown".to_string(),
            fix_reason: None,
            needs_upgrade: false,
            tls_domain: String::new(),
            legacy_mtproxy: false,
            mtproto_on: false,
            web: WebView::unread(),
        }
    }

    /// Status of the official MTProxy: installed, not ours (D-09), no fix and no upgrade, because
    /// the app did not make it. `link` is what its running process serves, `None` when unclear.
    fn legacy(found: LegacyMtproxy, link: Option<(u16, String)>) -> Self {
        let (port, proxy_link) = link.unwrap_or((found.port, String::new()));
        MtProtoStatus {
            installed: true,
            active: found.active,
            port,
            proxy_link,
            legacy_mtproxy: true,
            mtproto_on: true,
            ..Self::not_installed()
        }
    }
}

#[derive(Clone, Serialize)]
pub struct MtProtoInstallStep {
    // Phase 17.1 — 7 step keys for telemt install pipeline (D-5.5), in run order since
    // Phase 39 (the pinned download is verified before anything on the server changes):
    // "download_binary" | "cleanup_legacy" | "create_user" |
    // "configure_telemt" | "start_service" | "open_firewall" | "complete"
    pub step: String,
    pub status: String, // "running" | "done" | "error"
    pub message: String,
}

// ═══════════════════════════════════════════════════════════════
//   Helpers
// ═══════════════════════════════════════════════════════════════

fn emit_mtproto_step(app: &tauri::AppHandle, step: &str, status: &str, msg: &str) {
    use tauri::Emitter;
    app.emit(
        "mtproto-install-step",
        MtProtoInstallStep {
            step: step.into(),
            status: status.into(),
            message: msg.into(),
        },
    )
    .ok();
}

/// Validate hex secret format (32 hex chars = 16 bytes).
pub(super) fn is_valid_hex_secret(s: &str) -> bool {
    s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit())
}

// ═══════════════════════════════════════════════════════════════
//   Pure helpers (testable без AppHandle / SSH session)
//
//   Phase 17.1 foundation — Wave 2 (mtproto_install / mtproto_uninstall /
//   mtproto_get_status rewrites) будет вызывать эти helpers из async-обёрток.
//   Все функции pure: no I/O, no global state, deterministic output → string.
//
//   Per researcher §Code Examples 1-5 + D-1.9 (admin API primary) +
//   D-2.1/2/3/5/7 (TOML config) + D-4.1 (legacy detection) +
//   Pitfall 1 (links show) + Pitfall 4 (Restart=on-failure).
// ═══════════════════════════════════════════════════════════════

/// Phase 17.1 — render `/etc/telemt/telemt.toml` content.
///
/// PRECONDITION: caller MUST validate inputs:
///  - `secret` via `is_valid_hex_secret` (32-hex chars)
///  - `tls_domain` via `super::super::sanitize::validate_tls_domain`
///  - `port` in 1024..=65535 range
///
/// Output is canonical telemt 3.4.x config:
///  - TLS-camouflage mode (`[general.modes] tls = true`)
///  - `use_middle_proxy = false` (personal proxy, no MTProto cluster)
///  - `[general.links] show = "*"` (Pitfall 1 — required для journalctl fallback)
///  - `[server.api] enabled = true` + listen 127.0.0.1:9091 + whitelist 127.0.0.1/32
///    (D-1.9 primary parse path для proxy_link); `read_only = true`, because every local user of
///    the server reaches it without a password and the app only asks
///  - `[censorship] tls_domain` + `mask = true` (TLS handshake mimicry)
///  - `[access.users] trusttunnel = "<secret>"` (single user)
pub(super) fn render_telemt_toml(port: u16, secret: &str, tls_domain: &str) -> String {
    format!(
        "# Telemt MTProto Proxy configuration\n\
# Generated by TrustTunnel Phase 17.1 ({version})\n\
[general]\n\
use_middle_proxy = false\n\
\n\
[general.modes]\n\
classic = false\n\
secure = false\n\
tls = true\n\
\n\
[general.links]\n\
show = \"*\"\n\
\n\
[server]\n\
port = {port}\n\
\n\
[server.api]\n\
enabled = true\n\
listen = \"127.0.0.1:9091\"\n\
whitelist = [\"127.0.0.1/32\"]\n\
read_only = true\n\
\n\
[censorship]\n\
tls_domain = \"{tls_domain}\"\n\
mask = true\n\
\n\
[access.users]\n\
trusttunnel = \"{secret}\"\n\
",
        version = env!("CARGO_PKG_VERSION"),
        port = port,
        tls_domain = tls_domain,
        secret = secret,
    )
}

/// Phase 17.1 — extract existing `port` and `secret` from `/etc/telemt/telemt.toml`
/// for idempotent re-installation (D-3.6).
///
/// Source pattern: Phase 15.1 `parse_vpn_config_known` (server_config.rs:75).
/// Returns `(0, "")` on empty / malformed / missing fields — caller (Wave 2)
/// interprets defaults as «генерировать новый secret + использовать дефолтный порт».
#[allow(dead_code)] // Wave 2 (mtproto_install idempotency check) — foundation.
pub(crate) fn parse_telemt_toml_minimal(raw: &str) -> (u16, String) {
    let doc = match raw.parse::<toml::Value>() {
        Ok(d) => d,
        Err(_) => return (0, String::new()), // soft fail
    };

    let port = doc
        .get("server")
        .and_then(|s| s.get("port"))
        .and_then(|p| p.as_integer())
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or(0);

    let secret = doc
        .get("access")
        .and_then(|a| a.get("users"))
        .and_then(|u| u.get("trusttunnel"))
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();

    (port, secret)
}

/// Phase 18 (18-09) — MTProto ownership MARKER path.
///
/// POSITIVE proof that OUR `mtproto_install` created this telemt/MTProto proxy,
/// independent of the pre-install snapshot. Ownership becomes:
///   `(this marker present) OR (snapshot proves telemt was ABSENT pre-install)`.
///
/// WHY: before this marker, MTProto ownership was gated ONLY on the snapshot proving
/// telemt was absent. A LEGACY server (protocol installed before the snapshot feature)
/// has no snapshot, so app-installed (genuinely ours) MTProto was mis-classified as
/// not-ours and could never be removed via «Удалить протокол». Most of the
/// servers are legacy — this closed a real hole.
///
/// SAFETY (D-05 «чужое не трогаем»): an admin's own pre-existing telemt never carries
/// this marker (only OUR install writes it), so it is never offered/removed.
///
/// NON-SECRET: an empty marker file. The proxy secret is NEVER written here (it lives
/// only in `/etc/telemt/telemt.toml` `[access.users]`). The detection probe is a bare
/// `test -f` — no content is read/echoed, so nothing can leak to the log channel.
pub(crate) const MTPROTO_MARKER_PATH: &str = "/var/lib/tt-mtproto/.tt-installed-mtproto";
/// Where the 3.2.0 install and the earlier 3.3 test builds wrote the marker (inside the VPN
/// protocol folder). Still read everywhere and removed by every MTProto teardown.
pub(crate) const LEGACY_MTPROTO_MARKER_PATH: &str = "/opt/trusttunnel/.tt-installed-mtproto";

/// Phase 18 (18-09) — build the idempotent marker-write command (run on a SUCCESSFUL
/// install, after the service is confirmed active). The marker lives in the MTProto home
/// (`/var/lib/tt-mtproto`), outside the VPN protocol folder, and the write never creates
/// `/opt/trusttunnel`; `touch` is idempotent. Pure fn → unit-testable.
pub(crate) fn build_mtproto_marker_write(sudo: &str) -> String {
    format!(
        "{sudo}install -d -m 0755 {home} && {sudo}touch {MTPROTO_MARKER_PATH}",
        home = super::server_mtproto_fix::MTPROTO_HOME
    )
}

/// Phase 18 (18-09) — build the ownership probe (`test -f <marker>`). Emits a fixed
/// `MARKER_PRESENT` / `MARKER_ABSENT` token — never the marker content (it is empty
/// anyway) and never the secret. Pure fn → unit-testable.
pub(crate) fn build_mtproto_marker_probe(sudo: &str) -> String {
    build_marker_presence_snippet(sudo)
}

/// The marker test every probe shares: `MARKER_PRESENT` when the ownership marker exists in the
/// MTProto home or, for an install of an older build, in the VPN protocol folder; otherwise
/// `MARKER_ABSENT`. Two bare `test -f` checks, no content read.
pub(crate) fn build_marker_presence_snippet(sudo: &str) -> String {
    format!(
        "if {sudo}test -f {MTPROTO_MARKER_PATH} || {sudo}test -f {LEGACY_MTPROTO_MARKER_PATH}; then echo MARKER_PRESENT; else echo MARKER_ABSENT; fi"
    )
}

/// C-01 (Phase 18) — server-side command that extracts ONLY the `[server] port`
/// integer from telemt.toml, never the whole file.
///
/// WHY: `mtproto_uninstall` / `uninstall_server` need the proxy port to remove its ufw
/// rule, but the file's `[access.users] trusttunnel = "<secret>"` line is the MTProto
/// proxy secret. Reading the whole file with `cat` through `exec_command` echoes every
/// stdout line into the log channel (stderr + `deploy-log` event + app.log), leaking
/// the secret on EVERY uninstall. This prints ONLY the port digits — the secret never leaves
/// the server; `|| echo ''` keeps a missing file a clean empty read (port → 0). Only the
/// `[server]` table counts: the listeners of phase 47 have `port` keys of their own. The awk
/// program is written for mawk too and avoids `/regex/` literals (the harness path scan).
pub(crate) fn build_telemt_port_read(sudo: &str) -> String {
    format!("{sudo}awk '{TELEMT_PORT_AWK}' /etc/telemt/telemt.toml 2>/dev/null || echo ''")
}

const TELEMT_PORT_AWK: &str = r##"{ gsub("[ \t\r]", ""); sub("#.*", "") } substr($0, 1, 1) == "[" { s = ($0 == "[server]") } s && index($0, "port=") == 1 { sub("port=", ""); if ($0 ~ "^[0-9]+$") print; exit }"##;

/// Parse the `build_telemt_port_read` output (bare digits, possibly with surrounding
/// whitespace/newlines) into a `u16`. Returns 0 when absent/empty/unparsable — the
/// same "no readable port → ufw block is a no-op" contract as
/// `parse_telemt_toml_minimal`'s port. Pure fn → unit-testable.
pub(crate) fn parse_telemt_port_line(raw: &str) -> u16 {
    raw.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .and_then(|l| l.parse::<u16>().ok())
        .unwrap_or(0)
}

/// Phase 17.1 post-UAT — extract `[censorship] tls_domain` value from telemt.toml.
///
/// Используется в `mtproto_get_status` чтобы передать домен/IP в `fetch_proxy_link`
/// для UX rewrite `server=IP` → `server=domain` когда есть Let's Encrypt FQDN.
///
/// Returns `None` если файл пустой, malformed, либо tls_domain отсутствует.
#[allow(dead_code)]
fn parse_telemt_tls_domain_from_toml(raw: &str) -> Option<String> {
    let doc = raw.parse::<toml::Value>().ok()?;
    doc.get("censorship")
        .and_then(|c| c.get("tls_domain"))
        .and_then(|d| d.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Phase 17.1 — extract `tg://proxy?...` link from telemt admin API JSON response.
///
/// Expected JSON shape per telemt CONFIG_PARAMS docs:
/// ```json
/// {
///   "data": [
///     { "username": "trusttunnel", "links": { "tls": ["tg://proxy?..."] } }
///   ]
/// }
/// ```
///
/// D-1.9 primary path: backend calls `curl -s http://127.0.0.1:9091/v1/users`
/// over SSH and passes raw body здесь. Returns `None` on malformed JSON,
/// missing fields, or empty links array — caller falls back to journalctl.
/// Phase 17.1 — true когда `tg://proxy?server=...` содержит placeholder IP.
///
/// Telemt сразу после `systemctl start` отдаёт ссылку с placeholder'ом пока
/// IP detection не завершится (Telegram backend ping ~5-15 секунд). Через
/// несколько секунд telemt подтягивает real public IP и обновляет ссылки.
///
/// Известные placeholder форматы (post-UAT 2026-05-21):
/// - `server=0.0.0.0` — IPv4 any-address (bind на все интерфейсы)
/// - `server=[::]` — IPv6 any-address с квадратными скобками
/// - `server=::` — IPv6 any-address БЕЗ скобок (telemt-specific format)
///
/// Caller (fetch_proxy_link) использует этот filter для retry — ждём пока
/// telemt отдаст финальную ссылку с реальным IP.
#[allow(dead_code)]
fn is_placeholder_server_link(s: &str) -> bool {
    // Helper: проверяет что после `server=` стоит placeholder, оканчивающийся
    // на `&` (следующий query param), `"` (конец JSON-string), `,` (массив),
    // или конец строки.
    let check = |placeholder: &str| -> bool {
        let needle = format!("server={placeholder}");
        if let Some(idx) = s.find(&needle) {
            let after = &s[idx + needle.len()..];
            after.is_empty()
                || after.starts_with('&')
                || after.starts_with('"')
                || after.starts_with(',')
                || after.starts_with(' ')
        } else {
            false
        }
    };
    check("0.0.0.0") || check("[::]") || check("::")
}

#[allow(dead_code)] // Wave 2 (mtproto_get_status proxy_link extraction) — foundation.
fn parse_proxy_link_from_api_json(json: &str) -> Option<String> {
    parse_proxy_link_from_api_json_filtered(json, None)
}

/// Phase 17.1 post-UAT fix #2 (2026-05-21) — variant с фильтром по expected port.
///
/// Telemt admin API после restart может на мгновение отдать ссылки от ПРЕДЫДУЩЕГО
/// сессии (cached state). Если caller знает что прямо сейчас config содержит
/// port=N, можно пропускать ссылки с другим port (значит они от прошлого запуска).
///
/// `expected_port = None` — отключает port-фильтр (поведение совместимо с
/// `parse_proxy_link_from_api_json`).
#[allow(dead_code)]
fn parse_proxy_link_from_api_json_filtered(
    json: &str,
    expected_port: Option<u16>,
) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let arr = v.get("data")?.as_array()?;
    let port_needle = expected_port.map(|p| format!("port={}", p));
    for user in arr {
        if let Some(links) = user
            .get("links")
            .and_then(|l| l.get("tls"))
            .and_then(|t| t.as_array())
        {
            for link in links {
                if let Some(s) = link.as_str() {
                    if s.starts_with("tg://proxy?")
                        && !is_placeholder_server_link(s)
                        && port_needle.as_deref().is_none_or(|p| s.contains(p))
                    {
                        return Some(s.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Phase 17.1 — extract `tg://proxy?...` link from raw `journalctl -u telemt` output.
///
/// Fallback path (D-1.9) когда admin API недоступен (race на старте сервиса либо ошибка).
/// Reverse-iterate по строкам — picks LATEST link если в логе встречаются несколько
/// (typical при перезапусках сервиса).
///
/// Pure substring search — НЕ требует `regex` crate в runtime (test fixtures only).
/// Sanity check: link must be >20 chars (минимум `tg://proxy?server=&port=&secret=` shell).
#[allow(dead_code)] // Wave 2 (mtproto_get_status journalctl fallback) — foundation.
fn parse_proxy_link_from_journalctl(log_lines: &str) -> Option<String> {
    parse_proxy_link_from_journalctl_filtered(log_lines, None)
}

/// Phase 17.1 post-UAT fix #2 (2026-05-21) — variant с фильтром по expected port.
///
/// journalctl содержит логи **всех запусков** telemt — uninstall удаляет файлы,
/// но не чистит system journal. После переустановки в логе остаются СТАРЫЕ ссылки
/// от прошлой инсталляции (с другим port'ом). Если caller знает expected port
/// (из current `/etc/telemt/telemt.toml`) — пропускаем ссылки с другим port.
///
/// `expected_port = None` — отключает port-фильтр (совместимо с `parse_proxy_link_from_journalctl`).
#[allow(dead_code)]
fn parse_proxy_link_from_journalctl_filtered(
    log_lines: &str,
    expected_port: Option<u16>,
) -> Option<String> {
    let port_needle = expected_port.map(|p| format!("port={}", p));
    // Reverse-iterate — берём latest подходящую ссылку.
    for line in log_lines.lines().rev() {
        if let Some(start) = line.find("tg://proxy?") {
            let tail = &line[start..];
            let end = tail
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '`')
                .unwrap_or(tail.len());
            let link = &tail[..end];
            if link.len() > 20
                && !is_placeholder_server_link(link)
                && port_needle.as_deref().is_none_or(|p| link.contains(p))
            {
                return Some(link.to_string());
            }
        }
    }
    None
}

/// Phase 17.1 — render `/etc/systemd/system/telemt.service` content (static).
///
/// Verified против telemt QUICK_START_GUIDE.ru.md:191-211 + install.sh:666-686.
/// Differences from install.sh defaults:
///  - `NoNewPrivileges=true` (security hardening beyond install.sh default)
///  - `Restart=on-failure` (NOT `always` — Pitfall 4: иначе `mtproto_stop` триггерит
///    restart loop, и stop никогда не «прилипает»)
///
/// Linux/systemd-only (TrustTunnel поддерживает Ubuntu/Debian; OpenRC variant
/// из install.sh не используем).
#[allow(dead_code)] // Wave 2 (mtproto_install systemd unit creation) — foundation.
fn render_telemt_systemd_unit() -> &'static str {
    "[Unit]
Description=Telemt MTProto Proxy (installed by TrustTunnel)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=telemt
Group=telemt
WorkingDirectory=/opt/telemt
ExecStart=/bin/telemt /etc/telemt/telemt.toml
Restart=on-failure
RestartSec=5
LimitNOFILE=65536
AmbientCapabilities=CAP_NET_BIND_SERVICE CAP_NET_ADMIN
CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_NET_ADMIN
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
"
}

/// What the legacy MTProxy probe found. Holds no secret: only flags and the port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LegacyMtproxy {
    /// Any of the binary, the unit, the env file or a listener of the process was found.
    pub(crate) present: bool,
    /// The unit is active, or a listener of the process exists.
    pub(crate) active: bool,
    /// The port it serves, 0 when it could not be read.
    pub(crate) port: u16,
}

impl LegacyMtproxy {
    /// Nothing found: the answer for a failed probe too, so a status never fails on it.
    pub(crate) const ABSENT: LegacyMtproxy = LegacyMtproxy {
        present: false,
        active: false,
        port: 0,
    };
}

/// Look for the official MTProxy, the proxy the app did not install (G-39-36, D-09).
///
/// Prints only fixed tokens: `LEGACY_BIN`, `LEGACY_UNIT`, `LEGACY_ENV` (0 or 1 for the three
/// paths), `LEGACY_ACTIVE`, `LEGACY_PORT <digits>` and `LEGACY_LISTENER <port>` for a TCP
/// listener whose process is exactly `mtproto-proxy`. The unit's `ExecStart` carries the old
/// secret (`-S`), so the port is cut out on the server and only its digits are printed. Static
/// paths only, no interpolated input. Run it through the quiet exec anyway: nothing from this
/// server belongs in a log (D-29).
pub(crate) fn build_legacy_mtproxy_probe(sudo: &str) -> String {
    format!(
        "{sudo}test -f /opt/MTProxy/mtproto-proxy && echo 'LEGACY_BIN 1' || echo 'LEGACY_BIN 0'\n\
{sudo}test -f /etc/systemd/system/MTProxy.service && echo 'LEGACY_UNIT 1' || echo 'LEGACY_UNIT 0'\n\
{sudo}test -f /etc/mtproxy.env && echo 'LEGACY_ENV 1' || echo 'LEGACY_ENV 0'\n\
{sudo}systemctl is-active --quiet MTProxy 2>/dev/null && echo 'LEGACY_ACTIVE 1' || echo 'LEGACY_ACTIVE 0'\n\
LEGACY_P=$({sudo}grep -oE '^[[:space:]]*PORT=.?[0-9]+' /etc/mtproxy.env 2>/dev/null | head -1 | grep -oE '[0-9]+$')\n\
if [ -z \"$LEGACY_P\" ]; then LEGACY_P=$({sudo}grep -oE '[[:space:]]-H[[:space:]=]*[0-9]+' /etc/systemd/system/MTProxy.service 2>/dev/null | head -1 | grep -oE '[0-9]+$'); fi\n\
if [ -n \"$LEGACY_P\" ]; then echo \"LEGACY_PORT $LEGACY_P\"; fi\n\
{sudo}ss -tlnp 2>/dev/null | grep -F '\"mtproto-proxy\"' | awk '{{n = split($4, a, \":\"); print \"LEGACY_LISTENER \" a[n]}}' | head -1\n"
    )
}

/// Stop the official MTProxy and keep its files, so it can be started again (D-08). The unit
/// is disabled as well: the new proxy takes its port. Strays are killed by exact process name
/// (`pkill -x`), never by a full-command-line pattern: this text is the command line of the
/// shell that runs it, and a `-f` pattern naming `/opt/MTProxy/...` killed that shell (G-39-36b).
/// Static paths only; each step is best effort so one failure does not skip the next.
pub(crate) fn build_legacy_mtproxy_stop(sudo: &str) -> String {
    format!(
        "{sudo}systemctl stop MTProxy 2>/dev/null || true\n\
{sudo}systemctl disable MTProxy 2>/dev/null || true\n\
{sudo}pkill -x mtproto-proxy 2>/dev/null || true\n\
true\n"
    )
}

/// Bring a stopped official MTProxy back after a failed or cancelled replacement (D-08): it is
/// enabled and started again when it ran before and its unit file still exists, otherwise
/// nothing happens. Idempotent, so it can be sent again over a fresh session.
pub(crate) fn build_legacy_mtproxy_restart(sudo: &str, was_active: bool) -> String {
    if !was_active {
        return "true\n".to_string();
    }
    format!(
        "if {sudo}test -f /etc/systemd/system/MTProxy.service; then\n\
  {sudo}systemctl enable MTProxy 2>/dev/null || true\n\
  {sudo}systemctl start MTProxy 2>/dev/null || true\n\
fi\n\
true\n"
    )
}

/// Remove the official MTProxy for good: the unit, `/opt/MTProxy` and `/etc/mtproxy.env`.
/// Self-safe (G-39-36b): no full-command-line kill, the files go first, and strays are killed
/// last by exact process name. Static paths only; each step is best effort, and the caller
/// verifies the result with [`build_legacy_mtproxy_probe`] instead of trusting this script.
pub(crate) fn build_legacy_mtproxy_removal(sudo: &str) -> String {
    format!(
        "{sudo}systemctl stop MTProxy 2>/dev/null || true\n\
{sudo}systemctl disable MTProxy 2>/dev/null || true\n\
{sudo}rm -f /etc/systemd/system/MTProxy.service 2>/dev/null || true\n\
{sudo}systemctl daemon-reload 2>/dev/null || true\n\
{sudo}systemctl reset-failed MTProxy 2>/dev/null || true\n\
{sudo}rm -rf /opt/MTProxy 2>/dev/null || true\n\
{sudo}rm -f /etc/mtproxy.env 2>/dev/null || true\n\
{sudo}pkill -x mtproto-proxy 2>/dev/null || true\n\
true\n"
    )
}

/// A port token from the probe: digits only and a valid `u16`, otherwise 0 (unknown).
fn legacy_probe_port(value: &str) -> u16 {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    value.parse().unwrap_or(0)
}

/// Read the output of [`build_legacy_mtproxy_probe`]. A proxy is present when any of the three
/// paths exists or a listener of the process was seen. The port comes from the env file or the
/// unit, else from the listener; anything unreadable is 0.
pub(crate) fn parse_legacy_mtproxy_probe(out: &str) -> LegacyMtproxy {
    let mut found = LegacyMtproxy::ABSENT;
    let mut file_port = 0;
    let mut listener_port = 0;
    for line in out.lines() {
        let line = line.trim();
        let (key, value) = line
            .split_once(' ')
            .map_or((line, ""), |(k, v)| (k, v.trim()));
        match key {
            "LEGACY_BIN" | "LEGACY_UNIT" | "LEGACY_ENV" => found.present |= value == "1",
            "LEGACY_ACTIVE" => found.active |= value == "1",
            "LEGACY_PORT" => file_port = legacy_probe_port(value),
            "LEGACY_LISTENER" => {
                found.present = true;
                found.active = true;
                listener_port = legacy_probe_port(value);
            }
            _ => {}
        }
    }
    found.port = if file_port != 0 {
        file_port
    } else {
        listener_port
    };
    found
}

/// The command line of every official MTProxy process that listens in the network of the server
/// itself (TG-04). A proxy in a container is not among them: the port it names is the one inside.
/// The client secret is in the output, so run it through the quiet exec only (D-29).
pub(crate) fn build_legacy_mtproxy_args(sudo: &str) -> String {
    format!(
        "for p in $({sudo}ss -tlnp 2>/dev/null | grep -oE '\"mtproto-proxy\",pid=[0-9]+' | cut -d= -f2 | sort -u); do\n\
echo LEGACY_PROCESS\n\
{sudo}cat /proc/$p/cmdline 2>/dev/null | tr '\\0' '\\n' | sed 's/^/LEGACY_ARG /'\n\
done\n"
    )
}

/// The port and the `tg://` link of the running MTProxy, from the output of
/// [`build_legacy_mtproxy_args`]. `None` when it is not clear what it serves: several processes that
/// differ, several secrets or domains, or a value that is not one.
pub(crate) fn legacy_mtproxy_link(out: &str, host: &str) -> Option<(u16, String)> {
    let mut processes: Vec<Vec<&str>> = Vec::new();
    for line in out.lines() {
        if line == "LEGACY_PROCESS" {
            processes.push(Vec::new());
        } else if let (Some(args), Some(arg)) =
            (processes.last_mut(), line.strip_prefix("LEGACY_ARG "))
        {
            args.push(arg);
        }
    }
    let mut clients: Vec<_> = processes
        .iter()
        .map(|args| legacy_mtproxy_client(args))
        .collect();
    clients.dedup();
    let [Some((port, secret))] = &clients[..] else {
        return None;
    };
    // An address or a name, nothing that would end the value in the link.
    let host = host.trim_matches(['[', ']']);
    let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':');
    if host.is_empty() || !host.chars().all(fits) {
        return None;
    }
    Some((
        *port,
        format!("tg://proxy?server={host}&port={port}&secret={secret}"),
    ))
}

/// What one MTProxy process takes from a client: its first port, and its secret in the form that
/// Telegram expects.
fn legacy_mtproxy_client(args: &[&str]) -> Option<(u16, String)> {
    let [secret] = option_values(args, "-S", "--mtproto-secret")[..] else {
        return None;
    };
    let [ports] = option_values(args, "-H", "--http-ports")[..] else {
        return None;
    };
    let port = legacy_probe_port(ports.split(',').next()?);
    if port == 0 || !is_valid_hex_secret(secret) {
        return None;
    }
    match option_values(args, "-D", "--domain")[..] {
        // `dd` asks for random padding, which every MTProxy takes, one that allows nothing else too.
        [] => Some((port, format!("dd{secret}"))),
        // With a domain the program takes nothing but its Fake-TLS form.
        [domain] if super::super::sanitize::validate_tls_domain(domain).is_ok() => {
            let name: String = domain.bytes().map(|b| format!("{b:02x}")).collect();
            Some((port, format!("ee{secret}{name}")))
        }
        _ => None,
    }
}

/// The values of an option on a command line: `-S x`, `-Sx`, `--long x` and `--long=x`.
fn option_values<'a>(args: &[&'a str], short: &str, long: &str) -> Vec<&'a str> {
    let mut values = Vec::new();
    let mut rest = args.iter().copied();
    while let Some(arg) = rest.next() {
        if arg == short || arg == long {
            values.extend(rest.next());
        } else if let Some(value) = arg.strip_prefix(short) {
            values.push(value);
        } else if let Some(value) = arg.strip_prefix(long).and_then(|v| v.strip_prefix('=')) {
            values.push(value);
        }
    }
    values
}

/// Phase 17.1 — extract process name from a single `ss -tlnp` output line.
///
/// Typical format:
/// ```
/// LISTEN 0 1024 *:8443 *:*    users:(("nginx",pid=123,fd=5))
/// LISTEN 0 511 0.0.0.0:80 0.0.0.0:* users:(("nginx",pid=456,fd=6),("nginx",pid=457,fd=6))
/// ```
///
/// Returns `Some("nginx")` for both cases. Returns `None` when `users:((` is absent
/// (e.g. process не виден из-за прав, либо socket в TIME_WAIT без owner).
///
/// Used by Wave 2 `mtproto_install` для error message «Порт занят сервисом «{name}»»
/// when port-conflict diagnostic finds non-telemt listener (Phase 17 fix-marathon pattern reuse).
#[allow(dead_code)] // Wave 2 (mtproto_install port-conflict diagnostic) — foundation.
fn extract_process_name_from_ss(line: &str) -> Option<String> {
    let needle = "users:((\"";
    let start = line.find(needle)?;
    let rest = &line[start + needle.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

// ═══════════════════════════════════════════════════════════════
//   mtproto_get_status — pooled, quick status check (Phase 17.1 telemt)
// ═══════════════════════════════════════════════════════════════
//
// Phase 17.1 rewrite — три источника правды:
//   1. `test -f /bin/telemt` — installed flag
//   2. `systemctl is-active telemt` — active flag
//   3. `cat /etc/telemt/telemt.toml` → parse_telemt_toml_minimal → (port, secret)
//   4. Если active=true — `fetch_proxy_link` (admin API → journalctl fallback)
//
// Phase 17 строил `tg://proxy` link manually через `build_proxy_link(host, port,
// secret)` с `dd`-префиксом. Telemt использует формат `ee{secret}{hex_domain}`
// который мы НЕ строим manually (researcher §Anti-Pattern «Building tg://proxy
// link manually in Rust») — единственный источник правды это сам telemt.
// `host` is the address of this SSH session: `fetch_proxy_link` needs it to tell the server's own
// name from a borrowed Fake-TLS domain.

pub async fn mtproto_get_status(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    host: &str,
) -> Result<MtProtoStatus, String> {
    let sudo = detect_sudo(handle, app).await;

    // ─── Installed check ───────────────────────────────────────
    let (installed_out, _) = ended(
        exec_command(
            handle,
            app,
            "test -f /bin/telemt && echo INSTALLED || echo NOT_INSTALLED",
        )
        .await?,
    )?;
    if installed_out.trim().contains("NOT_INSTALLED") {
        // No telemt. The official MTProxy is a proxy the app did not install (D-09): the card
        // shows it as installed, not ours, with its port. The probe prints fixed tokens and
        // goes through the quiet exec (the unit holds the old secret); a failed probe reads
        // as nothing found, the status never fails on it.
        let legacy = match exec_command_quiet(handle, &build_legacy_mtproxy_probe(sudo)).await {
            Ok((out, _)) => parse_legacy_mtproxy_probe(&out),
            Err(_) => LegacyMtproxy::ABSENT,
        };
        // TG-04: the link comes from the running process, quietly as well: the secret is in there.
        let link = if legacy.active {
            exec_command_quiet(handle, &build_legacy_mtproxy_args(sudo))
                .await
                .ok()
                .and_then(|(out, _)| legacy_mtproxy_link(&out, host))
        } else {
            None
        };
        return Ok(if legacy.present {
            MtProtoStatus::legacy(legacy, link)
        } else {
            MtProtoStatus {
                web: web_status(handle, sudo).await,
                ..MtProtoStatus::not_installed()
            }
        });
    }

    // ─── Phase 18 (18-09) MTProto ownership probe ──────────────
    // Bare `test -f <marker>` (no content read) → the secret never leaves the server.
    // `managed_by_us` lets the frontend offer removal on a LEGACY server (no snapshot).
    let (marker_out, _) =
        ended(exec_command(handle, app, &build_mtproto_marker_probe(sudo)).await?)?;
    let managed_by_us = marker_out.contains("MARKER_PRESENT");

    // ─── Service active check ──────────────────────────────────
    let (svc_out, _) = ended(
        exec_command(
            handle,
            app,
            &format!("{sudo}systemctl is-active telemt 2>/dev/null || echo inactive"),
        )
        .await?,
    )?;
    let active = svc_out.trim() == "active";

    // ─── Read telemt.toml для port + secret ────────────────────
    // WR-9 (Phase-18 re-review) / D-29: read through the NON-echoing exec_command_quiet.
    // Plain exec_command echoes every stdout line into the deploy-log channel, and
    // telemt's `[access.users]` maps ARBITRARY usernames to secrets — a legacy/admin
    // `alice = "<hex>"` line is not in the sanitize whitelist, so a full echoed read
    // leaked a third-party proxy secret to stderr / the deploy-log event / app.log on
    // EVERY status refresh (and this probe fires precisely on the legacy/foreign-telemt
    // server the managed_by_us detection targets). The raw output is only parsed
    // Rust-side (port/secret/tls_domain), nothing user-visible — same conversion C-01
    // already applied to the install read at :1268.
    let (toml_out, _) = ended(
        exec_command_quiet(
            handle,
            &format!("{sudo}cat /etc/telemt/telemt.toml 2>/dev/null || echo ''"),
        )
        .await?,
    )?;
    let (_, secret) = parse_telemt_toml_minimal(&toml_out);
    let port = proxy_port(&toml_out);
    let tls_domain = parse_telemt_tls_domain_from_toml(&toml_out);
    let mtproto_on = read_kinds(&toml_out).0.mtproto;

    // ─── Fetch proxy_link только если активен ──────────────────
    // Если сервис не запущен — admin API недоступен и journalctl может
    // содержать stale ссылку (от прошлого запуска); proxy_link = "" честнее.
    // Передаём tls_domain — если это собственное имя сервера, fetch_proxy_link перепишет
    // `server=IP` на `server=domain` для UX (telemt by-design отдаёт IP).
    // Without MTProto (phase 47) there is no such link, and telemt would be asked in vain. The link
    // of a proxy the app did not install is not shown, and waiting for it can take half a minute.
    let link = async {
        if !active || !mtproto_on || !managed_by_us {
            return String::new();
        }
        // expected_port = port из current config; фильтрует stale ссылки от прошлых install'ов
        let expected_port = if port > 0 { Some(port) } else { None };
        fetch_proxy_link(
            handle,
            app,
            sudo,
            tls_domain.as_deref(),
            host,
            expected_port,
        )
        .await
    };
    let web = async {
        if managed_by_us {
            web_status(handle, sudo).await
        } else {
            WebView::unread()
        }
    };
    // A telemt that has just started takes a while to name its link; WEB is read meanwhile.
    let (proxy_link, web) = tokio::join!(link, web);

    // ─── Phase 39 (D-07): fix state and upgrade signal from ONE read-only probe ───
    // The probe prints only fixed tokens and the non-secret state file, and runs through
    // the quiet exec, so nothing from it can reach the log channel. A failed probe is not
    // an error for the status: the fix reads "unknown" and no upgrade is offered.
    let probe = match exec_command_quiet(handle, &build_mtproto_upgrade_probe(sudo)).await {
        Ok((out, _)) => parse_mtproto_upgrade_probe(&out),
        Err(_) => UpgradeProbe {
            marker: false,
            state: None,
            fix_unit_enabled: false,
            fix_table_present: false,
        },
    };
    let (fix_state, fix_reason) = status_fix_fields(&probe);

    Ok(MtProtoStatus {
        installed: true,
        active,
        port,
        secret: status_secret_for_owner(secret, managed_by_us),
        proxy_link,
        managed_by_us,
        telemt_version: probe.state.as_ref().and_then(|s| s.telemt.clone()),
        fix_state,
        fix_reason,
        needs_upgrade: needs_upgrade(&probe, TELEMT_PIN_VERSION),
        tls_domain: tls_domain.unwrap_or_default(),
        legacy_mtproxy: false,
        mtproto_on,
        web,
    })
}

/// Map the cheap probe to the status fields `(fixState, fixReason)` (D-06, D-07).
///
/// No state file means `"unknown"`: the proxy predates the fix or was installed by an
/// admin, and the app does not guess. A fix recorded as on whose unit is not enabled or whose
/// table is missing reads as `not_applied` with the reason `apply_failed`. Pure, so the mapping
/// is unit-tested.
pub(crate) fn status_fix_fields(probe: &UpgradeProbe) -> (String, Option<String>) {
    let recorded = probe.state.as_ref().map(|s| s.fix);
    // MTP-WR-12: a fix recorded as on is only on while its unit is enabled (it loads again after
    // a reboot) and its table is loaded. Otherwise the row tells the truth: not applied.
    let fix = match recorded {
        Some(FixState::On) if !probe.fix_unit_enabled || !probe.fix_table_present => {
            Some(FixState::NotApplied(NotAppliedReason::ApplyFailed))
        }
        other => other,
    };
    fix_state_fields(fix)
}

/// `(fixState, fixReason)` for a recorded fix state; `None` means no state file.
pub(crate) fn fix_state_fields(fix: Option<FixState>) -> (String, Option<String>) {
    match fix {
        None => ("unknown".to_string(), None),
        Some(FixState::On) => ("on".to_string(), None),
        Some(FixState::Off) => ("off".to_string(), None),
        Some(FixState::NotApplied(reason)) => (
            "not_applied".to_string(),
            Some(
                match reason {
                    NotAppliedReason::NftMissing => "nft_missing",
                    NotAppliedReason::ApplyFailed => "apply_failed",
                }
                .to_string(),
            ),
        ),
    }
}

/// What the install records after running the apply script (D-06): a fix that could not
/// be applied is recorded, never raised as an install error.
pub(crate) fn fix_state_from_outcome(outcome: FixApplyOutcome) -> FixState {
    match outcome {
        FixApplyOutcome::Applied => FixState::On,
        FixApplyOutcome::NftMissing => FixState::NotApplied(NotAppliedReason::NftMissing),
        FixApplyOutcome::Failed => FixState::NotApplied(NotAppliedReason::ApplyFailed),
    }
}

// ═══════════════════════════════════════════════════════════════
//   Phase 17.1 — Async install helpers (telemt pipeline)
//
//   Each helper performs ONE step of the 7-step install flow.
//   Helpers are private (module-scope), tested via integration on UAT —
//   pure parsing logic lives in Plan 01 helpers (render_telemt_toml,
//   parse_telemt_toml_minimal, parse_proxy_link_from_*, etc.).
//
//   Cancel checkpoints: каждый helper that issues exec_command is
//   followed in mtproto_install body by `check_cancel(&cancel_flag)?`.
// ═══════════════════════════════════════════════════════════════

// ─── MTP-01 / D-01: pinned telemt, staged and verified before any server change ───

/// The one telemt release the app installs, fetched by its exact tag. A newer release is a
/// deliberate, reviewed bump of this constant plus the table below. MEKO tested 3.5.16; 3.5.17
/// changes the admin API only, and it is what 3.2.0 installed, which took the latest release.
pub(crate) const TELEMT_PIN_VERSION: &str = "3.5.17";

/// One pinned release asset with the digests the app trusts.
///
/// The table below is the trust anchor. The `.sha256` sidecar files published next to the
/// tarballs live on the same host as the tarballs, so they add no trust and are never read.
#[derive(Debug)]
pub(crate) struct PinnedTelemtAsset {
    pub(crate) arch: &'static str,
    pub(crate) libc: &'static str,
    pub(crate) asset: &'static str,
    /// SHA-256 of the downloaded `.tar.gz`.
    pub(crate) tarball_sha256: &'static str,
    /// SHA-256 of the extracted `telemt` executable.
    pub(crate) binary_sha256: &'static str,
}

/// Digests measured by downloading each 3.5.17 tarball and hashing it (tarball listed with
/// `tar -t`, never executed). x86_64-v3 builds stay unused: they need AVX2/BMI2 detection.
const PINNED_TELEMT_ASSETS: [PinnedTelemtAsset; 4] = [
    PinnedTelemtAsset {
        arch: "x86_64",
        libc: "gnu",
        asset: "telemt-x86_64-linux-gnu.tar.gz",
        tarball_sha256: "0570762ddcd79530d666b09e955b955bb52c9e134cc8b8ed1a0f50ad28d58a0e",
        binary_sha256: "e8ff277bbb8ec4676d6264e593fe2a0d255facec8f1cb305e357a3859198ffd4",
    },
    PinnedTelemtAsset {
        arch: "x86_64",
        libc: "musl",
        asset: "telemt-x86_64-linux-musl.tar.gz",
        tarball_sha256: "f1591635849e0aad31f147692b21726da2f49499aae3ece79f8760c92925133a",
        binary_sha256: "b73bc1275da2e7f136a7c8df2da6e9692d1feefdaa649f2622cd207d742f6f60",
    },
    PinnedTelemtAsset {
        arch: "aarch64",
        libc: "gnu",
        asset: "telemt-aarch64-linux-gnu.tar.gz",
        tarball_sha256: "f0d3d06d029f2b21dc66a44069bcc7bd20d32fcb34b5867c5250cee647785de6",
        binary_sha256: "e5ca8befdc1428fcd66537ef04f3a95e5f278ebf3c3dd0d0909ce25a390f502b",
    },
    PinnedTelemtAsset {
        arch: "aarch64",
        libc: "musl",
        asset: "telemt-aarch64-linux-musl.tar.gz",
        tarball_sha256: "c80b0159b41cf410b2a87cf62676d67a16a537bd7207602b60dd9ce56e14d1f6",
        binary_sha256: "68b108a2c262d847ee2ec63aecb5fec332cf07d1c7574334ee2ba6dcfe6f185c",
    },
];

/// Exact-match lookup in the pinned table. An unknown pair is an error, never a fallback to
/// another architecture's binary (D-01).
pub(crate) fn pinned_telemt_asset(
    arch: &str,
    libc: &str,
) -> Result<&'static PinnedTelemtAsset, String> {
    let table: &'static [PinnedTelemtAsset; 4] = &PINNED_TELEMT_ASSETS;
    table
        .iter()
        .find(|a| a.arch == arch && a.libc == libc)
        .ok_or_else(|| "TELEMT_UNSUPPORTED_ARCH".to_string())
}

/// Map a `uname -m` value to a pinned architecture name; `None` for anything else.
pub(crate) fn classify_arch(uname: &str) -> Option<&'static str> {
    match uname.trim() {
        "x86_64" | "amd64" => Some("x86_64"),
        "aarch64" | "arm64" => Some("aarch64"),
        _ => None,
    }
}

/// `musl` when the libc probe printed it, otherwise `gnu`.
pub(crate) fn classify_libc(ldd_probe: &str) -> &'static str {
    if ldd_probe.trim() == "musl" {
        "musl"
    } else {
        "gnu"
    }
}

/// True for a staging folder name made by [`new_stage_path`]:
/// `/tmp/tt-telemt.` followed by six alphanumeric characters.
fn is_valid_stage_path(path: &str) -> bool {
    path.strip_prefix("/tmp/tt-telemt.").is_some_and(|suffix| {
        suffix.len() == 6 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// Script that downloads the pinned tarball into a private folder and verifies it. `stage` is
/// the folder name from [`new_stage_path`]; the script creates it with `mkdir -m 0700` and
/// fails when it already exists, so a predictable or reused path is never written into.
///
/// Nothing outside that folder is touched: no service is stopped and nothing is written
/// under `/bin`, `/etc` or `/opt`. Both the tarball and the extracted binary must match
/// the digests embedded in the app; on a mismatch the folder is removed and the script
/// prints `TELEMT_HASH_MISMATCH`. Every value interpolated here comes from the pinned
/// table, the version constant or the caller's random heredoc delimiter, never from
/// server output. The downloaded binary is never executed.
pub(crate) fn build_telemt_stage_script(
    sudo: &str,
    asset: &PinnedTelemtAsset,
    delim: &str,
    stage: &str,
) -> String {
    let url = format!(
        "https://github.com/telemt/telemt/releases/download/{TELEMT_PIN_VERSION}/{}",
        asset.asset
    );
    let fail_download = r#"{ rm -rf "$STAGE"; echo TELEMT_DOWNLOAD_FAILED; exit 1; }"#;
    let fail_hash = r#"{ rm -rf "$STAGE"; echo TELEMT_HASH_MISMATCH; exit 1; }"#;
    let lines = [
        format!("{sudo}bash <<'{delim}'"),
        "set -e".to_string(),
        format!(r#"STAGE="{stage}""#),
        r#"mkdir -m 0700 "$STAGE""#.to_string(),
        format!(r#"URL="{url}""#),
        // Bounded download: an unreachable or slow github fails fast instead of hanging.
        format!(
            r#"curl -fsSL --connect-timeout 20 --max-time 120 -o "$STAGE/a.tar.gz" "$URL" || wget -q --timeout=20 --tries=2 -O "$STAGE/a.tar.gz" "$URL" || {fail_download}"#
        ),
        format!(
            r#"echo "{}  $STAGE/a.tar.gz" | sha256sum -c - >/dev/null 2>&1 || {fail_hash}"#,
            asset.tarball_sha256
        ),
        format!(r#"tar -xzf "$STAGE/a.tar.gz" -C "$STAGE" telemt || {fail_download}"#),
        format!(r#"[ -f "$STAGE/telemt" ] && [ ! -L "$STAGE/telemt" ] || {fail_download}"#),
        format!(
            r#"echo "{}  $STAGE/telemt" | sha256sum -c - >/dev/null 2>&1 || {fail_hash}"#,
            asset.binary_sha256
        ),
        r#"rm -f "$STAGE/a.tar.gz""#.to_string(),
        r#"chmod 0755 "$STAGE/telemt""#.to_string(),
        r#"echo "STAGE_OK $STAGE""#.to_string(),
    ];
    format!("{}\n{delim}", lines.join("\n"))
}

/// Read the staging folder out of the stage script's output.
///
/// `TELEMT_HASH_MISMATCH` wins over everything. Otherwise one well-formed
/// `STAGE_OK <path>` line is required; the path is whitelisted so server output can never
/// carry a shell fragment into the later `install` and `rm` commands.
pub(crate) fn parse_stage_output(out: &str) -> Result<String, String> {
    if out.contains("TELEMT_HASH_MISMATCH") {
        return Err("TELEMT_HASH_MISMATCH".into());
    }
    out.lines()
        .filter_map(|line| line.trim().strip_prefix("STAGE_OK "))
        .map(str::trim)
        .find(|path| is_valid_stage_path(path))
        .map(str::to_string)
        .ok_or_else(|| "TELEMT_DOWNLOAD_FAILED".to_string())
}

/// Move the verified binary from the staging folder to `/bin/telemt` and remove the folder.
/// `stage` must already have passed [`parse_stage_output`].
pub(crate) fn build_telemt_install_from_stage(sudo: &str, stage: &str) -> String {
    format!(
        r#"{sudo}install -m 0755 -o root -g root "{stage}/telemt" /bin/telemt && {sudo}rm -rf "{stage}" && echo INSTALL_BIN_OK"#
    )
}

/// Remove a leftover staging folder. `stage` must already have passed [`parse_stage_output`].
pub(crate) fn build_stage_cleanup(sudo: &str, stage: &str) -> String {
    format!(r#"{sudo}rm -rf "{stage}""#)
}

/// Download and verify the pinned telemt into the private staging folder `stage` (a name from
/// [`new_stage_path`]) on the server. Returns the staging path; any failure leaves the server
/// unchanged.
async fn stage_telemt(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
    asset: &PinnedTelemtAsset,
    stage: &str,
) -> Result<String, String> {
    if !is_valid_stage_path(stage) {
        return Err("TELEMT_DOWNLOAD_FAILED".into());
    }
    let delim = format!("DL_EOF_{}", uuid::Uuid::new_v4().simple());
    let cmd = build_telemt_stage_script(sudo, asset, &delim, stage);
    let (out, _) = exec_command(handle, app, &cmd).await?;
    let parsed = parse_stage_output(&out)?;
    if parsed != stage {
        return Err("TELEMT_DOWNLOAD_FAILED".into());
    }
    Ok(parsed)
}

/// Place the staged, already verified binary at `/bin/telemt`.
async fn install_telemt_from_stage(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
    stage: &str,
) -> Result<(), String> {
    if !is_valid_stage_path(stage) {
        return Err("TELEMT_DOWNLOAD_FAILED".into());
    }
    let (out, _) = exec_command(handle, app, &build_telemt_install_from_stage(sudo, stage)).await?;
    if !out.contains("INSTALL_BIN_OK") {
        return Err("TELEMT_DOWNLOAD_FAILED".into());
    }
    Ok(())
}

/// Plain Russian line for the progress list when staging fails. Every staging failure
/// leaves the server as it was, and the line says so.
fn stage_failure_message(code: &str) -> &'static str {
    match code {
        "TELEMT_HASH_MISMATCH" => "Файл прокси не прошёл проверку подлинности. Сервер не изменён",
        "TELEMT_UNSUPPORTED_ARCH" => {
            "Этот тип сервера пока не поддерживается для MTProto. Сервер не изменён"
        }
        _ => "Не удалось скачать прокси. Сервер не изменён",
    }
}

/// Phase 17.1 — detect remote architecture (`uname -m`) and libc flavor
/// (`musl` if `ldd --version` mentions musl, else `gnu`).
///
/// D-01: an architecture outside the pinned table is `Err("TELEMT_UNSUPPORTED_ARCH")`.
/// The former fallback to x86_64 would install a wrong-architecture binary. Per researcher
/// §Pitfall 6 we deliberately do NOT detect x86_64-v3 (AVX2+BMI2): the basic x86_64
/// variant works on all hardware.
async fn detect_arch_and_libc(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
) -> Result<(&'static str, &'static str), String> {
    let (uname_out, _) = exec_command(handle, app, "uname -m")
        .await
        .unwrap_or_default();
    let arch = classify_arch(&uname_out).ok_or_else(|| "TELEMT_UNSUPPORTED_ARCH".to_string())?;

    let (libc_out, _) = exec_command(
        handle,
        app,
        "ldd --version 2>&1 | grep -iq musl && echo musl || echo gnu",
    )
    .await
    .unwrap_or_default();

    Ok((arch, classify_libc(&libc_out)))
}

/// Phase 17.1 — resolve `tls_domain` через hostname-resolution chain.
///
/// Source pattern: `server_config.rs:456-477` (deeplink export Phase 14).
///
/// 1. `grep -oP 'hostname\s*=\s*"\K[^"]+' /opt/trusttunnel/hosts.toml | head -1`
///    → если результат непустой И `!= "trusttunnel.local"` → use as-is.
/// 2. Иначе fallback на `fallback_host` (`params.host` — IP или domain user typed для SSH).
///
/// NO magic default (`petrovich.ru` etc.) — researcher §Open Q5, user confirmed
/// 2026-05-21 per CONTEXT.md D-2.2 option (a): для IP-only установок используем
/// IP-адрес, accepted tradeoff с weak DPI camouflage.
///
/// **S-02 critical:** последняя операция — `validate_tls_domain(&result)?`
/// перед embed в heredoc.
pub(crate) async fn read_trusttunnel_hostname_or_ip(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
    fallback_host: &str,
) -> Result<String, String> {
    // D-29 spirit: the hostname is read through the quiet exec so it never reaches the log
    // channel (the domain check and the install both pass through here).
    let _ = app;
    let (hostname_raw, _) = exec_command_quiet(
        handle,
        &format!(
            r#"{sudo}grep -oP 'hostname\s*=\s*"\K[^"]+' /opt/trusttunnel/hosts.toml 2>/dev/null | head -1"#
        ),
    )
    .await
    .unwrap_or_default();
    let endpoint_hostname = hostname_raw.trim();

    let resolved = if !endpoint_hostname.is_empty() && endpoint_hostname != "trusttunnel.local" {
        endpoint_hostname.to_string()
    } else {
        fallback_host.trim().to_string()
    };

    // S-02 — char-whitelist validation BEFORE embedding в shell heredoc body.
    validate_tls_domain(&resolved)?;

    Ok(resolved)
}

// ═══════════════════════════════════════════════════════════════
//   mtproto_check_domain — does the Fake-TLS domain work for iPhone? (Phase 39, D-05)
// ═══════════════════════════════════════════════════════════════

/// What the check does with a domain: probe it, or skip it because it is an IP address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DomainCheckTarget {
    Probe,
    IpSkip,
}

/// Validate a domain and decide whether it can be probed. An IP address is never probed: with
/// no SNI the endpoint stalls (cert_probe.rs FIX-M).
pub(crate) fn domain_check_target(domain: &str) -> Result<DomainCheckTarget, String> {
    // T-39-44: the whitelist runs before the name reaches a probe or an install heredoc.
    validate_tls_domain(domain)?;
    // validate_tls_domain admits only [A-Za-z0-9.-], so an all-digits-and-dots name is IPv4.
    if domain.chars().all(|c| c.is_ascii_digit() || c == '.') {
        Ok(DomainCheckTarget::IpSkip)
    } else {
        Ok(DomainCheckTarget::Probe)
    }
}

/// Answer of `mtproto_check_domain`. `suggested_domain` is only meaningful when `result` is
/// not `supported`; it is filled anyway so the UI never has to handle a missing value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DomainCheck {
    pub domain: String,
    /// `"supported"` | `"unsupported"` | `"unknown"`.
    pub result: String,
    #[serde(rename = "suggestedDomain")]
    pub suggested_domain: String,
    #[serde(rename = "isIp")]
    pub is_ip: bool,
}

/// Assemble the answer. `probe` is `None` when the domain is an IP address and was not probed.
pub(crate) fn build_domain_check(
    domain: &str,
    probe: Option<MlkemProbe>,
    suggested: &str,
) -> DomainCheck {
    // An IP address is reported as unsupported with a flag (A-E5): the UI preselects the
    // suggested domain and the user may still keep the IP.
    let (result, is_ip) = match probe {
        Some(MlkemProbe::Supported) => ("supported", false),
        Some(MlkemProbe::Unsupported) => ("unsupported", false),
        Some(MlkemProbe::Unknown) => ("unknown", false),
        None => ("unsupported", true),
    };
    DomainCheck {
        domain: domain.to_string(),
        result: result.to_string(),
        suggested_domain: suggested.to_string(),
        is_ip,
    }
}

/// Time one probe may take (TCP connect and handshake together).
const DOMAIN_PROBE_CAP: Duration = Duration::from_secs(4);

/// The first supported domain of the live-checked suggestions, in list order; the first list
/// entry when none answered (a network hiccup must not leave the user without a suggestion).
fn pick_suggested<'a>(results: &[(&'a str, MlkemProbe)]) -> &'a str {
    results
        .iter()
        .find(|(_, probe)| *probe == MlkemProbe::Supported)
        .map(|(domain, _)| *domain)
        .unwrap_or(SUGGESTED_FAKE_TLS_DOMAINS[0])
}

/// Check the Fake-TLS domain of the proxy for X25519MLKEM768.
///
/// The domain is the one the proxy already uses (`tls_domain` of its `telemt.toml`), or, for a
/// new install, the one the install would use. The proxy is never changed here. The domain is
/// never written to the log: the config is read through the quiet exec and nothing below logs.
pub async fn mtproto_check_domain(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    host: &str,
) -> Result<DomainCheck, String> {
    let sudo = detect_sudo(handle, app).await;

    // ─── Which domain is checked ───────────────────────────────
    let (toml_out, _) = exec_command_quiet(
        handle,
        &format!("{sudo}cat /etc/telemt/telemt.toml 2>/dev/null || echo ''"),
    )
    .await?;
    let domain = match parse_telemt_tls_domain_from_toml(&toml_out) {
        Some(domain) => domain,
        None => read_trusttunnel_hostname_or_ip(handle, app, sudo, host).await?,
    };

    // ─── Probe (IP addresses are not probed) ───────────────────
    let probe = match domain_check_target(&domain)? {
        DomainCheckTarget::IpSkip => None,
        DomainCheckTarget::Probe => Some(probe_x25519mlkem768(&domain, DOMAIN_PROBE_CAP).await),
    };

    // ─── Suggestion, re-checked live (only when this domain will not do) ───
    // The three popular domains are probed at the same time with the same cap, so the whole
    // check stays within 8 s. A supported domain needs no suggestion and sends nothing to the
    // public sites (T-39-46).
    let suggested = if probe == Some(MlkemProbe::Supported) {
        SUGGESTED_FAKE_TLS_DOMAINS[0]
    } else {
        let (first, second, third) = tokio::join!(
            probe_x25519mlkem768(SUGGESTED_FAKE_TLS_DOMAINS[0], DOMAIN_PROBE_CAP),
            probe_x25519mlkem768(SUGGESTED_FAKE_TLS_DOMAINS[1], DOMAIN_PROBE_CAP),
            probe_x25519mlkem768(SUGGESTED_FAKE_TLS_DOMAINS[2], DOMAIN_PROBE_CAP),
        );
        pick_suggested(&[
            (SUGGESTED_FAKE_TLS_DOMAINS[0], first),
            (SUGGESTED_FAKE_TLS_DOMAINS[1], second),
            (SUGGESTED_FAKE_TLS_DOMAINS[2], third),
        ])
    };
    Ok(build_domain_check(&domain, probe, suggested))
}

/// Phase 17.1 — preflight cleanup before fresh install: stop our own zombies
/// (previous telemt process from a crashed install attempt) + wait для port release.
///
/// Modeled on Phase 17 preflight pattern (server_mtproto.rs:179-192 в текущей
/// MTProxy реализации). Errors silenced (`|| true`) — preflight must NEVER
/// abort a fresh install. Best-effort.
async fn telemt_preflight_cleanup(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
    port: u16,
) {
    let cmd = build_telemt_preflight_cleanup(sudo, port);
    exec_command(handle, app, &cmd).await.ok();
}

/// The preflight command text. It runs as the plain SSH exec command, so the server's shell
/// holds this whole text in its own command line: a `pkill -f` pattern naming `/bin/telemt`
/// would match that shell and end it at the kill (exit 143), and the port wait after it would
/// never run (G-39-36b class). The stray is killed by exact process name instead.
fn build_telemt_preflight_cleanup(sudo: &str, port: u16) -> String {
    format!(
        "{sudo}systemctl stop telemt 2>/dev/null; \
         {sudo}systemctl disable telemt 2>/dev/null; \
         {sudo}pkill -x telemt 2>/dev/null; \
         for i in 1 2 3 4 5; do \
           {sudo}ss -tlnp 2>/dev/null | grep -q ':{port} ' || break; \
           sleep 1; \
         done; \
         true"
    )
}

/// Remove the official MTProxy, verify it is gone, and close its firewall rule (D-3.7, G-39-36b).
///
/// Reads the old `PORT=` from `/etc/mtproxy.env` first (the removal deletes the file), runs the
/// self-safe removal, and then looks again with the legacy probe instead of trusting the
/// script. Returns whether nothing is left; a leftover is one sanitized warning line (no path,
/// no secret) in the deploy log, because the caller's own work does not depend on it and the
/// next uninstall repeats the cleanup. The ufw rule goes by number with the SSH-port guard
/// (Phase 17 fix-marathon pattern: `ufw delete allow N/tcp` silently failed for rules with
/// comment metadata).
async fn cleanup_legacy_mtproxy(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
    // H-04: the active SSH port so the legacy-port ufw cleanup can never enumerate the
    // SSH allow-rule (a legacy `PORT=443` substring-colliding with an `8443` SSH line).
    ssh_port: u16,
) -> Result<bool, String> {
    // 1) Read old port for firewall cleanup.
    let (port_out, _) = exec_command(
        handle,
        app,
        r#"grep -oP 'PORT=\K\d+' /etc/mtproxy.env 2>/dev/null || echo 0"#,
    )
    .await
    .unwrap_or_default();
    let old_port: u16 = port_out.trim().parse().unwrap_or(0);

    // 2) Self-safe removal, then verify with a fresh look. A failed probe is "not verified".
    exec_command_quiet(handle, &build_legacy_mtproxy_removal(sudo))
        .await
        .ok();
    let gone = match exec_command_quiet(handle, &build_legacy_mtproxy_probe(sudo)).await {
        Ok((out, _)) => !parse_legacy_mtproxy_probe(&out).present,
        Err(_) => false,
    };
    if !gone {
        emit_log(
            app,
            "warn",
            "legacy MTProxy: some leftovers remain after the removal; the next uninstall repeats the cleanup",
        );
    }

    // 3) ufw cleanup-by-number если знаем старый порт (H-04-hardened via the shared
    //    builder — anchored port match + SACRED-SSH-port exclusion + `ufw --force delete`).
    if old_port > 0 {
        let delim = format!("UFWLEG_EOF_{}", uuid::Uuid::new_v4().simple());
        let ufw_cmd = format!(
            "{sudo}bash <<'{delim}'\n{block}true\n{delim}",
            sudo = sudo,
            delim = delim,
            block = build_ufw_delete_by_number(sudo, old_port, ssh_port),
        );
        exec_command(handle, app, &ufw_cmd).await.ok();
    }

    Ok(gone)
}

/// Phase 17.1 — create `telemt` system user + group, prepare `/etc/telemt`
/// и `/opt/telemt` directories.
///
/// Idempotent — `getent passwd telemt` skip path для re-installs. Per
/// researcher §Pitfall 8: user create MUST precede chown of /etc/telemt,
/// иначе `chown root:telemt` fails with `invalid user`.
async fn create_telemt_user(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
) -> Result<(), String> {
    let cmd = format!(
        "{sudo}bash -c 'getent passwd telemt >/dev/null 2>&1 || useradd -d /opt/telemt -m -r -U telemt; \
         mkdir -p /etc/telemt && mkdir -p /opt/telemt && \
         chown -R telemt:telemt /etc/telemt /opt/telemt && \
         echo USER_OK'"
    );
    let (out, _) = exec_command(handle, app, &cmd).await?;
    if !out.contains("USER_OK") {
        return Err("TELEMT_USER_CREATE_FAILED".into());
    }
    Ok(())
}

/// Write a complete telemt.toml text through the quiet exec. The text can carry other users'
/// secrets, so neither the command nor its output ever reaches the log channel (D-29); the script
/// prints only `CONFIG_OK`. The caller has checked the port, the secret and the domain in it.
async fn write_telemt_config_text(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
    text: &str,
) -> Result<(), String> {
    let cmd = build_config_write_command(sudo, text);
    let (out, _) = exec_command_quiet(handle, &cmd).await?;
    if !out.contains("CONFIG_OK") {
        return Err("TELEMT_CONFIG_WRITE_FAILED".into());
    }
    Ok(())
}

/// Phase 17.1 — write `/etc/systemd/system/telemt.service` + daemon-reload + enable.
///
/// Static content из Plan 01 `render_telemt_systemd_unit()` — Restart=on-failure
/// (NOT always — Pitfall 4 trap avoided), User=telemt, NoNewPrivileges=true,
/// CAP_NET_BIND_SERVICE + CAP_NET_ADMIN. UUID heredoc per S-04 invariant
/// (although static content not strictly required — uniformity с config write).
///
/// `drop_foreign_dropins` (G-39-12) removes `/etc/systemd/system/telemt.service.d` in the same
/// root script, before the unit is written, so an override a replaced proxy left there never
/// applies to the app's unit. A swap over a foreign proxy passes `true` (the backup already holds
/// the folder, and a failed swap puts it back). A plain install and the upgrade of the app's own
/// proxy pass `false` and leave the folder alone: nothing in it came from a replaced proxy, so it
/// is the administrator's, and the upgrade's backup is deleted when it succeeds (R4-1).
async fn install_telemt_systemd_unit(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
    drop_foreign_dropins: bool,
) -> Result<(), String> {
    let unit_content = render_telemt_systemd_unit();
    let dropins = if drop_foreign_dropins {
        "rm -rf /etc/systemd/system/telemt.service.d\n"
    } else {
        ""
    };
    let outer = format!("UNIT_OUTER_{}", uuid::Uuid::new_v4().simple());
    let inner = format!("UNIT_INNER_{}", uuid::Uuid::new_v4().simple());
    let cmd = format!(
        "{sudo}bash <<'{outer}'\n\
{dropins}\
cat > /etc/systemd/system/telemt.service <<'{inner}'\n\
{content}\n\
{inner}\n\
chmod 644 /etc/systemd/system/telemt.service\n\
systemctl daemon-reload\n\
systemctl enable telemt\n\
echo UNIT_OK\n\
{outer}",
        sudo = sudo,
        dropins = dropins,
        outer = outer,
        inner = inner,
        content = unit_content,
    );
    let (out, _) = exec_command(handle, app, &cmd).await?;
    if !out.contains("UNIT_OK") {
        return Err("TELEMT_UNIT_INSTALL_FAILED".into());
    }
    Ok(())
}

/// Phase 17.1 — `systemctl start telemt` + retry-loop 6×1s до `is-active`.
///
/// Per researcher §Service Startup Timing — telemt cold start ~200-500ms
/// (Rust+Tokio fast), TLS emulation init (`tls_fetch` HTTPS request) ~1-5s.
/// Typical total: 1-3s, max ~6s. Reuse Phase 17 pattern (6×1s) unchanged.
///
/// Returns `Ok(true)` если service active в 6s window, иначе `Ok(false)`.
async fn start_telemt_and_wait(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
) -> Result<bool, String> {
    // Post-UAT 2026-05-21: `systemctl start` is a NO-OP if telemt already
    // running — old config (port/secret/tls_domain) stays in memory, new
    // /etc/telemt/telemt.toml не подхватывается (inotify hot-reload does not
    // re-bind socket для смены порта). Используем `restart` чтобы pipeline
    // повторного install реально применил новый config.
    exec_command(handle, app, &format!("{sudo}systemctl restart telemt")).await?;
    for attempt in 0..6 {
        let (out, _) =
            exec_command(handle, app, &format!("{sudo}systemctl is-active telemt")).await?;
        if out.trim() == "active" {
            return Ok(true);
        }
        if attempt < 5 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    Ok(false)
}

/// Written with the rule of the proxy, and the proof that a rule is ours when it goes away.
pub(crate) const UFW_COMMENT: &str = "TrustTunnel MTProto";

/// `ufw allow` for the port of the proxy. A rule that is there stays one rule, and a server
/// without ufw has nothing to open.
pub(super) fn build_telemt_firewall_open(sudo: &str, port: u16) -> String {
    format!("{sudo}ufw allow {port}/tcp comment '{UFW_COMMENT}' 2>/dev/null || true; echo FW_OK")
}

/// Phase 17.1 — `ufw allow {port}/tcp` (idempotent через ufw native deduplication).
///
/// Best-effort — ufw может отсутствовать (acceptable per researcher §Environment
/// Availability). `|| true` swallows missing-command exit code.
pub(crate) async fn open_telemt_firewall(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
    port: u16,
) -> Result<(), String> {
    exec_command(handle, app, &build_telemt_firewall_open(sudo, port)).await?;
    Ok(())
}

/// Phase 17.1 post-UAT — true когда `target_host` похож на FQDN (домен), а не
/// на IPv4/IPv6 адрес. Используется в `fetch_proxy_link` чтобы решить — стоит
/// ли переписать `server=IP` на `server=domain` в извлечённой ссылке.
///
/// Logic:
/// - пусто → false
/// - содержит `:` (IPv6) → false
/// - все символы `[0-9.]` (IPv4) → false
/// - содержит `.` (типа `example.com`) → true
/// - иначе → false (одиночные имена типа `localhost`)
fn looks_like_hostname(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.contains(':') {
        return false;
    }
    if s.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return false;
    }
    s.contains('.')
}

/// Phase 17.1 post-UAT — переписать `server=<old>` на `server=<new_server>` в
/// `tg://proxy?...` ссылке. Используется чтобы показать домен Let's Encrypt
/// вместо raw IP (UX improvement) — telemt by-design отдаёт IP, но если у
/// сервера есть FQDN — лучше показывать его.
///
/// `secret` query param не трогается — он содержит hex-encoded tls_domain
/// независимо от server поля.
fn rewrite_link_server(link: &str, new_server: &str) -> String {
    if let Some(server_start) = link.find("server=") {
        let value_start = server_start + "server=".len();
        let after = &link[value_start..];
        // Server value ends at `&` (следующий query param) или конец строки.
        let value_end = after.find('&').unwrap_or(after.len());
        return format!(
            "{}server={}{}",
            &link[..server_start],
            new_server,
            &after[value_end..]
        );
    }
    link.to_string()
}

/// Item 14 (30.1 milestone review) — substitute the issued domain into a `tg://proxy`
/// link, when there IS one.
///
/// `rewrite_link_server` and `looks_like_hostname` above have existed since Phase 17.1
/// and were called from nothing but their own unit tests: `fetch_proxy_link` took the
/// target host as `_target_host` and dropped it on the floor, so the Telegram link always
/// carried the raw IP while the function's own doc comment promised the domain. This is
/// the missing wire, not new logic.
///
/// The `looks_like_hostname` guard is what keeps the promise honest in the other
/// direction: with no domain, an IP, or a single-label name, the link comes back exactly
/// as telemt produced it. The rewrite may substitute a real FQDN and may never invent one.
fn apply_host_rewrite(link: String, target_host: Option<&str>) -> String {
    match target_host {
        Some(host) if looks_like_hostname(host) => rewrite_link_server(&link, host),
        _ => link,
    }
}

/// The Fake-TLS domain, but only when it is this server's own name (`own`, read back from the
/// server). Any other domain is borrowed: the proxy only pretends to be that site, and a link that
/// names it would send Telegram to the site itself instead of the proxy.
fn own_link_host<'a>(tls_domain: Option<&'a str>, own: &str) -> Option<&'a str> {
    tls_domain.filter(|domain| !domain.is_empty() && domain.eq_ignore_ascii_case(own))
}

/// Item 16 (30.1 milestone review) — the secret the status payload is allowed to carry.
///
/// `managed_by_us` was computed and then never consulted, so a status refresh against a
/// telemt instance the app did NOT install returned that admin's proxy secret over IPC
/// into the webview. The D-29 note beside the `telemt.toml` read in `mtproto_get_status`
/// records that this very leak was closed on the LOG channel (the read was moved to the
/// non-echoing `exec_command_quiet`); the IPC channel was the other half and stayed open.
///
/// Only the secret is withheld — every other field is unchanged, so the front end can
/// still distinguish «installed, ours» / «installed, foreign» / «not installed».
fn status_secret_for_owner(secret: String, managed_by_us: bool) -> String {
    if managed_by_us {
        secret
    } else {
        String::new()
    }
}

/// Phase 17.1 — fetch `tg://proxy?...` link via primary API path, fallback journalctl.
///
/// Per researcher §Code Examples 4-5 + D-1.9. PRIMARY: `curl 127.0.0.1:9091/v1/users`
/// + serde JSON parse (Plan 01 `parse_proxy_link_from_api_json`). FALLBACK:
///   `journalctl -u telemt -n 200` + reverse-iterate substring search (Plan 01
///   `parse_proxy_link_from_journalctl`).
///
/// **Post-UAT fix (2026-05-21):**
/// - Telemt сразу после `systemctl start` отдаёт ссылку с placeholder'ами
///   (`server=0.0.0.0`, `server=[::]`, `server=::`) пока IP detection не
///   завершилась (Telegram backend ping ~5-30 сек на медленных сетях). Оба
///   parser'а отфильтровывают placeholder ссылки → возвращают None. Этот
///   helper делает retry-loop до 60×500ms = 30 сек, проверяя поочерёдно
///   API + journalctl.
/// - Если `tls_domain` is the server's own FQDN (домен Let's Encrypt) — переписываем
///   `server=IP` на `server=domain` для UX (короче, переживёт смену IP). A borrowed domain
///   leaves the address in the link (`own_link_host`).
///   Item 14 (30.1 milestone review): этот пункт ОПИСЫВАЛ поведение, которого у функции
///   не было — параметр звался `_target_host` и игнорировался, ссылка всегда несла raw IP.
///   Теперь оба return-пути (API + journalctl) проходят через `apply_host_rewrite`, так что
///   комментарий и код наконец совпадают.
///
/// Returns empty string если за 30 сек так и не появилась НЕ-placeholder ссылка.
/// Frontend useMtProtoState делает background polling каждые 3 сек и подтянет
/// ссылку когда она в итоге появится.
async fn fetch_proxy_link(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
    tls_domain: Option<&str>,
    host: &str,
    expected_port: Option<u16>,
) -> String {
    let own_name = match tls_domain {
        Some(_) => read_trusttunnel_hostname_or_ip(handle, app, sudo, host)
            .await
            .unwrap_or_default(),
        None => String::new(),
    };
    let target_host = own_link_host(tls_domain, &own_name);

    // Post-UAT 2026-05-21: двухуровневый фильтр stale ссылок.
    // (1) `expected_port` — отсекает ссылки с другим port'ом.
    // (2) `--since "@<systemd_active_timestamp>"` — отсекает записи journal
    //     из ПРЕДЫДУЩИХ запусков сервиса (uninstall чистит /etc/telemt/,
    //     но не system journal). Берём timestamp когда telemt стал active.
    //
    // Если переустанавливаем с тем же port'ом — timestamp filter всё равно
    // различает старые и новые ссылки. Belt-and-suspenders defence.

    // Get telemt ActiveEnterTimestamp как Unix epoch. Если получить не вышло —
    // journalctl команда выполнится без --since (fallback на port-only фильтр).
    let since_epoch: String = {
        let (raw, _) = exec_command(
            handle,
            app,
            &format!(
                "{sudo}systemctl show telemt --property=ActiveEnterTimestamp --value 2>/dev/null"
            ),
        )
        .await
        .unwrap_or_default();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            String::new()
        } else {
            // Format example: "Thu 2026-05-21 14:57:10 UTC". Convert → Unix epoch.
            let (epoch, _) = exec_command(
                handle,
                app,
                &format!("{sudo}date -d \"{ts}\" +%s 2>/dev/null", ts = trimmed),
            )
            .await
            .unwrap_or_default();
            epoch.trim().to_string()
        }
    };
    let journal_since_arg =
        if since_epoch.chars().all(|c| c.is_ascii_digit()) && !since_epoch.is_empty() {
            format!(" --since '@{}'", since_epoch)
        } else {
            String::new()
        };

    // Retry loop: telemt admin API + journalctl могут отдавать placeholder
    // server в первые 5-30 секунд после старта (IP detection через Telegram
    // backend ping медленный на slow networks / медленных DC). Парсеры
    // фильтруют placeholder'ы + не-target port → возвращают None. Ждём до 30 сек.
    for attempt in 0..60 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }

        // Primary: telemt admin API.
        // C-01 residual (2026-07-08 review): the /v1/users JSON and the journalctl
        // fallback below both embed the proxy link, which carries the MTProto secret
        // (`secret=ee<hex>…`). The echoing exec_command emits every stdout line to the
        // deploy-log channel, and sanitize() only redacts `key = value` assignment lines
        // — NOT a URL-embedded secret. Use the non-echoing quiet variant so the secret
        // never reaches the log; the parsed link is still returned to the UI (where it is
        // meant to be shown/copied/shared). Closes the last same-value D-29 path (all paths).
        let (api_out, _) = exec_command_quiet(
            handle,
            &format!("{sudo}curl -fsS -m 5 http://127.0.0.1:9091/v1/users 2>/dev/null"),
        )
        .await
        .unwrap_or_default();
        if let Some(link) = parse_proxy_link_from_api_json_filtered(&api_out, expected_port) {
            return apply_host_rewrite(link, target_host);
        }

        // Fallback: journalctl. Filtered by --since (timestamp) + expected_port.
        // Quiet variant — same C-01 residual reason as the /v1/users read above: the
        // journal lines contain the secret-bearing proxy link; must not echo to the log.
        let (log_out, _) = exec_command_quiet(
            handle,
            &format!(
                "{sudo}journalctl -u telemt{since} -n 200 --no-pager -o cat 2>/dev/null",
                since = journal_since_arg
            ),
        )
        .await
        .unwrap_or_default();
        if let Some(link) = parse_proxy_link_from_journalctl_filtered(&log_out, expected_port) {
            return apply_host_rewrite(link, target_host);
        }
    }
    // 30 секунд retry'я telemt всё ещё не отдал НЕ-placeholder ссылку —
    // возвращаем пустую строку. UI покажет skeleton с «Получаем ссылку…» +
    // background polling в useMtProtoState каждые 3 сек подтянет когда telemt
    // в итоге определит real IP.
    String::new()
}

/// The telemt-only undo of steps 2-4 of an install: stop and disable the unit, remove the unit
/// file, the binary, `/etc/telemt`, `/opt/telemt` and the `telemt` user. The fix, the state
/// file, the ownership marker and the firewall rule are written only after the commit point,
/// so a run that failed before it never wrote them and they are not in this list. Best effort
/// (each step is silenced) and ends with a newline, so another script can follow it.
pub(crate) fn build_telemt_install_rollback(sudo: &str) -> String {
    format!(
        "{sudo}systemctl stop telemt 2>/dev/null || true; \
         {sudo}systemctl disable telemt 2>/dev/null || true; \
         {sudo}rm -f /etc/systemd/system/telemt.service 2>/dev/null; \
         {sudo}systemctl daemon-reload 2>/dev/null; \
         {sudo}rm -f /bin/telemt 2>/dev/null; \
         {sudo}rm -rf /etc/telemt /opt/telemt 2>/dev/null; \
         {sudo}userdel -r telemt 2>/dev/null || true; \
         true\n"
    )
}

/// Phase 17.1 — full rollback of a plain install (D-3.4).
///
/// Best-effort cleanup (errors silenced):
/// - stop + disable telemt service
/// - remove systemd unit file + daemon-reload
/// - remove `/bin/telemt` binary
/// - remove `/etc/telemt` + `/opt/telemt` directories
/// - remove `telemt` system user (`userdel -r` removes home dir)
/// - if `port_opt` provided — ufw delete-by-number for that port
///
/// Called only for a plain install that had already changed the server
/// (`install_rollback_allowed`); a reinstall or a replacement restores its copy of the previous
/// proxy instead. The session of the install may be what failed, so the cleanup opens another one
/// when it gets no answer, and hands it over for what the caller still has to do.
async fn rollback_telemt_install(
    app: &tauri::AppHandle,
    params: &SshParams,
    handle: &client::Handle<SshHandler>,
    sudo: &str,
    port_opt: Option<u16>,
) -> Option<client::Handle<SshHandler>> {
    // H-04: the active SSH port so an install-cancel rollback can never enumerate the
    // SSH allow-rule while cleaning up the (partial) telemt port rule.
    let ssh_port = params.port;
    let cleanup_cmd = build_telemt_install_rollback(sudo);
    let (_, fresh) = exec_on_any_session(app, params, handle, &cleanup_cmd).await;
    let handle = fresh.as_ref().unwrap_or(handle);

    if let Some(port) = port_opt {
        // H-04-hardened via the shared builder (anchored match + SSH-port exclusion +
        // `ufw --force delete`) — the Phase-17 form here could no-op (non-root) or, as
        // root, delete the SSH allow-rule on a substring collision.
        let delim = format!("UFWRB_EOF_{}", uuid::Uuid::new_v4().simple());
        let ufw_cmd = format!(
            "{sudo}bash <<'{delim}'\n{block}true\n{delim}",
            sudo = sudo,
            delim = delim,
            block = build_ufw_delete_by_number(sudo, port, ssh_port),
        );
        exec_command(handle, app, &ufw_cmd).await.ok();
    }

    fresh
}

/// Head of a failure code (`^[A-Z][A-Z0-9_]{2,63}$`) or `None`: the part before the first `|`.
/// Anything else, an error text from the SSH layer for example, is never passed on.
fn code_head(cause: &str) -> Option<&str> {
    let head = cause.split('|').next().unwrap_or("");
    let mut bytes = head.bytes();
    let shaped = (3..=64).contains(&head.len())
        && bytes.next().is_some_and(|b| b.is_ascii_uppercase())
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    shaped.then_some(head)
}

/// The error a failed swap (clean reinstall or foreign replacement) returns once the backup
/// was taken: `MTPROTO_SWAP_RESTORED|<cause>` when the previous proxy is running again,
/// `MTPROTO_SWAP_RESTORE_FAILED|<cause>` when it is not (the backup stays on the server).
/// Only the head of the cause travels on, never its text (D-29); a head that is not a plain
/// code becomes `unknown`.
pub(crate) fn swap_failure_code(cause: &str, restored: bool) -> String {
    let head = code_head(cause).unwrap_or("unknown");
    if restored {
        format!("MTPROTO_SWAP_RESTORED|{head}")
    } else {
        format!("MTPROTO_SWAP_RESTORE_FAILED|{head}")
    }
}

/// The error a failed replacement of the official MTProxy returns once the half-installed new
/// proxy is removed and MTProxy was started again (D-08): `MTPROTO_SWAP_RESTORED|<cause>` when
/// the probe reads it running, a restored cancel stays `MTPROTO_INSTALL_CANCELLED`, and
/// `MTPROTO_LEGACY_RESTORE_FAILED|<cause>` when it is not running. That code is not the swap
/// one: there is no copy of the old proxy on the server, its own files stayed. Only the head of
/// the cause travels on (D-29).
pub(crate) fn legacy_restore_failure_code(cause: &str, restored: bool) -> String {
    if restored {
        if cause == "MTPROTO_INSTALL_CANCELLED" {
            return cause.to_string();
        }
        return swap_failure_code(cause, true);
    }
    let head = code_head(cause).unwrap_or("unknown");
    format!("MTPROTO_LEGACY_RESTORE_FAILED|{head}")
}

/// Is the port held by a service other than the proxy being replaced? `ss_line` is the first
/// listener line for the port. The proxy itself (`telemt`, or the legacy `mtproto-proxy`) is
/// what the swap replaces, so it is not a conflict; a line without a visible process name is
/// left to the check after the old proxy has been stopped.
pub(crate) fn port_held_by_another_service(ss_line: &str) -> bool {
    extract_process_name_from_ss(ss_line)
        .is_some_and(|name| !matches!(name.as_str(), "telemt" | "mtproto-proxy"))
}

/// The port whose firewall rule the swap closes after the new proxy is active: the old port,
/// when it is known (not 0) and differs from the new one.
pub(crate) fn old_port_to_close(previous: Option<u16>, new_port: u16) -> Option<u16> {
    previous.filter(|&port| port != 0 && port != new_port)
}

/// A fresh staging folder name for one install run: `/tmp/tt-telemt.` and six random ASCII
/// alphanumerics, the shape [`is_valid_stage_path`] accepts. The app chooses it before the
/// download script runs, so a cancel during the download still knows what to remove.
fn new_stage_path() -> String {
    use rand::distributions::Alphanumeric;
    use rand::Rng;
    let suffix: String = rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(6)
        .map(char::from)
        .collect();
    format!("/tmp/tt-telemt.{suffix}")
}

/// May an install that did not come to its end run the destructive rollback (remove the binary,
/// config, unit and user)? Only a plain install, and only after it changed the server. A reinstall
/// or a foreign replacement had a working proxy before: its copy is restored instead.
///
/// A cancel always takes the install back. A failure does it when the app had no proxy here
/// (`had_own`): what is left without the ownership marker reads as a proxy of somebody else, and
/// the next try would be refused. An install over our own proxy leaves it for the next try.
pub(crate) fn install_rollback_allowed(
    cancelled: bool,
    had_own: bool,
    changed: bool,
    backup_and_restore: bool,
) -> bool {
    changed && !backup_and_restore && (cancelled || !had_own)
}

/// One `ss` listener line for the port, empty when nothing listens on it. It matches the
/// local-address column (the 4th) anchored at its end, so `:2096` never matches `:20960` and a
/// port that only appears in the peer column is not a listener (R2-MTP-IN-02).
fn build_port_listener_probe(sudo: &str, port: u16) -> String {
    format!(r#"{sudo}ss -tlnp 2>/dev/null | awk -v p=":{port}" '$4 ~ p"$" {{print $0}}' | head -1"#)
}

/// Did a quiet exec really run the command and exit 0? A dead session that closes its channel
/// without an exit status answers `Ok` with `-1`; that, a non-zero status and an error are all
/// "not done" (R2-MTP-WR-02), so a command that may never have run is never taken for success.
fn strict_exit_ok(result: &Result<(String, i32), String>) -> bool {
    matches!(result, Ok((_, 0)))
}

/// A new connection may need a few tries inside the window: the failure that sent us here can
/// be a dropped session.
const RESTORE_CONNECT_ATTEMPTS: u32 = 3;
const RESTORE_CONNECT_WINDOW_SECS: u64 = 30;

/// Open a new SSH session after the one that ran a swap may be gone: up to
/// [`RESTORE_CONNECT_ATTEMPTS`] tries inside [`RESTORE_CONNECT_WINDOW_SECS`] seconds. `None`
/// when none of them connected. Shared by the restore and by [`exec_on_any_session`], so there
/// is one bounded connect loop.
async fn open_fresh_session(
    app: &tauri::AppHandle,
    params: &SshParams,
) -> Option<client::Handle<SshHandler>> {
    let deadline = Instant::now() + Duration::from_secs(RESTORE_CONNECT_WINDOW_SECS);
    for attempt in 0..RESTORE_CONNECT_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if let Ok(Ok(handle)) =
            tokio::time::timeout(left, params.connect_with_app(app.clone())).await
        {
            return Some(handle);
        }
    }
    None
}

/// Run a command that must not be lost (a commit mark, a backup cleanup) over `handle`, and when
/// it does not exit 0 there run it once more over a freshly opened session. Returns whether one
/// attempt passed, and the fresh session when one was opened, so the caller sends its next
/// command over it. The command goes through the quiet exec and only its exit status is read,
/// so no output reaches a log (D-29). The commands used here are idempotent.
async fn exec_on_any_session(
    app: &tauri::AppHandle,
    params: &SshParams,
    handle: &client::Handle<SshHandler>,
    cmd: &str,
) -> (bool, Option<client::Handle<SshHandler>>) {
    if strict_exit_ok(&exec_command_quiet(handle, cmd).await) {
        return (true, None);
    }
    let Some(fresh) = open_fresh_session(app, params).await else {
        return (false, None);
    };
    let passed = strict_exit_ok(&exec_command_quiet(&fresh, cmd).await);
    (passed, Some(fresh))
}

/// Put the previous proxy back over a freshly opened SSH session. The session that ran the
/// install may be gone (reset connection, cancelled channel), so the restore never reuses it.
/// Returns whether the restore script reported `RESTORE_OK`, and the new session when one
/// opened, so the caller can finish its own cleanup over it. The script runs through the
/// quiet exec: it copies files on the server and prints only fixed tokens.
async fn restore_over_fresh_session(
    app: &tauri::AppHandle,
    params: &SshParams,
) -> (bool, Option<client::Handle<SshHandler>>) {
    let Some(handle) = open_fresh_session(app, params).await else {
        return (false, None);
    };
    let sudo = detect_sudo(&handle, app).await;
    let restored = match exec_command_quiet(&handle, &build_telemt_restore(sudo)).await {
        Ok((out, _)) => out.lines().any(|l| l.trim() == "RESTORE_OK"),
        Err(_) => false,
    };
    (restored, Some(handle))
}

/// What to do with a backup folder an earlier run left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeftoverAction {
    /// No folder: go on.
    Proceed,
    /// The change behind the folder had succeeded: delete the folder, never restore it.
    Delete,
    /// The change did not finish: put the last working proxy back first.
    Restore,
    /// The folder cannot be restored, or the proxy it would be restored over is working: move
    /// it aside and go on.
    SetAside,
    /// The probe gave no answer: stop, because a copy of the working proxy may exist.
    Stop,
}

/// Decide the action for a probe result (T-39-76, R2-MTP-WR-02, D-08). A committed folder is
/// only deleted. An unusable one is set aside whatever the proxy does, so it never blocks a
/// later run. A pending one is restored only when the live proxy is not settled: a copy that
/// is older than a working proxy must not be put back over it (the commit mark may simply have
/// been lost with a dropped session), so it is set aside instead. An unreadable probe stops the
/// run, because a copy of the working proxy may exist.
pub(crate) fn leftover_action(found: Option<LeftoverBackup>, live_settled: bool) -> LeftoverAction {
    match found {
        Some(LeftoverBackup::None) => LeftoverAction::Proceed,
        Some(LeftoverBackup::Committed) => LeftoverAction::Delete,
        Some(LeftoverBackup::Unusable) => LeftoverAction::SetAside,
        Some(LeftoverBackup::Pending) if live_settled => LeftoverAction::SetAside,
        Some(LeftoverBackup::Pending) => LeftoverAction::Restore,
        None => LeftoverAction::Stop,
    }
}

/// The longest the app waits for the fix apply script on a server (MTP-WR-07). This is a
/// product-side limit on a server command, not a pause between steps: the script bounds its own
/// apt calls (120 s and 180 s), so this fires only when the script hangs for another reason.
const FIX_APPLY_TIMEOUT: Duration = Duration::from_secs(330);

/// Run the fix apply script through the quiet exec and read its fixed output tokens. A wait
/// longer than [`FIX_APPLY_TIMEOUT`] and an exec error are both `Failed`, so the install, the
/// upgrade and the switch record `apply_failed` instead of waiting forever. The script text
/// carries no secret and its output is only parsed, never logged.
async fn run_fix_apply(handle: &client::Handle<SshHandler>, script: &str) -> FixApplyOutcome {
    match tokio::time::timeout(FIX_APPLY_TIMEOUT, exec_command_quiet(handle, script)).await {
        Ok(Ok((out, _))) => parse_fix_apply_output(&out),
        Ok(Err(_)) | Err(_) => FixApplyOutcome::Failed,
    }
}

/// Move what an older build left in the VPN protocol folder into the MTProto home before a swap
/// settles or takes a backup (MTP-WR-08, D-11), so the state and the fix rules the backup keeps
/// are the ones a restore must put back. Best effort: `false` means a step did not finish, and
/// the swap goes on with what is there (the readers accept both places). It runs through the
/// quiet exec and trusts only the fixed token.
async fn migrate_mtproto_home(handle: &client::Handle<SshHandler>, sudo: &str) -> bool {
    match exec_command_quiet(handle, &build_mtproto_home_migration_command(sudo)).await {
        Ok((out, _)) => parse_mtproto_home_migration(&out),
        Err(_) => false,
    }
}

/// The longest the app waits for the server-side settle check. The check takes about five
/// seconds for a proxy that already listens and waits up to `SETTLE_BIND_POLLS` one-second polls
/// for a cold start to open its port, then `SETTLE_STEADY_POLLS` more; this is a product-side
/// bound on one server command, not a pause between steps, and it fires only when the command
/// hangs.
const TELEMT_SETTLE_TIMEOUT: Duration = Duration::from_secs(75);

/// Has the proxy settled on the server (R2-MTP-WR-01)? It opened a `telemt` listener on `port`
/// (any port when `None`) within the bounded wait, then stayed active and listening for the
/// steady polls, and its restart counter did not move.
/// The script prints a fixed token only and runs through the quiet exec, so nothing from the
/// server reaches a log. A timeout and an exec error both count as not settled.
async fn telemt_settled(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
    port: Option<u16>,
) -> bool {
    let script = build_telemt_settle_check(sudo, port);
    let check = exec_command_quiet(handle, &script);
    match tokio::time::timeout(TELEMT_SETTLE_TIMEOUT, check).await {
        Ok(Ok((out, _))) => parse_telemt_settle(&out),
        Ok(Err(_)) | Err(_) => false,
    }
}

/// Resolve a backup folder an earlier run left behind, before the next change takes its own
/// copy (MTP-WR-04, D-08). A committed folder is deleted without restoring. A pending folder (a
/// complete copy without the commit mark) is restored first, so the last working proxy comes
/// back, but only when the live proxy is not settled: an older copy is never put back over a
/// working proxy (R2-MTP-WR-02). A folder that cannot be restored (old format, no completeness
/// mark, a missing name, or a restore that answers `RESTORE_UNUSABLE`) is set aside, so it never
/// blocks a later run; the set-aside copy stays on the server for the owner's manual way back.
/// `Ok` means the way is clear; `Err` means the probe could not be read or a step failed, and
/// the caller stops with the server as it is. Every command runs through the quiet exec: the
/// scripts print fixed tokens only and the copied config never reaches the output.
async fn settle_leftover_backup(handle: &client::Handle<SshHandler>, sudo: &str) -> Result<(), ()> {
    let probe = exec_command_quiet(handle, &build_leftover_backup_probe(sudo))
        .await
        .map_err(|_| ())?;
    let found = parse_leftover_backup(&probe.0);
    // The check costs about five seconds on the server, so it runs only where the answer
    // matters: for a pending folder, no port being known for a copy an earlier run left.
    let live_settled = if found == Some(LeftoverBackup::Pending) {
        telemt_settled(handle, sudo, None).await
    } else {
        false
    };
    let mut action = leftover_action(found, live_settled);
    if action == LeftoverAction::Restore {
        match exec_command_quiet(handle, &build_telemt_restore(sudo)).await {
            Ok((out, _)) if out.lines().any(|l| l.trim() == "RESTORE_OK") => return Ok(()),
            // The restore refused the folder before it touched anything: set it aside.
            Ok((out, _)) if out.lines().any(|l| l.trim() == "RESTORE_UNUSABLE") => {
                action = LeftoverAction::SetAside;
            }
            _ => return Err(()),
        }
    }
    match action {
        LeftoverAction::Proceed => Ok(()),
        LeftoverAction::Delete => {
            match exec_command_quiet(handle, &build_backup_cleanup(sudo)).await {
                Ok((_, 0)) => Ok(()),
                _ => Err(()),
            }
        }
        LeftoverAction::SetAside => {
            match exec_command_quiet(handle, &build_backup_set_aside(sudo)).await {
                Ok((out, _)) if backup_set_aside(&out) => Ok(()),
                _ => Err(()),
            }
        }
        LeftoverAction::Restore | LeftoverAction::Stop => Err(()),
    }
}

/// What an interrupted update or swap left behind is put right before the kinds of the proxy are
/// changed (phase 47). The install and the upgrade do the same at their beginning.
pub(super) async fn settle_interrupted_change(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> Result<(), String> {
    migrate_mtproto_home(handle, sudo).await;
    settle_leftover_backup(handle, sudo)
        .await
        .map_err(|()| "MTPROTO_SWAP_RESTORE_FAILED|leftover".to_string())
}

/// The command written the instant the new proxy is active: the ownership marker and, when a
/// copy of the previous proxy was taken, the commit mark of that copy in the same chain. After
/// this point a cleanup that fails can never bring an older proxy back (T-39-76).
pub(crate) fn build_commit_point_command(sudo: &str, backup_taken: bool) -> String {
    let marker = build_mtproto_marker_write(sudo);
    if backup_taken {
        format!("{marker} && {}", build_backup_commit(sudo))
    } else {
        marker
    }
}

/// The error of a merge that cannot be done: an unparsable file, a table the app needs that is
/// a scalar, or an input that failed its whitelist. It carries no file text (D-29).
const MERGE_CONFIG_ERROR: &str = "MTPROTO_UPGRADE_FAILED|config";

/// Keys telemt's own MSS and SYN limits use. The app's connection fix is the only limiter on
/// the port (D-02), so the merge removes them wherever they are.
fn is_limit_key(key: &str) -> bool {
    key.starts_with("client_mss") || key.starts_with("synlimit")
}

fn strip_limit_keys_from_table(table: &mut toml_edit::Table) {
    let doomed: Vec<String> = table
        .iter()
        .map(|(key, _)| key)
        .filter(|key| is_limit_key(key))
        .map(str::to_string)
        .collect();
    for key in doomed {
        table.remove(&key);
    }
    for (_, item) in table.iter_mut() {
        strip_limit_keys_from_item(item);
    }
}

fn strip_limit_keys_from_item(item: &mut toml_edit::Item) {
    match item {
        toml_edit::Item::Table(table) => strip_limit_keys_from_table(table),
        toml_edit::Item::ArrayOfTables(tables) => {
            for table in tables.iter_mut() {
                strip_limit_keys_from_table(table);
            }
        }
        toml_edit::Item::Value(value) => strip_limit_keys_from_value(value),
        toml_edit::Item::None => {}
    }
}

fn strip_limit_keys_from_value(value: &mut toml_edit::Value) {
    match value {
        toml_edit::Value::InlineTable(table) => {
            let doomed: Vec<String> = table
                .iter()
                .map(|(key, _)| key)
                .filter(|key| is_limit_key(key))
                .map(str::to_string)
                .collect();
            for key in doomed {
                table.remove(&key);
            }
            for (_, inner) in table.iter_mut() {
                strip_limit_keys_from_value(inner);
            }
        }
        toml_edit::Value::Array(array) => {
            for inner in array.iter_mut() {
                strip_limit_keys_from_value(inner);
            }
        }
        _ => {}
    }
}

/// The sub-table `key` of `parent`, created when missing. An inline table is turned into a
/// normal one; anything else under that name (a number, a string) is refused.
pub(super) fn merge_table<'a>(
    parent: &'a mut toml_edit::Table,
    key: &str,
) -> Result<&'a mut toml_edit::Table, String> {
    let item = parent
        .entry(key)
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
    if item.is_inline_table() {
        let inline = std::mem::take(item);
        *item = toml_edit::Item::Table(
            inline
                .into_table()
                .map_err(|_| MERGE_CONFIG_ERROR.to_string())?,
        );
    }
    item.as_table_mut()
        .ok_or_else(|| MERGE_CONFIG_ERROR.to_string())
}

/// Set `key` to `new`, keeping the comment and spacing of a value that is replaced.
pub(super) fn merge_set(table: &mut toml_edit::Table, key: &str, new: toml_edit::Value) {
    match table.get_mut(key) {
        Some(toml_edit::Item::Value(old)) => {
            let decor = old.decor().clone();
            *old = new;
            *old.decor_mut() = decor;
        }
        _ => {
            table.insert(key, toml_edit::Item::Value(new));
        }
    }
}

fn highest_table_position(table: &toml_edit::Table) -> usize {
    let mut highest = table.position().unwrap_or(0);
    for (_, item) in table.iter() {
        match item {
            toml_edit::Item::Table(inner) => highest = highest.max(highest_table_position(inner)),
            toml_edit::Item::ArrayOfTables(tables) => {
                for inner in tables.iter() {
                    highest = highest.max(highest_table_position(inner));
                }
            }
            _ => {}
        }
    }
    highest
}

/// Give the tables a merge created a position after every existing one, so they print at the
/// end in the order they were made instead of in front of the administrator's own tables.
pub(super) fn place_tables_last(doc: &mut toml_edit::DocumentMut) {
    let mut next = highest_table_position(doc.as_table()) + 1;
    place_new_tables(doc.as_table_mut(), &mut next);
}

fn place_new_tables(table: &mut toml_edit::Table, next: &mut usize) {
    for (_, item) in table.iter_mut() {
        match item {
            toml_edit::Item::Table(inner) => {
                if inner.position().is_none() {
                    inner.set_position(*next);
                    *next += 1;
                }
                place_new_tables(inner, next);
            }
            toml_edit::Item::ArrayOfTables(tables) => {
                for inner in tables.iter_mut() {
                    if inner.position().is_none() {
                        inner.set_position(*next);
                        *next += 1;
                    }
                    place_new_tables(inner, next);
                }
            }
            _ => {}
        }
    }
}

/// Merge the keys the app owns into the telemt.toml that is already on the server (MTP-WR-05).
///
/// The app sets exactly what `render_telemt_toml` writes: `[general] use_middle_proxy`,
/// `[general.modes]`, `[general.links]`, `[server] port`, `[server.api]`, `[censorship]
/// tls_domain` and `mask`, and `[access.users] trusttunnel`. Telemt's own MSS and SYN-limit
/// keys are removed (D-02), except under `[access]`, where a key is a user name. Every other
/// key, table, comment and user stays, so an administrator's second user and tuning survive an
/// upgrade. The inputs go through the same whitelists as the renderer's callers, because the
/// result is written into a root heredoc.
///
/// The error is always `MTPROTO_UPGRADE_FAILED|config` and never contains any file text: the
/// file can hold other users' secrets (D-29).
pub(crate) fn merge_telemt_toml(
    existing: &str,
    port: u16,
    secret: &str,
    tls_domain: &str,
) -> Result<String, String> {
    if !is_valid_hex_secret(secret)
        || validate_tls_domain(tls_domain).is_err()
        || validate_mtproto_port(port, 0, 0).is_err()
    {
        return Err(MERGE_CONFIG_ERROR.to_string());
    }
    let mut doc = existing
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| MERGE_CONFIG_ERROR.to_string())?;
    let root = doc.as_table_mut();

    let doomed: Vec<String> = root
        .iter()
        .map(|(key, _)| key)
        .filter(|key| is_limit_key(key))
        .map(str::to_string)
        .collect();
    for key in doomed {
        root.remove(&key);
    }
    for (key, item) in root.iter_mut() {
        if key.get() != "access" {
            strip_limit_keys_from_item(item);
        }
    }

    {
        let general = merge_table(root, "general")?;
        merge_set(general, "use_middle_proxy", false.into());
        let modes = merge_table(general, "modes")?;
        merge_set(modes, "classic", false.into());
        merge_set(modes, "secure", false.into());
        merge_set(modes, "tls", true.into());
        let links = merge_table(general, "links")?;
        merge_set(links, "show", "*".into());
    }
    {
        let server = merge_table(root, "server")?;
        merge_set(server, "port", i64::from(port).into());
        let api = merge_table(server, "api")?;
        merge_set(api, "enabled", true.into());
        merge_set(api, "listen", "127.0.0.1:9091".into());
        let mut whitelist = toml_edit::Array::new();
        whitelist.push("127.0.0.1/32");
        merge_set(api, "whitelist", toml_edit::Value::Array(whitelist));
        // What an administrator wrote there on purpose stays.
        if !api.contains_key("read_only") {
            merge_set(api, "read_only", true.into());
        }
    }
    {
        let censorship = merge_table(root, "censorship")?;
        merge_set(censorship, "tls_domain", tls_domain.into());
        merge_set(censorship, "mask", true.into());
    }
    {
        let access = merge_table(root, "access")?;
        let users = merge_table(access, "users")?;
        merge_set(users, "trusttunnel", secret.into());
    }

    place_tables_last(&mut doc);
    let mut text = doc.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}

/// The root command that writes `text` as `/etc/telemt/telemt.toml` (owner root, group telemt,
/// mode 640) and prints `CONFIG_OK`. Two heredocs with fresh UUID delimiters (S-04): the outer
/// one carries the root script, the inner one the file text, so the text can never end either
/// of them. Trailing newlines of `text` are dropped so repeated writes do not add blank lines.
/// A change of the kinds that was cut off (phase 47) kept a copy of the file before it; that copy
/// must not come back over a file somebody wrote since.
fn build_config_write_command(sudo: &str, text: &str) -> String {
    let outer = format!("CFG_OUTER_{}", uuid::Uuid::new_v4().simple());
    let inner = format!("CFG_INNER_{}", uuid::Uuid::new_v4().simple());
    let content = text.trim_end_matches('\n');
    format!(
        "{sudo}bash <<'{outer}'\n\
cat > /etc/telemt/telemt.toml <<'{inner}'\n\
{content}\n\
{inner}\n\
chown root:telemt /etc/telemt/telemt.toml\n\
chmod 640 /etc/telemt/telemt.toml\n\
rm -rf {KINDS_CHANGE_DIR}\n\
echo CONFIG_OK\n\
{outer}"
    )
}

// ═══════════════════════════════════════════════════════════════
//   mtproto_install — direct connect, long-running (Phase 17.1 rewrite)
//   Pipeline: download_binary (stage + verify, MTP-01) → cleanup_legacy →
//             create_user (places the verified binary) → configure_telemt →
//             start_service → open_firewall → complete
//   Uses the pinned telemt release (Rust + Tokio + TLS-camouflage mode).
// ═══════════════════════════════════════════════════════════════

pub async fn mtproto_install(
    app: &tauri::AppHandle,
    params: SshParams,
    mtproto_port: u16,
    cancel_flag: Arc<AtomicBool>,
) -> Result<MtProtoStatus, String> {
    // The plain install: the server's own hostname as the domain, an existing valid secret
    // kept (Phase 39 moved the pipeline into `run_telemt_install` so the clean reinstall can
    // pass its own options).
    run_telemt_install(
        app,
        params,
        mtproto_port,
        InstallOptions::default(),
        cancel_flag,
    )
    .await
}

/// The install pipeline shared by the plain install and the clean reinstall.
///
/// `opts` decides the two things the callers differ in: a domain chosen by the user instead
/// of the server's hostname, and where the secret comes from. Both are checked before the
/// first connection, so a bad option changes nothing on the server.
pub(crate) async fn run_telemt_install(
    app: &tauri::AppHandle,
    params: SshParams,
    mtproto_port: u16,
    opts: InstallOptions,
    cancel_flag: Arc<AtomicBool>,
) -> Result<MtProtoStatus, String> {
    validate_install_options(&opts)?;

    // ── 1. Early port validation (S-02 surface defence) ──
    // The reserved set (below 1024, 443, 80, the SSH port of this session) is refused
    // before any connection is opened; the VPN endpoint port needs the server and is
    // added right after the connect, still before anything is staged (D-03).
    validate_mtproto_port(mtproto_port, params.port, 0)?;
    let port = mtproto_port;

    let handle = params.connect_with_app(app.clone()).await?;
    let sudo = detect_sudo(&handle, app).await;
    check_cancel(&cancel_flag)?;

    // D-09: a telemt this app did not install is never replaced by a plain install. The check
    // runs before anything is staged, stopped or removed, so the server stays as it is; only
    // `mtproto_replace_foreign`, after the user's confirmation, passes `replace_foreign`.
    let (presence_out, _) = exec_command(&handle, app, &build_foreign_presence_probe(sudo)).await?;
    let (telemt_present, marker) = parse_foreign_presence(&presence_out);
    // The official MTProxy counts as well: it is a proxy the app did not install (D-09). The
    // probe prints fixed tokens and goes through the quiet exec; the unit holds the old secret.
    let (legacy_out, _) = exec_command_quiet(&handle, &build_legacy_mtproxy_probe(sudo)).await?;
    let proxy_present = telemt_present || parse_legacy_mtproxy_probe(&legacy_out).present;
    if foreign_install_blocked(proxy_present, marker, opts.replace_foreign) {
        return Err("MTPROTO_FOREIGN_PRESENT".to_string());
    }

    // 443 when the endpoint config is unreadable: the common default is also the safe
    // choice, because 443 is already on the reserved list.
    let endpoint_port = read_vpn_port(&handle, app, sudo).await.unwrap_or(443);
    validate_mtproto_port(port, params.port, endpoint_port)?;

    // Gap 2 (MTP-WR-04, R2-MTP-WR-02): a backup folder an earlier run left behind is settled
    // before anything changes, for every install: a plain one has no copy of its own, but a
    // leftover must not wait for the next swap, and the home must be in one place first. A
    // pending one puts the last working proxy back only when the live proxy is not settled, an
    // unusable one is set aside, a committed one is only deleted. If that fails, nothing else
    // has changed and the run stops here with the folder still on the server.
    migrate_mtproto_home(&handle, sudo).await;
    if settle_leftover_backup(&handle, sudo).await.is_err() {
        return Err("MTPROTO_SWAP_RESTORE_FAILED|leftover".to_string());
    }
    // R2-MTP-IN-01: the port whose firewall rule closes after a swap is the one the live proxy
    // really has now. Settling a leftover may have put an older proxy back, so the caller's
    // value (read before) can be stale; read it again, and fall back to the caller's value when
    // the file cannot be read. A caller that passed no port (a foreign replacement) closes
    // nothing. The read prints digits only, through the quiet exec.
    let previous_port = match opts.previous_port {
        Some(given) => {
            let live = match exec_command_quiet(&handle, &build_telemt_port_read(sudo)).await {
                Ok((out, _)) => parse_telemt_port_line(&out),
                Err(_) => 0,
            };
            Some(if live != 0 { live } else { given })
        }
        None => None,
    };
    check_cancel(&cancel_flag)?;

    let host_for_link = params.host.clone();
    let install_started_port = port;

    // ── Async block для всей pipeline — ловит errors в `install_inner_result`,
    //    позволяет rollback path после блока. ──
    //
    // 18-UAT: PREEMPTIVE cancel. The old checkpoint-only cancel (check_cancel BETWEEN steps)
    // could not react DURING a long step — a click at «Скачивание прокси» (a slow wget) sat on
    // «Отменяем…» until the whole download returned. Now the pipeline is RACED against a
    // cancel-watcher: while NOT yet `committed` (before start_service brings the service up), a
    // cancel flag aborts the in-flight step IMMEDIATELY — the pipeline future is dropped, so its
    // in-flight SSH channel await is abandoned — and the rollback below runs. Once `committed` is
    // set (service up = point of no return) the watcher parks forever, so the finishing steps
    // (open_firewall + fetch_link) always complete. The per-step `check_cancel(?)` calls stay as a
    // clean boundary cancel; the watcher adds mid-step responsiveness.
    let committed = Arc::new(AtomicBool::new(false));
    // Staging folder on the server (MTP-01). Held outside the raced pipeline so error and
    // cancel exits can remove it after the race, whichever arm won.
    let stage_slot: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    // The fresh SSH session the commit point opened when the run's own session had dropped. The
    // cleanup after the race continues over it.
    let commit_session: std::sync::Mutex<Option<client::Handle<SshHandler>>> =
        std::sync::Mutex::new(None);
    // True once the copy of the running proxy exists (swap only). Held outside the raced
    // pipeline for the same reason: error and cancel exits need it after the race.
    let backup_taken = AtomicBool::new(false);
    // True once the install started changing the server (the legacy cleanup is the first
    // change). A cancel before that touches nothing; a cancel after it rolls back only for a
    // plain install (see `install_rollback_allowed`).
    let changed = AtomicBool::new(false);
    // The official MTProxy was found at step 1 and stopped; set before the stop runs, so a
    // cancel in the middle of it still brings the proxy back. `legacy_was_active` says it ran.
    let legacy_present = AtomicBool::new(false);
    let legacy_was_active = AtomicBool::new(false);
    let cancel_watch = cancel_flag.clone();
    let committed_watch = committed.clone();
    let mut install_inner_result: Result<MtProtoStatus, String> = tokio::select! {
        biased;
        _ = async {
            loop {
                if committed_watch.load(Ordering::SeqCst) {
                    // Point of no return reached — never preempt from here on.
                    std::future::pending::<()>().await;
                }
                if cancel_watch.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        } => Err("MTPROTO_INSTALL_CANCELLED".to_string()),
        r = async {
        // ─── STEP 0: download_binary (MTP-01 / D-01) ──────────────
        // Fetch the pinned release into a private staging folder and check both SHA-256
        // digests BEFORE anything on the server changes. A mismatch, a failed download or an
        // unsupported architecture ends the install here with the server untouched.
        emit_mtproto_step(app, "download_binary", "running", "");
        let (arch, libc) = match detect_arch_and_libc(&handle, app).await {
            Ok(pair) => pair,
            Err(e) => {
                emit_mtproto_step(app, "download_binary", "error", stage_failure_message(&e));
                return Err(e);
            }
        };
        let asset = match pinned_telemt_asset(arch, libc) {
            Ok(asset) => asset,
            Err(e) => {
                emit_mtproto_step(app, "download_binary", "error", stage_failure_message(&e));
                return Err(e);
            }
        };
        // The folder name is chosen and recorded before the download script runs, so an exit
        // or a cancel at any moment of the download still removes it.
        let stage_path = new_stage_path();
        *stage_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(stage_path.clone());
        let stage = match stage_telemt(&handle, app, sudo, asset, &stage_path).await {
            Ok(stage) => stage,
            Err(e) => {
                emit_mtproto_step(app, "download_binary", "error", stage_failure_message(&e));
                return Err(e);
            }
        };
        emit_mtproto_step(app, "download_binary", "done", "");
        check_cancel(&cancel_flag)?;

        // ─── Swap safety (gap 1): the port is checked and the running proxy is copied BEFORE
        //     the first change. A busy port or a refused copy ends the install here with the
        //     server untouched; a later failure puts the copy back (see the rollback below). ───
        if opts.backup_and_restore {
            let (held_out, _) =
                exec_command(&handle, app, &build_port_listener_probe(sudo, port)).await?;
            if port_held_by_another_service(&held_out) {
                let proc_name = extract_process_name_from_ss(&held_out)
                    .unwrap_or_else(|| "(неизвестный)".to_string());
                emit_mtproto_step(
                    app,
                    "start_service",
                    "error",
                    &format!("Порт {port} занят сервисом «{proc_name}»"),
                );
                return Err(format!("MTPROTO_PORT_BUSY|{port}|{proc_name}"));
            }
            let backed_up = match exec_command_quiet(&handle, &build_telemt_backup(sudo)).await {
                Ok((out, _)) => out.lines().any(|l| l.trim() == "BACKUP_OK"),
                Err(_) => false,
            };
            if !backed_up {
                emit_mtproto_step(
                    app,
                    "cleanup_legacy",
                    "error",
                    "Не удалось сохранить копию текущего прокси. Сервер не изменён",
                );
                return Err("MTPROTO_SWAP_FAILED|backup".to_string());
            }
            backup_taken.store(true, Ordering::SeqCst);
            check_cancel(&cancel_flag)?;
        }

        // From here on the server changes.
        changed.store(true, Ordering::SeqCst);

        // ─── STEP 1: cleanup_legacy ───────────────────────────────
        emit_mtproto_step(app, "cleanup_legacy", "running", "");
        // The official MTProxy (D-09, confirmed by the user) is only stopped here, its files
        // stay: if anything fails before the new proxy is committed it is started again
        // (D-08). It is removed after the commit. The step carries no text: the window says
        // what happens before the install starts, and a removal is never announced here.
        let legacy = match exec_command_quiet(&handle, &build_legacy_mtproxy_probe(sudo)).await {
            Ok((out, _)) => parse_legacy_mtproxy_probe(&out),
            Err(_) => LegacyMtproxy::ABSENT,
        };
        if legacy.present {
            legacy_present.store(true, Ordering::SeqCst);
            legacy_was_active.store(legacy.active, Ordering::SeqCst);
            exec_command_quiet(&handle, &build_legacy_mtproxy_stop(sudo))
                .await
                .ok();
        }
        emit_mtproto_step(app, "cleanup_legacy", "done", "");
        check_cancel(&cancel_flag)?;

        // ─── Preflight cleanup (silent — own zombies) ─────────────
        telemt_preflight_cleanup(&handle, app, sudo, port).await;
        check_cancel(&cancel_flag)?;

        // ─── Port conflict check (after own preflight) ────────────
        let (busy_out, _) =
            exec_command(&handle, app, &build_port_listener_probe(sudo, port)).await?;
        if !busy_out.trim().is_empty() {
            // Parse process name from `ss` output (Phase 17 fix-marathon pattern).
            let proc_name = extract_process_name_from_ss(&busy_out)
                .unwrap_or_else(|| "(неизвестный)".to_string());
            emit_mtproto_step(
                app,
                "start_service",
                "error",
                &format!("Порт {port} занят сервисом «{proc_name}»"),
            );
            return Err(format!("MTPROTO_PORT_BUSY|{port}|{proc_name}"));
        }

        // ─── STEP 2: create_user ──────────────────────────────────
        emit_mtproto_step(app, "create_user", "running", "");
        // The verified binary reaches /bin/telemt only now, after the legacy cleanup and the
        // port check; the install removes the staging folder itself on success.
        if let Err(e) = install_telemt_from_stage(&handle, app, sudo, &stage).await {
            emit_mtproto_step(app, "create_user", "error", "Не удалось установить файл прокси");
            return Err(e);
        }
        *stage_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Err(e) = create_telemt_user(&handle, app, sudo).await {
            emit_mtproto_step(
                app,
                "create_user",
                "error",
                "Не удалось создать пользователя telemt",
            );
            return Err(e);
        }
        emit_mtproto_step(app, "create_user", "done", "");
        check_cancel(&cancel_flag)?;

        // ─── STEP 3: configure_telemt ─────────────────────────────
        emit_mtproto_step(app, "configure_telemt", "running", "");

        // Resolve tls_domain: a domain the user chose was already validated by
        // `validate_install_options`; otherwise the hostname lookup validates its result.
        let tls_domain = match opts.tls_domain.clone() {
            Some(domain) => domain,
            None => read_trusttunnel_hostname_or_ip(&handle, app, sudo, &host_for_link).await?,
        };

        // The file of our own proxy, when there is one: WEB and MTProto stay as they were switched
        // (phase 47). A replaced foreign proxy hands over only what the dialog named, and that is
        // in the options already.
        // C-01: the text holds the secret, so it MUST be read by the non-echoing
        // `exec_command_quiet` — plain `exec_command` would echo the
        // `[access.users] trusttunnel = "<hex>"` line into the log channel.
        let existing_toml = if opts.replace_foreign {
            String::new()
        } else {
            exec_command_quiet(
                &handle,
                &format!("{sudo}cat /etc/telemt/telemt.toml 2>/dev/null || echo ''"),
            )
            .await?
            .0
        };
        // Secret (D-3.6 idempotency / MTPROTO-07 pattern): reuse the existing valid one
        // unless the options say otherwise. It is parsed, validated, and written back into
        // the new telemt.toml via a heredoc (also not echoed); it never reaches a log call.
        let existing_secret = matches!(opts.secret, SecretPolicy::ReuseIfValid)
            .then(|| parse_telemt_toml_minimal(&existing_toml).1);
        let secret = match resolve_secret(opts.secret.clone(), existing_secret.as_deref()) {
            Ok(secret) => secret,
            Err(e) => {
                emit_mtproto_step(
                    app,
                    "configure_telemt",
                    "error",
                    "Не удалось получить корректный secret",
                );
                return Err(e);
            }
        };

        // Defensive re-check (Phase 17 paranoia preserved) — secret may come from
        // user-edited file, validate immediately before embedding в shell heredoc.
        if !is_valid_hex_secret(&secret) {
            return Err("TELEMT_SECRET_INVALID".into());
        }

        let config = render_telemt_toml(port, &secret, &tls_domain);
        let config = if opts.loopback_only {
            apply_kinds(&config, false, None)?
        } else {
            carry_kinds(&existing_toml, &config)?
        };
        if let Err(e) = write_telemt_config_text(&handle, sudo, &config).await {
            emit_mtproto_step(
                app,
                "configure_telemt",
                "error",
                "Не удалось записать telemt.toml",
            );
            return Err(e);
        }
        emit_mtproto_step(app, "configure_telemt", "done", "");
        check_cancel(&cancel_flag)?;

        // ─── STEP 4: start_service ────────────────────────────────
        emit_mtproto_step(app, "start_service", "running", "");
        if let Err(e) = install_telemt_systemd_unit(&handle, app, sudo, opts.backup_and_restore).await {
            emit_mtproto_step(app, "start_service", "error", "Не удалось установить systemd unit");
            return Err(e);
        }
        let active = start_telemt_and_wait(&handle, app, sudo).await?;
        if !active {
            emit_mtproto_step(
                app,
                "start_service",
                "error",
                "Сервис не вышел в состояние active за 6 секунд",
            );
            return Err("TELEMT_START_FAILED".into());
        }
        // R2-MTP-WR-01: one `is-active` poll proves little (a crash loop restarts, fails and
        // restarts again within seconds). A swap has an old proxy to put back and deletes its
        // only copy after this point, so it commits only when the server says the new proxy
        // stayed up, did not restart and listens on the new port. An unsettled proxy fails
        // here, before the point of no return, and the failure branch restores the copy over
        // a fresh session. A plain install has nothing to restore and keeps its commit on
        // `active`: the ownership marker must exist so the user can remove what was installed.
        if backup_taken.load(Ordering::SeqCst) && !telemt_settled(&handle, sudo, Some(port)).await {
            emit_mtproto_step(
                app,
                "start_service",
                "error",
                "Прокси не удержался в рабочем состоянии",
            );
            return Err("TELEMT_START_FAILED".into());
        }
        emit_mtproto_step(app, "start_service", "done", "");
        // POINT OF NO RETURN (18-UAT owner decision): the telemt service is now UP and serving.
        // Freeze the cancel-watcher so NOTHING (the preemptive watcher OR a boundary check_cancel)
        // can abort from here — the finishing steps always complete and no rollback tears down a
        // live proxy.
        committed.store(true, Ordering::SeqCst);
        // The LAST cancel checkpoint was BEFORE start_service (after configure_telemt) — once the
        // service is running, cancel is no longer honored. STEP 5 (open_firewall) + STEP 6
        // (fetch link) just finish an already-working proxy; the former last checkpoint sat AFTER
        // this ~10s window, so a cancel clicked here USED TO be silently ignored while the proxy
        // installed anyway (the «отменяем, и не отменяет» UAT bug). The frontend now disables the
        // Cancel button + blocks the modal close from the start_service step on; to remove the
        // proxy after this point the user uses «Отключить/Удалить». NO check_cancel below.

        // ─── Phase 18 (18-09) / WR-8 F2: write the MTProto ownership marker HERE — at the point
        //     of no return, the INSTANT the service is confirmed up (STEP 4 returned active) and
        //     BEFORE the ~10s open_firewall + fetch_link window. After WR-8 the marker is the SOLE
        //     removal authorization (the pre-install snapshot no longer authorizes the teardown),
        //     so it must be minted together with the point of no return: if the SSH channel dropped
        //     during STEP 5/6 with the marker written later (its former position), OUR proxy would
        //     be left running and un-removable via the uninstall dialog (managed_by_us=false hides
        //     the row). Idempotent + non-secret (empty file); one retry since it is now
        //     ownership-critical. Removed on teardown by `build_telemt_teardown`.
        // When a copy of the previous proxy was taken, the commit mark of that copy goes in the
        // same chain: from here on a folder that outlives this run is deleted, never restored.
        // It goes over the run's session when that answers exit 0, otherwise over a freshly
        // opened one (R2-MTP-WR-02): a session that dropped right after the start must not lose
        // the mark of a proxy that works. When a fresh session was opened the rest of the run
        // uses it, and it is kept for the cleanup after the race.
        let commit_point = build_commit_point_command(sudo, backup_taken.load(Ordering::SeqCst));
        let (_, commit_fresh) = exec_on_any_session(app, &params, &handle, &commit_point).await;
        let handle = commit_fresh.as_ref().unwrap_or(&handle);

        // D-09: the rules a MEKO script left on the proxy port go only inside the replacement
        // the user confirmed, and only now that the new proxy is active. A busy port or a failed
        // start therefore leaves the foreign proxy and its limiter as they were; afterwards the
        // app's limiter (the fix, applied below) is the only one on the port. MEKO's
        // `99-custom.conf` is never touched.
        if opts.remove_meko_leftovers {
            let delim = format!("MEKO_EOF_{}", uuid::Uuid::new_v4().simple());
            exec_command(
                handle,
                app,
                &format!(
                    "{sudo}bash <<'{delim}'\n{}{delim}",
                    build_meko_leftover_removal()
                ),
            )
            .await
            .ok();
        }

        // The new proxy works, so the official MTProxy it replaced goes now: the self-safe
        // removal, a probe that confirms it, and the old firewall rule, all before the new
        // proxy opens the (usually same) port below. A leftover is a logged warning, never a
        // failed install.
        if legacy_present.load(Ordering::SeqCst) {
            cleanup_legacy_mtproxy(handle, app, sudo, params.port)
                .await
                .ok();
        }

        // ─── STEP 5: open_firewall ────────────────────────────────
        emit_mtproto_step(app, "open_firewall", "running", "");
        let public_port = public_mtproto_port(&config);
        if let Some(port) = public_port {
            open_telemt_firewall(handle, app, sudo, port).await.ok();
        }

        // MTP-02 / D-06: the connection fix is on by default. The proxy is already up, so
        // nothing below may fail the install: a missing nftables or a failed apply is
        // recorded in the state file and shown on the fix row instead.
        let fix_state = match build_fix_apply(sudo, port, params.port, endpoint_port) {
            Ok(script) => fix_state_from_outcome(run_fix_apply(handle, &script).await),
            Err(_) => FixState::NotApplied(NotAppliedReason::ApplyFailed),
        };
        let state_text = render_mtproto_state(TELEMT_PIN_VERSION, &fix_state);
        exec_command_quiet(handle, &build_mtproto_state_write(sudo, &state_text))
            .await
            .ok();
        emit_mtproto_step(app, "open_firewall", "done", "");

        // ─── STEP 6: complete (fetch proxy_link) ──────────────────
        //
        // fetch_proxy_link сам делает 20×500ms = 10 сек retry с фильтром
        // placeholder ссылок (`server=0.0.0.0` / `[::]` / `::`). Достаточно
        // для telemt IP detection (Telegram backend ping ~5-15 сек).
        // Передаём tls_domain — если это имя самого сервера, rewrite `server=IP` на `server=domain`.
        // Post-UAT fix 2026-05-21: убран внешний retry — он суммировался с
        // internal'ным и давал 30 сек worst case (UX было слишком долго).
        // expected_port = user-provided port — отфильтровывает stale ссылки
        // от ПРЕДЫДУЩЕЙ установки которые остались в journalctl history.
        let proxy_link = match public_port {
            Some(_) if !opts.in_chain => {
                fetch_proxy_link(
                    handle,
                    app,
                    sudo,
                    Some(&tls_domain),
                    &host_for_link,
                    Some(port),
                )
                .await
            }
            _ => String::new(),
        };
        let web = if opts.in_chain {
            WebView::unread()
        } else {
            web_status(handle, sudo).await
        };
        // Если link всё ещё пуст после 10 сек retry — caller получит
        // proxy_link = "", UI отрендерит «installed but link не извлечена»
        // (acceptable degradation per researcher §Open Q5). Следующий refresh
        // через `mtproto_get_status` подхватит ссылку когда telemt отдаст real IP.
        // (The ownership marker was written above at the point of no return — WR-8 F2.)

        emit_mtproto_step(app, "complete", "done", "");

        let (fix_state_name, fix_reason) = fix_state_fields(Some(fix_state));

        // Keep the session the commit opened (if any) for the cleanup after the race.
        *commit_session.lock().unwrap_or_else(|e| e.into_inner()) = commit_fresh;

        Ok(MtProtoStatus {
            installed: true,
            active: true,
            port,
            secret,     // D-29: returns в Tauri response, но НЕ через emit_log/emit_mtproto_step
            proxy_link, // D-29: returns в response, но НЕ через emit_log/emit_mtproto_step
            managed_by_us: true, // just wrote the marker — this proxy is ours
            telemt_version: Some(TELEMT_PIN_VERSION.to_string()),
            fix_state: fix_state_name,
            fix_reason,
            needs_upgrade: false, // just installed at the pin
            tls_domain,
            legacy_mtproxy: false,
            mtproto_on: public_port.is_some(),
            web,
        })
        } => r,
    };

    // ─── Cancel/error rollback ────────────────────────────────────
    //
    // - `MTPROTO_INSTALL_CANCELLED` → FULL rollback (D-3.4 «прервать и откатить»).
    //   User explicitly clicked Cancel → expects clean server state.
    //
    // - Any other failure of an install on a server without our proxy → the same rollback
    //   (phase 47). The files of a half-made install carry no ownership marker, so the window
    //   called them a proxy of somebody else and refused the next try. The journal of telemt
    //   survives the rollback, so there is still something to look at.
    //
    // - A failure of an install over our own proxy → no rollback: its port, secret and marker are
    //   on the server, and the next `mtproto_install` reuses them (D-3.6 / MTPROTO-07 pattern).
    //
    // Exception: a replacement of the official MTProxy removes its half-installed new proxy on
    // any failure before the commit and starts the old one again (G-39-57, D-08).
    //
    // SWAP (clean reinstall, confirmed replacement): once the copy of the running proxy exists
    // and the new proxy is not yet active, ANY failure or cancel puts that copy back over a
    // fresh session instead. The result is `MTPROTO_SWAP_RESTORED|<code>` or
    // `MTPROTO_SWAP_RESTORE_FAILED|<code>` (the copy then stays on the server); a restored
    // cancel is still reported as a cancel.
    let mut fresh_handle: Option<client::Handle<SshHandler>> = None;
    let failure = install_inner_result.as_ref().err().cloned();
    if let Some(err) = failure {
        let cancelled = err == "MTPROTO_INSTALL_CANCELLED";
        if backup_taken.load(Ordering::SeqCst) && !committed.load(Ordering::SeqCst) {
            let (restored, fresh) = restore_over_fresh_session(app, &params).await;
            fresh_handle = fresh;
            install_inner_result = Err(if cancelled && restored {
                err
            } else {
                swap_failure_code(&err, restored)
            });
        } else if !committed.load(Ordering::SeqCst)
            && !legacy_present.load(Ordering::SeqCst)
            && install_rollback_allowed(
                cancelled,
                marker,
                changed.load(Ordering::SeqCst),
                opts.backup_and_restore,
            )
        {
            // A replacement never deletes the firewall rule of the proxy it replaces (D-09), and
            // a run that has not reached the commit point never opened one of its own.
            fresh_handle = rollback_telemt_install(
                app,
                &params,
                &handle,
                sudo,
                (!opts.replace_foreign).then_some(install_started_port),
            )
            .await;
        }

        // The official MTProxy was found before the install stopped it, and the new proxy never
        // got committed: remove the half-installed new proxy and start the old one again
        // (G-39-57, D-08), over a fresh session when this one is gone. A restored telemt copy
        // stays, so nothing is removed when a copy was taken. The removal goes first, so the
        // port is free before MTProxy starts. Best effort.
        if legacy_present.load(Ordering::SeqCst) && !committed.load(Ordering::SeqCst) {
            let was_active = legacy_was_active.load(Ordering::SeqCst);
            let remove_new = !backup_taken.load(Ordering::SeqCst);
            if remove_new || was_active {
                let teardown = if remove_new {
                    build_telemt_install_rollback(sudo)
                } else {
                    String::new()
                };
                let recover = format!(
                    "{teardown}{}",
                    build_legacy_mtproxy_restart(sudo, was_active)
                );
                let (recovered, fresh) = exec_on_any_session(
                    app,
                    &params,
                    fresh_handle.as_ref().unwrap_or(&handle),
                    &recover,
                )
                .await;
                if fresh_handle.is_none() {
                    fresh_handle = fresh;
                }
                // Say whether the old proxy is really back: the recovery passed and the probe
                // reads it running. Anything else, a lost connection included, is not restored.
                if remove_new && was_active {
                    let restored = recovered
                        && match exec_command_quiet(
                            fresh_handle.as_ref().unwrap_or(&handle),
                            &build_legacy_mtproxy_probe(sudo),
                        )
                        .await
                        {
                            Ok((out, _)) => parse_legacy_mtproxy_probe(&out).active,
                            Err(_) => false,
                        };
                    let cause = install_inner_result
                        .as_ref()
                        .err()
                        .cloned()
                        .unwrap_or_default();
                    install_inner_result = Err(legacy_restore_failure_code(&cause, restored));
                }
            }
        }
    }

    // A staging folder still recorded here was never installed (failed step or cancel):
    // remove it so no downloaded file stays behind on the server.
    let leftover_stage = stage_slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(stage) = leftover_stage {
        if is_valid_stage_path(&stage) {
            let cleanup_handle = fresh_handle.as_ref().unwrap_or(&handle);
            exec_command(cleanup_handle, app, &build_stage_cleanup(sudo, &stage))
                .await
                .ok();
        }
    }

    // Verified success of a swap: the copy of the old proxy is no longer needed (it goes over
    // any reachable session; a failure here does not undo a working install, because the commit
    // mark is already written), and the firewall rule of the old port is closed only now that
    // the new proxy is active (H-04: the SSH port is never touched). Both continue over the
    // latest session: the one the commit point opened when the run's own had dropped.
    if install_inner_result.is_ok() && backup_taken.load(Ordering::SeqCst) {
        let commit_fresh = commit_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let (_, cleanup_fresh) = exec_on_any_session(
            app,
            &params,
            commit_fresh.as_ref().unwrap_or(&handle),
            &build_backup_cleanup(sudo),
        )
        .await;
        let latest = cleanup_fresh
            .as_ref()
            .or(commit_fresh.as_ref())
            .unwrap_or(&handle);
        if let Some(old_port) = old_port_to_close(previous_port, port) {
            let delim = format!("UFWOLD_EOF_{}", uuid::Uuid::new_v4().simple());
            let ufw_cmd = format!(
                "{sudo}bash <<'{delim}'\n{block}true\n{delim}",
                sudo = sudo,
                delim = delim,
                block = build_ufw_delete_by_number(sudo, old_port, params.port),
            );
            exec_command(latest, app, &ufw_cmd).await.ok();
        }
    }

    install_inner_result
}

// ═══════════════════════════════════════════════════════════════
//   mtproto_upgrade — user-triggered upgrade keeping port, secret and links (Phase 39)
// ═══════════════════════════════════════════════════════════════

/// Progress event of the upgrade: a step key and its state, nothing else. There is no
/// message field on purpose, so neither the secret nor the link can ride on it.
/// Steps: `check_file`, `backup`, `update`, `apply_fix`, `verify`.
/// Status: `running` | `done` | `error`.
#[derive(Clone, Serialize)]
pub struct MtProtoUpgradeStep {
    pub step: String,
    pub status: String,
}

fn emit_mtproto_upgrade_step(app: &tauri::AppHandle, step: &str, status: &str) {
    use tauri::Emitter;
    app.emit(
        "mtproto-upgrade-step",
        MtProtoUpgradeStep {
            step: step.into(),
            status: status.into(),
        },
    )
    .ok();
}

/// What the upgrade must keep: the values every `tg://` link is built from (D-08).
///
/// No `Debug` on purpose: the secret must never reach a format string by accident.
pub(crate) struct ProxyConfig {
    pub(crate) port: u16,
    pub(crate) secret: String,
    pub(crate) tls_domain: Option<String>,
}

/// What one read of telemt.toml gives the upgrade: the values every link is built from, the
/// number of users, and the file text the merge starts from. The text can hold other users'
/// secrets, so it stays inside the upgrade function and is only ever handed to the merge.
///
/// No `Debug` on purpose: nothing in here may reach a format string by accident.
pub(crate) struct ProxyRead {
    pub(crate) config: ProxyConfig,
    pub(crate) user_count: usize,
    pub(crate) raw: String,
}

/// The fix the upgrade should leave running: on unless the user switched it off. A proxy
/// without a state file, or with a fix that could not be applied before, gets it now.
pub(crate) fn desired_fix_after_upgrade(state: Option<&MtProtoServerState>) -> FixState {
    match state.map(|s| s.fix) {
        Some(FixState::Off) => FixState::Off,
        _ => FixState::On,
    }
}

/// True only when the config read after the restart carries the same port, secret and
/// domain as before, so every existing link still works. An empty read never matches.
pub(crate) fn config_unchanged(old: &ProxyConfig, new: &ProxyConfig) -> bool {
    new.port != 0
        && !new.secret.is_empty()
        && old.port == new.port
        && old.secret == new.secret
        && old.tls_domain == new.tls_domain
}

/// The part of the upgrade that failed after the backup was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpgradeStep {
    Update,
    ApplyFix,
    Verify,
}

impl UpgradeStep {
    /// The key of the progress event that gets the `error` status.
    pub(crate) fn event_key(self) -> &'static str {
        match self {
            UpgradeStep::Update => "update",
            UpgradeStep::ApplyFix => "apply_fix",
            UpgradeStep::Verify => "verify",
        }
    }
}

/// The error the UI receives when a step failed after the backup. A failed restore wins
/// over the step: the proxy is not back, the backup folder is still on the server, and the
/// user must be told that first. Otherwise the code names the part that failed, and the
/// proxy that worked before is running again (D-08).
///
/// `MTPROTO_UPGRADE_FIX_FAILED` is the signal for the forced clean reinstall (D-24); that
/// reinstall is a separate call the user confirms, and it discards every `tg://` link. So it is
/// returned only when the fix script ran on a live session and failed.
///
/// The `|connection` suffix (G-39-16) says the SSH session dropped after the backup: the code
/// is `MTPROTO_UPGRADE_FAILED|connection` when the old proxy came back and
/// `MTPROTO_UPGRADE_RESTORE_FAILED|connection` when it did not. The UI shows a lost connection
/// and never offers the forced reinstall for it, because the fix never got a fair run.
pub(crate) fn upgrade_failure_code(
    step: UpgradeStep,
    restored: bool,
    connection_lost: bool,
) -> String {
    if connection_lost {
        return if restored {
            "MTPROTO_UPGRADE_FAILED|connection".to_string()
        } else {
            "MTPROTO_UPGRADE_RESTORE_FAILED|connection".to_string()
        };
    }
    if !restored {
        return "MTPROTO_UPGRADE_RESTORE_FAILED".to_string();
    }
    match step {
        UpgradeStep::Update => "MTPROTO_UPGRADE_FAILED|restart".to_string(),
        UpgradeStep::ApplyFix => "MTPROTO_UPGRADE_FIX_FAILED".to_string(),
        UpgradeStep::Verify => "MTPROTO_UPGRADE_FAILED|verify".to_string(),
    }
}

/// The longest the app waits for the probe of the session that ran the swap. It is a product
/// limit on a dead socket, not a pause between steps; a timeout reads as a lost connection.
const SESSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether the answer to the session probe says the connection is gone (G-39-16). `None` is a
/// probe that timed out. Any answer from the server, whatever its exit code, means the session
/// is alive; an error counts only when the SSH layer says the session itself failed.
pub(crate) fn session_probe_lost(answer: Option<&Result<(String, i32), String>>) -> bool {
    match answer {
        None => true,
        Some(Ok(_)) => false,
        Some(Err(error)) => super::server_camouflage::is_connection_error(error),
    }
}

/// Run one quiet `true` on the session that ran the swap and decide whether that session is
/// gone. The probe changes nothing on the server and prints nothing.
async fn session_is_lost(handle: &client::Handle<SshHandler>) -> bool {
    let answer = tokio::time::timeout(SESSION_PROBE_TIMEOUT, exec_command_quiet(handle, "true"))
        .await
        .ok();
    session_probe_lost(answer.as_ref())
}

/// What the upgrade records for the fix after the apply script ran. A server that cannot
/// have nftables still gets the pinned proxy, and the fix row explains why the fix is not
/// running (same rule as the install, D-06); only a script that failed is a failure of the
/// fix step (`None`), which restores the previous proxy (D-24).
pub(crate) fn fix_state_for_upgrade(outcome: FixApplyOutcome) -> Option<FixState> {
    match outcome {
        FixApplyOutcome::Applied => Some(FixState::On),
        FixApplyOutcome::NftMissing => Some(FixState::NotApplied(NotAppliedReason::NftMissing)),
        FixApplyOutcome::Failed => None,
    }
}

/// Read port, secret and domain from the server. The port comes from the grep builder and
/// must agree with the parsed file; the secret-bearing read goes through the quiet exec, so
/// it never reaches the log channel (D-29). A disagreeing port reads as 0, which no
/// validation or comparison accepts.
async fn read_proxy_config(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
) -> Result<ProxyRead, String> {
    let (port_out, _) = exec_command(handle, app, &build_telemt_port_read(sudo)).await?;
    let (toml_out, _) = exec_command_quiet(
        handle,
        &format!("{sudo}cat /etc/telemt/telemt.toml 2>/dev/null || echo ''"),
    )
    .await?;
    let (toml_port, secret) = parse_telemt_toml_minimal(&toml_out);
    let grep_port = parse_telemt_port_line(&port_out);
    Ok(ProxyRead {
        config: ProxyConfig {
            port: if grep_port == toml_port { grep_port } else { 0 },
            secret,
            tls_domain: parse_telemt_tls_domain_from_toml(&toml_out),
        },
        user_count: count_telemt_users(&toml_out),
        raw: toml_out,
    })
}

/// The port of a proxy that somebody else may have set up; 0 when the file names none.
pub(crate) fn proxy_port(telemt_toml: &str) -> u16 {
    match parse_telemt_toml_minimal(telemt_toml).0 {
        0 => public_listener_port(telemt_toml).unwrap_or(0),
        port => port,
    }
}

/// The port everybody has to reach for MTProto. None without a proxy, and none for a proxy that
/// carries WEB alone: its port is on loopback (phase 47).
pub(crate) fn public_mtproto_port(telemt_toml: &str) -> Option<u16> {
    let port = proxy_port(telemt_toml);
    (port != 0 && read_kinds(telemt_toml).0.mtproto).then_some(port)
}

/// [`public_mtproto_port`] of the server. Read quietly: the file holds the secret.
pub(crate) async fn read_public_mtproto_port(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> Result<Option<u16>, String> {
    let read = format!("{sudo}cat /etc/telemt/telemt.toml 2>/dev/null || echo ''");
    let (text, _) = exec_command_quiet(handle, &read).await?;
    Ok(public_mtproto_port(&text))
}

/// Opens the port of a proxy the app installed once more. An install whose session broke between
/// the start and the firewall step leaves a running proxy behind a closed port, and nothing said
/// so. `ufw allow` for a rule that is there changes nothing. Best effort, like the install step.
async fn open_own_proxy_port(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
) {
    let ours = exec_command_quiet(handle, &build_mtproto_marker_probe(sudo))
        .await
        .is_ok_and(|(out, _)| out.contains("MARKER_PRESENT"));
    if !ours {
        return;
    }
    if let Ok(Some(port)) = read_public_mtproto_port(handle, sudo).await {
        open_telemt_firewall(handle, app, sudo, port).await.ok();
    }
}

/// The fix-only path of the upgrade (D-06, D-07): apply the connection fix again, record what
/// happened and return the fresh status. The proxy is not stopped, restarted, backed up or
/// swapped, and its port, secret and links stay as they are. A failed or timed-out apply is
/// recorded as `apply_failed` and shown by the status; it is never a restore.
///
/// Error code: `MTPROTO_FIX_FAILED` when the state file could not be written.
async fn reapply_fix_only(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    sudo: &str,
    params: &SshParams,
    proxy_port: u16,
    endpoint_port: u16,
) -> Result<MtProtoStatus, String> {
    let outcome = match build_fix_apply(sudo, proxy_port, params.port, endpoint_port) {
        Ok(script) => run_fix_apply(handle, &script).await,
        Err(_) => FixApplyOutcome::Failed,
    };
    let fix = fix_state_from_outcome(outcome);
    let state_text = render_mtproto_state(TELEMT_PIN_VERSION, &fix);
    let (_, code) = exec_command_quiet(handle, &build_mtproto_state_write(sudo, &state_text))
        .await
        .map_err(|_| "MTPROTO_FIX_FAILED".to_string())?;
    if code != 0 {
        return Err("MTPROTO_FIX_FAILED".to_string());
    }
    open_own_proxy_port(handle, app, sudo).await;
    mtproto_get_status(app, handle, &params.host).await
}

/// Upgrade an app-installed proxy to the pinned telemt with the connection fix, keeping its
/// port, secret and domain so every `tg://` link stays valid (MTP-03, D-07, D-08).
///
/// Order: ownership marker, read and validate the current config, stage and verify the
/// pinned download, copy the old proxy to the backup folder, swap, apply the fix, re-read
/// the config and require it unchanged, write the state, delete the backup. Anything that
/// fails before the backup leaves the server as it was; anything after it puts the old
/// proxy back first. Only the user's own call starts this; no other flow does.
///
/// Error codes: `MTPROTO_NOT_OURS`,
/// `MTPROTO_UPGRADE_FAILED|{config,download,backup,restart,verify,connection}`,
/// `MTPROTO_UPGRADE_FIX_FAILED` (the fix ran on a live session and failed),
/// `MTPROTO_UPGRADE_RESTORE_FAILED[|connection]`.
pub async fn mtproto_upgrade(
    app: &tauri::AppHandle,
    params: SshParams,
) -> Result<MtProtoStatus, String> {
    let handle = params.connect_with_app(app.clone()).await?;
    let sudo = detect_sudo(&handle, app).await;

    // Only a proxy this app installed (D-07); a foreign one is never touched.
    let (marker_out, _) = exec_command(&handle, app, &build_mtproto_marker_probe(sudo)).await?;
    if !marker_out.contains("MARKER_PRESENT") {
        return Err("MTPROTO_NOT_OURS".to_string());
    }

    // An older layout (files in the VPN folder) is moved into the MTProto home first, so the
    // leftover probe, the backup and the restore all look at the same place (MTP-WR-08).
    migrate_mtproto_home(&handle, sudo).await;

    // A backup folder an earlier run left behind is settled first (MTP-WR-04): a pending one
    // puts the last working proxy back, so the config read below sees a whole server; a
    // committed one is only deleted. If that fails the upgrade stops with nothing else run.
    if settle_leftover_backup(&handle, sudo).await.is_err() {
        return Err("MTPROTO_UPGRADE_RESTORE_FAILED".to_string());
    }

    // Read what must survive and prove it is safe to write back into a root heredoc
    // (T-39-32). Nothing on the server has changed yet.
    let config_failed = || "MTPROTO_UPGRADE_FAILED|config".to_string();
    let ProxyRead {
        config: old,
        user_count: old_users,
        raw: old_raw,
    } = read_proxy_config(&handle, app, sudo)
        .await
        .map_err(|_| config_failed())?;
    let domain = old.tls_domain.clone().ok_or_else(config_failed)?;
    let endpoint_port = read_vpn_port(&handle, app, sudo).await.unwrap_or(443);
    if !is_valid_hex_secret(&old.secret)
        || validate_tls_domain(&domain).is_err()
        || validate_mtproto_port(old.port, params.port, endpoint_port).is_err()
    {
        return Err(config_failed());
    }
    // MTP-WR-05: the new file is the existing one with only the app's keys set (the other users,
    // the administrator's keys and comments stay), built now so an unparsable file stops the
    // upgrade here with the server as it is. The text goes out only through the quiet exec.
    let merged = merge_telemt_toml(&old_raw, old.port, &old.secret, &domain)?;
    drop(old_raw);
    let probe_out = exec_command_quiet(&handle, &build_mtproto_upgrade_probe(sudo))
        .await
        .map_err(|_| config_failed())?
        .0;
    let probe = parse_mtproto_upgrade_probe(&probe_out);
    // Already on the pinned proxy: only the fix is missing or broken, so nothing is downloaded,
    // backed up, swapped or restarted (D-06, D-07, MTP-WR-11).
    if fix_only_upgrade(&probe, TELEMT_PIN_VERSION) {
        return reapply_fix_only(app, &handle, sudo, &params, old.port, endpoint_port).await;
    }
    let desired_fix = desired_fix_after_upgrade(probe.state.as_ref());

    // ─── check_file: download and verify the pinned build before anything changes ───
    emit_mtproto_upgrade_step(app, "check_file", "running");
    let staged = async {
        let (arch, libc) = detect_arch_and_libc(&handle, app).await?;
        let asset = pinned_telemt_asset(arch, libc)?;
        stage_telemt(&handle, app, sudo, asset, &new_stage_path()).await
    }
    .await;
    let stage = match staged {
        Ok(stage) => stage,
        Err(_) => {
            emit_mtproto_upgrade_step(app, "check_file", "error");
            return Err("MTPROTO_UPGRADE_FAILED|download".to_string());
        }
    };
    emit_mtproto_upgrade_step(app, "check_file", "done");

    // ─── backup: copy the working proxy aside, on the server, never through the output ───
    emit_mtproto_upgrade_step(app, "backup", "running");
    let backed_up = exec_command_quiet(&handle, &build_telemt_backup(sudo))
        .await
        .map(|(out, _)| out.lines().any(|l| l.trim() == "BACKUP_OK"))
        .unwrap_or(false);
    if !backed_up {
        emit_mtproto_upgrade_step(app, "backup", "error");
        exec_command(&handle, app, &build_stage_cleanup(sudo, &stage))
            .await
            .ok();
        return Err("MTPROTO_UPGRADE_FAILED|backup".to_string());
    }
    emit_mtproto_upgrade_step(app, "backup", "done");

    // ─── update, apply_fix, verify: every failure puts the old proxy back ───
    // A failure inside the swap is a step value, never an early return: the one handler
    // below turns it into a restore and then into the error code.
    let outcome: Result<FixState, UpgradeStep> = async {
        emit_mtproto_upgrade_step(app, "update", "running");
        exec_command(&handle, app, &format!("{sudo}systemctl stop telemt"))
            .await
            .map_err(|_| UpgradeStep::Update)?;
        let placed = exec_command(&handle, app, &build_telemt_install_from_stage(sudo, &stage))
            .await
            .map(|(out, _)| out.contains("INSTALL_BIN_OK"))
            .unwrap_or(false);
        placed.then_some(()).ok_or(UpgradeStep::Update)?;
        // The existing file with the same port, secret and domain that were read above, so the
        // links survive and so do the users and settings the app does not own.
        write_telemt_config_text(&handle, sudo, &merged)
            .await
            .map_err(|_| UpgradeStep::Update)?;
        install_telemt_systemd_unit(&handle, app, sudo, false)
            .await
            .map_err(|_| UpgradeStep::Update)?;
        let running = start_telemt_and_wait(&handle, app, sudo)
            .await
            .map_err(|_| UpgradeStep::Update)?;
        running.then_some(()).ok_or(UpgradeStep::Update)?;
        emit_mtproto_upgrade_step(app, "update", "done");

        emit_mtproto_upgrade_step(app, "apply_fix", "running");
        let fix_state = if desired_fix == FixState::Off {
            // The user switched the fix off earlier; the upgrade respects that.
            FixState::Off
        } else {
            let applied = match build_fix_apply(sudo, old.port, params.port, endpoint_port) {
                Ok(script) => run_fix_apply(&handle, &script).await,
                Err(_) => FixApplyOutcome::Failed,
            };
            // D-24: a fix that fails to apply fails this step, and the old proxy comes back.
            fix_state_for_upgrade(applied).ok_or(UpgradeStep::ApplyFix)?
        };
        emit_mtproto_upgrade_step(app, "apply_fix", "done");

        // Same links or no upgrade: re-read the file and ask the service.
        emit_mtproto_upgrade_step(app, "verify", "running");
        let reread = read_proxy_config(&handle, app, sudo)
            .await
            .map_err(|_| UpgradeStep::Verify)?;
        let (active_out, _) =
            exec_command(&handle, app, &format!("{sudo}systemctl is-active telemt"))
                .await
                .map_err(|_| UpgradeStep::Verify)?;
        (config_unchanged(&old, &reread.config)
            && reread.user_count == old_users
            && active_out.trim() == "active")
            .then_some(())
            .ok_or(UpgradeStep::Verify)?;
        // R2-MTP-WR-01: one `is-active` answer is not enough. The server must also say the new
        // proxy stayed up, did not restart and listens on its own port, or the upgrade is
        // undone and the old proxy comes back.
        telemt_settled(&handle, sudo, Some(old.port))
            .await
            .then_some(())
            .ok_or(UpgradeStep::Verify)?;
        let state_text = render_mtproto_state(TELEMT_PIN_VERSION, &fix_state);
        let (_, state_code) =
            exec_command_quiet(&handle, &build_mtproto_state_write(sudo, &state_text))
                .await
                .map_err(|_| UpgradeStep::Verify)?;
        (state_code == 0).then_some(()).ok_or(UpgradeStep::Verify)?;
        emit_mtproto_upgrade_step(app, "verify", "done");
        Ok(fix_state)
    }
    .await;

    if let Err(step) = outcome {
        emit_mtproto_upgrade_step(app, step.event_key(), "error");
        // The session that ran the swap may be the very thing that failed, so the restore
        // opens its own connection (MTP-WR-04). The restore script reads the fix choice from
        // the copied state file and deletes the backup folder itself only when every step
        // worked, so a failed restore leaves the copy for the user. The failure code is
        // decided only after this attempt: RESTORE_FAILED means the attempt really failed.
        // Before it, one bounded probe of the session that ran the swap tells a cut connection
        // from a failed step (G-39-16): the fix never ran on a dead session, so its failure must
        // not lead the user to the forced reinstall.
        let connection_lost = session_is_lost(&handle).await;
        let (restored, fresh) = restore_over_fresh_session(app, &params).await;
        if restored {
            // The download is only a staging folder. After a failed restore nothing is
            // cleaned: the server is the user's to inspect, with the backup beside it.
            if let Some(fresh) = &fresh {
                exec_command(fresh, app, &build_stage_cleanup(sudo, &stage))
                    .await
                    .ok();
            }
        }
        return Err(upgrade_failure_code(step, restored, connection_lost));
    }

    // Verified, so this is the point of no return: the commit mark goes in first, so a
    // cleanup that fails below leaves a folder the next run deletes instead of restoring.
    // Then the copy of the old proxy is no longer needed. Each goes over the session in hand
    // when it answers exit 0, otherwise over a fresh one (R2-MTP-WR-02); the cleanup and the
    // status read continue over the fresh session when the commit opened one. A commit that
    // reached no session does not undo a verified upgrade: the next run's settle check sees a
    // settled proxy and sets the copy aside instead of restoring it.
    let (_, commit_fresh) =
        exec_on_any_session(app, &params, &handle, &build_backup_commit(sudo)).await;
    let session = commit_fresh.as_ref().unwrap_or(&handle);
    let (_, cleanup_fresh) =
        exec_on_any_session(app, &params, session, &build_backup_cleanup(sudo)).await;
    let session = cleanup_fresh.as_ref().unwrap_or(session);
    open_own_proxy_port(session, app, sudo).await;
    mtproto_get_status(app, session, &params.host).await
}

// ═══════════════════════════════════════════════════════════════
//   mtproto_reinstall_clean — the confirmed forced path (Phase 39, D-24, D-05)
// ═══════════════════════════════════════════════════════════════

/// Where the proxy secret of an install comes from.
///
/// No `Debug`: the `Use` variant carries a secret, and a secret must never reach a format
/// string by accident.
#[derive(Clone, Default)]
pub(crate) enum SecretPolicy {
    /// Keep the secret already in the config when it is valid, else make a new one. This is
    /// what a plain install does (idempotent re-run keeps the links).
    #[default]
    ReuseIfValid,
    /// Always make a new secret: the clean reinstall issues new links (D-05, D-24).
    Fresh,
    /// Use exactly this secret; it must be 32 hex characters. The replacement of a foreign
    /// proxy pins the secret it read so the old links keep working (D-09).
    Use(String),
}

/// What differs between the plain install and the clean reinstall.
#[derive(Clone, Default)]
pub(crate) struct InstallOptions {
    /// A domain chosen by the user. `None` keeps the default: the server's own hostname or IP.
    pub(crate) tls_domain: Option<String>,
    pub(crate) secret: SecretPolicy,
    /// The user confirmed replacing a proxy this app did not install (D-09). Only
    /// `mtproto_replace_foreign` sets it; without it a server whose telemt has no ownership
    /// marker is refused with `MTPROTO_FOREIGN_PRESENT` before anything changes.
    pub(crate) replace_foreign: bool,
    /// Remove the rules a MEKO script left on the proxy port as part of the confirmed
    /// replacement, so the app's limiter is the only one (D-09).
    pub(crate) remove_meko_leftovers: bool,
    /// Keep a copy of the running proxy before the first change and put it back over a fresh
    /// session when anything fails before the new proxy is active (gap 1: the clean reinstall
    /// and the confirmed replacement). The plain install leaves it off.
    pub(crate) backup_and_restore: bool,
    /// The port the proxy being replaced listens on. Its firewall rule is closed after the new
    /// proxy is active, never before.
    pub(crate) previous_port: Option<u16>,
    /// The proxy is only wanted for WEB (phase 47): MTProto listens on loopback, so its port is
    /// never open to anybody, not even until WEB is there.
    pub(crate) loopback_only: bool,
    /// A step of the chain of phase 47: the window asks for the links after its last step.
    pub(crate) in_chain: bool,
}

/// 16 random bytes as 32 lowercase hex characters, the shape telemt expects.
fn generate_secret() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Pick the secret for an install. `existing` is the secret found in the current config
/// (only read for [`SecretPolicy::ReuseIfValid`]). A given secret that is not 32 hex
/// characters is refused with `TELEMT_SECRET_INVALID`; nothing here ever logs a secret.
pub(crate) fn resolve_secret(
    policy: SecretPolicy,
    existing: Option<&str>,
) -> Result<String, String> {
    match policy {
        SecretPolicy::Fresh => Ok(generate_secret()),
        SecretPolicy::ReuseIfValid => Ok(match existing {
            Some(secret) if is_valid_hex_secret(secret) => secret.to_string(),
            _ => generate_secret(),
        }),
        SecretPolicy::Use(secret) => {
            if is_valid_hex_secret(&secret) {
                Ok(secret)
            } else {
                Err("TELEMT_SECRET_INVALID".to_string())
            }
        }
    }
}

/// Refuse bad options before any connection is opened: a domain outside the whitelist and
/// a given secret that is not hex never reach a root heredoc (S-02).
pub(crate) fn validate_install_options(opts: &InstallOptions) -> Result<(), String> {
    if let Some(domain) = &opts.tls_domain {
        validate_tls_domain(domain)?;
    }
    if let SecretPolicy::Use(secret) = &opts.secret {
        if !is_valid_hex_secret(secret) {
            return Err("TELEMT_SECRET_INVALID".to_string());
        }
    }
    Ok(())
}

/// Replace an app-installed proxy with a clean one: new secret, the given port and an
/// optional chosen domain (D-24 forced update, D-05 domain change).
///
/// This is the one-way path: every shared `tg://` link stops working, but only once the new
/// proxy is active (D-24, D-05). It runs only when the user confirmed that in the UI, never
/// from the upgrade. Options and port are checked before the first change and a foreign
/// proxy is refused. Nothing on the server changes before the pinned file is downloaded and
/// verified, the port is checked and a copy of the running proxy exists; a failure after
/// that puts the copy back. The old port's firewall rule is closed after the new proxy runs.
/// The installation keeps the cancel flag of the plain install.
pub async fn mtproto_reinstall_clean(
    app: &tauri::AppHandle,
    params: SshParams,
    mtproto_port: u16,
    tls_domain: Option<String>,
    cancel_flag: Arc<AtomicBool>,
) -> Result<MtProtoStatus, String> {
    let opts = InstallOptions {
        tls_domain,
        secret: SecretPolicy::Fresh,
        ..InstallOptions::default()
    };
    validate_install_options(&opts)?;
    validate_mtproto_port(mtproto_port, params.port, 0)?;

    let handle = params.connect_with_app(app.clone()).await?;
    let sudo = detect_sudo(&handle, app).await;

    // Only the app's own proxy is replaced (T-39-34).
    let (marker_out, _) = exec_command(&handle, app, &build_mtproto_marker_probe(sudo)).await?;
    if !marker_out.contains("MARKER_PRESENT") {
        return Err("MTPROTO_NOT_OURS".to_string());
    }

    // The VPN endpoint port is known only now; the new port is checked against it before the
    // old proxy is touched, so a refused port never leaves the server without a proxy.
    let endpoint_port = read_vpn_port(&handle, app, sudo).await.unwrap_or(443);
    validate_mtproto_port(mtproto_port, params.port, endpoint_port)?;

    // The old port comes from the grep builder, so no secret is read.
    let (port_out, _) = exec_command(&handle, app, &build_telemt_port_read(sudo)).await?;
    let current_port = parse_telemt_port_line(&port_out);
    drop(handle);

    let opts = InstallOptions {
        backup_and_restore: true,
        previous_port: Some(current_port),
        ..opts
    };
    run_telemt_install(app, params, mtproto_port, opts, cancel_flag).await
}

// ═══════════════════════════════════════════════════════════════
//   Replacing a proxy this app did not install (Phase 39, D-09)
// ═══════════════════════════════════════════════════════════════

/// Port used for the replacement when the foreign config gives none (D-09).
const FOREIGN_DEFAULT_PORT: u16 = 8443;

/// Path of the proxy binary the app installs and a hand-made or third-party setup also uses.
const TELEMT_BINARY_PATH: &str = "/bin/telemt";

/// The other two files that say a telemt is set up: its config and its systemd unit.
const TELEMT_CONFIG_PATH: &str = "/etc/telemt/telemt.toml";
const TELEMT_UNIT_PATH: &str = "/etc/systemd/system/telemt.service";

/// The settings of a foreign telemt that make its `tg://` links: port, secret, domain.
///
/// No `Debug` on purpose: the secret must never reach a format string by accident.
pub(crate) struct ForeignTelemtConfig {
    pub(crate) port: u16,
    pub(crate) secret: String,
    pub(crate) tls_domain: Option<String>,
}

/// Read a foreign `telemt.toml` that has exactly one user. Anything that would make the
/// replacement guess returns `None`: invalid TOML, several users, a secret that is not 32 hex
/// characters, a missing or impossible port, a domain outside the whitelist. Every value that
/// passes is later written into a root heredoc, so each is checked here (S-02).
///
/// The dialog promises that the old links go on working, so a config with links the app's own
/// proxy does not serve is `None` too: the classic and secure modes (the app's proxy knows only
/// Fake-TLS), and a missing domain (telemt then uses a default of its own, and that name is part of
/// every link).
pub(crate) fn parse_telemt_toml_single_user(raw: &str) -> Option<ForeignTelemtConfig> {
    let doc = raw.parse::<toml::Value>().ok()?;
    let mode_is_on = |name: &str| {
        doc.get("general")
            .and_then(|general| general.get("modes"))
            .and_then(|modes| modes.get(name))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false)
    };
    if mode_is_on("classic") || mode_is_on("secure") {
        return None;
    }
    let users = doc.get("access")?.get("users")?.as_table()?;
    if users.len() != 1 {
        return None;
    }
    let secret = users.values().next()?.as_str()?;
    if !is_valid_hex_secret(secret) {
        return None;
    }
    let port = doc
        .get("server")?
        .get("port")?
        .as_integer()
        .and_then(|n| u16::try_from(n).ok())
        .filter(|p| *p != 0)?;
    let tls_domain = doc
        .get("censorship")
        .and_then(|c| c.get("tls_domain"))
        .and_then(|d| d.as_str())
        .filter(|domain| !domain.is_empty())?;
    validate_tls_domain(tls_domain).ok()?;
    Some(ForeignTelemtConfig {
        port,
        secret: secret.to_string(),
        tls_domain: Some(tls_domain.to_string()),
    })
}

/// Number of users in `[access.users]`; 0 for invalid TOML or a missing table.
fn count_telemt_users(raw: &str) -> usize {
    raw.parse::<toml::Value>()
        .ok()
        .and_then(|doc| {
            doc.get("access")?
                .get("users")?
                .as_table()
                .map(|users| users.len())
        })
        .unwrap_or(0)
}

/// Does the config carry telemt's own MSS or SYN-limit keys (`client_mss*`, `synlimit*`) in
/// any table? Line based, so it also answers for a file that is not valid TOML. The
/// replacement renders a fresh config without them (D-02); this only lets the summary say so.
fn has_mss_or_synlimit(raw: &str) -> bool {
    raw.lines().any(|line| {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with('[') {
            return false;
        }
        let Some((key, _)) = line.split_once('=') else {
            return false;
        };
        key.split('.').any(|part| {
            let part = part.trim().trim_matches(|c| c == '"' || c == '\'');
            part.starts_with("client_mss") || part.starts_with("synlimit")
        })
    })
}

/// What the confirmation dialog needs to know about a proxy found on the server. Holds no
/// secret and no domain: only counts, flags and the port (D-29).
///
/// `readable` means the config could be read and its port, secret and domain extracted
/// (exactly one user), so the old links can be kept. `user_count` says why when it is false.
#[derive(Clone, Serialize)]
pub struct ForeignProbe {
    pub installed: bool,
    #[serde(rename = "managedByUs")]
    pub managed_by_us: bool,
    pub readable: bool,
    pub port: u16,
    #[serde(rename = "userCount")]
    pub user_count: usize,
    #[serde(rename = "mekoRules")]
    pub meko_rules: bool,
    #[serde(rename = "mekoSysctl")]
    pub meko_sysctl: bool,
    #[serde(rename = "hasMssOrSynlimit")]
    pub has_mss_or_synlimit: bool,
    /// The proxy is the official MTProxy, not a telemt (D-09): its links cannot be kept, so
    /// the replacement issues a fresh secret.
    #[serde(rename = "legacyMtproxy")]
    pub legacy_mtproxy: bool,
}

/// Four fixed-token checks in one command: is there a `/bin/telemt`, a
/// `/etc/telemt/telemt.toml`, a `/etc/systemd/system/telemt.service`, and does the app's
/// ownership marker exist. Nothing is read from any of the files.
pub(crate) fn build_foreign_presence_probe(sudo: &str) -> String {
    format!(
        "{sudo}test -f {TELEMT_BINARY_PATH} && echo BIN_PRESENT || echo BIN_ABSENT\n\
{sudo}test -f {TELEMT_CONFIG_PATH} && echo CONF_PRESENT || echo CONF_ABSENT\n\
{sudo}test -f {TELEMT_UNIT_PATH} && echo UNIT_PRESENT || echo UNIT_ABSENT\n\
{marker}",
        marker = build_marker_presence_snippet(sudo)
    )
}

/// `(a proxy file is present, marker present)` from [`build_foreign_presence_probe`] output.
/// The first value is true when any of the binary, the config or the unit exists.
pub(crate) fn parse_foreign_presence(out: &str) -> (bool, bool) {
    let has = |token: &str| out.lines().any(|l| l.trim() == token);
    (
        has("BIN_PRESENT") || has("CONF_PRESENT") || has("UNIT_PRESENT"),
        has("MARKER_PRESENT"),
    )
}

/// Should a plain install stop because a proxy is there that the app did not install? The
/// files alone are not enough to claim it: only the ownership marker proves the app made it.
/// Only the confirmed replacement passes `replace_foreign` (D-09).
pub(crate) fn foreign_install_blocked(
    proxy_present: bool,
    marker: bool,
    replace_foreign: bool,
) -> bool {
    proxy_present && !marker && !replace_foreign
}

/// Decide what the confirmed replacement installs. A readable single-user config keeps its
/// port, secret and domain, so every old `tg://` link still works. Otherwise (an unreadable
/// config, or the official MTProxy, whose links cannot be kept) the proxy gets a fresh secret
/// on the foreign port (8443 when none is known) and the old links stop, which the
/// confirmation already said. MEKO rules are removed only when the probe found some.
pub(crate) fn plan_foreign_replacement(
    probe: &ForeignProbe,
    config: Option<ForeignTelemtConfig>,
) -> (u16, InstallOptions) {
    match config {
        Some(cfg) => (
            cfg.port,
            InstallOptions {
                tls_domain: cfg.tls_domain,
                secret: SecretPolicy::Use(cfg.secret),
                replace_foreign: true,
                remove_meko_leftovers: probe.meko_rules,
                backup_and_restore: true,
                ..InstallOptions::default()
            },
        ),
        None => (
            if probe.port == 0 {
                FOREIGN_DEFAULT_PORT
            } else {
                probe.port
            },
            InstallOptions {
                tls_domain: None,
                secret: SecretPolicy::Fresh,
                replace_foreign: true,
                remove_meko_leftovers: probe.meko_rules,
                // The official MTProxy has no telemt to copy; the install stops it first and
                // starts it again on a failure before the new proxy is committed.
                backup_and_restore: !probe.legacy_mtproxy,
                ..InstallOptions::default()
            },
        ),
    }
}

/// Look at a proxy the app may not have installed. The parsed config (secret included) is
/// returned to the caller for the replacement and never leaves this module: the config is
/// read with the quiet exec, so nothing reaches the log channel, and `ForeignProbe` carries
/// no secret (T-39-51).
async fn probe_foreign(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
) -> Result<(ForeignProbe, Option<ForeignTelemtConfig>), String> {
    let (presence_out, _) = exec_command(handle, app, &build_foreign_presence_probe(sudo)).await?;
    let (present, marker) = parse_foreign_presence(&presence_out);
    let mut probe = ForeignProbe {
        installed: present,
        managed_by_us: marker,
        readable: false,
        port: 0,
        user_count: 0,
        meko_rules: false,
        meko_sysctl: false,
        has_mss_or_synlimit: false,
        legacy_mtproxy: false,
    };
    // Nothing to read when there is no proxy, or when it is the app's own.
    // No telemt file at all: the official MTProxy is the other proxy the app did not install.
    // Its links cannot be kept, so nothing is read from it; only the port digits come back.
    if !present {
        let (legacy_out, _) = exec_command_quiet(handle, &build_legacy_mtproxy_probe(sudo)).await?;
        let legacy = parse_legacy_mtproxy_probe(&legacy_out);
        if legacy.present {
            return Ok((
                ForeignProbe {
                    installed: true,
                    port: legacy.port,
                    legacy_mtproxy: true,
                    ..probe
                },
                None,
            ));
        }
    }
    if !present || marker {
        return Ok((probe, None));
    }

    let (raw, _) = exec_command_quiet(
        handle,
        &format!("{sudo}cat /etc/telemt/telemt.toml 2>/dev/null || echo ''"),
    )
    .await?;
    let config = parse_telemt_toml_single_user(&raw);
    probe.readable = config.is_some();
    probe.user_count = count_telemt_users(&raw);
    probe.has_mss_or_synlimit = has_mss_or_synlimit(&raw);
    probe.port = match &config {
        Some(cfg) => cfg.port,
        None => proxy_port(&raw),
    };
    if probe.port == 0 {
        // The grep builder prints the port digits only, so it is safe on the logging exec.
        let (port_out, _) = exec_command(handle, app, &build_telemt_port_read(sudo)).await?;
        probe.port = parse_telemt_port_line(&port_out);
    }

    // MEKO's script leaves its own rules and files: report them so the dialog can say what
    // the replacement removes. The probe only reads (quiet exec: the port file is free text).
    let (meko_out, _) = exec_command_quiet(handle, &build_meko_leftover_probe(sudo)).await?;
    let meko = parse_meko_leftovers(&meko_out);
    probe.meko_rules = meko.rules;
    probe.meko_sysctl = meko.sysctl;
    if probe.port == 0 {
        probe.port = meko.port.unwrap_or(0);
    }
    Ok((probe, config))
}

/// What the confirmation dialog shows before a foreign proxy is replaced (D-09). Read only:
/// it changes nothing on the server and returns no secret.
pub async fn mtproto_probe_foreign(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
) -> Result<ForeignProbe, String> {
    let sudo = detect_sudo(handle, app).await;
    let (probe, _config) = probe_foreign(handle, app, sudo).await?;
    Ok(probe)
}

/// Replace a proxy the app did not install with the app's own, after the user confirmed.
///
/// The server is probed again here (the dialog may be old). A server with no proxy, or with
/// the app's own, is refused with `MTPROTO_NOT_FOREIGN`. A readable single-user config keeps
/// its port, secret and domain; otherwise the install issues a fresh secret on the foreign
/// port. The port is checked against the reserved set before anything changes. Nothing else
/// in the app sets `replace_foreign`, so no other flow can take over a foreign proxy.
pub async fn mtproto_replace_foreign(
    app: &tauri::AppHandle,
    params: SshParams,
    cancel_flag: Arc<AtomicBool>,
) -> Result<MtProtoStatus, String> {
    let handle = params.connect_with_app(app.clone()).await?;
    let sudo = detect_sudo(&handle, app).await;
    let (probe, config) = probe_foreign(&handle, app, sudo).await?;
    if !probe.installed || probe.managed_by_us {
        return Err("MTPROTO_NOT_FOREIGN".to_string());
    }
    let (port, opts) = plan_foreign_replacement(&probe, config);

    let endpoint_port = read_vpn_port(&handle, app, sudo).await.unwrap_or(443);
    validate_mtproto_port(port, params.port, endpoint_port)?;
    drop(handle);

    run_telemt_install(app, params, port, opts, cancel_flag).await
}

// ═══════════════════════════════════════════════════════════════
//   mtproto_start / mtproto_stop — pooled, quick state toggles
// ═══════════════════════════════════════════════════════════════
//
// UAT 2026-05-21 — user sees status «Установлен, не запущен» after
// install (or after a reboot / crash-loop give-up by systemd). Without
// a Start button in the modal there's no recovery path — they'd have
// to ssh in and run `systemctl start telemt` by hand. These two verbs
// expose the toggle. Both pull a fresh MtProtoStatus on return so the
// caller can immediately re-render (no extra get_status round-trip).
//
// Phase 17.1 — logic 1:1 Phase 17, только unit name `MTProxy` → `telemt`.
// `Restart=on-failure` (render_telemt_systemd_unit per Plan 01) гарантирует
// что `systemctl stop` НЕ триггерит auto-restart loop (Pitfall 4 mitigation).

pub async fn mtproto_start(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    host: &str,
) -> Result<MtProtoStatus, String> {
    let sudo = detect_sudo(handle, app).await;
    // `systemctl start` is fire-and-forget; service may take a beat to
    // bind its port and complete TLS init. Same 6×1s retry pattern as
    // install — accommodates Ubuntu 24.04's «activating» → «active»
    // window without flagging a false START_FAILED for a service that's
    // actually about to come up.
    exec_command(handle, app, &format!("{sudo}systemctl start telemt")).await?;
    for attempt in 0..6 {
        let (out, _) =
            exec_command(handle, app, &format!("{sudo}systemctl is-active telemt")).await?;
        if out.trim() == "active" {
            break;
        }
        if attempt < 5 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
    open_own_proxy_port(handle, app, sudo).await;
    // Re-read full status (port + secret + proxy_link).
    mtproto_get_status(app, handle, host).await
}

pub async fn mtproto_stop(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    host: &str,
) -> Result<MtProtoStatus, String> {
    let sudo = detect_sudo(handle, app).await;
    exec_command(
        handle,
        app,
        &format!("{sudo}systemctl stop telemt 2>/dev/null; echo STOP_OK"),
    )
    .await?;
    mtproto_get_status(app, handle, host).await
}

// ─── Phase 39 plan 05, task 2: the fix switch (D-06) and the overview signal (D-07) ───

/// Root script that removes the fix and nothing else (D-06 switch-off): the unit, its
/// table, the rules file. The proxy, its port, secret and links are not touched and the
/// proxy is not restarted. The caller records `fix=off` in the state file afterwards.
pub(crate) fn build_fix_toggle_off(sudo: &str) -> String {
    let delim = format!("FIXOFF_EOF_{}", uuid::Uuid::new_v4().simple());
    format!(
        "{sudo}bash <<'{delim}'\n{}{delim}\n",
        super::server_mtproto_fix::build_fix_remove_fragment()
    )
}

/// The overview flag: an app-installed proxy whose upgrade is due (D-07). A foreign proxy
/// (no marker) never qualifies.
pub(crate) fn mtproto_fix_available(probe: &UpgradeProbe) -> bool {
    probe.marker && needs_upgrade(probe, TELEMT_PIN_VERSION)
}

/// One read-only probe for the server overview. Any failure reads as "nothing due": the
/// overview must not show an error because of an optional mark.
pub(crate) async fn probe_mtproto_fix_available(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> bool {
    match exec_command_quiet(handle, &build_mtproto_upgrade_probe(sudo)).await {
        Ok((out, _)) => mtproto_fix_available(&parse_mtproto_upgrade_probe(&out)),
        Err(_) => false,
    }
}

/// Gate for the switch: only a proxy this app installed (marker) and that already has a
/// state file may be toggled. An older proxy gets the fix through the upgrade (D-07).
pub(crate) fn toggle_precheck(
    probe: &UpgradeProbe,
) -> Result<super::server_mtproto_fix::MtProtoServerState, String> {
    if !probe.marker {
        return Err("MTPROTO_NOT_OURS".to_string());
    }
    probe
        .state
        .clone()
        .ok_or_else(|| "MTPROTO_UPGRADE_REQUIRED".to_string())
}

/// State recorded after a toggle: off is always `Off`, on records what the apply did.
pub(crate) fn fix_state_after_toggle(enabled: bool, outcome: FixApplyOutcome) -> FixState {
    if enabled {
        fix_state_from_outcome(outcome)
    } else {
        FixState::Off
    }
}

/// Switch the connection fix off or on (D-06) without touching the proxy.
///
/// `ssh_port` is the port of this session: the apply script refuses it as a proxy port.
/// Error codes: `MTPROTO_NOT_OURS` (no ownership marker), `MTPROTO_UPGRADE_REQUIRED` (old
/// proxy without a state file), `MTPROTO_FIX_FAILED` (a command could not run), or the
/// `MTPROTO_PORT_RESERVED|<port>` of the apply builder. The proxy port is read with the
/// grep builder, so no secret leaves the server (D-29).
pub async fn mtproto_set_fix(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    host: &str,
    ssh_port: u16,
    enabled: bool,
) -> Result<MtProtoStatus, String> {
    let sudo = detect_sudo(handle, app).await;
    let fail = |_| "MTPROTO_FIX_FAILED".to_string();

    let (probe_out, _) = exec_command_quiet(handle, &build_mtproto_upgrade_probe(sudo))
        .await
        .map_err(fail)?;
    let state = toggle_precheck(&parse_mtproto_upgrade_probe(&probe_out))?;

    let fix = if enabled {
        let (port_out, _) = exec_command(handle, app, &build_telemt_port_read(sudo))
            .await
            .map_err(fail)?;
        let port = parse_telemt_port_line(&port_out);
        if port == 0 {
            return Err("MTPROTO_FIX_FAILED".to_string());
        }
        let endpoint_port = read_vpn_port(handle, app, sudo).await.unwrap_or(443);
        let script = build_fix_apply(sudo, port, ssh_port, endpoint_port)?;
        fix_state_after_toggle(true, run_fix_apply(handle, &script).await)
    } else {
        exec_command_quiet(handle, &build_fix_toggle_off(sudo))
            .await
            .map_err(fail)?;
        fix_state_after_toggle(false, FixApplyOutcome::Failed)
    };

    // The proxy version already on the server is kept: a toggle never claims an upgrade.
    let telemt = state.telemt.as_deref().unwrap_or("unknown");
    let content = render_mtproto_state(telemt, &fix);
    exec_command_quiet(handle, &build_mtproto_state_write(sudo, &content))
        .await
        .map_err(fail)?;

    mtproto_get_status(app, handle, host).await
}

// ═══════════════════════════════════════════════════════════════
//   mtproto_uninstall — direct connect, surgical telemt cleanup
// ═══════════════════════════════════════════════════════════════

/// Build the surgical telemt/MTProto teardown as a reusable shell fragment.
///
/// Phase 18 / D-02b: extracted from `mtproto_uninstall` so plan 18-04 can FOLD
/// the same teardown into the SINGLE uninstall script (`build_uninstall_script`).
/// The standalone `mtproto_uninstall` command interpolates this fragment into its
/// own `{sudo}bash <<'UUID'` heredoc, so the surgical-cleanup lines carry no inner
/// `sudo` (they run under the sudo-wrapped bash); only the ufw block keeps its
/// explicit `{sudo}` prefixes exactly as before.
///
/// The fragment is BEST-EFFORT (matching the historical `|| true` semantics):
///   - stop + disable + kill telemt, remove the systemd unit, `daemon-reload`
///   - remove `/bin/telemt`, `rm -rf /etc/telemt /opt/telemt`, `userdel -r telemt`
///     (`userdel -r` also removes the home dir; the extra `rm -rf /opt/telemt` is a
///     race guard for when userdel has not finished or the home dir was moved).
///
/// When `port > 0` the fragment ALSO removes the telemt ufw rule BY NUMBER
/// (enumerate `ufw status numbered` for the port, delete highest-number-first).
/// It NEVER uses a broad `ufw delete allow <port>/tcp` port-spec — that could
/// clobber an admin's own bare rule on the same port (T-18-09). When `port == 0`
/// (telemt.toml carried no readable port) no ufw block is emitted.
///
/// H-04 — the ufw block carries three hardening fixes over the Phase-17 form:
///   1. ANCHORED port match `(^|[^0-9]){port}/tcp([^0-9]|$)` (was a bare substring
///      `grep '{port}/tcp'`): a bare match let `443/tcp` also match `8443/tcp`,
///      `43/tcp` match `443/tcp`, etc. — over-deleting a NON-ours admin rule whose
///      port string merely ends with the telemt port. Mirrors Step 5c's anchor.
///   2. SSH-PORT EXCLUSION `grep -vE …{ssh_port}/tcp…`: the SSH allow can never be
///      enumerated here even if it collides/substring-matches the telemt port —
///      restoring the two-guard defence (exclusion + final re-assert) for D-INV-1.
///   3. `{sudo}ufw --force delete "$N"` (was `yes | ufw delete $N`): in this russh
///      exec env `yes` feeds SUDO's stdin, not ufw's, so the confirm is never
///      answered and NOTHING was deleted — the telemt rule silently survived every
///      uninstall. This is the same working form Step 5c uses.
///
/// Pure fn → unit-testable under `cargo test --lib` with no live server. The
/// telemt secret never reaches here: callers read only the `port` for ufw cleanup.
pub(crate) fn build_telemt_teardown(
    sudo: &str,
    port: u16,
    ssh_port: u16,
    nftables_pkg_ours: bool,
) -> String {
    // Surgical cleanup body (best-effort). No inner `sudo`: the caller runs this
    // inside a `{sudo}bash <<'UUID'` heredoc, so the whole body is already root.
    // Phase 18 (18-09): `rm -f /opt/trusttunnel/.tt-installed-mtproto` (the old place; the home
    // is removed below) clears OUR
    // ownership marker so a re-install re-mints it and a future status probe reports
    // managed_by_us=false. Runs in BOTH teardown paths (standalone mtproto_uninstall +
    // the folded full-revert build_uninstall_script). Static path, no inner `sudo`
    // (the whole fragment runs inside the caller's `{sudo}bash <<'UUID'` heredoc).
    let mut fragment = String::from(
        "systemctl stop telemt 2>/dev/null || true\n\
systemctl disable telemt 2>/dev/null || true\n\
pkill -x telemt 2>/dev/null || true\n\
rm -f /etc/systemd/system/telemt.service 2>/dev/null\n\
rm -rf /etc/systemd/system/telemt.service.d 2>/dev/null\n\
systemctl daemon-reload 2>/dev/null || true\n\
rm -f /bin/telemt 2>/dev/null\n\
rm -rf /etc/telemt /opt/telemt 2>/dev/null\n\
rm -f /opt/trusttunnel/.tt-installed-mtproto 2>/dev/null\n\
userdel -r telemt 2>/dev/null || true\n",
    );

    // Phase 39 (D-11): the connection fix goes with the proxy it protects: its unit, table,
    // rules file (in both places) and the state file. No sysctl file exists to remove (D-26).
    fragment.push_str(&super::server_mtproto_fix::build_fix_remove_fragment());
    fragment.push_str("rm -f /opt/trusttunnel/.tt-mtproto-state 2>/dev/null\n");
    // MTP-03: a copy of the proxy kept by an upgrade holds the secret; it goes with the proxy.
    // The old place is removed here, the home below.
    fragment.push_str("rm -rf /opt/trusttunnel/.mtproto-backup 2>/dev/null\n");

    // D-23: purge `nftables` only when the caller proved the app installed it. The proof is
    // the marker read BEFORE this script runs, because the full uninstall deletes
    // /opt/trusttunnel (and the legacy marker) in Step 4 ahead of this fragment, so the shell
    // must not test for the file again. MTP-WR-06: the fragment also simulates the purge and
    // keeps the package (and the marker) when anything besides `nftables` would be removed.
    if nftables_pkg_ours {
        fragment.push_str(&super::server_mtproto_fix::build_nftables_purge_fragment());
    }
    // The MTProto home goes as a whole (marker, state, rules, backup, set-aside copy). The one
    // exception is an nftables marker that is still there after the purge above: the package
    // stayed, and the marker is the proof a later teardown needs, so only the other files are
    // removed then (the set-aside copy holds the old secret and goes in both branches).
    fragment.push_str(&format!(
        "if [ -f {nft} ] || [ -f {legacy_nft} ]; then\n\
  rm -f {marker} {state} {rules} 2>/dev/null\n\
  rm -rf {backup} 2>/dev/null\n\
  rm -rf {aside} 2>/dev/null\n\
else\n\
  rm -rf {home} 2>/dev/null\n\
fi\n",
        nft = super::server_mtproto_fix::NFTABLES_MARKER_PATH,
        legacy_nft = super::server_mtproto_fix::LEGACY_NFTABLES_MARKER_PATH,
        marker = MTPROTO_MARKER_PATH,
        state = super::server_mtproto_fix::MTPROTO_STATE_PATH,
        rules = super::server_mtproto_fix::MTPROTO_FIX_RULES_PATH,
        backup = super::server_mtproto_fix::MTPROTO_BACKUP_DIR,
        aside = super::server_mtproto_fix::MTPROTO_BACKUP_ASIDE_DIR,
        home = super::server_mtproto_fix::MTPROTO_HOME,
    ));
    // Phase 47: the door of WEB in the camouflage site goes with the proxy behind it.
    fragment.push_str(&build_web_files_removal());
    fragment.push_str("echo TELEMT_CLEANUP_OK\n");

    // ufw cleanup BY NUMBER (Phase 17 fix-marathon pattern, H-04-hardened). Enumerate
    // every rule whose `to` column ANCHOR-matches `{port}/tcp` via `ufw status
    // numbered` (catches the IPv4 + IPv6 pair + comment rules), EXCLUDE the SACRED SSH
    // port, sort numbers DESCENDING (deleting renumbers everything below), and delete
    // via `ufw --force delete` (the working non-interactive form).
    //
    // NO broad `ufw delete allow {port}/tcp` fallback (T-18-09 / no-broad-delete): a
    // port-spec delete would also match an admin's bare rule on the same port. The
    // by-number enumeration already removes OUR rule (incl. comment/v6 variants), so
    // the ownership-safe path is by-number ONLY.
    if port > 0 {
        fragment.push_str(&build_ufw_delete_by_number(sudo, port, ssh_port));
        fragment.push_str("echo FW_OK\n");
    }

    fragment
}

/// H-04 shared — the hardened ufw delete-by-number block used by EVERY MTProto/telemt
/// teardown path: the surgical uninstall (`build_telemt_teardown`), the legacy-MTProxy
/// cleanup (`cleanup_legacy_mtproxy`), and the install-cancel rollback
/// (`rollback_telemt_install`). Phase 18's H-04 hardened only the first; the other two
/// kept the Phase-17 form (unanchored substring grep + `yes | ufw delete`, no SSH-port
/// exclusion), so a legacy-port cleanup or an install-cancel could enumerate — and, as
/// root, DELETE — the active SSH allow-rule (a substring-collision like `443` vs the
/// `8443` SSH line) with no re-assert on that path → SACRED-SSH-port brick. Folding all
/// three onto this single builder removes the drift.
///
/// Only a rule with our comment goes: the port may also carry a rule of the admin or the one of
/// the VPN itself, which took the port over from an old proxy.
///
/// Three hardening properties (full rationale on `build_telemt_teardown`):
///   1. ANCHORED port match `(^|[^0-9]){port}/tcp([^0-9]|$)` — never over-matches a
///      superstring port (`443` must not match `8443`/`18443`).
///   2. SACRED-SSH-PORT EXCLUSION `grep -vE …{ssh_port}/tcp…` — the active SSH allow
///      can never be enumerated for deletion, even on a substring collision (D-INV-1).
///   3. `{sudo}ufw --force delete "$N"` — the working non-interactive form; the old
///      `yes | ufw delete $N` fed SUDO's stdin (not ufw's) → the confirm was never
///      answered → a silent no-op that left the telemt rule behind forever.
///
/// Emitted inside the caller's `{sudo}bash <<'UUID'` heredoc; keeps the inner `{sudo}`
/// so it is correct whether or not the outer shell already elevated. Pure → unit-tested.
pub(super) fn build_ufw_delete_by_number(sudo: &str, port: u16, ssh_port: u16) -> String {
    format!(
        "NUMBERS=$(LANGUAGE=C {sudo}ufw status numbered 2>/dev/null | grep -E '(^|[^0-9]){port}/tcp([^0-9]|$)' | grep -vE '(^|[^0-9]){ssh_port}/tcp([^0-9]|$)' | grep -F '# {UFW_COMMENT}' | sed -E 's/^\\[ *([0-9]+)\\].*/\\1/' | sort -rn)\n\
for N in $NUMBERS; do\n\
  {sudo}ufw --force delete \"$N\" >/dev/null 2>&1 || true\n\
done\n",
        sudo = sudo, port = port, ssh_port = ssh_port,
    )
}

/// Phase 17.1 — Surgical uninstall (D-3.7).
///
/// Removes ONLY telemt-related files:
///   - systemd unit `/etc/systemd/system/telemt.service`
///   - binary `/bin/telemt`
///   - config dir `/etc/telemt/` (incl. telemt.toml)
///   - working dir `/opt/telemt/` (создаётся `useradd -m`)
///   - system user `telemt` (`userdel -r` удаляет home dir + mail spool)
///   - ufw rule for proxy port (by-number — Phase 17 fix-marathon pattern)
///
/// Also opportunistically cleans up leftover legacy MTProxy artifacts via
/// `cleanup_legacy_mtproxy` — per D-3.7 «параллельно зачищает остатки
/// старого MTProxy». Best-effort; failures silenced.
///
/// DOES NOT TOUCH (D-3.7 invariant — protocol must keep working):
///   - `/etc/letsencrypt/` (Let's Encrypt certs)
///   - `/opt/trusttunnel/` (protocol state + credentials.toml + hosts.toml)
///   - `/etc/trusttunnel/` (protocol config)
///   - `/usr/local/bin/trusttunnel_endpoint` (sidecar binary)
///   - `certbot.timer` (certificate auto-renewal)
///   - ufw rules для портов 443 / 80 / ssh (протокол firewall)
///
/// D-29: `_secret` local variable named with underscore prefix — Rust
/// convention для intentionally unused. Compiler не warns. Variable lives
/// in stack — никаких logs, no copy в structured outputs. Eventually goes
/// out of scope без leaking secret в emit_log/activity_log channels.
pub async fn mtproto_uninstall(app: &tauri::AppHandle, params: SshParams) -> Result<(), String> {
    let handle = params.connect_with_app(app.clone()).await?;
    let sudo = detect_sudo(&handle, app).await;

    // ─── Read ONLY the port из telemt.toml перед удалением config'а ────
    // C-01: раньше здесь `cat` всего файла через exec_command — а exec_command
    // эхо-ит каждую stdout-строку в лог-канал, поэтому строка секрета
    // `[access.users] trusttunnel = "<hex>"` утекала в лог на КАЖДОМ удалении.
    // Теперь читаем grep'ом только целое число порта — секрет вообще не покидает
    // сервер. Порт нужен для ufw cleanup-by-number.
    let (port_out, _) = exec_command(&handle, app, &build_telemt_port_read(sudo)).await?;
    let port = parse_telemt_port_line(&port_out);

    // ─── Surgical telemt teardown (bulk, best-effort) ──────────
    //
    // The teardown body (surgical cleanup + ufw delete-by-number) is built by the
    // pure, reusable `build_telemt_teardown` so plan 18-04 can fold the SAME
    // teardown into the single uninstall script (D-02b). It is interpolated into a
    // single `{sudo}bash <<'UUID'` heredoc here — the standalone command keeps its
    // exact behavior (best-effort `|| true`, ufw delete-by-number, no broad
    // port-spec delete).
    //
    // UUID heredoc delimiter (S-04 / D-INV-3) — defence in depth: даже если
    // содержимое статично, namespace UUID гарантирует невозможность collision
    // содержимого с EOF substring. `_secret` from telemt.toml is never emitted to
    // any log channel — only `port` is used, for the ufw cleanup (D-29).
    // H-04: thread the active SSH port so the ufw delete can never enumerate the SSH
    // allow (D-INV-1). `params.port` is the port THIS session is riding.
    // Phase 39 (D-23): the nftables ownership is probed first, with a bare `test -f`.
    let addons = {
        let probed = exec_command(
            &handle,
            app,
            &super::server_install::build_addon_marker_probe(sudo),
        )
        .await;
        probed
            .map(|(out, _)| super::server_install::parse_addon_marker_probe(&out))
            .unwrap_or_default()
    };
    let teardown = build_telemt_teardown(sudo, port, params.port, addons.nftables_pkg_ours);
    let cleanup_delim = format!("CLEANEOF_{}", uuid::Uuid::new_v4().simple());
    exec_command(
        &handle,
        app,
        &format!(
            "{sudo}bash <<'{cleanup_delim}'\n{teardown}{cleanup_delim}",
            sudo = sudo,
            cleanup_delim = cleanup_delim,
            teardown = teardown,
        ),
    )
    .await?;

    // ─── Parallel migration cleanup — wipe MTProxy artifacts (D-3.7) ──
    //
    // Best-effort; failures swallowed. Any leftover MTProxy from a
    // corrupted upgrade (например install сломался на step 3 без
    // успешного uninstall) zip'нет здесь, не блокирует uninstall flow.
    // Если MTProxy не installed — детект negative, helper rapidly no-op'нет.
    cleanup_legacy_mtproxy(&handle, app, sudo, params.port)
        .await
        .ok();

    Ok(())
}

// ─── The window's own commands: one change of the proxy per server at a time (phase 47) ───

pub async fn mtproto_upgrade_alone(
    app: &tauri::AppHandle,
    params: SshParams,
) -> Result<MtProtoStatus, String> {
    let _lock = acquire_proxy_lock(&params.host, params.port)?;
    mtproto_upgrade(app, params).await
}

pub async fn mtproto_uninstall_alone(
    app: &tauri::AppHandle,
    params: SshParams,
) -> Result<(), String> {
    let _lock = acquire_proxy_lock(&params.host, params.port)?;
    mtproto_uninstall(app, params).await
}

// ═══════════════════════════════════════════════════════════════
//   Tests for pure helpers (no SSH / no AppHandle required)
// ═══════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    // ─── render_telemt_toml ───────────────────────────────────

    #[test]
    fn renders_valid_toml() {
        let out = render_telemt_toml(
            8443,
            "0123456789abcdef0123456789abcdef",
            "trusttunnel.example.com",
        );
        // Result must parse as valid TOML
        let parsed: toml::Value = toml::from_str(&out).expect("must parse");
        assert_eq!(parsed["server"]["port"].as_integer(), Some(8443));
        assert_eq!(
            parsed["censorship"]["tls_domain"].as_str(),
            Some("trusttunnel.example.com")
        );
        assert_eq!(parsed["general"]["modes"]["tls"].as_bool(), Some(true));
        assert_eq!(
            parsed["access"]["users"]["trusttunnel"].as_str(),
            Some("0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn renders_links_show() {
        // Pitfall 1 — `[general.links] show = "*"` required для journalctl fallback.
        let out = render_telemt_toml(8443, &"0".repeat(32), "x.com");
        assert!(out.contains("[general.links]"));
        assert!(out.contains("show = \"*\""));
    }

    #[test]
    fn renders_server_api_enabled() {
        // D-1.9 — primary parse path для proxy_link (localhost-only admin API).
        let out = render_telemt_toml(8443, &"a".repeat(32), "x.com");
        let parsed: toml::Value = toml::from_str(&out).expect("must parse");
        assert_eq!(parsed["server"]["api"]["enabled"].as_bool(), Some(true));
        assert_eq!(
            parsed["server"]["api"]["listen"].as_str(),
            Some("127.0.0.1:9091")
        );
        let whitelist = parsed["server"]["api"]["whitelist"]
            .as_array()
            .expect("whitelist must be an array");
        assert_eq!(whitelist.len(), 1);
        assert_eq!(whitelist[0].as_str(), Some("127.0.0.1/32"));
        assert_eq!(parsed["server"]["api"]["read_only"].as_bool(), Some(true));
    }

    #[test]
    fn renders_use_middle_proxy_false() {
        // CONTEXT.md scope §Не входит — personal proxy, no MTProto cluster.
        let out = render_telemt_toml(8443, &"a".repeat(32), "x.com");
        let parsed: toml::Value = toml::from_str(&out).expect("must parse");
        assert_eq!(parsed["general"]["use_middle_proxy"].as_bool(), Some(false));
    }

    #[test]
    fn renders_tls_mode_enabled() {
        // D-2.1 — все три mode flags явно проставлены.
        let out = render_telemt_toml(8443, &"a".repeat(32), "x.com");
        let parsed: toml::Value = toml::from_str(&out).expect("must parse");
        let modes = &parsed["general"]["modes"];
        assert_eq!(modes["classic"].as_bool(), Some(false));
        assert_eq!(modes["secure"].as_bool(), Some(false));
        assert_eq!(modes["tls"].as_bool(), Some(true));
    }

    // ─── C-01: port-only telemt.toml read (never leaks the secret) ────

    #[test]
    fn the_port_read_prints_the_port_of_the_server_table_and_nothing_else() {
        use crate::ssh::server::script_harness::ScriptHarness;
        // C-01: exec_command echoes what a command prints, so a whole file would put the secret
        // into the log.
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let said = |text: &str| {
            h.write("/etc/telemt/telemt.toml", text);
            h.run(&build_telemt_port_read("")).stdout.trim().to_string()
        };
        let rendered = render_telemt_toml(8443, &"a".repeat(32), "x.com");
        assert_eq!(said(&rendered), "8443");
        // A listener has a port of its own, also in front of the server table.
        let listeners = "[[server.listeners]]\nip = \"127.0.0.1\"\nport = 18080\n\n";
        assert_eq!(said(&format!("{listeners}{rendered}")), "8443");
        assert_eq!(said(&format!("{rendered}{listeners}")), "8443");
        assert_eq!(said("[ server ] # mine\r\n  port=9443 # open\r\n"), "9443");
        for text in [listeners, "", "[server]\nport = \"8443\"\n", "port = 1\n"] {
            assert_eq!(said(text), "", "{text}");
        }
    }

    #[test]
    fn parse_telemt_port_line_reads_bare_digits() {
        assert_eq!(parse_telemt_port_line("8443\n"), 8443);
        assert_eq!(parse_telemt_port_line("  443  "), 443);
        assert_eq!(parse_telemt_port_line(""), 0);
        assert_eq!(parse_telemt_port_line("\n\n"), 0);
        assert_eq!(parse_telemt_port_line("not-a-number"), 0);
        // Only the first non-empty line is honored (head -1 already caps server-side).
        assert_eq!(parse_telemt_port_line("8443\n9091"), 8443);
    }

    // ─── parse_telemt_toml_minimal ────────────────────────────

    #[test]
    fn parses_existing_telemt_toml() {
        let raw = r#"
[server]
port = 8443

[access.users]
trusttunnel = "0123456789abcdef0123456789abcdef"
"#;
        let (port, secret) = parse_telemt_toml_minimal(raw);
        assert_eq!(port, 8443);
        assert_eq!(secret, "0123456789abcdef0123456789abcdef");
    }

    #[test]
    fn returns_defaults_on_empty() {
        let (port, secret) = parse_telemt_toml_minimal("");
        assert_eq!(port, 0);
        assert_eq!(secret, "");
    }

    #[test]
    fn returns_defaults_on_malformed() {
        let (port, secret) = parse_telemt_toml_minimal("not [valid toml");
        assert_eq!(port, 0);
        assert_eq!(secret, "");
    }

    #[test]
    fn returns_zero_when_port_missing() {
        let raw = r#"
[access.users]
trusttunnel = "0123456789abcdef0123456789abcdef"
"#;
        let (port, secret) = parse_telemt_toml_minimal(raw);
        assert_eq!(port, 0);
        assert_eq!(secret, "0123456789abcdef0123456789abcdef");
    }

    #[test]
    fn returns_empty_secret_when_user_missing() {
        let raw = r#"
[server]
port = 9443
"#;
        let (port, secret) = parse_telemt_toml_minimal(raw);
        assert_eq!(port, 9443);
        assert_eq!(secret, "");
    }

    // ─── parse_proxy_link_from_api_json ───────────────────────

    #[test]
    fn parses_canonical_api_response() {
        let json = r#"{
            "data": [
                { "username": "trusttunnel",
                  "links": { "tls": ["tg://proxy?server=1.2.3.4&port=8443&secret=eeabcd"] } }
            ]
        }"#;
        let link = parse_proxy_link_from_api_json(json).expect("must parse");
        assert!(link.starts_with("tg://proxy?"));
        assert!(link.contains("server=1.2.3.4"));
    }

    #[test]
    fn returns_none_on_malformed_json() {
        assert!(parse_proxy_link_from_api_json("not json").is_none());
    }

    #[test]
    fn returns_none_on_empty_links_array() {
        let json = r#"{"data":[{"links":{"tls":[]}}]}"#;
        assert!(parse_proxy_link_from_api_json(json).is_none());
    }

    // ─── parse_proxy_link_from_journalctl ─────────────────────

    #[test]
    fn extracts_link_from_typical_journal_line() {
        let log = "May 21 10:30:00 host telemt[1234]: Proxy link: tg://proxy?server=1.2.3.4&port=8443&secret=ee0123 (for user 'trusttunnel')\nMay 21 10:30:01 host telemt[1234]: Listening on 0.0.0.0:8443\n";
        let link = parse_proxy_link_from_journalctl(log).expect("must extract");
        assert!(link.starts_with("tg://proxy?"));
        assert_eq!(link, "tg://proxy?server=1.2.3.4&port=8443&secret=ee0123");
    }

    #[test]
    fn returns_none_when_no_link_present() {
        assert!(parse_proxy_link_from_journalctl("normal log line\nno link here").is_none());
    }

    #[test]
    fn picks_latest_link_when_multiple_present() {
        // Reverse-iterate ловит самую свежую (нижнюю) ссылку — typical при перезапусках.
        let log = "old link: tg://proxy?server=1.1.1.1&port=80&secret=eeAAAA\nrestart\nnew link: tg://proxy?server=2.2.2.2&port=8443&secret=eeBBBB";
        let link = parse_proxy_link_from_journalctl(log).expect("must extract");
        assert!(link.contains("server=2.2.2.2"));
    }

    // ─── is_placeholder_server_link / placeholder-filter behaviour ───────────

    #[test]
    fn placeholder_filter_detects_ipv4_any() {
        assert!(is_placeholder_server_link(
            "tg://proxy?server=0.0.0.0&port=8443&secret=ee0123"
        ));
        assert!(is_placeholder_server_link(
            "tg://proxy?server=0.0.0.0&port=5958&secret=eedeadbeef"
        ));
    }

    #[test]
    fn placeholder_filter_detects_ipv6_any() {
        assert!(is_placeholder_server_link(
            "tg://proxy?server=[::]&port=8443&secret=ee0123"
        ));
    }

    #[test]
    fn placeholder_filter_passes_real_ip() {
        assert!(!is_placeholder_server_link(
            "tg://proxy?server=198.51.100.34&port=8443&secret=ee0123"
        ));
        assert!(!is_placeholder_server_link(
            "tg://proxy?server=2001:db8:5:21::1&port=8443&secret=ee0123"
        ));
        assert!(!is_placeholder_server_link(
            "tg://proxy?server=example.com&port=8443&secret=ee0123"
        ));
    }

    #[test]
    fn api_json_skips_placeholder_picks_real_ip() {
        // telemt отдаёт несколько ссылок (IPv4 + IPv6). Если IPv4 — placeholder,
        // парсер должен пропустить и взять IPv6 / следующую с real-IP.
        let json = r#"{
            "data": [
                { "username": "trusttunnel",
                  "links": { "tls": [
                      "tg://proxy?server=0.0.0.0&port=8443&secret=ee0000",
                      "tg://proxy?server=198.51.100.34&port=8443&secret=ee0001"
                  ] } }
            ]
        }"#;
        let link = parse_proxy_link_from_api_json(json).expect("must parse real link");
        assert!(link.contains("server=198.51.100.34"));
        assert!(!link.contains("server=0.0.0.0"));
    }

    #[test]
    fn api_json_returns_none_when_all_placeholder() {
        // Все link'и в payload — placeholder'ы → парсер возвращает None,
        // caller (fetch_proxy_link) делает retry пока telemt не подтянет real IP.
        let json = r#"{
            "data": [
                { "username": "trusttunnel",
                  "links": { "tls": [
                      "tg://proxy?server=0.0.0.0&port=8443&secret=ee0000",
                      "tg://proxy?server=[::]&port=8443&secret=ee0001"
                  ] } }
            ]
        }"#;
        assert!(parse_proxy_link_from_api_json(json).is_none());
    }

    #[test]
    fn journalctl_never_takes_the_link_of_web_for_the_one_of_mtproto() {
        let web = "tg://webproxy?server=proxy.example.com%2Fa1b2c3d4e5f6g7h8i9j0&secret=cN0AAQID";
        let mtproto = "tg://proxy?server=203.0.113.10&port=8443&secret=ee0001";
        assert_eq!(parse_proxy_link_from_journalctl(web), None);
        assert_eq!(
            parse_proxy_link_from_journalctl(&format!("{mtproto}\n{web}\n")).as_deref(),
            Some(mtproto)
        );
    }

    #[test]
    fn journalctl_skips_placeholder_picks_latest_real() {
        // Telemt при старте сначала пишет log с server=0.0.0.0 (placeholder),
        // потом обновляет с реальным IP. Парсер должен взять последнюю НЕ-placeholder.
        let log = "10:01:00 telemt: link tg://proxy?server=0.0.0.0&port=8443&secret=eeAAAA\n\
                   10:01:05 telemt: link tg://proxy?server=198.51.100.34&port=8443&secret=eeBBBB\n";
        let link = parse_proxy_link_from_journalctl(log).expect("must extract real-ip link");
        assert!(link.contains("server=198.51.100.34"));
    }

    #[test]
    fn journalctl_returns_none_when_only_placeholder() {
        let log = "10:01:00 telemt: link tg://proxy?server=0.0.0.0&port=8443&secret=eeAAAA\n";
        assert!(parse_proxy_link_from_journalctl(log).is_none());
    }

    #[test]
    fn placeholder_filter_detects_ipv6_bare() {
        // `server=::` без квадратных скобок — telemt-specific placeholder format
        assert!(is_placeholder_server_link(
            "tg://proxy?server=::&port=8443&secret=ee0123"
        ));
    }

    // ─── looks_like_hostname / rewrite_link_server / parse_telemt_tls_domain_from_toml ─

    #[test]
    fn hostname_check_distinguishes_fqdn_from_ip() {
        assert!(looks_like_hostname("getstarted.neuralslop.ru"));
        assert!(looks_like_hostname("example.com"));
        assert!(looks_like_hostname("a.b.c"));
        // IP — false
        assert!(!looks_like_hostname("198.51.100.34"));
        assert!(!looks_like_hostname("192.168.1.1"));
        assert!(!looks_like_hostname("2001:db8:5:21::1"));
        assert!(!looks_like_hostname("::"));
        // Edge cases — false
        assert!(!looks_like_hostname(""));
        assert!(!looks_like_hostname("localhost")); // no dot → не FQDN
    }

    #[test]
    fn rewrite_link_server_replaces_ip_with_domain() {
        let link = "tg://proxy?server=198.51.100.34&port=8443&secret=ee0123";
        let rewritten = rewrite_link_server(link, "getstarted.neuralslop.ru");
        assert_eq!(
            rewritten,
            "tg://proxy?server=getstarted.neuralslop.ru&port=8443&secret=ee0123"
        );
    }

    #[test]
    fn rewrite_link_server_preserves_rest_of_query() {
        // Secret и port не должны быть тронуты
        let link = "tg://proxy?server=1.2.3.4&port=8443&secret=eedeadbeef676574";
        let rewritten = rewrite_link_server(link, "example.com");
        assert!(rewritten.contains("port=8443"));
        assert!(rewritten.contains("secret=eedeadbeef676574"));
        assert!(rewritten.contains("server=example.com"));
        assert!(!rewritten.contains("server=1.2.3.4"));
    }

    // ─── Item 14 (30.1 milestone review): the rewrite helper is WIRED ──────────────
    //
    // `rewrite_link_server` and `looks_like_hostname` existed, were tested, and were
    // called from nowhere but those two tests — while `fetch_proxy_link` took the target
    // host as `_target_host` and ignored it. The doc comment promised the domain rewrite;
    // the code always returned the raw IP. Those two tests above stayed green throughout,
    // which is why the wiring needs its own guard.

    #[test]
    fn host_rewrite_names_the_domain_when_there_is_one() {
        let link = "tg://proxy?server=198.51.100.34&port=8443&secret=ee0123".to_string();
        let got = apply_host_rewrite(link, Some("getstarted.neuralslop.ru"));
        assert_eq!(
            got, "tg://proxy?server=getstarted.neuralslop.ru&port=8443&secret=ee0123",
            "a Let's Encrypt domain must reach the Telegram link"
        );
    }

    #[test]
    fn host_rewrite_never_invents_a_host() {
        // No domain, an IPv4, an IPv6 and a bare single-label name all fall through
        // untouched — the rewrite may only ever substitute a real FQDN.
        let link = "tg://proxy?server=198.51.100.34&port=8443&secret=ee0123".to_string();
        for target in [
            None,
            Some("198.51.100.34"),
            Some("2001:db8:5:21::1"),
            Some("localhost"),
            Some(""),
        ] {
            assert_eq!(
                apply_host_rewrite(link.clone(), target),
                link,
                "link must be untouched for target_host {target:?}"
            );
        }
    }

    #[test]
    fn a_borrowed_domain_never_replaces_the_address_in_the_link() {
        let link = "tg://proxy?server=198.51.100.34&port=8443&secret=ee0123";
        let shown = |tls_domain: &str, own: &str| {
            apply_host_rewrite(link.to_string(), own_link_host(Some(tls_domain), own))
        };
        // The recommended domain on a server without a name of its own, and on one with a name.
        assert_eq!(shown("borrowed.example", "198.51.100.34"), link);
        assert_eq!(shown("borrowed.example", "vpn.example.com"), link);
        // The server's name could not be read: the address is always right.
        assert_eq!(shown("vpn.example.com", ""), link);
        assert_eq!(
            shown("VPN.example.com", "vpn.example.com"),
            "tg://proxy?server=VPN.example.com&port=8443&secret=ee0123"
        );
        assert_eq!(own_link_host(None, "vpn.example.com"), None);
        assert_eq!(own_link_host(Some(""), ""), None);
    }

    #[test]
    fn host_rewrite_leaves_port_and_secret_alone() {
        // The `secret` query param carries the hex-encoded tls_domain independently of
        // the `server` field — substituting the host must not disturb it.
        let link = "tg://proxy?server=1.2.3.4&port=8443&secret=eedeadbeef676574".to_string();
        let got = apply_host_rewrite(link, Some("example.com"));
        assert!(got.contains("port=8443"), "got: {got}");
        assert!(got.contains("secret=eedeadbeef676574"), "got: {got}");
        assert!(got.contains("server=example.com"), "got: {got}");
    }

    #[test]
    fn fetch_proxy_link_actually_applies_the_host_rewrite() {
        // The defect was a helper that existed and was never called. A unit test over the
        // helper alone would have stayed green for the whole life of the bug, so this
        // guard pins the CALL: every return path of fetch_proxy_link that yields a link
        // must go through the rewrite, and the parameter must no longer be ignored.
        let source = include_str!("./server_mtproto.rs");
        let body = source
            .split("async fn fetch_proxy_link(")
            .nth(1)
            .and_then(|s| s.split("\n/// Phase 17.1 — full rollback").next())
            .unwrap_or("");
        assert!(
            !body.is_empty(),
            "fetch_proxy_link not found — this guard has lost its subject"
        );
        assert!(
            body.contains("let target_host = own_link_host(tls_domain, &own_name);"),
            "only the server's own name may reach the rewrite; body:\n{body}"
        );
        assert_eq!(
            body.matches("return apply_host_rewrite(").count(),
            2,
            "both link-returning paths (API + journalctl) must apply the rewrite; body:\n{body}"
        );
        assert!(
            !body.contains("return link;"),
            "a raw `return link;` bypasses the rewrite and reopens item 14"
        );
    }

    // ─── Item 16 (30.1 milestone review): a foreign secret never crosses IPC ───────
    //
    // `managed_by_us` was computed and never gated `secret`, so `mtproto_get_status` on
    // a telemt instance the app did not install handed that admin's proxy secret to the
    // webview. The D-29 comment beside the read records that this exact leak was already
    // closed on the LOG channel (the read moved to exec_command_quiet); this closes the
    // IPC channel, the other half of the same finding.

    #[test]
    fn a_foreign_secret_is_blanked_in_the_status_payload() {
        assert_eq!(
            status_secret_for_owner("eedeadbeef676574".to_string(), false),
            "",
            "an instance we did not install must not leak its secret to the front end"
        );
    }

    #[test]
    fn our_own_secret_is_returned_unchanged() {
        // The front end must still be able to tell «installed, ours» from «installed,
        // foreign» from «not installed» — only the secret field changes.
        assert_eq!(
            status_secret_for_owner("eedeadbeef676574".to_string(), true),
            "eedeadbeef676574"
        );
    }

    #[test]
    fn the_status_payload_gates_its_secret_on_ownership() {
        // Guards the CALL, like the rewrite guard above: the struct literal must route
        // the secret through the ownership gate rather than moving it in bare.
        let source = include_str!("./server_mtproto.rs");
        let body = source
            .split("pub async fn mtproto_get_status(")
            .nth(1)
            .and_then(|s| s.split("\n// ═══").next())
            .unwrap_or("");
        assert!(
            !body.is_empty(),
            "mtproto_get_status not found — this guard has lost its subject"
        );
        assert!(
            body.contains("secret: status_secret_for_owner(secret, managed_by_us)"),
            "the status payload must gate the secret on ownership; body:\n{body}"
        );
        assert!(
            body.contains("if !active || !mtproto_on || !managed_by_us {"),
            "the link carries the same secret; body:\n{body}"
        );
    }

    #[test]
    fn no_log_call_on_either_ownership_path_receives_the_secret_d29() {
        // D-29 standing rule. A runtime spy is not available here — every log seam in
        // this path (`emit_log`, `emit_mtproto_step`, and `exec_command`'s stdout echo)
        // needs a live `tauri::AppHandle` and a live SSH session. So the assertion is
        // made statically over the whole status path, which covers BOTH ownership
        // branches at once because the branch is data, not control flow: the read is the
        // same read either way.
        let source = include_str!("./server_mtproto.rs");
        let body = source
            .split("pub async fn mtproto_get_status(")
            .nth(1)
            .and_then(|s| s.split("\n// ═══").next())
            .unwrap_or("");
        assert!(!body.is_empty(), "this guard has lost its subject");
        // The secret-bearing telemt.toml read must stay on the NON-echoing exec.
        assert!(
            body.contains("exec_command_quiet("),
            "the telemt.toml read must go through exec_command_quiet — plain exec_command \
             echoes stdout into the deploy-log channel (WR-9 / D-29)"
        );
        // No logging seam may take the secret (or the secret-bearing link) as an argument.
        for seam in [
            "emit_log",
            "emit_mtproto_step",
            "log_app",
            "eprintln!",
            "println!",
        ] {
            assert!(
                !body.contains(seam),
                "the status path must reach no log seam at all, found {seam:?}; if one is \
                 ever added, prove it cannot carry `secret` or `proxy_link` (D-29)"
            );
        }
    }

    #[test]
    fn parse_telemt_tls_domain_extracts_value() {
        let toml = r#"
[server]
port = 8443

[censorship]
tls_domain = "getstarted.neuralslop.ru"
mask = true
"#;
        assert_eq!(
            parse_telemt_tls_domain_from_toml(toml),
            Some("getstarted.neuralslop.ru".to_string())
        );
    }

    #[test]
    fn parse_telemt_tls_domain_returns_none_on_missing() {
        let toml = r#"
[server]
port = 8443
"#;
        assert!(parse_telemt_tls_domain_from_toml(toml).is_none());
    }

    #[test]
    fn parse_telemt_tls_domain_returns_none_on_empty_string() {
        let toml = r#"
[censorship]
tls_domain = ""
"#;
        assert!(parse_telemt_tls_domain_from_toml(toml).is_none());
    }

    // ─── render_telemt_systemd_unit ───────────────────────────

    #[test]
    fn renders_correct_unit_directives() {
        let unit = render_telemt_systemd_unit();
        // Pitfall 4 — Restart=on-failure (NOT always)
        assert!(unit.contains("Restart=on-failure"));
        assert!(!unit.contains("Restart=always"));
        // Security hardening
        assert!(unit.contains("User=telemt"));
        assert!(unit.contains("Group=telemt"));
        assert!(unit.contains("NoNewPrivileges=true"));
        // Privilege boundary
        assert!(unit.contains("AmbientCapabilities=CAP_NET_BIND_SERVICE CAP_NET_ADMIN"));
        assert!(unit.contains("CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_NET_ADMIN"));
        // ExecStart
        assert!(unit.contains("ExecStart=/bin/telemt /etc/telemt/telemt.toml"));
    }

    // ─── Phase 39 plan 67: the official MTProxy is found before any install (G-39-36) ───

    #[test]
    fn legacy_probe_parser_reads_the_tokens() {
        let found = parse_legacy_mtproxy_probe(
            "LEGACY_BIN 1\nLEGACY_UNIT 1\nLEGACY_ENV 0\nLEGACY_ACTIVE 1\nLEGACY_PORT 8443\n",
        );
        assert!(found.present && found.active, "{found:?}");
        assert_eq!(found.port, 8443);

        let none = parse_legacy_mtproxy_probe(
            "LEGACY_BIN 0\nLEGACY_UNIT 0\nLEGACY_ENV 0\nLEGACY_ACTIVE 0\n",
        );
        assert!(!none.present && !none.active, "{none:?}");
        assert_eq!(none.port, 0);

        // A listener of the process alone is enough: the files may be gone.
        let listener = parse_legacy_mtproxy_probe("LEGACY_BIN 0\nLEGACY_LISTENER 9443\n");
        assert!(listener.present && listener.active, "{listener:?}");
        assert_eq!(listener.port, 9443);

        // The env/unit port wins over the listener when both are known.
        let both =
            parse_legacy_mtproxy_probe("LEGACY_ENV 1\nLEGACY_PORT 8443\nLEGACY_LISTENER 9443\n");
        assert_eq!(both.port, 8443);
    }

    #[test]
    fn legacy_probe_parser_reads_garbage_and_huge_ports_as_zero() {
        for bad in [
            "LEGACY_PORT abc",
            "LEGACY_PORT 65536",
            "LEGACY_PORT 99999999999",
            "LEGACY_PORT -5",
            "LEGACY_PORT",
        ] {
            let out = format!("LEGACY_UNIT 1\n{bad}\n");
            let found = parse_legacy_mtproxy_probe(&out);
            assert!(found.present, "{bad}: {found:?}");
            assert_eq!(found.port, 0, "{bad}");
        }
        assert_eq!(
            parse_legacy_mtproxy_probe("LEGACY_UNIT 1\nLEGACY_PORT 65535\n").port,
            65535
        );
        assert_eq!(parse_legacy_mtproxy_probe("").port, 0);
        assert!(!parse_legacy_mtproxy_probe("").present);
    }

    #[test]
    fn status_serializes_the_legacy_flag() {
        let json = serde_json::to_value(MtProtoStatus::not_installed()).expect("serializes");
        assert_eq!(json["legacyMtproxy"], false);
        let mut status = MtProtoStatus::not_installed();
        status.legacy_mtproxy = true;
        let json = serde_json::to_value(&status).expect("serializes");
        assert_eq!(json["legacyMtproxy"], true);
    }

    const FAKE_SECRET: &str = "00112233445566778899aabbccddeeff";

    fn fake_official_mtproxy(h: &crate::ssh::server::script_harness::ScriptHarness) {
        h.write("/opt/MTProxy/mtproto-proxy", "binary\n");
        h.write(
            "/etc/systemd/system/MTProxy.service",
            &format!(
                "[Service]\nExecStart=/opt/MTProxy/mtproto-proxy -u nobody -p 8888 -H 8443 -S {FAKE_SECRET} --aes-pwd proxy-secret proxy-multi.conf -M 1\n"
            ),
        );
        h.set_unit("MTProxy", true, true);
    }

    #[test]
    fn harness_status_probe_reports_an_official_mtproxy_and_its_port() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        fake_official_mtproxy(&h);
        let run = h.run(&build_legacy_mtproxy_probe(""));
        assert_eq!(run.status, 0, "{run:?}");
        for token in [
            "LEGACY_BIN 1",
            "LEGACY_UNIT 1",
            "LEGACY_ENV 0",
            "LEGACY_ACTIVE 1",
            "LEGACY_PORT 8443",
        ] {
            assert!(run.printed(token), "{token} missing: {run:?}");
        }
        assert!(
            !run.stdout.contains(FAKE_SECRET) && !run.stderr.contains(FAKE_SECRET),
            "the unit's -S value must never be printed (T-39-197): {run:?}"
        );
        let found = parse_legacy_mtproxy_probe(&run.stdout);
        assert!(found.present && found.active, "{found:?}");
        assert_eq!(found.port, 8443);
    }

    #[test]
    fn harness_status_probe_takes_the_port_from_the_env_file_first() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        fake_official_mtproxy(&h);
        h.write("/etc/mtproxy.env", "PORT=9443\nSECRET=00112233\n");
        let run = h.run(&build_legacy_mtproxy_probe(""));
        assert!(run.printed("LEGACY_ENV 1"), "{run:?}");
        assert!(run.printed("LEGACY_PORT 9443"), "{run:?}");
        assert!(!run.stdout.contains("00112233"), "{run:?}");
    }

    #[test]
    fn harness_status_probe_reports_nothing_without_mtproxy() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let run = h.run(&build_legacy_mtproxy_probe(""));
        assert_eq!(run.status, 0, "{run:?}");
        assert!(!run.printed("LEGACY_BIN 1"), "{run:?}");
        assert!(!run.printed("LEGACY_UNIT 1"), "{run:?}");
        assert!(!run.printed("LEGACY_ENV 1"), "{run:?}");
        assert!(!run.printed("LEGACY_ACTIVE 1"), "{run:?}");
        assert!(!run.stdout.contains("LEGACY_LISTENER"), "{run:?}");
        assert!(!parse_legacy_mtproxy_probe(&run.stdout).present, "{run:?}");
    }

    #[test]
    fn harness_status_probe_counts_only_a_listener_of_the_mtproxy_process() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.set_ss("LISTEN 0 511 0.0.0.0:80 0.0.0.0:* users:((\"nginx\",pid=7,fd=5))");
        let run = h.run(&build_legacy_mtproxy_probe(""));
        assert!(!parse_legacy_mtproxy_probe(&run.stdout).present, "{run:?}");

        h.set_ss(
            "LISTEN 0 511 0.0.0.0:80 0.0.0.0:* users:((\"nginx\",pid=7,fd=5))\nLISTEN 0 128 [::]:9443 [::]:* users:((\"mtproto-proxy\",pid=9,fd=3))",
        );
        let run = h.run(&build_legacy_mtproxy_probe(""));
        assert!(run.printed("LEGACY_LISTENER 9443"), "{run:?}");
        let found = parse_legacy_mtproxy_probe(&run.stdout);
        assert!(found.present && found.active, "{found:?}");
        assert_eq!(found.port, 9443);
    }

    // ─── TG-04: the link of an official MTProxy that the app did not install ───

    /// What the server prints for processes with these arguments.
    fn mtproxy_processes(processes: &[&str]) -> String {
        let print = |args: &&str| {
            let args: Vec<_> = args
                .split(' ')
                .map(|a| format!("LEGACY_ARG {a}\n"))
                .collect();
            format!(
                "LEGACY_PROCESS\nLEGACY_ARG /opt/MTProxy/mtproto-proxy\n{}",
                args.concat()
            )
        };
        processes.iter().map(print).collect()
    }

    fn mtproxy_link(processes: &[&str]) -> Option<(u16, String)> {
        legacy_mtproxy_link(&mtproxy_processes(processes), "203.0.113.7")
    }

    #[test]
    fn the_link_of_an_mtproxy_carries_its_port_and_its_secret() {
        let link = format!("tg://proxy?server=203.0.113.7&port=8443&secret=dd{FAKE_SECRET}");
        let main = format!(
            "-u nobody -p 8888 -H 8443 -S {FAKE_SECRET} --aes-pwd proxy-secret proxy-multi.conf -M 1"
        );
        assert_eq!(mtproxy_link(&[&main]), Some((8443, link.clone())));
        // The workers have the command line of the main process.
        assert_eq!(mtproxy_link(&[&main, &main]), Some((8443, link.clone())));
        // Other ways to write the same, and a list of ports.
        for args in [
            format!("-H8443 -S{FAKE_SECRET}"),
            format!("--http-ports=8443 --mtproto-secret={FAKE_SECRET}"),
            format!("--mtproto-secret {FAKE_SECRET} --http-ports 8443,9443 --slaves 2"),
        ] {
            assert_eq!(mtproxy_link(&[&args]), Some((8443, link.clone())), "{args}");
        }
    }

    #[test]
    fn the_link_of_an_mtproxy_with_a_domain_is_of_the_fake_tls_kind() {
        let args = format!("-H 443 -S {FAKE_SECRET} -D example.com");
        let (port, link) = mtproxy_link(&[&args]).expect("one secret, one domain");
        assert_eq!(port, 443);
        assert!(
            link.ends_with(&format!("&secret=ee{FAKE_SECRET}6578616d706c652e636f6d")),
            "{link}"
        );
    }

    #[test]
    fn an_mtproxy_that_leaves_a_doubt_gets_no_link() {
        let other = "ffeeddccbbaa99887766554433221100";
        let good = format!("-H 443 -S {FAKE_SECRET}");
        for processes in [
            vec![],
            vec!["-H 443".to_string()],
            vec![format!("-S {FAKE_SECRET}")],
            vec![format!("-H 443 -S {FAKE_SECRET} -S {other}")],
            vec![format!("-H 443 -S {FAKE_SECRET} -D a.example -D b.example")],
            vec![format!("-H 443 -S {FAKE_SECRET} -D 127.0.0.1:8443")],
            vec!["-H 443 -S $SECRET".to_string()],
            vec!["-H 443 -S 0011".to_string()],
            vec![format!("-H 0 -S {FAKE_SECRET}")],
            vec![format!("-H 443 -S {FAKE_SECRET} -H 8443")],
            vec![good.clone(), format!("-H 8443 -S {other}")],
            vec![good.clone(), "-H 443".to_string()],
        ] {
            let processes: Vec<&str> = processes.iter().map(String::as_str).collect();
            assert_eq!(mtproxy_link(&processes), None, "{processes:?}");
        }
        let out = mtproxy_processes(&[&good]);
        for host in ["", "a b", "a&port=1", "имя.рф"] {
            assert_eq!(legacy_mtproxy_link(&out, host), None, "{host:?}");
        }
        assert!(legacy_mtproxy_link(&out, "[2001:db8::7]")
            .is_some_and(|(_, link)| link.contains("server=2001:db8::7&")));
    }

    #[test]
    fn harness_the_link_comes_from_the_process_that_listens() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let args = |pid: u32, args: &str| {
            h.write(
                &format!("/proc/{pid}/cmdline"),
                &format!("/opt/MTProxy/mtproto-proxy {args} ").replace(' ', "\0"),
            );
        };
        args(7, "-H 80 -S ffeeddccbbaa99887766554433221100");
        args(
            9,
            &format!("-u nobody -p 8888 -H 9443 -S {FAKE_SECRET} -M 1"),
        );
        args(
            10,
            &format!("-u nobody -p 8888 -H 9443 -S {FAKE_SECRET} -M 1"),
        );
        h.set_ss(
            "LISTEN 0 511 0.0.0.0:80 0.0.0.0:* users:((\"nginx\",pid=7,fd=5))\n\
LISTEN 0 128 0.0.0.0:8888 0.0.0.0:* users:((\"mtproto-proxy\",pid=9,fd=3),(\"mtproto-proxy\",pid=10,fd=3))\n\
LISTEN 0 128 [::]:9443 [::]:* users:((\"mtproto-proxy\",pid=9,fd=4),(\"mtproto-proxy\",pid=10,fd=4))",
        );
        let run = h.run(&build_legacy_mtproxy_args(""));
        let link = legacy_mtproxy_link(&run.stdout, "proxy.example");
        assert_eq!(
            link,
            Some((
                9443,
                format!("tg://proxy?server=proxy.example&port=9443&secret=dd{FAKE_SECRET}")
            )),
            "{run:?}"
        );

        // The status takes the port of the link, the one that clients use.
        let probe = LegacyMtproxy {
            present: true,
            active: true,
            port: 8443,
        };
        let status = MtProtoStatus::legacy(probe, link.clone());
        assert_eq!(status.port, 9443);
        assert_eq!(status.proxy_link, link.expect("the link").1);
        assert!(status.legacy_mtproxy && !status.managed_by_us && status.secret.is_empty());
        let unclear = MtProtoStatus::legacy(probe, None);
        assert_eq!((unclear.port, unclear.proxy_link.as_str()), (8443, ""));
    }

    #[test]
    fn legacy_mtproxy_blocks_a_plain_install_and_is_replaced_only_after_confirmation() {
        let legacy = parse_legacy_mtproxy_probe(
            "LEGACY_BIN 1\nLEGACY_UNIT 0\nLEGACY_ENV 0\nLEGACY_ACTIVE 1\nLEGACY_PORT 8443\n",
        );
        // No ownership marker, no confirmation: the plain install stops (D-09).
        assert!(foreign_install_blocked(legacy.present, false, false));
        // The confirmed replacement passes.
        assert!(!foreign_install_blocked(legacy.present, false, true));

        let mut probe = probe_for_plan(0, false);
        probe.legacy_mtproxy = true;
        let (port, opts) = plan_foreign_replacement(&probe, None);
        assert_eq!(port, FOREIGN_DEFAULT_PORT, "8443 when the port is unknown");
        assert!(
            matches!(opts.secret, SecretPolicy::Fresh),
            "MTProxy links cannot be kept"
        );
        assert_eq!(opts.tls_domain, None);
        assert!(opts.replace_foreign);
        assert!(!opts.backup_and_restore, "there is no telemt to copy");
        assert_eq!(opts.previous_port, None);

        probe.port = 9443;
        let (port, _) = plan_foreign_replacement(&probe, None);
        assert_eq!(port, 9443, "the old port is kept");
    }

    #[test]
    fn status_probes_a_legacy_mtproxy_only_when_telemt_is_absent_and_quietly() {
        let body = fn_body(concat!("pub async fn ", "mtproto_get_status("));
        let absent = body.find("NOT_INSTALLED").expect("the telemt check");
        let probe = body
            .find("build_legacy_mtproxy_probe(")
            .unwrap_or_else(|| panic!("the status never looks for an MTProxy:\n{body}"));
        let marker = body
            .find("build_mtproto_marker_probe(")
            .expect("marker probe");
        assert!(absent < probe && probe < marker, "{body}");
        assert!(body.contains("parse_legacy_mtproxy_probe("), "{body}");
        let args = body.find("build_legacy_mtproxy_args(").expect("TG-04");
        assert!(probe < args && args < marker, "{body}");
        for at in [probe, args] {
            let near = &body[at.saturating_sub(120)..at];
            assert!(
                near.contains("exec_command_quiet("),
                "the unit and the process hold the old secret:\n{near}"
            );
        }
    }

    #[test]
    fn install_counts_a_legacy_mtproxy_in_the_foreign_block_before_anything_changes() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let probe = body
            .find("build_legacy_mtproxy_probe(")
            .unwrap_or_else(|| panic!("the foreign block ignores the MTProxy:\n{body}"));
        let block = body
            .find("foreign_install_blocked(")
            .expect("foreign block");
        let stage = body.find("stage_telemt(").expect("stage");
        assert!(probe < block && block < stage, "{body}");
        let window = &body[probe.saturating_sub(120)..block];
        assert!(window.contains("exec_command_quiet("), "{window}");
        assert!(window.contains("parse_legacy_mtproxy_probe("), "{window}");
    }

    #[test]
    fn foreign_probe_looks_for_a_legacy_mtproxy_only_without_a_telemt_file() {
        let body = probe_foreign_body();
        let legacy = body
            .find("build_legacy_mtproxy_probe(")
            .unwrap_or_else(|| panic!("the dialog probe ignores the MTProxy:\n{body}"));
        assert!(body.contains("legacy_mtproxy: true"), "{body}");
        let near = &body[legacy.saturating_sub(120)..legacy];
        assert!(near.contains("exec_command_quiet("), "{near}");
    }

    // ─── Phase 39 plan 67: the old MTProxy is stopped first, put back on failure and removed
    //     for real after the commit (G-39-36b, D-08, D-09) ───

    /// The cleanup text as it was before plan 67, kept verbatim as the RED proof: its
    /// `pkill -f` pattern occurs in the very command line the SSH exec runs, so the real tool
    /// kills the shell that is running the cleanup, and everything after it never happens.
    const OLD_LEGACY_CLEANUP: &str = "systemctl stop MTProxy 2>/dev/null; \
         systemctl disable MTProxy 2>/dev/null; \
         pkill -f /opt/MTProxy/mtproto-proxy 2>/dev/null; \
         rm -f /etc/systemd/system/MTProxy.service 2>/dev/null; \
         systemctl daemon-reload 2>/dev/null; \
         rm -rf /opt/MTProxy 2>/dev/null; \
         rm -f /etc/mtproxy.env 2>/dev/null; \
         true";

    #[test]
    fn harness_legacy_cleanup_survives_its_own_pattern_and_removes_every_file() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        fake_official_mtproxy(&h);
        h.write("/etc/mtproxy.env", "PORT=8443\n");
        h.pkill_matches_own_command_line();

        // The old cleanup kills its own shell at the `pkill -f` and leaves the files.
        let old = h.run(OLD_LEGACY_CLEANUP);
        assert!(old.called("pkill -f "), "{old:?}");
        assert_eq!(
            old.status, 143,
            "the shell was killed by its own pattern: {old:?}"
        );
        assert!(
            h.exists("/etc/systemd/system/MTProxy.service"),
            "the old cleanup died before it removed the unit: {old:?}"
        );
        assert!(h.exists("/opt/MTProxy/mtproto-proxy"), "{old:?}");

        // The new removal does not name itself in a kill pattern and removes every file.
        let new = h.run(&build_legacy_mtproxy_removal(""));
        assert_eq!(new.status, 0, "{new:?}");
        assert!(!h.exists("/etc/systemd/system/MTProxy.service"), "{new:?}");
        assert!(!h.exists("/opt/MTProxy"), "{new:?}");
        assert!(!h.exists("/etc/mtproxy.env"), "{new:?}");

        let probe = h.run(&build_legacy_mtproxy_probe(""));
        assert!(
            !parse_legacy_mtproxy_probe(&probe.stdout).present,
            "{probe:?}"
        );
    }

    #[test]
    fn harness_telemt_preflight_survives_its_own_pattern_and_waits_for_the_port() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.pkill_matches_own_command_line();

        // The preflight is the plain exec command: its text is the shell's command line, so a
        // `pkill -f /bin/telemt` ends the shell before the port wait (exit 143).
        let run = h.run(&build_telemt_preflight_cleanup("", 8443));
        assert_eq!(run.status, 0, "the preflight killed its own shell: {run:?}");
        assert!(run.called("systemctl stop telemt"), "{run:?}");
        assert!(run.called("systemctl disable telemt"), "{run:?}");
        assert!(run.called("pkill -x telemt"), "{run:?}");
        assert!(run.called("ss -tlnp"), "the port wait never ran: {run:?}");
    }

    #[test]
    fn harness_pkill_stub_kills_only_a_script_that_names_its_pattern_when_asked_to() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        // Off by default: a script run through a heredoc has no such command line.
        let plain = h.run("pkill -f some-daemon\necho AFTER\n");
        assert!(plain.printed("AFTER"), "{plain:?}");

        h.pkill_matches_own_command_line();
        let full = h.run("pkill -f some-daemon\necho AFTER\n");
        assert!(!full.printed("AFTER"), "{full:?}");
        assert_eq!(full.status, 143, "{full:?}");
        // An exact process name is not matched against a command line.
        let exact = h.run("pkill -x some-daemon\necho AFTER\n");
        assert!(exact.printed("AFTER"), "{exact:?}");
        // A bracketed pattern does not occur in the script text: it survives.
        let bracket = h.run("pkill -f '[s]ome-daemon'\necho AFTER\n");
        assert!(bracket.printed("AFTER"), "{bracket:?}");
    }

    #[test]
    fn harness_legacy_restart_brings_back_an_mtproxy_that_was_running() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        fake_official_mtproxy(&h);

        let stop = h.run(&build_legacy_mtproxy_stop(""));
        assert_eq!(stop.status, 0, "{stop:?}");
        assert!(!h.unit_active("MTProxy"), "{stop:?}");
        assert!(!h.unit_enabled("MTProxy"), "{stop:?}");
        assert!(
            h.exists("/etc/systemd/system/MTProxy.service"),
            "files are kept: {stop:?}"
        );
        assert!(
            h.exists("/opt/MTProxy/mtproto-proxy"),
            "files are kept: {stop:?}"
        );
        assert!(stop.called("pkill -x mtproto-proxy"), "{stop:?}");
        assert!(!stop.called("pkill -f"), "{stop:?}");

        // It was not running before: nothing starts.
        let idle = h.run(&build_legacy_mtproxy_restart("", false));
        assert_eq!(idle.status, 0, "{idle:?}");
        assert!(!h.unit_active("MTProxy"), "{idle:?}");
        assert!(!idle.called("systemctl start"), "{idle:?}");

        // It was running: it is enabled and started again.
        let back = h.run(&build_legacy_mtproxy_restart("", true));
        assert_eq!(back.status, 0, "{back:?}");
        assert!(h.unit_active("MTProxy"), "{back:?}");
        assert!(h.unit_enabled("MTProxy"), "{back:?}");

        // The unit file is gone (an earlier removal): there is nothing to start.
        h.run(&build_legacy_mtproxy_removal(""));
        let gone = h.run(&build_legacy_mtproxy_restart("", true));
        assert_eq!(gone.status, 0, "{gone:?}");
        assert!(!h.unit_active("MTProxy"), "{gone:?}");
    }

    /// The state of a failed replacement of the official MTProxy: MTProxy stopped (its files
    /// kept) and the half-installed new proxy on the server (G-39-57).
    fn half_installed_replacement(h: &crate::ssh::server::script_harness::ScriptHarness) {
        h.pkill_matches_own_command_line();
        fake_official_mtproxy(h);
        let stop = h.run(&build_legacy_mtproxy_stop(""));
        assert_eq!(stop.status, 0, "{stop:?}");
        h.write("/bin/telemt", "binary\n");
        h.write("/etc/telemt/telemt.toml", "[general]\n");
        h.write("/etc/systemd/system/telemt.service", "[Service]\n");
        h.set_unit("telemt", true, true);
    }

    #[test]
    fn harness_a_failed_legacy_replacement_removes_the_new_proxy_and_brings_back_mtproxy() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        half_installed_replacement(&h);

        let recover = h.run(&format!(
            "{}{}",
            build_telemt_install_rollback(""),
            build_legacy_mtproxy_restart("", true)
        ));
        assert_eq!(recover.status, 0, "{recover:?}");
        assert!(!h.exists("/bin/telemt"), "{recover:?}");
        assert!(!h.exists("/etc/telemt"), "{recover:?}");
        assert!(
            !h.exists("/etc/systemd/system/telemt.service"),
            "{recover:?}"
        );
        assert!(!h.unit_active("telemt"), "{recover:?}");
        assert!(!h.unit_enabled("telemt"), "{recover:?}");
        assert!(recover.called("userdel -r telemt"), "{recover:?}");
        assert!(h.unit_active("MTProxy"), "{recover:?}");
        assert!(h.unit_enabled("MTProxy"), "{recover:?}");
        assert!(h.exists("/opt/MTProxy/mtproto-proxy"), "{recover:?}");
        assert!(
            h.exists("/etc/systemd/system/MTProxy.service"),
            "{recover:?}"
        );
        assert!(!recover.called("ufw"), "{recover:?}");
        assert!(!recover.called("pkill -f"), "{recover:?}");

        let probe = h.run(&build_legacy_mtproxy_probe(""));
        assert!(
            parse_legacy_mtproxy_probe(&probe.stdout).active,
            "{probe:?}"
        );
    }

    #[test]
    fn harness_a_failed_legacy_restart_reads_as_not_restored() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        half_installed_replacement(&h);
        h.fail("systemctl", "start MTProxy");

        let recover = h.run(&format!(
            "{}{}",
            build_telemt_install_rollback(""),
            build_legacy_mtproxy_restart("", true)
        ));
        assert_eq!(recover.status, 0, "{recover:?}");
        assert!(!h.exists("/bin/telemt"), "{recover:?}");
        assert!(!h.exists("/etc/telemt"), "{recover:?}");
        assert!(!h.unit_active("MTProxy"), "{recover:?}");
        let probe = h.run(&build_legacy_mtproxy_probe(""));
        assert!(
            !parse_legacy_mtproxy_probe(&probe.stdout).active,
            "{probe:?}"
        );
    }

    #[test]
    fn legacy_restore_failure_code_maps_the_restart_result() {
        for (cause, restored, expected) in [
            (
                "TELEMT_START_FAILED",
                true,
                "MTPROTO_SWAP_RESTORED|TELEMT_START_FAILED",
            ),
            (
                "TELEMT_START_FAILED",
                false,
                "MTPROTO_LEGACY_RESTORE_FAILED|TELEMT_START_FAILED",
            ),
            (
                "MTPROTO_INSTALL_CANCELLED",
                true,
                "MTPROTO_INSTALL_CANCELLED",
            ),
            (
                "MTPROTO_INSTALL_CANCELLED",
                false,
                "MTPROTO_LEGACY_RESTORE_FAILED|MTPROTO_INSTALL_CANCELLED",
            ),
            (
                "MTPROTO_PORT_BUSY|8443|nginx",
                true,
                "MTPROTO_SWAP_RESTORED|MTPROTO_PORT_BUSY",
            ),
            (
                "connection reset by peer",
                false,
                "MTPROTO_LEGACY_RESTORE_FAILED|unknown",
            ),
        ] {
            assert_eq!(
                legacy_restore_failure_code(cause, restored),
                expected,
                "{cause} {restored}"
            );
        }
    }

    #[test]
    fn install_tears_down_the_new_proxy_before_the_legacy_restart_and_maps_the_result() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let section = body
            .find("// ─── Cancel/error rollback")
            .expect("rollback section");
        let after = &body[section..];
        let teardown = after
            .find("build_telemt_install_rollback(sudo)")
            .expect("the new proxy is never removed");
        let restart = after
            .find("build_legacy_mtproxy_restart(")
            .expect("restart");
        let probe = after
            .find("build_legacy_mtproxy_probe(")
            .expect("the restore is never read");
        let mapped = after
            .find("legacy_restore_failure_code(")
            .expect("the result is never mapped");
        assert!(
            teardown < restart && restart < probe && probe < mapped,
            "{after}"
        );
        assert!(after[..teardown].contains("backup_taken.load("), "{after}");
        let slice = &after[teardown..mapped];
        assert!(!slice.contains("ufw"), "{slice}");
        assert!(!slice.contains("build_legacy_mtproxy_removal("), "{slice}");

        let call = body.find("rollback_telemt_install(").expect("call");
        let branch = body[..call].rfind("else if !committed").expect("branch");
        assert!(
            body[branch..call].contains("legacy_present.load("),
            "{body}"
        );
        let tail: String = body[call..].chars().take(200).collect();
        assert!(tail.contains("replace_foreign"), "{tail}");

        let helper = fn_body(concat!("async fn ", "rollback_telemt_install("));
        assert!(
            helper.contains("build_telemt_install_rollback("),
            "{helper}"
        );
        assert!(!helper.contains("rm -f /bin/telemt"), "{helper}");

        let text = build_telemt_install_rollback("");
        assert!(text.ends_with('\n'), "{text:?}");
        for banned in [
            "ufw",
            "MTProxy",
            "mtproxy",
            "nft",
            MTPROTO_MARKER_PATH,
            crate::ssh::server::server_mtproto_fix::MTPROTO_STATE_PATH,
            crate::ssh::server::server_mtproto_fix::MTPROTO_FIX_RULES_PATH,
        ] {
            assert!(!text.contains(banned), "{banned}: {text}");
        }
        for wanted in [
            "rm -f /bin/telemt",
            "rm -rf /etc/telemt /opt/telemt",
            "rm -f /etc/systemd/system/telemt.service",
            "userdel -r telemt",
        ] {
            assert!(text.contains(wanted), "{wanted}: {text}");
        }
    }

    #[test]
    fn legacy_builders_never_use_a_full_command_line_kill_and_remove_files_before_strays() {
        for sudo in ["", "sudo "] {
            let stop = build_legacy_mtproxy_stop(sudo);
            let removal = build_legacy_mtproxy_removal(sudo);
            let restart = build_legacy_mtproxy_restart(sudo, true);
            for text in [&stop, &removal, &restart] {
                assert!(!text.contains("pkill -f"), "{text}");
                assert!(!text.contains("killall"), "{text}");
            }
            assert!(
                stop.contains(&format!("{sudo}pkill -x mtproto-proxy")),
                "{stop}"
            );
            let files = removal
                .find("rm -rf /opt/MTProxy")
                .expect("the folder removal");
            let unit = removal
                .find("rm -f /etc/systemd/system/MTProxy.service")
                .expect("the unit removal");
            let env = removal
                .find("rm -f /etc/mtproxy.env")
                .expect("the env removal");
            let kill = removal
                .find("pkill -x mtproto-proxy")
                .expect("the stray kill");
            assert!(files < kill && unit < kill && env < kill, "{removal}");
            // Each step is best effort, so one failure does not skip the next.
            for line in removal
                .lines()
                .filter(|l| l.contains("rm ") || l.contains("systemctl"))
            {
                assert!(line.contains("|| true"), "{line}");
            }
        }
    }

    #[test]
    fn install_stops_the_old_mtproxy_before_the_preflight_and_never_announces_a_removal() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let stop = body
            .find("build_legacy_mtproxy_stop(")
            .unwrap_or_else(|| panic!("the install never stops the old MTProxy:\n{body}"));
        let preflight = body.find("telemt_preflight_cleanup(").expect("preflight");
        assert!(stop < preflight, "{body}");
        assert!(
            !body.contains("Старый MTProxy"),
            "no Russian text about the removal comes from the backend (G-39-36b)"
        );
        let done = body
            .find("emit_mtproto_step(app, \"cleanup_legacy\", \"done\"")
            .expect("the step ends done");
        assert!(
            body[done..].starts_with("emit_mtproto_step(app, \"cleanup_legacy\", \"done\", \"\")")
        );
        // The removal text itself is never built in the pipeline: only the cleanup helper
        // after the commit runs it.
        assert!(!body.contains("build_legacy_mtproxy_removal("), "{body}");
    }

    #[test]
    fn install_removes_the_old_mtproxy_only_after_the_commit() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let commit = body.find("committed.store(true").expect("commit mark");
        let cleanup = body
            .find("cleanup_legacy_mtproxy(")
            .unwrap_or_else(|| panic!("the old MTProxy is never removed:\n{body}"));
        let firewall = body
            .find("emit_mtproto_step(app, \"open_firewall\", \"running\"")
            .expect("open_firewall step");
        assert!(
            commit < cleanup && cleanup < firewall,
            "removed after the commit and before the new rule opens the port:\n{body}"
        );
        let guard = &body[commit..cleanup];
        assert!(guard.contains("legacy_present.load("), "{guard}");
    }

    #[test]
    fn install_restarts_the_old_mtproxy_on_any_failure_before_the_commit() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let rollback = body
            .find("// ─── Cancel/error rollback")
            .expect("rollback section");
        let after = &body[rollback..];
        let restart = after
            .find("build_legacy_mtproxy_restart(")
            .unwrap_or_else(|| panic!("the old MTProxy is never put back:\n{after}"));
        let window = &after[..restart];
        assert!(window.contains("legacy_was_active.load("), "{window}");
        assert!(window.contains("committed.load("), "{window}");
        assert!(after[restart..].contains("exec_on_any_session("), "{after}");
        assert!(
            !after.contains("build_legacy_mtproxy_removal("),
            "a failed install never removes the old proxy"
        );
    }

    #[test]
    fn cleanup_helper_removes_then_verifies_and_the_uninstall_uses_it() {
        let helper = fn_body(concat!("async fn ", "cleanup_legacy_mtproxy("));
        assert!(!helper.is_empty(), "helper not written");
        let port = helper.find("/etc/mtproxy.env").expect("the PORT= read");
        let removal = helper
            .find("build_legacy_mtproxy_removal(")
            .unwrap_or_else(|| panic!("no safe removal:\n{helper}"));
        let probe = helper
            .find("build_legacy_mtproxy_probe(")
            .unwrap_or_else(|| panic!("no verification:\n{helper}"));
        assert!(port < removal && removal < probe, "{helper}");
        assert!(helper.contains("build_ufw_delete_by_number("), "{helper}");
        assert!(helper.contains("UFWLEG_EOF_"), "{helper}");
        assert!(!helper.contains("pkill -f"), "{helper}");
        let uninstall = fn_body(concat!("pub async fn ", "mtproto_uninstall("));
        assert!(uninstall.contains("cleanup_legacy_mtproxy("), "{uninstall}");
    }

    // ─── is_valid_hex_secret (existing, reused) ───────────────

    #[test]
    fn hex_secret_accepts_32_hex_chars() {
        assert!(is_valid_hex_secret("0123456789abcdef0123456789abcdef"));
    }

    #[test]
    fn hex_secret_rejects_short() {
        assert!(!is_valid_hex_secret("abc"));
    }

    #[test]
    fn hex_secret_rejects_non_hex_chars() {
        // Последний символ `Z` — не hex.
        assert!(!is_valid_hex_secret("0123456789abcdef0123456789ABCDEZ"));
    }

    // ─── extract_process_name_from_ss ─────────────────────────

    #[test]
    fn extracts_single_user_process_name() {
        let line = r#"LISTEN 0 1024 *:8443 *:*    users:(("nginx",pid=123,fd=5))"#;
        assert_eq!(extract_process_name_from_ss(line), Some("nginx".into()));
    }

    #[test]
    fn extracts_first_user_when_multiple_workers() {
        let line = r#"LISTEN 0 511 0.0.0.0:80 0.0.0.0:* users:(("nginx",pid=456,fd=6),("nginx",pid=457,fd=6))"#;
        assert_eq!(extract_process_name_from_ss(line), Some("nginx".into()));
    }

    #[test]
    fn returns_none_when_no_users_block() {
        let line = "LISTEN 0 1024 *:8443 *:*";
        assert_eq!(extract_process_name_from_ss(line), None);
    }

    // ─── build_telemt_teardown (extracted pure fragment, plan 18-03 / D-02b) ──
    //
    // These pin the telemt teardown SURFACE so plan 18-04 can fold the fragment
    // into the single uninstall script without regressing mtproto_uninstall.

    #[test]
    fn telemt_teardown_pins_surgical_cleanup_surface() {
        let s = build_telemt_teardown("sudo ", 8443, 2222, false);
        // systemd lifecycle stop/disable
        assert!(s.contains("systemctl stop telemt"));
        assert!(s.contains("systemctl disable telemt"));
        // kill the running proxy
        assert!(s.contains("pkill -x telemt"));
        // A full-command-line pattern matches the shell that runs this text (G-39-36b class).
        assert!(!s.contains("pkill -f"));
        // unit-file removal + daemon-reload
        assert!(s.contains("rm -f /etc/systemd/system/telemt.service"));
        assert!(s.contains("systemctl daemon-reload"));
        // binary + service user + config/home dirs
        assert!(s.contains("rm -f /bin/telemt"));
        assert!(s.contains("userdel -r telemt"));
        assert!(s.contains("rm -rf /etc/telemt /opt/telemt"));
        // best-effort semantics preserved (|| true guards)
        assert!(s.contains("|| true"));
    }

    // ─── Phase 18 (18-09) MTProto ownership marker ────────────

    #[test]
    fn mtproto_marker_write_touches_the_ownership_marker() {
        // 18-09: a SUCCESSFUL install writes the positive-ownership marker so a LEGACY
        // server (no snapshot) can still have its app-installed MTProto removed.
        let cmd = build_mtproto_marker_write("sudo ");
        assert!(
            cmd.contains(MTPROTO_MARKER_PATH),
            "must touch the marker path: {cmd}"
        );
        assert!(
            cmd.contains("/var/lib/tt-mtproto/.tt-installed-mtproto"),
            "marker path literal: {cmd}"
        );
        // The marker lives outside the VPN folder: the write makes its own home and never
        // creates /opt/trusttunnel, so a server without the VPN never looks half-installed.
        assert!(
            cmd.contains("install -d -m 0755 /var/lib/tt-mtproto"),
            "home created: {cmd}"
        );
        assert!(!cmd.contains("/opt/trusttunnel"), "no VPN folder: {cmd}");
        assert!(cmd.contains("touch"), "idempotent touch: {cmd}");
        // NON-SECRET invariant — the write NEVER embeds the proxy secret.
        assert!(
            !cmd.contains("secret"),
            "marker write must carry no secret: {cmd}"
        );
    }

    #[test]
    fn mtproto_marker_probe_is_a_bare_test_f_no_secret() {
        // 18-09: managed_by_us is derived from a bare `test -f` — reads no file content,
        // so the secret never leaves the server / never reaches the log channel.
        let cmd = build_mtproto_marker_probe("sudo ");
        assert!(
            cmd.contains(&format!("test -f {MTPROTO_MARKER_PATH}")),
            "bare test -f probe: {cmd}"
        );
        assert!(cmd.contains("MARKER_PRESENT"), "emits present token: {cmd}");
        assert!(cmd.contains("MARKER_ABSENT"), "emits absent token: {cmd}");
        // never `cat`s the marker (it is empty anyway) — no content read.
        assert!(
            !cmd.contains("cat "),
            "probe must not cat the marker: {cmd}"
        );
    }

    #[test]
    fn marker_path_moved_to_the_home_and_the_legacy_place_is_kept() {
        assert_eq!(
            MTPROTO_MARKER_PATH,
            "/var/lib/tt-mtproto/.tt-installed-mtproto"
        );
        assert_eq!(
            LEGACY_MTPROTO_MARKER_PATH,
            "/opt/trusttunnel/.tt-installed-mtproto"
        );
    }

    #[test]
    fn marker_probes_accept_the_marker_in_either_place() {
        for cmd in [
            build_mtproto_marker_probe("sudo "),
            build_foreign_presence_probe("sudo "),
        ] {
            assert!(
                cmd.contains(&format!("sudo test -f {MTPROTO_MARKER_PATH}")),
                "new place:\n{cmd}"
            );
            assert!(
                cmd.contains(&format!("sudo test -f {LEGACY_MTPROTO_MARKER_PATH}")),
                "legacy place:\n{cmd}"
            );
            assert!(cmd.contains("MARKER_PRESENT") && cmd.contains("MARKER_ABSENT"));
            assert!(!cmd.contains("cat "), "no content read:\n{cmd}");
        }
    }

    #[test]
    fn telemt_teardown_removes_the_home_and_every_legacy_mtproto_file() {
        let s = build_telemt_teardown("sudo ", 8443, 2222, false);
        assert!(s.contains("rm -rf /var/lib/tt-mtproto"), "{s}");
        for legacy in [
            "rm -f /opt/trusttunnel/.tt-installed-mtproto",
            "rm -f /opt/trusttunnel/.tt-mtproto-state",
            "rm -rf /opt/trusttunnel/.mtproto-backup",
            "/opt/trusttunnel/mtproto-fix.nft",
        ] {
            assert!(s.contains(legacy), "{legacy}:\n{s}");
        }
        let s0 = build_telemt_teardown("sudo ", 0, 2222, false);
        assert!(s0.contains("rm -rf /var/lib/tt-mtproto"), "{s0}");
    }

    #[test]
    fn telemt_teardown_keeps_only_a_surviving_nftables_marker_in_the_home() {
        // When the package purge did not remove the marker (the package stays), the marker
        // is the proof for a later retry, so the home is not removed as a whole then.
        let s = build_telemt_teardown("sudo ", 8443, 2222, true);
        let guard = s
            .find("if [ -f /var/lib/tt-mtproto/.tt-installed-nftables ] || [ -f /opt/trusttunnel/.tt-installed-nftables ]; then")
            .expect("guard on the surviving marker");
        let whole = s
            .find("rm -rf /var/lib/tt-mtproto 2>/dev/null\n")
            .expect("whole-home removal");
        let purge = s.find("apt-get purge").expect("purge");
        assert!(purge < guard && guard < whole, "{s}");
    }

    #[test]
    fn telemt_teardown_removes_the_set_aside_copy_in_both_home_branches() {
        use super::super::server_mtproto_fix::{
            MTPROTO_BACKUP_ASIDE_DIR, MTPROTO_BACKUP_DIR, MTPROTO_HOME,
        };
        assert!(MTPROTO_BACKUP_ASIDE_DIR.starts_with(MTPROTO_HOME));
        for ours in [false, true] {
            let s = build_telemt_teardown("sudo ", 8443, 2222, ours);
            // Branch that keeps the nftables marker: both copies are removed next to each other.
            let keep = s
                .find("if [ -f /var/lib/tt-mtproto/.tt-installed-nftables ]")
                .expect("keep branch");
            let backup = s[keep..]
                .find(&format!("rm -rf {MTPROTO_BACKUP_DIR} 2>/dev/null\n"))
                .expect("backup removal")
                + keep;
            let aside = s[keep..]
                .find(&format!("rm -rf {MTPROTO_BACKUP_ASIDE_DIR} 2>/dev/null\n"))
                .expect("set-aside removal")
                + keep;
            let other = s[keep..].find("\nelse\n").expect("else") + keep;
            assert!(backup < aside && aside < other, "{s}");
            // The other branch removes the whole home, which holds the set-aside copy.
            assert!(
                s.contains("rm -rf /var/lib/tt-mtproto 2>/dev/null\n"),
                "{s}"
            );
        }
    }

    #[test]
    fn telemt_teardown_removes_the_ownership_marker() {
        // 18-09: BOTH teardown paths (standalone mtproto_uninstall + folded full-revert)
        // clear OUR marker so a re-install re-mints it and status reports not-ours after.
        let s = build_telemt_teardown("sudo ", 8443, 2222, false);
        assert!(
            s.contains("rm -f /opt/trusttunnel/.tt-installed-mtproto"),
            "teardown must remove the MTProto ownership marker: {s}"
        );
        // Present even when there is no ufw block (port 0) — the marker is service state,
        // not firewall state.
        let s0 = build_telemt_teardown("sudo ", 0, 2222, false);
        assert!(
            s0.contains("rm -f /opt/trusttunnel/.tt-installed-mtproto"),
            "marker removal must not depend on the ufw block: {s0}"
        );
    }

    #[test]
    fn telemt_teardown_deletes_ufw_by_number_not_by_broad_spec() {
        let port = 8443u16;
        let s = build_telemt_teardown("sudo ", port, 2222, false);
        // by-number enumeration: read `ufw status numbered`, filter our port,
        // delete each matched rule by its NUMBER (highest first).
        assert!(s.contains("ufw status numbered"));
        // NO-BROAD-DELETE property (T-18-09): a `ufw delete allow <port>/tcp`
        // broad port-spec could clobber an admin's bare rule on the same port
        // and is FORBIDDEN — the teardown removes OUR rule by number only.
        let forbidden_broad_port_spec_delete = format!("delete allow {port}/tcp");
        assert!(
            !s.contains(&forbidden_broad_port_spec_delete),
            "forbidden broad ufw port-spec delete present: {forbidden_broad_port_spec_delete}"
        );
    }

    #[test]
    fn telemt_teardown_ufw_delete_is_anchored_ssh_safe_and_noninteractive_h04() {
        // H-04: three fixes over the Phase-17 form.
        let port = 443u16;
        let ssh_port = 2222u16;
        let s = build_telemt_teardown("sudo ", port, ssh_port, false);
        // (1) ANCHORED port match — never a bare `grep '443/tcp'` substring (which would
        //     also match 8443/tcp). Mirrors the Step 5c anchor.
        assert!(
            s.contains(&format!("grep -E '(^|[^0-9]){port}/tcp([^0-9]|$)'")),
            "telemt ufw match must be anchored, not a bare substring: {s}"
        );
        assert!(
            !s.contains(&format!("grep '{port}/tcp'")),
            "bare unanchored grep must be gone: {s}"
        );
        // (2) SSH-port EXCLUSION so the SACRED SSH allow can never be enumerated here.
        assert!(
            s.contains(&format!("grep -vE '(^|[^0-9]){ssh_port}/tcp([^0-9]|$)'")),
            "telemt ufw delete must exclude the SSH port: {s}"
        );
        // (3) WORKING non-interactive delete — `yes | ufw delete` is a no-op in this env.
        assert!(
            s.contains(r#"ufw --force delete "$N""#),
            "must use the working delete form: {s}"
        );
        assert!(
            !s.contains("yes | "),
            "the no-op `yes | ufw delete` trap must be gone: {s}"
        );
    }

    #[test]
    fn ufw_delete_by_number_is_hardened_for_all_three_teardown_paths_cr1() {
        // CR-1 (Phase-18 re-review): the shared builder is the SINGLE source of the
        // H-04 hardening now used by build_telemt_teardown AND the two paths that kept
        // the Phase-17 form — cleanup_legacy_mtproxy + rollback_telemt_install. This
        // pins the three properties on the builder itself so no path can regress.
        //
        // Substring-collision case: legacy/telemt port 443 with SSH moved to 8443 — the
        // old bare `grep '443/tcp'` matched the `8443/tcp` SSH line and (as root) deleted
        // it → server brick. The anchor + SSH exclusion must both defeat that.
        let s = build_ufw_delete_by_number("sudo ", 443, 8443);
        // (1) anchored, not a bare substring
        assert!(
            s.contains("grep -E '(^|[^0-9])443/tcp([^0-9]|$)'"),
            "must be anchored: {s}"
        );
        assert!(
            !s.contains("grep '443/tcp'"),
            "bare unanchored grep must be gone: {s}"
        );
        // (2) SACRED SSH port excluded even though 443 is a substring of 8443
        assert!(
            s.contains("grep -vE '(^|[^0-9])8443/tcp([^0-9]|$)'"),
            "must exclude the SSH port: {s}"
        );
        // (3) working non-interactive delete; the `yes | ufw delete` no-op trap is gone
        assert!(
            s.contains(r#"ufw --force delete "$N""#),
            "must use the working delete form: {s}"
        );
        assert!(
            !s.contains("yes | "),
            "the `yes | ufw delete` trap must be gone: {s}"
        );
    }

    #[test]
    fn a_rule_of_somebody_else_on_the_port_of_the_proxy_stays() {
        let Some(h) = super::super::script_harness::ScriptHarness::new() else {
            return;
        };
        h.set_ufw_status(
            "Status: active\n\n\
             [ 1] 22/tcp                     ALLOW IN    Anywhere                   # SSH (TrustTunnel)\n\
             [ 2] 8443/tcp                   ALLOW IN    Anywhere                   # TrustTunnel VPN\n\
             [ 3] 8443/tcp                   ALLOW IN    203.0.113.0/24\n\
             [ 4] 8443/tcp                   ALLOW IN    Anywhere                   # TrustTunnel MTProto\n\
             [11] 8443/tcp (v6)              ALLOW IN    Anywhere (v6)              # TrustTunnel MTProto\n",
        );
        let run = h.run(&build_ufw_delete_by_number("", 8443, 22));
        let deleted: Vec<&String> = run.calls.iter().filter(|c| c.contains("delete")).collect();
        assert_eq!(deleted, ["ufw --force delete 11", "ufw --force delete 4"]);
    }

    #[test]
    fn telemt_teardown_omits_ufw_block_when_port_zero() {
        // port == 0 means telemt.toml carried no readable port → no ufw cleanup
        // is emitted (mirrors the original `if port > 0` guard); the surgical
        // service/binary/user cleanup is still present.
        let s = build_telemt_teardown("sudo ", 0, 2222, false);
        assert!(!s.contains("ufw status numbered"));
        assert!(s.contains("systemctl stop telemt"));
        assert!(s.contains("userdel -r telemt"));
    }

    // ─── MTP-01 / D-01: pinned telemt, staged and verified before any server change ───

    // Second, independent copy of the researched digest, split so the table stays the only
    // place the full literal appears.
    const X86_GNU_TARBALL: &str = concat!(
        "0570762ddcd79530d666b09e955b955b",
        "b52c9e134cc8b8ed1a0f50ad28d58a0e"
    );
    const X86_GNU_BINARY: &str = "e8ff277bbb8ec4676d6264e593fe2a0d255facec8f1cb305e357a3859198ffd4";

    /// Built locally (not through the table) so the script tests stay independent of the
    /// lookup tests: each fails for its own reason.
    fn sample_asset() -> PinnedTelemtAsset {
        PinnedTelemtAsset {
            arch: "x86_64",
            libc: "gnu",
            asset: "telemt-x86_64-linux-gnu.tar.gz",
            tarball_sha256: X86_GNU_TARBALL,
            binary_sha256: X86_GNU_BINARY,
        }
    }

    fn sample_script() -> String {
        build_telemt_stage_script(
            "sudo ",
            &sample_asset(),
            "DL_EOF_test",
            "/tmp/tt-telemt.Ab12Cd",
        )
    }

    fn is_lower_hex_64(s: &str) -> bool {
        s.len() == 64 && s.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
    }

    #[test]
    fn pinned_x86_64_gnu_carries_the_researched_digests() {
        let a = pinned_telemt_asset("x86_64", "gnu").expect("x86_64/gnu must be pinned");
        assert_eq!(a.asset, "telemt-x86_64-linux-gnu.tar.gz");
        assert_eq!(a.tarball_sha256, X86_GNU_TARBALL);
        assert_eq!(a.binary_sha256, X86_GNU_BINARY);
    }

    #[test]
    fn pinned_table_has_four_entries_with_64_hex_digests() {
        for (arch, libc) in [
            ("x86_64", "gnu"),
            ("x86_64", "musl"),
            ("aarch64", "gnu"),
            ("aarch64", "musl"),
        ] {
            let a = pinned_telemt_asset(arch, libc)
                .unwrap_or_else(|e| panic!("{arch}/{libc} must be pinned, got {e}"));
            assert_eq!(a.asset, format!("telemt-{arch}-linux-{libc}.tar.gz"));
            assert!(
                is_lower_hex_64(a.tarball_sha256),
                "{arch}/{libc} tarball digest"
            );
            assert!(
                is_lower_hex_64(a.binary_sha256),
                "{arch}/{libc} binary digest"
            );
            assert_ne!(a.tarball_sha256, a.binary_sha256);
        }
    }

    #[test]
    fn pinned_unknown_arch_or_libc_is_unsupported() {
        assert_eq!(
            pinned_telemt_asset("riscv64", "gnu").unwrap_err(),
            "TELEMT_UNSUPPORTED_ARCH"
        );
        assert_eq!(
            pinned_telemt_asset("x86_64", "uclibc").unwrap_err(),
            "TELEMT_UNSUPPORTED_ARCH"
        );
        // Exact match only: the lookup does not normalise aliases, classify_arch does.
        assert_eq!(
            pinned_telemt_asset("amd64", "gnu").unwrap_err(),
            "TELEMT_UNSUPPORTED_ARCH"
        );
    }

    #[test]
    fn pinned_classify_arch_maps_aliases_and_rejects_unknown() {
        assert_eq!(classify_arch("x86_64"), Some("x86_64"));
        assert_eq!(classify_arch("amd64"), Some("x86_64"));
        assert_eq!(classify_arch("aarch64\n"), Some("aarch64"));
        assert_eq!(classify_arch("arm64"), Some("aarch64"));
        // D-01: no silent fallback to the x86_64 binary on an unknown machine type.
        assert_eq!(classify_arch("armv7l"), None);
        assert_eq!(classify_arch(""), None);
    }

    #[test]
    fn pinned_classify_libc_detects_musl_otherwise_gnu() {
        assert_eq!(classify_libc("musl\n"), "musl");
        assert_eq!(classify_libc("gnu"), "gnu");
        assert_eq!(classify_libc(""), "gnu");
    }

    #[test]
    fn stage_script_fetches_the_exact_tag_never_a_floating_release() {
        let s = sample_script();
        assert!(
            s.contains(
                "https://github.com/telemt/telemt/releases/download/3.5.17/telemt-x86_64-linux-gnu.tar.gz"
            ),
            "script:\n{s}"
        );
        let floating = ["releases", "latest"].join("/");
        assert!(!s.contains(&floating), "a floating URL is forbidden:\n{s}");
        assert_eq!(TELEMT_PIN_VERSION, "3.5.17");
    }

    #[test]
    fn stage_script_creates_the_given_random_path_with_mkdir_0700() {
        let s = sample_script();
        assert!(
            s.contains("STAGE=\"/tmp/tt-telemt.Ab12Cd\""),
            "script:\n{s}"
        );
        assert!(s.contains("mkdir -m 0700 \"$STAGE\""), "script:\n{s}");
        assert!(!s.contains("mktemp"), "the name is chosen by the app:\n{s}");
        assert!(!s.contains("/tmp/telemt.tar.gz"), "script:\n{s}");
        assert!(!s.contains("/tmp/telemt\n"), "script:\n{s}");
        assert!(
            !s.contains("/bin/telemt"),
            "staging must not touch /bin:\n{s}"
        );
    }

    #[test]
    fn stage_new_path_is_a_whitelisted_random_name() {
        let first = new_stage_path();
        assert!(first.starts_with("/tmp/tt-telemt."), "{first}");
        assert!(is_valid_stage_path(&first), "{first}");
        let others: Vec<String> = (0..8).map(|_| new_stage_path()).collect();
        assert!(others.iter().all(|p| is_valid_stage_path(p)), "{others:?}");
        assert!(others.iter().any(|p| *p != first), "two calls differ");
    }

    #[test]
    fn stage_path_is_chosen_and_recorded_before_the_download_script_runs() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let chosen = body
            .find("new_stage_path(")
            .unwrap_or_else(|| panic!("no chosen path:\n{body}"));
        let recorded = body.find("*stage_slot.lock()").expect("slot write");
        let download = body.find("stage_telemt(").expect("download");
        assert!(
            chosen < recorded && recorded < download,
            "a cancel during the download must still find the folder name:\n{body}"
        );
    }

    #[test]
    fn stage_script_verifies_the_tarball_digest_before_extracting() {
        let s = sample_script();
        let check = s
            .find("sha256sum -c")
            .expect("tarball digest check present");
        let extract = s.find("tar -xzf").expect("extraction present");
        assert!(
            check < extract,
            "digest check must precede extraction:\n{s}"
        );
        assert!(s.contains(X86_GNU_TARBALL), "script:\n{s}");
    }

    #[test]
    fn stage_script_extracts_only_the_telemt_member() {
        let s = sample_script();
        assert!(
            s.contains("tar -xzf \"$STAGE/a.tar.gz\" -C \"$STAGE\" telemt"),
            "script:\n{s}"
        );
    }

    #[test]
    fn stage_script_checks_the_binary_digest_and_cleans_up_on_either_mismatch() {
        let s = sample_script();
        assert!(s.contains(X86_GNU_BINARY), "script:\n{s}");
        assert!(s.contains("$STAGE/telemt"), "script:\n{s}");
        assert_eq!(
            s.matches("echo TELEMT_HASH_MISMATCH").count(),
            2,
            "one mismatch branch per digest:\n{s}"
        );
        // Both mismatch branches remove the staging folder before exiting.
        for branch in s.split("echo TELEMT_HASH_MISMATCH").take(2) {
            let tail = branch.rsplit('\n').next().unwrap_or("");
            assert!(tail.contains("rm -rf \"$STAGE\""), "branch tail: {tail}");
        }
        assert!(s.contains("echo \"STAGE_OK $STAGE\""), "script:\n{s}");
    }

    #[test]
    fn stage_script_runs_inside_a_quoted_uuid_heredoc() {
        let s = sample_script();
        assert!(s.starts_with("sudo bash <<'DL_EOF_test'\n"), "script:\n{s}");
        assert!(s.ends_with("\nDL_EOF_test"), "script:\n{s}");
        assert!(s.contains("set -e\n"), "script:\n{s}");
    }

    #[test]
    fn stage_parse_output_accepts_one_well_formed_token() {
        assert_eq!(
            parse_stage_output("STAGE_OK /tmp/tt-telemt.Ab12Cd\n").unwrap(),
            "/tmp/tt-telemt.Ab12Cd"
        );
        assert_eq!(
            parse_stage_output("noise\nSTAGE_OK /tmp/tt-telemt.Zz9Yy8\n").unwrap(),
            "/tmp/tt-telemt.Zz9Yy8"
        );
    }

    #[test]
    fn stage_parse_output_rejects_injection_and_missing_tokens() {
        for bad in [
            "STAGE_OK /tmp/x; rm -rf /\n",
            "STAGE_OK /tmp/tt-telemt.Ab12Cd; rm -rf /\n",
            "STAGE_OK /tmp/tt-telemt.Ab12C\n",
            "STAGE_OK /tmp/tt-telemt.Ab12Cde\n",
            "STAGE_OK /tmp/tt-telemt.Ab 2Cd\n",
            "STAGE_OK /tmp/../etc/tt-telemt.Ab12Cd\n",
            "STAGE_OK \n",
            "",
            "some other output\n",
        ] {
            assert_eq!(
                parse_stage_output(bad).unwrap_err(),
                "TELEMT_DOWNLOAD_FAILED",
                "input: {bad:?}"
            );
        }
    }

    #[test]
    fn stage_parse_output_reports_a_hash_mismatch() {
        assert_eq!(
            parse_stage_output("TELEMT_HASH_MISMATCH\n").unwrap_err(),
            "TELEMT_HASH_MISMATCH"
        );
        // A mismatch wins even if a stray token is also present.
        assert_eq!(
            parse_stage_output("STAGE_OK /tmp/tt-telemt.Ab12Cd\nTELEMT_HASH_MISMATCH\n")
                .unwrap_err(),
            "TELEMT_HASH_MISMATCH"
        );
    }

    #[test]
    fn stage_install_and_cleanup_builders_use_the_stage_only() {
        let install = build_telemt_install_from_stage("sudo ", "/tmp/tt-telemt.Ab12Cd");
        assert!(
            install.contains(
                "install -m 0755 -o root -g root \"/tmp/tt-telemt.Ab12Cd/telemt\" /bin/telemt"
            ),
            "install: {install}"
        );
        assert!(
            install.contains("rm -rf \"/tmp/tt-telemt.Ab12Cd\""),
            "install: {install}"
        );
        assert!(install.contains("INSTALL_BIN_OK"), "install: {install}");
        assert!(install.starts_with("sudo "), "install: {install}");

        let cleanup = build_stage_cleanup("sudo ", "/tmp/tt-telemt.Ab12Cd");
        assert_eq!(cleanup, "sudo rm -rf \"/tmp/tt-telemt.Ab12Cd\"");
    }

    /// Body of the install pipeline (`run_telemt_install` since the clean reinstall shares
    /// it), located without writing its own signature literally so this test module never
    /// becomes the first match.
    fn mtproto_install_body() -> String {
        let source = include_str!("./server_mtproto.rs");
        let marker = concat!("pub(crate) async fn ", "run_telemt_install(");
        source
            .split(marker)
            .nth(1)
            .and_then(|s| s.split("\n// ═══").next())
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn install_order_stages_before_any_server_change() {
        let body = mtproto_install_body();
        assert!(
            !body.is_empty(),
            "mtproto_install not found — guard lost its subject"
        );
        let stage = body
            .find("stage_telemt(")
            .expect("mtproto_install must stage the pinned binary");
        for later in [
            "build_legacy_mtproxy_stop(",
            "telemt_preflight_cleanup(",
            "install_telemt_from_stage(",
            "create_telemt_user(",
            "write_telemt_config_text(",
        ] {
            let at = body
                .find(later)
                .unwrap_or_else(|| panic!("{later} missing from the pipeline"));
            assert!(stage < at, "stage_telemt must come before {later}");
        }
        // The binary reaches /bin/telemt only after the legacy cleanup and port checks.
        let preflight = body.find("telemt_preflight_cleanup(").unwrap();
        let place = body.find("install_telemt_from_stage(").unwrap();
        assert!(preflight < place);
    }

    #[test]
    fn install_writes_the_kinds_and_opens_the_port_for_mtproto_alone() {
        let body: String = mtproto_install_body().split_whitespace().collect();
        for wanted in [
            "letexisting_toml=ifopts.replace_foreign{String::new()}",
            "ifopts.loopback_only{apply_kinds(&config,false,None)?}else{carry_kinds(&existing_toml,&config)?}",
            "letpublic_port=public_mtproto_port(&config);ifletSome(port)=public_port{open_telemt_firewall(",
        ] {
            assert!(body.contains(wanted), "{wanted}");
        }
    }

    #[test]
    fn a_proxy_without_mtproto_has_no_port_for_everybody() {
        let text = render_telemt_toml(8443, "0123456789abcdef0123456789abcdef", "example.com");
        assert_eq!(public_mtproto_port(&text), Some(8443));
        let inside = apply_kinds(&text, false, None).expect("our own file");
        assert_eq!(public_mtproto_port(&inside), None);
        assert_eq!(public_mtproto_port(""), None);
        // Somebody else gave the port to the listeners alone.
        let listeners = |ip: &str| {
            format!(
                "[[server.listeners]]\nip = \"127.0.0.1\"\nport = 18080\ntransport = \"web\"\n\
                 [[server.listeners]]\nip = \"{ip}\"\nport = 9443\n"
            )
        };
        assert_eq!(public_mtproto_port(&listeners("0.0.0.0")), Some(9443));
        assert_eq!(public_mtproto_port(&listeners("127.0.0.1")), None);
        assert!(probe_foreign_body().contains("proxy_port(&raw)"));
        let status = fn_body(concat!("pub async fn ", "mtproto_get_status("));
        assert!(status.contains("proxy_port(&toml_out)"), "{status}");
        for signature in ["open_own_proxy_port(", "read_public_mtproto_port("] {
            let body = fn_body(&format!("async fn {signature}"));
            assert!(
                body.contains("public_mtproto_port("),
                "{signature}:\n{body}"
            );
        }
    }

    #[test]
    fn install_order_download_step_is_reported_first() {
        let body = mtproto_install_body();
        let download = body
            .find("emit_mtproto_step(app, \"download_binary\", \"running\"")
            .expect("download_binary running step");
        let cleanup = body
            .find("emit_mtproto_step(app, \"cleanup_legacy\", \"running\"")
            .expect("cleanup_legacy running step");
        assert!(download < cleanup, "download_binary must be the first step");
    }

    #[test]
    fn install_order_every_exit_after_staging_removes_the_stage() {
        let body = mtproto_install_body();
        let rollback = body
            .find("// ─── Cancel/error rollback")
            .expect("rollback section marker moved — update the guard");
        let cleanup = body
            .rfind("build_stage_cleanup(")
            .expect("leftover staging folder must be removed on error and cancel");
        assert!(
            rollback < cleanup,
            "the cleanup must run after the select, so error and cancel exits are both covered"
        );
    }

    #[test]
    fn install_order_a_failed_download_never_falls_back_to_a_floating_url() {
        let source = include_str!("./server_mtproto.rs");
        let floating = ["releases", "latest"].join("/");
        let live: Vec<&str> = source
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .filter(|l| l.contains(&floating))
            .collect();
        assert!(
            live.is_empty(),
            "floating release URL left in code: {live:?}"
        );
    }

    #[test]
    fn render_telemt_toml_never_emits_mss_or_syn_limit_keys() {
        // D-02: the 3.4.25 and 3.5.16 reference configs are identical; MSS clamping and the
        // SYN limit stay off because these keys are not emitted at all.
        let out = render_telemt_toml(8443, &"a".repeat(32), "example.com");
        for key in ["client_mss", "client_mss_bulk", "synlimit"] {
            assert!(!out.contains(key), "{key} must not appear:\n{out}");
        }
    }

    // ─── Phase 39 plan 05, task 1: fix state in the status, install wiring ───

    use super::super::server_mtproto_fix::{
        FixApplyOutcome, FixState, MtProtoServerState, NotAppliedReason, UpgradeProbe,
    };

    fn probe_with(fix: Option<FixState>) -> UpgradeProbe {
        UpgradeProbe {
            marker: true,
            state: fix.map(|fix| MtProtoServerState {
                telemt: Some("3.5.16".to_string()),
                fix,
            }),
            fix_unit_enabled: true,
            fix_table_present: true,
        }
    }

    #[test]
    fn status_fix_fields_reports_on_without_a_reason() {
        let (state, reason) = status_fix_fields(&probe_with(Some(FixState::On)));
        assert_eq!(state, "on");
        assert_eq!(reason, None);
    }

    #[test]
    fn status_fix_fields_reports_off_without_a_reason() {
        let (state, reason) = status_fix_fields(&probe_with(Some(FixState::Off)));
        assert_eq!(state, "off");
        assert_eq!(reason, None);
    }

    #[test]
    fn status_fix_fields_explains_a_missing_nftables() {
        let fix = FixState::NotApplied(NotAppliedReason::NftMissing);
        let (state, reason) = status_fix_fields(&probe_with(Some(fix)));
        assert_eq!(state, "not_applied");
        assert_eq!(reason.as_deref(), Some("nft_missing"));
    }

    #[test]
    fn status_fix_fields_explains_a_failed_apply() {
        let fix = FixState::NotApplied(NotAppliedReason::ApplyFailed);
        let (state, reason) = status_fix_fields(&probe_with(Some(fix)));
        assert_eq!(state, "not_applied");
        assert_eq!(reason.as_deref(), Some("apply_failed"));
    }

    #[test]
    fn status_fix_fields_says_not_applied_when_the_unit_is_not_enabled() {
        // MTP-WR-12: the state file says on, but the limiter would not come back after a reboot.
        let probe = UpgradeProbe {
            fix_unit_enabled: false,
            ..probe_with(Some(FixState::On))
        };
        let (state, reason) = status_fix_fields(&probe);
        assert_eq!(state, "not_applied");
        assert_eq!(reason.as_deref(), Some("apply_failed"));
    }

    #[test]
    fn status_fix_fields_says_not_applied_when_the_table_is_missing() {
        let probe = UpgradeProbe {
            fix_table_present: false,
            ..probe_with(Some(FixState::On))
        };
        let (state, reason) = status_fix_fields(&probe);
        assert_eq!(state, "not_applied");
        assert_eq!(reason.as_deref(), Some("apply_failed"));
    }

    #[test]
    fn status_fix_fields_keeps_off_and_the_recorded_reasons_whatever_the_unit_says() {
        for (unit, table) in [(false, false), (true, true)] {
            let with = |fix| UpgradeProbe {
                fix_unit_enabled: unit,
                fix_table_present: table,
                ..probe_with(Some(fix))
            };
            assert_eq!(
                status_fix_fields(&with(FixState::Off)),
                ("off".to_string(), None)
            );
            assert_eq!(
                status_fix_fields(&with(FixState::NotApplied(NotAppliedReason::NftMissing))),
                ("not_applied".to_string(), Some("nft_missing".to_string()))
            );
        }
        let none = UpgradeProbe {
            fix_unit_enabled: false,
            fix_table_present: false,
            ..probe_with(None)
        };
        assert_eq!(status_fix_fields(&none), ("unknown".to_string(), None));
    }

    #[test]
    fn fix_available_is_false_for_a_pinned_proxy_whose_unit_is_only_disabled() {
        let probe = UpgradeProbe {
            fix_unit_enabled: false,
            fix_table_present: false,
            ..probe_state(true, Some(FixState::On), TELEMT_PIN_VERSION)
        };
        assert!(!mtproto_fix_available(&probe));
    }

    #[test]
    fn status_fix_fields_is_unknown_without_a_state_file() {
        let (state, reason) = status_fix_fields(&probe_with(None));
        assert_eq!(state, "unknown");
        assert_eq!(reason, None);
    }

    #[test]
    fn fix_outcome_maps_to_the_recorded_state() {
        assert_eq!(
            fix_state_from_outcome(FixApplyOutcome::Applied),
            FixState::On
        );
        assert_eq!(
            fix_state_from_outcome(FixApplyOutcome::NftMissing),
            FixState::NotApplied(NotAppliedReason::NftMissing)
        );
        assert_eq!(
            fix_state_from_outcome(FixApplyOutcome::Failed),
            FixState::NotApplied(NotAppliedReason::ApplyFailed)
        );
    }

    #[test]
    fn status_serializes_the_new_fields_in_camel_case() {
        let status = MtProtoStatus {
            installed: true,
            active: true,
            port: 8443,
            secret: String::new(),
            proxy_link: String::new(),
            managed_by_us: true,
            telemt_version: Some("3.5.16".to_string()),
            fix_state: "not_applied".to_string(),
            fix_reason: Some("nft_missing".to_string()),
            needs_upgrade: true,
            tls_domain: "example.com".to_string(),
            legacy_mtproxy: false,
            mtproto_on: true,
            web: WebView {
                needs: vec!["program"],
                ..WebView::default()
            },
        };
        let json = serde_json::to_value(&status).expect("serializes");
        assert_eq!(json["telemtVersion"], "3.5.16");
        assert_eq!(json["fixState"], "not_applied");
        assert_eq!(json["fixReason"], "nft_missing");
        assert_eq!(json["needsUpgrade"], true);
        assert_eq!(json["tlsDomain"], "example.com");
        assert_eq!(json["mtprotoOn"], true);
        assert_eq!(
            json["web"],
            serde_json::json!({"on": false, "link": null, "block": null, "needs": ["program"], "lost": null})
        );
    }

    #[test]
    fn not_installed_status_has_unknown_fix_and_no_upgrade() {
        let json = serde_json::to_value(MtProtoStatus::not_installed()).expect("serializes");
        assert_eq!(json["installed"], false);
        assert_eq!(json["fixState"], "unknown");
        assert_eq!(json["needsUpgrade"], false);
        assert!(json["telemtVersion"].is_null());
        assert!(json["fixReason"].is_null());
        assert_eq!(json["tlsDomain"], "");
    }

    #[test]
    fn install_refuses_reserved_ports_before_staging() {
        let body = mtproto_install_body();
        let validate = body
            .find("validate_mtproto_port(")
            .expect("mtproto_install must validate the port against the reserved set");
        let stage = body.find("stage_telemt(").expect("staging present");
        assert!(
            validate < stage,
            "a reserved port must stop the install before anything is downloaded"
        );
        assert!(
            body.contains("read_vpn_port("),
            "the VPN endpoint port feeds the validation"
        );
    }

    #[test]
    fn install_applies_the_fix_after_the_firewall_step() {
        let body = mtproto_install_body();
        let firewall = body
            .find("open_telemt_firewall(")
            .expect("firewall step present");
        let apply = body
            .find("build_fix_apply(")
            .expect("the install must apply the fix by default");
        assert!(firewall < apply, "the fix follows the firewall step");
        let done = body
            .find("emit_mtproto_step(app, \"open_firewall\", \"done\"")
            .expect("open_firewall done event");
        assert!(apply < done, "the fix is part of the open_firewall step");
        assert!(
            body.contains("build_mtproto_state_write("),
            "the outcome is recorded in the state file"
        );
    }

    #[test]
    fn install_never_fails_on_the_fix() {
        let body = mtproto_install_body();
        let from = body.find("build_fix_apply(").expect("fix call present");
        let to = body
            .find("emit_mtproto_step(app, \"open_firewall\", \"done\"")
            .expect("open_firewall done event");
        let section = &body[from..to];
        assert!(
            !section.contains("return Err") && !section.contains(")?"),
            "the proxy is already up, so the fix step must not propagate errors:\n{section}"
        );
    }

    // ─── Phase 39 plan 05, task 2: switch the fix off and on ───

    fn hex32_after(text: &str, prefix: &str) -> bool {
        text.split(prefix).nth(1).is_some_and(|rest| {
            let id: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
            id.len() == 32
        })
    }

    #[test]
    fn toggle_off_runs_the_removal_in_a_uuid_heredoc() {
        let s = build_fix_toggle_off("sudo ");
        assert!(s.starts_with("sudo bash <<'FIXOFF_EOF_"), "script:\n{s}");
        assert!(hex32_after(&s, "FIXOFF_EOF_"), "32 hex id expected:\n{s}");
        assert!(s.contains("systemctl disable --now tt-mtproto-fix.service"));
        assert!(s.contains("nft delete table inet tt_mtproto_fix"));
        assert!(s.contains("rm -f /etc/systemd/system/tt-mtproto-fix.service"));
    }

    #[test]
    fn toggle_off_never_touches_the_proxy_or_the_system_tuning() {
        let s = build_fix_toggle_off("sudo ");
        assert!(!s.contains("telemt"), "the proxy must stay untouched:\n{s}");
        assert!(!s.contains("sysctl"), "D-26: no sysctl file:\n{s}");
        assert!(
            !s.contains("ufw"),
            "the firewall tool stays untouched:\n{s}"
        );
        assert!(
            !s.contains("apt-get"),
            "no package change on toggle-off:\n{s}"
        );
    }

    fn probe_state(marker: bool, fix: Option<FixState>, telemt: &str) -> UpgradeProbe {
        UpgradeProbe {
            marker,
            state: fix.map(|fix| MtProtoServerState {
                telemt: Some(telemt.to_string()),
                fix,
            }),
            fix_unit_enabled: true,
            fix_table_present: true,
        }
    }

    #[test]
    fn fix_available_needs_the_marker_and_a_due_upgrade() {
        assert!(mtproto_fix_available(&probe_state(
            true,
            Some(FixState::On),
            "3.4.25"
        )));
        assert!(mtproto_fix_available(&probe_state(true, None, "3.5.16")));
    }

    #[test]
    fn fix_available_is_false_for_a_current_proxy_a_foreign_proxy_and_a_switched_off_fix() {
        assert!(!mtproto_fix_available(&probe_state(
            true,
            Some(FixState::On),
            TELEMT_PIN_VERSION
        )));
        assert!(!mtproto_fix_available(&probe_state(false, None, "3.4.25")));
        assert!(!mtproto_fix_available(&probe_state(
            true,
            Some(FixState::Off),
            "3.4.25"
        )));
    }

    #[test]
    fn toggle_precheck_refuses_a_proxy_the_app_did_not_install() {
        let err = toggle_precheck(&probe_state(false, Some(FixState::On), "3.5.16")).unwrap_err();
        assert_eq!(err, "MTPROTO_NOT_OURS");
    }

    #[test]
    fn toggle_precheck_sends_an_old_proxy_to_the_upgrade() {
        let err = toggle_precheck(&probe_state(true, None, "3.5.16")).unwrap_err();
        assert_eq!(err, "MTPROTO_UPGRADE_REQUIRED");
    }

    #[test]
    fn toggle_precheck_returns_the_recorded_state() {
        let state = toggle_precheck(&probe_state(true, Some(FixState::Off), "3.4.25")).unwrap();
        assert_eq!(state.fix, FixState::Off);
        assert_eq!(state.telemt.as_deref(), Some("3.4.25"));
    }

    #[test]
    fn toggle_records_off_whatever_the_outcome() {
        for outcome in [
            FixApplyOutcome::Applied,
            FixApplyOutcome::NftMissing,
            FixApplyOutcome::Failed,
        ] {
            assert_eq!(fix_state_after_toggle(false, outcome), FixState::Off);
        }
    }

    #[test]
    fn toggle_on_records_the_apply_outcome() {
        assert_eq!(
            fix_state_after_toggle(true, FixApplyOutcome::Applied),
            FixState::On
        );
        assert_eq!(
            fix_state_after_toggle(true, FixApplyOutcome::NftMissing),
            FixState::NotApplied(NotAppliedReason::NftMissing)
        );
        assert_eq!(
            fix_state_after_toggle(true, FixApplyOutcome::Failed),
            FixState::NotApplied(NotAppliedReason::ApplyFailed)
        );
    }

    fn set_fix_body() -> String {
        let source = include_str!("./server_mtproto.rs");
        let marker = concat!("pub async fn ", "mtproto_set_fix(");
        source
            .split(marker)
            .nth(1)
            // First column-0 brace is the function end; CRLF checkouts keep this working.
            .and_then(|s| s.split("\n}").next())
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn set_fix_checks_ownership_before_any_change() {
        let body = set_fix_body();
        assert!(!body.is_empty(), "mtproto_set_fix not found");
        let probe = body
            .find("build_mtproto_upgrade_probe(")
            .expect("ownership and state come from the read-only probe");
        let precheck = body
            .find("toggle_precheck(")
            .expect("the ownership check must run");
        let change = [
            body.find("build_fix_toggle_off("),
            body.find("build_fix_apply("),
        ]
        .into_iter()
        .flatten()
        .min()
        .expect("a change builder");
        assert!(probe < precheck && precheck < change, "body:\n{body}");
    }

    #[test]
    fn set_fix_never_restarts_stops_or_reads_the_proxy_secret() {
        let body = set_fix_body();
        for forbidden in [
            "systemctl restart telemt",
            "systemctl stop telemt",
            "systemctl start telemt",
            "cat /etc/telemt",
            "sysctl",
        ] {
            assert!(!body.contains(forbidden), "{forbidden} in body:\n{body}");
        }
        assert!(
            body.contains("build_telemt_port_read("),
            "the port is read with the grep builder, no secret leaves the server"
        );
    }

    #[test]
    fn set_fix_maps_exec_errors_and_returns_a_fresh_status() {
        let body = set_fix_body();
        assert!(body.contains("MTPROTO_FIX_FAILED"), "body:\n{body}");
        assert!(body.contains("read_vpn_port("), "body:\n{body}");
        assert!(body.contains("build_mtproto_state_write("), "body:\n{body}");
        assert!(body.contains("mtproto_get_status("), "body:\n{body}");
    }

    // ─── Phase 39 plan 05, task 3: the fix goes with the proxy (D-11, D-23, D-26) ───

    #[test]
    fn teardown_removes_the_fix_unit_table_and_state() {
        let s = build_telemt_teardown("sudo ", 8443, 2222, false);
        assert!(
            s.contains("systemctl disable --now tt-mtproto-fix.service"),
            "{s}"
        );
        assert!(s.contains("nft delete table inet tt_mtproto_fix"), "{s}");
        assert!(
            s.contains("rm -f /opt/trusttunnel/.tt-mtproto-state"),
            "{s}"
        );
        assert!(s.contains("TELEMT_CLEANUP_OK"), "existing lines stay:\n{s}");
        assert!(s.contains("ufw status numbered"), "ufw delete stays:\n{s}");
    }

    #[test]
    fn teardown_keeps_nftables_unless_the_app_installed_it() {
        let s = build_telemt_teardown("sudo ", 8443, 2222, false);
        assert!(!s.contains("apt-get"), "{s}");
        let s = build_telemt_teardown("sudo ", 8443, 2222, true);
        assert!(s.contains("apt-get -s purge nftables"), "{s}");
    }

    #[test]
    fn teardown_runs_the_guarded_purge_fragment_exactly_once_and_no_other_purge() {
        let s = build_telemt_teardown("sudo ", 8443, 2222, true);
        let fragment = super::super::server_mtproto_fix::build_nftables_purge_fragment();
        assert!(s.contains(&fragment), "{s}");
        assert_eq!(s.matches("apt-get -s purge nftables").count(), 1, "{s}");
        assert_eq!(s.matches("apt-get purge").count(), 1, "{s}");
        assert!(s.contains("echo NFT_KEPT"), "{s}");
    }

    #[test]
    fn fix_apply_timeout_is_a_product_side_limit_of_at_most_six_minutes() {
        assert!(
            FIX_APPLY_TIMEOUT <= Duration::from_secs(360),
            "{FIX_APPLY_TIMEOUT:?}"
        );
        // The script's own apt limits (120 s + 180 s) fire first.
        assert!(
            FIX_APPLY_TIMEOUT >= Duration::from_secs(300),
            "{FIX_APPLY_TIMEOUT:?}"
        );
    }

    #[test]
    fn run_fix_apply_bounds_the_exec_and_reads_a_timeout_as_a_failure() {
        let body = fn_body(concat!("async fn ", "run_fix_apply("));
        assert!(!body.is_empty(), "run_fix_apply not written");
        assert!(
            body.contains("tokio::time::timeout(FIX_APPLY_TIMEOUT"),
            "{body}"
        );
        assert!(body.contains("exec_command_quiet("), "{body}");
        assert!(body.contains("parse_fix_apply_output("), "{body}");
        assert!(body.contains("FixApplyOutcome::Failed"), "{body}");
        for forbidden in ["exec_command(", "emit_log", "secret"] {
            assert!(!body.contains(forbidden), "{forbidden}:\n{body}");
        }
    }

    #[test]
    fn the_install_the_upgrade_and_the_switch_run_the_apply_only_through_run_fix_apply() {
        let bodies = [
            ("install", run_telemt_install_body()),
            ("upgrade", mtproto_upgrade_body()),
            (
                "switch",
                fn_body(concat!("pub async fn ", "mtproto_set_fix(")),
            ),
        ];
        for (name, body) in bodies {
            assert!(body.contains("run_fix_apply("), "{name}:\n{body}");
            assert!(
                !body.contains("parse_fix_apply_output("),
                "{name} parses the script output itself:\n{body}"
            );
        }
    }

    #[test]
    fn teardown_purges_nftables_after_the_fix_is_removed() {
        let s = build_telemt_teardown("sudo ", 8443, 2222, true);
        let remove = s
            .find("nft delete table inet tt_mtproto_fix")
            .expect("removal");
        let purge = s.find("apt-get -s purge nftables").expect("purge");
        assert!(remove < purge, "the package goes last:\n{s}");
    }

    #[test]
    fn teardown_purge_does_not_depend_on_a_marker_file_the_full_uninstall_already_removed() {
        // Step 4 of the full uninstall deletes /opt/trusttunnel (and the nftables marker with
        // it) before this fragment runs; the caller proved ownership by reading the marker
        // first, so the shell must not test for the file again.
        let s = build_telemt_teardown("sudo ", 8443, 2222, true);
        let purge = s.find("apt-get -s purge nftables").expect("purge");
        let guard = s.rfind("[ -f /opt/trusttunnel/.tt-installed-nftables ]");
        assert!(
            guard.is_none_or(|g| g > purge),
            "no marker guard before the purge:\n{s}"
        );
    }

    #[test]
    fn teardown_without_a_readable_port_skips_ufw_but_still_removes_the_fix() {
        let s = build_telemt_teardown("sudo ", 0, 2222, false);
        assert!(!s.contains("ufw status numbered"), "{s}");
        assert!(s.contains("nft delete table inet tt_mtproto_fix"), "{s}");
        assert!(s.contains("TELEMT_CLEANUP_OK"), "{s}");
    }

    #[test]
    fn teardown_ufw_delete_is_anchored_and_descending() {
        let s = build_telemt_teardown("sudo ", 443, 8443, false);
        assert!(s.contains("grep -E '(^|[^0-9])443/tcp([^0-9]|$)'"), "{s}");
        assert!(s.contains("grep -vE '(^|[^0-9])8443/tcp([^0-9]|$)'"), "{s}");
        assert!(s.contains("sort -rn"), "{s}");
    }

    #[test]
    fn teardown_never_writes_or_removes_a_sysctl_file() {
        for ours in [false, true] {
            let s = build_telemt_teardown("sudo ", 8443, 2222, ours);
            assert!(!s.contains("sysctl"), "D-26:\n{s}");
        }
    }

    #[test]
    fn standalone_uninstall_reads_the_nftables_marker_before_the_teardown() {
        let source = include_str!("./server_mtproto.rs");
        let marker = concat!("pub async fn ", "mtproto_uninstall(");
        let body = source
            .split(marker)
            .nth(1)
            .and_then(|s| s.split("\n// ═══").next())
            .unwrap_or("");
        assert!(!body.is_empty(), "mtproto_uninstall not found");
        let read = body
            .find("build_addon_marker_probe(")
            .expect("ownership is probed in the standalone uninstall");
        let teardown = body.find("build_telemt_teardown(").expect("teardown");
        assert!(read < teardown, "marker read before the teardown");
    }

    // ─── Phase 39 plan 08, task 1: the upgrade keeps port, secret, domain (D-07, D-08) ───

    fn proxy_config(port: u16, secret: &str, domain: Option<&str>) -> ProxyConfig {
        ProxyConfig {
            port,
            secret: secret.to_string(),
            tls_domain: domain.map(str::to_string),
        }
    }

    fn state_with(fix: FixState) -> MtProtoServerState {
        MtProtoServerState {
            telemt: Some("3.4.25".to_string()),
            fix,
        }
    }

    #[test]
    fn upgrade_wants_the_fix_when_there_is_no_state_file() {
        assert_eq!(desired_fix_after_upgrade(None), FixState::On);
    }

    #[test]
    fn upgrade_keeps_a_fix_the_user_switched_off() {
        let state = state_with(FixState::Off);
        assert_eq!(desired_fix_after_upgrade(Some(&state)), FixState::Off);
    }

    #[test]
    fn upgrade_wants_the_fix_again_after_a_recorded_failure() {
        for reason in [NotAppliedReason::NftMissing, NotAppliedReason::ApplyFailed] {
            let state = state_with(FixState::NotApplied(reason));
            assert_eq!(desired_fix_after_upgrade(Some(&state)), FixState::On);
        }
    }

    #[test]
    fn upgrade_wants_the_fix_when_it_was_on() {
        let state = state_with(FixState::On);
        assert_eq!(desired_fix_after_upgrade(Some(&state)), FixState::On);
    }

    #[test]
    fn upgrade_config_unchanged_is_true_only_for_equal_port_secret_and_domain() {
        let secret = "a".repeat(32);
        let old = proxy_config(8443, &secret, Some("example.com"));
        assert!(config_unchanged(
            &old,
            &proxy_config(8443, &secret, Some("example.com"))
        ));
        assert!(!config_unchanged(
            &old,
            &proxy_config(9443, &secret, Some("example.com"))
        ));
        assert!(!config_unchanged(
            &old,
            &proxy_config(8443, &"b".repeat(32), Some("example.com"))
        ));
        assert!(!config_unchanged(
            &old,
            &proxy_config(8443, &secret, Some("other.example"))
        ));
        assert!(!config_unchanged(&old, &proxy_config(8443, &secret, None)));
    }

    #[test]
    fn upgrade_config_unchanged_is_false_when_the_new_read_is_empty() {
        let old = proxy_config(8443, &"a".repeat(32), Some("example.com"));
        assert!(!config_unchanged(&old, &proxy_config(0, "", None)));
    }

    /// Body of `mtproto_upgrade`, located without writing its own signature literally so
    /// this test module never becomes the first match. The first column-0 brace ends it.
    fn mtproto_upgrade_body() -> String {
        let source = include_str!("./server_mtproto.rs");
        let marker = concat!("pub async fn ", "mtproto_upgrade(");
        source
            .split(marker)
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn upgrade_order_probe_stage_backup_then_every_change() {
        let body = mtproto_upgrade_body();
        assert!(
            body.contains("build_mtproto_marker_probe("),
            "mtproto_upgrade not written or lost its subject:\n{body}"
        );
        let order = [
            "build_mtproto_marker_probe(",
            "settle_leftover_backup(",
            "merge_telemt_toml(",
            "stage_telemt(",
            "build_telemt_backup(",
            "build_telemt_install_from_stage(",
            "write_telemt_config_text(",
            "start_telemt_and_wait(",
            "build_fix_apply(",
            "build_mtproto_state_write(",
            "build_backup_cleanup(",
        ];
        let mut previous: Option<(usize, &str)> = None;
        for token in order {
            let at = body
                .find(token)
                .unwrap_or_else(|| panic!("{token} missing from mtproto_upgrade"));
            if let Some((prev_at, prev_token)) = previous {
                assert!(prev_at < at, "{prev_token} must come before {token}");
            }
            previous = Some((at, token));
        }
    }

    #[test]
    fn upgrade_rewrites_the_unit_between_the_config_and_the_start() {
        let body = mtproto_upgrade_body();
        let config = body
            .find("write_telemt_config_text(")
            .expect("config write");
        let unit = body
            .find("install_telemt_systemd_unit(")
            .expect("unit write");
        let start = body.find("start_telemt_and_wait(").expect("start");
        assert!(config < unit && unit < start, "body:\n{body}");
    }

    #[test]
    fn upgrade_refuses_a_foreign_proxy_before_anything_is_staged() {
        let body = mtproto_upgrade_body();
        let probe = body.find("build_mtproto_marker_probe(").expect("probe");
        let refusal = body.find("MTPROTO_NOT_OURS").expect("refusal code");
        let stage = body.find("stage_telemt(").expect("stage");
        assert!(probe < refusal && refusal < stage, "body:\n{body}");
    }

    #[test]
    fn upgrade_validates_the_values_read_back_before_anything_is_staged() {
        let body = mtproto_upgrade_body();
        let stage = body.find("stage_telemt(").expect("stage");
        for check in [
            "is_valid_hex_secret(",
            "validate_tls_domain(",
            "validate_mtproto_port(",
            "MTPROTO_UPGRADE_FAILED|config",
        ] {
            let at = body
                .find(check)
                .unwrap_or_else(|| panic!("{check} missing from mtproto_upgrade"));
            assert!(at < stage, "{check} must run before staging");
        }
    }

    // ─── mtproto_check_domain (Phase 39, D-05) ────────────────────

    /// Text of a function from its signature to the first column-0 closing brace. The marker
    /// is passed in pieces by the callers so this module is never the first match.
    fn fn_body(marker: &str) -> String {
        include_str!("./server_mtproto.rs")
            .replace("\r\n", "\n")
            .split(marker)
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .unwrap_or("")
            .to_string()
    }

    fn check_domain_body() -> String {
        fn_body(concat!("pub async fn ", "mtproto_check_domain("))
    }

    #[test]
    fn domain_check_target_skips_an_ip_address() {
        assert_eq!(
            domain_check_target("203.0.113.5"),
            Ok(DomainCheckTarget::IpSkip)
        );
    }

    #[test]
    fn domain_check_target_probes_a_hostname() {
        assert_eq!(
            domain_check_target("vpn.example.com"),
            Ok(DomainCheckTarget::Probe)
        );
        assert_eq!(domain_check_target("ozon.ru"), Ok(DomainCheckTarget::Probe));
    }

    #[test]
    fn domain_check_target_refuses_what_validate_tls_domain_refuses() {
        for bad in [
            "bad domain",
            "",
            "evil.com; rm -rf /",
            "$(id).com",
            "a/b.ru",
        ] {
            assert!(domain_check_target(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn domain_check_serializes_with_camel_case_keys() {
        let check = build_domain_check("vpn.example.com", Some(MlkemProbe::Unsupported), "ozon.ru");
        let json = serde_json::to_value(&check).expect("json");
        assert_eq!(
            json,
            serde_json::json!({
                "domain": "vpn.example.com",
                "result": "unsupported",
                "suggestedDomain": "ozon.ru",
                "isIp": false,
            })
        );
    }

    #[test]
    fn domain_check_result_words_follow_the_probe() {
        for (probe, word) in [
            (MlkemProbe::Supported, "supported"),
            (MlkemProbe::Unsupported, "unsupported"),
            (MlkemProbe::Unknown, "unknown"),
        ] {
            let check = build_domain_check("vpn.example.com", Some(probe), "ozon.ru");
            assert_eq!(check.result, word);
            assert!(!check.is_ip);
        }
    }

    #[test]
    fn domain_check_of_an_ip_is_unsupported_with_the_ip_flag_and_a_suggestion() {
        let check = build_domain_check("203.0.113.5", None, "ozon.ru");
        assert_eq!(check.result, "unsupported");
        assert!(check.is_ip);
        assert_eq!(check.domain, "203.0.113.5");
        assert_eq!(check.suggested_domain, "ozon.ru");
    }

    #[test]
    fn check_domain_reads_the_installed_domain_quietly_and_never_logs_it() {
        let body = check_domain_body();
        assert!(
            body.contains("exec_command_quiet("),
            "mtproto_check_domain not written:\n{body}"
        );
        assert!(
            body.contains("parse_telemt_tls_domain_from_toml("),
            "{body}"
        );
        assert!(
            !body.contains("emit_log"),
            "no domain may reach the log:\n{body}"
        );
        assert!(
            !body.contains("exec_command(&") && !body.contains("exec_command(handle"),
            "no echoing exec:\n{body}"
        );
    }

    #[test]
    fn check_domain_uses_the_install_default_when_no_proxy_is_installed() {
        let body = check_domain_body();
        let installed = body
            .find("parse_telemt_tls_domain_from_toml(")
            .expect("installed read");
        let fallback = body
            .find("read_trusttunnel_hostname_or_ip(")
            .expect("install default");
        assert!(installed < fallback, "{body}");
    }

    #[test]
    fn check_domain_validates_the_domain_before_any_probe() {
        let body = check_domain_body();
        let validate = body.find("domain_check_target(").expect("validation");
        let probe = body.find("probe_x25519mlkem768(").expect("probe");
        assert!(validate < probe, "{body}");
        assert!(body.contains("DOMAIN_PROBE_CAP"), "capped probe:\n{body}");
        assert_eq!(DOMAIN_PROBE_CAP, Duration::from_secs(4));
    }

    #[test]
    fn the_suggestion_is_the_first_supported_in_list_order() {
        let results = [
            ("ozon.ru", MlkemProbe::Unknown),
            ("wildberries.ru", MlkemProbe::Supported),
            ("rutube.ru", MlkemProbe::Supported),
        ];
        assert_eq!(pick_suggested(&results), "wildberries.ru");
        let last = [
            ("ozon.ru", MlkemProbe::Unsupported),
            ("wildberries.ru", MlkemProbe::Unknown),
            ("rutube.ru", MlkemProbe::Supported),
        ];
        assert_eq!(pick_suggested(&last), "rutube.ru");
    }

    #[test]
    fn the_suggestion_falls_back_to_the_first_list_entry_when_none_is_supported() {
        let none = [
            ("ozon.ru", MlkemProbe::Unknown),
            ("wildberries.ru", MlkemProbe::Unsupported),
            ("rutube.ru", MlkemProbe::Unknown),
        ];
        assert_eq!(pick_suggested(&none), "ozon.ru");
        assert_eq!(pick_suggested(&[]), "ozon.ru");
    }

    #[test]
    fn check_domain_probes_the_three_suggestions_in_one_join_and_only_when_not_supported() {
        let body = check_domain_body();
        let guard = body
            .find("MlkemProbe::Supported")
            .expect("a guard on the server domain result");
        let join = body.find("tokio::join!(").expect("one concurrent join");
        let pick = body.find("pick_suggested(").expect("pick");
        assert!(guard < join && join < pick, "{body}");
        let span = &body[join..pick];
        assert_eq!(
            span.matches("probe_x25519mlkem768(").count(),
            3,
            "three probes in the join:\n{span}"
        );
        for index in 0..3 {
            assert!(
                span.contains(&format!("SUGGESTED_FAKE_TLS_DOMAINS[{index}]")),
                "suggestion {index} missing:\n{span}"
            );
        }
        assert_eq!(
            body.matches("tokio::join!(").count(),
            1,
            "one join only:\n{body}"
        );
    }

    #[test]
    fn the_install_default_hostname_lookup_does_not_echo_the_hostname() {
        let body = fn_body(concat!("async fn ", "read_trusttunnel_hostname_or_ip("));
        assert!(body.contains("exec_command_quiet("), "{body}");
        assert!(!body.contains("exec_command(handle"), "{body}");
    }

    /// An install cut off right after the start leaves a running proxy behind a closed port. Every
    /// later step that ends with a running proxy of ours opens it again.
    #[test]
    fn start_and_upgrade_open_the_port_of_our_own_proxy_again() {
        for signature in [
            concat!("async fn ", "reapply_fix_only("),
            concat!("pub async fn ", "mtproto_upgrade("),
            concat!("pub async fn ", "mtproto_start("),
        ] {
            let body = fn_body(signature);
            let open = body.rfind("open_own_proxy_port(").expect(signature);
            let status = body.rfind("mtproto_get_status(").expect(signature);
            assert!(open < status, "{signature}:\n{body}");
        }
        let body = fn_body(concat!("async fn ", "open_own_proxy_port("));
        let ours = body.find("MARKER_PRESENT").expect("ownership");
        let open = body.find("open_telemt_firewall(").expect("the rule");
        assert!(ours < open, "a foreign proxy is left alone:\n{body}");
    }

    /// Body of the shared config reader, located without a literal signature.
    fn read_proxy_config_body() -> String {
        let source = include_str!("./server_mtproto.rs");
        let marker = concat!("async fn ", "read_proxy_config(");
        source
            .split(marker)
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn upgrade_reads_port_with_the_grep_builder_and_the_rest_quietly() {
        let reader = read_proxy_config_body();
        assert!(reader.contains("build_telemt_port_read("), "{reader}");
        assert!(reader.contains("parse_telemt_toml_minimal("), "{reader}");
        assert!(
            reader.contains("parse_telemt_tls_domain_from_toml("),
            "{reader}"
        );
        assert!(
            reader.contains("exec_command_quiet("),
            "the secret-bearing read must not echo:\n{reader}"
        );
        assert!(
            !reader.contains("exec_command(handle, app, &format!"),
            "no echoing read of the config:\n{reader}"
        );
        // The same reader serves the first read and the check after the restart.
        let body = mtproto_upgrade_body();
        assert!(
            body.matches("read_proxy_config(").count() >= 2,
            "body:\n{body}"
        );
    }

    #[test]
    fn upgrade_runs_the_backup_through_the_quiet_exec() {
        let body = mtproto_upgrade_body();
        assert!(
            body.contains("exec_command_quiet(&handle, &build_telemt_backup("),
            "body:\n{body}"
        );
    }

    #[test]
    fn upgrade_download_failure_is_reported_before_the_backup() {
        let body = mtproto_upgrade_body();
        let download = body
            .find("MTPROTO_UPGRADE_FAILED|download")
            .expect("download failure code");
        let backup = body.find("build_telemt_backup(").expect("backup");
        assert!(download < backup, "body:\n{body}");
    }

    #[test]
    fn upgrade_backup_failure_removes_the_stage_and_changes_nothing() {
        let body = mtproto_upgrade_body();
        let code = body
            .find("MTPROTO_UPGRADE_FAILED|backup")
            .expect("backup failure code");
        let install = body
            .find("build_telemt_install_from_stage(")
            .expect("install");
        assert!(code < install, "body:\n{body}");
        let before_code = &body[..code];
        let cleanup = before_code
            .rfind("build_stage_cleanup(")
            .expect("the stage is removed on a failed backup");
        assert!(
            cleanup > before_code.find("build_telemt_backup(").unwrap(),
            "body:\n{body}"
        );
    }

    #[test]
    fn upgrade_rewrites_the_config_with_the_values_it_read() {
        let body = mtproto_upgrade_body().replace("\r\n", "\n");
        let merge = body.find("merge_telemt_toml(").expect("config merge");
        let call = &body[merge..body[merge..].find(')').map(|n| merge + n).unwrap()];
        assert!(call.contains("old.port"), "call: {call}");
        assert!(call.contains("old.secret"), "call: {call}");
        assert!(
            call.contains("old.tls_domain") || call.contains("domain"),
            "call: {call}"
        );
        assert!(
            !body.contains("read_trusttunnel_hostname_or_ip("),
            "the domain is never re-derived:\n{body}"
        );
        assert!(
            !body.contains("openssl rand") && !body.contains("resolve_secret("),
            "the secret is never regenerated:\n{body}"
        );
    }

    #[test]
    fn upgrade_verifies_the_config_and_the_service_after_the_restart() {
        let body = mtproto_upgrade_body();
        let start = body.find("start_telemt_and_wait(").expect("start");
        let tail = &body[start..];
        assert!(tail.contains("config_unchanged("), "body:\n{body}");
        assert!(tail.contains("systemctl is-active telemt"), "body:\n{body}");
    }

    #[test]
    fn upgrade_writes_the_pinned_version_into_the_state_file() {
        let body = mtproto_upgrade_body();
        assert!(
            body.contains("render_mtproto_state(TELEMT_PIN_VERSION"),
            "body:\n{body}"
        );
    }

    #[test]
    fn upgrade_deletes_the_backup_after_the_verified_success_and_returns_the_status() {
        let body = mtproto_upgrade_body();
        let state = body.find("build_mtproto_state_write(").expect("state");
        let cleanup = body.find("build_backup_cleanup(").expect("cleanup");
        let status = body.rfind("mtproto_get_status(").expect("status");
        assert!(state < cleanup && cleanup < status, "body:\n{body}");
    }

    #[test]
    fn upgrade_events_carry_step_keys_and_never_a_message() {
        let source = include_str!("./server_mtproto.rs");
        let payload = source
            .split(concat!("pub struct ", "MtProtoUpgradeStep"))
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .unwrap_or("");
        assert!(!payload.is_empty(), "MtProtoUpgradeStep not found");
        assert!(payload.contains("step") && payload.contains("status"));
        assert!(!payload.contains("message"), "payload:\n{payload}");
        assert!(source.contains("\"mtproto-upgrade-step\""));

        let body = mtproto_upgrade_body();
        for key in ["check_file", "backup", "update", "apply_fix", "verify"] {
            assert!(
                body.contains(&format!("emit_mtproto_upgrade_step(app, \"{key}\"")),
                "step {key} is never reported"
            );
        }
        // The event helper takes no message, so neither the secret nor the link can ride it.
        assert!(!body.contains("emit_mtproto_step("), "body:\n{body}");
    }

    #[test]
    fn upgrade_is_never_started_by_another_flow() {
        // D-07: the upgrade runs only when the user calls it.
        for (name, source) in [
            ("server_install.rs", include_str!("./server_install.rs")),
            ("server_security.rs", include_str!("./server_security.rs")),
            ("deploy.rs", include_str!("../deploy.rs")),
        ] {
            assert!(
                !source.contains("mtproto_upgrade("),
                "{name} must not start the upgrade"
            );
        }
        let status = include_str!("./server_mtproto.rs")
            .split("pub async fn mtproto_get_status(")
            .nth(1)
            .and_then(|s| s.split("\n// ═══").next())
            .unwrap_or("");
        assert!(!status.contains("mtproto_upgrade("));
    }

    // ─── Phase 39 plan 08, task 2: any failure after the backup puts the old proxy back ───

    #[test]
    fn upgrade_failure_code_names_the_failed_part_when_the_restore_worked() {
        assert_eq!(
            upgrade_failure_code(UpgradeStep::Update, true, false),
            "MTPROTO_UPGRADE_FAILED|restart"
        );
        assert_eq!(
            upgrade_failure_code(UpgradeStep::Verify, true, false),
            "MTPROTO_UPGRADE_FAILED|verify"
        );
        assert_eq!(
            upgrade_failure_code(UpgradeStep::ApplyFix, true, false),
            "MTPROTO_UPGRADE_FIX_FAILED"
        );
    }

    #[test]
    fn upgrade_failure_code_reads_a_lost_connection_as_connection_never_as_a_failed_fix() {
        // G-39-16: the fix script never ran on a live session, so the UI must not offer the
        // forced reinstall (it discards every tg:// link).
        for step in [
            UpgradeStep::Update,
            UpgradeStep::ApplyFix,
            UpgradeStep::Verify,
        ] {
            assert_eq!(
                upgrade_failure_code(step, true, true),
                "MTPROTO_UPGRADE_FAILED|connection"
            );
            assert_eq!(
                upgrade_failure_code(step, false, true),
                "MTPROTO_UPGRADE_RESTORE_FAILED|connection"
            );
        }
    }

    #[test]
    fn session_probe_lost_accepts_only_a_dead_session_or_a_timeout() {
        let channel: Result<(String, i32), String> = Err("SSH_CHANNEL_FAILED|closed".to_string());
        let exec: Result<(String, i32), String> = Err("SSH_EXEC_FAILED|reset".to_string());
        let other: Result<(String, i32), String> = Err("SSH_AUTH_FAILED".to_string());
        let alive: Result<(String, i32), String> = Ok((String::new(), 0));
        let alive_nonzero: Result<(String, i32), String> = Ok((String::new(), 1));
        assert!(session_probe_lost(Some(&channel)));
        assert!(session_probe_lost(Some(&exec)));
        assert!(session_probe_lost(None), "a timed-out probe counts as lost");
        assert!(!session_probe_lost(Some(&alive)));
        assert!(!session_probe_lost(Some(&alive_nonzero)));
        assert!(!session_probe_lost(Some(&other)));
    }

    #[test]
    fn upgrade_probes_the_session_before_the_restore_and_feeds_the_code() {
        let after = upgrade_body_after_backup();
        let probe = after
            .find("session_is_lost(")
            .expect("the failure branch probes the session");
        let restore = after.find("restore_over_fresh_session(").expect("restore");
        let code = after.find("upgrade_failure_code(").expect("failure code");
        assert!(probe < restore && restore < code, "{after}");
        assert!(
            after[code..].contains("connection_lost"),
            "the probe result reaches the code map: {after}"
        );
        let helper = fn_body(concat!("async fn ", "session_is_lost("));
        assert!(helper.contains("tokio::time::timeout("), "{helper}");
        assert!(helper.contains("session_probe_lost("), "{helper}");
    }

    #[test]
    fn upgrade_failure_code_is_restore_failed_for_every_step_when_the_restore_failed() {
        for step in [
            UpgradeStep::Update,
            UpgradeStep::ApplyFix,
            UpgradeStep::Verify,
        ] {
            assert_eq!(
                upgrade_failure_code(step, false, false),
                "MTPROTO_UPGRADE_RESTORE_FAILED"
            );
        }
    }

    #[test]
    fn upgrade_step_keys_match_the_progress_events() {
        assert_eq!(UpgradeStep::Update.event_key(), "update");
        assert_eq!(UpgradeStep::ApplyFix.event_key(), "apply_fix");
        assert_eq!(UpgradeStep::Verify.event_key(), "verify");
    }

    #[test]
    fn upgrade_fix_outcome_applied_is_on() {
        assert_eq!(
            fix_state_for_upgrade(FixApplyOutcome::Applied),
            Some(FixState::On)
        );
    }

    #[test]
    fn upgrade_fix_outcome_missing_nftables_is_recorded_not_raised() {
        // Same rule as the install (D-06): a server that cannot have nftables still gets the
        // pinned proxy, and the fix row explains why the fix is not running.
        assert_eq!(
            fix_state_for_upgrade(FixApplyOutcome::NftMissing),
            Some(FixState::NotApplied(NotAppliedReason::NftMissing))
        );
    }

    #[test]
    fn upgrade_fix_outcome_failed_is_a_failure_of_the_fix_step() {
        assert_eq!(fix_state_for_upgrade(FixApplyOutcome::Failed), None);
    }

    /// The part of `mtproto_upgrade` that runs after the backup was made.
    fn upgrade_body_after_backup() -> String {
        let body = mtproto_upgrade_body();
        let marker = "emit_mtproto_upgrade_step(app, \"backup\", \"done\")";
        body.split(marker).nth(1).unwrap_or("").to_string()
    }

    #[test]
    fn upgrade_every_return_after_the_backup_is_preceded_by_restore_over_fresh_session() {
        let after = upgrade_body_after_backup().replace("\r\n", "\n");
        assert!(
            after.contains("restore_over_fresh_session("),
            "no restore after the backup:\n{after}"
        );
        let mut seen = 0;
        for (at, _) in after.match_indices("return Err(") {
            seen += 1;
            let window = &after[at.saturating_sub(700)..at];
            assert!(
                window.contains("restore_over_fresh_session("),
                "a return after the backup without a restore before it:\n{}",
                &after[at.saturating_sub(200)..(at + 80).min(after.len())]
            );
        }
        assert!(seen >= 1, "the failure return moved:\n{after}");
    }

    #[test]
    fn upgrade_steps_after_the_backup_report_failures_as_steps_not_early_returns() {
        // Inside the swap every failure is a step value that the one handler turns into a
        // restore; a bare `?` on an exec result there would skip the restore.
        let after = upgrade_body_after_backup();
        for step in [
            "UpgradeStep::Update",
            "UpgradeStep::ApplyFix",
            "UpgradeStep::Verify",
        ] {
            assert!(after.contains(step), "{step} missing:\n{after}");
        }
    }

    #[test]
    fn upgrade_a_fix_that_will_not_apply_restores_the_previous_proxy() {
        let after = upgrade_body_after_backup();
        assert!(after.contains("fix_state_for_upgrade("), "{after}");
        let apply = after.find("build_fix_apply(").expect("apply");
        let gate = after.find("fix_state_for_upgrade(").expect("gate");
        let verify = after.find("\"verify\", \"running\"").expect("verify step");
        assert!(apply < gate && gate < verify, "{after}");
        assert!(after.contains("UpgradeStep::ApplyFix"), "{after}");
    }

    #[test]
    fn upgrade_failure_handler_uses_the_failure_code_map() {
        let after = upgrade_body_after_backup();
        assert!(after.contains("upgrade_failure_code("), "{after}");
        let source = include_str!("./server_mtproto.rs");
        for code in [
            "MTPROTO_UPGRADE_FIX_FAILED",
            "MTPROTO_UPGRADE_RESTORE_FAILED",
        ] {
            assert!(source.contains(&format!("\"{code}\"")), "{code}");
        }
    }

    #[test]
    fn upgrade_a_failed_restore_keeps_the_stage_and_the_backup() {
        let after = upgrade_body_after_backup();
        let handler = after.find("restore_over_fresh_session(").expect("handler");
        let tail = &after[handler..];
        let ret = tail.find("return Err(").expect("handler return");
        let handler_text = &tail[..ret];
        let cleanup = handler_text
            .find("build_stage_cleanup(")
            .expect("the stage is removed after a good restore");
        let guard = handler_text
            .find("if restored")
            .expect("guarded by the restore result");
        assert!(guard < cleanup, "{handler_text}");
        assert!(
            !handler_text.contains("build_backup_cleanup("),
            "the backup is only deleted after a verified success:\n{handler_text}"
        );
        // The only backup deletion in the whole function sits after the last failure return.
        let last_return = after.rfind("return Err(").expect("return");
        let delete = after
            .find("build_backup_cleanup(")
            .expect("success cleanup");
        assert!(last_return < delete, "{after}");
    }

    #[test]
    fn upgrade_restore_decides_the_fix_from_the_copied_state_file() {
        // The restore script reads `fix=on` from the state file it copied, so the upgrade
        // passes no fix flag of its own.
        let body = mtproto_upgrade_body().replace("\r\n", "\n");
        assert!(
            body.contains("restore_over_fresh_session(app, &params)"),
            "{body}"
        );
        assert!(!body.contains("keep_fix"), "{body}");
        let helper = fn_body(concat!("async fn ", "restore_over_fresh_session("));
        assert!(helper.contains("build_telemt_restore(sudo)"), "{helper}");
    }

    // ─── Phase 39 plan 28, task 2: a failed upgrade comes back over a fresh session ───

    #[test]
    fn upgrade_never_restores_over_the_session_that_ran_the_swap() {
        // The session that failed may be gone; the restore opens its own connection inside
        // `restore_over_fresh_session`, so the upgrade body never builds the restore itself.
        let body = mtproto_upgrade_body().replace("\r\n", "\n");
        assert!(!body.contains("build_telemt_restore("), "{body}");
        let source = include_str!("./server_mtproto.rs").replace("\r\n", "\n");
        assert!(
            !source.contains(concat!("restore_after_", "failed_upgrade")),
            "the old same-session helper must be gone"
        );
    }

    #[test]
    fn upgrade_reports_the_failure_code_only_after_the_fresh_restore_attempt() {
        let after = upgrade_body_after_backup().replace("\r\n", "\n");
        let restore = after
            .find("restore_over_fresh_session(")
            .unwrap_or_else(|| {
                panic!(
                    "no fresh-session restore:
{after}"
                )
            });
        let code = after.find("upgrade_failure_code(").expect("failure code");
        assert!(restore < code, "{after}");
        // `MTPROTO_UPGRADE_RESTORE_FAILED` is produced only through the code map, which gets
        // the result of that attempt.
        assert!(
            !after.contains("MTPROTO_UPGRADE_RESTORE_FAILED"),
            "the restore-failed code must not be returned before the attempt:
{after}"
        );
    }

    #[test]
    fn upgrade_removes_the_stage_on_the_fresh_session_and_only_after_a_good_restore() {
        let after = upgrade_body_after_backup().replace("\r\n", "\n");
        let restore = after.find("restore_over_fresh_session(").expect("restore");
        let tail = &after[restore..];
        let ret = tail.find("return Err(").expect("handler return");
        let handler: String = tail[..ret].split_whitespace().collect();
        assert!(
            handler.contains("ifrestored"),
            "guarded by the restore result:
{handler}"
        );
        assert!(
            handler.contains("exec_command(fresh,app,&build_stage_cleanup("),
            "the stage is removed over the fresh session:
{handler}"
        );
        assert!(
            !handler.contains("exec_command(&handle"),
            "no command over the old session in the failure handler:
{handler}"
        );
    }

    // ─── Phase 39 plan 28, task 1: a backup left by an earlier run (gap 2, MTP-WR-04) ───

    #[test]
    fn leftover_action_decides_from_the_probe_result() {
        for settled in [false, true] {
            assert_eq!(
                leftover_action(Some(LeftoverBackup::None), settled),
                LeftoverAction::Proceed
            );
            assert_eq!(
                leftover_action(Some(LeftoverBackup::Committed), settled),
                LeftoverAction::Delete
            );
            assert_eq!(
                leftover_action(Some(LeftoverBackup::Unusable), settled),
                LeftoverAction::SetAside,
                "an unusable folder is set aside whatever the proxy does"
            );
            assert_eq!(leftover_action(None, settled), LeftoverAction::Stop);
        }
        assert_eq!(
            leftover_action(Some(LeftoverBackup::Pending), false),
            LeftoverAction::Restore
        );
        assert_eq!(
            leftover_action(Some(LeftoverBackup::Pending), true),
            LeftoverAction::SetAside,
            "an older copy is never put back over a settled proxy (R2-MTP-WR-02)"
        );
    }

    #[test]
    fn leftover_a_committed_folder_is_never_restored() {
        // The change behind a committed folder succeeded: restoring would bring an older
        // proxy back over a working one (T-39-76).
        for settled in [false, true] {
            assert_ne!(
                leftover_action(Some(LeftoverBackup::Committed), settled),
                LeftoverAction::Restore
            );
        }
    }

    #[test]
    fn leftover_nothing_but_a_pending_copy_over_a_dead_proxy_is_restored() {
        let all = [
            None,
            Some(LeftoverBackup::None),
            Some(LeftoverBackup::Committed),
            Some(LeftoverBackup::Pending),
            Some(LeftoverBackup::Unusable),
        ];
        for found in all {
            for settled in [false, true] {
                let restore = leftover_action(found, settled) == LeftoverAction::Restore;
                assert_eq!(
                    restore,
                    found == Some(LeftoverBackup::Pending) && !settled,
                    "{found:?} settled={settled}"
                );
            }
        }
    }

    #[test]
    fn settle_leftover_backup_runs_each_action_quietly_and_trusts_only_fixed_tokens() {
        let body = fn_body(concat!("async fn ", "settle_leftover_backup("));
        assert!(!body.is_empty(), "settle_leftover_backup not written");
        for needed in [
            "build_leftover_backup_probe(",
            "parse_leftover_backup(",
            "leftover_action(",
            "build_backup_cleanup(",
            "build_telemt_restore(",
            "RESTORE_OK",
            "RESTORE_UNUSABLE",
            "build_backup_set_aside(",
            "backup_set_aside(",
            "telemt_settled(",
            "LeftoverAction::SetAside",
            "exec_command_quiet(",
        ] {
            assert!(body.contains(needed), "{needed} missing:\n{body}");
        }
        for forbidden in ["exec_command(", "emit_log", "emit_mtproto_step", "secret"] {
            assert!(!body.contains(forbidden), "{forbidden}:\n{body}");
        }
        // An unreadable probe stops the run instead of guessing.
        assert!(body.contains("LeftoverAction::Stop"), "{body}");
    }

    #[test]
    fn settle_leftover_backup_asks_whether_the_proxy_is_settled_only_for_a_pending_folder() {
        let body = fn_body(concat!("async fn ", "settle_leftover_backup(")).replace(' ', "");
        let probe = body.find("build_leftover_backup_probe(").expect("probe");
        let settled = body.find("telemt_settled(").expect("settle check");
        let decide = body.find("leftover_action(").expect("decision");
        assert!(probe < settled && settled < decide, "{body}");
        assert!(
            body.contains("LeftoverBackup::Pending"),
            "the check is limited to a pending folder:\n{body}"
        );
        assert!(
            body.contains("telemt_settled(handle,sudo,None"),
            "no port is known for a copy left by an earlier run:\n{body}"
        );
    }

    #[test]
    fn settle_leftover_backup_sets_a_restore_that_answers_unusable_aside() {
        let body = fn_body(concat!("async fn ", "settle_leftover_backup(")).replace(' ', "");
        let restore = body.find("build_telemt_restore(").expect("restore");
        let unusable = body.find("RESTORE_UNUSABLE").expect("unusable token");
        let aside = body[unusable..]
            .find("LeftoverAction::SetAside")
            .map(|n| n + unusable)
            .unwrap_or_else(|| panic!("an unusable restore is not set aside:\n{body}"));
        assert!(restore < unusable && unusable < aside, "{body}");
    }

    #[test]
    fn settle_leftover_backup_trusts_only_a_strict_exit_zero_and_the_whole_line_token() {
        let body = fn_body(concat!("async fn ", "settle_leftover_backup(")).replace(' ', "");
        assert!(body.contains("Ok((_,0))"), "delete needs exit 0:\n{body}");
        assert!(
            body.contains("backup_set_aside(&out)"),
            "set-aside needs the whole-line token:\n{body}"
        );
    }

    #[test]
    fn commit_point_command_adds_the_commit_mark_only_when_a_backup_was_taken() {
        let plain = build_commit_point_command("sudo ", false);
        assert_eq!(plain, build_mtproto_marker_write("sudo "));
        assert!(!plain.contains(".committed"), "{plain}");
        let swap = build_commit_point_command("sudo ", true);
        assert!(
            swap.starts_with(&build_mtproto_marker_write("sudo ")),
            "{swap}"
        );
        assert!(
            swap.ends_with("sudo touch /var/lib/tt-mtproto/.mtproto-backup/.committed"),
            "{swap}"
        );
        assert!(swap.contains(" && "), "one chain, one exec:\n{swap}");
    }

    #[test]
    fn upgrade_at_the_pin_only_reapplies_the_fix() {
        let body = mtproto_upgrade_body();
        let short = body
            .find("fix_only_upgrade(")
            .expect("fix-only short-circuit");
        let stage = body.find("stage_telemt(").expect("stage");
        assert!(
            short < stage,
            "the short-circuit comes before any download:\n{body}"
        );
        // Just the `if fix_only_upgrade(..) { .. }` block.
        let block_end = body[short..]
            .find("\n    }\n")
            .expect("end of the short-circuit block");
        let branch = &body[short..short + block_end];
        assert!(branch.contains("reapply_fix_only("), "{branch}");
        for forbidden in [
            "build_telemt_backup(",
            "build_telemt_install_from_stage(",
            "systemctl",
            "restore_over_fresh_session(",
            "write_telemt_config_text(",
            "emit_mtproto_upgrade_step(",
        ] {
            assert!(!branch.contains(forbidden), "{forbidden}:\n{branch}");
        }
        let helper = fn_body(concat!("async fn ", "reapply_fix_only("));
        assert!(!helper.is_empty(), "reapply_fix_only not written");
        for needed in [
            "build_fix_apply(",
            "run_fix_apply(",
            "fix_state_from_outcome(",
            "build_mtproto_state_write(",
            "mtproto_get_status(",
        ] {
            assert!(helper.contains(needed), "{needed}:\n{helper}");
        }
        for forbidden in [
            "build_telemt_backup(",
            "build_telemt_install_from_stage(",
            "stage_telemt(",
            "systemctl",
            "restore_over_fresh_session(",
            "build_telemt_restore(",
            "write_telemt_config_text(",
            "read_proxy_config(",
        ] {
            assert!(!helper.contains(forbidden), "{forbidden}:\n{helper}");
        }
        // The state records the pinned version, and the apply never becomes an error.
        assert!(helper.contains("TELEMT_PIN_VERSION"), "{helper}");
        assert!(!helper.contains("fix_state_for_upgrade("), "{helper}");
    }

    #[test]
    fn upgrade_moves_a_legacy_layout_into_the_home_before_it_settles_a_leftover() {
        let body = mtproto_upgrade_body();
        let marker = body.find("build_mtproto_marker_probe(").expect("marker");
        let migrate = body.find("migrate_mtproto_home(").expect("migration step");
        let settle = body.find("settle_leftover_backup(").expect("settle");
        assert!(marker < migrate && migrate < settle, "{body}");
    }

    #[test]
    fn swap_moves_a_legacy_layout_into_the_home_before_it_settles_a_leftover() {
        let body = run_telemt_install_body();
        let migrate = body.find("migrate_mtproto_home(").expect("migration step");
        let settle = body.find("settle_leftover_backup(").expect("settle");
        assert!(migrate < settle, "{body}");
    }

    #[test]
    fn migration_step_runs_quietly_and_trusts_only_the_fixed_token() {
        let body = fn_body(concat!("async fn ", "migrate_mtproto_home("));
        assert!(!body.is_empty(), "migrate_mtproto_home not written");
        assert!(body.contains("exec_command_quiet("), "{body}");
        assert!(body.contains("parse_mtproto_home_migration("), "{body}");
        for forbidden in ["exec_command(", "emit_log", "secret"] {
            assert!(!body.contains(forbidden), "{forbidden}:\n{body}");
        }
    }

    #[test]
    fn an_interrupted_change_is_settled_after_the_home_is_in_one_place() {
        let body = fn_body(concat!("async fn ", "settle_interrupted_change("));
        let home = body.find("migrate_mtproto_home(").expect("the home");
        let backup = body.find("settle_leftover_backup(").expect("the copy");
        assert!(home < backup, "{body}");
    }

    #[test]
    fn swap_settles_a_leftover_backup_before_anything_is_staged() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let settle = body
            .find("settle_leftover_backup(")
            .unwrap_or_else(|| panic!("the leftover is never settled:\n{body}"));
        let stage = body.find("stage_telemt(").expect("stage");
        assert!(settle < stage, "{body}");
        // Every install settles a leftover, the plain one too (R2-MTP-WR-02): the call sits
        // after the foreign-presence check and the port validation, and no swap flag guards it.
        let foreign = body
            .find("foreign_install_blocked(")
            .expect("foreign check");
        let ports = body
            .rfind("validate_mtproto_port(port")
            .expect("port check");
        assert!(foreign < settle && ports < settle, "{body}");
        let flag = body[ports..settle].find("opts.backup_and_restore");
        assert!(
            flag.is_none(),
            "the swap flag must not guard the settle step:\n{body}"
        );
        let refusal = body
            .find("MTPROTO_SWAP_RESTORE_FAILED|leftover")
            .expect("refusal code");
        assert!(settle < refusal && refusal < stage, "{body}");
    }

    #[test]
    fn swap_writes_the_commit_mark_with_the_marker_at_the_point_of_no_return() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let committed = body
            .find("committed.store(true")
            .expect("the point of no return");
        let command = body
            .find("build_commit_point_command(")
            .unwrap_or_else(|| panic!("the commit mark is never written:\n{body}"));
        let fix = body.find("build_fix_apply(").expect("fix apply");
        assert!(committed < command && command < fix, "{body}");
        assert!(
            body[command..].contains("backup_taken.load("),
            "the mark is written only when a backup was taken"
        );
        assert!(
            !body.contains("build_mtproto_marker_write("),
            "the marker goes out through the one combined command:\n{body}"
        );
    }

    #[test]
    fn upgrade_settles_a_leftover_backup_after_the_marker_check_and_before_the_config_read() {
        let body = mtproto_upgrade_body().replace("\r\n", "\n");
        let marker = body.find("MTPROTO_NOT_OURS").expect("marker refusal");
        let settle = body
            .find("settle_leftover_backup(")
            .unwrap_or_else(|| panic!("the leftover is never settled:\n{body}"));
        let read = body.find("read_proxy_config(").expect("config read");
        assert!(marker < settle && settle < read, "{body}");
        let refusal = body[settle..]
            .find("MTPROTO_UPGRADE_RESTORE_FAILED")
            .map(|n| n + settle)
            .expect("refusal code");
        assert!(refusal < read, "{body}");
    }

    #[test]
    fn upgrade_marks_the_commit_after_the_last_failure_return_and_before_the_cleanup() {
        let after = upgrade_body_after_backup().replace("\r\n", "\n");
        let last_return = after.rfind("return Err(").expect("failure return");
        let state = after.find("build_mtproto_state_write(").expect("state");
        let commit = after
            .find("build_backup_commit(")
            .unwrap_or_else(|| panic!("the commit mark is never written:\n{after}"));
        let cleanup = after.find("build_backup_cleanup(").expect("cleanup");
        assert!(
            state < last_return && last_return < commit && commit < cleanup,
            "{after}"
        );
    }

    // ─── Phase 39 plan 28, task 3: the upgrade keeps what the app does not own (MTP-WR-05) ───

    const MERGE_SECRET: &str = "0123456789abcdef0123456789abcdef";
    const MERGE_OLD_SECRET: &str = "fedcba9876543210fedcba9876543210";
    const MERGE_BOB: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const MERGE_CONFIG_ERROR: &str = "MTPROTO_UPGRADE_FAILED|config";

    fn admin_toml() -> String {
        format!(
            "# admin note: keep me\n\
[general]\n\
log_level = \"debug\"\n\
use_middle_proxy = true\n\
\n\
[general.modes]\n\
classic = true\n\
secure = true\n\
tls = false\n\
\n\
[general.links]\n\
show = [\"alice\"]\n\
\n\
[server]\n\
port = 9443\n\
max_connections = 100\n\
\n\
[server.api]\n\
enabled = false\n\
listen = \"0.0.0.0:9091\"\n\
whitelist = [\"10.0.0.0/8\"]\n\
\n\
[censorship]\n\
tls_domain = \"old.example.com\"\n\
mask = false\n\
mask_port = 8443\n\
\n\
[access.users]\n\
trusttunnel = \"{MERGE_OLD_SECRET}\"\n\
bob = \"{MERGE_BOB}\"\n"
        )
    }

    fn merged_value(existing: &str) -> toml::Value {
        merge_telemt_toml(existing, 8443, MERGE_SECRET, "petrovich.ru")
            .unwrap_or_else(|e| panic!("merge failed: {e}"))
            .parse::<toml::Value>()
            .expect("the merged text is valid TOML")
    }

    #[test]
    fn merge_keeps_extra_users_and_admin_keys() {
        let text = merge_telemt_toml(&admin_toml(), 8443, MERGE_SECRET, "petrovich.ru")
            .unwrap_or_else(|e| panic!("merge failed: {e}"));
        let doc = text.parse::<toml::Value>().expect("valid TOML");
        assert_eq!(doc["access"]["users"]["bob"].as_str(), Some(MERGE_BOB));
        assert_eq!(doc["general"]["log_level"].as_str(), Some("debug"));
        assert_eq!(doc["server"]["max_connections"].as_integer(), Some(100));
        assert_eq!(doc["censorship"]["mask_port"].as_integer(), Some(8443));
        assert_eq!(count_telemt_users(&text), 2);
        assert!(text.contains("# admin note: keep me"), "{text}");
    }

    #[test]
    fn merge_sets_the_app_keys() {
        let doc = merged_value(&admin_toml());
        assert_eq!(doc["server"]["port"].as_integer(), Some(8443));
        assert_eq!(
            doc["access"]["users"]["trusttunnel"].as_str(),
            Some(MERGE_SECRET)
        );
        assert_eq!(
            doc["censorship"]["tls_domain"].as_str(),
            Some("petrovich.ru")
        );
        assert_eq!(doc["censorship"]["mask"].as_bool(), Some(true));
        assert_eq!(doc["general"]["use_middle_proxy"].as_bool(), Some(false));
        assert_eq!(doc["general"]["modes"]["classic"].as_bool(), Some(false));
        assert_eq!(doc["general"]["modes"]["secure"].as_bool(), Some(false));
        assert_eq!(doc["general"]["modes"]["tls"].as_bool(), Some(true));
        assert_eq!(doc["general"]["links"]["show"].as_str(), Some("*"));
        assert_eq!(doc["server"]["api"]["enabled"].as_bool(), Some(true));
        assert_eq!(
            doc["server"]["api"]["listen"].as_str(),
            Some("127.0.0.1:9091")
        );
        let whitelist: Vec<&str> = doc["server"]["api"]["whitelist"]
            .as_array()
            .expect("whitelist array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(whitelist, ["127.0.0.1/32"]);
        assert_eq!(doc["server"]["api"]["read_only"].as_bool(), Some(true));
        let own = admin_toml().replace("[server.api]\n", "[server.api]\nread_only = false\n");
        assert_eq!(
            merged_value(&own)["server"]["api"]["read_only"].as_bool(),
            Some(false)
        );
    }

    #[test]
    fn merge_creates_the_tables_a_short_file_lacks() {
        let short = format!("[access.users]\ntrusttunnel = \"{MERGE_OLD_SECRET}\"\n");
        let doc = merged_value(&short);
        assert_eq!(doc["server"]["port"].as_integer(), Some(8443));
        assert_eq!(doc["general"]["modes"]["tls"].as_bool(), Some(true));
        assert_eq!(doc["server"]["api"]["enabled"].as_bool(), Some(true));
        assert_eq!(doc["censorship"]["mask"].as_bool(), Some(true));
        assert_eq!(
            doc["access"]["users"]["trusttunnel"].as_str(),
            Some(MERGE_SECRET)
        );
    }

    #[test]
    fn merge_removes_mss_and_synlimit() {
        let existing = format!(
            "[general]\nsynlimit_per_ip = 5\n\n[server]\nport = 9443\nclient_mss_v4 = 1200\nmax_connections = 100\ntcp = {{ client_mss = 1, keep = 2 }}\n\n[server.deep]\na.synlimit_x = 1\na.keep = 3\n\n[access.users]\ntrusttunnel = \"{MERGE_OLD_SECRET}\"\n"
        );
        let text = merge_telemt_toml(&existing, 8443, MERGE_SECRET, "petrovich.ru")
            .unwrap_or_else(|e| panic!("merge failed: {e}"));
        assert!(!has_mss_or_synlimit(&text), "{text}");
        assert!(!text.contains("client_mss"), "{text}");
        assert!(!text.contains("synlimit"), "{text}");
        let doc = text.parse::<toml::Value>().expect("valid TOML");
        assert_eq!(doc["server"]["max_connections"].as_integer(), Some(100));
        assert_eq!(doc["server"]["tcp"]["keep"].as_integer(), Some(2));
        assert_eq!(doc["server"]["deep"]["a"]["keep"].as_integer(), Some(3));
    }

    #[test]
    fn merge_never_drops_a_user_whose_name_looks_like_a_limit_key() {
        let existing = format!(
            "[access.users]\ntrusttunnel = \"{MERGE_OLD_SECRET}\"\nsynlimit_bob = \"{MERGE_BOB}\"\nclient_mss_eve = \"{MERGE_BOB}\"\n"
        );
        let text = merge_telemt_toml(&existing, 8443, MERGE_SECRET, "petrovich.ru")
            .unwrap_or_else(|e| panic!("merge failed: {e}"));
        let doc = text.parse::<toml::Value>().expect("valid TOML");
        assert_eq!(
            doc["access"]["users"]["synlimit_bob"].as_str(),
            Some(MERGE_BOB)
        );
        assert_eq!(
            doc["access"]["users"]["client_mss_eve"].as_str(),
            Some(MERGE_BOB)
        );
        assert_eq!(count_telemt_users(&text), 3);
    }

    #[test]
    fn merge_refuses_invalid_toml_without_echoing_it() {
        let broken = "[server\nport = 8443\nsecret_marker = \"LEAKED_VALUE_123\"\n";
        let err = merge_telemt_toml(broken, 8443, MERGE_SECRET, "petrovich.ru")
            .expect_err("an unparsable file is refused");
        assert_eq!(err, MERGE_CONFIG_ERROR);
        assert!(!err.contains("LEAKED_VALUE_123"), "{err}");
    }

    #[test]
    fn merge_refuses_a_scalar_where_an_app_table_belongs() {
        let existing =
            format!("server = 5\n[access.users]\ntrusttunnel = \"{MERGE_OLD_SECRET}\"\n");
        assert_eq!(
            merge_telemt_toml(&existing, 8443, MERGE_SECRET, "petrovich.ru").err(),
            Some(MERGE_CONFIG_ERROR.to_string())
        );
    }

    #[test]
    fn merge_refuses_inputs_that_would_not_be_safe_in_a_root_heredoc() {
        let existing = admin_toml();
        for (port, secret, domain) in [
            (8443, "not-hex", "petrovich.ru"),
            (8443, MERGE_SECRET, "bad domain; rm -rf /"),
            (80, MERGE_SECRET, "petrovich.ru"),
            (0, MERGE_SECRET, "petrovich.ru"),
        ] {
            assert_eq!(
                merge_telemt_toml(&existing, port, secret, domain).err(),
                Some(MERGE_CONFIG_ERROR.to_string()),
                "{port} {domain}"
            );
        }
    }

    #[test]
    fn merge_round_trips_the_apps_rendering() {
        // The app's own file merged with other values gives exactly what the renderer
        // writes for those values: the merge owns the same keys the renderer does.
        let first = render_telemt_toml(9443, MERGE_OLD_SECRET, "old.example.com");
        let merged = merge_telemt_toml(&first, 8443, MERGE_SECRET, "petrovich.ru")
            .unwrap_or_else(|e| panic!("merge failed: {e}"));
        let expected = render_telemt_toml(8443, MERGE_SECRET, "petrovich.ru");
        assert_eq!(
            merged.parse::<toml::Value>().expect("merged"),
            expected.parse::<toml::Value>().expect("rendered")
        );
        assert!(merged.ends_with('\n'), "{merged:?}");
    }

    #[test]
    fn merge_is_idempotent() {
        let once = merge_telemt_toml(&admin_toml(), 8443, MERGE_SECRET, "petrovich.ru")
            .unwrap_or_else(|e| panic!("merge failed: {e}"));
        let twice = merge_telemt_toml(&once, 8443, MERGE_SECRET, "petrovich.ru")
            .unwrap_or_else(|e| panic!("merge failed: {e}"));
        assert_eq!(once, twice);
    }

    #[test]
    fn config_write_command_writes_a_private_file_through_two_uuid_heredocs() {
        let cmd = build_config_write_command("sudo ", "[server]\nport = 8443\n");
        assert!(cmd.starts_with("sudo bash <<'CFG_OUTER_"), "{cmd}");
        for needed in [
            "cat > /etc/telemt/telemt.toml <<'CFG_INNER_",
            "port = 8443",
            "chown root:telemt /etc/telemt/telemt.toml",
            "chmod 640 /etc/telemt/telemt.toml",
            "rm -rf /var/lib/tt-mtproto/.kinds-change",
            "echo CONFIG_OK",
        ] {
            assert!(cmd.contains(needed), "{needed} missing:\n{cmd}");
        }
        let other = build_config_write_command("sudo ", "[server]\nport = 8443\n");
        let delim = |c: &str| {
            c.lines()
                .find_map(|l| l.split("<<'CFG_INNER_").nth(1).map(str::to_string))
                .unwrap_or_default()
        };
        assert_ne!(delim(&cmd), delim(&other), "one fresh delimiter per call");
    }

    #[test]
    fn config_text_write_goes_through_the_quiet_exec_and_the_shared_builder() {
        let body = fn_body(concat!("async fn ", "write_telemt_config_text("));
        assert!(!body.is_empty(), "write_telemt_config_text not written");
        assert!(body.contains("exec_command_quiet("), "{body}");
        assert!(!body.contains("exec_command("), "{body}");
        assert!(body.contains("build_config_write_command("), "{body}");
        assert!(body.contains("CONFIG_OK"), "{body}");
    }

    #[test]
    fn upgrade_merges_instead_of_rendering_and_writes_the_text_quietly() {
        let body = mtproto_upgrade_body().replace("\r\n", "\n");
        assert!(!body.contains("render_telemt_toml("), "{body}");
        let read = body.find("read_proxy_config(").expect("read");
        let merge = body.find("merge_telemt_toml(").expect("merge");
        let write = body.find("write_telemt_config_text(").expect("write");
        assert!(read < merge && merge < write, "{body}");
    }

    #[test]
    fn upgrade_requires_the_same_user_count_after_the_restart() {
        let body = mtproto_upgrade_body().replace("\r\n", "\n");
        let start = body.find("start_telemt_and_wait(").expect("start");
        let tail = &body[start..];
        assert!(tail.contains("user_count"), "{tail}");
        let reader = read_proxy_config_body();
        assert!(reader.contains("count_telemt_users("), "{reader}");
    }

    #[test]
    fn upgrade_never_logs_the_merged_config() {
        // The merged file can hold other users' secrets: it is read and written only through
        // the quiet exec, and nothing in the upgrade formats it.
        let body = mtproto_upgrade_body().replace("\r\n", "\n");
        for forbidden in ["emit_log", "println!", "eprintln!", "log::", "tracing::"] {
            assert!(!body.contains(forbidden), "{forbidden}:\n{body}");
        }
        let reader = read_proxy_config_body();
        assert!(!reader.contains("emit_log"), "{reader}");
        let source = include_str!("./server_mtproto.rs").replace("\r\n", "\n");
        let at = source
            .find(concat!("pub(crate) struct ", "ProxyRead"))
            .expect("the read result struct");
        let head = &source[at.saturating_sub(200)..at];
        assert!(!head.contains("derive(Debug"), "{head}");
    }

    // ─── Phase 39 plan 08, task 3: the confirmed clean reinstall (D-24, D-05) ───

    fn is_32_hex(s: &str) -> bool {
        s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit())
    }

    #[test]
    fn secret_policy_fresh_generates_a_new_secret_whatever_exists() {
        let existing = "a".repeat(32);
        let secret = resolve_secret(SecretPolicy::Fresh, Some(&existing)).unwrap();
        assert!(is_32_hex(&secret), "{secret}");
        assert_ne!(secret, existing);
    }

    #[test]
    fn secret_policy_fresh_never_repeats() {
        let a = resolve_secret(SecretPolicy::Fresh, None).unwrap();
        let b = resolve_secret(SecretPolicy::Fresh, None).unwrap();
        assert!(is_32_hex(&a) && is_32_hex(&b));
        assert_ne!(a, b);
    }

    #[test]
    fn secret_policy_reuse_returns_a_valid_existing_secret() {
        let existing = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            resolve_secret(SecretPolicy::ReuseIfValid, Some(existing)).unwrap(),
            existing
        );
    }

    #[test]
    fn secret_policy_reuse_replaces_a_missing_or_invalid_secret() {
        for existing in [
            None,
            Some(""),
            Some("short"),
            Some("zz".repeat(16).as_str()),
        ] {
            let secret = resolve_secret(SecretPolicy::ReuseIfValid, existing).unwrap();
            assert!(is_32_hex(&secret), "{secret}");
            assert_ne!(Some(secret.as_str()), existing);
        }
    }

    #[test]
    fn secret_policy_use_accepts_exactly_32_hex_characters() {
        let given = "ABCDEF0123456789abcdef0123456789".to_string();
        assert_eq!(
            resolve_secret(SecretPolicy::Use(given.clone()), Some("ignored")).unwrap(),
            given
        );
    }

    #[test]
    fn secret_policy_use_refuses_anything_else() {
        let bad_values = [
            String::new(),
            "abc".to_string(),
            "g".repeat(32),
            "a".repeat(33),
            "a b c d e f 0123456789abcdef".to_string(),
        ];
        for bad in bad_values {
            assert_eq!(
                resolve_secret(SecretPolicy::Use(bad.clone()), None),
                Err("TELEMT_SECRET_INVALID".to_string()),
                "{bad}"
            );
        }
    }

    #[test]
    fn install_options_default_keeps_todays_install_behaviour() {
        let opts = InstallOptions::default();
        assert_eq!(opts.tls_domain, None);
        assert!(matches!(opts.secret, SecretPolicy::ReuseIfValid));
    }

    #[test]
    fn install_options_refuse_a_bad_domain_with_the_domain_validator_error() {
        let opts = InstallOptions {
            tls_domain: Some("bad domain;id".to_string()),
            secret: SecretPolicy::Fresh,
            ..InstallOptions::default()
        };
        assert_eq!(
            validate_install_options(&opts),
            validate_tls_domain("bad domain;id")
        );
        assert!(validate_install_options(&opts).is_err());
    }

    #[test]
    fn install_options_accept_a_plain_domain_and_no_domain() {
        let with = InstallOptions {
            tls_domain: Some("example.com".to_string()),
            secret: SecretPolicy::Fresh,
            ..InstallOptions::default()
        };
        assert_eq!(validate_install_options(&with), Ok(()));
        assert_eq!(validate_install_options(&InstallOptions::default()), Ok(()));
    }

    #[test]
    fn install_options_refuse_a_given_secret_that_is_not_hex() {
        let opts = InstallOptions {
            tls_domain: None,
            secret: SecretPolicy::Use("not-a-secret".to_string()),
            ..InstallOptions::default()
        };
        assert_eq!(
            validate_install_options(&opts),
            Err("TELEMT_SECRET_INVALID".to_string())
        );
    }

    #[test]
    fn teardown_removes_the_upgrade_backup_folder() {
        for ours in [false, true] {
            let s = build_telemt_teardown("sudo ", 8443, 2222, ours);
            assert!(s.contains("rm -rf /opt/trusttunnel/.mtproto-backup"), "{s}");
        }
        let s = build_telemt_teardown("sudo ", 0, 2222, false);
        assert!(s.contains("rm -rf /opt/trusttunnel/.mtproto-backup"), "{s}");
    }

    /// Body of `run_telemt_install`, located without writing its own signature literally.
    fn run_telemt_install_body() -> String {
        let source = include_str!("./server_mtproto.rs");
        let marker = concat!("pub(crate) async fn ", "run_telemt_install(");
        source
            .split(marker)
            .nth(1)
            .and_then(|s| s.split("\n// ═══").next())
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn run_install_validates_the_options_before_it_connects() {
        let body = run_telemt_install_body();
        let validate = body.find("validate_install_options(").unwrap_or_else(|| {
            panic!("run_telemt_install not written or no option check:\n{body}")
        });
        let connect = body.find("connect_with_app(").expect("connect");
        assert!(
            validate < connect,
            "an option error must precede any server change"
        );
    }

    #[test]
    fn run_install_uses_a_given_domain_instead_of_the_hostname_lookup() {
        let body = run_telemt_install_body();
        let given = body
            .find("opts.tls_domain")
            .unwrap_or_else(|| panic!("opts.tls_domain unused:\n{body}"));
        let lookup = body
            .find("read_trusttunnel_hostname_or_ip(")
            .expect("the lookup stays the default");
        assert!(given < lookup, "{body}");
    }

    #[test]
    fn run_install_takes_its_secret_from_resolve_secret_not_from_the_server() {
        let body = run_telemt_install_body();
        assert!(body.contains("resolve_secret("), "{body}");
        assert!(!body.contains("openssl rand"), "{body}");
        assert!(
            body.contains("matches!(opts.secret, SecretPolicy::ReuseIfValid)"),
            "the existing config is read only when its secret may be reused:\n{body}"
        );
    }

    #[test]
    fn the_public_install_is_run_telemt_install_with_default_options() {
        let source = include_str!("./server_mtproto.rs");
        let body = source
            .split(concat!("pub async fn ", "mtproto_install("))
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .unwrap_or("");
        assert!(
            body.contains("run_telemt_install("),
            "mtproto_install must delegate:\n{body}"
        );
        assert!(body.contains("InstallOptions::default()"), "{body}");
    }

    fn mtproto_reinstall_clean_body() -> String {
        let source = include_str!("./server_mtproto.rs");
        let marker = concat!("pub async fn ", "mtproto_reinstall_clean(");
        source
            .split(marker)
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn reinstall_never_tears_down_and_swaps_with_a_backup() {
        let body = mtproto_reinstall_clean_body();
        let probe = body
            .find("build_mtproto_marker_probe(")
            .unwrap_or_else(|| panic!("mtproto_reinstall_clean not written:\n{body}"));
        let install = body.find("run_telemt_install(").expect("install");
        assert!(probe < install, "{body}");
        assert!(
            !body.contains("build_telemt_teardown("),
            "nothing is deleted before the pinned file is verified and the backup exists:\n{body}"
        );
        assert!(body.contains("SecretPolicy::Fresh"), "{body}");
        assert!(body.contains("backup_and_restore: true"), "{body}");
        assert!(body.contains("previous_port: Some(current_port)"), "{body}");
    }

    #[test]
    fn reinstall_refuses_a_foreign_proxy_before_the_install() {
        let body = mtproto_reinstall_clean_body();
        let refusal = body.find("MTPROTO_NOT_OURS").expect("refusal code");
        let install = body.find("run_telemt_install(").expect("install");
        assert!(refusal < install, "{body}");
    }

    #[test]
    fn reinstall_checks_options_and_port_before_the_install() {
        let body = mtproto_reinstall_clean_body();
        let install = body.find("run_telemt_install(").expect("install");
        for check in ["validate_install_options(", "validate_mtproto_port("] {
            let at = body
                .find(check)
                .unwrap_or_else(|| panic!("{check} missing:\n{body}"));
            assert!(at < install, "{check} must run before the install");
        }
        let probe = body.find("build_mtproto_marker_probe(").expect("probe");
        let endpoint_check = body.rfind("validate_mtproto_port(").expect("full check");
        assert!(
            endpoint_check < install && probe < endpoint_check,
            "the VPN endpoint port is known only after connecting; it is still checked first"
        );
    }

    #[test]
    fn reinstall_keeps_the_nftables_package_and_runs_no_root_script_of_its_own() {
        let body = mtproto_reinstall_clean_body();
        assert!(!body.contains("apt-get"), "{body}");
        assert!(
            !body.contains("<<'"),
            "the swap scripts live in run_telemt_install:\n{body}"
        );
    }

    #[test]
    fn reinstall_reads_the_old_port_with_the_grep_builder_only() {
        let body = mtproto_reinstall_clean_body();
        assert!(body.contains("build_telemt_port_read("), "{body}");
        assert!(!body.contains("telemt.toml"), "no secret read:\n{body}");
    }

    #[test]
    fn reinstall_command_is_registered_and_shares_the_install_cancel_flag() {
        let commands = include_str!("../../commands/ssh_commands.rs");
        let body = commands
            .split(concat!("pub async fn ", "mtproto_reinstall_clean("))
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .unwrap_or("");
        assert!(!body.is_empty(), "the Tauri command is missing");
        for needed in [
            "mtproto_port: u16",
            "tls_domain: Option<String>",
            "ssh::mtproto_reinstall_clean(",
            "mtproto_install_cancel",
        ] {
            assert!(body.contains(needed), "{needed} missing:\n{body}");
        }
        assert_eq!(
            body.matches(".store(false, Ordering::SeqCst)").count(),
            2,
            "the flag is cleared before and after, like the install"
        );
        let lib = include_str!("../../lib.rs");
        assert!(lib.contains("commands::ssh_commands::mtproto_reinstall_clean,"));
        let reexports = include_str!("../mod.rs");
        assert!(reexports.contains("mtproto_reinstall_clean,"));
    }

    // ─── Phase 39 plan 21, task 1: a failed swap leaves the previous proxy working ───

    #[test]
    fn swap_failure_code_marks_a_restored_swap() {
        assert_eq!(
            swap_failure_code("TELEMT_START_FAILED", true),
            "MTPROTO_SWAP_RESTORED|TELEMT_START_FAILED"
        );
    }

    #[test]
    fn swap_failure_code_marks_a_failed_restore_and_keeps_only_the_code_head() {
        assert_eq!(
            swap_failure_code("MTPROTO_PORT_BUSY|8443|nginx", false),
            "MTPROTO_SWAP_RESTORE_FAILED|MTPROTO_PORT_BUSY"
        );
        assert_eq!(
            swap_failure_code("MTPROTO_PORT_BUSY|8443|nginx", true),
            "MTPROTO_SWAP_RESTORED|MTPROTO_PORT_BUSY"
        );
    }

    #[test]
    fn swap_failure_code_never_carries_free_text() {
        let long = "A".repeat(65);
        for bad in [
            "ssh: connection reset by 10.0.0.1",
            "",
            "lower",
            "AB",
            "has space|x",
            "SECRET\nTEXT",
            long.as_str(),
        ] {
            assert_eq!(
                swap_failure_code(bad, true),
                "MTPROTO_SWAP_RESTORED|unknown",
                "{bad:?}"
            );
            assert_eq!(
                swap_failure_code(bad, false),
                "MTPROTO_SWAP_RESTORE_FAILED|unknown",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn port_held_by_another_service_is_true_for_a_foreign_listener() {
        let line = "LISTEN 0 511 0.0.0.0:8443 0.0.0.0:* users:((\"nginx\",pid=1,fd=6))";
        assert!(port_held_by_another_service(line));
    }

    #[test]
    fn port_held_by_another_service_is_false_for_the_proxy_being_replaced() {
        for name in ["telemt", "mtproto-proxy"] {
            let line =
                format!("LISTEN 0 511 0.0.0.0:8443 0.0.0.0:* users:((\"{name}\",pid=1,fd=6))");
            assert!(!port_held_by_another_service(&line), "{name}");
        }
    }

    #[test]
    fn port_held_by_another_service_is_false_for_an_empty_or_unnamed_line() {
        assert!(!port_held_by_another_service(""));
        assert!(!port_held_by_another_service("  \n"));
        // No visible process name: the check after the preflight decides.
        assert!(!port_held_by_another_service(
            "LISTEN 0 511 0.0.0.0:8443 0.0.0.0:*"
        ));
    }

    #[test]
    fn old_port_to_close_names_a_different_valid_port_only() {
        assert_eq!(old_port_to_close(Some(8443), 9443), Some(8443));
        assert_eq!(old_port_to_close(Some(8443), 8443), None);
        assert_eq!(old_port_to_close(None, 9443), None);
        assert_eq!(old_port_to_close(Some(0), 9443), None);
    }

    #[test]
    fn swap_order_stages_checks_the_port_then_backs_up_before_any_change() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let stage = body.find("stage_telemt(").expect("stage");
        let port = body
            .find("port_held_by_another_service(")
            .unwrap_or_else(|| panic!("no early port check:\n{body}"));
        let backup = body
            .find("build_telemt_backup(")
            .unwrap_or_else(|| panic!("no backup:\n{body}"));
        assert!(stage < port && port < backup, "{body}");
        for change in ["build_legacy_mtproxy_stop(", "telemt_preflight_cleanup("] {
            let at = body.find(change).expect(change);
            assert!(backup < at, "the backup must come before {change}");
        }
    }

    #[test]
    fn swap_port_check_and_backup_run_only_for_the_swap_flag() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let backup = body.find("build_telemt_backup(").expect("backup");
        let guard = body[..backup]
            .rfind("if opts.backup_and_restore")
            .unwrap_or_else(|| panic!("not behind the flag:\n{body}"));
        assert!(backup - guard < 1800, "the flag must guard the swap block");
        let port = body.find("port_held_by_another_service(").expect("port");
        assert!(
            guard < port,
            "the port pre-check sits inside the same block"
        );
    }

    #[test]
    fn swap_a_refused_backup_stops_before_any_change() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let backup = body.find("build_telemt_backup(").expect("backup");
        let tail = &body[backup..];
        let refusal = tail
            .find("MTPROTO_SWAP_FAILED|backup")
            .expect("refusal code");
        let change = tail
            .find("build_legacy_mtproxy_stop(")
            .expect("first change");
        assert!(refusal < change, "{tail}");
        assert!(
            body.contains("exec_command_quiet(&handle, &build_telemt_backup("),
            "the backup holds the secret and goes through the quiet exec"
        );
    }

    #[test]
    fn swap_a_failure_before_the_new_proxy_is_active_restores_over_a_fresh_session() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let rollback = body
            .find("// ─── Cancel/error rollback")
            .expect("rollback section");
        let after = &body[rollback..];
        let restore = after
            .find("restore_over_fresh_session(")
            .unwrap_or_else(|| panic!("no restore after the race:\n{after}"));
        let window = &after[..restore];
        assert!(window.contains("backup_taken.load("), "{window}");
        assert!(window.contains("committed.load("), "{window}");
        assert!(after.contains("swap_failure_code("), "{after}");
    }

    #[test]
    fn swap_restore_helper_opens_a_new_connection_and_stays_quiet() {
        let helper = fn_body(concat!("async fn ", "restore_over_fresh_session("));
        assert!(!helper.is_empty(), "helper not written");
        // The one bounded connect loop lives in `open_fresh_session`.
        assert!(helper.contains("open_fresh_session("), "{helper}");
        assert!(!helper.contains("connect_with_app("), "{helper}");
        let opener = fn_body(concat!("async fn ", "open_fresh_session("));
        assert!(!opener.is_empty(), "open_fresh_session not written");
        assert!(opener.contains("connect_with_app("), "{opener}");
        assert!(opener.contains("RESTORE_CONNECT_ATTEMPTS"), "{opener}");
        assert!(opener.contains("RESTORE_CONNECT_WINDOW_SECS"), "{opener}");
        assert!(helper.contains("build_telemt_restore(sudo)"), "{helper}");
        assert!(helper.contains("exec_command_quiet("), "{helper}");
        assert!(helper.contains("RESTORE_OK"), "{helper}");
        for forbidden in ["emit_log", "secret", "emit_mtproto_step"] {
            assert!(!helper.contains(forbidden), "{forbidden}:\n{helper}");
        }
    }

    #[test]
    fn swap_a_verified_success_deletes_the_backup_and_closes_the_old_port() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let rollback = body
            .find("// ─── Cancel/error rollback")
            .expect("rollback section");
        let after = &body[rollback..];
        for needed in [
            "build_backup_cleanup(",
            "old_port_to_close(",
            "build_ufw_delete_by_number(",
            "UFWOLD_EOF_{}",
        ] {
            assert!(
                after.contains(needed),
                "{needed} missing after the race:\n{after}"
            );
        }
        assert!(
            after.contains("params.port"),
            "the SSH port is excluded from the deletion (H-04)"
        );
    }

    // ─── Phase 39 plan 33, task 2: a settled new proxy, a commit over any session ───

    #[test]
    fn strict_exit_ok_accepts_only_a_real_exit_zero() {
        let ok = |code: i32| Ok((String::new(), code));
        assert!(strict_exit_ok(&ok(0)));
        // The channel closed without an exit status: the command may not have run at all.
        assert!(!strict_exit_ok(&ok(-1)));
        assert!(!strict_exit_ok(&ok(1)));
        assert!(!strict_exit_ok(&Err("SSH_CHANNEL_FAILED|x".to_string())));
    }

    #[test]
    fn telemt_settled_is_bounded_and_quiet() {
        assert_eq!(TELEMT_SETTLE_TIMEOUT, Duration::from_secs(75));
        assert!(
            u64::from(
                crate::ssh::server::server_mtproto_fix::SETTLE_BIND_POLLS
                    + crate::ssh::server::server_mtproto_fix::SETTLE_STEADY_POLLS,
            ) + 15
                <= TELEMT_SETTLE_TIMEOUT.as_secs(),
            "the command timeout must cover the longest settle wait"
        );
        let body = fn_body(concat!("async fn ", "telemt_settled("));
        assert!(!body.is_empty(), "telemt_settled not written");
        for needed in [
            "build_telemt_settle_check(",
            "parse_telemt_settle(",
            "exec_command_quiet(",
            "TELEMT_SETTLE_TIMEOUT",
        ] {
            assert!(body.contains(needed), "{needed}:\n{body}");
        }
        for forbidden in ["exec_command(", "emit_log", "emit_mtproto_step", "secret"] {
            assert!(!body.contains(forbidden), "{forbidden}:\n{body}");
        }
    }

    #[test]
    fn exec_on_any_session_retries_once_over_a_fresh_session_only_when_the_exit_is_not_zero() {
        let body = fn_body(concat!("async fn ", "exec_on_any_session("));
        assert!(!body.is_empty(), "exec_on_any_session not written");
        assert!(body.contains("exec_command_quiet("), "{body}");
        assert!(!body.contains("exec_command("), "{body}");
        let first = body.find("strict_exit_ok(").expect("first test");
        let fresh = body.find("open_fresh_session(").expect("fresh session");
        let second = body.rfind("strict_exit_ok(").expect("second test");
        assert!(first < fresh && fresh < second, "{body}");
        for forbidden in ["emit_log", "secret", "is_err()"] {
            assert!(!body.contains(forbidden), "{forbidden}:\n{body}");
        }
    }

    #[test]
    fn swap_commits_only_after_the_new_proxy_has_settled_on_its_port() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let start = body.find("start_telemt_and_wait(").expect("start");
        let settled = body
            .find("telemt_settled(")
            .unwrap_or_else(|| panic!("the new proxy is never checked:\n{body}"));
        let committed = body.find("committed.store(true").expect("commit");
        assert!(start < settled && settled < committed, "{body}");
        let between = &body[settled..committed];
        assert!(
            between.contains("TELEMT_START_FAILED"),
            "an unsettled proxy fails before the point of no return:\n{between}"
        );
        let window: String = body[start..settled].split_whitespace().collect();
        assert!(
            window.contains("backup_taken.load("),
            "only a swap has an old proxy to restore:\n{window}"
        );
        let call: String = body[settled..committed].split_whitespace().collect();
        assert!(
            call.contains("telemt_settled(&handle,sudo,Some(port))"),
            "{call}"
        );
    }

    #[test]
    fn swap_commit_point_and_cleanup_go_over_any_reachable_session() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let command = body.find("build_commit_point_command(").expect("commit");
        let meko = body.find("MEKO_EOF_").expect("next step");
        let commit_block = &body[command..meko];
        assert!(
            commit_block.contains("exec_on_any_session("),
            "{commit_block}"
        );
        assert!(!commit_block.contains(".is_err()"), "{commit_block}");
        let rollback = body
            .find("Verified success of a swap")
            .expect("cleanup section");
        let cleanup_block = &body[rollback..];
        assert!(
            cleanup_block.contains("exec_on_any_session("),
            "{cleanup_block}"
        );
        assert!(
            cleanup_block.contains("build_backup_cleanup("),
            "{cleanup_block}"
        );
        assert!(!cleanup_block.contains(".is_err()"), "{cleanup_block}");
    }

    #[test]
    fn upgrade_verify_also_requires_a_settled_proxy_on_its_own_port() {
        let after = upgrade_body_after_backup().replace("\r\n", "\n");
        let verify = after.find("\"verify\", \"running\"").expect("verify step");
        let done = after.find("\"verify\", \"done\"").expect("verify done");
        let block: String = after[verify..done].split_whitespace().collect();
        assert!(
            block.contains("telemt_settled(&handle,sudo,Some(old.port))"),
            "{block}"
        );
        assert!(block.contains("config_unchanged("), "{block}");
        assert!(block.contains("UpgradeStep::Verify"), "{block}");
    }

    #[test]
    fn upgrade_commit_mark_and_cleanup_go_over_any_reachable_session_in_that_order() {
        let after = upgrade_body_after_backup().replace("\r\n", "\n");
        let last_return = after.rfind("return Err(").expect("failure return");
        let tail = &after[last_return..];
        let commit = tail.find("build_backup_commit(").expect("commit mark");
        let cleanup = tail.find("build_backup_cleanup(").expect("cleanup");
        assert!(commit < cleanup, "{tail}");
        assert_eq!(tail.matches("exec_on_any_session(").count(), 2, "{tail}");
        assert!(
            !tail.contains(".is_err()"),
            "no same-handle retry left:\n{tail}"
        );
        let first = tail.find("exec_on_any_session(").expect("first");
        let second = tail.rfind("exec_on_any_session(").expect("second");
        assert!(
            first < commit && commit < second && second < cleanup,
            "{tail}"
        );
    }

    // ─── Phase 39 plan 33, task 3: the right old port, an exact port probe ───

    #[test]
    fn port_probe_matches_the_local_address_column_anchored_at_its_end() {
        let probe = build_port_listener_probe("sudo ", 2096);
        assert!(probe.contains("p\"$\""), "{probe}");
        assert!(probe.contains("$4 ~ p"), "{probe}");
        assert!(probe.starts_with("sudo ss -tlnp"), "{probe}");
        assert!(probe.contains("head -1"), "{probe}");
        assert!(
            !probe.contains("$0 ~"),
            "no unanchored whole-line match:\n{probe}"
        );
    }

    fn probe_output(h: &crate::ssh::server::script_harness::ScriptHarness, port: u16) -> String {
        let run = h.run(&build_port_listener_probe("", port));
        assert_eq!(run.status, 0, "{run:?}");
        run.stdout.trim().to_string()
    }

    const SS_TELEMT_2096: &str =
        "LISTEN 0 4096 0.0.0.0:2096 0.0.0.0:* users:((\"telemt\",pid=1,fd=3))";
    const SS_OTHER_20960: &str =
        "LISTEN 0 4096 0.0.0.0:20960 0.0.0.0:* users:((\"nginx\",pid=7,fd=5))";

    #[test]
    fn harness_port_probe_matches_only_the_exact_port() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        // A longer port that starts with the same digits comes first: it must not win.
        h.set_ss(&format!("{SS_OTHER_20960}\n{SS_TELEMT_2096}"));
        let line = probe_output(&h, 2096);
        assert!(line.contains("telemt"), "{line}");
        assert!(!line.contains("20960"), "{line}");

        // Only the longer port listens: the shorter one is free.
        h.set_ss(SS_OTHER_20960);
        assert_eq!(probe_output(&h, 2096), "");
        assert!(probe_output(&h, 20960).contains("nginx"));
    }

    #[test]
    fn harness_port_probe_counts_an_ipv6_listener_and_ignores_the_peer_column() {
        use crate::ssh::server::script_harness::ScriptHarness;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.set_ss("LISTEN 0 4096 [::]:2096 [::]:* users:((\"telemt\",pid=1,fd=3))");
        assert!(probe_output(&h, 2096).contains("telemt"));
        // Port 2096 only in the peer column, a different local port: not a listener on 2096.
        h.set_ss("ESTAB 0 0 10.0.0.1:443 192.0.2.7:2096");
        assert_eq!(probe_output(&h, 2096), "");
    }

    // ─── Phase 39 plan 45: the unit drop-in folder of the proxy (G-39-12) ───

    #[test]
    fn harness_teardown_removes_the_unit_drop_in_folder_and_only_that() {
        use crate::ssh::server::script_harness::ScriptHarness;
        use crate::ssh::server::server_camouflage::WEB_DECOY_CONF;
        use crate::ssh::server::server_web_proxy::WEB_LOCATION_CONF;
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write("/etc/systemd/system/telemt.service", "unit\n");
        h.write(
            "/etc/systemd/system/telemt.service.d/limits.conf",
            "[Service]\nLimitNOFILE=1\n",
        );
        h.write("/etc/systemd/system/ssh.service", "ssh unit\n");
        h.write("/etc/systemd/system/ssh.service.d/own.conf", "own\n");
        // The door of WEB in the site goes with the proxy behind it (phase 47).
        let web = [WEB_LOCATION_CONF, WEB_DECOY_CONF];
        for file in web {
            h.write(file, "# ours\n");
        }
        let run = h.run(&build_telemt_teardown("", 0, 2222, false));
        assert!(run.printed("TELEMT_CLEANUP_OK"), "{run:?}");
        assert!(web.iter().all(|file| !h.exists(file)), "{run:?}");
        assert!(!h.exists("/etc/systemd/system/telemt.service"), "{run:?}");
        assert!(
            !h.exists("/etc/systemd/system/telemt.service.d"),
            "the drop-in folder goes with the proxy: {run:?}"
        );
        assert_eq!(h.read("/etc/systemd/system/ssh.service"), "ssh unit\n");
        assert_eq!(
            h.read("/etc/systemd/system/ssh.service.d/own.conf"),
            "own\n",
            "another service's folder stays"
        );
    }

    #[test]
    fn unit_install_drops_foreign_dropins_only_when_asked_and_before_the_unit_is_written() {
        let body =
            fn_body(concat!("async fn ", "install_telemt_systemd_unit(")).replace("\r\n", "\n");
        let flag = body.find("if drop_foreign_dropins").expect("the flag");
        let rm = body
            .find("rm -rf /etc/systemd/system/telemt.service.d")
            .expect("the folder removal");
        let write = body
            .find("cat > /etc/systemd/system/telemt.service")
            .expect("the unit write");
        assert!(flag < rm, "the removal is behind the flag:\n{body}");
        let placeholder = body.find("{dropins}").expect("placeholder");
        assert!(
            placeholder < write,
            "the folder goes before the unit is written:\n{body}"
        );
    }

    #[test]
    fn unit_install_callers_pass_the_swap_flag() {
        let install: String = run_telemt_install_body().split_whitespace().collect();
        assert!(
            install
                .contains("install_telemt_systemd_unit(&handle,app,sudo,opts.backup_and_restore)"),
            "{install}"
        );
        let upgrade: String = mtproto_upgrade_body().split_whitespace().collect();
        assert!(
            upgrade.contains("install_telemt_systemd_unit(&handle,app,sudo,false)"),
            "{upgrade}"
        );
    }

    #[test]
    fn the_upgrade_of_our_own_proxy_keeps_the_administrators_unit_drop_ins() {
        // R4-1: the proxy is already ours, so nothing in `telemt.service.d` came from a replaced
        // foreign proxy; on a successful upgrade the backup is deleted, so a removal there would
        // destroy the administrator's own overrides for good.
        let upgrade: String = mtproto_upgrade_body().split_whitespace().collect();
        assert!(
            !upgrade.contains("install_telemt_systemd_unit(&handle,app,sudo,true)"),
            "{upgrade}"
        );
    }

    #[test]
    fn swap_reads_the_previous_port_again_after_the_leftover_was_settled() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let settle = body.find("settle_leftover_backup(").expect("settle");
        let read = body
            .find("build_telemt_port_read(")
            .unwrap_or_else(|| panic!("the previous port is never re-read:\n{body}"));
        let parse = body.find("parse_telemt_port_line(").expect("parse");
        let close = body.find("old_port_to_close(").expect("close");
        assert!(settle < read && read < parse && parse < close, "{body}");
        let flat: String = body.split_whitespace().collect();
        assert!(
            flat.contains("old_port_to_close(previous_port,port)"),
            "the close uses the re-read value:\n{body}"
        );
        assert!(
            !flat.contains("old_port_to_close(opts.previous_port"),
            "{body}"
        );
        assert!(
            body.contains("exec_command_quiet(&handle, &build_telemt_port_read("),
            "{body}"
        );
    }

    #[test]
    fn swap_without_a_caller_port_reads_and_closes_nothing() {
        // A foreign replacement passes no previous port: nothing is re-read.
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let read = body.find("build_telemt_port_read(").expect("read");
        let guard = body[..read]
            .rfind("opts.previous_port")
            .unwrap_or_else(|| panic!("the read is not tied to the caller's port:\n{body}"));
        assert!(read - guard < 300, "{}", &body[guard..read]);
        let flat: String = body[guard..read].split_whitespace().collect();
        assert!(flat.contains("Some("), "{flat}");
    }

    // ─── Phase 39 plan 21, task 2: a cancel never destroys a proxy the user had ───

    #[test]
    fn the_rollback_takes_back_only_a_plain_install_that_changed_the_server() {
        for (cancelled, had_own, changed, backup, allowed) in [
            (true, false, true, false, true),
            (true, true, true, false, true),
            // The files without a marker would read as a proxy of somebody else.
            (false, false, true, false, true),
            // Our own proxy was there: the next try goes on with what it finds.
            (false, true, true, false, false),
            (true, false, false, false, false),
            (false, false, false, false, false),
            (true, false, true, true, false),
            (false, false, true, true, false),
        ] {
            assert_eq!(
                install_rollback_allowed(cancelled, had_own, changed, backup),
                allowed,
                "{cancelled} {had_own} {changed} {backup}"
            );
        }
    }

    #[test]
    fn the_destructive_rollback_runs_only_through_the_gate() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        assert_eq!(
            body.matches("rollback_telemt_install(").count(),
            1,
            "{body}"
        );
        let call = body.find("rollback_telemt_install(").expect("call");
        let branch = body[..call].rfind("else if !committed").expect("branch");
        assert!(
            body[branch..call].contains("install_rollback_allowed("),
            "{}",
            &body[branch..call]
        );
        // The session of the install may be what failed.
        let helper = fn_body(concat!("async fn ", "rollback_telemt_install("));
        assert!(helper.contains("exec_on_any_session("), "{helper}");
    }

    #[test]
    fn the_changed_flag_is_set_after_the_backup_and_before_the_first_change() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let backup = body.find("build_telemt_backup(").expect("backup");
        let changed = body
            .find("changed.store(true")
            .unwrap_or_else(|| panic!("no changed flag:\n{body}"));
        let legacy = body
            .find("build_legacy_mtproxy_stop(")
            .expect("first change");
        assert!(backup < changed && changed < legacy, "{body}");
    }

    #[test]
    fn a_restored_cancel_is_still_a_cancel_and_a_failed_one_says_so() {
        assert_eq!(
            swap_failure_code("MTPROTO_INSTALL_CANCELLED", false),
            "MTPROTO_SWAP_RESTORE_FAILED|MTPROTO_INSTALL_CANCELLED"
        );
        let body = run_telemt_install_body().replace("\r\n", "\n");
        assert!(body.contains("cancelled && restored"), "{body}");
    }

    // ─── replacing a proxy this app did not install (Phase 39, D-09) ───

    const FOREIGN_SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn foreign_toml(port: &str, domain: &str, users: &str) -> String {
        format!(
            "[general]\nuse_middle_proxy = true\n\n[server]\nport = {port}\n\n[censorship]\n{domain}\n\n[access.users]\n{users}\n"
        )
    }

    fn one_user_toml() -> String {
        foreign_toml(
            "9443",
            "tls_domain = \"petrovich.ru\"",
            &format!("alice = \"{FOREIGN_SECRET}\""),
        )
    }

    #[test]
    fn single_user_config_gives_port_secret_and_domain() {
        let cfg = parse_telemt_toml_single_user(&one_user_toml()).expect("one readable user");
        assert_eq!(cfg.port, 9443);
        assert_eq!(cfg.secret, FOREIGN_SECRET);
        assert_eq!(cfg.tls_domain.as_deref(), Some("petrovich.ru"));
        assert_eq!(count_telemt_users(&one_user_toml()), 1);
    }

    #[test]
    fn single_user_reads_the_apps_own_rendering() {
        let raw = render_telemt_toml(8443, FOREIGN_SECRET, "wildberries.ru");
        let cfg = parse_telemt_toml_single_user(&raw).expect("our own config reads back");
        assert_eq!(cfg.port, 8443);
        assert_eq!(cfg.secret, FOREIGN_SECRET);
        assert_eq!(cfg.tls_domain.as_deref(), Some("wildberries.ru"));
    }

    #[test]
    fn single_user_is_none_for_two_users_and_the_count_says_two() {
        let raw = foreign_toml(
            "9443",
            "tls_domain = \"petrovich.ru\"",
            &format!(
                "alice = \"{FOREIGN_SECRET}\"\nbob = \"{}\"",
                "ab".repeat(16)
            ),
        );
        assert!(parse_telemt_toml_single_user(&raw).is_none());
        assert_eq!(count_telemt_users(&raw), 2);
    }

    #[test]
    fn single_user_is_none_for_a_secret_that_is_not_32_hex() {
        for bad in ["not-hex-at-all", "0123", &"zz".repeat(16), ""] {
            let raw = foreign_toml(
                "9443",
                "tls_domain = \"petrovich.ru\"",
                &format!("alice = \"{bad}\""),
            );
            assert!(parse_telemt_toml_single_user(&raw).is_none(), "{bad}");
        }
    }

    #[test]
    fn single_user_is_none_for_a_missing_or_impossible_port() {
        let no_port = format!(
            "[censorship]\ntls_domain = \"petrovich.ru\"\n[access.users]\nalice = \"{FOREIGN_SECRET}\"\n"
        );
        assert!(parse_telemt_toml_single_user(&no_port).is_none());
        for port in ["0", "70000", "-1", "\"9443\""] {
            let raw = foreign_toml(
                port,
                "tls_domain = \"petrovich.ru\"",
                &format!("alice = \"{FOREIGN_SECRET}\""),
            );
            assert!(parse_telemt_toml_single_user(&raw).is_none(), "{port}");
        }
    }

    #[test]
    fn single_user_is_none_for_invalid_toml_and_the_count_is_zero() {
        for raw in ["", "[[[ not toml", "port = ", "[access.users\nalice ="] {
            assert!(parse_telemt_toml_single_user(raw).is_none(), "{raw}");
            assert_eq!(count_telemt_users(raw), 0, "{raw}");
        }
    }

    #[test]
    fn a_config_whose_links_would_die_is_not_called_readable() {
        let user = format!("alice = \"{FOREIGN_SECRET}\"");
        // telemt fills in a domain of its own, which is part of every link.
        let no_domain = format!("[server]\nport = 9443\n[access.users]\n{user}\n");
        assert!(parse_telemt_toml_single_user(&no_domain).is_none());
        let empty_domain = foreign_toml("9443", "tls_domain = \"\"", &user);
        assert!(parse_telemt_toml_single_user(&empty_domain).is_none());
        // Links of these two modes mean nothing to the app's own proxy.
        for mode in ["classic", "secure"] {
            let raw = format!(
                "{}\n[general.modes]\n{mode} = true\ntls = true\n",
                one_user_toml()
            );
            assert!(parse_telemt_toml_single_user(&raw).is_none(), "{mode}");
        }
        let only_tls = format!(
            "{}\n[general.modes]\nclassic = false\nsecure = false\ntls = true\n",
            one_user_toml()
        );
        assert!(parse_telemt_toml_single_user(&only_tls).is_some());
    }

    #[test]
    fn single_user_with_a_domain_outside_the_whitelist_is_not_reused() {
        let raw = foreign_toml(
            "9443",
            "tls_domain = \"bad domain;id\"",
            &format!("alice = \"{FOREIGN_SECRET}\""),
        );
        assert!(
            parse_telemt_toml_single_user(&raw).is_none(),
            "a foreign value is never copied into the new config unchecked (S-02)"
        );
    }

    #[test]
    fn foreign_mss_and_synlimit_keys_are_found_in_any_table() {
        for key in [
            "client_mss = 1200",
            "client_mss_bulk = 1300",
            "synlimit = \"nftables\"",
            "synlimit_burst = 24",
            "  client_mss=900",
        ] {
            for table in ["[general]", "[server]", "[censorship]"] {
                let raw = format!("{table}\n{key}\n");
                assert!(has_mss_or_synlimit(&raw), "{table} {key}");
            }
        }
    }

    #[test]
    fn foreign_mss_and_synlimit_are_not_found_in_our_rendering_or_comments() {
        assert!(!has_mss_or_synlimit(&render_telemt_toml(
            8443,
            FOREIGN_SECRET,
            "wildberries.ru"
        )));
        assert!(!has_mss_or_synlimit(&one_user_toml()));
        assert!(!has_mss_or_synlimit(
            "# client_mss = 1200\n# synlimit = 1\n"
        ));
        assert!(!has_mss_or_synlimit(""));
    }

    #[test]
    fn foreign_probe_serializes_exactly_the_documented_keys() {
        let probe = ForeignProbe {
            installed: true,
            managed_by_us: false,
            readable: true,
            port: 9443,
            user_count: 1,
            meko_rules: true,
            meko_sysctl: false,
            has_mss_or_synlimit: true,
            legacy_mtproxy: false,
        };
        let json = serde_json::to_value(&probe).expect("serializes");
        let mut keys: Vec<&str> = json
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "hasMssOrSynlimit",
                "installed",
                "legacyMtproxy",
                "managedByUs",
                "mekoRules",
                "mekoSysctl",
                "port",
                "readable",
                "userCount"
            ]
        );
        assert_eq!(json["port"], 9443);
        assert_eq!(json["userCount"], 1);
        assert_eq!(json["mekoRules"], true);
    }

    #[test]
    fn foreign_config_type_has_no_derive() {
        let source = include_str!("./server_mtproto.rs").replace("\r\n", "\n");
        let at = source
            .find(concat!("pub(crate) struct ", "ForeignTelemtConfig"))
            .expect("struct present");
        let before = &source[at.saturating_sub(120)..at];
        assert!(
            !before.contains("derive("),
            "a secret-bearing type must not derive Debug or Clone:\n{before}"
        );
    }

    fn probe_for_plan(port: u16, meko_rules: bool) -> ForeignProbe {
        ForeignProbe {
            installed: true,
            managed_by_us: false,
            readable: false,
            port,
            user_count: 1,
            meko_rules,
            meko_sysctl: false,
            has_mss_or_synlimit: false,
            legacy_mtproxy: false,
        }
    }

    #[test]
    fn foreign_replacement_of_a_readable_config_reuses_port_secret_and_domain() {
        let cfg = parse_telemt_toml_single_user(&one_user_toml()).expect("readable");
        let (port, opts) = plan_foreign_replacement(&probe_for_plan(9443, false), Some(cfg));
        assert_eq!(port, 9443);
        assert_eq!(opts.tls_domain.as_deref(), Some("petrovich.ru"));
        assert!(opts.replace_foreign);
        assert!(!opts.remove_meko_leftovers);
        assert!(opts.backup_and_restore, "the old proxy is copied first");
        assert_eq!(opts.previous_port, None);
        assert_eq!(
            resolve_secret(opts.secret, None).as_deref(),
            Ok(FOREIGN_SECRET),
            "the old links keep working"
        );
    }

    #[test]
    fn foreign_replacement_of_an_unreadable_config_issues_a_fresh_secret_on_the_foreign_port() {
        let (port, opts) = plan_foreign_replacement(&probe_for_plan(9443, true), None);
        assert_eq!(port, 9443);
        assert!(matches!(opts.secret, SecretPolicy::Fresh));
        assert_eq!(opts.tls_domain, None);
        assert!(opts.replace_foreign);
        assert!(opts.remove_meko_leftovers, "the probe found MEKO rules");
        assert!(opts.backup_and_restore, "the old proxy is copied first");
        assert_eq!(opts.previous_port, None);
    }

    #[test]
    fn foreign_replacement_falls_back_to_8443_when_no_port_is_known() {
        let (port, opts) = plan_foreign_replacement(&probe_for_plan(0, false), None);
        assert_eq!(port, 8443);
        assert!(matches!(opts.secret, SecretPolicy::Fresh));
    }

    fn probe_foreign_body() -> String {
        fn_body(concat!("async fn ", "probe_foreign("))
    }

    fn replace_foreign_body() -> String {
        fn_body(concat!("pub async fn ", "mtproto_replace_foreign("))
    }

    #[test]
    fn foreign_probe_reads_the_config_with_the_quiet_exec_only() {
        let body = probe_foreign_body();
        assert!(!body.is_empty(), "probe_foreign is not written");
        assert!(body.contains("exec_command_quiet("), "{body}");
        for line in body.lines().filter(|l| l.contains("telemt.toml")) {
            assert!(
                !line.contains("exec_command("),
                "the config must never go through the logging exec: {line}"
            );
        }
        // The legacy MTProxy probe also runs quietly (plan 67), so any quiet call may be the
        // one that reads the config.
        assert!(
            body.split("exec_command_quiet(")
                .skip(1)
                .any(|part| part.contains("telemt.toml")),
            "{body}"
        );
    }

    #[test]
    fn foreign_probe_and_replace_never_log_or_print() {
        for body in [
            probe_foreign_body(),
            replace_foreign_body(),
            fn_body(concat!("pub async fn ", "mtproto_probe_foreign(")),
        ] {
            assert!(!body.is_empty());
            for forbidden in [
                "emit_log",
                "log::",
                "println!",
                "eprintln!",
                "tracing::",
                "{secret",
            ] {
                assert!(!body.contains(forbidden), "{forbidden} in:\n{body}");
            }
        }
    }

    #[test]
    fn foreign_replace_refuses_a_proxy_that_is_absent_or_ours() {
        let body = replace_foreign_body();
        assert!(!body.is_empty(), "mtproto_replace_foreign is not written");
        let refusal = body.find("MTPROTO_NOT_FOREIGN").expect("refusal code");
        let install = body.find("run_telemt_install(").expect("install");
        assert!(refusal < install, "{body}");
        assert!(body.contains("probe_foreign("), "it re-probes: {body}");
        assert!(body.contains("managed_by_us"), "{body}");
    }

    #[test]
    fn foreign_replace_installs_with_the_replace_flag_and_checks_the_port_first() {
        let body = replace_foreign_body();
        let plan = body
            .find("plan_foreign_replacement(")
            .unwrap_or_else(|| panic!("no plan step:\n{body}"));
        let validate = body.find("validate_mtproto_port(").expect("port check");
        let install = body.find("run_telemt_install(").expect("install");
        assert!(plan < validate && validate < install, "{body}");
        let helper = fn_body(concat!("pub(crate) fn ", "plan_foreign_replacement("));
        assert!(helper.contains("replace_foreign: true"), "{helper}");
    }

    #[test]
    fn foreign_commands_are_registered_probe_pooled_replace_direct() {
        let commands = include_str!("../../commands/ssh_commands.rs").replace("\r\n", "\n");
        let probe = commands
            .split(concat!("pub async fn ", "mtproto_probe_foreign("))
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .unwrap_or("");
        assert!(!probe.is_empty(), "the probe command is missing");
        assert!(probe.contains("pool.acquire("), "pooled: {probe}");
        assert!(probe.contains("ssh::mtproto_probe_foreign("), "{probe}");
        let replace = commands
            .split(concat!("pub async fn ", "mtproto_replace_foreign("))
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .unwrap_or("");
        assert!(!replace.is_empty(), "the replace command is missing");
        assert!(
            replace.contains("ssh::mtproto_replace_foreign("),
            "{replace}"
        );
        assert!(replace.contains("mtproto_install_cancel"), "{replace}");
        assert_eq!(
            replace.matches(".store(false, Ordering::SeqCst)").count(),
            2,
            "the flag is cleared before and after, like the install"
        );
        let lib = include_str!("../../lib.rs");
        assert!(lib.contains("commands::ssh_commands::mtproto_probe_foreign,"));
        assert!(lib.contains("commands::ssh_commands::mtproto_replace_foreign,"));
        let reexports = include_str!("../mod.rs");
        assert!(reexports.contains("mtproto_probe_foreign,"));
        assert!(reexports.contains("mtproto_replace_foreign,"));
    }

    #[test]
    fn foreign_presence_probe_reads_nothing_and_prints_fixed_tokens() {
        let cmd = build_foreign_presence_probe("sudo ");
        assert!(cmd.contains("test -f /bin/telemt"), "{cmd}");
        assert!(cmd.contains("test -f /etc/telemt/telemt.toml"), "{cmd}");
        assert!(
            cmd.contains("test -f /etc/systemd/system/telemt.service"),
            "{cmd}"
        );
        assert!(cmd.contains(MTPROTO_MARKER_PATH), "{cmd}");
        for token in [
            "BIN_PRESENT",
            "BIN_ABSENT",
            "CONF_PRESENT",
            "CONF_ABSENT",
            "UNIT_PRESENT",
            "UNIT_ABSENT",
            "MARKER_PRESENT",
            "MARKER_ABSENT",
        ] {
            assert!(cmd.contains(token), "{token}");
        }
        assert!(
            !cmd.contains("cat "),
            "no file content is read:
{cmd}"
        );
    }

    #[test]
    fn foreign_presence_is_parsed_from_whole_lines_only() {
        assert_eq!(
            parse_foreign_presence(
                "BIN_PRESENT
MARKER_ABSENT
"
            ),
            (true, false)
        );
        assert_eq!(
            parse_foreign_presence(
                "BIN_PRESENT
MARKER_PRESENT
"
            ),
            (true, true)
        );
        assert_eq!(
            parse_foreign_presence(
                "BIN_ABSENT
MARKER_ABSENT"
            ),
            (false, false)
        );
        assert_eq!(
            parse_foreign_presence("echo BIN_PRESENT MARKER_PRESENT"),
            (false, false),
            "a token inside other text is not a result"
        );
        assert_eq!(parse_foreign_presence(""), (false, false));
    }

    #[test]
    fn foreign_presence_counts_a_config_or_a_unit_without_the_binary() {
        assert_eq!(
            parse_foreign_presence("BIN_ABSENT\nCONF_PRESENT\nUNIT_ABSENT\nMARKER_ABSENT"),
            (true, false)
        );
        assert_eq!(
            parse_foreign_presence("BIN_ABSENT\nCONF_ABSENT\nUNIT_PRESENT\nMARKER_ABSENT"),
            (true, false)
        );
        assert_eq!(
            parse_foreign_presence("BIN_ABSENT\nCONF_ABSENT\nUNIT_ABSENT\nMARKER_PRESENT"),
            (false, true)
        );
        assert_eq!(
            parse_foreign_presence("BIN_ABSENT\nCONF_ABSENT\nUNIT_ABSENT\nMARKER_ABSENT"),
            (false, false)
        );
        assert_eq!(
            parse_foreign_presence("echo CONF_PRESENT UNIT_PRESENT"),
            (false, false),
            "a token inside other text counts nothing"
        );
    }

    #[test]
    fn foreign_probe_reports_installed_when_any_of_the_three_is_present() {
        let body = probe_foreign_body();
        assert!(body.contains("installed: present"), "{body}");
    }

    // ─── MEKO leftovers in the confirmed replacement (Phase 39, D-09) ───

    #[test]
    fn meko_removal_runs_only_after_the_new_proxy_is_active() {
        let body = run_telemt_install_body().replace("\r\n", "\n");
        let committed = body
            .find("committed.store(true")
            .expect("the point of no return");
        let removal = body
            .find("build_meko_leftover_removal(")
            .unwrap_or_else(|| panic!("the removal is not wired into the install:\n{body}"));
        let fix = body.find("build_fix_apply(").expect("fix apply");
        assert!(
            committed < removal && removal < fix,
            "a busy port or a failed start must leave the foreign limiter as it was:\n{body}"
        );
        let guard = body[..removal]
            .rfind("if opts.remove_meko_leftovers")
            .unwrap_or_else(|| panic!("the removal is not behind the flag"));
        assert!(
            removal - guard < 400,
            "the flag must guard the removal directly"
        );
    }

    #[test]
    fn meko_removal_runs_in_a_root_heredoc_with_a_uuid_delimiter() {
        let body = run_telemt_install_body();
        let removal = body
            .find("build_meko_leftover_removal(")
            .expect("removal wired");
        let window = &body[removal.saturating_sub(300)..(removal + 300).min(body.len())];
        assert!(window.contains("MEKO_EOF_{}"), "{window}");
        assert!(window.contains("uuid::Uuid::new_v4()"), "{window}");
        assert!(window.contains("bash <<'"), "{window}");
    }

    #[test]
    fn meko_removal_is_called_from_nowhere_else() {
        let source = include_str!("./server_mtproto.rs").replace("\r\n", "\n");
        let production = source
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .unwrap_or("");
        assert_eq!(
            production
                .matches(concat!("build_meko_leftover_", "removal("))
                .count(),
            1,
            "only the confirmed replacement may remove MEKO's rules"
        );
    }

    #[test]
    fn foreign_probe_fills_the_meko_fields_with_a_read_only_quiet_probe() {
        let body = probe_foreign_body();
        let probe = body
            .find("build_meko_leftover_probe(")
            .unwrap_or_else(|| panic!("no MEKO probe in probe_foreign:\n{body}"));
        assert!(
            body[probe.saturating_sub(120)..probe].contains("exec_command_quiet("),
            "the probe goes through the quiet exec:
{body}"
        );
        for needed in ["parse_meko_leftovers(", "meko_rules", "meko_sysctl"] {
            assert!(body.contains(needed), "{needed}:\n{body}");
        }
        assert!(
            !body.contains("build_meko_leftover_removal("),
            "the probe never removes anything:\n{body}"
        );
    }

    // ─── a plain install never takes over someone else's proxy (Phase 39, D-09) ───

    #[test]
    fn foreign_install_is_blocked_only_for_a_binary_without_marker_and_without_consent() {
        assert!(foreign_install_blocked(true, false, false));
        assert!(!foreign_install_blocked(true, true, false), "our own proxy");
        assert!(
            !foreign_install_blocked(true, false, true),
            "the confirmed replacement"
        );
        assert!(!foreign_install_blocked(true, true, true));
        assert!(
            !foreign_install_blocked(false, false, false),
            "fresh server"
        );
        assert!(!foreign_install_blocked(false, true, false));
        assert!(!foreign_install_blocked(false, false, true));
        assert!(!foreign_install_blocked(false, true, true));
    }

    #[test]
    fn install_stops_for_a_foreign_proxy_before_anything_changes() {
        let body = run_telemt_install_body();
        let blocked = body
            .find("foreign_install_blocked(")
            .unwrap_or_else(|| panic!("no foreign guard in the install:\n{body}"));
        let connect = body.find("connect_with_app(").expect("connect");
        assert!(connect < blocked, "the guard needs the connection");
        for later in [
            "read_vpn_port(",
            "detect_arch_and_libc(",
            "stage_telemt(",
            "build_meko_leftover_removal(",
            "telemt_preflight_cleanup(",
            "install_telemt_from_stage(",
        ] {
            let at = body.find(later).expect(later);
            assert!(blocked < at, "{later} must come after the foreign guard");
        }
        let guard = &body[blocked..(blocked + 400).min(body.len())];
        assert!(guard.contains("MTPROTO_FOREIGN_PRESENT"), "{guard}");
        assert!(guard.contains("return Err("), "{guard}");
        assert!(
            body[..blocked].contains("build_foreign_presence_probe("),
            "the guard is fed by the shared presence probe"
        );
    }

    #[test]
    fn the_foreign_guard_reads_the_replace_flag_from_the_options() {
        let body = run_telemt_install_body();
        let blocked = body.find("foreign_install_blocked(").expect("guard");
        let call = &body[blocked..(blocked + 160).min(body.len())];
        assert!(call.contains("opts.replace_foreign"), "{call}");
    }

    #[test]
    fn only_the_confirmed_replacement_sets_the_replace_flag() {
        let source = include_str!("./server_mtproto.rs").replace("\r\n", "\n");
        let production = source
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .unwrap_or("");
        assert_eq!(
            production.matches("replace_foreign: true").count(),
            2,
            "plan_foreign_replacement sets it on its two branches, nothing else does"
        );
        let helper = fn_body(concat!("pub(crate) fn ", "plan_foreign_replacement("));
        assert_eq!(
            helper.matches("replace_foreign: true").count(),
            2,
            "{helper}"
        );
        let commands = include_str!("../../commands/ssh_commands.rs");
        assert!(!commands.contains("replace_foreign: true"));
    }

    #[test]
    fn the_foreign_guard_code_is_a_bare_error_code_the_ui_knows() {
        let presenter = include_str!("../../../../src/shared/utils/presentError.ts");
        for code in ["MTPROTO_FOREIGN_PRESENT", "MTPROTO_NOT_FOREIGN"] {
            assert!(presenter.contains(&format!("\"{code}\"")), "{code}");
        }
    }
}
