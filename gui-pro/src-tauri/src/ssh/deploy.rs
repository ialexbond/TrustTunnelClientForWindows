use super::sanitize::*;
use super::*;

// CONF-M-05 (T-04-06 supply-chain) — install.sh is pinned to a specific release
// TAG and integrity-checked against a SHA-256 that is PINNED HERE IN THE REPO.
//
// Why an in-repo constant and not a remotely-served checksum: a checksum fetched
// from the same channel as the script (e.g. a sibling `install.sh.sha256` on the
// same CDN/repo) adds nothing — an attacker who can tamper with one can tamper
// with the other. Pinning the hash in our own source means a compromised upstream
// script no longer matches and the install aborts.
//
// HOW TO BUMP: when raising TRUSTTUNNEL_INSTALL_SH_TAG to a newer release, fetch
//   curl -fsSL https://raw.githubusercontent.com/TrustTunnel/TrustTunnel/<tag>/scripts/install.sh | sha256sum
// and update TRUSTTUNNEL_INSTALL_SH_SHA256 to the new value IN THE SAME COMMIT, together with
// the version and the archive digests in `endpoint_release.rs`.
// The tag and the hash must always move together — `test_install_pin_is_the_verified_tag_hash_pair`
// enforces that rule rather than leaving it to this comment.
//
// The tag does NOT choose the program: the script of a tag may still name the release before it
// (the one of v1.3.1 names 1.1.0). `build_install_command` therefore asks for the version itself.
//
// SRV-01 (2026-09-04): raised v1.0.33 → v1.1.0. Not a feature bump — a fix for two defects that
// were live on every server we installed: v1.0.33's `is_global_ipv6` applied the multicast
// scope-nibble test to unicast addresses, so an endpoint with
// `allow_private_network_connections = false` (which we hard-code, see :28 / :128) REFUSED
// tunnelled traffic to whole global IPv6 blocks while we advertised `has_ipv6 = true`; and every
// idle non-DNS UDP flow leaked a socket toward the fd ceiling. No breaking changes, no migration,
// and no config key we write changed — install.sh itself differs by one line. Full delta:
// `.planning/research/trusttunnel-server-v1.1.0/`.
//
// Phase 43 (2026-12-24): raised v1.1.0 → v1.3.1, the latest stable release. Every setting we
// write is still read; the archive carries no separate `setup_wizard` any more.
const TRUSTTUNNEL_INSTALL_SH_TAG: &str = "v1.3.1";
const TRUSTTUNNEL_INSTALL_SH_SHA256: &str =
    "3e47d6582335414a641b7aa6df2e7d7f9916d9f8cbef6a93b971e378837e4c47";

// 06-uat install-wizard slimming: the ICMP / IPv6 / Allow-private toggles were removed
// from the wizard UI (ICMP+IPv6 HIDDEN with the feature kept ON; Allow-private REMOVED).
// Their values are no longer user-driven — the safe defaults are hard-coded here so the
// generated vpn.toml is unchanged (icmp_enable = true, ipv6_available = true,
// allow_private_network_connections = false). A future need to expose them again would
// re-add the EndpointSettings fields + the wizard rows.
const ICMP_ENABLE_DEFAULT: bool = true;
const IPV6_AVAILABLE_DEFAULT: bool = true;
const ALLOW_PRIVATE_NETWORK_DEFAULT: bool = false;

// ─── Backend single-flight guard for deploy_server (06-uat cancel→reinstall race) ───
//
// Two concurrent deploy_server runs on the same server корёжат /opt/trusttunnel — run
// A's `configure` (cd /opt/trusttunnel, systemctl enable) interleaves with run B's
// `install` that re-creates the dir (the exact log the user reported). The frontend is
// single-flight, but a CANCELLED run's local future used to keep executing on the
// server. This static makes a second deploy_server STRUCTURALLY refuse to start until
// the first has fully unwound; the cancellable exec (exec_command_cancellable) releases
// it fast on cancel so a legitimate re-install is never locked out for long.
static DEPLOY_IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// RAII release for `DEPLOY_IN_FLIGHT`: clears the flag on EVERY deploy_server exit path
/// (Ok, any `?` early-return, cancellation, or a panic unwind) so a failed/cancelled run
/// can never leave the guard stuck "busy".
struct DeployInFlightGuard;
impl Drop for DeployInFlightGuard {
    fn drop(&mut self) {
        DEPLOY_IN_FLIGHT.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Wait (bounded) until no `deploy_server` is in flight. `uninstall_server` (the cancel
/// rollback) calls this BEFORE its destructive `rm -rf /opt/trusttunnel` so the removal
/// can never race a still-running `configure` stage — the precise 06-uat signature
/// (configs written, then `cd /opt/trusttunnel` fails because uninstall removed the dir
/// mid-configure). `cancel_deploy` is fired first by the frontend; the cancellable execs
/// (`exec_command_cancellable`) abort within ~250 ms, so for those this only confirms it.
/// The web-server step is different: it is one bounded exec that a cancel does not
/// interrupt (apt may run for minutes, and killing it would leave dpkg half-configured),
/// so this wait does not cover it. `uninstall_server` waits for that step through the
/// per-server site lock the step holds, bounded to 5 minutes, and stops before touching
/// the server when the lock is still held. Best-effort: returns after `max_ms` even if a
/// run is somehow still active (the PID-group kill is the backstop).
pub(crate) async fn await_deploy_idle(max_ms: u64) {
    let mut waited = 0u64;
    while DEPLOY_IN_FLIGHT.load(std::sync::atomic::Ordering::SeqCst) && waited < max_ms {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        waited += 100;
    }
}

// SITE CAMOUFLAGE — CANONICAL RECORD (Phase 39). The other places that mention this feature
// (deploy.rs validate_endpoint_settings / build_intended_vpn_toml / deploy_configure, sanitize.rs,
// ssh/mod.rs) point here instead of restating it, so it can only be wrong in one place.
//
// History: the first camouflage attempt (AUTO local decoy and MANUAL host:port reverse proxy) was
// dropped in June 2026 (d5af1a285) because it returned an empty response against the endpoint
// pinned then, v1.0.33. The cause was `TcpForwarder::new` refusing loopback under the
// private-network flag we hard-code; upstream e93c90fa37 fixed it in v1.1.0.
//
// Mechanism today (D-13): nginx serves the site bound to a loopback port only (the first free one
// of 8080-8099, usually 8080), and vpn.toml carries
//   [reverse_proxy]
//   server_address = "127.0.0.1:<that port>"
//   path_mask = "/"
// Only server_camouflage.rs writes or removes that table, through the toml_edit helpers below
// (`set_reverse_proxy_section`, `remove_reverse_proxy_section`) with whitelisted values. Every
// other vpn.toml writer keeps the table (D-19): the configure script here re-appends it after
// `[icmp]` (`extract_reverse_proxy_block` / `build_reverse_proxy_reappend`), the divergence
// compare ignores it (`strip_reverse_proxy_section`, D-18), the loglevel cleanup in
// server_journal.rs leaves it alone, and server_update.rs changes the two lines of the HTTP/2
// windows and nothing else. A table the app did not write (a hand-made site) is kept the same way
// and shown as set up manually.
// The base content from `build_intended_vpn_toml` itself never contains the table. The live gate
// for this mechanism passed on 2026-10-27.
//
// Install (CAM-02, D-14, D-25): the wizard's site option arrives as `EndpointSettings.camouflage_enabled`.
// `deploy_server` runs the same enable pipeline as the panel (`camouflage_enable_inner`) as its own
// `site` step after the service start and the hardening and before the export, only for a Let's
// Encrypt install with a domain (`camouflage_should_run`). The step never fails the install: a
// problem ends as a `warn` carrying the error code, and the pipeline undoes its own changes.

/// Validate all user-supplied fields in EndpointSettings before building shell commands.
fn validate_endpoint_settings(settings: &EndpointSettings) -> Result<(), String> {
    validate_vpn_username(&settings.vpn_username)?;
    validate_vpn_password(&settings.vpn_password)?;
    validate_domain(&settings.domain)?;
    validate_email(&settings.email)?;
    validate_listen_address(&settings.listen_address)?;
    if !settings.cert_chain_path.is_empty() {
        validate_server_path(&settings.cert_chain_path)?;
    }
    if !settings.cert_key_path.is_empty() {
        validate_server_path(&settings.cert_key_path)?;
    }
    // D-10 (06-09): the 407/405 chooser is always enum-constrained (reuse the EXISTING
    // validate_auth_status_code — no duplicate validator, review C3).
    validate_auth_status_code(settings.auth_failure_status_code)?;
    // CAM-01: the optional non-CONNECT code goes through the same whitelist (SAFETY-01).
    if let Some(code) = settings.non_connect_auth_failure_status_code {
        // The shared validator names `auth_failure_status_code`; report this field by its own key.
        validate_auth_status_code(code).map_err(|_| {
            format!(
                "non_connect_auth_failure_status_code must be 403, 404, 405 or 407 (got {code})"
            )
        })?;
    }
    // 06-uat install-wizard slimming: the Metrics + SOCKS5 settings (and their
    // validate_metrics_address / validate_socks5_address calls) were removed with those
    // wizard options. The install wizard has no reverse-proxy / camouflage setting: the site
    // is set up later from the server screen, and its only validated entry point is
    // `set_reverse_proxy_section` (127.0.0.1 target, validate_url_path for the path_mask) — see
    // the SITE CAMOUFLAGE record at the top of this file. validate_auth_status_code stays — it
    // is the auth-failure code chooser, and since SRV-01 its set is 403|404|405|407, matching
    // upstream.
    Ok(())
}

/// How much a server takes on one HTTP/2 connection, and on one stream of it, before it has passed
/// anything on. An upload gets about one window per round trip: 128 KB held it at 10 Mbit/s through
/// a server 72 ms away, 256 KB gives 19. With 512 KB it would be 37, but on a line that sends
/// 5 Mbit/s a small request beside the upload then waits 1.3 s instead of 0.6. The two belong
/// together: uploads that nobody takes use up the window of the connection and hold all others, and
/// as before it takes 64 of them.
const HTTP2_WINDOWS: [&str; 2] = [
    "initial_connection_window_size = 16777216",
    "initial_stream_window_size = 262144",
];
/// What the app wrote before 3.3.1, and what the server takes without a setting.
const OLD_HTTP2_WINDOWS: [&str; 2] = [
    "initial_connection_window_size = 8388608",
    "initial_stream_window_size = 131072",
];

/// `vpn.toml` with the windows of today when both old lines are there. Numbers that somebody has
/// set by hand stay.
fn raise_http2_windows(text: &str) -> String {
    if !OLD_HTTP2_WINDOWS
        .iter()
        .all(|old| text.lines().any(|line| line == *old))
    {
        return text.to_string();
    }
    text.lines()
        .map(|line| {
            OLD_HTTP2_WINDOWS
                .iter()
                .position(|old| *old == line)
                .map_or(line, |i| HTTP2_WINDOWS[i])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Build the intended vpn.toml BASE content (without the server-side autodetected
/// `[icmp]` section, which is appended at deploy time). Pure fn so the divergence
/// detector and the writer agree on the same content (finding C).
///
/// D-09 (06-08): `ping_enable` and `speedtest_enable` are NO LONGER written. Both
/// were inert/dishonest (research §0/§2/§3) and are schema-Optional/default-false
/// per CONFIGURATION.md at the pinned tag — read at v1.0.33 and still true at the
/// v1.1.0 pin (SRV-01 changed no key we write) — so omitting them is valid, and re-adding an inert
/// line would re-introduce the dishonesty D-09 removes. The user-facing "ping"
/// control is now the `icmp_enable` gate on the `[icmp]` section (see
/// build_configure_commands). This is the FIRST round-2 schema break, so a re-deploy
/// against a pre-round-2 server (whose vpn.toml still carries those two lines) is
/// kept divergence-honest by `strip_legacy_feature_keys` (review C2).
pub(crate) fn build_intended_vpn_toml(settings: &EndpointSettings) -> String {
    // D-10 (06-09) / CAM-01: `auth_failure_status_code` (top-level) is the CONNECT answer and
    // stays 407 for new installs so the core still reports a wrong VPN password. The wizard's
    // camouflage choice goes to `non_connect_auth_failure_status_code` (requests that are not
    // VPN CONNECTs), written only when present. Both are enum-constrained by
    // validate_auth_status_code (no free-text reaches here).
    //
    // 06-uat install-wizard slimming:
    // - `ipv6_available` is hard-coded from IPV6_AVAILABLE_DEFAULT (= true) — the IPv6
    //   toggle was hidden, the feature stays ON, so the written value is unchanged.
    // - `allow_private_network_connections` is hard-coded from ALLOW_PRIVATE_NETWORK_DEFAULT
    //   (= false, safe) — the Allow-private toggle was removed; this matches the original
    //   pre-06-09 hard-coded `= false` line, so LAN exposure is no longer opt-in.
    // - The Metrics (`[metrics]`) and SOCKS5 (`[forward_protocol.socks5]`) sections were
    //   removed with those wizard settings; egress is always the default direct mode.
    let non_connect_line = match settings.non_connect_auth_failure_status_code {
        Some(code) => format!("\nnon_connect_auth_failure_status_code = {code}"),
        None => String::new(),
    };
    let toml = format!(
        r#"listen_address = "{}"
ipv6_available = {}
allow_private_network_connections = {}
auth_failure_status_code = {}{}
tls_handshake_timeout_secs = 10
client_listener_timeout_secs = 600
connection_establishment_timeout_secs = 30
tcp_connections_timeout_secs = 604800
udp_connections_timeout_secs = 300
credentials_file = "credentials.toml"
rules_file = "rules.toml"

[listen_protocols]

[listen_protocols.http1]
upload_buffer_size = 32768

[listen_protocols.http2]
{}
{}
max_concurrent_streams = 1000
max_frame_size = 16384
header_table_size = 65536

[listen_protocols.quic]
recv_udp_payload_size = 1350
send_udp_payload_size = 1350
initial_max_data = 104857600
initial_max_stream_data_bidi_local = 1048576
initial_max_stream_data_bidi_remote = 1048576
initial_max_stream_data_uni = 1048576
initial_max_streams_bidi = 4096
initial_max_streams_uni = 4096
max_connection_window = 25165824
max_stream_window = 16777216
disable_active_migration = true
enable_early_data = true
message_queue_capacity = 4096

[forward_protocol]
direct = {{}}"#,
        settings.listen_address,
        IPV6_AVAILABLE_DEFAULT,
        ALLOW_PRIVATE_NETWORK_DEFAULT,
        settings.auth_failure_status_code,
        non_connect_line,
        HTTP2_WINDOWS[0],
        HTTP2_WINDOWS[1],
    );
    // 06-uat install-wizard slimming: egress is always the default direct mode now (the
    // SOCKS5 alternative was removed with its wizard setting), so the `[forward_protocol]`
    // / `direct = {}` table is written unconditionally as part of the base TOML above. The
    // `[metrics]` section was likewise removed with the Metrics wizard setting.
    //
    // SITE CAMOUFLAGE: this base content never contains a `[reverse_proxy]` section. The table
    // is added by server_camouflage.rs, and a configure run re-appends the one the server
    // already has — see the SITE CAMOUFLAGE record at the top of this file.
    toml
}

/// Runs after every renewal of a certificate, whoever asked for it (certbot's own folder).
pub(crate) const RENEWAL_HOOK_PATH: &str =
    "/etc/letsencrypt/renewal-hooks/deploy/trusttunnel-reload.sh";

/// The app's own renewal job; cron runs it every night (`/etc/cron.d/trusttunnel-cert-renew`).
pub(crate) const RENEWAL_HELPER_PATH: &str = "/usr/local/sbin/trusttunnel-cert-renew.sh";

/// What cron does not tell its jobs. It hands them `/usr/bin:/bin` alone, where there is neither
/// `ufw` nor a certbot from pip or snap: the job did nothing and the certificate ran out.
pub(crate) const RENEWAL_PATH: &str =
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/snap/bin";

/// The systemd timers of certbot, by where it came from: Debian's package, Fedora's, the snap.
pub(crate) const CERTBOT_TIMERS: &str =
    "certbot.timer certbot-renew.timer snap.certbot.renew.timer";

/// The comment of the rule that opens port 80 for the time of a renewal.
pub(crate) const RENEWAL_RULE_TAG: &str = "trusttunnel-cert-renewal";

/// Shell text: `ufw allow` for a TCP port with a comment, unless a rule without that comment settles
/// the port for everybody over IPv4 already. `OPENED` then holds the rule in the words that
/// `ufw delete allow` takes, and nothing when the port was left alone.
///
/// A rule for one address, for the way out or for IPv6 alone settles nothing. A port that the
/// administrator refused on purpose stays refused: `ufw allow` would take the place of that rule.
/// In the same way the short form, which covers both families, would write over the administrator's
/// rule for IPv6 alone and delete it afterwards, so beside such a rule only IPv4 is opened.
/// [`crate::ssh::server::rule_to_open_port_80`] reads the same lines for the panel.
pub(crate) fn open_in_ufw(port: &str, comment: &str) -> String {
    format!(
        r#"OPENED=
S=$(LANGUAGE=C ufw status 2>/dev/null) || S=
if printf '%s\n' "$S" | head -n 1 | grep -qw active &&
  ! printf '%s\n' "$S" | grep -E "^{port}/?(tcp)?[[:space:]]+(ALLOW|LIMIT|DENY|REJECT)[[:space:]]+Anywhere" | grep -qvF "{comment}"; then
  OPENED={port}/tcp
  if printf '%s\n' "$S" | grep "^{port}/tcp (v6)" | grep -qvF "{comment}"; then
    OPENED="proto tcp from 0.0.0.0/0 to any port {port}"
  fi
  ufw allow $OPENED comment "{comment}" >/dev/null 2>&1 || true
fi
"#
    )
}

/// The job itself: opens port 80 where ufw keeps it closed, renews, closes it again. A rule with its
/// own comment is one that a run which was cut off left open.
fn renewal_helper() -> String {
    format!(
        r#"#!/bin/bash
# Auto-generated by TrustTunnel deploy. Re-runs idempotent.
set -e
export PATH={RENEWAL_PATH}
{open}# All certificates of this server are renewed here, each with its own settings: a hook named on
# this line would replace the saved one of every certificate. The VPN server reads the new one
# through certbot's own folder, {RENEWAL_HOOK_PATH}.
certbot renew --quiet || true
if [ -n "$OPENED" ]; then
  ufw --force delete allow $OPENED >/dev/null 2>&1 || true
fi
"#,
        open = open_in_ufw("80", RENEWAL_RULE_TAG),
    )
}

/// Shell text that writes the job.
fn build_renewal_helper(sudo: &str) -> String {
    use base64::Engine;
    let helper = base64::engine::general_purpose::STANDARD.encode(renewal_helper());
    format!(
        r#"printf '%s' '{helper}' | base64 -d | {sudo}tee {RENEWAL_HELPER_PATH} >/dev/null
{sudo}chmod 755 {RENEWAL_HELPER_PATH}
"#
    )
}

/// The same for a server set up by an older app: only where the job is.
pub(crate) fn build_renewal_helper_refresh(sudo: &str) -> String {
    let helper = build_renewal_helper(sudo);
    format!("if {sudo}test -f {RENEWAL_HELPER_PATH}; then\n{helper}fi\n")
}

/// Shell text that makes a renewed certificate reach the running endpoint.
///
/// The endpoint reads its certificate only at the start and on a reload (SIGHUP, which keeps the
/// open VPN sessions). `certbot renew` runs from two places: the app's own job and the timer of the
/// system's certbot package. Files in this folder run after every renewal, whoever asked for it,
/// and change nothing in the settings of a certificate. `hosts.toml` points at the `live/` link, so
/// nothing has to be copied. A failure here never stops the caller (`set -e` in the wizard).
pub(crate) fn build_renewal_hook(sudo: &str) -> String {
    use base64::Engine;
    let hook = base64::engine::general_purpose::STANDARD.encode(
        "#!/bin/sh\n# Written by TrustTunnel Client Pro: the server reads a renewed certificate.\nsystemctl reload trusttunnel 2>/dev/null || true\n",
    );
    format!(
        r#"{sudo}mkdir -p "$(dirname {RENEWAL_HOOK_PATH})" || true
printf '%s' '{hook}' | base64 -d | {sudo}tee {RENEWAL_HOOK_PATH} >/dev/null || true
{sudo}chmod 755 {RENEWAL_HOOK_PATH} || true
"#
    )
}

/// Both for a server set up by an older app, as a root script: the reload only where the endpoint
/// serves a certificate that certbot renews.
pub(crate) fn renewal_repair() -> String {
    let hook = build_renewal_hook("");
    let helper = build_renewal_helper_refresh("");
    format!(
        "if grep -q letsencrypt/live/ {ENDPOINT_DIR}/hosts.toml 2>/dev/null; then\n{hook}fi\n{helper}"
    )
}

/// The windows of today for a server set up by an older app, as a root script. They count from the
/// next start of the service. `|` separates the parts for sed, because the test harness takes a
/// `/^initial` for a path.
pub(crate) fn speed_refresh() -> String {
    let [old_connection, old_stream] = OLD_HTTP2_WINDOWS;
    let [connection, stream] = HTTP2_WINDOWS;
    format!(
        r#"F={ENDPOINT_DIR}/vpn.toml
if grep -qx '{old_connection}' "$F" 2>/dev/null && grep -qx '{old_stream}' "$F"; then
  sed -i -e 's|^{old_connection}$|{connection}|' -e 's|^{old_stream}$|{stream}|' "$F"
fi
"#
    )
}

/// The names of a relay (Phase 42) that the server's `hosts.toml` carries after its own one, for
/// a configure run that writes the file anew. Each entry goes back only while its certificate is
/// there: the endpoint ends itself on a missing one.
pub(crate) fn build_relay_hosts_reappend(sudo: &str, existing: &str, intended: &str) -> String {
    use crate::ssh::server::server_relay::{add_relay_host, relay_domains};
    use base64::Engine;
    let mut text = String::new();
    for domain in relay_domains(existing) {
        let Some(entry) = add_relay_host(intended, &domain)
            .ok()
            .and_then(|with| with.strip_prefix(intended).map(str::to_string))
        else {
            continue;
        };
        let entry = base64::engine::general_purpose::STANDARD.encode(entry);
        text.push_str(&format!(
            r#"if {sudo}test -s /etc/letsencrypt/live/{domain}/fullchain.pem && {sudo}test -s /etc/letsencrypt/live/{domain}/privkey.pem; then
  printf '%s' '{entry}' | base64 -d | {sudo}tee -a {ENDPOINT_DIR}/hosts.toml > /dev/null
fi
"#
        ));
    }
    text
}

/// `hosts.toml` without the names of a relay: a relay is not a difference in the settings, so it
/// must not stop a normal reinstall.
pub(crate) fn hosts_without_relay(existing: &str) -> String {
    use crate::ssh::server::server_relay::{relay_domains, remove_relay_host};
    relay_domains(existing)
        .iter()
        .fold(existing.to_string(), |text, domain| {
            remove_relay_host(&text, domain).unwrap_or(text)
        })
}

/// Build the intended hosts.toml content. Pure fn for the same divergence-compare
/// reason as `build_intended_vpn_toml`.
///
/// CONF-C-01 (new-installs-only, D-11): for the Let's Encrypt path, point cert
/// paths directly at certbot's managed `live/` symlink. certbot rotates the
/// symlink target on renewal, so TrustTunnel serves the fresh cert after a
/// graceful reload (SIGHUP) with NO local `cp` step. Self-signed / provided-cert
/// keep the local `certs/` copy paths.
pub(crate) fn build_intended_hosts_toml(settings: &EndpointSettings) -> String {
    let hostname = if !settings.domain.is_empty() {
        settings.domain.clone()
    } else {
        "trusttunnel.local".to_string()
    };
    let (cert_chain_path, private_key_path) = if settings.cert_type == "letsencrypt" {
        (
            format!("/etc/letsencrypt/live/{hostname}/fullchain.pem"),
            format!("/etc/letsencrypt/live/{hostname}/privkey.pem"),
        )
    } else {
        ("certs/cert.pem".to_string(), "certs/key.pem".to_string())
    };
    format!(
        r#"[[main_hosts]]
hostname = "{hostname}"
cert_chain_path = "{cert_chain_path}"
private_key_path = "{private_key_path}""#
    )
}

/// Strip the server-side-appended `[icmp]` section from a vpn.toml so a divergence
/// compare against the wizard's INTENDED base content does not false-positive on
/// the autodetected `interface_name` (which the writer appends at deploy time and
/// the intended-content helper deliberately omits). Only that table goes: what an administrator
/// added behind it is a difference, and the user is asked before the file is written anew.
pub(crate) fn strip_icmp_section(vpn_toml: &str) -> String {
    let mut inside = false;
    vpn_toml
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            if line.starts_with('[') {
                inside = line.starts_with("[icmp]");
            }
            !inside
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_string()
}

/// Strip the legacy `ping_enable`/`speedtest_enable` assignment lines from an
/// EXISTING server vpn.toml before a divergence compare (C-05 / review C2, D-09).
///
/// 06-08 is the FIRST round-2 schema break: `build_intended_vpn_toml` no longer
/// emits those two keys. A pre-round-2 server still has them on disk, so an EXACT
/// trimmed compare in `deploy_configure` would false-positive a divergence and
/// dead-end a NORMAL reinstall on `SSH_CONFIG_DIVERGES`. We normalize the inert
/// legacy keys OUT of the existing side so they no longer count as divergence.
/// Applied to a COPY used only for the compare — never written back to the server,
/// so a malicious server file can at worst suppress a (correct) divergence=false on
/// these two inert keys (the intended behavior). Simple line-prefix match → no
/// regex backtracking. vpn.toml side only (the two keys never appear in hosts.toml).
pub(crate) fn strip_legacy_feature_keys(vpn_toml: &str) -> String {
    vpn_toml
        .lines()
        .filter(|line| {
            let t = line.trim_start();
            !t.starts_with("ping_enable") && !t.starts_with("speedtest_enable")
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_string()
}

// ─────────────────────────────────────────────────────────────────────────────
// `[reverse_proxy]` table helpers (39-04, D-13, D-18, D-19)
// ─────────────────────────────────────────────────────────────────────────────
//
// The site-camouflage feature lives in ONE vpn.toml table. Every app writer of vpn.toml must
// keep it, and the one place that writes it goes through toml_edit with whitelisted values
// (SAFETY-01), never through string concatenation. See the SITE CAMOUFLAGE record at the top
// of this file.

/// Name of the vpn.toml table that points the endpoint at a local site.
pub(crate) const REVERSE_PROXY_TABLE: &str = "reverse_proxy";

fn parse_vpn_toml(vpn_toml: &str) -> Result<toml_edit::DocumentMut, String> {
    // The parser's own message quotes the offending source line; keep the text generic so a
    // server file's content cannot reach an error string (D-29).
    vpn_toml
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| "vpn.toml is not valid TOML".to_string())
}

/// The `[reverse_proxy]` table of a parsed document as a standalone, header-style table.
/// A hand-made `reverse_proxy = { .. }` inline table or dotted keys are accepted too.
fn reverse_proxy_table_of(doc: &toml_edit::DocumentMut) -> Option<toml_edit::Table> {
    let mut table = match doc.get(REVERSE_PROXY_TABLE)? {
        toml_edit::Item::Table(t) => t.clone(),
        toml_edit::Item::Value(toml_edit::Value::InlineTable(t)) => {
            let mut converted = t.clone().into_table();
            converted.fmt();
            converted
        }
        _ => return None,
    };
    table.set_dotted(false);
    table.set_implicit(false);
    Some(table)
}

/// Highest table position in a parsed document (toml_edit prints tables ordered by it).
fn max_table_position(table: &toml_edit::Table) -> usize {
    let mut max = table.position().unwrap_or(0);
    for (_, item) in table.iter() {
        match item {
            toml_edit::Item::Table(t) => max = max.max(max_table_position(t)),
            toml_edit::Item::ArrayOfTables(a) => {
                for t in a.iter() {
                    max = max.max(max_table_position(t));
                }
            }
            _ => {}
        }
    }
    max
}

/// Give a table (and its sub-tables) positions after everything already in the document, so
/// it prints last, after `[icmp]`, whatever positions it carried in the file it came from.
fn assign_positions(table: &mut toml_edit::Table, next: &mut usize) {
    table.set_position(*next);
    *next += 1;
    for (_, item) in table.iter_mut() {
        if let toml_edit::Item::Table(t) = item {
            assign_positions(t, next);
        }
    }
}

/// Insert `table` as the last table of `doc`, separated from what precedes it by a blank line.
fn insert_reverse_proxy_last(doc: &mut toml_edit::DocumentMut, mut table: toml_edit::Table) {
    let prefix = table
        .decor()
        .prefix()
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .to_string();
    if !prefix.starts_with('\n') {
        table.decor_mut().set_prefix(format!("\n{prefix}"));
    }
    let mut next = max_table_position(doc.as_table()) + 1;
    assign_positions(&mut table, &mut next);
    doc.insert(REVERSE_PROXY_TABLE, toml_edit::Item::Table(table));
}

/// The `[reverse_proxy]` table of an existing server vpn.toml as a standalone TOML block, or
/// `None` when the file has none or does not parse. Used to carry a site the user (or the app)
/// set up across a rewrite of vpn.toml (D-19).
pub(crate) fn extract_reverse_proxy_block(vpn_toml: &str) -> Option<String> {
    let doc = parse_vpn_toml(vpn_toml).ok()?;
    let table = reverse_proxy_table_of(&doc)?;
    let mut out = toml_edit::DocumentMut::new();
    out.insert(REVERSE_PROXY_TABLE, toml_edit::Item::Table(table));
    Some(out.to_string())
}

/// `vpn_toml` without its `[reverse_proxy]` table. A file that does not parse comes back
/// unchanged: this feeds the divergence compare only, and an unparsable file diverges anyway.
pub(crate) fn strip_reverse_proxy_section(vpn_toml: &str) -> String {
    remove_reverse_proxy_section(vpn_toml).unwrap_or_else(|_| vpn_toml.to_string())
}

/// The loopback port of `[reverse_proxy] server_address` when it has the only shape the app
/// writes (`127.0.0.1:<port>`, `validate_reverse_proxy_target`). The site camouflage reads the
/// port of its page server here, where the endpoint itself reads it, so the page and the endpoint
/// never disagree; any other shape is `None`.
pub(crate) fn reverse_proxy_loopback_port(vpn_toml: &str) -> Option<u16> {
    let doc = parse_vpn_toml(vpn_toml).ok()?;
    let table = reverse_proxy_table_of(&doc)?;
    let address = table.get("server_address")?.as_str()?;
    validate_reverse_proxy_target(address).ok()?;
    address.strip_prefix("127.0.0.1:")?.parse().ok()
}

/// Does this vpn.toml have a `reverse_proxy` table, in any TOML spelling (a header with or
/// without spaces, an inline table, dotted keys)? The status probe and the vpn.toml writers
/// decide with this one parser, so a site the app would rewrite or delete is never read as
/// "off". A file that is not valid TOML falls back to a line test and counts as present when
/// any line looks like the table, which is the cautious answer (D-18).
pub(crate) fn has_reverse_proxy_table(vpn_toml: &str) -> bool {
    match parse_vpn_toml(vpn_toml) {
        Ok(doc) => doc.contains_key(REVERSE_PROXY_TABLE),
        Err(_) => vpn_toml.lines().any(looks_like_reverse_proxy_line),
    }
}

/// A trimmed line that opens the table (`[reverse_proxy]`, `[ reverse_proxy.x ]`) or sets a
/// `reverse_proxy` key (`reverse_proxy = ..`, `reverse_proxy.key = ..`). Quotes and spaces
/// around the name are ignored.
fn looks_like_reverse_proxy_line(line: &str) -> bool {
    let line = line.trim();
    let squeeze = |text: &str| -> String {
        text.chars()
            .filter(|c| !c.is_whitespace() && *c != '"' && *c != '\'')
            .collect()
    };
    let is_table_name = |name: &str, terminators: &[char]| {
        name.strip_prefix(REVERSE_PROXY_TABLE)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(terminators))
    };
    if let Some(header) = line.strip_prefix('[') {
        let name = squeeze(header.trim_start_matches('['));
        return is_table_name(&name, &[']', '.']);
    }
    if line.starts_with('#') {
        return false;
    }
    match line.split_once('=') {
        Some((key, _)) => is_table_name(&squeeze(key), &['.']),
        None => false,
    }
}

/// The status code the endpoint answers an unauthenticated CONNECT with: the top-level
/// `auth_failure_status_code` of vpn.toml when it is one of the allowed codes (403, 404, 405,
/// 407), otherwise 407, the endpoint's default. A missing key, a value of another type or
/// range, and a file that does not parse all give 407. `non_connect_auth_failure_status_code`
/// is another key and never read here.
pub(crate) fn connect_auth_failure_code(vpn_toml: &str) -> u16 {
    let Ok(doc) = parse_vpn_toml(vpn_toml) else {
        return 407;
    };
    doc.get("auth_failure_status_code")
        .and_then(toml_edit::Item::as_integer)
        .and_then(|code| u16::try_from(code).ok())
        .filter(|code| validate_auth_status_code(*code).is_ok())
        .unwrap_or(407)
}

/// Remove the `[reverse_proxy]` table (switching the site off). The rest of the file keeps its
/// bytes, comments and order. Fails only when the file is not valid TOML.
pub(crate) fn remove_reverse_proxy_section(vpn_toml: &str) -> Result<String, String> {
    let mut doc = parse_vpn_toml(vpn_toml)?;
    if doc.remove(REVERSE_PROXY_TABLE).is_none() {
        return Ok(vpn_toml.to_string());
    }
    Ok(doc.to_string())
}

/// Whitelist for the only reverse-proxy target the app writes: the loopback address with an
/// unprivileged port in canonical decimal form (T-39-17).
fn validate_reverse_proxy_target(server_address: &str) -> Result<(), String> {
    let port = server_address
        .strip_prefix("127.0.0.1:")
        .ok_or_else(|| "server_address must be 127.0.0.1:<port>".to_string())?;
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err("server_address port must be digits only".into());
    }
    let number: u16 = port
        .parse()
        .map_err(|_| "server_address port is out of range".to_string())?;
    if number < 1024 || number.to_string() != port {
        return Err("server_address port must be 1024-65535 without leading zeros".into());
    }
    Ok(())
}

/// Write `[reverse_proxy] server_address / path_mask` through toml_edit, as the last table
/// (after `[icmp]`). An existing table is updated in place so its other keys stay. Both values
/// are whitelisted first (D-13); nothing here ever builds TOML from strings.
// Used by the camouflage pipeline in later plans of this phase.
#[allow(dead_code)]
pub(crate) fn set_reverse_proxy_section(
    vpn_toml: &str,
    server_address: &str,
    path_mask: &str,
) -> Result<String, String> {
    validate_reverse_proxy_target(server_address)?;
    validate_url_path(path_mask)?;
    let mut doc = parse_vpn_toml(vpn_toml)?;
    if let Some(toml_edit::Item::Table(existing)) = doc.get_mut(REVERSE_PROXY_TABLE) {
        existing.insert("server_address", toml_edit::value(server_address));
        existing.insert("path_mask", toml_edit::value(path_mask));
        return Ok(doc.to_string());
    }
    let mut table = reverse_proxy_table_of(&doc).unwrap_or_default();
    table.insert("server_address", toml_edit::value(server_address));
    table.insert("path_mask", toml_edit::value(path_mask));
    doc.remove(REVERSE_PROXY_TABLE);
    insert_reverse_proxy_last(&mut doc, table);
    Ok(doc.to_string())
}

/// Put a saved `[reverse_proxy]` block (from [`extract_reverse_proxy_block`]) back into
/// `vpn_toml` as the last table, replacing a table the text already has. All keys of the block
/// are kept, including ones the app does not know.
// Used by the camouflage pipeline in later plans of this phase.
#[allow(dead_code)]
pub(crate) fn restore_reverse_proxy_block(vpn_toml: &str, block: &str) -> Result<String, String> {
    let block_doc = block
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| "saved site block is not valid TOML".to_string())?;
    let table = reverse_proxy_table_of(&block_doc)
        .ok_or_else(|| "saved block has no [reverse_proxy] table".to_string())?;
    let mut doc = parse_vpn_toml(vpn_toml)?;
    doc.remove(REVERSE_PROXY_TABLE);
    insert_reverse_proxy_last(&mut doc, table);
    Ok(doc.to_string())
}

/// Shell snippet that appends a preserved `[reverse_proxy]` block to the vpn.toml a configure
/// run just wrote (T-39-15). The block must parse as TOML and hold nothing but that one table;
/// anything else yields an empty string, so a doubtful block is dropped, never run. The heredoc
/// is quoted (no shell expansion) and its delimiter is random per call.
pub(crate) fn build_reverse_proxy_reappend(sudo: &str, dir: &str, block: &str) -> String {
    let Ok(doc) = block.parse::<toml_edit::DocumentMut>() else {
        return String::new();
    };
    if doc.len() != 1 || reverse_proxy_table_of(&doc).is_none() {
        return String::new();
    }
    let delim = format!("RP_EOF_{}", uuid::Uuid::new_v4().simple());
    format!(
        "{sudo}tee -a {dir}/vpn.toml > /dev/null << '{delim}'\n\n{}\n{delim}\n",
        block.trim_end()
    )
}

/// An existing server vpn.toml normalised for the divergence compare: the server-appended
/// `[icmp]` table, the legacy feature keys and the `[reverse_proxy]` site table (D-18: it is
/// not a settings difference) are removed, and the HTTP/2 windows of an older app count as those
/// of today: a normal reinstall writes the new ones.
pub(crate) fn normalize_vpn_toml_for_compare(existing_raw: &str) -> String {
    raise_http2_windows(&strip_reverse_proxy_section(&strip_legacy_feature_keys(
        &strip_icmp_section(existing_raw),
    )))
    .trim()
    .to_string()
}

/// Classify a FAILED configure command's captured output into a translatable
/// SSH_* code (06-14 C-06).
///
/// WHY: the install script writes a precise `SSH_CERTBOT_PORT80_BUSY:` marker to
/// stderr (deploy.rs build_configure_commands) when certbot cannot bind :80 and
/// the webroot fallback also fails. exec_command (mod.rs) MERGES stderr into the
/// returned String, so that marker is present in the captured configure output.
/// Previously deploy_configure discarded the output and returned the opaque
/// `SSH_CONFIG_CREATE_FAILED`, so the user saw a generic dead-end instead of the
/// actionable "switch to self-signed" path. This pure helper preserves the marker
/// as a dedicated code and otherwise falls back to the generic config-create code.
///
/// Pure (substring test only) — the server-controlled text is never executed,
/// re-interpolated into a shell command, or written to a file (T-06-42).
fn classify_configure_failure(output: &str) -> String {
    if output.contains("SSH_CERTBOT_PORT80_BUSY") {
        "SSH_CERTBOT_PORT80_BUSY".to_string()
    } else if output.contains("SSH_CERTBOT_MISSING") {
        "SSH_CERTBOT_MISSING".to_string()
    } else {
        "SSH_CONFIG_CREATE_FAILED".to_string()
    }
}

/// Classify a FAILED package-update command's captured output (06-14 C-14).
///
/// WHY: `deploy_update_packages` previously swallowed ANY apt/dnf failure into a
/// warn-and-continue, so a server busy with `unattended-upgrades` (a held dpkg
/// frontend lock) caused a confusing LATE failure further down the install. This
/// helper detects ONLY the held-lock case from the captured output and returns a
/// specific recoverable code; for any other (genuinely transient) update failure
/// it returns None so the existing warn-and-continue path is preserved (T-06-43).
///
/// Matches the stable apt/dpkg lock phrases (lowercased) so it is robust across
/// apt versions. Pure (substring test only) — server text never executed (T-06-42).
pub(crate) fn classify_update_failure(output: &str) -> Option<String> {
    let lower = output.to_lowercase();
    let lock_phrases = [
        "could not get lock",
        "unable to acquire",
        "dpkg frontend lock",
        "lock::timeout",
    ];
    if lock_phrases.iter().any(|p| lower.contains(p)) {
        Some("SSH_DPKG_LOCKED".to_string())
    } else {
        None
    }
}

/// Classify a FAILED install.sh run's captured output (post-UAT install-error UX).
///
/// WHY: `build_install_command` fetches the TrustTunnel package from github.com with curl.
/// On a fresh VPS with no working DNS / no outbound network the fetch fails with
/// «curl: (6) Could not resolve host: github.com» + «Failed to download …», and the wrapper
/// echoes SSH_INSTALL_SH_INTEGRITY_OR_RUN_FAILED — previously surfaced to the non-technical
/// user as the opaque raw English «Installation failed with error (code 1)». This detects
/// the DNS/download case and returns a specific, actionable code; any other failure falls
/// back to the generic (now translatable) SSH_INSTALL_FAILED|{code}. Pure substring test —
/// the server-controlled text is never executed or re-interpolated into a shell (T-06-42).
fn classify_install_failure(output: &str, code: i32) -> String {
    let lower = output.to_lowercase();
    let dns_or_download = [
        "could not resolve host",
        "failed to download",
        "curl: (6)", // couldn't resolve host
        "curl: (7)", // couldn't connect to host
        "temporary failure in name resolution",
        "name or service not known",
    ];
    if dns_or_download.iter().any(|p| lower.contains(p)) {
        "SSH_PACKAGE_DOWNLOAD_FAILED".to_string()
    } else {
        format!("SSH_INSTALL_FAILED|{code}")
    }
}

/// Detect whether an existing server config file DIVERGES from the content the
/// wizard intends to write (round-2 finding C). Returns true when the
/// trimmed existing content differs from the trimmed intended content.
///
/// D-02: vpn.toml/hosts.toml are NEVER silently overwritten — divergence is
/// DETECTED here and surfaced as `configDiverges` so the 05-03 recovery fork can
/// offer an explicit "apply my settings" action; only an explicit
/// `overwrite_config` opt-in (carried by the real `deploy_server` command) rewrites
/// them. Trimming makes the compare resilient to trailing-newline noise from
/// different writers (tee vs editors).
pub(crate) fn config_diverges(existing: &str, intended: &str) -> bool {
    existing.trim() != intended.trim()
}

// ─────────────────────────────────────────────────────────────────────────────
// COCOON MANIFEST (06-16 C-18) — authoritative install-write ↔ uninstall-remove map
// ─────────────────────────────────────────────────────────────────────────────
//
// The redesign sells the install as a painless, TRACELESS, ownership-scoped
// experience: «Начать заново» must leave the server in a genuinely clean state —
// removing EVERYTHING we wrote and NOTHING we don't own. This manifest is the SINGLE
// SOURCE OF TRUTH for every server path the install can write, each cross-referenced
// to WHO removes it on uninstall. The `cocoon_manifest_symmetry_every_owned_path_is_
// removed` unit test (server_install.rs) asserts every OWNED path below appears in
// `build_uninstall_script`, so a future install-side write that forgets a matching
// removal fails CI — the C-15/C-16 drift class cannot silently recur. This list also
// feeds the D-18 «что будет удалено (только наше)» confirmation UI (built in 06-17).
//
// OWNED — written by us, removed on uninstall:
//   /opt/trusttunnel                                   (ENDPOINT_DIR — all config +
//                                                       certs/ + binaries; written via
//                                                       tee vpn.toml/hosts.toml/
//                                                       credentials.toml/rules.toml +
//                                                       openssl/cp certs/ in
//                                                       build_configure_commands)
//        └─ removed: build_uninstall_script Step 4  `rm -rfv /opt/trusttunnel`
//   /etc/systemd/system/trusttunnel.service            (systemd unit — upstream
//                                                       install.sh)
//        └─ removed: build_uninstall_script Step 3  `rm -f .../trusttunnel.service`
//   /etc/systemd/system/trusttunnel.service.d/10-execreload.conf
//                                                      (OUR zero-downtime ExecReload
//                                                       drop-in; mkdir -p + cat in the
//                                                       letsencrypt cert block above)
//        └─ removed: build_uninstall_script Step 3  `rm -f .../10-execreload.conf`
//                    then `rmdir .../trusttunnel.service.d` (C-15, LS-P1 — the DIR goes
//                    only when empty, so an owner drop-in stays; before daemon-reload)
//   /etc/systemd/system/trusttunnel.service.d/20-trusttunnel-journal.conf
//   /etc/systemd/system/trusttunnel.service.d/40-tt-loglevel.conf
//                                                      (OUR journal rate-limit drop-in and
//                                                       OUR verbose journal `-l debug`
//                                                       drop-in, server_journal.rs; an
//                                                       install or repair removes the
//                                                       second before the unit copy)
//        └─ removed: build_uninstall_script Step 3  build_journal_defaults_removal
//                    `rm -f` of each by name, before the rmdir above
//   /usr/local/sbin/trusttunnel-cert-renew.sh          (OUR cron cert-renew helper;
//                                                       cat + chmod 755 in the
//                                                       letsencrypt cert block above)
//        └─ removed: build_uninstall_script Step 6  `rm -fv /usr/local/sbin/trusttunnel*`
//                    (C-16 — was orphaned; Step 6 only swept /usr/local/bin + /usr/bin)
//   /etc/cron.d/trusttunnel-relay-renew                (OUR cron entry for the certificate of a
//                                                       relay, only where no timer renews it;
//                                                       server_relay.rs)
//        └─ removed: build_uninstall_script Step 5 and the removal of the relay
//   /etc/cron.d/trusttunnel-cert-renew                 (OUR cron entry; cat in the
//                                                       letsencrypt cert block above)
//        └─ removed: build_uninstall_script Step 5  `rm -f /etc/cron.d/trusttunnel-cert-renew`
//   /etc/letsencrypt/renewal-hooks/deploy/trusttunnel-reload.sh
//                                                      (OUR reload after every renewal,
//                                                       build_renewal_hook; also written by
//                                                       the panel's renewal and by the relay)
//        └─ removed: build_uninstall_script Step 5
//   /etc/letsencrypt/{live,archive,renewal}/{relay domain}
//                                                      (the certificate of a relay, only when
//                                                       the app asked for it: the relay state
//                                                       in /opt/trusttunnel/relay says so)
//        └─ removed: build_uninstall_script Step 5j
//   /etc/letsencrypt/live/{host}, /etc/letsencrypt/archive/{host},
//   /etc/letsencrypt/renewal/{host}.conf               (LE cert STATE for OUR host;
//                                                       certbot certonly in the
//                                                       letsencrypt cert block above)
//        └─ removed: build_uninstall_extras Step 5b `certbot delete` + `rm -rf` of the
//                    live/archive/renewal entries for {host}, EXCEPT a lineage that
//                    existed before a fresh install (listed in
//                    /opt/trusttunnel/.tt-cert-preexisting, G-39-33: not ours, kept)
//   firewall ownership tags trusttunnel-acme (80/tcp), trusttunnel-tls (443/tcp),
//   trusttunnel-managed (iptables, ip6tables)           (ufw `comment` + iptables
//                                                       `-m comment --comment`,
//                                                       inserted in the letsencrypt
//                                                       cert block above; the ip6tables
//                                                       VPN-port rules of a dual-stack
//                                                       server, tcp and udp, from
//                                                       deploy_confirm_dual_stack and
//                                                       the panel switch)
//        └─ removed: build_uninstall_extras Step 5c/5d — ufw delete-by-comment +
//                    iptables delete-by-tag + a walk over the tagged ip6tables INPUT
//                    rules (OWNERSHIP-SCOPED; never a broad delete, never a port)
//   MTProto connection fix (Phase 39, written by the MTProto install, not by deploy; listed
//   here so the one manifest stays complete):
//   Every MTProto file below lives in /var/lib/tt-mtproto (MTPROTO_HOME), OUTSIDE the protocol
//   folder, so removing only the VPN protocol leaves a kept proxy owned by the app with its fix
//   loaded after a reboot. Older builds wrote them into /opt/trusttunnel; readers accept both
//   places, uninstall Step 3m moves them out before Step 4 when the proxy stays, and every
//   MTProto teardown removes both places.
//   /etc/systemd/system/tt-mtproto-fix.service         (boot unit that restores the table)
//   /var/lib/tt-mtproto/mtproto-fix.nft                (the rules file the unit loads)
//   nftables table `inet tt_mtproto_fix`               (the SYN limiter, one app-owned table)
//   /var/lib/tt-mtproto/.tt-installed-mtproto          (ownership marker; the 3.2.0 place was
//                                                       /opt/trusttunnel/.tt-installed-mtproto)
//   /var/lib/tt-mtproto/.tt-mtproto-state              (non-secret state: proxy version, fix)
//   /var/lib/tt-mtproto/.mtproto-backup/               (0700 copy of the old proxy, held only while
//                                                       an upgrade runs; contains the proxy secret)
//   /var/lib/tt-mtproto/.mtproto-backup.aside/         (a copy the app will not restore, kept for a
//                                                       manual way back; holds the old secret;
//                                                       removed by build_telemt_teardown)
//        └─ removed: build_telemt_teardown (the MTProto fold, Step 5g, and the standalone
//                    MTProto uninstall) — `systemctl disable --now tt-mtproto-fix.service`,
//                    `nft delete table inet tt_mtproto_fix`, then the files in both places and
//                    the whole home; the same fragment removes the upgrade backup folder. No
//                    sysctl file is ever written.
//   apt package `nftables` under /var/lib/tt-mtproto/.tt-installed-nftables
//                                                      (installed only when `nft` was missing;
//                                                       the marker is the ownership proof)
//        └─ removed: build_telemt_teardown purges the package ONLY when the marker was read
//                    first (AddonOwnership.nftables_pkg_ours, read before Step 4). An
//                    admin's own nftables is never purged.
//   Site for strangers (Phase 39, written by the site pipeline: the wizard's `site` step and the
//   panel's switch-on; listed here so the one manifest stays complete):
//   /etc/nginx/conf.d/tt-camouflage.conf               (OUR nginx server block, loopback only)
//   /var/www/tt-site                                   (the generated site files)
//   /opt/trusttunnel/camouflage                        (copies kept for the way back: the saved
//                                                       settings and the previous site/block)
//   apt packages nginx-light / nginx / nginx-common under
//   /opt/trusttunnel/.tt-installed-nginx               (installed only when nginx was missing;
//                                                       the marker is the ownership proof)
//        └─ removed: uninstall Step 5i (39-12, D-21) — the block, the site folder and the
//                    camouflage folder always; the nginx packages are purged ONLY when the marker
//                    was read first. An admin's own nginx and its other sites are never touched.
//
// NOT OWNED — deliberately NOT removed (C-20 boundary):
//   apt PACKAGES certbot / curl / iptables are ADMIN-SHARED. Purging a package an
//   admin may rely on is an over-deletion violation. We remove only the host's cert
//   STATE + our own files; the shared tooling stays installed. `build_uninstall_script`
//   carries no `apt-get purge`/`apt purge`/`dpkg --purge` (asserted by
//   `uninstall_does_not_purge_admin_shared_apt_packages`).
//
// INVARIANT: install-writes(OWNED) ⊆ uninstall-removals. Add a new OWNED write here?
// Add its removal to build_uninstall_script/extras AND its path to the symmetry test's
// owned set — or CI goes red.
// ─────────────────────────────────────────────────────────────────────────────

/// Build the shell command that directly creates all TrustTunnel config files.
/// This bypasses setup_wizard entirely (no TTY required).
///
/// D-02 no-clobber (round-2 finding C, round-3 LOW C):
/// - `credentials_exist=true` ⇒ the `credentials.toml` write is SKIPPED ENTIRELY,
///   ALWAYS — even when `overwrite_config=true`. Credentials are sacred: an
///   existing credentials.toml is never re-issued (an in-use VPN password must not
///   be clobbered). The skip is logged by the caller (`deploy_configure`).
/// - `overwrite_config=false` (default) ⇒ vpn.toml/hosts.toml are written for a
///   FRESH install (the divergence guard lives in `deploy_configure`, which only
///   calls this with `overwrite_config=true` once the user has opted in via the
///   05-03 "apply my settings" action — `deploy_server(overwrite_config=true)`,
///   the ONLY frontend overwrite surface; `deploy_configure` stays internal).
/// - `overwrite_config=true` ⇒ vpn.toml/hosts.toml ARE (re)written even if they
///   exist (the explicit overwrite path), but credentials.toml is STILL never
///   written when `credentials_exist=true`.
// The deploy path calls the site-aware builder; this plain form is what the tests pin.
#[allow(dead_code)]
pub(crate) fn build_configure_commands(
    settings: &EndpointSettings,
    sudo: &str,
    credentials_exist: bool,
    overwrite_config: bool,
) -> String {
    build_configure_commands_with_site(settings, sudo, credentials_exist, overwrite_config, "", "")
}

/// The certificate a server signs itself. The links of its users and their saved connections carry
/// this very certificate, so a setup that runs again keeps the one it finds while it fits: signed
/// by itself, for this name, with a month left and with the key that belongs to it. A certificate
/// of any other kind is replaced.
fn build_self_signed(sudo: &str, hostname: &str) -> String {
    let dir = ENDPOINT_DIR;
    let read = format!("{sudo}openssl x509 -in {dir}/certs/cert.pem -noout");
    format!(
        r#"
# Self-signed certificate: the one that is there stays while it fits, the users' links carry it.
{sudo}mkdir -p {dir}/certs
if {read} -checkend 2592000 >/dev/null 2>&1 \
  && {read} -text 2>/dev/null | tr -d ' ' | tr ',' '\n' | grep -qxF 'DNS:{hostname}' \
  && [ "$({read} -subject_hash 2>/dev/null)" = "$({read} -issuer_hash 2>/dev/null)" ] \
  && [ "$({read} -pubkey 2>/dev/null)" = "$({sudo}openssl pkey -in {dir}/certs/key.pem -pubout 2>/dev/null)" ]; then
  echo "Kept the self-signed certificate that is there"
else
  {sudo}openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -keyout {dir}/certs/key.pem -out {dir}/certs/cert.pem \
    -days 3650 -nodes -subj '/CN={hostname}' \
    -addext 'subjectAltName=DNS:{hostname}' \
    -addext 'basicConstraints=critical,CA:TRUE' \
    -addext 'keyUsage=critical,digitalSignature,keyCertSign' \
    -addext 'extendedKeyUsage=serverAuth'
fi
"#
    )
}

/// [`build_configure_commands`] plus a `site_reappend` snippet
/// ([`build_reverse_proxy_reappend`]) placed right after the `[icmp]` append, so the preserved
/// `[reverse_proxy]` table is back in vpn.toml before the certificate step can fail the script
/// (D-19). An empty snippet gives exactly the plain script.
pub(crate) fn build_configure_commands_with_site(
    settings: &EndpointSettings,
    sudo: &str,
    credentials_exist: bool,
    overwrite_config: bool,
    site_reappend: &str,
    relay_reappend: &str,
) -> String {
    let dir = ENDPOINT_DIR;
    let hostname = if !settings.domain.is_empty() {
        settings.domain.clone()
    } else {
        "trusttunnel.local".to_string()
    };

    // 1. credentials.toml (escape backslashes for TOML)
    let escaped_user = settings.vpn_username.replace('\\', "\\\\");
    let escaped_pass = settings.vpn_password.replace('\\', "\\\\");
    let credentials = format!(
        r#"[[client]]
username = "{}"
password = "{}""#,
        escaped_user, escaped_pass
    );

    // 2. rules.toml (empty = allow all), only for a server that has none: the rules of its users
    //    stay, like the users themselves.
    let rules = r#"# No filtering rules — all connections allowed"#;

    // 3. vpn.toml (main settings) — extracted into a pure helper so the
    //    divergence detector (config_diverges) can compute the SAME intended
    //    content it writes (finding C).
    let vpn = build_intended_vpn_toml(settings);

    // 4. hosts.toml — extracted into a pure helper for the same divergence-compare
    //    reason.
    let hosts = build_intended_hosts_toml(settings);

    // Build the full shell script
    let email_flag = if !settings.email.is_empty() {
        format!("-m {}", settings.email)
    } else {
        "--register-unsafely-without-email".to_string()
    };
    let cert_cmd = match settings.cert_type.as_str() {
        "letsencrypt" => {
            // For Let's Encrypt: install certbot and get cert.
            // R2-P1 (CLAUDE.md): every heredoc gets its own `<NAME>_EOF_<uuid>` delimiter, never a
            // static one, so no line of a body can close it early.
            let execreload_delim = format!("EXECRELOAD_EOF_{}", uuid::Uuid::new_v4().simple());
            let cron_delim = format!("CRON_EOF_{}", uuid::Uuid::new_v4().simple());
            let renewal_hook = build_renewal_hook(sudo);
            let renewal_helper = build_renewal_helper(sudo);
            format!(
                r#"
# Install certbot and get Let's Encrypt certificate. One that is there already (snap, pip) will do,
# if root finds it as well: the PATH of sudo is not that of the login.
if {sudo}sh -c 'command -v certbot' >/dev/null 2>&1; then
    :
elif command -v apt-get >/dev/null 2>&1; then
    export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a
    # UAT 2026-06-09 — WAIT for the apt/dpkg lock instead of failing instantly
    # (DPkg::Lock::Timeout). A fresh Ubuntu VPS runs its OWN unattended-upgrades /
    # apt-daily on boot (observed holding the lock as a low boot pid, e.g. 687),
    # and a cancelled prior run can orphan an apt-get too. Without the wait the
    # certbot install errored out (2>/dev/null swallowed it), certbot stayed
    # missing, and the cert step then failed as the opaque SSH_CONFIG_CREATE_FAILED.
    # Refresh the lists too: the update stage may have skipped on a held lock,
    # leaving no install candidate for certbot.
    {sudo}apt-get update -qq -o DPkg::Lock::Timeout=300 2>/dev/null || true
    {sudo}apt-get -y -qq -o DPkg::Lock::Timeout=300 -o Dpkg::Options::='--force-confdef' -o Dpkg::Options::='--force-confold' install certbot 2>/dev/null || true
elif command -v dnf >/dev/null 2>&1; then
    # Rocky, Alma and RHEL keep certbot in EPEL; Fedora has no such package and needs none.
    {sudo}dnf install -y -q epel-release >/dev/null 2>&1 || true
    {sudo}dnf install -y -q certbot 2>/dev/null || true
elif command -v yum >/dev/null 2>&1; then
    {sudo}yum install -y -q epel-release >/dev/null 2>&1 || true
    {sudo}yum install -y -q certbot 2>/dev/null || true
fi
if ! {sudo}sh -c 'command -v certbot' >/dev/null 2>&1; then
  echo "SSH_CERTBOT_MISSING: certbot could not be installed" >&2
  exit 1
fi
# Kill any lingering certbot processes and remove lock files
{sudo}pkill -9 certbot 2>/dev/null || true
{sudo}rm -f /tmp/.certbot.lock 2>/dev/null || true
sleep 1

# UAT 2026-05-20 — open 80/443 BEFORE certbot. Without this, a VPS with
# ufw=active + default deny INPUT (or upstream iptables policy DROP from
# cloud-init / provider preconfig) makes Let's Encrypt's external probe
# time out → `Timeout during connect` in challenge log → install fails.
# User-facing complaint: «домен правильный, я не спамлю Let's Encrypt,
# почему не работает». Answer: VPS firewall was silently dropping inbound 80.
#
# All ops are idempotent — safe to run on already-open ports:
#   • `ufw allow 80/tcp` writes the rule whether ufw is enabled or not.
#   • `iptables -C ... || -I ...` only inserts if the exact rule isn't
#     already present, so we don't grow the chain on every install retry.
#
# 443 is opened alongside because the endpoint will need it post-install
# (TLS listener) and we'd hit the same firewall on first connect anyway.
if command -v ufw >/dev/null 2>&1; then
  {sudo}ufw allow 80/tcp comment 'trusttunnel-acme' >/dev/null 2>&1 || true
  {sudo}ufw allow 443/tcp comment 'trusttunnel-tls' >/dev/null 2>&1 || true
fi
# round-3 HIGH A: TAG the iptables openings with `-m comment --comment
# trusttunnel-managed` so uninstall ("Start over") can delete them by OWNERSHIP,
# not by port shape. A bare `iptables -D INPUT -p tcp --dport 80 -j ACCEPT` would
# ALSO match a pre-existing admin ACCEPT rule on port 80 and clobber the user's own
# firewall. The `-C` idempotence guard includes the SAME comment, so it only matches
# OUR tagged rule — re-running install never grows the chain. (ufw rules already
# carry their `trusttunnel-acme`/`trusttunnel-tls` comments above.)
if command -v iptables >/dev/null 2>&1; then
  {sudo}iptables -C INPUT -p tcp --dport 80 -j ACCEPT -m comment --comment trusttunnel-managed 2>/dev/null || {sudo}iptables -I INPUT 1 -p tcp --dport 80 -j ACCEPT -m comment --comment trusttunnel-managed 2>/dev/null || true
  {sudo}iptables -C INPUT -p tcp --dport 443 -j ACCEPT -m comment --comment trusttunnel-managed 2>/dev/null || {sudo}iptables -I INPUT 1 -p tcp --dport 443 -j ACCEPT -m comment --comment trusttunnel-managed 2>/dev/null || true
fi

# CONF-H-02 — certbot issuance with webroot fallback.
# `--standalone` binds port 80 itself, so it fails ("port 80 already in use")
# on the common VPS layout where nginx/apache/caddy already serves :80. The
# spec (CERT_RENEWAL.md §Certificate Issuance Methods) says: standalone only
# when nothing occupies :80, otherwise webroot. We probe :80 first and pick:
#   • free  → --standalone (binds :80 directly)
#   • busy  → --webroot against the common docroots
# If both fail, surface a specific, actionable error.
if {sudo}ss -tlnp 2>/dev/null | grep -qE ':80[[:space:]]'; then
  echo "Port 80 is in use — attempting certbot --webroot fallback"
  tt_cert_ok=0
  for tt_webroot in /var/www/html /usr/share/nginx/html; do
    if [ -d "$tt_webroot" ]; then
      if {sudo}certbot certonly --webroot -w "$tt_webroot" -d {hostname} --non-interactive --agree-tos {email_flag}; then
        tt_cert_ok=1
        break
      fi
    fi
  done
  if [ "$tt_cert_ok" != "1" ]; then
    echo "SSH_CERTBOT_PORT80_BUSY: certbot could not issue a certificate — port 80 is occupied by another HTTP server and the webroot fallback failed. Temporarily stop your HTTP server (nginx/apache/caddy) and retry, or switch to a self-signed certificate." >&2
    exit 1
  fi
else
  {sudo}certbot certonly --standalone -d {hostname} --non-interactive --agree-tos {email_flag} --http-01-port 80
fi
# CONF-C-01: no local cp — hosts.toml points directly at the live/ symlink so
# certbot's renewal-time symlink rotation is served after a graceful reload.

# CONF-H-03 / A2 — ensure the systemd unit can reload (SIGHUP) so cert renewal
# is zero-downtime instead of restarting and dropping every VPN session.
# We provision ExecReload via a systemd DROP-IN (not an in-place edit of the
# shipped unit file) so we never mutate the upstream template:
#   /etc/systemd/system/trusttunnel.service.d/10-execreload.conf
# Rewriting the drop-in is idempotent (same bytes every run). We only create it
# when `systemctl show -p ExecReload` reports no ExecReload, then daemon-reload.
if [ -z "$({sudo}systemctl show trusttunnel -p ExecReload --value 2>/dev/null)" ]; then
  {sudo}mkdir -p /etc/systemd/system/trusttunnel.service.d
  {sudo}bash -c 'cat > /etc/systemd/system/trusttunnel.service.d/10-execreload.conf << '"'"'{execreload_delim}'"'"'
[Service]
ExecReload=/bin/kill -HUP $MAINPID
{execreload_delim}'
  {sudo}systemctl daemon-reload
fi

# The system's own certbot timer renews too, and it asks nobody to read the new certificate.
{renewal_hook}
# Setup auto-renewal helper script — открывает 80 если UFW активен + закрыт,
# обновляет cert, закрывает 80. Без скрипта cron renewal провалится если
# user закрыл 80 в firewall (только manual «Обновить» через UI открывал).
# P UAT 2026-05-06: --no-random-sleep-on-renew не нужен в cron (cron сам
# распределяет load), но если user запустит script вручную — defaults sane.
{renewal_helper}
# Cron entry — вызывает helper script. Раньше всё было inline в cron line
# (без open/close 80 → renewal провалится если firewall закрыл 80).
# S-6 — the CRON delimiter is single-quoted: body written verbatim, no shell expansion.
# Without cron there is no such folder, and the timer that comes with certbot does it.
if {sudo}test -d /etc/cron.d; then
{sudo}bash -c 'cat > /etc/cron.d/trusttunnel-cert-renew << '"'"'{cron_delim}'"'"'
0 3 * * * root /usr/local/sbin/trusttunnel-cert-renew.sh
{cron_delim}'
else
  for t in {CERTBOT_TIMERS}; do
    {sudo}systemctl enable --now "$t" >/dev/null 2>&1 && break
  done || true
fi
"#
            )
        }
        "provided" => {
            // User-provided certificate — copy from specified paths on the server
            let chain = quoted_server_path(&settings.cert_chain_path);
            let key = quoted_server_path(&settings.cert_key_path);
            format!(
                r#"
# Use provided certificate files
{sudo}mkdir -p {dir}/certs
{sudo}cp {chain} {dir}/certs/cert.pem
{sudo}cp {key} {dir}/certs/key.pem
echo "Copied provided certificate files"
"#
            )
        }
        _ => build_self_signed(sudo, &hostname),
    };

    // ── No-clobber credentials (D-02) ──
    // credentials.toml is SACRED — never re-written when it already exists, even
    // under overwrite_config. The caller (deploy_configure) emits a sanitized
    // warn-on-skip log when this branch is taken so an "my updated creds were
    // ignored on resume" complaint is debuggable. WR-04 / finding J: dynamically
    // generated UUID heredoc delimiters per write.
    let creds_delim = format!("CREDS_EOF_{}", uuid::Uuid::new_v4().simple());
    let credentials_block = if credentials_exist {
        // D-02: existing credentials.toml preserved — write nothing.
        String::new()
    } else {
        format!(
            "{sudo}tee {dir}/credentials.toml > /dev/null << '{creds_delim}'\n{credentials}\n{creds_delim}\n"
        )
    };

    // ── No-clobber vpn.toml/hosts.toml (D-02, finding C, round-3 LOW C) ──
    // vpn.toml/hosts.toml are written for a FRESH install (the divergence guard in
    // deploy_configure gates this) OR on an EXPLICIT overwrite_config opt-in carried
    // by the real deploy_server command (the 05-03 "apply my settings" path — there
    // is NO deploy_configure IPC). When neither applies the caller never reaches
    // here with the write; this builder always emits the writes it is asked for and
    // deploy_configure owns the decision of WHICH builder call to make.
    let rules_delim = format!("RULES_EOF_{}", uuid::Uuid::new_v4().simple());
    let vpn_delim = format!("VPN_EOF_{}", uuid::Uuid::new_v4().simple());
    let icmp_delim = format!("ICMP_EOF_{}", uuid::Uuid::new_v4().simple());
    let hosts_delim = format!("HOSTS_EOF_{}", uuid::Uuid::new_v4().simple());
    let _ = overwrite_config; // decision lives in deploy_configure; documented above.

    // 06-uat install-wizard slimming — the `[icmp]` section is written UNCONDITIONALLY.
    // The honest icmp_enable toggle (D-09 06-08) was HIDDEN from the wizard, but the
    // feature stays ON: ICMP_ENABLE_DEFAULT (= true) is hard-coded so the SAME CONF-H-06
    // autodetect+tee-a block as before is always emitted (dev-keyword awk match + eth0
    // fallback, inside a heredoc — do NOT regress its contents). The `if` is kept against
    // the constant so re-exposing the toggle later only means restoring the field. The
    // generated vpn.toml is byte-for-byte unchanged from the previous default-ON path.
    let icmp_block = if ICMP_ENABLE_DEFAULT {
        format!(
            r#"# CONF-H-06 — provision ICMP tunnelling. The endpoint only serves the `_icmp`
# pseudo-host when vpn.toml has an [icmp] section with a valid interface_name.
# Autodetect the default-route interface via a DEV-KEYWORD match so it is robust
# across distros where the interface is not at a fixed positional column (e.g.
# `default dev venet0 scope link` on some OpenVZ images breaks a fixed-column parse).
# Fall back to eth0 if the parse yields nothing. Appended after the heredoc so
# the autodetect runs server-side (the VPN_EOF heredoc is quoted = no expansion).
TT_ICMP_IFACE="$(ip route show default | awk '/default/ {{for(i=1;i<=NF;i++) if($i=="dev") print $(i+1)}}' | head -1)"
[ -z "$TT_ICMP_IFACE" ] && TT_ICMP_IFACE="eth0"
{sudo}tee -a {dir}/vpn.toml > /dev/null << {icmp_delim}

[icmp]
interface_name = "$TT_ICMP_IFACE"
{icmp_delim}
"#
        )
    } else {
        String::new()
    };

    // Record this configure stage's process group too — a cancel during the
    // certbot step must be able to stop exactly this group (05-UAT 2026-06-09).
    let pidrec = build_pidfile_record(sudo);
    format!(
        r#"set -e
{pidrec}
# 06-uat: fail fast (clear marker) if the install dir vanished mid-run — e.g. a racing
# uninstall_server rollback removed it while this configure was still running. Without
# the guard the config writes recreate a half-dir and the log reads as the confusing
# "configure before install" interleave the user reported.
[ -d {dir} ] || {{ echo "SSH_INSTALL_DIR_MISSING" >&2; exit 1; }}

# Write config files
{credentials_block}
if ! {sudo}test -e {dir}/rules.toml; then
{sudo}tee {dir}/rules.toml > /dev/null << '{rules_delim}'
{rules}
{rules_delim}
fi

{sudo}tee {dir}/vpn.toml > /dev/null << '{vpn_delim}'
{vpn}
{vpn_delim}

{icmp_block}{site_reappend}
{sudo}tee {dir}/hosts.toml > /dev/null << '{hosts_delim}'
{hosts}
{hosts_delim}
{relay_reappend}{cert_cmd}
echo "Configuration files created successfully"
{sudo}rm -f /tmp/tt_deploy.pid
"#
    )
}

/// Shell snippet recorded at the START of each long-running deploy stage. It
/// writes THIS stage's process-group id to /tmp/tt_deploy.pid so a later cancel
/// (uninstall_server's `build_stop_in_progress` preamble, 05-UAT 2026-06-09) can
/// TERM/KILL exactly this deploy's group — never the system's own apt /
/// unattended-upgrades. `ps -o pgid=` emits leading spaces, so `tr -dc 0-9`
/// strips everything but digits with no quoting (safe inside both a single-quoted
/// `bash -c '…'` body and a `set -e` script). Always succeeds (`|| true`).
///
/// The file of the stage before may belong to root, and then this login could not write it.
pub(crate) fn build_pidfile_record(sudo: &str) -> String {
    format!(
        "{sudo}rm -f /tmp/tt_deploy.pid || true; \
         echo $(ps -o pgid= -p $$ | tr -dc 0-9) > /tmp/tt_deploy.pid 2>/dev/null || true"
    )
}

/// Build the pinned-tag, integrity-checked install.sh fetch+run command, with auto-retry
/// on transient network failures.
///
/// CONF-M-05 (T-04-06): pulls install.sh from `TRUSTTUNNEL_INSTALL_SH_TAG` (a
/// pinned release tag, never a live branch) and verifies it against the in-repo
/// `TRUSTTUNNEL_INSTALL_SH_SHA256` via `sha256sum -c` before executing. The temp
/// script is always removed, and a non-zero result surfaces a clear marker.
///
/// RETRY (18-UAT): the fetch+run is retried up to 3 times with linear backoff on TRANSIENT
/// failures — the install.sh fetch AND (the dominant case) install.sh's OWN github-releases
/// tarball download, which can die with `curl (35) TLS ... unexpected eof` / a connection reset
/// on a flaky or DPI'd network (common on RU links). An INTEGRITY MISMATCH (a complete-but-wrong
/// script → `sha256sum -c` fails) is NEVER retried: that is a supply-chain signal, so we fail
/// closed immediately (retrying a tampered/wrong artifact only delays the same failure). A
/// truncated fetch makes `curl` itself non-zero (caught as a transient, before the sha step).
pub(crate) fn build_install_command(sudo: &str) -> String {
    let tag = TRUSTTUNNEL_INSTALL_SH_TAG;
    let expected_sha = TRUSTTUNNEL_INSTALL_SH_SHA256;
    let version = crate::ssh::endpoint_release::OFFICIAL_VERSION;
    let pidrec = build_pidfile_record(sudo);
    format!(
        "{pidrec}; \
         tt_rc=1; tt_i=0; tt_max=3; \
         while [ \"$tt_i\" -lt \"$tt_max\" ]; do \
           tt_i=$((tt_i+1)); \
           if ! curl -fsSL https://raw.githubusercontent.com/TrustTunnel/TrustTunnel/{tag}/scripts/install.sh -o /tmp/tt_install.sh; then \
             rm -f /tmp/tt_install.sh; tt_rc=1; \
             if [ \"$tt_i\" -lt \"$tt_max\" ]; then echo \"install: install.sh fetch failed — retry $tt_i/$tt_max\" >&2; sleep $((tt_i*3)); continue; fi; \
             break; \
           fi; \
           if ! echo '{expected_sha}  /tmp/tt_install.sh' | sha256sum -c -; then \
             rm -f /tmp/tt_install.sh; tt_rc=1; break; \
           fi; \
           {sudo}sh /tmp/tt_install.sh -V {version} -a y -v; tt_rc=$?; rm -f /tmp/tt_install.sh; \
           if [ \"$tt_rc\" -eq 0 ]; then break; fi; \
           if [ \"$tt_i\" -lt \"$tt_max\" ]; then echo \"install: run failed (rc=$tt_rc) — retry $tt_i/$tt_max\" >&2; sleep $((tt_i*3)); continue; fi; \
           break; \
         done; \
         if [ \"$tt_rc\" -ne 0 ]; then echo 'SSH_INSTALL_SH_INTEGRITY_OR_RUN_FAILED' >&2; fi; \
         exit $tt_rc"
    )
}

// ─── Deploy Sub-steps ──────────────────────────────

/// Are both halves of the certificate there? Asked as root: certbot closes its folders to every
/// other login (0700).
fn build_cert_check(sudo: &str, folder: &str, chain: &str, key: &str) -> String {
    format!("{sudo}test -f {folder}/{chain} && {sudo}test -f {folder}/{key} && echo OK")
}

/// Two seconds of the endpoint: it says at once when it cannot read its configuration. Folder, limit
/// and program run in one shell of root: a limit outside sudo may not stop the program of root, and
/// the endpoint would keep the port.
fn build_preflight(sudo: &str) -> String {
    format!(
        "{sudo}sh -c 'cd {ENDPOINT_DIR} && timeout 2 ./{ENDPOINT_SERVICE} vpn.toml hosts.toml' 2>&1 || true"
    )
}

/// Check OS, architecture, root/sudo availability.
/// Returns the sudo prefix string ("" for root, "sudo " otherwise).
async fn deploy_check_env(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
) -> Result<String, String> {
    emit_step(app, "check", "progress", "Checking server...");

    let (os_info, _) = exec_command(
        handle,
        app,
        "cat /etc/os-release 2>/dev/null | grep PRETTY_NAME | cut -d= -f2 | tr -d '\"' || echo 'Unknown OS'",
    )
    .await?;

    let (arch_info, _) = exec_command(handle, app, "uname -m").await?;

    // Check if running as root
    let sudo = detect_sudo(handle, app).await;

    let (whoami_out, _) = exec_command(handle, app, "whoami")
        .await
        .unwrap_or_default();
    emit_log(
        app,
        "info",
        &format!(
            "Server: {} ({}) / user: {}",
            os_info.trim(),
            arch_info.trim(),
            whoami_out.trim()
        ),
    );

    // 06-14 C-07: emit a translatable code instead of raw English so the
    // frontend renders friendly RU (translateSshError → sshErrors.rootRequired).
    if let Err(code) = require_sudo(handle, sudo).await {
        emit_step(app, "check", "error", &code);
        return Err(code);
    }

    emit_step(app, "check", "ok", "Server ready");

    Ok(sudo.to_string())
}

/// Update system packages (apt/dnf/yum).
async fn deploy_update_packages(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
) -> Result<(), String> {
    emit_step(app, "update", "progress", "Updating system packages...");

    // UAT 2026-05-20 — `export VAR && {sudo}apt-get ...` does NOT propagate
    // VAR through sudo (env_reset strips it). On Ubuntu 24.04 that means
    // needrestart's TUI prompt fires and hangs the SSH channel → install
    // dies with SSH_CHANNEL_FAILED|Channel send error. Fix: elevate via
    // `{sudo}bash -c '...'` FIRST, then export envs inside the elevated
    // shell so they reach every apt-get / dpkg invocation.
    // build_pidfile_record records THIS stage's process group so a cancel can kill
    // exactly our apt run; `dpkg --configure -a` self-heals a dpkg left half-
    // configured by a PRIOR interrupted install (05-UAT 2026-06-09).
    let pidrec = build_pidfile_record("");
    let update_cmd = format!(
        "if command -v apt-get >/dev/null 2>&1; then \
             {sudo}bash -c '{pidrec}; dpkg --configure -a 2>/dev/null || true; export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a NEEDRESTART_SUSPEND=1 APT_LISTCHANGES_FRONTEND=none; \
                apt-get update -qq -o DPkg::Lock::Timeout=300 && \
                apt-get -y -qq -o DPkg::Lock::Timeout=300 -o Dpkg::Options::=\"--force-confdef\" -o Dpkg::Options::=\"--force-confold\" upgrade && \
                apt-get -y -qq -o DPkg::Lock::Timeout=300 -o Dpkg::Options::=\"--force-confdef\" -o Dpkg::Options::=\"--force-confold\" install curl iptables'; \
         elif command -v dnf >/dev/null 2>&1; then \
             {sudo}dnf upgrade -y -q && \
             {sudo}dnf install -y -q curl iptables; \
         elif command -v yum >/dev/null 2>&1; then \
             {sudo}yum update -y -q && \
             {sudo}yum install -y -q curl iptables; \
         fi"
    );

    // 06-14 C-14: capture the update output so a held dpkg/apt lock can be detected
    // and surfaced as a specific recoverable code instead of being swallowed by the
    // generic warn-and-continue (which caused a confusing LATE failure when a server
    // was busy with unattended-upgrades). Only the lock case fails fast; any other
    // (transient) update failure keeps the existing warn-and-continue (T-06-43).
    // 06-uat: cancellable — a long apt/dpkg span must abort the instant the run is cancelled.
    let (update_out, update_code) = exec_command_cancellable(handle, app, &update_cmd).await?;

    if update_code != 0 {
        if let Some(code) = classify_update_failure(&update_out) {
            emit_step(app, "update", "error", &code);
            return Err(code);
        }
        emit_log(
            app,
            "warn",
            "Failed to update packages. Continuing installation...",
        );
    }

    emit_step(app, "update", "ok", "System updated");
    Ok(())
}

/// What the installed program says about its version. Nothing when it does not start, or when the
/// unit template that `deploy_start_service` copies is not next to it.
pub(crate) fn build_installed_probe(sudo: &str) -> String {
    format!(
        "{sudo}test -f {ENDPOINT_DIR}/trusttunnel.service.template && {sudo}{ENDPOINT_BINARY} --version 2>/dev/null"
    )
}

/// Compares the program that `install.sh` has just put in place with the pinned one and deletes
/// any other. This runs before the first start: an enabled service would start whatever lies
/// there at the next boot.
pub(crate) fn build_program_check(sudo: &str, pinned: &[&str]) -> String {
    let pinned = pinned.join("|");
    format!(
        "{sudo}sh -c 'case \"$(sha256sum {ENDPOINT_BINARY} 2>/dev/null | cut -c1-64)\" in {pinned}) echo SAME_PROGRAM ;; *) rm -f {ENDPOINT_BINARY} ;; esac'"
    )
}

/// Download and install the TrustTunnel Endpoint binary.
async fn deploy_install_binary(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
) -> Result<(), String> {
    emit_step(
        app,
        "install",
        "progress",
        "Installing TrustTunnel Endpoint...",
    );

    // Stop existing service if running (ignore errors)
    let stop_cmd = format!("{sudo}systemctl stop trusttunnel 2>/dev/null; sleep 1; true");
    exec_command(handle, app, &stop_cmd).await.ok();

    // CORE-05: a reinstall never takes the server back to an older program.
    let (installed, _) = exec_command_quiet(handle, &build_installed_probe(sudo)).await?;
    if crate::ssh::endpoint_release::stays_on_reinstall(&installed) {
        emit_step(
            app,
            "install",
            "ok",
            "The installed TrustTunnel Endpoint stays",
        );
        return Ok(());
    }

    // CONF-M-05 — fetch install.sh from a PINNED release tag, never a live branch,
    // and verify it against the in-repo SHA-256 before running it. A breaking or
    // malicious upstream change to the script no longer silently reaches the server:
    // the `sha256sum -c` fails the install with a clear error instead.
    // Use -a y flag to auto-answer interactive prompts (built into the install script).
    let install_cmd = build_install_command(sudo);

    // 06-uat: cancellable — the download+install.sh span must abort on cancel.
    // Capture the output so a DNS/download failure (the server can't reach github.com —
    // «Could not resolve host» / «Failed to download») is classified into a specific,
    // translatable code instead of the opaque raw English «Installation failed (code 1)».
    let (install_out, install_code) = exec_command_cancellable(handle, app, &install_cmd).await?;

    if install_code != 0 {
        let code = classify_install_failure(&install_out, install_code);
        emit_step(app, "install", "error", &code);
        return Err(code);
    }

    let check = build_program_check(sudo, &crate::ssh::endpoint_release::OFFICIAL_PROGRAMS);
    let (same, _) = exec_command_quiet(handle, &check).await?;
    if !same.contains("SAME_PROGRAM") {
        let code = "SSH_INSTALL_WRONG_PROGRAM";
        emit_step(app, "install", "error", code);
        return Err(code.into());
    }

    // Verify installation: the program starts here and is the pinned one.
    let (installed, _) = exec_command_quiet(handle, &build_installed_probe(sudo)).await?;
    let version = |text: &str| crate::ssh::endpoint_release::ServerVersion::parse(text);

    if version(&installed) != version(crate::ssh::endpoint_release::OFFICIAL_VERSION) {
        // The script says it is done, and the program is missing, does not start or is another one.
        let code = "SSH_INSTALL_FAILED|0";
        emit_step(app, "install", "error", code);
        return Err(code.into());
    }

    emit_step(app, "install", "ok", "TrustTunnel Endpoint installed");
    Ok(())
}

/// The code of the configure-stage refusal. By then the endpoint is unpacked and the snapshot
/// is written, so the wizard sentence for it must not say that the server is unchanged
/// (39-UAT G-39-18); the early probe in `deploy_server` keeps the plain `CAMOUFLAGE_BUSY`.
const CAMOUFLAGE_BUSY_DURING_INSTALL: &str = "CAMOUFLAGE_BUSY_DURING_INSTALL";

/// Rename only the busy refusal of the configure-stage guard; any other error keeps its code.
fn late_site_change_code(code: String) -> String {
    if code == "CAMOUFLAGE_BUSY" {
        CAMOUFLAGE_BUSY_DURING_INSTALL.to_string()
    } else {
        code
    }
}

/// G-39-38: does this configure run rewrite vpn.toml and hosts.toml without the divergence stop?
/// Yes on the explicit opt-in, and for the app's own unfinished install: its files came from the
/// first attempt of this same wizard, so a difference is the user's newer input, not an
/// administrator's work to protect.
fn configure_overwrites(
    overwrite_config: bool,
    kind: crate::ssh::server::snapshot::ExistingInstall,
) -> bool {
    overwrite_config || kind == crate::ssh::server::snapshot::ExistingInstall::Unfinished
}

/// D-23 / R-08: the listen address a wizard install writes. The wizard's default `0.0.0.0:<port>`
/// becomes the one dual-stack socket `[::]:<port>` when the server has usable IPv6.
///
/// Why the existing value is read (RESEARCH Pitfall 5): the persisted `listenAddress` of the
/// wizard cannot be told apart from a typed `0.0.0.0:443`, and a re-run of the wizard on a
/// finished install must not stop with a configuration divergence only because the probe now
/// answers differently. So an existing `0.0.0.0:<port>` or `[::]:<port>` is kept unless this run
/// rewrites the config anyway (`rewrites_config`: an explicit overwrite or the app's own
/// unfinished install); switching an existing server is the panel's job (40-31). Any other
/// existing value is an administrator's own choice: the request goes through unchanged and the
/// divergence check treats it as it always did. A value the user typed (anything but exactly
/// `0.0.0.0:<port>`) is never replaced.
pub(crate) fn resolve_wizard_listen_address(
    requested: &str,
    ipv6_usable: bool,
    existing_listen: Option<&str>,
    rewrites_config: bool,
) -> String {
    let Ok(std::net::SocketAddr::V4(v4)) = requested.parse::<std::net::SocketAddr>() else {
        return requested.to_string();
    };
    let port = v4.port();
    let default_v4 = format!("0.0.0.0:{port}");
    if requested != default_v4 {
        return requested.to_string();
    }
    let dual_stack = format!("[::]:{port}");
    let existing = existing_listen.map(str::trim).filter(|e| !e.is_empty());
    if !rewrites_config {
        match existing {
            Some(e) if e == default_v4 || e == dual_stack => return e.to_string(),
            Some(_) => return requested.to_string(),
            None => {}
        }
    }
    if ipv6_usable {
        dual_stack
    } else {
        requested.to_string()
    }
}

/// D-23a / RESEARCH Pitfall 1: put the endpoint back on `0.0.0.0:<port>` and restart it. Only the
/// exact line `build_intended_vpn_toml` writes for the dual-stack socket is replaced, so a table
/// or key an administrator added is never touched. Prints `LISTEN_FALLBACK_OK` only when the
/// config really holds the `0.0.0.0:<port>` line afterwards (the sed matches nothing on an
/// administrator's own value) and the restart was issued. The port is a `u16`; nothing else
/// comes from outside.
pub(crate) fn build_listen_fallback(sudo: &str, port: u16) -> String {
    format!(
        r#"{sudo}sed -i 's|^listen_address = "\[::\]:{port}"$|listen_address = "0.0.0.0:{port}"|' {ENDPOINT_CONFIG} && {sudo}grep -qx 'listen_address = "0.0.0.0:{port}"' {ENDPOINT_CONFIG} && {sudo}systemctl restart trusttunnel && echo LISTEN_FALLBACK_OK"#
    )
}

/// T-40-79 / D-23a: decide what a finished install may advertise. Returns the IPv6 address to
/// export and whether the listen address must go back to IPv4. The address is exported only when
/// the endpoint listens dual-stack, accepts on both loopback families, and the firewall lets
/// IPv6 in (an unrestricted or ufw-with-IPv6 firewall, or ip6tables after the tagged opening
/// worked). A server whose firewall drops IPv6 keeps its working dual-stack socket but advertises
/// IPv4 only. A listener that is not dual-stack or a failed accept means the socket does not
/// serve IPv4 reliably, so the install falls back.
pub(crate) fn dual_stack_export_decision(
    listener_dual_stack: bool,
    loopback: (bool, bool),
    firewall: crate::ssh::server::server_ipv6::Ipv6Firewall,
    ip6_open_ok: bool,
    address: Option<std::net::Ipv6Addr>,
) -> (Option<std::net::Ipv6Addr>, bool) {
    use crate::ssh::server::server_ipv6::Ipv6Firewall;
    let serving = listener_dual_stack && loopback.0 && loopback.1;
    let firewall_ok = match firewall {
        Ipv6Firewall::UfwV6On | Ipv6Firewall::Open => true,
        Ipv6Firewall::Ip6tablesRestrictive => ip6_open_ok,
        Ipv6Firewall::UfwV6Off => false,
    };
    let export = if serving && firewall_ok {
        address
    } else {
        None
    };
    (export, !serving)
}

/// The port that a silent fall back to IPv4 would rewrite: `Some(port)` only when the install
/// listens on `[::]:<port>` while the user asked for the default `0.0.0.0:<port>`.
fn ipv4_fallback_port(requested: &str, in_use: &str) -> Option<u16> {
    let port = in_use.strip_prefix("[::]:")?.parse::<u16>().ok()?;
    (requested == format!("0.0.0.0:{port}")).then_some(port)
}

/// G-39-38: may this configure run write credentials.toml? A missing file is always written.
/// An existing one is sacred (D-02: clients use it) for every install except the app's own
/// unfinished one: its endpoint was never enabled, so no client has used those credentials, and
/// the wizard's current input is what the user expects.
fn credentials_writable(
    credentials_exist: bool,
    kind: crate::ssh::server::snapshot::ExistingInstall,
) -> bool {
    !credentials_exist || kind == crate::ssh::server::snapshot::ExistingInstall::Unfinished
}

/// Create config files and TLS certificates, then run pre-flight check.
async fn deploy_configure(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    settings: &EndpointSettings,
    sudo: &str,
    overwrite_config: bool,
    existing_install: crate::ssh::server::snapshot::ExistingInstall,
) -> Result<(), String> {
    emit_step(
        app,
        "configure",
        "progress",
        "Creating Endpoint configuration...",
    );

    // Validate domain for Let's Encrypt before attempting
    if settings.cert_type == "letsencrypt" {
        let domain = if !settings.domain.is_empty() {
            settings.domain.clone()
        } else {
            "trusttunnel.local".to_string()
        };
        let invalid = domain.ends_with(".local")
            || domain.ends_with(".localhost")
            || domain.ends_with(".test")
            || domain.ends_with(".example")
            || domain.ends_with(".invalid")
            || !domain.contains('.');
        if invalid {
            let msg = format!(
                "Let's Encrypt cannot issue a certificate for '{}'. Specify a public domain or choose a self-signed certificate.",
                domain
            );
            emit_step(app, "configure", "error", &msg);
            return Err(msg);
        }
    }

    validate_endpoint_settings(settings)?;

    // R2-CAM-WR-06 (D-19): an unfinished site change keeps a saved copy of vpn.toml, and its
    // guard or retry puts that copy back over whatever this stage writes. Nothing is probed or
    // written until the change is finished; a new server has no copy, so the install goes on.
    // The wizard shows the code as the "previous site change is not finished yet" sentence.
    // The early probe in `deploy_server` covers the normal case before anything is written; this
    // one covers a change that was started from elsewhere while the install ran, so its code is
    // the late one (the endpoint is already unpacked).
    if let Err(code) =
        crate::ssh::server::server_config::refuse_while_site_change_pending(handle, sudo).await
    {
        let code = late_site_change_code(code);
        emit_step(app, "configure", "error", &code);
        return Err(code);
    }

    // ── No-clobber probe (D-02, finding C, round-3 LOW C) ──
    // Probe existing config artifacts BEFORE writing so the configure stage never
    // silently overwrites in-use server config:
    //   • credentials.toml: if present → SKIP the credential write ENTIRELY
    //     (ALWAYS, even under overwrite_config — credentials are sacred, D-02) and
    //     emit a SANITIZED warn-on-skip log so an "my updated creds were ignored on
    //     resume" complaint is debuggable. The message routes through
    //     emit_log → logging::sanitize and carries NO password (D-29).
    //     G-39-38 exception: this app's own UNFINISHED install (its endpoint was never
    //     enabled, so no client has used those credentials) is finished with the wizard's
    //     current settings, credentials included (`credentials_writable`).
    //   • vpn.toml/hosts.toml: if present AND the existing content DIVERGES from the
    //     intended content (config_diverges), do NOT overwrite by default — surface
    //     the divergence (the 05-03 recovery fork resolves it via an explicit
    //     deploy_server(overwrite_config=true), the ONLY frontend overwrite surface;
    //     deploy_configure stays internal). When overwrite_config=true the user has
    //     opted in, so we proceed to rewrite vpn.toml/hosts.toml (but never creds).
    let dir = ENDPOINT_DIR;
    let (creds_probe, _) = exec_command(
        handle,
        app,
        // As root: a folder closed to this login reads as «no users», and the write below would
        // replace the ones that are there.
        &format!("{sudo}test -f {dir}/credentials.toml && echo TT_EXISTS || echo TT_MISSING"),
    )
    .await?;
    let credentials_file_exists = creds_probe.trim().contains("TT_EXISTS");
    // The builder skips the write when this is true; the rule says when an existing file may go.
    let credentials_exist =
        credentials_file_exists && !credentials_writable(true, existing_install);
    let overwrite = configure_overwrites(overwrite_config, existing_install);
    if existing_install == crate::ssh::server::snapshot::ExistingInstall::Unfinished {
        // D-29: pure status, no value.
        emit_log(
            app,
            "info",
            "configure: finishing this app's unfinished install — its own config files are rewritten",
        );
    }
    if credentials_exist {
        // D-29: NO password in the message — pure status, routed through the
        // sanitized seam regardless.
        emit_log(
            app,
            "warn",
            "configure: existing credentials.toml preserved — UI credential edits NOT applied on resume (D-02 no-clobber)",
        );
    }

    // D-19: read the server's vpn.toml once, on BOTH overwrite paths. The configure script
    // rewrites vpn.toml in full, so a `[reverse_proxy]` table the server already has (a site
    // the user or the app set up) is carried across and appended again after `[icmp]`.
    let (existing_vpn_raw, _) = exec_command_quiet(
        handle,
        &format!("{sudo}cat {dir}/vpn.toml 2>/dev/null || echo ''"),
    )
    .await?;
    let preserved_site = extract_reverse_proxy_block(&existing_vpn_raw);
    if preserved_site.is_some() {
        emit_log(
            app,
            "info",
            "configure: existing site table in vpn.toml kept (D-19)",
        );
    }

    // Phase 42: the same for the name of a relay in hosts.toml. Without it every link through
    // the relay would stop working after a reinstall.
    let (existing_hosts_raw, _) = exec_command_quiet(
        handle,
        &format!("{sudo}cat {dir}/hosts.toml 2>/dev/null || echo ''"),
    )
    .await?;
    let relay_reappend = build_relay_hosts_reappend(
        sudo,
        &existing_hosts_raw,
        &format!("{}\n", build_intended_hosts_toml(settings)),
    );

    // Detect vpn.toml/hosts.toml divergence (finding C). When they exist
    // and diverge from the intended content AND the user has NOT opted into an
    // explicit overwrite, refuse to silently rewrite — surface a clear, actionable
    // error the recovery fork (05-03) turns into the "apply my settings" action.
    if !overwrite {
        // Build the intended vpn/hosts content the same way build_configure_commands
        // does, to compare against what is already on the server.
        let intended_vpn = build_intended_vpn_toml(settings);
        let intended_hosts = build_intended_hosts_toml(settings);
        for (fname, intended) in [("vpn.toml", &intended_vpn), ("hosts.toml", &intended_hosts)] {
            // For vpn.toml, normalize the existing content before comparing:
            //  (a) strip the server-appended [icmp] section so the autodetected
            //      interface_name does not false-positive a divergence,
            //  (b) strip the legacy ping_enable/speedtest_enable lines (D-09 / review
            //      C2) so a pre-round-2 server (whose vpn.toml still carries them)
            //      does not dead-end a NORMAL reinstall on SSH_CONFIG_DIVERGES — the
            //      new intended content no longer emits those keys (research §0/§2/§6),
            //      AND
            //  (c) strip the [reverse_proxy] site table (D-18): a site is not a settings
            //      difference, so it must not dead-end a reinstall either. Every other
            //      difference is still reported.
            // For hosts.toml the name of a relay is left out (Phase 42).
            let existing = if fname == "vpn.toml" {
                normalize_vpn_toml_for_compare(&existing_vpn_raw)
            } else {
                hosts_without_relay(&existing_hosts_raw)
            };
            // Only a NON-EMPTY existing file that diverges blocks (an absent file is
            // a fresh write, not a clobber).
            if !existing.trim().is_empty() && config_diverges(&existing, intended) {
                let msg = format!(
                    "SSH_CONFIG_DIVERGES|{fname}|existing server config differs from the wizard's intended settings — apply your settings explicitly to overwrite (D-02)"
                );
                emit_step(app, "configure", "error", &msg);
                return Err(msg);
            }
        }
    }

    let site_reappend = preserved_site
        .as_deref()
        .map(|block| build_reverse_proxy_reappend(sudo, dir, block))
        .unwrap_or_default();
    let configure_cmd = build_configure_commands_with_site(
        settings,
        sudo,
        credentials_exist,
        overwrite,
        &site_reappend,
        &relay_reappend,
    );

    // 06-14 C-06: capture the configure output (exec_command merges stderr, mod.rs)
    // so the install script's SSH_CERTBOT_PORT80_BUSY: marker is preserved and
    // classified into a translatable code instead of collapsing to the opaque
    // SSH_CONFIG_CREATE_FAILED. classify_configure_failure is a pure substring test.
    // 06-uat: cancellable — certbot can run for many seconds; a cancel here must stop it
    // (and the local future) BEFORE uninstall_server's rollback removes /opt/trusttunnel.
    let (cfg_out, cfg_code) = exec_command_cancellable(handle, app, &configure_cmd).await?;

    if cfg_code != 0 {
        let code = classify_configure_failure(&cfg_out);
        emit_step(app, "configure", "error", &code);
        return Err(code);
    }

    // Verify certs were created. CONF-C-01: for the Let's Encrypt path the cert
    // lives at certbot's live/ symlink (no local certs/ copy), so verify the
    // live/ path instead of certs/. Self-signed / provided-cert keep certs/.
    let cert_check_cmd = if settings.cert_type == "letsencrypt" {
        let hostname = if !settings.domain.is_empty() {
            settings.domain.clone()
        } else {
            "trusttunnel.local".to_string()
        };
        build_cert_check(
            sudo,
            &format!("/etc/letsencrypt/live/{hostname}"),
            "fullchain.pem",
            "privkey.pem",
        )
    } else {
        build_cert_check(
            sudo,
            &format!("{ENDPOINT_DIR}/certs"),
            "cert.pem",
            "key.pem",
        )
    };
    let (cert_check, cert_code) = exec_command(handle, app, &cert_check_cmd).await?;

    if cert_code != 0 || !cert_check.contains("OK") {
        // 06-14 C-07: translatable code → translateSshError → sshErrors.certNotCreated.
        let msg = "SSH_CERT_NOT_CREATED";
        emit_step(app, "configure", "error", msg);
        return Err(msg.into());
    }
    emit_log(app, "info", "Certificates created");

    // Pre-flight: run endpoint briefly to verify config is valid
    let (preflight, _preflight_code) = exec_command(handle, app, &build_preflight(sudo)).await?;
    emit_log(app, "debug", &format!("Pre-flight output: {preflight}"));

    // Check for fatal config errors (but ignore timeout exit which is expected)
    if preflight.to_lowercase().contains("error") && preflight.to_lowercase().contains("pars") {
        let msg = format!("SSH_ENDPOINT_CONFIG_ERROR|{}", preflight.trim());
        emit_step(app, "configure", "error", &msg);
        return Err(msg);
    }

    emit_step(
        app,
        "configure",
        "ok",
        "Endpoint configuration created and verified",
    );

    // SITE CAMOUFLAGE: configure writes no site. A site the server already had was carried
    // across the rewrite above (D-19); a new one is set up by the `site` step of deploy_server
    // once the VPN is up — see the SITE CAMOUFLAGE record at the top of this file. deploy_configure
    // ends right after the configure step.

    Ok(())
}

/// Silent fallback of a dual-stack install (D-23a, Pitfall 1): rewrite the listen address to
/// `0.0.0.0:<port>`, restart, and report whether the unit is active afterwards. It shows and logs
/// nothing; every command runs quiet.
async fn deploy_try_ipv4_fallback(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
    port: u16,
) -> bool {
    let rewritten = exec_command_quiet(handle, &build_listen_fallback(sudo, port))
        .await
        .is_ok_and(|(out, _)| out.lines().any(|l| l.trim() == "LISTEN_FALLBACK_OK"));
    if !rewritten {
        return false;
    }
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    exec_command_quiet(
        handle,
        &format!("{sudo}systemctl is-active trusttunnel 2>&1"),
    )
    .await
    .is_ok_and(|(out, _)| out.trim() == "active")
}

/// Set up and start the systemd service, verify it is running.
///
/// `ipv4_fallback` is `Some(port)` only for an install that listens on `[::]:<port>` although
/// the user asked for the default address: when the unit does not come up, the listen address
/// goes back to `0.0.0.0:<port>` without a word (D-23a). Returns whether it fell back.
async fn deploy_start_service(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    settings: &EndpointSettings,
    sudo: &str,
    ipv4_fallback: Option<u16>,
) -> Result<bool, String> {
    emit_step(app, "service", "progress", "Starting service...");

    // UAT 2026-05-20 — `systemctl stop` alone is NOT enough on retry:
    //   1) `systemctl enable --now` re-enables auto-start on daemon-reload, and
    //      if the previous install left the unit `Restart=on-failure RestartSec=3`,
    //      the old binary is back inside 3s — still holding port 443.
    //   2) A stale endpoint process can outlive the unit (e.g. crash-loop kill -9).
    //
    // Result: new install boots, tries to bind 443 → "Address in use (os error 98)"
    // → systemd reports failure → wrapper mis-translates this as «Let's Encrypt
    // не смог выпустить сертификат» even though certbot succeeded earlier.
    //
    // Hard reset before install:
    //   • `stop` + `disable` the unit (kills auto-restart loop)
    //   • `pkill` any stale endpoint binary (in case it detached). By the 15 characters that
    //     the kernel keeps of its name: `-f` finds this very command too and ends its shell
    //   • Poll `ss` until port 443 is actually free (max 5s)
    let preflight = format!(
        "{sudo}systemctl stop trusttunnel 2>/dev/null; \
         {sudo}systemctl disable trusttunnel 2>/dev/null; \
         {sudo}pkill -x trusttunnel_end 2>/dev/null; \
         for i in 1 2 3 4 5; do \
           {sudo}ss -tlnp 2>/dev/null | grep -qE ':443[[:space:]]' || break; \
           sleep 1; \
         done; \
         true"
    );
    exec_command(handle, app, &preflight).await.ok();

    // Now copy template and start fresh.
    let service_cmds = format!(
        // 06-uat: fail fast with a clear marker if the install dir is gone (racing
        // uninstall rollback) instead of the confusing "cd: No such file / Unit does not
        // exist" pair the user saw.
        "[ -d {dir} ] || {{ echo \"SSH_INSTALL_DIR_MISSING\" >&2; exit 1; }}; \
         {sudo}rm -f {loglevel_dropin} 2>/dev/null; \
         {sudo}cp -f {dir}/trusttunnel.service.template /etc/systemd/system/trusttunnel.service 2>/dev/null; \
         {sudo}systemctl daemon-reload && \
         {sudo}systemctl enable --now trusttunnel",
        dir = ENDPOINT_DIR,
        // D-18: no verbose journal drop-in from the old unit survives the copy of the new one.
        loglevel_dropin = crate::ssh::server::server_journal::LOGLEVEL_UNIT_DROPIN
    );

    // 06-uat: cancellable — the systemctl enable span aborts on cancel.
    let (_, svc_code) = exec_command_cancellable(handle, app, &service_cmds).await?;

    // D-23a: while a silent IPv4 fallback is still possible this warning stays unsaid; a
    // failure the fallback cannot cure ends in the diagnostics below.
    if svc_code != 0 && ipv4_fallback.is_none() {
        emit_log(
            app,
            "warn",
            "Failed to start systemd service. Manual setup may be needed.",
        );
    }

    // Wait for service to start and verify it's running
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;

    // Check service status
    let (svc_status, _) = exec_command(
        handle,
        app,
        &format!("{sudo}systemctl is-active trusttunnel 2>&1"),
    )
    .await?;
    let mut is_active = svc_status.trim() == "active";
    let mut fell_back = false;
    if !is_active {
        if let Some(port) = ipv4_fallback {
            fell_back = deploy_try_ipv4_fallback(handle, sudo, port).await;
            is_active = fell_back;
        }
    }

    if !is_active {
        // Get journal logs to diagnose the issue
        let (journal, _) = exec_command(
            handle,
            app,
            &format!("{sudo}journalctl -u trusttunnel --no-pager -n 30 2>&1"),
        )
        .await?;
        emit_log(
            app,
            "error",
            &format!("Service failed to start. Status: {}", svc_status.trim()),
        );
        for line in journal.lines().take(30) {
            emit_log(app, "warn", line);
        }

        // UAT 2026-05-20 — port-conflict diagnostic.
        //
        // If endpoint died with "Address in use (os error 98)" the journal
        // tells us 443 is busy but NOT what's holding it. Without this the
        // ErrorStep hint can only guess "old TrustTunnel" — which is dead
        // wrong when the real culprit is nginx / apache / caddy.
        //
        // `ss -tlnp` output looks like:
        //   LISTEN 0  511  1.2.3.4:443  0.0.0.0:*  users:(("nginx",pid=163333,fd=5))
        // We emit it as `error` so ErrorStep's allText match catches the
        // process name and shows a tailored hint.
        let journal_lower = journal.to_lowercase();
        if journal_lower.contains("address in use") || journal_lower.contains("os error 98") {
            let (ss_out, _) = exec_command(
                handle,
                app,
                &format!("{sudo}ss -tlnp 2>/dev/null | grep -E ':(80|443)[[:space:]]' | head -10"),
            )
            .await
            .unwrap_or((String::new(), -1));
            if !ss_out.trim().is_empty() {
                emit_log(
                    app,
                    "error",
                    "Port-conflict diagnostic — process holding 80/443:",
                );
                for line in ss_out.lines().take(10) {
                    emit_log(app, "error", line);
                }
            }
        }

        // 06-uat install-wizard slimming: the C-11 metrics-bind diagnostic marker was
        // removed with the Metrics wizard setting (no metrics_enable/metrics_address to
        // key on; the matching ErrorStep hint + metrics_bind_hint i18n key were removed too).

        // Also check the service file contents for debugging
        let (svc_file, _) = exec_command(
            handle,
            app,
            "cat /etc/systemd/system/trusttunnel.service 2>&1",
        )
        .await?;
        emit_log(app, "debug", &format!("Service file:\n{svc_file}"));

        // Check what config files exist
        let (ls_output, _) = exec_command(
            handle,
            app,
            &format!("{sudo}ls -la {dir}/ {dir}/certs/ 2>&1", dir = ENDPOINT_DIR),
        )
        .await?;
        emit_log(app, "debug", &format!("Config files:\n{ls_output}"));

        // 06-14 C-07: REUSE the existing SSH_SERVICE_START_FAILED code (translateSshError
        // → sshErrors.serviceStartFailed). The rich diagnostics emit_log lines ABOVE stay
        // unchanged (and the raw service status is shown behind «Подробнее»); only the
        // returned Err string becomes the translatable code so the LEAD sentence is RU.
        let msg = "SSH_SERVICE_START_FAILED";
        emit_step(app, "service", "error", msg);
        return Err(msg.into());
    }

    // Check if the port is actually listening
    let listen_port = settings
        .listen_address
        .split(':')
        .next_back()
        .unwrap_or("443");
    let (port_check, _) = exec_command(
        handle,
        app,
        &format!("ss -tlnp | grep :{listen_port} || echo 'PORT_NOT_LISTENING'"),
    )
    .await?;

    if port_check.contains("PORT_NOT_LISTENING") {
        emit_log(
            app,
            "warn",
            &format!("Port {listen_port} is not listening yet. The service may need more time."),
        );
    } else {
        emit_log(app, "info", &format!("Port {listen_port} is listening"));
    }

    emit_step(app, "service", "ok", "Service started and running");
    Ok(fell_back)
}

/// A path from the wizard as one word of the server's shell. `validate_server_path` refuses a
/// single quote; `~/` at the start keeps its meaning.
fn quoted_server_path(path: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => format!("~/'{rest}'"),
        None => format!("'{path}'"),
    }
}

/// Derive the LOCAL client-config filename from the first user's login (R1) using the
/// SAME branded convention the Save-As dialog defaults to: `[<CC>_]TrustTunnel_<login>.toml`.
///
/// This MUST stay byte-identical to the frontend reference
/// `buildConfigFileName(username, country)` (src/shared/utils/configFileName.ts) for the
/// same (username, country): the on-disk active config the install / Users-tab re-export
/// writes is then exactly the file the Save-As dialog offers by default, so the «Всё
/// готово» screen's shown path and the file on disk match the branded Save-As name.
///
/// UAT 2026-06-19: the wizard used to always write a fixed `trusttunnel_client.toml`,
/// so re-installing for a different user silently overwrote the previous user's saved
/// config (and could clobber the config the «Подключение» tab was pointed at). Branding
/// the file `TrustTunnel_<username>.toml` (optionally country-prefixed) makes per-user
/// configs coexist on disk, which — together with the conditional-activation gate on the
/// frontend (R2/R3) — means a fresh install never replaces an existing, different config.
///
/// Country prefix (mirrors normalizeCountry in the reference): when `country` is
/// `Some(c)` and `c` is EXACTLY two ASCII letters, prefix `<UPPERCASE_CC>_`. Any other
/// value (None, empty, wrong length, non-alpha) yields NO prefix — defensive so a junk
/// country can never corrupt the path. (The reference also accepts 3-letter codes; we
/// only emit the 2-letter shape that the callers actually pass, and a 3-letter value
/// simply produces no prefix here — still a valid, safe filename.)
///
/// Path-traversal safety: the result is ONLY ever JOINED as a bare filename onto the
/// config dir by the caller; it is never interpolated into a path string.
/// `validate_vpn_username` refuses what is dangerous in a shell, and lets `/` and `:` through,
/// so this helper sees to the name of the file itself:
///   - a character Windows refuses in a file name, a separator among them, becomes `_`;
///   - empty / degenerate username (only dots, e.g. "" or "." or "..") → fall back to
///     the legacy `trusttunnel_client` stem so we never produce a hidden/dotfile or a
///     traversal token as the whole name (fallback file stays `trusttunnel_client.toml`,
///     unchanged, with NO TrustTunnel_ branding and NO country prefix);
///   - a Windows reserved device name (CON, PRN, AUX, NUL, COM1-9, LPT1-9, case-
///     insensitive) → suffix with `_` so the OS can actually create the file. With the
///     `TrustTunnel_` prefix the branded stem can never match a reserved name, but the
///     guard is kept defensively (it still applies to the degenerate fallback stem).
///
/// Returns the full filename including the `.toml` extension.
///
/// `pub(crate)`: also called by `ssh::server::server_config::fetch_server_config`
/// so an install-time deploy and a later Users-tab re-export both target the SAME
/// branded per-login file (UAT 2026-06-19 R1 — see onboarding.md). Keep the branding +
/// degenerate / Windows-reserved guards here as the single source of truth.
pub(crate) fn client_config_filename(username: &str, country: Option<&str>) -> String {
    const FALLBACK_STEM: &str = "trusttunnel_client";

    // Degenerate guard: empty, or a value made up only of dots ("." / ".." — which are
    // path tokens, not real names). A degenerate username keeps the legacy unbranded fallback (no TrustTunnel_ prefix,
    // no country) so the safe generic file is unchanged.
    let trimmed = username
        .trim()
        .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");
    let degenerate = trimmed.is_empty() || trimmed.chars().all(|c| c == '.');
    let mut stem = if degenerate {
        FALLBACK_STEM.to_string()
    } else {
        // Branded stem, mirroring the frontend buildConfigFileName: an optional
        // `<UPPERCASE_CC>_` prefix (only for an exactly-two-ASCII-letter country) in
        // front of `TrustTunnel_<username>`. Any other country value → no prefix, so a
        // bad/short/None value never corrupts the name.
        let prefix = match country {
            Some(c) if c.len() == 2 && c.chars().all(|ch| ch.is_ascii_alphabetic()) => {
                format!("{}_", c.to_ascii_uppercase())
            }
            _ => String::new(),
        };
        format!("{prefix}TrustTunnel_{trimmed}")
    };

    // Windows reserved device names cannot be used as a file stem regardless of
    // extension (`NUL.toml` still resolves to the NUL device). Compare case-insensitively
    // against the stem only; append `_` to disambiguate when matched.
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(&stem)) {
        stem.push('_');
    }

    format!("{stem}.toml")
}

/// Export client config from the endpoint binary and save it locally.
/// Returns the path to the saved config file.
///
/// `export_v6` is the verified IPv6 address of a dual-stack server (R-08): the profile then
/// carries `[IPv4 or domain, IPv6]` through the same builder the panel exports use.
async fn deploy_export_config(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    params: &SshParams,
    settings: &EndpointSettings,
    sudo: &str,
    export_v6: Option<std::net::Ipv6Addr>,
) -> Result<String, String> {
    emit_step(app, "export", "progress", "Generating client config...");

    // Use the endpoint's own export to get proper config with certificate PEM.
    // S-4: the first export address is interpolated unquoted into the `-a` shell arg.
    // settings.domain is already whitelist-validated by validate_endpoint_settings;
    // params.host (operator-typed SSH host) is NOT, so when it is used as the
    // address we whitelist-validate it first (CLAUDE.md SAFETY-01, whitelist-first).
    let first = if !settings.domain.is_empty() {
        settings.domain.clone()
    } else {
        validate_ssh_host(&params.host).map_err(|e| format!("SSH_EXPORT_INVALID_HOST|{e}"))?;
        params.host.clone()
    };
    // The port is a `u16` from the whitelist validator, never raw listen-address text.
    let port = validate_export_port(&settings.listen_address).map_err(|code| {
        emit_step(app, "export", "error", code);
        code.to_string()
    })?;

    let export_cmd = format!(
        "{program} -c '{user}' {args} --format toml 2>&1",
        program = crate::ssh::endpoint_command(sudo),
        user = settings.vpn_username,
        args = crate::ssh::server::server_config::export_address_args(&first, port, export_v6),
    );

    let (export_output, export_code) = exec_command_quiet(handle, &export_cmd).await?;

    if let Err(message) =
        crate::ssh::server::validate_config_export_result(&export_output, export_code)
    {
        emit_log(app, "error", "Client configuration export failed");
        emit_step(app, "export", "error", &message);
        return Err(message);
    }

    // Extract only the TOML part (skip warning lines starting with timestamp or empty lines before TOML)
    let endpoint_section: String = export_output
        .lines()
        .skip_while(|l| !l.starts_with('#') && !l.starts_with("hostname"))
        .collect::<Vec<_>>()
        .join("\n");

    // Wrap with client-side settings
    let client_toml =
        build_client_config(&endpoint_section, "Generated by TrustTunnel Setup Wizard");

    // The endpoint CLI exports the configured PEM through the confirmed SSH
    // connection. Preserve this authenticated source and keep verification on;
    // a failed public TLS probe must never create an unverified local profile.
    let client_toml = crate::ssh::server::apply_authenticated_export_policy(&client_toml, None)?;

    emit_log(
        app,
        "debug",
        "Generated client config with authenticated certificate policy",
    );
    emit_step(app, "export", "ok", "Config generated");

    // ── Save config locally (per-user data root, D-03 C) ──
    emit_step(app, "save", "progress", "Saving configuration...");

    let config_dir = user_data_dir();

    std::fs::create_dir_all(&config_dir).map_err(|e| format!("SSH_MKDIR_FAILED|{e}"))?;

    // UAT 2026-06-19 (R1): name the client config after the first user's login so a
    // re-install for a DIFFERENT user can never silently clobber an existing config.
    // The name uses the BRANDED `[<CC>_]TrustTunnel_<login>.toml` convention so the
    // on-disk active config equals the Save-As dialog default (the «Всё готово» path and
    // the file on disk match the branded Save-As name). We JOIN a BARE filename onto
    // config_dir (never interpolate into a path string): `client_config_filename` leaves no
    // separator in it, adds the empty/degenerate + Windows reserved-name guards and ignores a
    // malformed country. country_code is the best-effort GeoIP code threaded from the frontend
    // (None when unknown → no prefix). See memory/v3/screens/onboarding.md.
    // The same login on another server gets a file of its own.
    let client_config_path = crate::commands::manifest::wizard_profile_path(
        &config_dir,
        &client_config_filename(&settings.vpn_username, settings.country_code.as_deref()),
        &client_toml,
        &params.host,
    );
    // PP-1: the install-time client config carries the endpoint password — write it atomically so
    // a crash / power-loss mid-write can never leave the freshly-deployed config truncated.
    // G-39-50: the data folder is adopted into «Подключение» on every list, but the owner wants this
    // card only from «Добавить конфиг». Mark the file pending BEFORE it exists so adoption skips it.
    crate::commands::manifest::mark_wizard_pending(&config_dir, &client_config_path)
        .map_err(|e| format!("SSH_WRITE_CONFIG_FAILED|{e}"))?;
    crate::profile_store::write_new(&client_config_path, client_toml.as_bytes())
        .map_err(|e| format!("SSH_WRITE_CONFIG_FAILED|{e}"))?;

    let config_path_str = client_config_path.to_string_lossy().to_string();
    // D-29 / E-10: the progress line names the file only. The data folder is a path of the
    // user's account and stays out of the log; the caller still gets the full path.
    let saved_name = client_config_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    emit_log(app, "info", &format!("Config saved: {saved_name}"));
    emit_step(app, "save", "ok", "Configuration saved");

    Ok(config_path_str)
}

// ─── Main Deploy Function ──────────────────────────

/// Deploy (install + configure + start + export) TrustTunnel onto a server.
///
/// `overwrite_config` (round-3 LOW C, finding C): the ONLY frontend overwrite
/// surface. Default false → a fresh-install configure that REFUSES to silently
/// overwrite divergent vpn.toml/hosts.toml (it errors with SSH_CONFIG_DIVERGES so
/// the 05-03 recovery fork can offer "apply my settings"). The 05-03 action calls
/// `invoke("deploy_server", { ..., overwriteConfig: true })` to opt into rewriting
/// vpn.toml/hosts.toml. credentials.toml is NEVER overwritten regardless (D-02).
/// `deploy_configure` stays an INTERNAL stage fn — it is not a Tauri command.
/// WIZARD-06 / D-04: the install-time hardening gate, extracted as a pure fn so the
/// "provision only when the toggle is ON" contract is unit-testable without a live
/// `AppHandle`. Returns `(run_firewall, run_fail2ban)` straight from the deploy settings.
fn provision_plan(settings: &EndpointSettings) -> (bool, bool) {
    (settings.enable_firewall, settings.enable_fail2ban)
}

/// WIZARD-06 / D-04 (Open Q #1): port 80 stays open for the firewall ONLY on Let's-Encrypt
/// installs, where ACME HTTP-01 renewal needs it. Self-signed / operator-provided certs do
/// NOT renew over HTTP, so 80 stays closed. Pure fn so the derivation is unit-testable.
fn provision_keep_http_open(cert_type: &str) -> bool {
    cert_type == "letsencrypt"
}

/// D-25: the install runs the site step only when the user chose it AND the server gets a real
/// certificate for a real name. A flag that arrives with a self-signed or provided certificate, or
/// with no domain, is ignored here even though the wizard already keeps it off (T-39-56).
fn camouflage_should_run(settings: &EndpointSettings) -> bool {
    settings.camouflage_enabled
        && settings.cert_type == "letsencrypt"
        && !settings.domain.trim().is_empty()
}

/// The text a failed site step carries (D-14, T-39-57): a bare `CAMOUFLAGE_*`-style code and
/// nothing else. The pipeline reports `<CODE>|restored` after a rollback; the suffix and anything
/// that is not a plain code (a connection error naming a host or a path) are dropped, so no domain
/// or path reaches the step or the log.
fn camouflage_warn_code(raw: &str) -> String {
    let code = raw.split('|').next().unwrap_or("");
    let plain = !code.is_empty()
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if plain {
        code.to_string()
    } else {
        "CAMOUFLAGE_UNAVAILABLE".to_string()
    }
}

/// The install's reporter for the site pipeline: the deploy shows ONE `site` step, so the
/// pipeline's own sub-steps (preflight, upload, ...) produce no output here. It carries the
/// run's op id so the wizard's cancel or restart (a newer generation) stops the pipeline at its
/// next step boundary, through its normal rollback (CAM-WR-09).
struct DeployProgress {
    op_id: u64,
}

impl crate::ssh::server::server_camouflage::CamouflageProgress for DeployProgress {
    fn step(&self, _key: &str, _status: &str) {}

    fn cancelled(&self) -> bool {
        super::deploy_superseded(self.op_id)
    }
}

/// The session the export continues on after the site step. The pipeline restarts the endpoint and
/// can lose the connection while doing it; a dead session is replaced by one fresh connection so
/// a site problem can never take the export (and with it the VPN install) down. A failed
/// reconnect keeps the old session: the export then reports its own error as it always did.
async fn deploy_session_after_site(
    handle: client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    params: &SshParams,
) -> client::Handle<SshHandler> {
    match exec_command_quiet(&handle, "true").await {
        Err(error) if crate::ssh::server::server_camouflage::is_connection_error(&error) => {
            match crate::ssh::server::server_camouflage::reconnect_after_restart(app, params).await
            {
                Ok(fresh) => fresh,
                Err(_) => handle,
            }
        }
        _ => handle,
    }
}

/// R-08 / D-23, T-40-76 / T-40-79: the IPv6 address a profile may advertise, or `None`. Only a
/// server that was configured on `[::]:<port>` (and did not already fall back) is asked. The
/// address is returned only after the endpoint is seen listening dual-stack and accepting on both
/// loopback families, and, behind a restrictive `ip6tables` INPUT policy, after the tagged rules
/// for the VPN port exist. A listener that does not serve both families sends the install back to
/// `0.0.0.0:<port>`; a failed firewall opening only withholds the address. Silent by design
/// (D-23a, D-29): no step row, no log line, every command runs quiet. Nothing here touches the
/// other firewall tools, their settings files or an SSH rule (K9).
async fn deploy_confirm_dual_stack(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    sudo: &str,
    settings: &EndpointSettings,
    fell_back: bool,
) -> Option<std::net::Ipv6Addr> {
    use crate::ssh::server::server_ipv6 as v6;
    if fell_back || !settings.listen_address.starts_with("[::]:") {
        return None;
    }
    let port = validate_export_port(&settings.listen_address).ok()?;
    let probe = v6::probe_ipv6(app, handle).await.ok()?;
    let accepts = exec_command_quiet(handle, &v6::build_loopback_accept_check(port))
        .await
        .map(|(out, _)| v6::parse_loopback_accept(&out))
        .unwrap_or((false, false));
    let serving = probe.listener_dual_stack && accepts.0 && accepts.1;
    let ip6_open_ok = if serving && probe.firewall == v6::Ipv6Firewall::Ip6tablesRestrictive {
        exec_command_quiet(handle, &v6::build_ip6tables_open(sudo, port))
            .await
            .is_ok_and(|(out, _)| out.lines().any(|l| l.trim() == "IP6_OPEN_OK"))
    } else {
        false
    };
    let (export, fallback) = dual_stack_export_decision(
        probe.listener_dual_stack,
        accepts,
        probe.firewall,
        ip6_open_ok,
        probe.address,
    );
    if fallback {
        // The same checked fallback as the start step: verified rewrite, restart, `is-active`.
        // Nothing is exported either way, and nothing is shown or logged (D-29).
        let _ = deploy_try_ipv4_fallback(handle, sudo, port).await;
        return None;
    }
    export
}

pub async fn deploy_server(
    app: &tauri::AppHandle,
    params: SshParams,
    settings: EndpointSettings,
    overwrite_config: bool,
    // #22: the frontend's per-run generation. Stored as the active deploy op id so every
    // emit_step / emit_log below is stamped with it; the frontend drops any event whose
    // opId does not match the run it is currently showing — so a late event from a
    // cancelled run can never bleed into a fresh run's progress map.
    op_id: u64,
) -> Result<String, String> {
    // Layer 2 (06-uat): structural single-flight. Refuse a second deploy_server while one
    // is already running on this process, so two runs can NEVER race on the server. The
    // RAII guard releases the flag on every exit path (Ok / `?` / cancellation / panic).
    if DEPLOY_IN_FLIGHT
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_err()
    {
        return Err("SSH_DEPLOY_IN_PROGRESS|another install is already running".to_string());
    }
    let _in_flight = DeployInFlightGuard;

    // Mark THIS run as the active deploy generation before the first event is emitted.
    super::set_deploy_op_id(op_id);
    // ── Step 1: SSH Connect + Authenticate ──
    emit_step(app, "connect", "progress", "Connecting to server...");
    let mut handle = params
        .connect_with_app(app.clone())
        .await
        .inspect_err(|e| {
            emit_step(app, "connect", "error", e);
        })?;
    emit_step(app, "connect", "ok", "Connected to server");
    emit_step(app, "auth", "ok", "Authentication successful");

    // A reinstall stops the endpoint before it puts the new one in place.
    if let Err(code) = crate::ssh::restart::refuse_over_its_own_vpn(&handle, &params.host).await {
        emit_step(app, "check", "error", &code);
        return Err(code);
    }

    // ── Step 1.5: Pre-install snapshot (UN-2 / D-04) ──
    // This is the FIRST server-touch and MUST precede any apt/ufw mutation (Pitfall 3):
    // a snapshot taken after a change is worthless. The writer is first-install-only —
    // a re-install never overwrites the original pre-install truth. We hoist detect_sudo
    // here (env-check runs its own detection later) so the capture can read ufw status,
    // which needs sudo. NON-BLOCKING like Step 6.5 hardening: a capture hiccup must never
    // brick the install — on Err we emit a secret-free warn and continue. The snapshot
    // carries NO secret field, so nothing it captures can leak to the log (D-INV-2/D-29).
    let snapshot_sudo = detect_sudo(&handle, app).await;
    // Everything below reads and writes as root. Without a usable sudo the snapshot and the
    // certificate record would fail first, with a reason that says nothing of it.
    if let Err(code) = require_sudo(&handle, snapshot_sudo).await {
        emit_step(app, "check", "error", &code);
        return Err(code);
    }

    // 39-UAT G-39-18: the first server read after the connect, and it must come before the
    // snapshot (the first write) and before anything is unpacked into /opt/trusttunnel. An
    // unfinished site change keeps a saved copy of vpn.toml that its guard puts back over
    // whatever this install writes; refusing here, read-only, makes the wizard's
    // "server not changed" sentence true. The configure-stage guard stays for a change that
    // starts from elsewhere while the install runs. The step error carries only the code.
    if let Err(code) =
        crate::ssh::server::server_config::refuse_while_site_change_pending(&handle, snapshot_sudo)
            .await
    {
        emit_step(app, "check", "error", &code);
        return Err(code);
    }

    // 39-UAT G-39-33: a Let's Encrypt certificate that is already on a fresh server is not ours,
    // and the uninstall (the wizard's cancel rollback too) deletes the certificate of the install
    // domain. Record it now, read-only until this one append and before any other change, so
    // that delete step can leave it alone. Existing installs are skipped: their lineage is the
    // app's own. Fail closed: a record that cannot be written stops the install here, with the
    // server untouched, because an unrecorded certificate would be deleted later. The step error
    // carries only a code, never the domain.
    let (first_install_guard, _) = exec_command(
        &handle,
        app,
        &crate::ssh::server::snapshot::build_first_install_guard(snapshot_sudo),
    )
    .await
    .inspect_err(|e| emit_step(app, "check", "error", e))?;
    // 39-UAT G-39-38: one classification of the same guard answer. An unfinished install of this
    // app (pending snapshot, endpoint never enabled) is finished by the configure stage with the
    // wizard's current settings; a finished one keeps the no-clobber rule.
    let kind = crate::ssh::server::snapshot::classify_existing_install(&first_install_guard);
    if crate::ssh::server::snapshot::should_record_preexisting_cert(&first_install_guard) {
        if let Some(record) =
            crate::ssh::server::build_preexisting_cert_record(snapshot_sudo, &settings.domain)
        {
            let (_, record_code) = exec_command(&handle, app, &record)
                .await
                .inspect_err(|e| emit_step(app, "check", "error", e))?;
            if record_code != 0 {
                let code = format!("SSH_INSTALL_FAILED|{record_code}");
                emit_step(app, "check", "error", &code);
                return Err(code);
            }
        }
    }

    if let Err(e) =
        crate::ssh::server::snapshot::write_preinstall_snapshot(app, &handle, snapshot_sudo).await
    {
        emit_log(
            app,
            "warn",
            &format!("Pre-install snapshot skipped (non-fatal): {e}"),
        );
    }

    // ── Step 2: Check environment ──
    let sudo = deploy_check_env(&handle, app).await?;

    // ── Step 2.5: dual-stack listen address (D-23, D-23a, R-08) ──
    // Silent on purpose: a server without usable IPv6, a failed probe or an address the user
    // typed installs exactly as before, and nothing here is shown or logged (D-29: the address
    // never leaves the Rust side).
    let requested_listen = settings.listen_address.clone();
    let ipv6_probe = crate::ssh::server::server_ipv6::probe_ipv6(app, &handle)
        .await
        .ok();
    let existing_listen = exec_command_quiet(
        &handle,
        &crate::ssh::server::server_ipv6::build_listen_address_read(&sudo),
    )
    .await
    .ok()
    .map(|(out, _)| out);
    let settings = EndpointSettings {
        listen_address: resolve_wizard_listen_address(
            &requested_listen,
            ipv6_probe
                .as_ref()
                .is_some_and(crate::ssh::server::server_ipv6::ipv6_usable),
            existing_listen.as_deref(),
            configure_overwrites(overwrite_config, kind),
        ),
        ..settings
    };

    // ── Step 3: Update system packages ──
    deploy_update_packages(&handle, app, &sudo).await?;

    // Layer 3 (06-uat): bail at every stage boundary too, so a cancel that lands between
    // stages (not inside a long exec) also stops before the next destructive stage.
    if super::deploy_superseded(op_id) {
        return Err("SSH_DEPLOY_CANCELLED|superseded".to_string());
    }

    // ── Step 4: Install TrustTunnel Endpoint ──
    deploy_install_binary(&handle, app, &sudo).await?;

    if super::deploy_superseded(op_id) {
        return Err("SSH_DEPLOY_CANCELLED|superseded".to_string());
    }

    // ── Step 5: Create config files + TLS certs ──
    // No-clobber + divergence-aware (D-02); overwrite_config carried from the
    // frontend deploy_server command (the only overwrite surface, round-3 LOW C).
    deploy_configure(&handle, app, &settings, &sudo, overwrite_config, kind).await?;

    if super::deploy_superseded(op_id) {
        return Err("SSH_DEPLOY_CANCELLED|superseded".to_string());
    }

    // ── Step 5.5: journald defaults (D-12), before the service start so the per-unit limit applies from this start ──
    // Install and repair both run here. NON-blocking by design (E-10): the step is bounded by a
    // timeout and reports its own outcome in the deploy log, so its result is dropped.
    let _ = crate::ssh::server::server_journal::apply_journal_defaults(app, &handle, &sudo).await;
    // D-18: the fresh unit replaces the old one, so the verbose journal drop-in built from the old
    // ExecStart is removed (journal off) rather than left pointing at it. Never fails the install.
    let _ =
        crate::ssh::server::server_journal::reset_loglevel_for_repair(app, &handle, &sudo).await;

    // ── Step 6: Start systemd service ──
    let ipv4_fallback = ipv4_fallback_port(&requested_listen, &settings.listen_address);
    let fell_back = deploy_start_service(&handle, app, &settings, &sudo, ipv4_fallback).await?;

    // A cancel that lands here must stop BEFORE we touch the firewall (Pitfall 5) — mirror
    // the existing stage-boundary bails so provisioning never runs on a superseded run.
    if super::deploy_superseded(op_id) {
        return Err("SSH_DEPLOY_CANCELLED|superseded".to_string());
    }

    // ── Step 6.5: Optional server hardening (WIZARD-06 / D-04) ──
    // Reuse the EXISTING lockout-safe install_firewall / install_fail2ban on the already-open
    // handle (D-01). D-02: provisioning routes ONLY through install_firewall, which opens the
    // SSH port BEFORE `ufw --force enable` and tags rules — we NEVER add a bare `ufw enable`.
    // D-04: a firewall/fail2ban hiccup must NEVER brick the install — the protocol still works
    // even if hardening failed, so these calls are NON-blocking: on Err we emit a friendly
    // warn step + a secret-free skip log and CONTINUE to export. No `?`-propagation here.
    //
    // keep_http_open: port 80 must stay open ONLY on Let's-Encrypt installs (ACME HTTP-01
    // renewal). The configure stage already tagged 80/443 with trusttunnel-acme/trusttunnel-tls,
    // so install_firewall only ADDS the SSH-port + VPN-port allow rules (Open Q #1 resolved).
    let (run_firewall, run_fail2ban) = provision_plan(&settings);
    let keep_http_open = provision_keep_http_open(&settings.cert_type);
    if run_firewall || run_fail2ban {
        // post-UAT: surface a dedicated "security" PROGRESS step so the wizard never
        // shows a silent gap between "service" and "export" while apt installs
        // ufw/fail2ban (tens of seconds over SSH). Before this, install_firewall /
        // install_fail2ban emitted "security" events but "security" was absent from the
        // frontend STEPS_ORDER, so the progress map sat at "service" done → "тишина".
        emit_step(
            app,
            "security",
            "progress",
            "Setting up server protection...",
        );
        let mut provision_failed = false;
        if run_firewall {
            if let Err(e) = install_firewall(app, &handle, params.port, keep_http_open).await {
                provision_failed = true;
                // Secret-free: interpolates only the error `e`; routed through emit_log's
                // logging::sanitize seam (D-29) like every other deploy log line.
                emit_log(app, "warn", &format!("firewall provision skipped: {e}"));
            }
        }
        if run_fail2ban {
            // Blocker 3 (30.1 milestone review): the jail must watch the port THIS deploy
            // is talking to, not the `ssh` service alias (= 22). Same `params.port` the
            // firewall call one line above already threads through.
            if let Err(e) = install_fail2ban(app, &handle, params.port).await {
                provision_failed = true;
                emit_log(app, "warn", &format!("fail2ban provision skipped: {e}"));
            }
        }
        // Deterministic FINAL status: a later sub-step's "ok" must not mask an earlier
        // failure, and an internal "error" emit must not leave the step looking fatal.
        // NON-blocking either way — we always continue to export (D-04): a hardening
        // hiccup never bricks the install, it just shows a warn on the step.
        if provision_failed {
            emit_step(app, "security", "warn", "SECURITY_PROVISION_PARTIAL");
        } else {
            emit_step(app, "security", "ok", "Server protection configured");
        }
    }
    // Neither toggle on → emit NOTHING for "security". The wizard hides the step
    // entirely when both toggles are off (DeployingStep filters STEPS_ORDER on
    // enableFirewall/enableFail2ban), so a phantom «Защита сервера ✓» never shows
    // when no protection was actually installed (post-UAT — visually misleading).

    // ── Step 6.7: Optional site for strangers (CAM-02, D-14, D-25) ──
    // Runs only after the VPN is up and hardened, for a Let's Encrypt install with a domain (the
    // server-side check, whatever the wizard sent). NON-blocking like the hardening above: the
    // pipeline undoes its own changes when it fails, so a site problem ends as a warn on the
    // `site` step carrying the error code and the install goes on to export. Nothing here names
    // the domain. Both the warn and the success are one step; the pipeline's own sub-steps stay
    // silent. An existing hand-made site is never replaced by an install (the flag is false).
    if super::deploy_superseded(op_id) {
        return Err("SSH_DEPLOY_CANCELLED|superseded".to_string());
    }
    if camouflage_should_run(&settings) {
        emit_step(app, "site", "progress", "");
        // The same per-server lock the panel takes (CAM-WR-05): a site action already running
        // on this server turns the step into a `CAMOUFLAGE_BUSY` warning and the install goes on.
        //
        // R2-CAM-IN-01: `emit_step` stamps the CURRENT run id, so the final step of a run that was
        // cancelled or replaced is not emitted at all; it would be shown as the replacing run's
        // own `site` warning. The cancel check right after this block ends the run.
        match crate::ssh::server::server_camouflage::acquire_site_lock(&params.host, params.port) {
            Err(error) => {
                if !super::deploy_superseded(op_id) {
                    emit_step(app, "site", "warn", &camouflage_warn_code(&error));
                }
            }
            Ok(_site_lock) => match crate::ssh::server::server_camouflage::camouflage_enable_inner(
                app,
                &handle,
                &params,
                &sudo,
                &DeployProgress { op_id },
                false,
            )
            .await
            {
                Ok(_) => {
                    if !super::deploy_superseded(op_id) {
                        emit_step(app, "site", "ok", "");
                    }
                }
                Err(error) => {
                    if !super::deploy_superseded(op_id) {
                        emit_step(app, "site", "warn", &camouflage_warn_code(&error));
                    }
                }
            },
        }
        handle = deploy_session_after_site(handle, app, &params).await;
        // A cancel that stopped the pipeline ends the run here; the rollback already ran.
        if super::deploy_superseded(op_id) {
            return Err("SSH_DEPLOY_CANCELLED|superseded".to_string());
        }
    }

    // ── Step 7: Export client config + save locally ──
    let export_v6 = deploy_confirm_dual_stack(&handle, app, &sudo, &settings, fell_back).await;
    let config_path_str =
        deploy_export_config(&handle, app, &params, &settings, &sudo, export_v6).await?;

    // WR-5 (Phase-18 re-review): the deploy fully succeeded — promote the pending pre-install
    // snapshot to the authoritative path now (first-install-only, fail-safe). Every `?` step
    // above already returned on failure, so an abandoned/failed deploy never reaches here and
    // its pending capture never becomes the authoritative "pre-install truth".
    crate::ssh::server::snapshot::promote_preinstall_snapshot(app, &handle, &sudo)
        .await
        .ok();

    // ── Disconnect ──
    handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();

    emit_step(
        app,
        "done",
        "ok",
        "All done! Server configured and running.",
    );

    Ok(config_path_str)
}

pub async fn diagnose_server(app: &tauri::AppHandle, params: SshParams) -> Result<String, String> {
    let handle = params.connect_with_app(app.clone()).await?;

    let mut report = String::new();

    // Service status
    let (status, _) = exec_command(&handle, app, "systemctl is-active trusttunnel 2>&1")
        .await
        .unwrap_or(("unknown".into(), -1));
    report.push_str(&format!("Service status: {}\n", status.trim()));

    // Journal logs
    let (journal, _) = exec_command(
        &handle,
        app,
        "journalctl -u trusttunnel --no-pager -n 30 2>&1",
    )
    .await
    .unwrap_or(("no logs".into(), -1));
    report.push_str(&format!("\n=== Journal (last 30 lines) ===\n{journal}\n"));

    // Port check
    let (ports, _) = exec_command(&handle, app, "ss -tlnp 2>&1 | head -20")
        .await
        .unwrap_or(("unknown".into(), -1));
    report.push_str(&format!("\n=== Listening ports ===\n{ports}\n"));

    // Config files
    let (ls, _) = exec_command(
        &handle,
        app,
        &format!("ls -la {dir}/ 2>&1", dir = ENDPOINT_DIR),
    )
    .await
    .unwrap_or(("unknown".into(), -1));
    report.push_str(&format!("\n=== {dir}/ ===\n{ls}\n", dir = ENDPOINT_DIR));

    // Service file
    let (svc, _) = exec_command(
        &handle,
        app,
        "cat /etc/systemd/system/trusttunnel.service 2>&1",
    )
    .await
    .unwrap_or(("unknown".into(), -1));
    report.push_str(&format!("\n=== Service file ===\n{svc}\n"));

    // vpn.toml
    let (vpn_cfg, _) = exec_command(
        &handle,
        app,
        &format!("cat {cfg} 2>&1", cfg = ENDPOINT_CONFIG),
    )
    .await
    .unwrap_or(("not found".into(), -1));
    report.push_str(&format!("\n=== vpn.toml ===\n{vpn_cfg}\n"));

    // hosts.toml
    let (hosts_cfg, _) = exec_command(
        &handle,
        app,
        &format!("cat {dir}/hosts.toml 2>&1", dir = ENDPOINT_DIR),
    )
    .await
    .unwrap_or(("not found".into(), -1));
    report.push_str(&format!("\n=== hosts.toml ===\n{hosts_cfg}\n"));

    // Certs
    let (certs, _) = exec_command(
        &handle,
        app,
        &format!("ls -la {dir}/certs/ 2>&1", dir = ENDPOINT_DIR),
    )
    .await
    .unwrap_or(("not found".into(), -1));
    report.push_str(&format!("\n=== Certs ===\n{certs}\n"));

    handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();

    Ok(report)
}

// ═══════════════════════════════════════════════════════════════
//   Tests
// ═══════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    /// D-11 (SRV-08): the live-branch git ref prefix, assembled from fragments so this
    /// module's own source never spells it out contiguously — `no_source_file_fetches_from_a_live_branch`
    /// below scans every `.rs` file under `src/`, INCLUDING this one, and the full prefix
    /// written out here would make the guard flag its own test module.
    const LIVE_BRANCH: &str = concat!("refs/", "heads/");

    fn test_settings() -> EndpointSettings {
        EndpointSettings {
            listen_address: "0.0.0.0:443".to_string(),
            vpn_username: "testuser".to_string(),
            vpn_password: "testpass".to_string(),
            cert_type: "selfsigned".to_string(),
            domain: "example.com".to_string(),
            email: "test@example.com".to_string(),
            cert_chain_path: String::new(),
            cert_key_path: String::new(),
            auth_failure_status_code: 407,
            non_connect_auth_failure_status_code: None,
            country_code: None,
            // WIZARD-06 / D-01: default ON, mirroring the serde default_true. Tests that
            // need the OFF case override these explicitly.
            enable_firewall: true,
            enable_fail2ban: true,
            camouflage_enabled: false,
        }
    }

    // ─── WIZARD-06 / D-04: install-time hardening provision contract ──────────

    /// D-04 gate: the Step 6.5 provision block calls install_firewall only when
    /// `enable_firewall` is ON and install_fail2ban only when `enable_fail2ban` is ON,
    /// each independently. `provision_plan` is the pure seam that the live block reads,
    /// so testing it pins ON→called / OFF→skipped without a live AppHandle.
    #[test]
    fn provision_plan_gates_each_toggle_independently() {
        let mut s = test_settings();

        s.enable_firewall = true;
        s.enable_fail2ban = true;
        assert_eq!(
            provision_plan(&s),
            (true, true),
            "both ON → both provisioned"
        );

        s.enable_firewall = false;
        s.enable_fail2ban = false;
        assert_eq!(
            provision_plan(&s),
            (false, false),
            "both OFF → both skipped"
        );

        // Independence: firewall ON, fail2ban OFF must not couple.
        s.enable_firewall = true;
        s.enable_fail2ban = false;
        assert_eq!(provision_plan(&s), (true, false), "toggles are independent");
    }

    /// D-04 / Open Q #1: keep_http_open is true ONLY for Let's-Encrypt installs (ACME
    /// HTTP-01 renewal needs port 80). Self-signed / operator-provided certs do not renew
    /// over HTTP, so 80 stays closed.
    #[test]
    fn provision_keep_http_open_only_for_letsencrypt() {
        assert!(
            provision_keep_http_open("letsencrypt"),
            "letsencrypt keeps port 80 open"
        );
        assert!(
            !provision_keep_http_open("selfsigned"),
            "selfsigned does not keep 80 open"
        );
        assert!(
            !provision_keep_http_open("provided"),
            "provided cert does not keep 80 open"
        );
    }

    /// SAFETY-02 / D-29 spy: the Step 6.5 provision skip-log lines must never carry a
    /// secret. The live block interpolates ONLY the provisioning error `e` (a ufw/fail2ban
    /// command failure — never a credential) and emits via `emit_log`, which routes through
    /// `crate::logging::sanitize` (the SAME seam every deploy log line uses). This pins two
    /// things: (1) the templates themselves name no credential field, and (2) if a streamed
    /// `password = "…"` assignment line ever rode along in the error, the sanitize seam
    /// redacts it before it reaches either sink.
    #[test]
    fn provision_skip_logs_are_secret_free() {
        // (1) The format templates carry only the error `e` — no secret field name.
        let benign_err = "Unit ufw.service could not be found";
        let firewall_line = format!("firewall provision skipped: {benign_err}");
        let fail2ban_line = format!("fail2ban provision skipped: {benign_err}");
        for line in [&firewall_line, &fail2ban_line] {
            assert!(
                !line.to_lowercase().contains("password"),
                "template must not name a secret: {line}"
            );
            assert!(
                !line.contains("vpn_password"),
                "template must not name a credential field: {line}"
            );
        }

        // (2) Should a `password = "…"` assignment line ever be carried in the error and
        // streamed through emit_log, the sanitize seam redacts it (D-29). Model the real
        // streamed case: the assignment is its own line, exactly as cat'd config arrives.
        let secret = "S3cr3tP@ss";
        let streamed = format!("fail2ban provision skipped: failure\npassword = \"{secret}\"");
        let sanitized = crate::logging::sanitize(&streamed);
        assert!(
            !sanitized.contains(secret),
            "sanitize seam must redact a streamed password line in a provision log: {sanitized}"
        );
    }

    // ─── R1: client config filename derived from the first-user login ──────────
    // The output mirrors the frontend buildConfigFileName(username, country) so the
    // on-disk active config equals the branded Save-As default.
    #[test]
    fn client_config_filename_uses_branded_username() {
        // Normal logins map to the branded `TrustTunnel_<username>.toml` (no country).
        assert_eq!(
            client_config_filename("alice", None),
            "TrustTunnel_alice.toml"
        );
        assert_eq!(
            client_config_filename("user-name_01", None),
            "TrustTunnel_user-name_01.toml"
        );
        assert_eq!(
            client_config_filename("user@example.com", None),
            "TrustTunnel_user@example.com.toml"
        );
    }

    #[test]
    fn client_config_filename_prefixes_valid_country() {
        // A valid 2-letter country code is UPPERCASED and prefixed:
        // `<CC>_TrustTunnel_<username>.toml`.
        assert_eq!(
            client_config_filename("alice", Some("DE")),
            "DE_TrustTunnel_alice.toml"
        );
        // Lowercase is normalized to uppercase (mirrors normalizeCountry).
        assert_eq!(
            client_config_filename("alice", Some("de")),
            "DE_TrustTunnel_alice.toml"
        );
    }

    #[test]
    fn client_config_filename_ignores_bad_country() {
        // Any non-2-ASCII-letter country yields NO prefix — a junk value must never
        // corrupt the name. (None already covered above.)
        assert_eq!(
            client_config_filename("alice", Some("bad")),
            "TrustTunnel_alice.toml"
        );
        assert_eq!(
            client_config_filename("alice", Some("")),
            "TrustTunnel_alice.toml"
        );
        // Wrong length / non-alpha shapes all fall through to no prefix.
        assert_eq!(
            client_config_filename("alice", Some("D")),
            "TrustTunnel_alice.toml"
        );
        assert_eq!(
            client_config_filename("alice", Some("D1")),
            "TrustTunnel_alice.toml"
        );
    }

    #[test]
    fn client_config_filename_falls_back_when_degenerate() {
        // Empty / whitespace / all-dots stems must NOT become a hidden dotfile or a
        // path-traversal token — fall back to the legacy UNBRANDED stem instead (no
        // TrustTunnel_ prefix, no country), so the safe generic file is unchanged.
        assert_eq!(client_config_filename("", None), "trusttunnel_client.toml");
        assert_eq!(
            client_config_filename("   ", None),
            "trusttunnel_client.toml"
        );
        assert_eq!(client_config_filename(".", None), "trusttunnel_client.toml");
        assert_eq!(
            client_config_filename("..", None),
            "trusttunnel_client.toml"
        );
        assert_eq!(
            client_config_filename("...", None),
            "trusttunnel_client.toml"
        );
        // Even with a valid country, a degenerate username keeps the unbranded fallback.
        assert_eq!(
            client_config_filename("", Some("DE")),
            "trusttunnel_client.toml"
        );
    }

    #[test]
    fn a_path_from_the_wizard_is_one_word_for_the_shell() {
        assert_eq!(
            quoted_server_path("/etc/my certs/a.pem"),
            "'/etc/my certs/a.pem'"
        );
        assert_eq!(quoted_server_path("~/my certs/a.pem"), "~/'my certs/a.pem'");
    }

    #[test]
    fn client_config_filename_never_traverses() {
        // The OUTPUT is a single filename the caller joins onto the config dir — it must
        // contain no separator and no parent-dir token as the whole stem.
        assert_eq!(
            client_config_filename(r"a/../..\b:c*", None),
            "TrustTunnel_a_.._.._b_c_.toml"
        );
        let f = client_config_filename("alice", None);
        assert!(
            !f.contains('/') && !f.contains('\\'),
            "filename must not contain a separator"
        );
        assert!(f.ends_with(".toml"));
        let g = client_config_filename("alice", Some("DE"));
        assert!(
            !g.contains('/') && !g.contains('\\'),
            "filename must not contain a separator"
        );
        assert!(g.ends_with(".toml"));
    }

    #[test]
    fn client_config_filename_guards_windows_reserved_names() {
        // The `TrustTunnel_` prefix means a branded stem can never equal a reserved
        // device name, so reserved usernames now produce the safe branded form (no `_`
        // suffix is needed — the stem is `TrustTunnel_CON`, not `CON`).
        assert_eq!(client_config_filename("CON", None), "TrustTunnel_CON.toml");
        assert_eq!(client_config_filename("nul", None), "TrustTunnel_nul.toml");
        assert_eq!(
            client_config_filename("Com1", None),
            "TrustTunnel_Com1.toml"
        );
        assert_eq!(
            client_config_filename("LPT9", None),
            "TrustTunnel_LPT9.toml"
        );
        // A username that merely CONTAINS a reserved word is likewise just branded.
        assert_eq!(
            client_config_filename("console", None),
            "TrustTunnel_console.toml"
        );
        assert_eq!(
            client_config_filename("connor", None),
            "TrustTunnel_connor.toml"
        );
    }

    #[test]
    fn test_backslash_escaping() {
        let mut settings = test_settings();
        settings.vpn_username = r"domain\user".to_string();
        settings.vpn_password = r"pass\word".to_string();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains(r"domain\\user"),
            "username backslash not escaped"
        );
        assert!(
            output.contains(r"pass\\word"),
            "password backslash not escaped"
        );
    }

    #[test]
    fn test_heredoc_uses_quoted_dynamic_delimiter() {
        // WR-04 / finding J: the credentials heredoc delimiter is now a
        // dynamically-generated UUID (CREDS_EOF_<uuid>), still single-quoted so the
        // writing shell performs no expansion. The static "CREDS_EOF" must be gone.
        let settings = test_settings();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains("<< 'CREDS_EOF_"),
            "credentials heredoc delimiter not a quoted dynamic delimiter"
        );
        // The bare static delimiter must NOT appear (every write uses a uuid suffix).
        assert!(
            !output.contains("<< 'CREDS_EOF'"),
            "static CREDS_EOF delimiter must be replaced by a dynamic one"
        );
    }

    #[test]
    fn test_letsencrypt_cert_type() {
        let mut settings = test_settings();
        settings.cert_type = "letsencrypt".to_string();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(output.contains("certbot"), "letsencrypt should use certbot");
    }

    // New self-signed certificates include SAN and purpose extensions for
    // interoperable verification. Older CN-only certificates are still passed
    // to the native verifier, which retains its existing CN compatibility.
    #[test]
    fn sec01_selfsigned_cert_carries_what_a_verifier_reads() {
        let settings = test_settings();
        let output = build_configure_commands(&settings, "sudo ", false, false);

        assert!(
            output.contains("subjectAltName=DNS:"),
            "new certificates should include SAN for interoperable verification\n{output}"
        );
        assert!(
            output.contains("extendedKeyUsage=serverAuth"),
            "no serverAuth EKU: strict verifiers reject the cert for TLS server use\n{output}"
        );
        assert!(
            output.contains("basicConstraints=critical,CA:TRUE"),
            "not a CA: a self-signed leaf must be its own trust anchor to be pinnable\n{output}"
        );
        assert!(
            output.contains("keyUsage=critical,digitalSignature,keyCertSign"),
            "keyCertSign missing: the cert cannot act as its own issuer\n{output}"
        );
    }

    #[test]
    fn test_selfsigned_cert_type() {
        let settings = test_settings();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains("openssl req"),
            "selfsigned should use openssl"
        );
    }

    /// The links of the users carry the certificate, so a second setup makes another one only when
    /// the one that is there does not fit.
    #[test]
    fn a_fitting_self_signed_certificate_stays_on_a_second_setup() {
        let Some(h) = crate::ssh::server::script_harness::ScriptHarness::new() else {
            return;
        };
        // What the server's openssl answers. The harness takes the subject `/CN=` for a path.
        let openssl = |left: &str, names: &str, issuer: &str, key: &str| {
            format!(
                r#"
openssl() {{
  case "$*" in
    'req '*) echo MADE_ANEW ;;
    *-checkend*) [ '{left}' = yes ] ;;
    *-text) printf 'X509v3 Subject Alternative Name: \n    %s\n' '{names}' ;;
    *-subject_hash) echo 1a2b3c4d ;;
    *-issuer_hash) echo '{issuer}' ;;
    *-pubkey) echo 'first key' ;;
    'pkey '*) echo '{key}' ;;
  esac
}}
{}"#,
                build_self_signed("sudo ", "vpn.example.com").replace("'/CN=", "'CN=")
            )
        };
        let name = "DNS:vpn.example.com";
        for (left, names, issuer, key, stays) in [
            ("yes", name, "1a2b3c4d", "first key", true),
            (
                "yes",
                "DNS:www.example.com, DNS:vpn.example.com",
                "1a2b3c4d",
                "first key",
                true,
            ),
            ("no", name, "1a2b3c4d", "first key", false),
            (
                "yes",
                "DNS:old.vpn.example.com",
                "1a2b3c4d",
                "first key",
                false,
            ),
            ("yes", name, "5e6f7a8b", "first key", false),
            ("yes", name, "1a2b3c4d", "second key", false),
        ] {
            let run = h.run(&openssl(left, names, issuer, key));
            assert_eq!(run.status, 0, "{run:?}");
            assert_ne!(
                run.printed("MADE_ANEW"),
                stays,
                "{left} {names} {issuer} {key}: {run:?}"
            );
        }
    }

    #[test]
    fn test_install_command_records_deploy_pgid() {
        // 05-UAT 2026-06-09 — the install stage records its process group to
        // /tmp/tt_deploy.pid so a cancel can stop exactly THIS deploy (never the
        // system's own apt / unattended-upgrades). Spaces from `ps -o pgid=` are
        // stripped with `tr -dc 0-9`.
        let cmd = build_install_command("sudo ");
        assert!(
            cmd.contains("/tmp/tt_deploy.pid"),
            "install cmd must record the deploy PGID"
        );
        assert!(
            cmd.contains("ps -o pgid= -p $$"),
            "PGID is taken from the stage's own $$"
        );
    }

    #[test]
    fn test_configure_command_records_deploy_pgid() {
        // The configure stage (cert step) must also record its PGID so a cancel
        // during certbot can stop it.
        let settings = test_settings();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains("/tmp/tt_deploy.pid"),
            "configure cmd must record the deploy PGID"
        );
    }

    #[test]
    fn test_configure_command_has_install_dir_guard() {
        // 06-uat cancel→reinstall race: configure must fail FAST with a clear marker if
        // the install dir vanished mid-run (a racing uninstall rollback removed it),
        // instead of silently recreating a half-dir and producing the confusing
        // "configure before install" interleaved log.
        let settings = test_settings();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains("[ -d /opt/trusttunnel ]"),
            "configure must guard on the install dir existing"
        );
        assert!(
            output.contains("SSH_INSTALL_DIR_MISSING"),
            "configure must emit the classified marker when the dir is gone"
        );
        // The guard must come BEFORE the first config-file write so a missing dir aborts
        // before any half-write. Anchor on the rules.toml write (a stable, unambiguous
        // string that never appears in a comment).
        let guard_at = output.find("SSH_INSTALL_DIR_MISSING").unwrap();
        let first_write = output.find("rules.toml").unwrap();
        assert!(
            guard_at < first_write,
            "dir guard must precede the first config write"
        );
    }

    #[test]
    fn test_deploy_single_flight_guard_blocks_second_run() {
        use std::sync::atomic::Ordering::SeqCst;
        // Start clean (no other --lib test runs a real deploy_server).
        DEPLOY_IN_FLIGHT.store(false, SeqCst);

        // First acquire succeeds.
        assert!(
            DEPLOY_IN_FLIGHT
                .compare_exchange(false, true, SeqCst, SeqCst)
                .is_ok(),
            "first deploy acquires the single-flight guard"
        );
        {
            let _g = DeployInFlightGuard;
            // A concurrent second acquire is refused while the first holds it.
            assert!(
                DEPLOY_IN_FLIGHT
                    .compare_exchange(false, true, SeqCst, SeqCst)
                    .is_err(),
                "second deploy is refused while one is in flight"
            );
        } // guard drops here → flag cleared
        assert!(
            !DEPLOY_IN_FLIGHT.load(SeqCst),
            "the RAII guard releases the flag on drop (every exit path)"
        );
        // After release a fresh deploy can acquire again.
        assert!(
            DEPLOY_IN_FLIGHT
                .compare_exchange(false, true, SeqCst, SeqCst)
                .is_ok(),
            "a new deploy acquires after the prior one released"
        );
        DEPLOY_IN_FLIGHT.store(false, SeqCst); // leave clean
    }

    #[tokio::test]
    async fn test_await_deploy_idle_returns_immediately_when_idle() {
        use std::sync::atomic::Ordering::SeqCst;
        DEPLOY_IN_FLIGHT.store(false, SeqCst);
        // Must not hang when no deploy is running (uninstall's normal path).
        await_deploy_idle(1000).await;
        assert!(!DEPLOY_IN_FLIGHT.load(SeqCst));
    }

    #[test]
    fn test_letsencrypt_hosts_toml_points_at_live_symlink() {
        // CONF-C-01: LE hosts.toml must reference certbot's live/ symlink, not
        // a local certs/ copy — so renewal-time symlink rotation is served after
        // a graceful reload with no cp step.
        let mut settings = test_settings();
        settings.cert_type = "letsencrypt".to_string();
        settings.domain = "vpn.example.com".to_string();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains("/etc/letsencrypt/live/vpn.example.com/fullchain.pem"),
            "LE hosts.toml should point cert_chain at the live/ symlink"
        );
        assert!(
            output.contains("/etc/letsencrypt/live/vpn.example.com/privkey.pem"),
            "LE hosts.toml should point private_key at the live/ symlink"
        );
        // The LE path must NOT keep a local cp of the cert into certs/.
        assert!(
            !output.contains("cp /etc/letsencrypt/live/vpn.example.com/fullchain.pem"),
            "LE path should not cp cert into local certs/ (CONF-C-01)"
        );
    }

    #[test]
    fn test_selfsigned_hosts_toml_keeps_local_certs() {
        // Self-signed has no live/ dir — must keep the local certs/ paths.
        let settings = test_settings(); // cert_type = selfsigned
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains("cert_chain_path = \"certs/cert.pem\""),
            "self-signed hosts.toml should keep local certs/cert.pem"
        );
        assert!(
            output.contains("private_key_path = \"certs/key.pem\""),
            "self-signed hosts.toml should keep local certs/key.pem"
        );
        assert!(
            !output.contains("/etc/letsencrypt/live/"),
            "self-signed must not reference the LE live/ symlink"
        );
    }

    #[test]
    fn test_letsencrypt_renew_hook_reloads_not_restarts() {
        // CONF-H-03: the auto-renewal deploy-hook must issue a graceful reload
        // (SIGHUP), never a restart that drops active VPN sessions.
        let mut settings = test_settings();
        settings.cert_type = "letsencrypt".to_string();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(output.contains(&build_renewal_helper("sudo ")));
        assert!(output.contains(&build_renewal_hook("sudo ")));
        assert!(
            !output.contains("systemctl restart trusttunnel")
                && !renewal_helper().contains("systemctl restart"),
            "renew deploy-hook must not restart (drops sessions)"
        );
        // The job renews the certificates of other sites on this server as well: a hook on its
        // command line would be saved over the one each of them has.
        let renewal = renewal_helper()
            .lines()
            .find(|line| line.starts_with("certbot"))
            .map(str::to_string);
        assert_eq!(renewal.as_deref(), Some("certbot renew --quiet || true"));
    }

    /// Port 80 is closed again when the job opened it, also after a run that was cut off. A rule of
    /// the wizard or of the administrator stays. The panel reads the same lines in Rust.
    #[test]
    fn the_renewal_opens_port_80_only_where_no_rule_settles_it() {
        const BOTH: Option<&str> = Some("80/tcp");
        const IPV4_ALONE: Option<&str> = Some("proto tcp from 0.0.0.0/0 to any port 80");
        for (rules, opens) in [
            ("", BOTH),
            (
                "80/tcp  ALLOW  Anywhere  # trusttunnel-cert-renewal\n\
                 80/tcp (v6)  ALLOW  Anywhere (v6)  # trusttunnel-cert-renewal\n",
                BOTH,
            ),
            ("80/tcp  ALLOW  Anywhere  # trusttunnel-acme\n", None),
            ("80/tcp  ALLOW  Anywhere\n", None),
            ("80  LIMIT  Anywhere\n", None),
            // Refused on purpose: `ufw allow` would take the place of that rule.
            ("80/tcp  DENY  Anywhere\n", None),
            ("80  REJECT  Anywhere  # no web here\n", None),
            // None of these lets a certificate authority in over IPv4.
            ("80/tcp  ALLOW OUT  Anywhere\n", BOTH),
            ("80/tcp  ALLOW  203.0.113.7\n", BOTH),
            ("8080/tcp  ALLOW  Anywhere\n80/udp  ALLOW  Anywhere\n", BOTH),
            // Nor do these, and a rule for both families would write over them.
            ("80/tcp (v6)  ALLOW  Anywhere (v6)\n", IPV4_ALONE),
            (
                "80/tcp (v6)  DENY  Anywhere (v6)  # no web here\n",
                IPV4_ALONE,
            ),
        ] {
            let status = format!("Status: active\n\n22/tcp  ALLOW  Anywhere\n{rules}");
            check_the_renewal(&status, opens);
        }
        check_the_renewal("Status: inactive\n", None);
    }

    fn check_the_renewal(status: &str, opens: Option<&str>) {
        use crate::ssh::server::{rule_to_open_port_80, script_harness::ScriptHarness};
        assert_eq!(rule_to_open_port_80(status), opens, "{status}");
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.set_ufw_status(status);
        // The harness shows its scripts no other tools than its own.
        let job = renewal_helper().replace(&format!("export PATH={RENEWAL_PATH}\n"), "");
        let out = h.run(&job);
        assert!(out.called("certbot renew --quiet"), "{status}\n{out:?}");
        let calls: Vec<String> = out
            .calls
            .iter()
            .filter(|call| call.starts_with("ufw ") && !call.starts_with("ufw status"))
            .cloned()
            .collect();
        let wanted = opens.map_or_else(Vec::new, |rule| {
            vec![
                format!("ufw allow {rule} comment {RENEWAL_RULE_TAG}"),
                format!("ufw --force delete allow {rule}"),
            ]
        });
        assert_eq!(calls, wanted, "{status}\n{out:?}");
    }

    /// cron starts the job with `/usr/bin:/bin`, and a certbot that only the login finds is none
    /// for the job either.
    #[test]
    fn the_renewal_job_finds_the_tools_that_cron_does_not_show_it() {
        let helper = renewal_helper();
        let path = helper.find("export PATH=").expect("a PATH of its own");
        assert!(path < helper.find("ufw").unwrap());
        for place in ["/usr/sbin", "/usr/local/bin", "/snap/bin"] {
            assert!(RENEWAL_PATH.split(':').any(|p| p == place), "{place}");
        }
        let mut settings = test_settings();
        settings.cert_type = "letsencrypt".to_string();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert_eq!(output.matches("sudo sh -c 'command -v certbot'").count(), 2);
        assert_eq!(output.matches("command -v certbot").count(), 2);
    }

    #[test]
    fn a_renewal_by_the_system_timer_reaches_the_running_server_too() {
        let mut settings = test_settings();
        settings.cert_type = "letsencrypt".to_string();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(output.contains(&build_renewal_hook("sudo ")));
        // Only a certificate that is renewed needs it.
        settings.cert_type = "selfsigned".to_string();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(!output.contains(RENEWAL_HOOK_PATH));
    }

    #[test]
    fn a_reinstall_keeps_the_name_of_the_relay() {
        use crate::ssh::server::server_relay::add_relay_host;
        let mut settings = test_settings();
        settings.cert_type = "letsencrypt".to_string();
        let intended = build_intended_hosts_toml(&settings);
        let written = format!("{intended}\n");
        let on_server = add_relay_host(&written, "relay.example.net").unwrap();
        // Not a difference in the settings, and the entry goes back while its certificate is there.
        assert!(!config_diverges(
            &hosts_without_relay(&on_server),
            &intended
        ));
        let reappend = build_relay_hosts_reappend("sudo ", &on_server, &written);
        assert!(reappend.contains("test -s /etc/letsencrypt/live/relay.example.net/fullchain.pem"));
        let encoded = reappend.split("printf '%s' '").nth(1).unwrap();
        let encoded = &encoded[..encoded.find('\'').unwrap()];
        use base64::Engine;
        let entry = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        assert_eq!(
            format!("{written}{}", String::from_utf8(entry).unwrap()),
            on_server
        );
        let script =
            build_configure_commands_with_site(&settings, "sudo ", false, true, "", &reappend);
        assert!(
            script.find("tee /opt/trusttunnel/hosts.toml").unwrap()
                < script.find("tee -a /opt/trusttunnel/hosts.toml").unwrap()
        );
        // Without a relay nothing is added, and any other difference still counts.
        assert_eq!(build_relay_hosts_reappend("sudo ", &written, &written), "");
        assert!(config_diverges(
            &hosts_without_relay(&on_server.replace("fullchain", "other")),
            &intended
        ));
        // The new main name took the relay's place: one name is never written twice.
        settings.domain = "relay.example.net".to_string();
        let intended = format!("{}\n", build_intended_hosts_toml(&settings));
        assert_eq!(
            build_relay_hosts_reappend("sudo ", &on_server, &intended),
            ""
        );
    }

    #[test]
    fn test_letsencrypt_provisions_execreload_via_dropin() {
        // A2 / CONF-H-03: ExecReload must be provisioned via a systemd drop-in
        // + daemon-reload, NOT an in-place edit of the shipped unit file.
        let mut settings = test_settings();
        settings.cert_type = "letsencrypt".to_string();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains("/etc/systemd/system/trusttunnel.service.d/10-execreload.conf"),
            "ExecReload should be provisioned via a service.d/ drop-in"
        );
        assert!(
            output.contains("ExecReload=/bin/kill -HUP $MAINPID"),
            "drop-in should define a MAINPID-guarded SIGHUP ExecReload"
        );
        assert!(
            output.contains("systemctl daemon-reload"),
            "drop-in write must be followed by daemon-reload"
        );
        // Must not mutate the upstream unit file in place.
        assert!(
            !output.contains(">> /etc/systemd/system/trusttunnel.service")
                && !output.contains(">>/etc/systemd/system/trusttunnel.service"),
            "must not append to the shipped unit file in place"
        );
    }

    #[test]
    fn test_vpn_toml_provisions_icmp_with_dev_keyword_autodetect() {
        // CONF-H-06: vpn.toml must gain an [icmp] section with an autodetected
        // interface_name, and the autodetect must use the dev-keyword match
        // (distro-robust), NOT the column-positional `awk '{print $5}'`.
        let settings = test_settings();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains("[icmp]"),
            "vpn.toml should gain an [icmp] section"
        );
        assert!(
            output.contains("interface_name = \"$TT_ICMP_IFACE\""),
            "[icmp] should set interface_name from the autodetected interface"
        );
        // Dev-keyword match — robust across distros.
        assert!(
            output.contains(r#"if($i=="dev")"#),
            "autodetect must use the dev-keyword match, got: {output}"
        );
        // Must NOT use the fragile column-positional approach.
        assert!(
            !output.contains("{print $5}") && !output.contains("{ print $5 }"),
            "autodetect must not use the column-positional awk '{{print $5}}'"
        );
        // Sensible fallback when the parse yields empty.
        assert!(
            output.contains(r#"TT_ICMP_IFACE="eth0""#),
            "autodetect should fall back to eth0 when parse is empty"
        );
    }

    #[test]
    fn test_letsencrypt_has_webroot_fallback_on_port80_busy() {
        // CONF-H-02: when :80 is occupied the certbot flow must fall back to
        // --webroot instead of failing opaquely on --standalone.
        let mut settings = test_settings();
        settings.cert_type = "letsencrypt".to_string();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        // Probes :80 occupancy before choosing an issuance method.
        assert!(
            output.contains("ss -tlnp") && output.contains(":80[[:space:]]"),
            "certbot flow should probe whether :80 is occupied"
        );
        // Webroot branch present with common docroots.
        assert!(
            output.contains("certbot certonly --webroot"),
            "certbot flow should have a --webroot fallback branch"
        );
        assert!(
            output.contains("/var/www/html") && output.contains("/usr/share/nginx/html"),
            "webroot fallback should try the common docroots"
        );
        // Standalone still used on the free-port path.
        assert!(
            output.contains("certbot certonly --standalone"),
            "standalone should still be used when :80 is free"
        );
        // Specific, actionable error when both methods fail.
        assert!(
            output.contains("SSH_CERTBOT_PORT80_BUSY"),
            "a specific port-80-busy error should be surfaced when issuance fails"
        );
    }

    #[test]
    fn test_classify_configure_failure_detects_port80_marker() {
        // 06-14 C-06: the configure command's captured output (incl. merged stderr)
        // carries the SSH_CERTBOT_PORT80_BUSY: marker when certbot cannot bind :80.
        let marker_output =
            "some apt noise\nSSH_CERTBOT_PORT80_BUSY: certbot could not issue a certificate — port 80 is occupied\nmore noise";
        assert_eq!(
            classify_configure_failure(marker_output),
            "SSH_CERTBOT_PORT80_BUSY",
            "the port-80-busy marker must be preserved as its own code"
        );
    }

    /// `set -e` ended the script at the silent package step, and nobody learned why.
    #[test]
    fn a_certbot_that_cannot_be_installed_is_named() {
        assert_eq!(
            classify_configure_failure("SSH_CERTBOT_MISSING: certbot could not be installed"),
            "SSH_CERTBOT_MISSING"
        );
    }

    #[test]
    fn test_classify_configure_failure_falls_back_to_generic() {
        // No marker → the opaque generic config-create code (unchanged behavior).
        assert_eq!(
            classify_configure_failure(""),
            "SSH_CONFIG_CREATE_FAILED",
            "empty output should fall back to the generic config-create code"
        );
        assert_eq!(
            classify_configure_failure("E: Unable to locate package foo"),
            "SSH_CONFIG_CREATE_FAILED",
            "an unrelated apt error should fall back to the generic code"
        );
    }

    #[test]
    fn test_classify_update_failure_detects_held_dpkg_lock() {
        // 06-14 C-14: a held dpkg/apt lock must surface a specific recoverable code.
        for phrase in [
            "E: Could not get lock /var/lib/dpkg/lock-frontend",
            "Unable to acquire the dpkg frontend lock",
            "dpkg frontend lock is held by process 1234",
            "Lock::Timeout exceeded waiting for the lock",
        ] {
            assert_eq!(
                classify_update_failure(phrase),
                Some("SSH_DPKG_LOCKED".to_string()),
                "held-lock phrase should map to SSH_DPKG_LOCKED: {phrase}"
            );
        }
    }

    #[test]
    fn test_classify_update_failure_preserves_warn_and_continue_for_non_lock() {
        // Non-lock update failures must return None so the existing warn-and-continue
        // path is preserved (only the lock case fails fast) — T-06-43.
        assert_eq!(
            classify_update_failure(""),
            None,
            "empty update output should not fail fast"
        );
        assert_eq!(
            classify_update_failure("W: Some packages could not be upgraded (transient)"),
            None,
            "a transient non-lock warning should keep warn-and-continue"
        );
    }

    #[test]
    fn test_classify_install_failure_detects_dns_download_failure() {
        // The exact fresh-VPS-no-DNS output the owner hit → a specific translatable code
        // (not the opaque raw «Installation failed (code 1)»).
        let out = "Downloading TrustTunnel package: https://github.com/...\ncurl: (6) Could not resolve host: github.com\nFailed to download trusttunnel-v1.0.33-linux-x86_64.tar.gz: 0\nSSH_INSTALL_SH_INTEGRITY_OR_RUN_FAILED";
        assert_eq!(
            classify_install_failure(out, 1),
            "SSH_PACKAGE_DOWNLOAD_FAILED"
        );
        assert_eq!(
            classify_install_failure("Temporary failure in name resolution", 1),
            "SSH_PACKAGE_DOWNLOAD_FAILED"
        );
        assert_eq!(
            classify_install_failure("curl: (7) Failed to connect", 1),
            "SSH_PACKAGE_DOWNLOAD_FAILED"
        );
    }

    #[test]
    fn test_classify_install_failure_falls_back_to_generic_translatable_code() {
        // Any other install failure → SSH_INSTALL_FAILED|{code} (translatable), never the
        // raw English string that used to reach the user.
        assert_eq!(
            classify_install_failure("tar: corrupt archive", 2),
            "SSH_INSTALL_FAILED|2"
        );
        assert_eq!(classify_install_failure("", 1), "SSH_INSTALL_FAILED|1");
    }

    #[test]
    fn test_deploy_emits_translatable_codes_not_raw_english() {
        // 06-14 C-07: the five raw-English deploy/install failures must be emitted as
        // SSH_* codes the frontend can translate. This guard asserts the exact code
        // strings are present in the source (string-assertion discipline mirroring
        // 04-03) and that the old raw-English LEAD strings are gone, so a regression
        // that reverts a code back to raw English fails this test.
        let src = include_str!("deploy.rs");
        // The question about sudo stands in ssh/mod.rs: the panel asks it as well.
        assert!(src.contains("require_sudo(handle, sudo)"));
        assert!(include_str!("mod.rs").contains("\"SSH_ROOT_REQUIRED\""));
        for code in ["\"SSH_CERT_NOT_CREATED\"", "\"SSH_SERVICE_START_FAILED\""] {
            assert!(
                src.contains(code),
                "deploy.rs must emit the translatable code {code}"
            );
        }
        // The old raw-English LEAD sentences must NOT be returned as Err strings.
        for raw in [
            "let msg = \"Root privileges required",
            "let msg = \"Certificates were not created",
            "let msg = \"TrustTunnel Endpoint failed to start",
        ] {
            assert!(
                !src.contains(raw),
                "deploy.rs must not return the raw-English LEAD string: {raw}"
            );
        }
    }

    #[test]
    fn deploy_server_applies_journal_defaults_before_the_service_start_and_never_fails_on_them() {
        // D-12 / E-10: the journald step sits after the configure stage and before the service
        // start, so the per-unit rate limit holds from this install's or repair's own start.
        // Its result is never propagated: a journald hiccup must not fail the install.
        let src = include_str!("deploy.rs").replace("\r\n", "\n");
        let start = src
            .find("pub async fn deploy_server(")
            .expect("deploy_server");
        let tail = &src[start..];
        // The test module itself spells these needles, so the body ends where it begins.
        let body = &tail[..tail.find("#[cfg(test)]").expect("test module marker")];
        let configure = body
            .find("deploy_configure(&handle")
            .expect("configure call");
        let journal = body
            .find("server_journal::apply_journal_defaults(")
            .expect("journal call inside deploy_server");
        let service = body
            .find("deploy_start_service(&handle")
            .expect("start call");
        assert!(
            configure < journal,
            "journal step must come after deploy_configure"
        );
        assert!(
            journal < service,
            "journal step must come before deploy_start_service"
        );
        let statement = &body[journal..journal + body[journal..].find(';').expect("statement end")];
        assert!(
            !statement.contains('?'),
            "the journal result must not be propagated: {statement}"
        );
        let line_start = body[..journal].rfind('\n').map_or(0, |i| i + 1);
        assert!(
            body[line_start..journal]
                .trim_start()
                .starts_with("let _ ="),
            "the result must be dropped explicitly"
        );
    }

    #[test]
    fn a_repair_switches_the_verbose_journal_off_before_the_unit_is_replaced() {
        // D-18: the install copies a fresh unit over the old one, so an app drop-in built from
        // the old ExecStart could start the endpoint with a command the new unit no longer has.
        // The drop-in is removed (verbose journal off) before the copy, never rebuilt.
        let src = include_str!("deploy.rs").replace("\r\n", "\n");
        let start = src
            .find("pub async fn deploy_server(")
            .expect("deploy_server");
        let tail = &src[start..];
        let body = &tail[..tail.find("#[cfg(test)]").expect("test module marker")];
        let configure = body
            .find("deploy_configure(&handle")
            .expect("configure call");
        let reset = body
            .find("server_journal::reset_loglevel_for_repair(")
            .expect("reset call inside deploy_server");
        let service = body
            .find("deploy_start_service(&handle")
            .expect("start call");
        assert!(configure < reset && reset < service);
        let statement = &body[reset..reset + body[reset..].find(';').expect("statement end")];
        assert!(
            !statement.contains('?'),
            "the reset result must not be propagated: {statement}"
        );

        // The start chain removes the file too, in the same command as the copy and the reload,
        // so a reset that did not run still leaves no stale drop-in.
        let start_fn = src
            .split("async fn deploy_start_service(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("deploy_start_service body");
        let rm = start_fn
            .find("{sudo}rm -f {loglevel_dropin} 2>/dev/null;")
            .expect("drop-in removal in the start chain");
        let cp = start_fn
            .find("cp -f {dir}/trusttunnel.service.template")
            .expect("unit copy");
        let reload = start_fn.find("systemctl daemon-reload").expect("reload");
        assert!(rm < cp && cp < reload);
        assert!(start_fn.contains(
            "loglevel_dropin = crate::ssh::server::server_journal::LOGLEVEL_UNIT_DROPIN"
        ));
    }

    #[test]
    fn test_install_command_pins_tag_not_master() {
        // CONF-M-05: install.sh must be fetched from a release tag, never a live branch.
        let cmd = build_install_command("sudo ");
        assert!(
            !cmd.contains(LIVE_BRANCH),
            "install.sh must not be fetched from a live branch"
        );
        assert!(
            cmd.contains(&format!(
                "TrustTunnel/TrustTunnel/{}/scripts/install.sh",
                TRUSTTUNNEL_INSTALL_SH_TAG
            )),
            "install.sh URL must be pinned to the release tag"
        );
    }

    #[test]
    fn test_install_command_verifies_in_repo_sha256() {
        // CONF-M-05: the integrity check must compare against the IN-REPO hash
        // constant via sha256sum -c (not a remotely-fetched checksum).
        let cmd = build_install_command("sudo ");
        assert!(
            cmd.contains(TRUSTTUNNEL_INSTALL_SH_SHA256),
            "integrity check must use the in-repo pinned SHA-256 constant"
        );
        assert!(
            cmd.contains("sha256sum -c -"),
            "integrity check must run sha256sum -c against the downloaded script"
        );
        // The hash must come from our own constant, not a sibling .sha256 download.
        assert!(
            !cmd.contains("install.sh.sha256"),
            "must not fetch the checksum from the same remote channel as the script"
        );
        // Pinned hash is a valid 64-char lowercase hex digest.
        assert_eq!(TRUSTTUNNEL_INSTALL_SH_SHA256.len(), 64);
        assert!(
            TRUSTTUNNEL_INSTALL_SH_SHA256
                .chars()
                .all(|c| c.is_ascii_hexdigit() && (!c.is_alphabetic() || c.is_lowercase())),
            "pinned SHA-256 must be 64 lowercase hex chars"
        );
    }

    /// D-11 (SRV-08): the two CONF-M-05 tests above only ever read
    /// `build_install_command`'s own output — that scope is exactly how `server_upgrade`
    /// (a sibling command, since removed, that fetched install.sh from
    /// a live branch and piped it into `sh`) survived undetected: the guard read the
    /// neighbouring, correct function and nothing else. This test widens the guard to every
    /// `.rs` file under the crate's `src/`, so a live-branch fetch anywhere in the backend
    /// goes red, not just inside this one module.
    #[test]
    fn no_source_file_fetches_from_a_live_branch() {
        let src_root = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));

        fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let entries = match std::fs::read_dir(dir) {
                Ok(e) => e,
                Err(_) => return,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    collect_rs_files(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }

        let mut files = Vec::new();
        collect_rs_files(src_root, &mut files);

        assert!(
            files.len() >= 50,
            "CANNOT MEASURE: only found {} .rs files under {}. The backend source tree \
             could not be read, so this rule has no subject — a vacuous pass is refused.",
            files.len(),
            src_root.display()
        );

        let offenders: Vec<String> = files
            .iter()
            .filter_map(|path| {
                let contents = std::fs::read_to_string(path).ok()?;
                if contents.contains(LIVE_BRANCH) {
                    Some(
                        path.strip_prefix(src_root)
                            .unwrap_or(path)
                            .display()
                            .to_string(),
                    )
                } else {
                    None
                }
            })
            .collect();

        assert!(
            offenders.is_empty(),
            "CONF-M-05 (SRV-08): these files fetch from a live branch instead of the \
             pinned release tag + checksum path — never fetch-and-pipe from a mutable ref \
             into a shell:\n  {}",
            offenders.join("\n  ")
        );
    }

    #[test]
    fn test_install_pin_is_the_verified_tag_hash_pair() {
        // The two neighbouring tests read the constants, so they pass for ANY pair — including a
        // tag moved on its own, which is the one mistake the pin can actually make. Bumping the
        // tag without the hash turns the fail-closed gate into a guaranteed install failure;
        // bumping the hash without the tag would silently authorise a script we never checked.
        // Spelling the pair out here forces both to be re-verified together, which is the rule
        // the constants' own HOW TO BUMP comment states.
        //
        // Verified 2026-12-24:
        //   curl -fsSL https://raw.githubusercontent.com/TrustTunnel/TrustTunnel/v1.3.1/scripts/install.sh | sha256sum
        assert_eq!(
            TRUSTTUNNEL_INSTALL_SH_TAG, "v1.3.1",
            "the pinned release tag changed — re-fetch the hash and update this pair together"
        );
        assert_eq!(
            TRUSTTUNNEL_INSTALL_SH_SHA256,
            "3e47d6582335414a641b7aa6df2e7d7f9916d9f8cbef6a93b971e378837e4c47",
            "the pinned hash must be the one sha256sum prints for install.sh AT THAT TAG"
        );
    }

    #[test]
    fn the_wizard_and_the_panel_name_the_same_official_release() {
        use crate::ssh::endpoint_release::OFFICIAL_VERSION;
        assert_eq!(TRUSTTUNNEL_INSTALL_SH_TAG, format!("v{OFFICIAL_VERSION}"));
        // The script of a tag may name an older release, so the version is always asked for.
        assert!(build_install_command("sudo ").contains(&format!(
            "sudo sh /tmp/tt_install.sh -V {OFFICIAL_VERSION} "
        )));
    }

    #[test]
    fn a_reinstall_asks_the_program_before_it_replaces_it() {
        let source = include_str!("deploy.rs");
        let from = source.find("async fn deploy_install_binary(").unwrap();
        let body = &source[from..from + source[from..].find("\n}").unwrap()];
        let asked = body.find("stays_on_reinstall").unwrap();
        assert!(asked < body.find("build_install_command").unwrap());
        // A program that does not start, and one without its unit template, says nothing.
        let probe = build_installed_probe("sudo ");
        assert!(probe.contains("trusttunnel.service.template && sudo /opt/trusttunnel/"));
    }

    #[test]
    fn a_program_that_is_not_the_pinned_one_is_deleted_before_its_first_start() {
        use sha2::{Digest, Sha256};
        let source = include_str!("deploy.rs");
        let from = source.find("async fn deploy_install_binary(").unwrap();
        let body = &source[from..from + source[from..].find("\n}").unwrap()];
        let compared = body.find("build_program_check").unwrap();
        assert!(body.find("build_install_command").unwrap() < compared);
        assert!(compared < body.rfind("build_installed_probe").unwrap());

        let Some(h) = crate::ssh::server::script_harness::ScriptHarness::new() else {
            return;
        };
        let pinned = format!("{:x}", Sha256::digest(b"the pinned program"));
        let check = build_program_check("", &["0", &pinned]);
        h.write(ENDPOINT_BINARY, "the pinned program");
        assert_eq!(h.run(&check).stdout.trim(), "SAME_PROGRAM");
        assert!(h.exists(ENDPOINT_BINARY));
        h.write(ENDPOINT_BINARY, "another program");
        assert_eq!(h.run(&check).stdout.trim(), "");
        assert!(!h.exists(ENDPOINT_BINARY));
        // Nothing installed is no pinned program either.
        assert_eq!(h.run(&check).stdout.trim(), "");
    }

    #[test]
    fn the_renewal_hook_comes_only_to_a_server_that_renews() {
        let Some(h) = crate::ssh::server::script_harness::ScriptHarness::new() else {
            return;
        };
        h.write(
            "/opt/trusttunnel/hosts.toml",
            "cert_chain_path = \"certs/cert.pem\"\n",
        );
        h.run(&renewal_repair());
        assert!(!h.exists(RENEWAL_HOOK_PATH) && !h.exists(RENEWAL_HELPER_PATH));
        h.write(
            "/opt/trusttunnel/hosts.toml",
            "cert_chain_path = \"/etc/letsencrypt/live/vpn.example.com/fullchain.pem\"\n",
        );
        h.run(&renewal_repair());
        assert!(h
            .read(RENEWAL_HOOK_PATH)
            .contains("systemctl reload trusttunnel"));
        assert!(!h.exists(RENEWAL_HELPER_PATH));
        // The job of an older app is written anew, without the PATH it found nothing.
        h.write(
            RENEWAL_HELPER_PATH,
            "#!/bin/bash\ncertbot renew --quiet || true\n",
        );
        h.run(&renewal_repair());
        assert_eq!(h.read(RENEWAL_HELPER_PATH), renewal_helper());
    }

    #[test]
    fn install_command_retries_transient_failures_but_not_integrity() {
        // 18-UAT: transient github download failures (curl TLS «unexpected eof» / reset) must
        // self-heal via a bounded retry+backoff; an integrity mismatch must NOT retry (fail closed).
        let cmd = build_install_command("sudo ");
        assert!(
            cmd.contains("tt_max=3"),
            "retry capped at 3 attempts: {cmd}"
        );
        assert!(cmd.contains("while ["), "retry loop present: {cmd}");
        assert!(
            cmd.contains("sleep $((tt_i*3))"),
            "linear backoff between retries: {cmd}"
        );
        // The sha-check failure branch must BREAK (no retry) before any `continue` appears —
        // a complete-but-wrong artifact is a supply-chain signal, not a transient.
        let after_sha = &cmd[cmd.find("sha256sum -c -").expect("sha check present")..];
        let break_idx = after_sha.find("break").expect("sha failure must break");
        assert!(
            // `is_none_or`: no `continue` after the sha check at all is a pass, and if there
            // is one the `break` must come first. Same truth table as the old
            // `map_or(true, …)`; the closure is a pure comparison, so the swap is exact.
            after_sha.find("continue").is_none_or(|ci| break_idx < ci),
            "integrity mismatch must break (fail closed), not continue: {cmd}"
        );
        // The failure marker + fail-closed exit code are preserved.
        assert!(
            cmd.contains("SSH_INSTALL_SH_INTEGRITY_OR_RUN_FAILED"),
            "failure marker preserved"
        );
        assert!(cmd.contains("exit $tt_rc"), "final exit code preserved");
    }

    /// The `<NAME>_EOF_<uuid>` delimiter a quoted heredoc opens with inside `bash -c '...'`
    /// (emitted via the `'"'"'` single-quote escape), checked to close on its own line.
    fn quoted_uuid_delimiter(output: &str, name: &str) -> String {
        let open = format!(r#"<< '"'"'{name}_EOF_"#);
        let start = output
            .find(&open)
            .unwrap_or_else(|| panic!("{name}: no single-quoted UUID delimiter\n{output}"))
            + open.len();
        let uuid: String = output[start..].chars().take(32).collect();
        assert!(
            uuid.len() == 32 && uuid.chars().all(|c| c.is_ascii_hexdigit()),
            "{name}: the delimiter ends in a 32-hex UUID: {uuid}"
        );
        let delim = format!("{name}_EOF_{uuid}");
        assert!(
            output[start..].starts_with(&format!(r#"{uuid}'"'"'"#)),
            "{name}: the opening delimiter is single-quoted"
        );
        assert!(
            output.contains(&format!("\n{delim}'\n")),
            "{name}: the body closes with the same delimiter on its own line"
        );
        delim
    }

    #[test]
    fn test_renew_cron_and_execreload_heredocs_use_quoted_uuid_delimiters() {
        // S-6: the delimiters are single-quoted so a future field added to a body cannot be
        // shell-expanded by the writer. R2-P1 (CLAUDE.md): never a static delimiter; each write
        // gets `<NAME>_EOF_<uuid>` like the other writers, so no body line can close it early.
        let mut settings = test_settings();
        settings.cert_type = "letsencrypt".to_string();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        let again = build_configure_commands(&settings, "sudo ", false, false);
        for name in ["EXECRELOAD", "CRON"] {
            let delim = quoted_uuid_delimiter(&output, name);
            assert_ne!(
                delim,
                quoted_uuid_delimiter(&again, name),
                "{name}: fresh per build"
            );
            // The static form never comes back, quoted or not.
            for stat in [format!("{name}_EOF'"), format!("<< {name}_EOF")] {
                assert!(!output.contains(&stat), "{name}: static delimiter {stat}");
            }
        }
        assert!(
            !output.contains(r#"\$opened_80"#),
            "in-body var must not keep the backslash escape"
        );
        // The ExecReload body keeps its systemd variable for systemd, not for the writer.
        assert!(
            output.contains("ExecReload=/bin/kill -HUP $MAINPID\n"),
            "{output}"
        );
    }

    #[test]
    fn test_provided_cert_type() {
        let mut settings = test_settings();
        settings.cert_type = "provided".to_string();
        settings.cert_chain_path = "/etc/ssl/cert.pem".to_string();
        settings.cert_key_path = "/etc/ssl/key.pem".to_string();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains("cp '/etc/ssl/cert.pem' "),
            "provided should copy cert"
        );
        assert!(
            output.contains("cp '/etc/ssl/key.pem' "),
            "provided should copy key"
        );
    }

    // ── No-clobber credentials (D-02) ──────────────────────────

    #[test]
    fn test_fresh_install_writes_credentials() {
        // credentials_exist=false (fresh install) ⇒ the credential write IS present.
        let settings = test_settings();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains(&format!("tee {}/credentials.toml", ENDPOINT_DIR)),
            "fresh install must write credentials.toml"
        );
        assert!(
            output.contains("[[client]]"),
            "fresh install must write the [[client]] block"
        );
        assert!(
            output.contains("password = "),
            "fresh install must write the password line"
        );
    }

    #[test]
    fn test_existing_credentials_are_not_clobbered() {
        // credentials_exist=true ⇒ the credential write is SKIPPED ENTIRELY (D-02).
        let settings = test_settings();
        let output = build_configure_commands(&settings, "sudo ", true, false);
        assert!(
            !output.contains(&format!("tee {}/credentials.toml", ENDPOINT_DIR)),
            "existing credentials.toml must NOT be re-written (D-02 no-clobber)"
        );
        assert!(
            !output.contains("[[client]]"),
            "no [[client]] block when credentials already exist"
        );
        // The OTHER config files are still written on a fresh-config path.
        assert!(
            output.contains(&format!("tee {}/vpn.toml", ENDPOINT_DIR)),
            "vpn.toml still written"
        );
        assert!(
            output.contains(&format!("tee {}/hosts.toml", ENDPOINT_DIR)),
            "hosts.toml still written"
        );
    }

    #[test]
    fn test_overwrite_config_still_never_writes_credentials_when_present() {
        // FINDING C / D-02: overwrite_config=true bypasses the vpn/hosts divergence
        // skip, but credentials_exist=true STILL means credentials are never written.
        let settings = test_settings();
        let output = build_configure_commands(&settings, "sudo ", true, true);
        assert!(
            !output.contains("[[client]]"),
            "credentials.toml must NEVER be overwritten, even with overwrite_config=true"
        );
        // overwrite path still writes vpn.toml/hosts.toml (the "apply my settings"
        // path the 05-03 recovery action triggers).
        assert!(
            output.contains(&format!("tee {}/vpn.toml", ENDPOINT_DIR)),
            "overwrite writes vpn.toml"
        );
        assert!(
            output.contains(&format!("tee {}/hosts.toml", ENDPOINT_DIR)),
            "overwrite writes hosts.toml"
        );
    }

    // ── vpn.toml/hosts.toml divergence detection (finding C) ────

    #[test]
    fn test_config_diverges_detects_different_content() {
        assert!(
            config_diverges("a = 1\n", "a = 2\n"),
            "different content must diverge"
        );
    }

    #[test]
    fn test_config_diverges_false_on_identical_content() {
        // Trim-resilient: trailing-newline-only differences are NOT divergence.
        assert!(
            !config_diverges("a = 1", "a = 1\n"),
            "identical content (modulo trim) must not diverge"
        );
        assert!(
            !config_diverges("a = 1\n", "a = 1\n"),
            "identical content must not diverge"
        );
    }

    #[test]
    fn a_table_behind_the_icmp_section_is_a_divergence() {
        let (intended, file) = server_file(false, "");
        assert!(!config_diverges(
            &normalize_vpn_toml_for_compare(&file),
            &intended
        ));
        let grown = format!("{file}\n[metrics]\naddress = \"127.0.0.1:1987\"\n");
        let normalized = normalize_vpn_toml_for_compare(&grown);
        assert!(normalized.contains("[metrics]"), "{normalized}");
        assert!(config_diverges(&normalized, &intended));
    }

    #[test]
    fn test_strip_icmp_section_removes_appended_block() {
        // The server-appended [icmp] section must be removed before a divergence
        // compare so the autodetected interface_name does not false-positive.
        let with_icmp = "listen_address = \"0.0.0.0:443\"\n\n[icmp]\ninterface_name = \"eth0\"\n";
        let stripped = strip_icmp_section(with_icmp);
        assert!(
            !stripped.contains("[icmp]"),
            "[icmp] section must be stripped"
        );
        assert!(
            stripped.contains("listen_address"),
            "base content must survive"
        );
    }

    // ── [reverse_proxy] preservation (39-04, D-18, D-19) ────────

    const RP_BLOCK: &str =
        "[reverse_proxy]\nserver_address = \"127.0.0.1:8080\"\npath_mask = \"/\"\n";
    const ICMP_BLOCK: &str = "[icmp]\ninterface_name = \"eth0\"\n";
    const FOREIGN_RP_BLOCK: &str = "[reverse_proxy]\nserver_address = \"10.0.0.5:3000\"\npath_mask = \"/site\"\nh3_backward_compatibility = true\n";

    fn rp_value(text: &str) -> Option<toml::Value> {
        toml::from_str::<toml::Value>(text)
            .ok()?
            .get(REVERSE_PROXY_TABLE)
            .cloned()
    }

    fn without_rp(text: &str) -> toml::Value {
        let mut v: toml::Value = toml::from_str(text).expect("valid toml");
        v.as_table_mut().expect("table").remove(REVERSE_PROXY_TABLE);
        v
    }

    fn server_file(rp_before_icmp: bool, rp: &str) -> (String, String) {
        let intended = build_intended_vpn_toml(&test_settings());
        let file = if rp_before_icmp {
            format!("{intended}\n\n{rp}\n{ICMP_BLOCK}")
        } else {
            format!("{intended}\n\n{ICMP_BLOCK}\n{rp}")
        };
        (intended, file)
    }

    /// The file as an app before 3.3.1 wrote it.
    fn with_old_windows(file: &str) -> String {
        file.replace(HTTP2_WINDOWS[0], OLD_HTTP2_WINDOWS[0])
            .replace(HTTP2_WINDOWS[1], OLD_HTTP2_WINDOWS[1])
    }

    #[test]
    fn the_http2_windows_are_raised_together() {
        let number = |line: &str| line.rsplit(' ').next().unwrap().parse::<u64>().unwrap();
        let (intended, _) = server_file(false, "");
        assert!(HTTP2_WINDOWS
            .iter()
            .all(|line| intended.lines().any(|l| l == *line)));
        assert!(number(HTTP2_WINDOWS[0]) >= 64 * number(HTTP2_WINDOWS[1]));
        toml::from_str::<toml::Value>(&intended).expect("valid toml");
    }

    #[test]
    fn the_windows_of_an_older_app_are_not_a_divergence() {
        let (intended, file) = server_file(false, "");
        let old = with_old_windows(&file);
        let differs =
            |text: &str| config_diverges(&normalize_vpn_toml_for_compare(text), &intended);
        assert_ne!(old, file);
        assert!(!differs(&file) && !differs(&old));
        // Somebody has changed one of the two, or both to other numbers.
        assert!(differs(&old.replace("= 131072", "= 262144")));
        assert!(differs(
            &old.replace("= 131072", "= 1048576")
                .replace("= 8388608", "= 67108864")
        ));
    }

    #[test]
    fn the_speed_refresh_changes_only_the_windows_of_an_older_app() {
        let Some(h) = crate::ssh::server::script_harness::ScriptHarness::new() else {
            return;
        };
        let file = "/opt/trusttunnel/vpn.toml";
        let (_, new) = server_file(false, RP_BLOCK);
        let old = with_old_windows(&new);
        h.write(file, &old);
        for _ in 0..2 {
            let run = h.run(&speed_refresh());
            assert_eq!(run.status, 0, "{run:?}");
            assert_eq!(h.read(file), new);
        }
        let by_hand = old.replace("= 131072", "= 262144");
        h.write(file, &by_hand);
        assert_eq!(h.run(&speed_refresh()).status, 0);
        assert_eq!(h.read(file), by_hand);
    }

    #[test]
    fn reverse_proxy_extract_returns_the_table_with_its_keys() {
        let (_, file) = server_file(false, RP_BLOCK);
        let block = extract_reverse_proxy_block(&file).expect("table present");
        assert_eq!(rp_value(&block), rp_value(&file));
        assert!(rp_value(&block).is_some());
    }

    #[test]
    fn reverse_proxy_extract_is_none_without_table_or_for_invalid_toml() {
        let (_, plain) = server_file(false, "");
        assert!(extract_reverse_proxy_block(&plain).is_none());
        assert!(extract_reverse_proxy_block("this = = not toml [").is_none());
    }

    #[test]
    fn reverse_proxy_extract_keeps_a_hand_made_block_with_all_keys() {
        let (_, file) = server_file(true, FOREIGN_RP_BLOCK);
        let block = extract_reverse_proxy_block(&file).expect("table present");
        assert_eq!(rp_value(&block), rp_value(FOREIGN_RP_BLOCK));
    }

    #[test]
    fn reverse_proxy_table_is_not_a_divergence_before_or_after_icmp() {
        for before_icmp in [true, false] {
            let (intended, file) = server_file(before_icmp, RP_BLOCK);
            let explicit =
                strip_reverse_proxy_section(&strip_legacy_feature_keys(&strip_icmp_section(&file)));
            assert!(
                !config_diverges(&explicit, &intended),
                "explicit chain, before_icmp={before_icmp}"
            );
            let normalized = normalize_vpn_toml_for_compare(&file);
            assert!(
                !config_diverges(&normalized, &intended),
                "helper, before_icmp={before_icmp}: {normalized:?}"
            );
        }
    }

    #[test]
    fn reverse_proxy_table_does_not_hide_a_real_divergence() {
        for before_icmp in [true, false] {
            let (intended, file) = server_file(before_icmp, RP_BLOCK);
            let changed = file.replace("0.0.0.0:443", "0.0.0.0:8443");
            assert!(
                config_diverges(&normalize_vpn_toml_for_compare(&changed), &intended),
                "a changed listen_address must still diverge, before_icmp={before_icmp}"
            );
        }
    }

    #[test]
    fn reverse_proxy_strip_removes_only_that_table_and_ignores_invalid_toml() {
        let (_, file) = server_file(true, RP_BLOCK);
        let stripped = strip_reverse_proxy_section(&file);
        assert!(!stripped.contains("[reverse_proxy]"));
        assert!(stripped.contains("[icmp]"));
        assert_eq!(without_rp(&stripped), without_rp(&file));
        let broken = "listen_address = = [reverse_proxy";
        assert_eq!(strip_reverse_proxy_section(broken), broken);
    }

    #[test]
    fn reverse_proxy_set_writes_the_table_after_icmp() {
        let (_, base) = server_file(false, "");
        let out = set_reverse_proxy_section(&base, "127.0.0.1:8080", "/").expect("valid input");
        assert!(out.find("[icmp]").unwrap() < out.find("[reverse_proxy]").unwrap());
        assert_eq!(rp_value(&out), rp_value(RP_BLOCK));
        assert_eq!(without_rp(&out), without_rp(&base));
    }

    #[test]
    fn reverse_proxy_set_rejects_anything_but_loopback_with_a_high_port() {
        let (_, base) = server_file(false, "");
        for address in [
            "0.0.0.0:8080",
            "127.0.0.1:80",
            "127.0.0.1:1023",
            "127.0.0.1:65536",
            "127.0.0.1:08080",
            "127.0.0.1:8080; rm",
            "127.0.0.1:",
            "localhost:8080",
            "127.0.0.1",
        ] {
            assert!(
                set_reverse_proxy_section(&base, address, "/").is_err(),
                "{address} must be rejected"
            );
        }
        for mask in ["x", "", "/a b", "/a;b", "/$(id)"] {
            assert!(
                set_reverse_proxy_section(&base, "127.0.0.1:8080", mask).is_err(),
                "{mask:?} must be rejected"
            );
        }
        assert!(set_reverse_proxy_section(&base, "127.0.0.1:1024", "/site").is_ok());
        assert!(set_reverse_proxy_section(&base, "127.0.0.1:65535", "/").is_ok());
    }

    #[test]
    fn reverse_proxy_set_updates_an_existing_table_in_place() {
        let (_, file) = server_file(false, FOREIGN_RP_BLOCK);
        let out = set_reverse_proxy_section(&file, "127.0.0.1:8080", "/").expect("valid input");
        assert_eq!(out.matches("[reverse_proxy]").count(), 1);
        let value = rp_value(&out).expect("table kept");
        assert_eq!(value["server_address"].as_str(), Some("127.0.0.1:8080"));
        assert_eq!(value["path_mask"].as_str(), Some("/"));
        assert_eq!(value["h3_backward_compatibility"].as_bool(), Some(true));
    }

    #[test]
    fn reverse_proxy_set_and_remove_reject_invalid_toml() {
        assert!(set_reverse_proxy_section("a = = 1", "127.0.0.1:8080", "/").is_err());
        assert!(remove_reverse_proxy_section("a = = 1").is_err());
    }

    #[test]
    fn reverse_proxy_remove_drops_the_table_and_keeps_the_rest() {
        let (_, file) = server_file(false, RP_BLOCK);
        let out = remove_reverse_proxy_section(&file).expect("valid toml");
        assert!(rp_value(&out).is_none());
        assert_eq!(without_rp(&out), without_rp(&file));
        let (_, plain) = server_file(false, "");
        assert_eq!(remove_reverse_proxy_section(&plain).unwrap(), plain);
    }

    #[test]
    fn reverse_proxy_restore_reinserts_a_hand_made_block_after_icmp() {
        let (_, fresh) = server_file(false, "");
        let out = restore_reverse_proxy_block(&fresh, FOREIGN_RP_BLOCK).expect("valid block");
        assert_eq!(rp_value(&out), rp_value(FOREIGN_RP_BLOCK));
        assert!(out.find("[icmp]").unwrap() < out.find("[reverse_proxy]").unwrap());
        assert_eq!(without_rp(&out), without_rp(&fresh));
    }

    #[test]
    fn reverse_proxy_restore_replaces_a_table_the_text_already_has() {
        let (_, file) = server_file(false, RP_BLOCK);
        let out = restore_reverse_proxy_block(&file, FOREIGN_RP_BLOCK).expect("valid block");
        assert_eq!(out.matches("[reverse_proxy]").count(), 1);
        assert_eq!(rp_value(&out), rp_value(FOREIGN_RP_BLOCK));
    }

    #[test]
    fn reverse_proxy_restore_rejects_a_block_that_is_not_the_table() {
        let (_, fresh) = server_file(false, "");
        assert!(restore_reverse_proxy_block(&fresh, "not = = toml").is_err());
        assert!(restore_reverse_proxy_block(&fresh, "[other]\na = 1\n").is_err());
    }

    #[test]
    fn reverse_proxy_survives_an_extract_then_restore_roundtrip() {
        for before_icmp in [true, false] {
            let (_, old) = server_file(before_icmp, FOREIGN_RP_BLOCK);
            let block = extract_reverse_proxy_block(&old).expect("table present");
            let (_, rewritten) = server_file(false, "");
            let out = restore_reverse_proxy_block(&rewritten, &block).expect("valid block");
            assert_eq!(rp_value(&out), rp_value(&old), "before_icmp={before_icmp}");
        }
    }

    #[test]
    fn reverse_proxy_reappend_uses_a_quoted_random_heredoc_after_a_blank_line() {
        let cmd = build_reverse_proxy_reappend("sudo ", "/opt/trusttunnel", RP_BLOCK);
        let head = "sudo tee -a /opt/trusttunnel/vpn.toml > /dev/null << 'RP_EOF_";
        let rest = cmd.strip_prefix(head).expect("append command first");
        let (delim_hex, body) = rest.split_once("'\n").expect("quoted delimiter");
        assert_eq!(delim_hex.len(), 32);
        assert!(delim_hex.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(body.starts_with("\n[reverse_proxy]\n"), "{body:?}");
        assert!(body.trim_end().ends_with(&format!("RP_EOF_{delim_hex}")));
        let again = build_reverse_proxy_reappend("sudo ", "/opt/trusttunnel", RP_BLOCK);
        assert_ne!(cmd, again, "a fresh delimiter per call");
    }

    #[test]
    fn reverse_proxy_reappend_emits_nothing_for_a_block_that_is_not_toml() {
        assert_eq!(
            build_reverse_proxy_reappend("sudo ", "/opt/trusttunnel", "x = = 1\nEOF\n"),
            ""
        );
    }

    #[test]
    fn reverse_proxy_configure_script_reappends_the_site_before_hosts_toml() {
        let settings = test_settings();
        let reappend = build_reverse_proxy_reappend("sudo ", ENDPOINT_DIR, RP_BLOCK);
        for overwrite in [false, true] {
            let script = build_configure_commands_with_site(
                &settings, "sudo ", false, overwrite, &reappend, "",
            );
            let icmp = script.find("interface_name = \"$TT_ICMP_IFACE\"").unwrap();
            let site = script.find("[reverse_proxy]").expect("site block present");
            let hosts = script
                .find(&format!("tee {ENDPOINT_DIR}/hosts.toml"))
                .unwrap();
            assert!(icmp < site && site < hosts, "overwrite={overwrite}");
        }
        let plain = build_configure_commands_with_site(&settings, "sudo ", false, true, "", "");
        assert!(!plain.contains("RP_EOF_") && !plain.contains("[reverse_proxy]"));
    }

    // ── the same parser decides "has a site block" for the probe and the writers (39-23) ──

    const INLINE_RP: &str = "listen_address = \"0.0.0.0:443\"\nreverse_proxy = { server_address = \"10.0.0.5:3000\", path_mask = \"/app\", h3_backward_compatibility = true }\n";
    const DOTTED_RP: &str =
        "listen_address = \"0.0.0.0:443\"\nreverse_proxy.server_address = \"10.0.0.5:3000\"\n";

    #[test]
    fn has_reverse_proxy_table_sees_every_toml_spelling() {
        assert!(has_reverse_proxy_table(RP_BLOCK));
        assert!(has_reverse_proxy_table(FOREIGN_RP_BLOCK));
        assert!(has_reverse_proxy_table(
            &RP_BLOCK.replace("[reverse_proxy]", "[ reverse_proxy ]")
        ));
        assert!(has_reverse_proxy_table(INLINE_RP));
        assert!(has_reverse_proxy_table(DOTTED_RP));
        assert!(has_reverse_proxy_table("[reverse_proxy.extra]\nkey = 1\n"));
    }

    #[test]
    fn has_reverse_proxy_table_is_false_for_a_file_without_one() {
        let (_, plain) = server_file(false, "");
        assert!(!has_reverse_proxy_table(&plain));
        assert!(!has_reverse_proxy_table(""));
        assert!(!has_reverse_proxy_table(
            "# reverse_proxy is off\nother = \"reverse_proxy\"\n[icmp]\ninterface_name = \"eth0\"\n"
        ));
    }

    #[test]
    fn has_reverse_proxy_table_counts_an_unparsable_file_with_such_a_line_as_present() {
        for broken in [
            "this = = not toml [\n[reverse_proxy]\nserver_address = \"10.0.0.5:3000\"\n",
            "this = = not toml [\n[ reverse_proxy ]\n",
            "this = = not toml [\n  reverse_proxy = { server_address = \n",
            "this = = not toml [\nreverse_proxy.server_address = \"x\"\n",
        ] {
            assert!(has_reverse_proxy_table(broken), "{broken:?}");
        }
        assert!(!has_reverse_proxy_table("this = = not toml [\n"));
        assert!(!has_reverse_proxy_table(
            "this = = not toml [\nreverse_proxy_off = 1\n"
        ));
    }

    #[test]
    fn connect_auth_failure_code_reads_the_top_level_key() {
        for code in [403u16, 404, 405, 407] {
            let text =
                format!("listen_address = \"0.0.0.0:443\"\nauth_failure_status_code = {code}\n");
            assert_eq!(connect_auth_failure_code(&text), code);
        }
        assert_eq!(
            connect_auth_failure_code(
                "auth_failure_status_code = 405\nnon_connect_auth_failure_status_code = 404\n"
            ),
            405
        );
        assert_eq!(
            connect_auth_failure_code("non_connect_auth_failure_status_code = 404\n"),
            407
        );
    }

    #[test]
    fn connect_auth_failure_code_is_407_when_absent_unreadable_or_not_allowed() {
        for text in [
            "listen_address = \"0.0.0.0:443\"\n",
            "auth_failure_status_code = \"405\"\n",
            "auth_failure_status_code = 200\n",
            "auth_failure_status_code = 406\n",
            "auth_failure_status_code = -1\n",
            "auth_failure_status_code = 70000\n",
            "auth_failure_status_code = = 405\n[\n",
            "[section]\nauth_failure_status_code = 405\n",
            "",
        ] {
            assert_eq!(connect_auth_failure_code(text), 407, "{text:?}");
        }
    }

    #[test]
    fn test_intended_vpn_toml_matches_what_configure_writes() {
        // The divergence detector compares against build_intended_vpn_toml, so it
        // must equal the base vpn content build_configure_commands writes.
        let settings = test_settings();
        let intended = build_intended_vpn_toml(&settings);
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains(&intended),
            "the intended vpn.toml base content must be exactly what configure writes"
        );
    }

    // ── D-09 (06-08): speedtest/ping_enable removal + icmp_enable gate ────

    #[test]
    fn test_vpn_toml_has_no_speedtest_enable() {
        // D-09: the inert speedtest_enable key must be gone from the generated config.
        let settings = test_settings();
        let vpn = build_intended_vpn_toml(&settings);
        assert!(
            !vpn.contains("speedtest_enable"),
            "vpn.toml must NOT contain speedtest_enable (D-09 removal)"
        );
    }

    #[test]
    fn test_vpn_toml_has_no_ping_enable() {
        // D-09: the now-meaningless ping_enable key must be gone (the [icmp] gate
        // replaces the user-facing ping control; the key is schema-optional).
        let settings = test_settings();
        let vpn = build_intended_vpn_toml(&settings);
        assert!(
            !vpn.contains("ping_enable"),
            "vpn.toml must NOT contain ping_enable (D-09 removal)"
        );
    }

    #[test]
    fn test_icmp_section_always_written() {
        // 06-uat install-wizard slimming: the ICMP toggle was HIDDEN but the feature
        // stays ON — ICMP_ENABLE_DEFAULT (= true) is hard-coded, so the [icmp] heredoc
        // block (with its autodetect snippet) is ALWAYS emitted regardless of payload.
        let settings = test_settings();
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains("[icmp]"),
            "[icmp] section must always be written (feature hidden but kept ON)"
        );
        assert!(
            output.contains("interface_name"),
            "[icmp] block must carry interface_name"
        );
        assert!(
            output.contains("TT_ICMP_IFACE"),
            "the [icmp] autodetect snippet must be present"
        );
    }

    #[test]
    fn test_default_constructed_settings_keep_icmp_on() {
        // A legacy IPC payload that sends no icmp flag must still get the always-on ICMP
        // behavior — the field was removed but ICMP_ENABLE_DEFAULT keeps the [icmp]
        // section unconditional, so the written vpn.toml is unchanged.
        let json = r#"{
            "listenAddress": "0.0.0.0:443",
            "vpnUsername": "u",
            "vpnPassword": "p",
            "certType": "selfsigned",
            "domain": "example.com"
        }"#;
        let settings: EndpointSettings =
            serde_json::from_str(json).expect("legacy payload must deserialize");
        let output = build_configure_commands(&settings, "sudo ", false, false);
        assert!(
            output.contains("[icmp]"),
            "default (legacy) payload must keep [icmp] always-on"
        );
    }

    #[test]
    fn test_strip_legacy_feature_keys_removes_legacy_lines() {
        // The normalizer drops the two inert legacy keys, keeps everything else.
        let legacy = "listen_address = \"0.0.0.0:443\"\nping_enable = false\nspeedtest_enable = false\nipv6_available = true\n";
        let stripped = strip_legacy_feature_keys(legacy);
        assert!(
            !stripped.contains("ping_enable"),
            "ping_enable must be stripped"
        );
        assert!(
            !stripped.contains("speedtest_enable"),
            "speedtest_enable must be stripped"
        );
        assert!(
            stripped.contains("listen_address"),
            "other keys must survive"
        );
        assert!(
            stripped.contains("ipv6_available"),
            "other keys must survive"
        );
    }

    #[test]
    fn test_pre_round2_vpn_toml_does_not_false_diverge() {
        // C-05 / review C2: a pre-round-2 server vpn.toml carries the two legacy lines
        // AND an appended [icmp] section. After normalization (strip_icmp_section +
        // strip_legacy_feature_keys) it must NOT diverge from the new intended content
        // so a NORMAL reinstall does not dead-end on SSH_CONFIG_DIVERGES.
        let settings = test_settings();
        let intended = build_intended_vpn_toml(&settings);
        // Reconstruct what a pre-round-2 server would have on disk: the intended base
        // with the two legacy lines re-inserted after ipv6_available, plus an appended
        // [icmp] section the writer adds server-side.
        let legacy_existing = intended.replace(
            "ipv6_available = true",
            "ipv6_available = true\nping_enable = false\nspeedtest_enable = false",
        ) + "\n\n[icmp]\ninterface_name = \"eth0\"\n";
        let normalized = strip_legacy_feature_keys(&strip_icmp_section(&legacy_existing));
        assert!(
            !config_diverges(&normalized, &intended),
            "a pre-round-2 vpn.toml (legacy keys + appended [icmp]) must NOT diverge after normalization"
        );
    }

    // ── D-10 (06-09): auth_failure_status_code / allow_private / [metrics] ──

    #[test]
    fn test_vpn_toml_auth_failure_status_code_default_407() {
        let settings = test_settings();
        let vpn = build_intended_vpn_toml(&settings);
        assert!(
            vpn.contains("auth_failure_status_code = 407"),
            "default auth_failure_status_code must be 407"
        );
    }

    #[test]
    fn test_vpn_toml_auth_failure_status_code_405_when_chosen() {
        let mut settings = test_settings();
        settings.auth_failure_status_code = 405;
        let vpn = build_intended_vpn_toml(&settings);
        assert!(
            vpn.contains("auth_failure_status_code = 405"),
            "auth_failure_status_code must reflect the chosen 405"
        );
    }

    /// CAM-01: build settings from the camelCase wizard payload so the serde contract is tested.
    fn settings_from_payload(extra: &str) -> EndpointSettings {
        let json = format!(
            r#"{{"listenAddress":"0.0.0.0:443","vpnUsername":"testuser","vpnPassword":"testpass","certType":"selfsigned","domain":"example.com","authFailureStatusCode":407{extra}}}"#
        );
        serde_json::from_str(&json).expect("payload must deserialize")
    }

    #[test]
    fn test_vpn_toml_non_connect_code_written_while_connect_code_stays_407() {
        let settings = settings_from_payload(r#","nonConnectAuthFailureStatusCode":404"#);
        let vpn = build_intended_vpn_toml(&settings);
        let doc: toml::Value = toml::from_str(&vpn).expect("intended vpn.toml must parse");
        assert_eq!(doc["auth_failure_status_code"].as_integer(), Some(407));
        assert_eq!(
            doc["non_connect_auth_failure_status_code"].as_integer(),
            Some(404)
        );
    }

    #[test]
    fn test_vpn_toml_without_non_connect_code_has_no_such_line() {
        let settings = settings_from_payload("");
        assert_eq!(settings.non_connect_auth_failure_status_code, None);
        let vpn = build_intended_vpn_toml(&settings);
        assert!(
            !vpn.contains("non_connect_auth_failure_status_code"),
            "an omitted field must not write a line"
        );
        assert!(validate_endpoint_settings(&settings).is_ok());
    }

    #[test]
    fn test_validate_endpoint_settings_rejects_bad_non_connect_code() {
        let settings = settings_from_payload(r#","nonConnectAuthFailureStatusCode":200"#);
        assert!(
            validate_endpoint_settings(&settings).is_err(),
            "a non-whitelisted non-CONNECT code must be rejected"
        );
    }

    // ─── Phase 39 / CAM-02: the wizard's site step (D-14, D-25) ───────────────

    #[test]
    fn camouflage_enabled_is_read_from_the_payload_and_defaults_to_false() {
        assert!(!settings_from_payload("").camouflage_enabled);
        assert!(settings_from_payload(r#","camouflageEnabled":true"#).camouflage_enabled);
        assert!(!settings_from_payload(r#","camouflageEnabled":false"#).camouflage_enabled);
    }

    #[test]
    fn camouflage_should_run_only_for_a_letsencrypt_install_with_a_domain() {
        let mut s = test_settings();
        s.camouflage_enabled = true;
        s.cert_type = "letsencrypt".to_string();
        s.domain = "vpn.example.org".to_string();
        assert!(camouflage_should_run(&s), "letsencrypt + domain + flag");

        s.domain = String::new();
        assert!(!camouflage_should_run(&s), "no domain");
        s.domain = "   ".to_string();
        assert!(!camouflage_should_run(&s), "blank domain");

        s.domain = "vpn.example.org".to_string();
        for cert in ["selfsigned", "provided", ""] {
            s.cert_type = cert.to_string();
            assert!(!camouflage_should_run(&s), "cert type {cert:?} is refused");
        }

        s.cert_type = "letsencrypt".to_string();
        s.camouflage_enabled = false;
        assert!(!camouflage_should_run(&s), "flag off");
    }

    #[test]
    fn a_site_error_reaches_the_deploy_step_as_a_bare_code_only() {
        assert_eq!(
            camouflage_warn_code("CAMOUFLAGE_PORT_IN_USE|restored"),
            "CAMOUFLAGE_PORT_IN_USE"
        );
        assert_eq!(
            camouflage_warn_code("CAMOUFLAGE_ROLLBACK_FAILED"),
            "CAMOUFLAGE_ROLLBACK_FAILED"
        );
        // Anything that is not a plain code (a connection error with a host or a path in it)
        // never reaches the step text.
        for raw in [
            "connect to vpn.example.org failed",
            "/etc/nginx/conf.d: denied",
            "",
        ] {
            assert_eq!(camouflage_warn_code(raw), "CAMOUFLAGE_UNAVAILABLE");
        }
    }

    #[test]
    fn deploy_server_adds_the_site_after_the_vpn_is_up_and_never_fails_on_it() {
        let src = include_str!("deploy.rs").replace("\r\n", "\n");
        let start = src
            .find("pub async fn deploy_server(")
            .expect("deploy_server");
        let tail = &src[start..];
        // The test module itself spells these needles, so the body ends where it begins.
        let body = &tail[..tail.find("#[cfg(test)]").expect("test module marker")];

        let service = body
            .find("deploy_start_service(&handle")
            .expect("start call");
        let security = body
            .find("emit_step(app, \"security\", \"warn\"")
            .expect("security step");
        // Assembled so this module never spells the call it looks for.
        let pipeline = concat!("camouflage_enable", "_inner(");
        let site = body
            .find(pipeline)
            .expect("site pipeline call inside deploy_server");
        let export = body
            .find("deploy_export_config(&handle")
            .expect("export call");
        assert!(
            service < site && security < site,
            "the site comes after the service start and the hardening"
        );
        assert!(site < export, "the site comes before the export");
        assert_eq!(body.matches(pipeline).count(), 1, "one call site");
        assert!(
            body.contains("if camouflage_should_run(&settings)"),
            "the step is gated by the server-side check"
        );

        // The step block: from its progress emit to the export call.
        let block = &body[body
            .find("emit_step(app, \"site\", \"progress\"")
            .expect("site start")..export];
        // rustfmt may wrap the call, so compare with the whitespace collapsed.
        let flat = block.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            block.contains("emit_step(app, \"site\", \"ok\""),
            "success is reported"
        );
        assert!(
            block.contains("emit_step(app, \"site\", \"warn\", &camouflage_warn_code("),
            "a failure is a warn carrying only the code"
        );
        assert!(
            flat.contains("&DeployProgress { op_id }, false,"),
            "an existing hand-made site is never replaced by an install, and the cancel is read"
        );
        // A cancel after the step ends the run; nothing else in the block may.
        let without_cancel = flat.replace(
            "if super::deploy_superseded(op_id) { return Err(\"SSH_DEPLOY_CANCELLED|superseded\".to_string()); }",
            "",
        );
        assert!(
            !without_cancel.contains('?') && !without_cancel.contains("return"),
            "a site problem must not end the install: {block}"
        );
        assert!(
            !block.contains("settings.domain") && !block.contains("format!"),
            "the domain never reaches a step message or log line"
        );
    }

    #[test]
    fn the_deploy_site_step_takes_the_site_lock_and_passes_the_op_id() {
        let src = include_str!("deploy.rs").replace("\r\n", "\n");
        let start = src
            .find("pub async fn deploy_server(")
            .expect("deploy_server");
        let tail = &src[start..];
        let body = &tail[..tail.find("#[cfg(test)]").expect("test module marker")];
        let pipeline = concat!("camouflage_enable", "_inner(");
        let lock = body
            .find("acquire_site_lock(&params.host, params.port)")
            .expect("the lock");
        let site = body.find(pipeline).expect("the pipeline");
        let export = body.find("deploy_export_config(&handle").expect("export");
        assert!(lock < site && site < export, "the lock comes first: {body}");
        // a busy lock is the step's warning and the install goes on
        let busy = &body[lock..site];
        assert!(
            busy.contains("emit_step(app, \"site\", \"warn\", &camouflage_warn_code("),
            "{busy}"
        );
        assert!(!busy.contains('?') && !busy.contains("return"), "{busy}");
        assert_eq!(body.matches("acquire_site_lock(").count(), 1);
        // the cancel flag of this run is what the pipeline reads, and a cancel ends the run
        assert!(
            body.contains("&DeployProgress { op_id }") || body.contains("DeployProgress { op_id }")
        );
        let after = &body[site..export];
        assert!(after.contains("deploy_superseded(op_id)"), "{after}");
    }

    #[test]
    fn a_superseded_run_emits_no_final_site_step() {
        // R2-CAM-IN-01: emit_step stamps the CURRENT run id, so a cancelled run's late "site"
        // outcome would show up as the warning of the run that replaced it.
        let src = include_str!("deploy.rs").replace("\r\n", "\n");
        let start = src
            .find("pub async fn deploy_server(")
            .expect("deploy_server");
        let tail = &src[start..];
        let body = &tail[..tail.find("#[cfg(test)]").expect("test module marker")];
        let block: String = body[body
            .find("emit_step(app, \"site\", \"progress\"")
            .expect("site start")
            ..body.find("deploy_export_config(&handle").expect("export")]
            .split_whitespace()
            .collect();
        let guarded = "if!super::deploy_superseded(op_id){emit_step(app,\"site\",";
        let outcomes = block.matches("emit_step(app,\"site\",").count() - 1;
        assert_eq!(outcomes, 3, "lock refused, Ok and Err arms: {block}");
        assert_eq!(
            block.matches(guarded).count(),
            3,
            "every final site step sits behind the superseded check: {block}"
        );
    }

    #[test]
    fn the_idle_wait_comment_names_what_aborts_fast_and_what_is_waited_for() {
        let src = include_str!("deploy.rs").replace("\r\n", "\n");
        let doc = src
            .split("pub(crate) async fn await_deploy_idle(")
            .next()
            .expect("before the function");
        let doc = &doc[doc.rfind("/// Wait (bounded)").expect("the doc comment")..];
        assert!(doc.contains("cancellable"), "{doc}");
        assert!(doc.contains("site lock"), "{doc}");
    }

    #[test]
    fn the_configure_stage_refuses_while_a_site_change_is_unfinished() {
        let src = include_str!("deploy.rs").replace("\r\n", "\n");
        let body = src
            .split("async fn deploy_configure(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("deploy_configure body")
            .split_whitespace()
            .collect::<String>();
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} missing: {body}"))
        };
        // After the settings are valid, before anything is probed or written: the restore of an
        // unfinished site change must never copy a stale vpn.toml over this run's file.
        assert!(
            at("validate_endpoint_settings(settings)?") < at("refuse_while_site_change_pending(")
        );
        assert!(at("refuse_while_site_change_pending(") < at("credentials.toml&&echoTT_EXISTS"));
        assert!(
            at("refuse_while_site_change_pending(")
                < at("exec_command_cancellable(handle,app,&configure_cmd)")
        );
        // The refusal is the step's error and carries only the code. G-39-18: the busy code is
        // renamed first, because by now the endpoint is unpacked and "server not changed" is false.
        let refusal = &body[at("refuse_while_site_change_pending(")..];
        let refusal = &refusal[..refusal.find("}").expect("the refusal block ends")];
        assert!(
            refusal.contains("emit_step(app,\"configure\",\"error\",&code)")
                && refusal.contains("returnErr(code)"),
            "{refusal}"
        );
        let renamed = refusal
            .find("letcode=late_site_change_code(code);")
            .unwrap_or_else(|| panic!("the code is renamed in the refusal: {refusal}"));
        assert!(renamed < refusal.find("emit_step(").expect("the step error"));
    }

    #[test]
    fn only_the_busy_refusal_becomes_the_late_install_code() {
        assert_eq!(
            late_site_change_code("CAMOUFLAGE_BUSY".to_string()),
            "CAMOUFLAGE_BUSY_DURING_INSTALL"
        );
        // Any other error keeps its own code and text.
        assert_eq!(
            late_site_change_code("SSH_TIMEOUT|203.0.113.4:22".to_string()),
            "SSH_TIMEOUT|203.0.113.4:22"
        );
        assert_eq!(
            late_site_change_code("CAMOUFLAGE_BUSY_DURING_INSTALL".to_string()),
            "CAMOUFLAGE_BUSY_DURING_INSTALL"
        );
    }

    #[test]
    fn an_unfinished_install_is_rewritten_and_a_finished_one_is_not() {
        use crate::ssh::server::snapshot::ExistingInstall::*;
        // Unfinished: the divergence stop is skipped and the credentials are written again.
        assert!(configure_overwrites(false, Unfinished));
        assert!(credentials_writable(true, Unfinished));
        assert!(credentials_writable(false, Unfinished));
        // Finished or legacy: the no-clobber rule (D-02) and the divergence stop stay.
        assert!(!configure_overwrites(false, Installed));
        assert!(!configure_overwrites(false, Fresh));
        assert!(!credentials_writable(true, Installed));
        assert!(!credentials_writable(true, Fresh));
        // A missing file is always written; the explicit overwrite opt-in still works.
        assert!(credentials_writable(false, Installed));
        assert!(credentials_writable(false, Fresh));
        assert!(configure_overwrites(true, Installed));
        assert!(configure_overwrites(true, Fresh));
    }

    #[test]
    fn the_install_classifies_the_existing_install_once_and_hands_it_to_the_configure_stage() {
        let body = deploy_server_body();
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} missing: {body}"))
        };
        // G-39-38: one classification of the guard output that is already read for the
        // certificate record, before any change, and the configure call receives it.
        let guard = at("build_first_install_guard(");
        let classify = at("classify_existing_install(&first_install_guard)");
        assert!(guard < classify);
        assert!(classify < at("build_preexisting_cert_record("));
        assert!(classify < at("write_preinstall_snapshot("));
        assert!(classify < at("deploy_check_env("));
        assert!(
            body.contains("deploy_configure(&handle,app,&settings,&sudo,overwrite_config,kind)"),
            "the configure call must carry the classification: {body}"
        );
    }

    #[test]
    fn the_configure_stage_decides_overwrite_and_credentials_through_the_pure_rules() {
        let src = include_str!("deploy.rs").replace(
            "
", "
",
        );
        let body = src
            .split("async fn deploy_configure(")
            .nth(1)
            .and_then(|rest| {
                rest.split(
                    "
}
",
                )
                .next()
            })
            .expect("deploy_configure body")
            .split_whitespace()
            .collect::<String>();
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} missing: {body}"))
        };
        let overwrites =
            at("letoverwrite=configure_overwrites(overwrite_config,existing_install);");
        assert!(
            overwrites < at("if!overwrite{"),
            "the divergence stop follows the rule"
        );
        assert!(
            at("credentials_writable(") < at("build_configure_commands_with_site("),
            "the credentials rule decides what the builder skips"
        );
        assert!(
            body.contains("overwrite,&site_reappend")
                || body.contains(
                    "overwrite,
&site_reappend"
                ),
            "the builder gets the same decision: {body}"
        );
        // The unfinished install is announced once, without any value.
        assert!(
            body.contains("finishingthisapp'sunfinishedinstall"),
            "{body}"
        );
    }

    /// Whitespace-stripped body of `deploy_server`, for source-order checks.
    fn deploy_server_body() -> String {
        include_str!("deploy.rs")
            .replace("\r\n", "\n")
            .split("pub async fn deploy_server(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("deploy_server body")
            .split_whitespace()
            .collect::<String>()
    }

    #[test]
    fn the_checks_of_the_configure_stage_run_as_root() {
        assert_eq!(
            build_cert_check("sudo ", "/etc/letsencrypt/live/a.example", "fullchain.pem", "privkey.pem"),
            "sudo test -f /etc/letsencrypt/live/a.example/fullchain.pem && sudo test -f /etc/letsencrypt/live/a.example/privkey.pem && echo OK"
        );
        assert_eq!(
            build_preflight("sudo "),
            "sudo sh -c 'cd /opt/trusttunnel && timeout 2 ./trusttunnel_endpoint vpn.toml hosts.toml' 2>&1 || true"
        );
        assert!(build_preflight("").starts_with("sh -c '"));
        // No look at the files of the server that forgets the sudo of the login.
        let source = include_str!("deploy.rs").replace("\r\n", "\n");
        let code = source.split("\n#[cfg(test)]").next().unwrap_or_default();
        assert!(!code.contains("\"test -f "), "a look without sudo");
        // And nobody enters their folder before sudo: it may be closed to the login.
        for source in [source.as_str(), include_str!("server/server_config.rs")] {
            let source = source.replace("\r\n", "\n");
            let code = source.split("\n#[cfg(test)]").next().unwrap_or_default();
            assert!(!code.contains("cd {dir}"), "a folder entered without sudo");
        }
    }

    #[test]
    fn harness_the_program_runs_in_its_folder_and_gets_its_arguments_whole() {
        let Some(h) = crate::ssh::server::script_harness::ScriptHarness::new() else {
            return;
        };
        h.write(ENDPOINT_BINARY, "#!/bin/sh\npwd\nprintf '<%s>' \"$@\"\n");
        let run = h.run(&format!(
            "{} -c ann -n \"My phone\" -d '1.1.1.1'",
            crate::ssh::endpoint_command("sudo ")
        ));
        assert!(run.called("sudo sh -c"), "{run:?}");
        let (folder, arguments) = run.stdout.split_once('\n').expect("two lines");
        assert!(folder.ends_with("/opt/trusttunnel"), "{run:?}");
        assert_eq!(
            arguments,
            "<vpn.toml><hosts.toml><-c><ann><-n><My phone><-d><1.1.1.1>"
        );
    }

    #[test]
    fn the_install_asks_for_a_usable_sudo_before_anything_else() {
        let body = deploy_server_body();
        let asked = body.find("require_sudo(").expect("the question");
        assert!(body.find("detect_sudo(").is_some_and(|at| at < asked));
        assert!(body
            .find("refuse_while_site_change_pending(")
            .is_some_and(|at| asked < at));
    }

    #[test]
    fn the_install_asks_about_an_unfinished_site_change_before_its_first_write() {
        let body = deploy_server_body();
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} missing: {body}"))
        };
        // G-39-18: the probe is read-only and comes right after the sudo detection, ahead of
        // the snapshot (the first server write) and everything that unpacks into /opt/trusttunnel.
        let probe = at("refuse_while_site_change_pending(");
        assert!(at("detect_sudo(") < probe);
        assert!(probe < at("write_preinstall_snapshot("));
        assert!(probe < at("deploy_check_env("));
        assert!(probe < at("deploy_update_packages("));
        assert!(probe < at("deploy_install_binary("));
    }

    #[test]
    fn a_certificate_from_before_the_install_is_recorded_before_the_first_change() {
        let body = deploy_server_body();
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} missing: {body}"))
        };
        // G-39-33: the first-install guard decides, the record is written before the snapshot
        // and before anything the install changes, and only for a fresh server.
        let guard = at("build_first_install_guard(");
        let record = at("build_preexisting_cert_record(");
        assert!(at("refuse_while_site_change_pending(") < guard);
        assert!(guard < record);
        assert!(record < at("write_preinstall_snapshot("));
        assert!(record < at("deploy_check_env("));
        assert!(record < at("deploy_update_packages("));
        assert!(record < at("deploy_install_binary("));
        assert!(
            body.contains("should_record_preexisting_cert("),
            "only a fresh server records: {body}"
        );
    }

    #[test]
    fn a_certificate_record_that_cannot_be_written_stops_the_install_before_any_change() {
        let body = deploy_server_body();
        let from = body
            .find("build_preexisting_cert_record(")
            .expect("the record step");
        let until = body
            .find("write_preinstall_snapshot(")
            .expect("the snapshot");
        let step = &body[from..until];
        // A failed run or a non-zero exit is the check-step error and the function returns,
        // so the snapshot, the packages and the binary are never reached.
        assert!(
            step.contains("emit_step(app,\"check\",\"error\"") && step.contains("returnErr("),
            "{step}"
        );
        assert!(step.contains("SSH_INSTALL_FAILED|"), "{step}");
    }

    #[test]
    fn the_early_site_change_refusal_is_the_check_step_error_with_only_the_code() {
        let body = deploy_server_body();
        let from = body
            .find("refuse_while_site_change_pending(")
            .expect("the early probe");
        let refusal = &body[from..];
        let refusal = &refusal[..refusal.find('}').expect("the refusal block ends")];
        assert!(
            refusal.contains("emit_step(app,\"check\",\"error\",&code)")
                && refusal.contains("returnErr(code)"),
            "{refusal}"
        );
        // Nothing else is emitted or run before the refusal returns.
        assert!(
            body[from..].find("emit_step(app,\"check\",\"error\",&code)")
                < body[from..].find("deploy_check_env(")
        );
    }

    #[test]
    fn deploy_progress_carries_the_op_id_and_reports_the_cancel() {
        let src = include_str!("deploy.rs").replace("\r\n", "\n");
        let production = src
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("production");
        assert!(
            production.contains(concat!("struct DeployProgress", " {")),
            "{production}"
        );
        let imp = production
            .find("for DeployProgress {")
            .map(|i| &production[i..i + 400])
            .expect("the impl");
        assert!(imp.contains("fn cancelled(&self) -> bool"), "{imp}");
        assert!(
            imp.contains("super::deploy_superseded(self.op_id)"),
            "{imp}"
        );
        assert!(
            imp.contains("fn step(&self, _key: &str, _status: &str) {}"),
            "{imp}"
        );
    }

    #[test]
    fn a_busy_site_lock_is_the_steps_warning_code() {
        assert_eq!(camouflage_warn_code("CAMOUFLAGE_BUSY"), "CAMOUFLAGE_BUSY");
        assert_eq!(
            camouflage_warn_code("SSH_DEPLOY_CANCELLED|restored"),
            "SSH_DEPLOY_CANCELLED"
        );
    }

    #[test]
    fn a_bad_non_connect_code_is_reported_against_its_own_field() {
        let settings = settings_from_payload(r#","nonConnectAuthFailureStatusCode":200"#);
        let err = validate_endpoint_settings(&settings).expect_err("200 is not allowed");
        assert!(
            err.contains("non_connect_auth_failure_status_code"),
            "{err}"
        );
        assert!(!err.starts_with("auth_failure_status_code must"), "{err}");
        assert!(err.contains("200"), "{err}");
    }

    #[test]
    fn a_bad_connect_code_keeps_its_message_and_valid_codes_pass_for_both_keys() {
        let mut settings = settings_from_payload("");
        settings.auth_failure_status_code = 200;
        let err = validate_endpoint_settings(&settings).expect_err("200 is not allowed");
        assert!(err.starts_with("auth_failure_status_code must"), "{err}");

        for code in [403u16, 404, 405, 407] {
            let mut ok = settings_from_payload("");
            ok.auth_failure_status_code = code;
            ok.non_connect_auth_failure_status_code = Some(code);
            assert!(validate_endpoint_settings(&ok).is_ok(), "{code} must pass");
        }
    }

    #[test]
    fn test_every_chooser_value_lands_in_the_non_connect_key_with_connect_code_407() {
        for code in [407u16, 405, 404, 403] {
            let settings =
                settings_from_payload(&format!(r#","nonConnectAuthFailureStatusCode":{code}"#));
            assert!(
                validate_endpoint_settings(&settings).is_ok(),
                "{code} must validate"
            );
            let vpn = build_intended_vpn_toml(&settings);
            let doc: toml::Value = toml::from_str(&vpn).expect("intended vpn.toml must parse");
            assert_eq!(
                doc["auth_failure_status_code"].as_integer(),
                Some(407),
                "CONNECT code must stay 407 for chooser value {code}"
            );
            assert_eq!(
                doc["non_connect_auth_failure_status_code"].as_integer(),
                Some(i64::from(code)),
                "chooser value {code} must reach the non-CONNECT key"
            );
        }
    }

    #[test]
    fn test_non_connect_code_outside_the_whitelist_is_rejected() {
        for code in [200u16, 401, 500, 0] {
            let settings =
                settings_from_payload(&format!(r#","nonConnectAuthFailureStatusCode":{code}"#));
            assert!(
                validate_endpoint_settings(&settings).is_err(),
                "{code} must be rejected before any server write"
            );
        }
    }

    #[test]
    fn test_config_divergence_is_truthful_for_the_non_connect_line() {
        let with_line = build_intended_vpn_toml(&settings_from_payload(
            r#","nonConnectAuthFailureStatusCode":404"#,
        ));
        let without_line = build_intended_vpn_toml(&settings_from_payload(""));
        assert!(
            config_diverges(&without_line, &with_line),
            "an existing vpn.toml lacking the new line differs from the intended one"
        );
        assert!(!config_diverges(&with_line, &with_line));
    }

    #[test]
    fn test_vpn_toml_allow_private_network_is_constant_false() {
        // 06-uat install-wizard slimming: the Allow-private toggle was REMOVED. The
        // value is now hard-coded from ALLOW_PRIVATE_NETWORK_DEFAULT (= false, safe) —
        // LAN exposure is no longer opt-in. The written line is always `= false`.
        let settings = test_settings();
        let vpn = build_intended_vpn_toml(&settings);
        assert!(
            vpn.contains("allow_private_network_connections = false"),
            "allow_private_network_connections must always be the hard-coded false"
        );
        assert!(
            !vpn.contains("allow_private_network_connections = true"),
            "allow_private_network_connections must never be true (toggle removed)"
        );
    }

    #[test]
    fn test_vpn_toml_ipv6_available_is_constant_true() {
        // 06-uat install-wizard slimming: the IPv6 toggle was HIDDEN but the feature
        // stays ON — the value is hard-coded from IPV6_AVAILABLE_DEFAULT (= true), so
        // the written vpn.toml is unchanged.
        let settings = test_settings();
        let vpn = build_intended_vpn_toml(&settings);
        assert!(
            vpn.contains("ipv6_available = true"),
            "ipv6_available must always be the hard-coded true (feature hidden but kept ON)"
        );
    }

    #[test]
    fn test_vpn_toml_no_metrics_or_socks5_sections() {
        // 06-uat install-wizard slimming: the Metrics + SOCKS5 settings were removed
        // end-to-end, so neither section can ever appear and egress is always direct.
        let settings = test_settings();
        let vpn = build_intended_vpn_toml(&settings);
        assert!(
            !vpn.contains("[metrics]"),
            "[metrics] section must never be written (setting removed)"
        );
        assert!(
            !vpn.contains("socks5"),
            "no socks5 may ever appear (setting removed)"
        );
        assert!(
            vpn.contains("[forward_protocol]") && vpn.contains("direct = {}"),
            "egress must always be the default direct [forward_protocol] table"
        );
    }

    #[test]
    fn test_validate_endpoint_settings_rejects_bad_auth_code() {
        let mut settings = test_settings();
        settings.auth_failure_status_code = 200;
        assert!(
            validate_endpoint_settings(&settings).is_err(),
            "a non-407/405 auth_failure_status_code must be rejected"
        );
    }

    /// E-01: the install-time export is written with `profile_store::write_new` under the branded
    /// name, and a data-root profile written that way keeps no password in the file. The deploy
    /// step itself needs an SSH session, so this drives the same two calls it makes.
    #[test]
    fn the_deploy_export_leaves_its_password_only_in_the_store_e01() {
        let folder = crate::ssh::user_data_dir()
            .join(format!("deploy-e01-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&folder).unwrap();
        let root = crate::profile_store::TestProfileRoot::new(&folder);
        let path = folder.join(client_config_filename(
            &format!("e01-{}", uuid::Uuid::new_v4().simple()),
            None,
        ));
        crate::profile_store::write_new(
            &path,
            b"[endpoint]\nhostname = \"h.example\"\nusername = \"u\"\npassword = \"pw\"\n",
        )
        .unwrap();
        crate::profile_store::assert_stripped_and_stored(&path, "pw");
        drop(root);
        std::fs::remove_dir_all(&folder).ok();
    }

    /// The deploy export step writes through the profile store, which is what the test above
    /// proves strips the password.
    #[test]
    fn the_deploy_export_step_writes_through_the_profile_store_e01() {
        // Only the production half: the needle below also sits in this test's own body.
        let source = include_str!("deploy.rs").replace("\r\n", "\n");
        let (production, _tests) = source
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("the test module marker");
        assert!(
            production.contains(
                "crate::profile_store::write_new(&client_config_path, client_toml.as_bytes())"
            ),
            "the deploy export no longer goes through profile_store::write_new"
        );
    }

    /// D-29: the install-time save names only the file, never the data folder of the account.
    #[test]
    fn the_deploy_save_step_logs_only_the_file_name() {
        let source = include_str!("deploy.rs").replace("\r\n", "\n");
        let (production, _tests) = source
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("the test module marker");
        let lines: Vec<&str> = production
            .lines()
            .filter(|l| l.contains("Config saved:"))
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("{saved_name}"), "{}", lines[0]);
        assert!(!lines[0].contains("config_path_str"), "{}", lines[0]);
    }

    // ─── Phase 40 (CONN-11, D-23 / D-23a / D-24, R-08): dual-stack install ─────

    /// Production half of this file (the test module spells its own needles).
    fn production_source() -> String {
        include_str!("deploy.rs")
            .replace("\r\n", "\n")
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("the test module marker")
            .0
            .to_string()
    }

    /// Body of one production function, from its signature prefix to the closing brace at
    /// column 0.
    fn production_fn_body(signature_prefix: &str) -> String {
        let production = production_source();
        let rest = production
            .split_once(signature_prefix)
            .unwrap_or_else(|| panic!("no production fn {signature_prefix}"))
            .1;
        rest.split("\n}\n").next().expect("fn body").to_string()
    }

    #[test]
    fn resolve_wizard_listen_address_table() {
        let r = resolve_wizard_listen_address;
        // a fresh server with usable IPv6 gets one dual-stack socket on the same port
        assert_eq!(r("0.0.0.0:443", true, None, false), "[::]:443");
        assert_eq!(r("0.0.0.0:8443", true, None, false), "[::]:8443");
        // no usable IPv6: exactly today's value
        assert_eq!(r("0.0.0.0:443", false, None, false), "0.0.0.0:443");
        // a typed address is respected
        assert_eq!(r("203.0.113.5:443", true, None, false), "203.0.113.5:443");
        assert_eq!(r("[::]:443", true, None, false), "[::]:443");
        // Pitfall 5: a re-run keeps the existing default or dual-stack value (no divergence stop)
        assert_eq!(
            r("0.0.0.0:443", true, Some("0.0.0.0:443"), false),
            "0.0.0.0:443"
        );
        assert_eq!(r("0.0.0.0:443", false, Some("[::]:443"), false), "[::]:443");
        assert_eq!(
            r("0.0.0.0:443", true, Some("[::]:443\n"), false),
            "[::]:443"
        );
        // an overwrite or an unfinished install writes the dual-stack value
        assert_eq!(
            r("0.0.0.0:443", true, Some("0.0.0.0:443"), true),
            "[::]:443"
        );
        // another existing value diverges as today (the request is kept, never a new value)
        assert_eq!(
            r("0.0.0.0:443", true, Some("203.0.113.5:443"), false),
            "0.0.0.0:443"
        );
        // an empty or whitespace existing value is no value
        assert_eq!(r("0.0.0.0:443", true, Some("  "), false), "[::]:443");
        // junk is returned unchanged for the validator to refuse
        assert_eq!(r("not an address", true, None, false), "not an address");
    }

    #[test]
    fn ipv6_steps_sit_between_env_check_configure_and_export() {
        let production = production_source();
        let body = production
            .split_once("pub async fn deploy_server(")
            .expect("deploy_server")
            .1;
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("deploy_server lacks {needle}"))
        };
        let env = at("deploy_check_env(");
        let probe = at("server_ipv6::probe_ipv6(");
        let resolve = at("resolve_wizard_listen_address(");
        let configure = at("deploy_configure(&handle");
        assert!(
            env < probe && probe < configure,
            "the probe sits between the env check and configure"
        );
        assert!(
            env < resolve && resolve < configure,
            "the resolution sits between the env check and configure"
        );
        let site = at("handle = deploy_session_after_site(");
        let confirm = at("deploy_confirm_dual_stack(");
        let export = at("deploy_export_config(&handle");
        assert!(
            site < confirm && confirm < export,
            "the confirmation sits after the site step and before the export"
        );
    }

    #[test]
    fn deploy_export_config_builds_its_addresses_through_the_shared_builder() {
        let body = production_fn_body("async fn deploy_export_config(");
        assert!(body.contains("export_address_args("), "{body}");
        assert!(body.contains("validate_export_port("), "{body}");
        assert!(
            !body.contains(".split(':')"),
            "the port is no longer split off the listen address by hand: {body}"
        );
    }

    // ─── Phase 40 (CONN-11, D-23a, Pitfall 1): silent fallback and the IPv6 firewall ────

    use crate::ssh::server::script_harness::ScriptHarness;
    use crate::ssh::server::server_ipv6::Ipv6Firewall;

    const VPN_TOML: &str = crate::ssh::ENDPOINT_CONFIG;

    #[test]
    fn listen_fallback_rewrites_only_the_dual_stack_line() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let before = "listen_address = \"[::]:443\"\nipv6_available = true\nauth_failure_status_code = 407\n\n[reverse_proxy]\nserver_address = \"10.0.0.5:3000\"\npath_mask = \"/app\"\n";
        h.write(VPN_TOML, before);
        let script = build_listen_fallback("sudo ", 443);
        let run = h.run(&script);
        assert_eq!(run.status, 0, "{run:?}");
        assert!(run.printed("LISTEN_FALLBACK_OK"), "{run:?}");
        assert_eq!(
            h.read(VPN_TOML),
            before.replace("[::]:443", "0.0.0.0:443"),
            "only the listen line changes"
        );
        assert!(run.called("systemctl restart trusttunnel"), "{run:?}");
    }

    #[test]
    fn listen_fallback_leaves_other_listen_values_alone() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        for text in [
            "listen_address = \"203.0.113.5:443\"\nipv6_available = true\n",
            "listen_address = \"[::]:8443\"\nipv6_available = true\n",
            "# listen_address = \"[::]:443\"\nlisten_address = \"0.0.0.0:443\"\n",
        ] {
            h.write(VPN_TOML, text);
            h.run(&build_listen_fallback("sudo ", 443));
            assert_eq!(h.read(VPN_TOML), text, "an anchored match changes nothing");
        }
    }

    /// N3: the sed may match nothing (an administrator's own listen address). The script must
    /// then neither restart the endpoint nor claim success.
    #[test]
    fn listen_fallback_reports_ok_only_when_the_config_really_holds_the_ipv4_line() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        for text in [
            "listen_address = \"203.0.113.5:443\"
ipv6_available = true
",
            "listen_address = \"[::]:8443\"
ipv6_available = true
",
            "ipv6_available = true
",
        ] {
            h.write(VPN_TOML, text);
            let run = h.run(&build_listen_fallback("sudo ", 443));
            assert!(!run.printed("LISTEN_FALLBACK_OK"), "{text:?}: {run:?}");
            assert!(
                !run.called("systemctl restart trusttunnel"),
                "{text:?}: {run:?}"
            );
            assert_eq!(h.read(VPN_TOML), text);
        }
    }

    /// N3: the install's final dual-stack confirmation uses the same checked fallback as the start
    /// step (rewrite verified, restart, `is-active`), not a bare script whose result is dropped.
    #[test]
    fn the_confirm_step_reuses_the_checked_fallback() {
        let body = production_fn_body("async fn deploy_confirm_dual_stack(");
        assert!(body.contains("deploy_try_ipv4_fallback("), "{body}");
        assert!(!body.contains("build_listen_fallback("), "{body}");
    }

    #[test]
    fn listen_fallback_carries_numbers_and_constants_only() {
        let script = build_listen_fallback("", 8443);
        assert!(script.contains("8443"), "{script}");
        assert!(script.contains(crate::ssh::ENDPOINT_CONFIG), "{script}");
        assert!(!script.contains("ufw"), "{script}");
    }

    #[test]
    fn dual_stack_export_decision_table() {
        let v6: std::net::Ipv6Addr = "2001:db8::1".parse().expect("documentation address");
        let firewalls = [
            Ipv6Firewall::UfwV6On,
            Ipv6Firewall::UfwV6Off,
            Ipv6Firewall::Ip6tablesRestrictive,
            Ipv6Firewall::Open,
        ];
        let flags = [true, false];
        for listener in flags {
            for v4 in flags {
                for v6_accept in flags {
                    for firewall in firewalls {
                        for opened in flags {
                            for address in [Some(v6), None] {
                                let (export, fallback) = dual_stack_export_decision(
                                    listener,
                                    (v4, v6_accept),
                                    firewall,
                                    opened,
                                    address,
                                );
                                let serving = listener && v4 && v6_accept;
                                let firewall_ok = match firewall {
                                    Ipv6Firewall::UfwV6On | Ipv6Firewall::Open => true,
                                    Ipv6Firewall::Ip6tablesRestrictive => opened,
                                    Ipv6Firewall::UfwV6Off => false,
                                };
                                let wanted = if serving && firewall_ok {
                                    address
                                } else {
                                    None
                                };
                                assert_eq!(
                                    export, wanted,
                                    "{listener} {v4} {v6_accept} {firewall:?} {opened} {address:?}"
                                );
                                assert_eq!(
                                    fallback, !serving,
                                    "{listener} {v4} {v6_accept} {firewall:?} {opened}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn ipv4_fallback_port_only_for_the_default_request() {
        assert_eq!(ipv4_fallback_port("0.0.0.0:443", "[::]:443"), Some(443));
        assert_eq!(ipv4_fallback_port("0.0.0.0:8443", "[::]:8443"), Some(8443));
        // the user typed the dual-stack address himself: nothing to fall back from
        assert_eq!(ipv4_fallback_port("[::]:443", "[::]:443"), None);
        assert_eq!(ipv4_fallback_port("0.0.0.0:443", "0.0.0.0:443"), None);
        assert_eq!(
            ipv4_fallback_port("203.0.113.5:443", "203.0.113.5:443"),
            None
        );
        assert_eq!(ipv4_fallback_port("0.0.0.0:443", "[::]:80"), None);
        assert_eq!(ipv4_fallback_port("0.0.0.0:443", "[::]:x"), None);
    }

    #[test]
    fn ipv6_paths_emit_nothing_the_user_can_see() {
        let production = production_source();
        let step_25 = production
            .split_once("// ── Step 2.5")
            .expect("step 2.5")
            .1
            .split_once("// ── Step 3")
            .expect("step 3")
            .0
            .to_string();
        let blocks = [
            (
                "deploy_confirm_dual_stack",
                production_fn_body("async fn deploy_confirm_dual_stack("),
            ),
            (
                "deploy_try_ipv4_fallback",
                production_fn_body("async fn deploy_try_ipv4_fallback("),
            ),
            ("step 2.5", step_25),
        ];
        for (name, body) in &blocks {
            for banned in [
                "emit_step(",
                "emit_log(",
                "exec_command(",
                "exec_command_cancellable(",
                "eprintln!",
                "println!",
                "tracing::",
                "log::",
            ] {
                assert!(
                    !body.contains(banned),
                    "{name} must stay silent, found {banned}"
                );
            }
        }
        // every IPv6 read and write of the confirmation runs quiet
        let confirm = &blocks[0].1;
        assert!(confirm.contains("exec_command_quiet("), "{confirm}");
        assert!(
            confirm.contains("build_loopback_accept_check("),
            "{confirm}"
        );
        assert!(confirm.contains("build_ip6tables_open("), "{confirm}");
        assert!(confirm.contains("IP6_OPEN_OK"), "{confirm}");
        assert!(confirm.contains("dual_stack_export_decision("), "{confirm}");
        // the firewall work is limited to the tagged ip6tables opening (K9, T-40-78)
        for banned in ["ufw", "/etc/default", "reload", "ssh_port", "params.port"] {
            assert!(!confirm.contains(banned), "{confirm}");
        }
    }

    #[test]
    fn the_start_step_falls_back_before_its_diagnostics_and_only_when_given_a_port() {
        let body = production_fn_body("async fn deploy_start_service(");
        let fallback = body
            .find("deploy_try_ipv4_fallback(")
            .expect("the start step runs the silent fallback");
        let diagnostics = body.find("journalctl").expect("the error diagnostics");
        assert!(fallback < diagnostics, "the fallback comes first");
        assert!(
            body.contains("if let Some(port) = ipv4_fallback"),
            "only when the caller passed an IPv4 fallback: {body}"
        );
        assert!(
            body.contains("SSH_SERVICE_START_FAILED"),
            "a failed fallback keeps the existing error path"
        );
        let production = production_source();
        assert!(
            production.contains("ipv4_fallback: Option<u16>,"),
            "the fallback port is an optional u16"
        );
        // the existing start-warning is not shown while a silent fallback is possible
        assert!(
            body.contains("svc_code != 0 && ipv4_fallback.is_none()"),
            "{body}"
        );
    }
}
