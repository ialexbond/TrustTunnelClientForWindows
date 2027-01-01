use super::super::sanitize::*;
use super::super::*;
use super::root_script::{has, wrap};
use super::server_camouflage::as_root;
use super::user_files::{
    add_user, change_user, read_file, replace_file, Changed, UserChange, RULES_FILE,
};
use russh::client;

/// Derive the `partial` flag from the per-stage install probe (WIZARD-02;
/// round-2 finding G). A server is "partial" when the binary is present
/// but the full official install chain is NOT complete: any config/cert artifact
/// missing, OR the systemd unit exists but is not enabled, OR the service is not
/// active. Pure fn so it is unit-testable under `cargo test --lib` without a live
/// SSH server.
///
/// FINDING G: `unit_exists && !unit_enabled` counts as partial — a unit that was
/// created but never `systemctl enable --now`d is NOT a complete install. The
/// frontend `resolveResume` consumes `unitExists`/`unitEnabled` distinctly, so the
/// probe reports both and `partial` folds them in.
///
/// Scope (LOW #13): assumes the CANONICAL `/opt/trusttunnel` install dir + default
/// filenames (`ENDPOINT_DIR`). Upstream `install.sh -o DIR` / custom `setup_wizard`
/// install paths are OUT OF SCOPE for this resume probe.
#[allow(clippy::too_many_arguments)]
fn derive_partial(
    binary: bool,
    credentials: bool,
    rules: bool,
    vpn: bool,
    hosts: bool,
    cert: bool,
    unit_exists: bool,
    unit_enabled: bool,
    unit_active: bool,
) -> bool {
    // Not installed at all → not "partial", it's a clean slate.
    if !binary {
        return false;
    }
    // Binary present: complete only when EVERY artifact is present AND the unit is
    // present + enabled + active. Anything missing (including a present-but-not-
    // enabled unit, finding G) is a partial install.
    let complete =
        credentials && rules && vpn && hosts && cert && unit_exists && unit_enabled && unit_active;
    !complete
}

/// Probe a single `test -f`-style artifact answer for `TT_EXISTS`.
fn probe_exists(raw: &str) -> bool {
    raw.trim().contains("TT_EXISTS")
}

/// Check if TrustTunnel is already installed on the server.
/// Returns JSON with per-stage idempotent "done?" booleans mirroring the REAL
/// install artifact chain (WIZARD-02): installed/version/serviceActive/
/// users (existing) PLUS binaryInstalled, credentialsExist, rulesExist,
/// vpnConfigExists, hostsConfigExists, certPresent, unitExists, unitEnabled, and
/// a derived `partial`. The frontend `resolveResume` keys off these.
/// NOTE: Uses direct connect (NOT pooled) — initial check before pool exists.
pub async fn check_server_installation(
    app: &tauri::AppHandle,
    params: SshParams,
) -> Result<serde_json::Value, String> {
    let handle = params.connect_with_app(app.clone()).await?;

    // The panel and the wizard do everything as root. A login that cannot is told so here, and not
    // by the first command that fails.
    let sudo = detect_sudo(&handle, app).await;
    require_sudo(&handle, sudo).await?;

    // Check for binary
    let (bin_check, _bin_code) = exec_command(
        &handle,
        app,
        &format!(
            "{sudo}test -f {bin} && echo TT_EXISTS || echo TT_MISSING",
            bin = ENDPOINT_BINARY
        ),
    )
    .await?;
    let installed = bin_check.trim().contains("TT_EXISTS");

    // Get version if installed
    let version = if installed {
        let (ver, _) = exec_command(
            &handle,
            app,
            &format!(
                "{sudo}{bin} --version 2>/dev/null || true",
                bin = ENDPOINT_BINARY
            ),
        )
        .await?;
        ver.trim().to_string()
    } else {
        String::new()
    };

    // Check service status (existing — kept verbatim).
    let (svc_status, _) = exec_command(
        &handle,
        app,
        "systemctl is-active trusttunnel 2>/dev/null || echo inactive",
    )
    .await?;
    let service_active = svc_status.trim() == "active";

    // A server whose VPN does not run may be the relay of another one. The panel shows it as a
    // relay: a start or an install of the VPN here would take the relay's port.
    let relay = if service_active {
        None
    } else {
        super::server_relay_flow::relay_self(&handle, sudo).await?
    };

    // ── Per-stage artifact probe mirroring the REAL install chain ──
    // Batch all the cheap `test -f` checks into ONE script so we do not pay N SSH
    // round-trips. The script echoes a labelled TT_EXISTS / TT_MISSING line per
    // artifact; we parse the labels back out. The systemd `is-enabled` answer is
    // included in the same script.
    //
    // The cert is considered present when EITHER the Let's Encrypt live/ symlink
    // exists for any host OR the local certs/cert.pem copy exists (mirrors the two
    // cert layouts `build_configure_commands` writes — letsencrypt live/ vs
    // self-signed/provided certs/).
    //
    // Scope (LOW #13): canonical ENDPOINT_DIR only — see `derive_partial` doc.
    let (
        binary_installed,
        credentials_exist,
        rules_exist,
        vpn_config_exists,
        hosts_config_exists,
        cert_present,
        unit_exists,
        unit_enabled,
        shipped_versions,
        listen_port,
    ) = if installed {
        // WR-04 / round-2 finding J: dynamically-generated UUID heredoc delimiter
        // for the multi-line probe script — never a static delimiter. The body is
        // single-quoted so the writing shell performs no expansion; the labels are
        // literal and parsed back out below.
        let delim = format!("PROBE_EOF_{}", uuid::Uuid::new_v4().simple());
        // Round-2 finding A: the probe SHELL CONSTRUCTION is extracted
        // into a pure helper so a backend snapshot test can pin it against the real
        // /opt/trusttunnel → config → cert → systemd artifact chain without a live
        // server (mocked frontend flows do not cover this).
        let probe_script = build_probe_script(sudo, &delim);
        let (probe_out, _) = exec_command(&handle, app, &probe_script).await?;
        // Parse the labelled lines back into booleans.
        let line_for = |label: &str| -> bool {
            probe_out
                .lines()
                .find(|l| l.trim_start().starts_with(label))
                .map(probe_exists)
                .unwrap_or(false)
        };
        (
            line_for("BINARY"),
            line_for("CREDENTIALS"),
            line_for("RULES"),
            line_for("VPNCFG"),
            line_for("HOSTSCFG"),
            line_for("CERT"),
            line_for("UNIT"),
            line_for("ENABLED"),
            crate::ssh::endpoint_release::shipped_for(
                super::root_script::value(&probe_out, "ARCH").unwrap_or_default(),
            ),
            listen_port_of(&probe_out),
        )
    } else {
        (
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            Vec::new(),
            None,
        )
    };

    // Get list of VPN users from credentials.toml
    let users: Vec<String> = if installed {
        super::user_files::user_names(&handle).await?
    } else {
        vec![]
    };

    // Phase 39 (D-07): one read-only probe so the overview can mark a due MTProto upgrade
    // without waiting for the Service tab. Any failure reads as false.
    let mtproto_fix_available =
        super::server_mtproto::probe_mtproto_fix_available(&handle, sudo).await;

    handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();

    let partial = derive_partial(
        binary_installed,
        credentials_exist,
        rules_exist,
        vpn_config_exists,
        hosts_config_exists,
        cert_present,
        unit_exists,
        unit_enabled,
        service_active,
    );

    Ok(serde_json::json!({
        "installed": installed,
        "version": version,
        "serviceActive": service_active,
        // Null when it could not be read: the panel then says nothing about a silent port.
        "listenPort": listen_port,
        "users": users,
        // Per-stage idempotent probe — additive only, existing callers
        // (ServerPanel) ignore the new keys. unitExists/unitEnabled are DISTINCT
        // (finding G).
        "binaryInstalled": binary_installed,
        "credentialsExist": credentials_exist,
        "rulesExist": rules_exist,
        "vpnConfigExists": vpn_config_exists,
        "hostsConfigExists": hosts_config_exists,
        "certPresent": cert_present,
        "unitExists": unit_exists,
        "unitEnabled": unit_enabled,
        "partial": partial,
        // Phase 43: the pinned official release and the app's own build, as far as they fit.
        "shippedVersions": shipped_versions,
        // Phase 39 (D-07): true only for an app-installed MTProto proxy with an upgrade due.
        "mtprotoFixAvailable": mtproto_fix_available,
        "relay": relay,
    }))
}

/// Build the per-stage artifact probe SHELL CONSTRUCTION (round-2
/// finding A). Pure fn → unit-testable under `cargo test --lib` so a snapshot test
/// can pin the constructed shell against the REAL deploy artifact chain
/// (`/opt/trusttunnel` → the four config files → cert layout → systemd unit) WITHOUT
/// a live SSH server. Mocked frontend `invoke` flows cannot verify this — the
/// server-truth model must not silently drift from what deploy actually writes.
///
/// `delim` is a dynamically-generated `PROBE_EOF_<uuid>` heredoc delimiter (WR-04 /
/// round-2 finding J — never a static delimiter). The body is single-quoted so the
/// WRITING shell performs no expansion; the labels are parsed back out by the caller.
pub(crate) fn build_probe_script(sudo: &str, delim: &str) -> String {
    let dir = ENDPOINT_DIR;
    format!(
        r#"{sudo}bash << '{delim}'
emit() {{ test -f "$1" && echo "$2 TT_EXISTS" || echo "$2 TT_MISSING"; }}
emit "{dir}/trusttunnel_endpoint" BINARY
emit "{dir}/credentials.toml" CREDENTIALS
emit "{dir}/rules.toml" RULES
emit "{dir}/vpn.toml" VPNCFG
emit "{dir}/hosts.toml" HOSTSCFG
# cert: LE live/ symlink (any host) OR local certs/cert.pem
if ls /etc/letsencrypt/live/*/fullchain.pem >/dev/null 2>&1 || test -f "{dir}/certs/cert.pem"; then
  echo "CERT TT_EXISTS"
else
  echo "CERT TT_MISSING"
fi
# systemd unit file present?
emit "/etc/systemd/system/trusttunnel.service" UNIT
# systemd unit enabled? (is-enabled prints "enabled" when enabled)
if systemctl is-enabled trusttunnel >/dev/null 2>&1; then
  echo "ENABLED TT_EXISTS"
else
  echo "ENABLED TT_MISSING"
fi
echo "ARCH=$(uname -m)"
echo "LISTEN=$(grep -oP '^\s*listen_address\s*=\s*"\K[^"]+' "{dir}/vpn.toml" 2>/dev/null)"
{delim}"#
    )
}

/// The port the VPN listens on for its users, out of the answer of `build_probe_script`. None behind
/// another program of the server: only that one knows its port.
fn listen_port_of(probe: &str) -> Option<u16> {
    let raw = super::root_script::value(probe, "LISTEN")?;
    let inside = |at: std::net::SocketAddr| at.ip().is_loopback();
    if raw.trim().parse().is_ok_and(inside) {
        return None;
    }
    super::server_ipv6::parse_listen_setting(raw).map(|(port, _)| port)
}

/// Build the EXTENDED, OWNERSHIP-SCOPED cleanup commands appended to the uninstall
/// script (D-04 full clean slate + round-2 finding A + round-3 HIGH A).
///
/// "Start over" must be a GENUINELY full clean slate — but firewall removal must be
/// OWNERSHIP-SCOPED so it never clobbers a pre-existing admin firewall opening on the
/// user's own server. This helper produces:
///   (i)   Let's Encrypt state removal (certbot delete + rm -rf the live/archive/
///         renewal entries for {host}), so a re-issue is clean.
///   (ii)  ufw rules removed BY COMMENT: parse `ufw status numbered`, find ONLY the
///         lines carrying `trusttunnel-acme` (port 80) / `trusttunnel-tls` (port 443),
///         and `ufw --force delete <number>` each in DESCENDING order (so deleting one
///         does not renumber the next target). NEVER a broad `ufw --force delete allow
///         80/tcp` — that broad form matches an admin's bare rule and is FORBIDDEN.
///   (iii) iptables rules removed BY TAG: `iptables -D ... -m comment --comment
///         trusttunnel-managed` — matches ONLY the rule the (now-tagging) deploy
///         inserted, never an admin's untagged ACCEPT on the same port.
///
/// Pre-tag installs (iptables rules inserted by an OLDER build before tag-on-install)
/// carry NO comment, so the tagged `-D` does NOT match them and they are LEFT
/// untouched — we deliberately do NOT fall back to a broad untagged `-D` (that is
/// exactly the clobber risk). An open port with no service behind it is harmless
/// residue. This narrowing is documented in CONTEXT.md Deferred Ideas.
///
/// `host` is validated upstream by `validate_ssh_host` before it reaches here (no
/// shell metacharacters), so it is safe to interpolate. Pure fn → unit-testable under
/// `cargo test --lib` without a live server.
/// Item 15 (30.1 milestone review) — the domain our install issued its Let's Encrypt
/// certificate for, read out of the server's own `/opt/trusttunnel/hosts.toml`.
///
/// The deploy writes exactly one `[[main_hosts]]` entry (`deploy.rs`) whose `hostname` is
/// the same value it passes to `certbot certonly -d …`, and certbot names the lineage
/// after it. So this entry — not the SSH address — is what the teardown must delete.
///
/// Soft-fail by design: an empty, absent or unparseable file returns `None`, and the
/// caller then omits the certbot arm entirely rather than guessing.
pub(crate) fn parse_issued_domain_from_hosts_toml(content: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        #[serde(default)]
        hostname: String,
    }
    #[derive(serde::Deserialize)]
    struct HostsFile {
        #[serde(default)]
        main_hosts: Vec<Entry>,
    }
    toml::from_str::<HostsFile>(content)
        .ok()?
        .main_hosts
        .into_iter()
        .map(|e| e.hostname)
        .find(|h| !h.trim().is_empty())
        .map(|h| h.trim().to_string())
}

/// Is this a value we may interpolate into a `certbot delete --cert-name …`?
///
/// Whitelist-first, per CLAUDE.md SAFETY-01: `validate_fqdn_sni` accepts ONLY
/// `[A-Za-z0-9.-]`, so every shell metacharacter is rejected by omission. A value read
/// back from the server is untrusted input — the same reasoning as the `ignoreip` client
/// address in `server_security.rs`, which is validated before it lands in a config file.
///
/// Two further shape rules, both about honesty rather than safety:
/// - it must contain a dot: a bare label is not a domain Let's Encrypt would issue for;
/// - it must not be a bare IPv4/IPv6 literal: Let's Encrypt does not issue for addresses,
///   so a lineage by that name cannot exist and deleting it would be theatre.
fn is_deletable_cert_name(domain: &str) -> bool {
    let d = domain.trim();
    if d.is_empty() || validate_fqdn_sni(d).is_err() {
        return false;
    }
    if d.contains(':') {
        return false; // IPv6 literal (also already rejected by the whitelist)
    }
    if d.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return false; // IPv4 literal
    }
    d.contains('.')
}

/// Server-side record of Let's Encrypt lineages that existed BEFORE a fresh install, one domain
/// per line, inside our install marker folder (G-39-33).
///
/// Why it exists: the uninstall, and with it the wizard's cancel rollback, deletes the lineage of
/// the domain in `hosts.toml`. When the administrator had already issued that certificate, it is
/// not ours to delete, and deleting it costs the user a Let's Encrypt issue (the limit is five
/// per name per week, so the reinstall that follows can be refused). A server without this file
/// (installed by an older build) behaves as before: no record means the app issued it.
pub(crate) const CERT_PREEXISTING_PATH: &str = "/opt/trusttunnel/.tt-cert-preexisting";

/// Script that records `domain` in [`CERT_PREEXISTING_PATH`] when a lineage for it exists, run at
/// the start of a FRESH install before the first change. `None` unless `domain` passes the
/// certificate-name whitelist (SAFETY-01): the whitelisted name is the only interpolated input.
///
/// The check and the write run as root inside one `sh -c`, because `/etc/letsencrypt/live` is
/// not readable for a non-root login. The exit status is the write's: a record that could not be
/// written fails the script, and the install stops rather than risk deleting the certificate
/// later. Exact-line match (`grep -qxF`), so a second run adds nothing. The script prints nothing.
pub(crate) fn build_preexisting_cert_record(sudo: &str, domain: &str) -> Option<String> {
    if !is_deletable_cert_name(domain) {
        return None;
    }
    let d = domain.trim();
    Some(format!(
        "{sudo}sh -c 'if [ -d /etc/letsencrypt/live/{d} ]; then mkdir -p {ENDPOINT_DIR} && {{ grep -qxF -- {d} {CERT_PREEXISTING_PATH} 2>/dev/null || echo {d} >> {CERT_PREEXISTING_PATH}; }}; fi'"
    ))
}

/// The line the read of the record adds when the app's renewal job is on the server. No domain
/// looks like it.
const RENEWAL_JOB_SIGN: &str = "renewal-job=ours";

/// Did the app issue the lineage of `domain`? Not when the record lists it (trimmed exact line).
/// A missing record alone proves nothing: 3.2.0 kept none, and it also set servers up with a
/// certificate that came as a file, next to a lineage of the same name that the administrator
/// holds for something else. So the app must have left a sign: the endpoint serves the lineage
/// itself, or our renewal job is there.
pub(crate) fn cert_lineage_owned(record: &str, hosts_toml: &str, domain: &str) -> bool {
    let d = domain.trim();
    let says = |line: &str| record.lines().any(|l| l.trim() == line);
    !says(d)
        && (says(RENEWAL_JOB_SIGN) || hosts_toml.contains(&format!("/etc/letsencrypt/live/{d}/")))
}

/// Allows SSH under a comment that the sweep of our rules does not look for. Behind a router that
/// forwards ports the firewall sees another port than the app dials, so the port of this session on
/// the server itself is allowed too.
fn build_keep_ssh(sudo: &str, ssh_port: u16) -> String {
    [ssh_port.to_string().as_str(), "${SSH_CONNECTION##* }"]
        .map(|port| {
            format!("{sudo}ufw allow {port}/tcp comment 'SSH keep active session' >/dev/null 2>&1 || true")
        })
        .join("; ")
}

pub(crate) fn build_uninstall_extras(
    sudo: &str,
    ssh_port: u16,
    issued_domain: Option<&str>,
    keep_proxy_rule: bool,
) -> String {
    // Item 15 (30.1 milestone review): Step 5b is keyed to the domain the certificate was
    // ACTUALLY issued for, NOT to `host` (the address this SSH session dialled). Keyed to
    // the host it deleted a lineage name that never existed whenever the two differed —
    // a no-op that only pretended to clean up, leaving the real certificate, its archive
    // and its renewal job on the server.
    //
    // With no issued domain (or one that cannot be a Let's Encrypt lineage) the block is
    // OMITTED ENTIRELY rather than falling back to `host`: a delete for a name that was
    // never issued is exactly the pretend-cleanup this finding is about.
    //
    // The SSH host is no longer a parameter at all. Keeping it would leave a value that
    // this builder must never key a deletion to — and an unused parameter that LOOKS
    // load-bearing is the same "the signature promises more than the code does" smell as
    // the defect itself. `ssh_port` stays: the sacred re-assert below genuinely needs it.
    let le_block = match issued_domain {
        Some(domain) if is_deletable_cert_name(domain) => {
            let domain = domain.trim();
            format!(
                r#"echo "=== Step 5b: Remove Let's Encrypt state ({domain}) ==="
{sudo}certbot delete --cert-name {domain} --non-interactive 2>/dev/null || true
{sudo}rm -rf /etc/letsencrypt/live/{domain} /etc/letsencrypt/archive/{domain} /etc/letsencrypt/renewal/{domain}.conf 2>/dev/null || true

"#
            )
        }
        _ => String::new(),
    };
    let keep_ssh = build_keep_ssh(sudo, ssh_port);
    // A Telegram proxy that stays needs its port: its rule carries our name as well, and the sweep
    // would close the port of a proxy that goes on running.
    let keep_proxy = if keep_proxy_rule {
        format!(" | grep -vF '# {}'", super::server_mtproto::UFW_COMMENT)
    } else {
        String::new()
    };
    format!(
        r#"{le_block}echo "=== Step 5c: Remove TrustTunnel ufw rules BY COMMENT (ownership-scoped) ==="
# Delete ONLY rules whose comment marks them as ours. install_firewall tags rules
# with 'SSH (TrustTunnel)' / 'VPN (TrustTunnel)' / 'TrustTunnel VPN' / 'TrustTunnel
# QUIC' / 'HTTP cert renewal (TrustTunnel)', and the deploy stage with
# 'trusttunnel-acme' / 'trusttunnel-tls'. A case-insensitive 'trusttunnel' matches
# all the (TrustTunnel)-tagged ones; 'HTTP cert renewal' also matches the LEGACY
# 80/tcp comment written by older builds (pre this fix). Bare admin rules (no
# TrustTunnel comment) never match → never touched. Highest rule number first so
# renumbering does not shift the next target. NEVER a broad `ufw delete allow <port>`
# (that would clobber an admin's bare rule on the same port).
# BUGFIX (post-UAT): the old pattern grepped only 'trusttunnel-acme|trusttunnel-tls',
# which the install_firewall comments NEVER contain — so NO ufw rule was ever removed
# on uninstall (confirmed on a live server: all TrustTunnel rules survived).
#
# SACRED SSH PORT (post-UAT server-brick fix): install_firewall tags the SSH allow
# 'SSH (TrustTunnel)' (server_security.rs) — which the 'trusttunnel' grep MATCHES, so
# the old sweep DELETED the active SSH port's allow. If ufw then stayed enabled with
# default-deny (marker-less / admin-pre-active ufw — Step 5e below), the port was left
# closed → SSH timed out from BOTH the app and a terminal (the reported brick). Two
# guards make port {ssh_port} un-closable:
#   (1) RE-ASSERT the allow BEFORE the sweep — idempotent (ufw dedups), so the live
#       session survives even if a later `ufw reload` flushes conntrack mid-script.
#   (2) EXCLUDE the SSH port from the sweep by PORT TOKEN, never by comment tag.
#       A ufw rule's comment is NOT a reliable identifier for the live SSH allow.
#       Two DIFFERENT files write two different strings for the same rule — this
#       script re-asserts 'SSH keep active session' just below, while the security
#       module writes 'SSH (TrustTunnel)' when it opens the port — an earlier
#       release wrote others, and an administrator or any external tooling can
#       retag a rule by hand at any time. The numeric port is the one
#       property that cannot drift, so it is the only trustworthy guard. NEVER
#       relax this back to matching on the comment tag: that is precisely the
#       regression that deleted the active SSH allow and bricked a live server.
#       The `(^|[^0-9])…([^0-9]|$)` anchor stops 22 from matching
#       2222 / 443 from matching 4433, and the trailing space/`(v6)` is `[^0-9]` so
#       BOTH the v4 rule and its IPv6 twin are spared.
if command -v ufw >/dev/null 2>&1; then
  # Re-assert the SSH allow BEFORE the sweep, but only when ufw is ACTIVE — an inactive
  # ufw has no lockout to defend against, and we must not write a rule into an admin's
  # stored-but-inactive ruleset (ownership boundary, LOW-4). Idempotent when active.
  # `-w` matches the WHOLE word «active» so the «inactive» status never false-matches.
  if LANGUAGE=C {sudo}ufw status 2>/dev/null | head -1 | grep -qiw active; then
    {keep_ssh}
  fi
  # Delete via `ufw --force delete` — NOT `yes | ufw delete`: in this russh exec env `yes`
  # feeds sudo's stdin (not ufw's), the confirm is never answered, and NOTHING is deleted
  # (firewall_delete_rule documents the same trap — MEDIUM-3).
  #
  # H-03: EXCLUDE the D-05 pre-allow rules (comment 'pre-existing admin service
  # (TrustTunnel)'). Those rules encode the ADMIN's connectivity — the fold added an
  # `ufw allow <port>/tcp` for each service the admin already ran, so `default deny
  # incoming` on the ufw WE enabled would not firewall it off. The old sweep matched
  # them via the case-insensitive 'trusttunnel' grep and deleted them EVEN WHEN ufw is
  # kept active (user unchecked «Брандмауэр»), re-locking-out the admin's service —
  # exactly the Pitfall-1 lockout D-05 was built to prevent, on the uninstall side.
  # When ufw IS purged/disabled these rules vanish with the firewall anyway, so never
  # deleting them here is correct under every branch.
  for tt_num in $(LANGUAGE=C {sudo}ufw status numbered 2>/dev/null | grep -iE 'trusttunnel|HTTP cert renewal' | grep -vE 'pre-existing admin service'{keep_proxy} | grep -vE '(^|[^0-9]){ssh_port}/tcp([^0-9]|$)' | grep -vE "(^|[^0-9])${{SSH_CONNECTION##* }}/tcp([^0-9]|$)" | grep -oE '^\[[ ]*[0-9]+\]' | grep -oE '[0-9]+' | sort -rn); do
    {sudo}ufw --force delete "$tt_num" 2>/dev/null || true
  done
fi

echo "=== Step 5d: Remove deploy-inserted iptables ACCEPT rules BY TAG (ownership-scoped) ==="
# Delete ONLY rules tagged `-m comment --comment trusttunnel-managed` — matches our
# rule, never an admin's untagged ACCEPT on the same port.
if command -v iptables >/dev/null 2>&1; then
  {sudo}iptables -D INPUT -p tcp --dport 80 -j ACCEPT -m comment --comment trusttunnel-managed 2>/dev/null || true
  {sudo}iptables -D INPUT -p tcp --dport 443 -j ACCEPT -m comment --comment trusttunnel-managed 2>/dev/null || true
fi
# The IPv6 opening of a dual-stack server (wizard install, panel switch) carries the same tag.
# It is removed by a WALK over the tagged rules, not by port: once /opt/trusttunnel is gone this
# script does not know the VPN port, and the tag alone proves the app added the rule. A rule
# without the tag (an admin's own, the SSH one) never matches, and no ufw setting is touched.
# Globbing stays off while a rule is expanded so a `*` in rule text cannot become a file list.
if command -v ip6tables >/dev/null 2>&1; then
  {sudo}ip6tables -S INPUT 2>/dev/null | grep -E -- '--comment trusttunnel-managed( |$)' | sed -n 's/^-A INPUT /-D INPUT /p' | while IFS= read -r tt_rule; do
    set -f
    {sudo}ip6tables $tt_rule 2>/dev/null || true
    set +f
  done || true
fi
"#
    )
}

/// Shell preamble for `uninstall_server`: STOP an in-progress deploy before
/// removing files (05-UAT 2026-06-09 — "cancel must kill the remote process").
/// Reads the deploy process-group id recorded by `deploy::build_pidfile_record`
/// (/tmp/tt_deploy.pid) and TERM-then-KILLs ONLY that group, then
/// `dpkg --configure -a` heals a half-finished apt transaction left by the
/// interrupted install. The `[ "$TT_PGID" -gt 1 ]` guard means we can never
/// signal our own group or pid/group 0; this is scoped ON PURPOSE so the
/// system's own apt / unattended-upgrades is NEVER touched (we do not broad-kill
/// apt). Pure fn → unit-testable under `cargo test --lib`.
///
/// `-s` and `--` matter: a login that is not root gets the program `kill` through sudo, and that
/// one reads `-TERM -1234` as process -1. It ended every process of the server, SSH included.
pub(crate) fn build_stop_in_progress(sudo: &str) -> String {
    format!(
        r#"echo "=== Step 0: Stop any in-progress TrustTunnel install ==="
if [ -f /tmp/tt_deploy.pid ]; then
  TT_PGID=$(tr -dc 0-9 < /tmp/tt_deploy.pid 2>/dev/null)
  if [ -n "$TT_PGID" ] && [ "$TT_PGID" -gt 1 ] 2>/dev/null; then
    {sudo}kill -s TERM -- -"$TT_PGID" 2>/dev/null || true
    sleep 2
    {sudo}kill -s KILL -- -"$TT_PGID" 2>/dev/null || true
  fi
  {sudo}rm -f /tmp/tt_deploy.pid 2>/dev/null || true
fi
{sudo}dpkg --configure -a 2>/dev/null || true
"#
    )
}

/// 18-10 — build the probe that reports whether OUR ufw/fail2ban INSTALL-markers exist, so
/// the build-time package-purge gate can fire on a LEGACY server (no snapshot). The markers
/// (`/opt/trusttunnel/.tt-installed-{ufw,fail2ban}`) are written by `install_firewall` /
/// `install_fail2ban` ONLY when the package was ABSENT before us → strictly stronger
/// ownership proof than the snapshot. Bare `test -f` → reads no file content (nothing can
/// leak, D-29). Emits fixed tokens parsed by `parse_pkg_marker_probe`. Pure fn →
/// unit-testable under `cargo test --lib`.
pub(crate) fn build_pkg_marker_probe(sudo: &str) -> String {
    format!(
        "{sudo}test -f /opt/trusttunnel/.tt-installed-ufw && echo UFW_PKG_OURS || echo UFW_PKG_NOT_OURS; \
         {sudo}test -f /opt/trusttunnel/.tt-installed-fail2ban && echo F2B_PKG_OURS || echo F2B_PKG_NOT_OURS"
    )
}

/// Parse `build_pkg_marker_probe` output into `(ufw_pkg_ours, fail2ban_pkg_ours)`. Pure fn.
pub(crate) fn parse_pkg_marker_probe(raw: &str) -> (bool, bool) {
    (raw.contains("UFW_PKG_OURS"), raw.contains("F2B_PKG_OURS"))
}

/// Phase 39 (D-23): which add-ons on the server THIS app put there, proven by their install
/// markers. Read by `uninstall_server` and `mtproto_uninstall` BEFORE the teardown, because
/// the full uninstall removes `/opt/trusttunnel` (and every marker in it) in Step 4.
#[derive(Default, Clone)]
pub(crate) struct AddonOwnership {
    /// The `nftables` package was absent before the connection fix and the app installed it.
    pub nftables_pkg_ours: bool,
    /// The app's own site camouflage state exists (`/opt/trusttunnel/camouflage/state`): the
    /// site files, the web-server config and the state folder are the app's to remove (D-21).
    pub camouflage_site_ours: bool,
    /// The app installed the web server (`.tt-installed-nginx`); only then is it purged (D-11).
    pub nginx_pkg_ours: bool,
    /// Phase 42: the domain of a relay whose certificate the app asked for on this server.
    pub relay_cert_domain: Option<String>,
}

/// Probe for the add-on install markers: a bare `test -f` each, so no file content is read
/// (D-29). The three answers are the nftables package marker (in the MTProto home or, for an
/// install of an older build, in the VPN folder), the web-server package marker and
/// the presence of the app's own site state. Fixed tokens, parsed by
/// [`parse_addon_marker_probe`].
pub(crate) fn build_addon_marker_probe(sudo: &str) -> String {
    format!(
        "if {sudo}test -f {nft} || {sudo}test -f {legacy_nft}; then echo NFT_PKG_OURS; else echo NFT_PKG_NOT_OURS; fi; \
         {sudo}test -f {nginx} && echo NGINX_PKG_OURS || echo NGINX_PKG_NOT_OURS; \
         {sudo}test -f {state} && echo CAMO_STATE_PRESENT || echo CAMO_STATE_ABSENT",
        nft = super::server_mtproto_fix::NFTABLES_MARKER_PATH,
        legacy_nft = super::server_mtproto_fix::LEGACY_NFTABLES_MARKER_PATH,
        nginx = super::server_camouflage::NGINX_MARKER_PATH,
        state = super::server_camouflage::CAMOUFLAGE_STATE_PATH,
    )
}

/// Parse [`build_addon_marker_probe`] output. Only a whole-line token counts, so text that
/// merely mentions a token never claims ownership.
pub(crate) fn parse_addon_marker_probe(raw: &str) -> AddonOwnership {
    let token = |wanted: &str| raw.lines().any(|l| l.trim() == wanted);
    AddonOwnership {
        nftables_pkg_ours: token("NFT_PKG_OURS"),
        camouflage_site_ours: token("CAMO_STATE_PRESENT"),
        nginx_pkg_ours: token("NGINX_PKG_OURS"),
        // Read apart from the markers: the domain never goes to the log (D-29).
        relay_cert_domain: None,
    }
}

/// Per-component uninstall selection payload (UN-1, D-01/D-03). Each bool gates ONE
/// teardown branch in `build_uninstall_script`. The DEFAULT (D-03) is «restore to
/// exactly pre-install» → every flag true (remove everything WE installed); the
/// frontend dialog (plan 18-05) sends the user's checkbox state, and an omitted
/// payload defaults to `restore_all` in `uninstall_server`.
///
/// SECURITY (D-INV-2 / D-29): five booleans only — there is no secret-bearing field,
/// so the selection can never carry a credential/telemt secret into the log channel.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UninstallSelection {
    // NOTE (18-UAT): there is intentionally NO `user_configs` field. Users are part of the
    // protocol and are ALWAYS removed with it — the optional «keep users» preserve path was
    // removed (owner decision) because a preserved credential list could not be re-adopted on
    // reinstall. `build_uninstall_script` unconditionally removes the whole install dir.
    /// Remove OUR ufw rules (always, via the comment-scoped sweep). The ufw PACKAGE is
    /// purged only when ALSO snapshot-proves-absent AND marker-present (D-07 triple-gate).
    pub ufw: bool,
    /// Remove OUR fail2ban jail (always). The fail2ban PACKAGE is purged only when ALSO
    /// snapshot-proves-absent AND marker-present (D-07 triple-gate).
    pub fail2ban: bool,
    /// Revert BBR — folded ONLY when the snapshot proves BBR was OFF before us (BBR is
    /// system-global → never revert an admin's pre-existing BBR — D-02b / T-18-15).
    pub bbr: bool,
    /// Remove MTProto (telemt) — folded ONLY when the snapshot proves telemt was ABSENT
    /// before us («old protocol ≠ ours», ownership evidence — D-05 / T-18-16).
    pub mtproto: bool,
}

impl UninstallSelection {
    /// D-03 default: restore to exactly pre-install — remove everything WE installed.
    /// Used when the frontend omits the selection payload (pre-18-05 callers) so the
    /// existing «удалить протокол» keeps its current full-revert behavior.
    pub fn restore_all() -> Self {
        Self {
            ufw: true,
            fail2ban: true,
            bbr: true,
            mtproto: true,
        }
    }

    /// A proxy that carries WEB alone is reached through the VPN's own port. Without the protocol
    /// it serves nobody, so it goes too, ticked or not. One with MTProto lives on without the VPN.
    fn with_a_proxy_of_web_alone(mut self, telemt_toml: &str) -> Self {
        let (kinds, _) = super::server_web_proxy::read_kinds(telemt_toml);
        self.mtproto |= kinds.web && !kinds.mtproto;
        self
    }
}

impl Default for UninstallSelection {
    /// D-03: the honest default is a full restore-to-pre-install (NOT serde's all-false).
    fn default() -> Self {
        Self::restore_all()
    }
}

/// Build the Step-5e fail2ban de-provision block (ownership-scoped). Pure fn so the
/// D-07 package-purge gate is unit-testable.
///
/// `emit_purge=true` → today's two-branch block: WE-installed (marker `$TT_INSTALLED_F2B`)
/// gets the full purge (unban-all BEFORE stop — only a live daemon can unban — then stop,
/// disable, `apt-get purge`, drop `/etc/fail2ban` + the persisted `/var/lib/fail2ban` ban
/// DB); an admin-pre-existing fail2ban keeps the package (scope-unban THIS session's IP on
/// sshd, remove OUR jail.local, reload).
///
/// `emit_purge=false` + `selected=true` (D-06/D-07 conservative: user WANTS fail2ban removed
/// but ownership is unproven — admin's package / snapshot shows present) → NEVER stop/disable/
/// purge the daemon; lift a self-ban of THIS session's IP, remove OUR jail.local, reload so our
/// jail stops being enforced. The admin's fail2ban is left running.
///
/// Both branches that keep the package delete `jail.local` only when it is the app's own text
/// (`build_own_jail_check`). A file with anything else in it is the administrator's: 3.2.0 wrote
/// over it, and every version up to here deleted it with the VPN.
///
/// `selected=false` (WR-2, Phase-18 re-review: user UNCHECKED fail2ban to KEEP brute-force
/// protection) → KEEP-AS-IS: do NOT remove `jail.local`, do NOT reload. Our `jail.local`
/// carries the admin-IP `ignoreip` self-ban whitelist + the chosen preset — deleting it left
/// the kept daemon on distro defaults with the admin's IP un-whitelisted (a later 5-fail SSH
/// typo would self-ban them with no app left to unban). Only lift a self-ban of THIS session's
/// IP as a safety net; the hardened jail stays intact.
pub(crate) fn build_fail2ban_deprovision(sudo: &str, selected: bool, emit_purge: bool) -> String {
    if !selected {
        // WR-2 keep-as-is: preserve our hardened jail.local (incl. the ignoreip whitelist);
        // only lift a self-ban of this session's IP. No jail.local removal, no reload.
        return format!(
            r#"if command -v fail2ban-client >/dev/null 2>&1 || dpkg -s fail2ban >/dev/null 2>&1; then
  # KEEP fail2ban (user unchecked it): leave OUR jail.local + the ignoreip whitelist in place.
  [ -n "$TT_SSH_IP" ] && {sudo}fail2ban-client set sshd unbanip "$TT_SSH_IP" 2>/dev/null || true
fi"#
        );
    }
    let own_jail = super::server_security::build_own_jail_check(sudo);
    if emit_purge {
        format!(
            r#"if command -v fail2ban-client >/dev/null 2>&1 || dpkg -s fail2ban >/dev/null 2>&1; then
  if [ "$TT_INSTALLED_F2B" = "1" ]; then
    # We installed fail2ban (it was absent) → full purge, back to pre-TrustTunnel.
    # Unban EVERYTHING first (we own the whole install) while the daemon is still up.
    {sudo}fail2ban-client unban --all 2>/dev/null || true
    {sudo}systemctl stop fail2ban 2>/dev/null || true
    {sudo}systemctl disable fail2ban 2>/dev/null || true
    # M-01: purge ONLY the named package. The bare system-wide orphan-sweep that used
    # to follow removed EVERY package apt deemed orphaned, including orphans from the
    # admin's own earlier operations, over-reaching beyond "revert what we installed".
    # Dropped (the full rdepends "nothing depends on it" check stays deferred to the
    # live-UAT A1 checkpoint).
    if {sudo}DEBIAN_FRONTEND=noninteractive timeout 120 apt-get purge -y fail2ban -o DPkg::Lock::Timeout=30 </dev/null >/dev/null 2>&1; then
      {sudo}rm -rf /etc/fail2ban 2>/dev/null || true
    else
      # The package stayed, so its settings stay with it: without them it does not start again and
      # the next install of the app finds no folder for its jail. Only the app's own jail goes.
      echo F2B_KEPT
      if {own_jail}; then {sudo}rm -f /etc/fail2ban/jail.local 2>/dev/null || true; fi
    fi
    # Drop the persisted ban DB so a residual boot-time restore can't re-ban the admin.
    {sudo}rm -rf /var/lib/fail2ban 2>/dev/null || true
  else
    # Admin already had fail2ban → keep the package + their jails. Lift ONLY a ban of
    # THIS session's IP on the sshd jail (never `unban --all` — that would clear the
    # admin's other jails), then remove our jail.local + reload.
    [ -n "$TT_SSH_IP" ] && {sudo}fail2ban-client set sshd unbanip "$TT_SSH_IP" 2>/dev/null || true
    if {own_jail}; then
      {sudo}rm -f /etc/fail2ban/jail.local 2>/dev/null || true
      {sudo}systemctl reload fail2ban 2>/dev/null || {sudo}systemctl restart fail2ban 2>/dev/null || true
    fi
  fi
fi"#
        )
    } else {
        format!(
            r#"if command -v fail2ban-client >/dev/null 2>&1 || dpkg -s fail2ban >/dev/null 2>&1; then
  # Conservative (D-06/D-07): the user WANTS fail2ban removed but ownership is unproven
  # (the snapshot shows fail2ban pre-existed / no marker). KEEP the admin's package; NEVER
  # stop/disable/purge their daemon — only lift a self-ban of THIS session's IP on sshd,
  # remove OUR jail.local, and reload so our jail stops being enforced.
  [ -n "$TT_SSH_IP" ] && {sudo}fail2ban-client set sshd unbanip "$TT_SSH_IP" 2>/dev/null || true
  if {own_jail}; then
    {sudo}rm -f /etc/fail2ban/jail.local 2>/dev/null || true
    {sudo}systemctl reload fail2ban 2>/dev/null || {sudo}systemctl restart fail2ban 2>/dev/null || true
  fi
fi"#
        )
    }
}

/// Build the Step-5e ufw de-provision block (ownership-scoped). Pure fn so the D-07
/// package-purge gate is unit-testable.
///
/// `emit_purge=true` → today's block: WE-installed (marker `$TT_INSTALLED_UFW`) → disable
/// (drops all enforcement so purging can never strand SSH) then `apt-get purge`; a
/// pre-existing-but-inactive ufw WE enabled (`$TT_ENABLED_UFW`) → just disable it back to
/// its prior state (keep the admin's package).
///
/// `emit_purge=false` + `selected=true` (D-06/D-07 conservative: user WANTS ufw removed but
/// ownership is unproven) → NEVER purge; only revert an inactive→active flip WE made
/// (`$TT_ENABLED_UFW`) so the admin's prior state is restored.
///
/// `selected=false` (WR-1, Phase-18 re-review: user UNCHECKED ufw to KEEP the firewall) →
/// KEEP-AS-IS: emit NOTHING (no `ufw --force disable`). install_firewall writes
/// `.tt-enabled-ufw` on every install where ufw was not already active, so the old conservative
/// branch would `ufw --force disable` the very firewall the user chose to keep — leaving the
/// server with no packet filtering. The FINAL SACRED SSH re-assert still guarantees the active
/// SSH port stays allowed (D-INV-1); the protocol's own 443/80 rules are removed by the
/// comment-scoped Step 5c sweep regardless.
pub(crate) fn build_ufw_deprovision(sudo: &str, selected: bool, emit_purge: bool) -> String {
    if !selected {
        // WR-1 keep-as-is: leave the firewall exactly as it is (still enabled). Nothing to emit.
        return String::new();
    }
    if emit_purge {
        format!(
            r#"if command -v ufw >/dev/null 2>&1; then
  if [ "$TT_INSTALLED_UFW" = "1" ]; then
    # We installed ufw (was absent → server had no firewall before) → full purge.
    {sudo}ufw --force disable 2>/dev/null || true
    # M-01: purge ONLY ufw — the bare system-wide orphan-sweep that used to follow could
    # cascade-remove the admin's own orphaned packages. Dropped.
    {sudo}DEBIAN_FRONTEND=noninteractive timeout 120 apt-get purge -y ufw -o DPkg::Lock::Timeout=30 </dev/null >/dev/null 2>&1 || echo UFW_KEPT
  elif [ "$TT_ENABLED_UFW" = "1" ]; then
    # ufw pre-existed but was INACTIVE before TrustTunnel enabled it → turn it back
    # off (its prior state). Keep the package — it is the admin's base tool.
    {sudo}ufw --force disable 2>/dev/null || true
  fi
fi"#
        )
    } else {
        format!(
            r#"if command -v ufw >/dev/null 2>&1; then
  # Conservative (D-06/D-07): the user WANTS ufw removed but ownership is unproven (snapshot
  # shows ufw pre-existed / no marker) → KEEP the package, never purge. Only revert an
  # inactive→active flip WE made so the admin's prior state is restored.
  if [ "$TT_ENABLED_UFW" = "1" ]; then
    {sudo}ufw --force disable 2>/dev/null || true
  fi
fi"#
        )
    }
}

/// Build the COMPLETE uninstall script body for «Начать заново» (D-04 full clean
/// slate, OWNERSHIP-SCOPED — round-3 HIGH A). Pure fn → unit-testable under
/// `cargo test --lib` without a live server, mirroring the `build_uninstall_extras`
/// / `build_stop_in_progress` pure-helper pattern.
///
/// COCOON COMPLETENESS (06-16 C-15/C-16/C-18): this script must remove EVERY server
/// path the install can write — see the COCOON MANIFEST doc-comment in `deploy.rs`
/// for the authoritative install-write ↔ uninstall-remove cross-reference, pinned by
/// the `cocoon_manifest_symmetry_every_owned_path_is_removed` unit test. Two LE-path
/// leaks closed here:
///   • C-15: the systemd DROP-IN dir `/etc/systemd/system/trusttunnel.service.d`
///     (created by `deploy.rs` `mkdir -p` for the zero-downtime `ExecReload`) loses the
///     app's own drop-ins by name and is then removed with `rmdir` BEFORE
///     `systemctl daemon-reload` — `rm -f` on the `*.service` glob never matched a `.d`
///     DIRECTORY, so the drop-in survived. LS-P1: `rmdir` keeps the directory when the
///     server owner put a drop-in of their own there.
///   • C-16: the cert-renewal helper `/usr/local/sbin/trusttunnel-cert-renew.sh`
///     (written by `deploy.rs` for cron renewal) is removed — Step 6 only swept
///     `/usr/local/bin` + `/usr/bin`, never `/usr/local/sbin`.
///
/// OWNERSHIP BOUNDARY (C-20): admin-shared apt PACKAGES (certbot/curl/iptables) are
/// deliberately NOT purged — removing a package an admin may rely on is an
/// over-deletion violation. We remove only the host's cert STATE (in
/// `build_uninstall_extras`) and OUR own files. Every removal targets a 100%-ours
/// path (`.service.d` drop-in dir, `/usr/local/sbin/trusttunnel*` glob) — no glob
/// that could match a foreign file.
///
/// SMART SECURITY DE-PROVISION (post-UAT exception to C-20): ufw + fail2ban — which
/// install_firewall / install_fail2ban can apt-install — ARE removed, but scoped by
/// OWNERSHIP MARKERS written at install time under `{dir}` (`.tt-installed-ufw`,
/// `.tt-enabled-ufw`, `.tt-installed-fail2ban`). Read in Step 0.6 BEFORE `{dir}` is
/// removed, applied in Step 5e: purge the PACKAGE only if WE installed it (marker
/// present); otherwise keep the admin's package and remove only OUR ufw rules +
/// fail2ban jail. `ufw --force disable` precedes any purge so the SSH session is
/// never stranded. The ufw rule sweep itself (Step 5c) is comment-scoped and runs
/// regardless of markers (it never touches a bare admin rule).
///
/// `host` is validated upstream by `validate_ssh_host` (whitelist — no shell
/// metacharacters) before reaching here; no NEW free-text SSH-reaching field is
/// introduced by this helper. `build_stop_in_progress` + `build_uninstall_extras`
/// are interpolated in (no inline duplicate of their bodies).
///
/// PHASE 18 — component-selective, snapshot-evidence-gated FULL REVERT (D-01/D-05/D-07):
///   - `selection` — per-component UN-1 checkboxes; each gates one teardown branch.
///   - `snapshot` — the pre-install evidence (18-01). `None` = legacy server (D-06
///     conservative marker-only path).
///   - `telemt_port` — resolved by `uninstall_server` via an explicit telemt.toml read
///     (the `_secret` is read but NEVER logged, D-29); threaded straight into
///     `build_telemt_teardown`. Unused when the MTProto gate does not fire.
///
/// GATES (18-UAT owner principle — remove ONLY what WE created, proven by OUR marker):
///   - MTProto fold (`build_telemt_teardown`): `selection.mtproto` AND `mtproto_is_ours`
///     (the `/opt/trusttunnel/.tt-installed-mtproto` marker OUR install writes). WR-8: the
///     snapshot's "telemt was absent before us" is NO LONGER an authorization — first-touch
///     absence does not prove the CURRENTLY-installed telemt is ours (an admin could have
///     installed their own AFTER us). Since 18-09 every app MTProto install writes the marker,
///     so a normal install is fully removable; an admin's own telemt (no marker) is NEVER
///     folded (D-05). A pre-18-09 app-installed MTProto has no marker until reinstalled.
///   - BBR fold (`build_bbr_revert`): `selection.bbr` AND the `.tt-bbr-prior` ownership marker
///     OUR `enable_bbr` writes (`bbr_prior_marker`) records a revertable algo. WR-8: the
///     snapshot's recorded pre-install value is NO LONGER an authorization to revert (same
///     reasoning). The marker both PROVES ownership and carries the exact prior algo, gated
///     through `bbr_revert_target` so an admin's own BBR / an unknown prior is NEVER reverted
///     (system-global ownership — D-02b preserved).
///   - install dir: ALWAYS removed in full (`rm -rfv {dir}`) — users are part of the protocol
///     and go with it. There is no keep-users option (18-UAT: removed by owner decision, since a
///     preserved credential list could not be re-adopted on reinstall).
///   - Package purge (ufw/fail2ban): emitted only when `selection.<pkg>` AND ownership is
///     proven — 18-10: by the `.tt-installed-{ufw,fail2ban}` install-marker
///     (`ufw_pkg_ours`/`fail2ban_pkg_ours`, written ONLY when the package was ABSENT before
///     us → strictly stronger proof than the snapshot) OR the snapshot proving the package
///     was absent pre-install. A snapshot proving the package PRESENT no longer vetoes when
///     the marker is set (the marker is authoritative). With NEITHER (legacy, admin's
///     pre-existing package) the conservative branch keeps the package. The in-shell
///     `$TT_INSTALLED_*` marker gate stays as a belt-and-suspenders double gate; the
///     rules/jail cleanup stays unconditional. This SUPERSEDES the earlier M-01
///     «never purge without snapshot» — the install-marker is better ownership evidence.
///
/// The FINAL unconditional SACRED SSH-port re-assert stays LAST for EVERY selection combo
/// (D-INV-1) — the MTProto/BBR folds are placed BEFORE it so the SSH allow is the last word.
///
/// The arg list mirrors the deploy artifact chain (dir/svc/ports) plus the two Phase 18
/// inputs (selection + snapshot); bundling them into a struct would not aid readability here,
/// so we allow the lint exactly as `derive_partial` above does.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_uninstall_script(
    sudo: &str,
    dir: &str,
    svc: &str,
    ssh_port: u16,
    telemt_port: u16,
    mtproto_is_ours: bool,
    // 18-10: install/enable ownership markers read by `uninstall_server` BEFORE {dir} is
    // removed — the LEGACY (no-snapshot) ownership proof for the ufw/fail2ban package purge
    // and the BBR revert. Written ONLY by our install/enable actions, so an admin's
    // pre-existing component never carries one.
    ufw_pkg_ours: bool,
    fail2ban_pkg_ours: bool,
    bbr_prior_marker: Option<&str>,
    // Phase 39 (D-23): ownership of the add-on packages and files this app can leave on a
    // server, read by `uninstall_server` BEFORE {dir} is removed (Step 4 deletes the markers).
    addons: &AddonOwnership,
    // Item 15 (30.1 milestone review): the domain the Let's Encrypt certificate was
    // ACTUALLY issued for, read back from the server's own hosts.toml before the script
    // is built. Distinct from `host`, which is only the address THIS SSH session dialled.
    issued_domain: Option<&str>,
    selection: &UninstallSelection,
    snapshot: Option<&super::snapshot::PreInstallSnapshot>,
) -> String {
    // OWNERSHIP-SCOPED extended cleanup (LE state + ufw-by-comment + iptables-by-tag)
    // — see build_uninstall_extras doc. host already whitelist-validated upstream.
    // ssh_port = the port THIS session is riding (SshParams.port); made SACRED so the
    // firewall/fail2ban teardown can never close the admin out (post-UAT brick fix).
    // `telemt_port` is 0 on a server without a proxy. One the app did not install stays too, and
    // the firewall step of the app may have written its rule.
    let proxy_stays = telemt_port != 0 && !(selection.mtproto && mtproto_is_ours);
    let uninstall_extras = build_uninstall_extras(sudo, ssh_port, issued_domain, proxy_stays);
    let keep_ssh = build_keep_ssh(sudo, ssh_port);
    // Step 0: stop an in-progress deploy (kill OUR recorded process group + heal
    // dpkg) so a mid-install cancel leaves a clean, re-runnable server — never
    // touches the system's own apt (05-UAT 2026-06-09).
    let stop_in_progress = build_stop_in_progress(sudo);
    // D-23 (37.1): constant-text removal of the app's own journald drop-in (Step 3).
    let journal_removal = super::server_journal::build_journal_defaults_removal(sudo);

    // ── D-07 package-purge gate (build-time half; the in-shell `$TT_INSTALLED_*` marker
    //    is the other half — kept as a belt-and-suspenders double gate). A purge is emitted
    //    when the selection checkbox is set AND ownership is proven.
    //    18-10: ownership = the `.tt-installed-{ufw,fail2ban}` INSTALL-MARKER
    //    (`ufw_pkg_ours`/`fail2ban_pkg_ours`) OR the snapshot proving the package was absent
    //    pre-install. The install-marker is written ONLY when the package was ABSENT at our
    //    install (server_security.rs) → strictly STRONGER proof than the snapshot, and it
    //    exists on LEGACY servers with no snapshot. This SUPERSEDES M-01's snapshot-only
    //    gate: a legacy server whose ufw/fail2ban WE apt-installed now correctly purges the
    //    package. With NEITHER marker nor snapshot-absent (an admin's pre-existing package)
    //    the conservative branch keeps it. The marker being authoritative means a snapshot
    //    that (wrongly) recorded the package present cannot veto a genuine marker. ──
    let ufw_purge =
        selection.ufw && (ufw_pkg_ours || snapshot.map(|s| !s.ufw_present).unwrap_or(false));
    let fail2ban_purge = selection.fail2ban
        && (fail2ban_pkg_ours || snapshot.map(|s| !s.fail2ban_present).unwrap_or(false));
    // WR-1/WR-2: pass the SELECTION bit separately from the purge decision so an unchecked
    // (keep-as-is) component is never disabled/stripped, only a checked-but-unowned one reverts.
    let fail2ban_deprovision = build_fail2ban_deprovision(sudo, selection.fail2ban, fail2ban_purge);
    let ufw_deprovision = build_ufw_deprovision(sudo, selection.ufw, ufw_purge);

    // ── Step 4 dir removal. Users are PART OF the protocol → «удалить протокол» ALWAYS removes
    //    the whole {dir}, accounts included. 18-UAT: the optional «keep users» preserve path was
    //    REMOVED (owner decision). A preserved credential list left the reinstalled endpoint unable
    //    to export the user's config («There is no user config for specified username», code 101 —
    //    the endpoint's per-user config could not be re-materialized from the surviving
    //    credentials.toml alone), and the owner does not want a keep-users option at all. So the
    //    teardown is unconditional: the whole install dir goes, and success = {dir} is gone. ──
    // R2-MTP-WR-03 part 2: with the proxy kept, Step 3m and Step 4 are built together, because
    // Step 4 must read what Step 3m printed. The sentinel and the verify block use the same
    // "folder is gone" test as the removal.
    let keep_mtproto = mtproto_is_ours && !selection.mtproto;
    let dir_removal = build_mtproto_keep_and_dir_removal(sudo, dir, keep_mtproto);
    let removed = dir_removed_condition(sudo, dir, keep_mtproto);
    let verify_block = format!(
        "if {removed}; then\n    echo \"UNINSTALL_OK\"\nelse\n    echo \"UNINSTALL_FAILED\"\nfi"
    );

    // ── MTProto fold (D-05 ownership gate). ONLY when selection.mtproto AND the snapshot
    //    POSITIVELY proves telemt was absent pre-install. build_telemt_teardown's surgical
    //    lines carry no inner `sudo` (designed to run inside a `{sudo}bash <<'UUID'` heredoc,
    //    like mtproto_uninstall), so we wrap the fragment in exactly that. The UUID delim
    //    (D-INV-3) is generated here; the fragment content is fully static (no user input),
    //    so this only affects the delimiter token, never the tested content. ──
    // 18-UAT (owner principle / WR-8): remove ONLY what WE installed, proven by OUR
    // `.tt-installed-mtproto` marker (mtproto_is_ours) — NEVER inferred from the snapshot's
    // "telemt was absent before us". First-touch absence does NOT prove the CURRENTLY-installed
    // telemt is ours: an admin could have installed their own telemt AFTER our protocol install,
    // and the snapshot-absent inference would then destroy it. Since 18-09 EVERY app MTProto
    // install writes the marker, so a normal install stays fully removable; the snapshot is no
    // longer an authorization to destroy (it remains only the non-destructive D-05 pre-allow).
    let telemt_step = if selection.mtproto && mtproto_is_ours {
        // H-04: pass the SACRED ssh_port so the fold's ufw delete never enumerates the
        // SSH allow (anchored port match + SSH-port exclusion inside build_telemt_teardown).
        // D-23: the nftables package goes only when the marker read before Step 4 proved the
        // app installed it.
        let teardown = super::server_mtproto::build_telemt_teardown(
            sudo,
            telemt_port,
            ssh_port,
            addons.nftables_pkg_ours,
        );
        let delim = format!("TELEMT_TEARDOWN_EOF_{}", uuid::Uuid::new_v4().simple());
        format!(
            "echo \"=== Step 5g: Remove MTProto (telemt) — ownership-gated (D-05) ===\"\n\
{sudo}bash <<'{delim}'\n{teardown}{delim}\n"
        )
    } else {
        String::new()
    };

    // ── Site camouflage fold (Phase 39, D-21, D-11). Runs only when the app's own site state
    //    was found before the script started: a hand-made site, or a web server somebody else
    //    runs, is never touched. The web server package goes only under the app's marker
    //    (`addons.nginx_pkg_ours`). The marker file is read BY the removal text, and it lives in
    //    {dir}, so the step is emitted BEFORE Step 4. A random heredoc delimiter keeps the root
    //    text from ever ending early (CAMO_TEARDOWN_EOF_<uuid>). ──
    let site_step = if addons.camouflage_site_ours {
        let teardown = super::server_camouflage::build_site_files_removal(addons.nginx_pkg_ours);
        let delim = format!("CAMO_TEARDOWN_EOF_{}", uuid::Uuid::new_v4().simple());
        format!(
            "echo \"=== Step 5i: Remove the app's site camouflage (ownership-gated) ===\"\n\
{sudo}bash <<'{delim}'\n{teardown}{delim}\n"
        )
    } else {
        String::new()
    };

    let renewal_hook = crate::ssh::deploy::RENEWAL_HOOK_PATH;
    let relay_job = super::server_relay::RELAY_RENEWAL_JOB;
    // ── Relay (Phase 42): the certificate this server got for the relay's domain. Only the one
    //    the app asked for goes; the relay itself is another server and is not touched. ──
    let relay_step = match addons.relay_cert_domain.as_deref() {
        Some(domain) if is_deletable_cert_name(domain) => format!(
            r#"echo "=== Step 5j: Remove the certificate of the relay ==="
{{ set +x; }} 2>/dev/null
{sudo}certbot delete --cert-name {domain} --non-interactive >/dev/null 2>&1 || true
{sudo}rm -rf /etc/letsencrypt/live/{domain} /etc/letsencrypt/archive/{domain} /etc/letsencrypt/renewal/{domain}.conf 2>/dev/null || true
set -x
"#
        ),
        _ => String::new(),
    };

    // ── Step 3m (Phase 39, MTP-WR-08, D-11): the proxy stays when only the VPN protocol is
    //    removed, so its own files must not go with {dir}. When the app owns the proxy (marker)
    //    and the MTProto box is NOT ticked, whatever an older build left inside {dir} (the 3.2.0
    //    marker, the state, the fix rules, the nftables marker, the upgrade backup) moves to the
    //    MTProto home first, and a fix unit that still names the old rules path is rewritten.
    //    With the box ticked, Step 5g removes the proxy and both places. The step and Step 4 are
    //    built together by build_mtproto_keep_and_dir_removal (above), which reads the migration's
    //    output and fails closed. ──

    // ── BBR fold (D-02b / T-18-15 system-global ownership gate). M-02: revert ONLY on
    //    POSITIVE proof — the restore algo must be a KNOWN non-BBR algorithm. An inconclusive
    //    `""`/`"unknown"` (a FAILED probe) or `bbr` is NOT proof → no revert.
    //    18-UAT (owner principle / WR-8): the revert authorization AND the algo to restore both
    //    come from OUR `.tt-bbr-prior` marker (`bbr_prior_marker`) — NOT the snapshot. "BBR was
    //    off before us" (first-touch) does not prove WE enabled the CURRENT BBR (an admin could
    //    have enabled it after us), so the snapshot is no longer an authorization to revert. Every
    //    app BBR-enable writes the marker (18-10), so normal use is unaffected; the marker passes
    //    through the `bbr_revert_target` whitelist so it can never revert to `bbr`/unknown, and we
    //    restore the RECORDED prior algo (not a hardcoded `cubic`). build_bbr_revert carries
    //    per-command sudo → drops straight into this script and also drops the spent marker. ──
    let restore_algo = bbr_prior_marker.and_then(super::server_bbr::bbr_revert_target);
    let bbr_step = match restore_algo {
        Some(restore_algo) if selection.bbr => {
            let revert = super::server_bbr::build_bbr_revert(sudo, restore_algo);
            format!("echo \"=== Step 5h: Revert BBR to '{restore_algo}' (our .tt-bbr-prior marker proves we enabled it) ===\"\n{revert}\n")
        }
        _ => String::new(),
    };
    format!(
        r#"trap '' HUP PIPE
{sudo}touch {REMOVAL_RUNS} 2>/dev/null || true
set -x
echo "=== BEFORE: listing {dir} ==="
{sudo}ls -la {dir}/ 2>&1 || echo "(dir does not exist)"

{stop_in_progress}
echo "=== Step 0.6: Read TrustTunnel provisioning markers (BEFORE {dir} removal) ==="
# Captured NOW because Step 4 below removes {dir}. These gate the smart de-provision
# in Step 5e: purge ufw/fail2ban ONLY if WE installed them (marker present), disable
# ufw only if WE enabled it. Servers provisioned before these markers existed have
# none → packages are kept (their ufw rules + our fail2ban jail are still cleaned).
# As root: the folder may be closed to the login, and an unseen marker would keep the packages.
TT_INSTALLED_UFW=0; TT_ENABLED_UFW=0; TT_INSTALLED_F2B=0
{sudo}test -f {dir}/.tt-installed-ufw && TT_INSTALLED_UFW=1
{sudo}test -f {dir}/.tt-enabled-ufw && TT_ENABLED_UFW=1
{sudo}test -f {dir}/.tt-installed-fail2ban && TT_INSTALLED_F2B=1
echo "markers: ufw_installed=$TT_INSTALLED_UFW ufw_enabled=$TT_ENABLED_UFW f2b_installed=$TT_INSTALLED_F2B"
# Capture the admin's own client IP (as the server sees THIS session) so the scoped
# fail2ban unban in Step 5e can lift a self-ban of exactly this address. sshd sets
# SSH_CONNECTION for exec channels; first field = client IP (v4 or v6). Empty is fine.
TT_SSH_IP=$(echo "${{SSH_CONNECTION:-}}" | awk '{{print $1}}')

echo "=== Step 1: Stop systemd service ==="
{sudo}systemctl stop trusttunnel 2>/dev/null || true
{sudo}systemctl disable trusttunnel 2>/dev/null || true

echo "=== Step 2: Kill processes ==="
{sudo}killall -9 {svc} 2>/dev/null || true
{sudo}killall -9 setup_wizard 2>/dev/null || true
sleep 1

echo "=== Step 3: Remove systemd units ==="
{sudo}rm -f /etc/systemd/system/trusttunnel.service
{sudo}rm -f /etc/systemd/system/trusttunnel*.service
# C-15: remove the systemd DROP-IN DIRECTORY created by deploy.rs (`mkdir -p
# /etc/systemd/system/trusttunnel.service.d` for the zero-downtime ExecReload).
# `rm -f` above can NOT remove a directory and the `*.service` glob never matches
# the `.d` dir, so the drop-in survived a clean uninstall. All of this runs BEFORE
# daemon-reload so the reload re-reads units without our drop-ins.
# LS-P1 (D-23): only the app's own files are removed. A drop-in the server owner put in
# the same directory stays, and so does the directory (`rmdir` removes it only empty).
{sudo}rm -f /etc/systemd/system/trusttunnel.service.d/10-execreload.conf 2>/dev/null || true
# D-23 (37.1): remove ONLY the app's journal drop-ins (the unit rate-limit one, the verbose
# journal -l debug one and the journald one), each by its own name.
# The shared /etc/systemd/journald.conf.d directory and any other file in it stay: they
# are the server owner's.
{journal_removal}
{sudo}rmdir /etc/systemd/system/trusttunnel.service.d 2>/dev/null || true
# Decoy unit: the former "Step 3b" (trusttunnel-decoy.service) is gone, the installer no longer
# writes one. The site camouflage of 3.3 is a web-server config plus a page; the app's own copy
# is removed by the site fold, which is emitted before Step 4 and ownership-gated. The COCOON
# MANIFEST in deploy.rs is the canonical record of the owned paths.
{sudo}systemctl daemon-reload

{site_step}{dir_removal}# CORE-REMOVAL SENTINEL (post-UAT «код -1» fix): the firewall/Fail2ban teardown that runs
# BELOW can reset OUR OWN established SSH connection (conntrack flush / brief DROP on
# `ufw --force disable`/`apt purge ufw`/fail2ban stop), closing THIS channel before the final
# VERIFY sentinel + the command exit status ever reach the app — even though the protocol
# (systemd service + {dir}) is already gone. Emit an authoritative core-removed marker HERE,
# BEFORE any firewall op, so `uninstall_server` can confirm success from the (partial) output
# even when the channel dies mid-teardown. The dir was just `rm -rfv`'d above.
if {removed}; then echo "CORE_REMOVED_OK"; else echo "CORE_REMOVE_FAILED"; fi

echo "=== Step 5: Remove certbot cron ==="
{sudo}rm -f /etc/cron.d/trusttunnel-cert-renew {relay_job} 2>/dev/null || true
{sudo}rm -f {renewal_hook} 2>/dev/null || true

{relay_step}{uninstall_extras}
# CR-2 (Phase-18 re-review): the MTProto (Step 5g) + BBR (Step 5h) folds run HERE — BEFORE
# the Step 5e fail2ban/ufw teardown — not after it. That teardown (`ufw --force disable` /
# `apt purge` / fail2ban stop) can reset OUR OWN established SSH channel (the «код -1» case);
# with the folds sitting after it, a mid-teardown drop left telemt STILL SERVING with a valid
# secret and BBR STILL ON while the app reported success (CORE_REMOVED_OK already emitted at
# Step 4). These folds are channel-safe — telemt's ufw cleanup is delete-by-number with the
# SSH port excluded (H-04) and BBR is a plain sysctl write — so running them before any
# connection-resetting op guarantees they actually complete. The FINAL SACRED-SSH re-assert
# still stays last (after Step 5e), so the SSH allow is the last firewall word either way.
{bbr_step}{telemt_step}echo "=== Step 5e: Smart de-provision of TrustTunnel-managed security (ownership-scoped) ==="
# fail2ban: always remove OUR jail config; purge the package only if WE installed it.
# SACRED SSH (post-UAT brick fix): a fail2ban ban is an iptables/nft DROP that can
# OUTLIVE `apt purge` (purge removes config/db, not live kernel rules) and the ban DB
# (/var/lib/fail2ban) restores bans on the next boot. So we (a) UNBAN before stopping
# the daemon (only a live daemon can unban), (b) drop the ban DB, and (c) sweep any
# orphaned f2b chains in Step 5f — so a self-ban can never strand SSH after uninstall.
# D-07: the `apt-get purge` inside is emitted (build-time) only when selection.fail2ban
# AND the snapshot does not prove fail2ban pre-existed; otherwise the conservative branch
# keeps the admin's package (below).
{fail2ban_deprovision}
echo "=== Step 5f: Sweep orphaned fail2ban DROP chains (backend-agnostic, dead-daemon safe) ==="
# unban only works against a LIVE daemon; a wedged/killed fail2ban (or a re-run after a
# prior purge) can leave an f2b DROP chain with no daemon to lift it. Sweep those — but
# ONLY when fail2ban is NOT active, so a LIVE admin fail2ban's chains are never touched.
if ! {sudo}systemctl is-active --quiet fail2ban 2>/dev/null; then
  if command -v iptables >/dev/null 2>&1; then
    for tt_ch in $({sudo}iptables -S 2>/dev/null | grep -oE 'f2b-[A-Za-z0-9_.-]+' | sort -u); do
      # Flush FIRST — an emptied chain implicitly RETURNs, so the ban is neutralized even
      # if the jump-rule delete below fails (LOW-5). Then remove the jump rule by
      # replaying its EXACT spec from `-S INPUT` (a bare `-D INPUT -j f2b-x` never matches
      # fail2ban's `--dports … -j f2b-x` multiport jump), then drop the freed chain.
      {sudo}iptables -F "$tt_ch" 2>/dev/null || true
      {sudo}iptables -S INPUT 2>/dev/null | grep -- "-j $tt_ch" | sed 's/^-A/-D/' | while read -r tt_rule; do {sudo}iptables $tt_rule 2>/dev/null || true; done
      {sudo}iptables -X "$tt_ch" 2>/dev/null || true
    done
  fi
  if command -v nft >/dev/null 2>&1; then
    # `[[:space:]]f2b-` matches fail2ban's own `f2b-…` table name token only — never an
    # admin table that merely contains "f2b" mid-name (LOW-6).
    {sudo}nft list tables 2>/dev/null | grep -E '[[:space:]]f2b-' | while read -r _tt_kw tt_fam tt_tname; do
      [ -n "$tt_fam" ] && [ -n "$tt_tname" ] && {sudo}nft delete table "$tt_fam" "$tt_tname" 2>/dev/null || true
    done
  fi
fi
# ufw: the TrustTunnel rules were removed above (Step 5c). Now the package / state.
# `ufw --force disable` first drops all enforcement (default ACCEPT) so purging can
# never strand the SSH session — there is no lock-out window. D-07: the `apt-get purge`
# inside is emitted (build-time) only when selection.ufw AND the snapshot does not prove
# ufw pre-existed; otherwise the conservative branch keeps the admin's package.
{ufw_deprovision}
# SACRED SSH (post-UAT brick fix): FINAL unconditional re-assert of the active SSH
# port's allow — the last word on firewall state. If ufw was purged above,
# `command -v ufw` is now false → skipped (enforcement gone, port already open). If ufw
# is kept (admin's firewall stays on), this GUARANTEES port {ssh_port} is allowed before
# the script returns — regardless of markers, the sweep, or any race. Only when ufw is
# ACTIVE (the only state with lockout risk): an inactive/absent ufw is already open, and
# we avoid writing a rule into an admin's inactive ruleset (LOW-4). `-w` word-match
# so «inactive» never false-matches «active». Idempotent.
if command -v ufw >/dev/null 2>&1 && LANGUAGE=C {sudo}ufw status 2>/dev/null | head -1 | grep -qiw active; then
  {keep_ssh}
fi
echo "=== Step 6: Remove binaries from PATH ==="
{sudo}rm -fv /usr/local/bin/trusttunnel* 2>/dev/null || true
{sudo}rm -fv /usr/bin/trusttunnel* 2>/dev/null || true
# C-16: remove the cert-renewal helper written by deploy.rs to /usr/local/sbin
# (`/usr/local/sbin/trusttunnel-cert-renew.sh`). Step 6 previously swept only
# /usr/local/bin + /usr/bin, never /usr/local/sbin, so the helper was orphaned. The
# `trusttunnel*` prefix scopes the glob to OUR files only (no foreign sbin script).
{sudo}rm -fv /usr/local/sbin/trusttunnel* 2>/dev/null || true

echo "=== Step 7: Search for any remaining trusttunnel files ==="
find / -maxdepth 4 -name '*trusttunnel*' -not -path '/proc/*' -not -path '/sys/*' 2>/dev/null || true

# C-20: admin-shared apt PACKAGES (certbot/curl/iptables) are deliberately NOT
# purged here — removing a package an admin may rely on is an over-deletion
# violation. We remove only the host's Let's Encrypt cert STATE (in the extras
# above) plus OUR own files; that shared tooling stays installed for the admin.
# EXCEPTION (post-UAT, Step 5e above): ufw + fail2ban ARE smart-purged — but ONLY
# when an ownership marker proves WE apt-installed them (the package was absent).
# An admin's pre-existing ufw/fail2ban is never purged; only our rules + jail go.

echo "=== VERIFY ==="
{verify_block}
{sudo}rm -f {REMOVAL_RUNS} 2>/dev/null || true
"#
    )
}

/// There while the script of a removal runs. The script ignores a lost session: it used to end at
/// its next line, and whatever had not had its turn (the proxy, Fail2ban, the firewall) stayed on
/// a server the app called clean. The markers of the app were gone by then, so a second removal
/// could not tell its own things any more.
const REMOVAL_RUNS: &str = "/run/tt-removal";

/// The answer of a removal whose session broke: waits for its end and looks again.
fn build_removal_answer(sudo: &str, removed: &str) -> String {
    format!(
        "i=0; while {sudo}test -e {REMOVAL_RUNS} && [ \"$i\" -lt 120 ]; do i=$((i+1)); sleep 1; done; \
         if {removed}; then echo CORE_REMOVED_OK; else echo CORE_REMOVE_FAILED; fi"
    )
}

/// How long the app waits before each new session, in seconds.
const RETURNS: [u64; 3] = [3, 5, 8];

/// The longest one of these sessions may take.
const DIAL: std::time::Duration = std::time::Duration::from_secs(40);

/// Come back for the answer of a removal whose session broke. `None` when the server cannot be
/// reached any more.
async fn answer_of_removal(
    app: &tauri::AppHandle,
    params: &SshParams,
    question: &str,
) -> Option<String> {
    for wait in RETURNS {
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        let dialled = tokio::time::timeout(DIAL, params.connect_with_app(app.clone())).await;
        let Ok(Ok(handle)) = dialled else {
            continue;
        };
        let answer = exec_command(&handle, app, question).await;
        handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await
            .ok();
        if let Ok((out, 0)) = answer {
            return Some(out);
        }
    }
    None
}

/// Ahead of a removal that takes packages away: end an install of ours that still runs, then wait
/// for the lock of dpkg. A server holds it while it installs its own updates. A package that
/// cannot be removed then would stay for good, because the proof that the app had installed it
/// goes with the folder of the protocol.
fn build_packages_wait(sudo: &str) -> String {
    let stop = build_stop_in_progress(sudo);
    format!(
        r#"{stop}TT_APT=$({sudo}env LC_ALL=C timeout 200 apt-get -qq check -o DPkg::Lock::Timeout=180 </dev/null 2>&1) && echo PACKAGES_FREE || echo "$TT_APT""#
    )
}

/// The code of a removal that found the packages busy to the end. Anything else that is wrong
/// with them does not stop it.
fn packages_busy(out: &str) -> Option<String> {
    if out.lines().any(|line| line.trim() == "PACKAGES_FREE") {
        return None;
    }
    crate::ssh::deploy::classify_update_failure(out)
}

/// Names of the five MTProto paths an older build kept inside the VPN folder (the ownership
/// marker, the state, the fix rules, the nftables marker, the upgrade backup folder). They come
/// from the path constants, so a renamed path cannot leave this list behind.
fn legacy_mtproto_names() -> [&'static str; 5] {
    [
        super::server_mtproto::LEGACY_MTPROTO_MARKER_PATH,
        super::server_mtproto_fix::LEGACY_MTPROTO_STATE_PATH,
        super::server_mtproto_fix::LEGACY_MTPROTO_FIX_RULES_PATH,
        super::server_mtproto_fix::LEGACY_NFTABLES_MARKER_PATH,
        super::server_mtproto_fix::LEGACY_MTPROTO_BACKUP_DIR,
    ]
    .map(|path| path.rsplit('/').next().unwrap_or(path))
}

/// `! -name 'x'` for each of those names: `find` skips them.
fn not_legacy_mtproto_names() -> String {
    legacy_mtproto_names()
        .iter()
        .map(|name| format!("! -name '{name}'"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Steps 3m and 4 of the uninstall script (R2-MTP-WR-03 part 2, MTP-02, MTP-04, D-11).
///
/// Without `keep_mtproto` this is the plain Step 4: the whole VPN folder goes, users included.
///
/// With it (the app owns the proxy and only the VPN protocol is removed) Step 3m runs the home
/// migration in a root heredoc inside a command substitution, echoes what it printed and sets
/// `TT_MTP_KEEP_OK=1` only when the output holds a whole-line `MTPROTO_HOME_OK` and no
/// `MTPROTO_HOME_FAILED`. Step 4 then fails closed: after a good move the folder goes whole;
/// otherwise it prints `MTPROTO_KEEP_FAILED` and removes every entry directly inside the folder
/// except the five MTProto names, because the marker is the sole ownership proof and a kept proxy
/// without it turns foreign (no Delete button, a fix unit that loads a deleted file). The
/// protocol still counts as removed: see [`dir_removed_condition`].
pub(crate) fn build_mtproto_keep_and_dir_removal(
    sudo: &str,
    dir: &str,
    keep_mtproto: bool,
) -> String {
    let step4 = format!(
        "echo \"=== Step 4: Remove {dir} (whole install dir — users go with the protocol) ===\"\n"
    );
    if !keep_mtproto {
        return format!("{step4}{sudo}rm -rfv {dir}\n");
    }
    let migration = super::server_mtproto_fix::build_mtproto_home_migration();
    let delim = format!("MTPROTO_KEEP_EOF_{}", uuid::Uuid::new_v4().simple());
    let spared = not_legacy_mtproto_names();
    format!(
        "echo \"=== Step 3m: Keep the MTProto files outside {dir} (the proxy stays) ===\"\n\
TT_MTP_KEEP_OK=0\n\
TT_MTP_KEEP_OUT=$({sudo}bash <<'{delim}'\n{migration}{delim}\n)\n\
echo \"$TT_MTP_KEEP_OUT\"\n\
if printf '%s\\n' \"$TT_MTP_KEEP_OUT\" | grep -qx MTPROTO_HOME_OK && ! printf '%s\\n' \"$TT_MTP_KEEP_OUT\" | grep -qx MTPROTO_HOME_FAILED; then TT_MTP_KEEP_OK=1; fi\n\
{step4}\
if [ \"$TT_MTP_KEEP_OK\" = 1 ]; then\n\
{sudo}rm -rfv {dir}\n\
else\n\
echo MTPROTO_KEEP_FAILED\n\
{sudo}find {dir} -mindepth 1 -maxdepth 1 {spared} -exec rm -rfv {{}} +\n\
fi\n"
    )
}

/// Shell test, true when the VPN folder is gone. After a failed keep step it is also true when
/// nothing but the five MTProto names is left (that is the finished state of that removal).
/// Used by the core-removed sentinel and by the final verify block, so both agree.
pub(crate) fn dir_removed_condition(sudo: &str, dir: &str, keep_mtproto: bool) -> String {
    if !keep_mtproto {
        return format!("! test -d {dir}");
    }
    let spared = not_legacy_mtproto_names();
    format!(
        "{{ ! test -d {dir} || {{ [ \"$TT_MTP_KEEP_OK\" != 1 ] && [ -z \"$({sudo}find {dir} -mindepth 1 -maxdepth 1 {spared} 2>/dev/null)\" ]; }}; }}"
    )
}

/// The longest a removal waits, in total, for a site step of this app to finish before it
/// connects (R2-CAM-WR-07). The owner's rule caps every wait at 5 minutes. The web-server step
/// itself may run longer (an install with apt lock waits is bounded at 11 minutes), so a removal
/// that comes too early stops cleanly with [`UNINSTALL_SITE_BUSY`] instead of waiting longer or
/// racing it. The step is not killed: killing apt mid-install leaves dpkg half-configured.
const SITE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// How often a held site lock is tried again.
const SITE_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// The code a removal stops with when the site lock stayed held for the whole wait. Nothing on
/// the server has been touched at that point.
const UNINSTALL_SITE_BUSY: &str = "UNINSTALL_SITE_BUSY";

/// Take the per-server site lock, trying again every [`SITE_LOCK_POLL`] until `max` has passed.
/// `None` when the lock stayed held; the caller stops before it changes anything. The lock is
/// the one the web-server step and the site panel hold, so holding it also keeps a second site
/// action from starting under the removal.
async fn wait_for_site_lock(
    host: &str,
    port: u16,
    max: std::time::Duration,
) -> Option<super::server_camouflage::SiteLockGuard> {
    let started = std::time::Instant::now();
    loop {
        if let Ok(guard) = super::server_camouflage::acquire_site_lock(host, port) {
            return Some(guard);
        }
        let left = max.saturating_sub(started.elapsed());
        if left.is_zero() {
            return None;
        }
        tokio::time::sleep(left.min(SITE_LOCK_POLL)).await;
    }
}

/// Completely remove TrustTunnel from the server.
/// NOTE: Uses direct connect (NOT pooled) — destructive one-shot operation.
///
/// PHASE 18 (UN-1) — component-selective, snapshot-evidence-gated FULL REVERT. `selection`
/// is the per-component UN-1 payload; `None` (pre-18-05 callers / the wizard cancel-rollback
/// path that omit it) defaults to `UninstallSelection::restore_all` = today's full revert
/// (D-03). Before building the script this:
///   1. reads the pre-install snapshot (`read_preinstall_snapshot`) → `Option<..>` evidence
///      (`None` = legacy server → D-06 conservative marker-only path),
///   2. resolves the telemt port with an EXPLICIT telemt.toml SSH read (mirrors
///      `mtproto_uninstall`): the port drives the fold's ufw delete-by-number, the `_secret`
///      is bound to `_` and NEVER logged (D-29), and a missing telemt.toml defaults the port
///      to 0 (the fold's ufw block is then a no-op).
///
/// The Tauri command surface (frontend payload wiring) is plan 18-05; until then the macro
/// passes `Option<UninstallSelection>` and the omitted case defaults to restore_all here.
pub async fn uninstall_server(
    app: &tauri::AppHandle,
    params: SshParams,
    selection: Option<UninstallSelection>,
) -> Result<(), String> {
    // D-03: an omitted selection (pre-18-05 callers, wizard cancel-rollback) restores to
    // exactly pre-install — remove everything WE installed (today's full-revert behavior).
    let selection = selection.unwrap_or_default();
    // 06-uat (Layer 1 of the cancel→reinstall race fix): when this runs as the CANCEL
    // rollback, wait (bounded) for the in-flight deploy_server to finish aborting BEFORE
    // we connect and run the destructive `rm -rf /opt/trusttunnel`, so the removal can
    // never race a still-running configure stage. The frontend fires `cancel_deploy`
    // first, so the run aborts within ~250 ms; a normal uninstall (no deploy running)
    // returns from this immediately.
    //
    // One clock for the whole wait before the connect (owner's 5-minute rule): the idle wait above
    // and the lock wait below together never exceed SITE_LOCK_WAIT.
    let waiting_since = std::time::Instant::now();
    crate::ssh::deploy::await_deploy_idle(4000).await;

    // A change of the Telegram proxy that still runs would write into what this removes. Its lock
    // comes before the site's, as in the change itself.
    let _proxy_lock = super::server_camouflage::acquire_proxy_lock(&params.host, params.port)
        .inspect_err(|e| emit_step(app, "uninstall", "error", e))?;

    // R2-CAM-WR-07: the idle wait does not cover the web-server step (one bounded exec a cancel
    // cannot interrupt), so the removal also waits for the per-server site lock that step holds,
    // and keeps it to the end: no site action can start under the removal. A lock that stays held
    // stops the removal here, before anything on the server is touched; the user is told to wait
    // for the step and try again.
    let _site_lock = match super::server_camouflage::acquire_site_lock(&params.host, params.port) {
        Ok(guard) => guard,
        Err(_) => {
            emit_step(
                app,
                "uninstall",
                "progress",
                "Waiting for a running site step to finish...",
            );
            let left = SITE_LOCK_WAIT.saturating_sub(waiting_since.elapsed());
            match wait_for_site_lock(&params.host, params.port, left).await {
                Some(guard) => guard,
                None => {
                    emit_step(app, "uninstall", "error", UNINSTALL_SITE_BUSY);
                    return Err(UNINSTALL_SITE_BUSY.to_string());
                }
            }
        }
    };

    emit_step(app, "uninstall", "progress", "Connecting to server...");

    let handle = params
        .connect_with_app(app.clone())
        .await
        .inspect_err(|e| {
            emit_step(app, "uninstall", "error", e);
        })?;

    restart::refuse_over_its_own_vpn(&handle, &params.host)
        .await
        .inspect_err(|e| emit_step(app, "uninstall", "error", e))?;

    // Determine sudo
    let sudo = detect_sudo(&handle, app).await;

    emit_step(app, "uninstall", "progress", "Removing TrustTunnel...");

    // UN-2 evidence: read the pre-install snapshot BEFORE building the script. `None` =
    // legacy server (installed before this feature) → the D-06 conservative marker-only
    // path (no snapshot-gated purge / no MTProto or BBR fold). The snapshot carries no
    // secret by construction (see PreInstallSnapshot), so this read cannot leak (D-29).
    let snapshot = super::snapshot::read_preinstall_snapshot(app, &handle, sudo)
        .await
        .unwrap_or(None);

    // Resolve the telemt/MTProto proxy port via a PORT-ONLY telemt.toml read.
    // C-01: previously this `cat`-ed the whole telemt.toml and fed it to
    // parse_telemt_toml_minimal — but exec_command echoes every stdout line into the
    // log channel, so the `[access.users] trusttunnel = "<hex>"` secret line leaked on
    // EVERY protocol uninstall. `build_telemt_port_read` greps ONLY the port integer,
    // so the secret never leaves the server. The port drives the fold's ufw
    // delete-by-number; a missing telemt.toml → port 0 → the fold's ufw block is a
    // no-op. The MTProto fold itself is ownership-gated inside build_uninstall_script
    // (WR-8: only when OUR `.tt-installed-mtproto` marker is present — the snapshot no
    // longer authorizes), so reading the port here is harmless when the fold does not fire.
    let telemt_port = {
        let (port_out, _) = exec_command(
            &handle,
            app,
            &super::server_mtproto::build_telemt_port_read(sudo),
        )
        .await?;
        super::server_mtproto::parse_telemt_port_line(&port_out)
    };

    // 18-09 / WR-8: read the MTProto ownership MARKER (`/opt/trusttunnel/.tt-installed-mtproto`).
    // POSITIVE proof that OUR install created this telemt proxy — after WR-8 this marker is the
    // SOLE authorization for the fold (the snapshot no longer authorizes destruction). Bare
    // `test -f` → no content read, so the secret never leaves the server (D-29). An admin's own
    // pre-existing telemt never carries the marker → never folded (D-05).
    let mtproto_is_ours = {
        let (marker_out, _) = exec_command(
            &handle,
            app,
            &super::server_mtproto::build_mtproto_marker_probe(sudo),
        )
        .await?;
        marker_out.contains("MARKER_PRESENT")
    };
    // Read quietly: the file holds the secret.
    let (telemt_toml, _) = exec_command_quiet(
        &handle,
        &format!("{sudo}cat /etc/telemt/telemt.toml 2>/dev/null || echo ''"),
    )
    .await
    .unwrap_or_default();
    let selection = selection.with_a_proxy_of_web_alone(&telemt_toml);
    let telemt_port = match telemt_port {
        0 => super::server_mtproto::proxy_port(&telemt_toml),
        port => port,
    };

    // 18-10: read the ufw/fail2ban INSTALL-markers (`/opt/trusttunnel/.tt-installed-*`) so
    // the package purge can fire on a LEGACY server with no snapshot. Written ONLY when WE
    // apt-installed the package (it was absent), so a marker is authoritative ownership
    // proof. Bare `test -f` → no content read (D-29). An admin's pre-existing package never
    // carries the marker → never purged.
    let (ufw_pkg_ours, fail2ban_pkg_ours) = {
        let (out, _) = exec_command(&handle, app, &build_pkg_marker_probe(sudo)).await?;
        parse_pkg_marker_probe(&out)
    };

    // Phase 39 (D-23): read the add-on install markers (the nftables package marker) before
    // the script runs. Step 4 removes /opt/trusttunnel and every marker in it, while the
    // MTProto fold (Step 5g) runs after it, so the proof has to be taken here. Bare `test -f`
    // (D-29); a failed probe reads as "not ours", which keeps the package.
    let mut addons = {
        let probed = exec_command(&handle, app, &build_addon_marker_probe(sudo)).await;
        probed
            .map(|(out, _)| parse_addon_marker_probe(&out))
            .unwrap_or_default()
    };
    // Phase 42: a relay's certificate on this server, when the app asked for it. The state's own
    // reader checks the domain against the whitelist (SAFETY-01). A quiet read (D-29).
    addons.relay_cert_domain = exec_command_quiet(
        &handle,
        &format!(
            "{sudo}cat {} 2>/dev/null || true",
            super::server_relay::MAIN_RELAY_STATE
        ),
    )
    .await
    .ok()
    .and_then(|(out, _)| super::server_relay::parse_state(&out))
    .filter(|state| state.cert_issued)
    .map(|state| state.domain);

    // 18-10: read the `.tt-bbr-prior` marker CONTENT (the algo active before our first
    // `enable_bbr`). On a LEGACY server (no snapshot) this is the only proof that WE enabled
    // BBR and what to restore. `bbr_revert_target` whitelists the token before it reaches any
    // `sysctl -w` (build_uninstall_script), so an admin's `bbr`/an unknown prior is never
    // reverted. Non-secret token → nothing leaks (D-29).
    let bbr_prior_marker = {
        let (out, _) =
            exec_command(&handle, app, &super::server_bbr::build_bbr_prior_read(sudo)).await?;
        super::server_bbr::parse_bbr_prior_marker(&out)
    };

    // Item 15 (30.1 milestone review): read back the domain the Let's Encrypt certificate
    // was ACTUALLY issued for. The teardown used to delete `--cert-name {params.host}` —
    // the address THIS SSH session dialled — but the deploy issues the certificate with
    // `certbot certonly -d {settings.hostname}` (deploy.rs), and certbot names the lineage
    // after that domain. A user who connects by IP (or by a different name) and issues for
    // `vpn.example.com` therefore got a delete for a lineage that never existed: a no-op
    // that only pretended to clean up, leaving the real cert, its archive and its renewal
    // job behind on the server.
    //
    // The issued domain is SERVER-side state, so it must be read back — the client does
    // not hold it. `hosts.toml` is our own install's record of what we issued for, which
    // is also why we do NOT enumerate `/etc/letsencrypt/` and delete what we find: an
    // admin's own unrelated lineages live there too, and this teardown is ownership-scoped
    // by design (see `build_uninstall_extras` doc). The read must happen HERE, before the
    // script runs, because the script removes {dir} — and therefore hosts.toml — itself.
    //
    // Soft-fail: an unreadable/absent hosts.toml yields None and the certbot arm is
    // omitted rather than falling back to the SSH host. `build_uninstall_extras` validates
    // the value through the whitelist family before it reaches any command text (D-INV-3).
    let (hosts_toml, _) = exec_command_quiet(
        &handle,
        &format!("{sudo}cat {ENDPOINT_DIR}/hosts.toml 2>/dev/null || echo ''"),
    )
    .await
    .unwrap_or_default();
    let issued_domain = parse_issued_domain_from_hosts_toml(&hosts_toml);

    // G-39-33: a lineage that was on the server before our fresh install is the administrator's.
    // The record is read here, before the script runs, because the script removes {dir} and the
    // record with it. Fail closed: if the read itself fails over SSH there is no answer, so the
    // Let's Encrypt step is left out for this run (a certificate is never deleted on a missing
    // answer). An empty answer is "no record", as on a server installed before the record existed:
    // there `cert_lineage_owned` wants a sign that the app issued the lineage. The renewal job is
    // one, and it is read here too, because Step 5 removes it before Step 5b.
    let cert_record = exec_command(
        &handle,
        app,
        &format!(
            "{sudo}cat {CERT_PREEXISTING_PATH} 2>/dev/null; [ -e /etc/cron.d/trusttunnel-cert-renew ] && echo '{RENEWAL_JOB_SIGN}'; true"
        ),
    )
    .await
    .ok()
    .map(|(out, _)| out);
    let issued_domain = issued_domain.filter(|d| {
        cert_record
            .as_deref()
            .is_some_and(|r| cert_lineage_owned(r, &hosts_toml, d))
    });

    // Run full uninstall as a single script for reliability. The script body is built
    // by the pure, unit-testable `build_uninstall_script` (06-16 C-18: pinned to the
    // deploy.rs COCOON MANIFEST by a symmetry test). host is validated upstream by
    // `validate_ssh_host` (no shell metacharacters).
    let uninstall_script = build_uninstall_script(
        sudo,
        ENDPOINT_DIR,
        ENDPOINT_SERVICE,
        params.port,
        telemt_port,
        mtproto_is_ours,
        ufw_pkg_ours,
        fail2ban_pkg_ours,
        bbr_prior_marker.as_deref(),
        &addons,
        issued_domain.as_deref(),
        &selection,
        snapshot.as_ref(),
    );

    // Nothing has been touched yet, so a server that is busy with its own updates to the end of the
    // wait stays as it is and the user tries again. A cancelled first install has no package of the
    // app on the server and does not wait.
    if uninstall_script.contains("apt-get purge -y") {
        let (out, _) = exec_command(&handle, app, &build_packages_wait(sudo)).await?;
        if let Some(busy) = packages_busy(&out) {
            emit_step(app, "uninstall", "error", &busy);
            handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await
                .ok();
            return Err(busy);
        }
    }

    let (mut output, mut code) = exec_command(&handle, app, &uninstall_script).await?;

    // The firewall/Fail2ban teardown that runs AFTER the core removal can reset OUR OWN established
    // SSH connection (conntrack flush on `ufw --force disable`/`apt purge ufw`/fail2ban stop), and
    // a bad line breaks it anywhere. `exec_command` then returns code == -1 (its default; no
    // ExitStatus was received). The script goes on without the session, so the app comes back and
    // asks how it ended.
    if code == -1 {
        let removed =
            dir_removed_condition(sudo, ENDPOINT_DIR, mtproto_is_ours && !selection.mtproto);
        let question = build_removal_answer(sudo, &removed);
        if let Some(answer) = answer_of_removal(app, &params, &question).await {
            output.push_str(&answer);
            code = 0;
        }
    }

    // Success = the protocol footprint (systemd service + {dir}) is confirmed gone. A server that
    // could not be reached again has still said so when the CORE_REMOVED_OK sentinel came (emitted
    // right after `rm -rfv {dir}`, before any firewall op), and it finishes the rest by itself.
    // Only an explicit FAILED marker, or NO success sentinel with a genuine non-zero exit (not the
    // -1 drop after a confirmed core removal), is a real failure.
    let core_removed = output.contains("CORE_REMOVED_OK");
    let hard_fail = output.contains("UNINSTALL_FAILED") || output.contains("CORE_REMOVE_FAILED");
    if hard_fail || (!core_removed && code != 0) {
        let msg = format!("SSH_UNINSTALL_FAILED|{code}");
        emit_step(app, "uninstall", "error", &msg);
        handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await
            .ok();
        return Err(msg);
    }
    if core_removed && code != 0 {
        // Core removal confirmed but the channel dropped mid-teardown — log it (no secret) so a
        // «код -1»-that-actually-succeeded is debuggable, and proceed as success.
        emit_log(app, "warn", "uninstall: SSH channel dropped during firewall/Fail2ban teardown after the protocol was already removed — treating as success (core footprint confirmed gone)");
    }

    emit_log(app, "info", "TrustTunnel completely removed from server");

    handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();

    emit_step(app, "uninstall", "ok", "TrustTunnel removed");
    Ok(())
}

/// SSH to the server, append a new [[client]] entry to credentials.toml,
/// restart the service, export the client config, and save it locally.
///
/// Thin wrapper over `add_server_user_internal` that restarts the service
/// (standalone add path: frontend calls us directly). Callers that plan to
/// write additional config files (e.g. rules.toml) and want to coalesce
/// restarts should call `add_server_user_internal` with `skip_restart=true`.
pub async fn add_server_user(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    vpn_username: String,
    vpn_password: String,
) -> Result<String, String> {
    add_server_user_internal(app, handle, vpn_username, vpn_password, false).await
}

/// Internal add-user implementation. See `add_server_user` for the public
/// wrapper used by the Tauri command surface.
///
/// WR-04 (14.1-REVIEW deep pass): `skip_restart=true` suppresses the
/// systemctl restart at the end of this function so that callers which
/// perform additional config writes (e.g. rules.toml in
/// `server_add_user_advanced`) can coalesce into a single restart — every
/// restart briefly disconnects ALL active VPN sessions on the server, so
/// doing it twice for one logical admin action is twice the blast radius.
/// The caller is responsible for running `systemctl restart trusttunnel`
/// once all writes are done; otherwise the new credentials stay dormant.
async fn add_server_user_internal(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    vpn_username: String,
    vpn_password: String,
    skip_restart: bool,
) -> Result<String, String> {
    emit_step(app, "connect", "ok", "Connected to server");
    emit_step(app, "auth", "ok", "Authentication successful");

    let sudo = detect_sudo(handle, app).await;

    // Check that credentials.toml exists
    emit_step(app, "check", "progress", "Checking configuration...");

    let (cfg_check, _) = exec_command(
        handle,
        app,
        &format!(
            "{sudo}test -f {dir}/credentials.toml && echo CFG_OK || echo CFG_MISSING",
            dir = ENDPOINT_DIR
        ),
    )
    .await?;

    if !cfg_check.contains("CFG_OK") {
        // 06-14 C-07: translatable code → translateSshError → sshErrors.credentialsNotFound.
        let msg = "SSH_CREDENTIALS_NOT_FOUND";
        emit_step(app, "check", "error", msg);
        return Err(msg.into());
    }

    // Check if username already exists
    let existing_users = super::user_files::user_names(handle).await?;

    if existing_users.contains(&vpn_username) {
        // 06-14 C-07: translatable code carrying ONLY the username (already
        // validate_vpn_username-clean, non-secret) — NEVER the password (D-29). The
        // frontend (translateSshError → sshErrors.userAlreadyExists) splits on '|' and
        // interpolates the name into the friendly RU sentence.
        let msg = format!("SSH_USER_ALREADY_EXISTS|{}", vpn_username);
        emit_step(app, "check", "error", &msg);
        return Err(msg);
    }

    emit_step(app, "check", "ok", "Configuration verified");

    // Validate user inputs before constructing shell commands
    validate_vpn_username(&vpn_username)?;
    validate_vpn_password(&vpn_password)?;

    emit_step(
        app,
        "configure",
        "progress",
        &format!("Adding user '{}'...", vpn_username),
    );

    if add_user(handle, &vpn_username, &vpn_password).await? != Changed::Done {
        let msg = "SSH_ADD_USER_FAILED";
        emit_step(app, "configure", "error", msg);
        return Err(msg.into());
    }

    emit_step(app, "configure", "ok", "User added");

    // WR-04: coalesce restarts when the caller plans further config writes.
    // The caller MUST run systemctl restart trusttunnel once done, otherwise
    // the new credentials stay dormant.
    if !skip_restart {
        // Restart service to pick up new credentials
        emit_step(app, "service", "progress", "Restarting service...");

        if !matches!(restart::restart_endpoint(handle, sudo).await, Ok(true)) {
            emit_step(app, "service", "error", ADDED_BUT_NOT_RESTARTED);
            return Err(ADDED_BUT_NOT_RESTARTED.into());
        }

        // The restart comes a second after the answer (`ssh::restart`), and the start takes a moment.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        emit_step(app, "service", "ok", "Service restarted");
    }

    // User added — config download is done separately via UI
    emit_step(
        app,
        "done",
        "ok",
        &format!("User '{}' added!", vpn_username),
    );

    Ok(vpn_username)
}

/// The user is in the files of the server, but the endpoint reads them only when it starts.
const ADDED_BUT_NOT_RESTARTED: &str = "ADD_USER_NOT_RESTARTED";

/// Restart the endpoint so that it takes over changed users and rules.
async fn restart_endpoint(handle: &client::Handle<SshHandler>) -> Result<(), String> {
    let sudo = quiet_sudo(handle).await;
    if restart::restart_endpoint(handle, sudo).await? {
        Ok(())
    } else {
        Err("SSH_SERVICE_RESTART_FAILED".into())
    }
}

/// Restart the endpoint when it has not read `rules.toml` as it is now. An edit of a user's name or
/// link leaves the rules alone, and a restart cuts off everybody. An earlier restart may have
/// failed, so the time of the last start decides and not whether this call wrote anything.
async fn restart_endpoint_for_rules(handle: &client::Handle<SshHandler>) -> Result<(), String> {
    let sudo = quiet_sudo(handle).await;
    match exec_command_quiet(handle, &as_root(sudo, &wrap(&restart_for_rules()))).await? {
        (out, _) if has(&out, "RULES_READ") => {
            if has(&out, "RESTART_SOON") {
                restart::note_restart();
            }
            Ok(())
        }
        _ => Err("SSH_SERVICE_RESTART_FAILED".into()),
    }
}

/// The start within the same second as the write may have come before it. A date that cannot be read
/// means a restart. `systemctl` writes the date in the zone of the server with its short name, and
/// `date` takes some of these names for another zone (CST of China for that of America).
fn restart_for_rules() -> String {
    format!(
        r#"written=$(stat -c %Y /opt/trusttunnel/rules.toml 2>/dev/null) || written=0
since=$(TZ=UTC systemctl show -p ActiveEnterTimestamp --value trusttunnel 2>/dev/null)
since=$(date -d "${{since:-@0}}" +%s 2>/dev/null) || since=0
if [ "$since" -le "$written" ]; then
  {restart} || exit
  echo RESTART_SOON
fi
echo RULES_READ"#,
        restart = restart::restart_soon("")
    )
}

/// Remove a VPN user from the server and restart the endpoint. The restart comes last: it can cut the
/// connection that everything else goes over.
pub async fn server_remove_user(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    vpn_username: String,
) -> Result<(), String> {
    remove_user_files(app, handle, vpn_username).await?;
    restart_endpoint(handle).await
}

/// Take a user out of every file. An endpoint that has read the user lets them in until its restart.
async fn remove_user_files(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    vpn_username: String,
) -> Result<(), String> {
    validate_vpn_username(&vpn_username)?;
    match change_user(handle, &vpn_username, UserChange::Remove).await? {
        // Not there any more: an earlier try may have ended before its restart, and until then the
        // running endpoint still lets the user in.
        Changed::Done | Changed::NoUser => {}
        Changed::NoFile => return Err("SSH_CREDENTIALS_NOT_FOUND".into()),
        Changed::LastUser | Changed::Failed | Changed::Unknown => {
            return Err("SSH_DELETE_USER_FAILED".into())
        }
    }
    // What is left of the user in the other two files does no harm to the server. A rule would be
    // taken for the one of a new user with the same name.
    if let Err(e) = change_rules(handle, |rules| {
        super::remove_user_rule(rules, &vpn_username)
    })
    .await
    {
        emit_log(app, "warn", &format!("rule of the removed user stays: {e}"));
    }
    if let Err(e) = super::users_advanced::delete_user_advanced(app, handle, vpn_username).await {
        emit_log(
            app,
            "warn",
            &format!("settings of the removed user stay: {e}"),
        );
    }
    Ok(())
}

/// Change `rules.toml` as a whole. An answer that is the same text writes nothing.
async fn change_rules(
    handle: &client::Handle<SshHandler>,
    change: impl FnOnce(&str) -> Result<String, String>,
) -> Result<(), String> {
    let old = read_file(handle, RULES_FILE).await?.unwrap_or_default();
    let new = change(&old)?;
    if new == old {
        return Ok(());
    }
    replace_file(handle, RULES_FILE, &new, false)
        .await?
        .map_err(|code| format!("SSH_RULES_WRITE_FAILED|{code}"))
}

/// Give a user a new password and restart the endpoint.
///
/// The password value never reaches a log line or an event (T-14.1-02). Partial-failure shape
/// (Q3): a JSON error `{kind, was_rolled_back, exit_code}`; `was_rolled_back` is true only when
/// the server said that the file is as it was.
pub async fn server_rotate_user_password(
    _app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    vpn_username: String,
    new_password: String,
) -> Result<(), String> {
    validate_vpn_username(&vpn_username)?;
    validate_vpn_password(&new_password)?;
    let changed = change_user(handle, &vpn_username, UserChange::Password(&new_password)).await?;
    match changed {
        Changed::Done => restart_endpoint(handle).await,
        Changed::NoUser => Err("SSH_ROTATE_USER_NOT_FOUND".into()),
        Changed::NoFile => Err("SSH_CREDENTIALS_NOT_FOUND".into()),
        Changed::LastUser | Changed::Failed | Changed::Unknown => {
            let unchanged = changed != Changed::Unknown;
            Err(format!(
                "{{\"kind\":\"SSH_ROTATE_PARTIAL_FAILED\",\"was_rolled_back\":{unchanged},\"exit_code\":1}}"
            ))
        }
    }
}

/// Add a user with credentials.toml entry AND optional rules.toml per-user rule (anti-DPI + CIDR).
/// Returns generated deeplink URI string.
///
/// CR-01 revision: `pin_certificate_der` is now `Option<String>` carrying a Base64-encoded
/// DER leaf certificate. Tauri+serde serialize `Vec<u8>` as an array of numbers, which the
/// frontend cannot produce from the `leaf_der_b64` string returned by
/// `server_fetch_endpoint_cert`. Base64 is the canonical wire format; we decode locally.
///
/// Audit CQ-4 (ln-624): the 12 business-logic args were collected into
/// `AddUserRequest` to satisfy `clippy::too_many_arguments` and to give
/// the Tauri command a single typed payload instead of an opaque arg list.
/// `app` and `handle` remain separate because they are SSH-pool/runtime
/// infrastructure, not business inputs.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddUserRequest {
    pub vpn_username: String,
    pub vpn_password: String,
    pub anti_dpi: bool,
    pub prefix_length: Option<u32>,
    pub prefix_percent: Option<u32>,
    pub cidr: Option<String>,
    pub custom_sni: Option<String>,
    pub name: Option<String>,
    pub upstream_protocol: Option<String>,
    pub skip_verification: bool,
    pub pin_certificate_der: Option<String>,
    pub dns_upstreams: Vec<String>,
}

pub async fn server_add_user_advanced(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    req: AddUserRequest,
) -> Result<String, String> {
    // Destructure the request — every subsequent reference still uses the
    // same identifiers the body was written against, so the change is
    // signature-only (single Layer-2 safe refactor per ln-624 brief).
    let AddUserRequest {
        vpn_username,
        vpn_password,
        anti_dpi,
        prefix_length,
        prefix_percent,
        cidr,
        custom_sni,
        name,
        upstream_protocol,
        skip_verification,
        pin_certificate_der,
        dns_upstreams,
    } = req;
    validate_vpn_username(&vpn_username)?;
    validate_vpn_password(&vpn_password)?;
    if let Some(c) = &cidr {
        crate::ssh::sanitize::validate_cidr(c)?;
    }
    if let Some(sni) = &custom_sni {
        crate::ssh::sanitize::validate_fqdn_sni(sni)?;
    }
    if let Some(n) = &name {
        crate::ssh::sanitize::validate_display_name(n)?;
    }
    crate::ssh::sanitize::validate_dns_list(&dns_upstreams)?;
    // CR-01: decode base64 DER (with size cap) once here, pass raw bytes downstream.
    let pin_certificate_der_bytes: Option<Vec<u8>> = match pin_certificate_der {
        Some(ref s) if !s.is_empty() => Some(super::decode_cert_der_b64(s)?),
        _ => None,
    };

    let prefix_length = prefix_length.unwrap_or(4).clamp(1, 16);
    let prefix_percent = prefix_percent.unwrap_or(70).clamp(1, 100);

    // Step 1: create credentials.toml entry (reuse existing function).
    // WR-04: skip_restart=true here — the one restart at the end covers
    // both credentials.toml and optional rules.toml writes, so we avoid the
    // double disconnect cycle every other client on the server would
    // otherwise see during a single admin action.
    add_server_user_internal(
        app,
        handle,
        vpn_username.clone(),
        vpn_password.clone(),
        true,
    )
    .await?;

    // FIX-OO-14: auto-rollback when steps 2–3 fail. Without this, hitting
    // an error like "custom SNI not in allowed_sni" after credentials.toml
    // is written leaves an orphan user the operator has to hand-clean.
    // Wrap the rest in an async block and, on Err, take the user out again
    // before propagating the error so the modal shows a clean retry path
    // instead of the scary "пользователь МОГ быть создан частично" message.
    let pin_certificate_der_b64 = pin_certificate_der_bytes
        .as_ref()
        .map(|b| base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b));
    let vpn_username_for_body = vpn_username.clone();
    let custom_sni_for_body = custom_sni.clone();
    let name_for_body = name.clone();
    let upstream_protocol_for_body = upstream_protocol.clone();
    let pin_b64_for_body = pin_certificate_der_b64.clone();
    let dns_upstreams_for_body = dns_upstreams.clone();

    let body: Result<String, String> = async {
        // Step 2: generate anti-DPI prefix (client-side secure random) and write rules.toml
        let generated_prefix: Option<String> = if anti_dpi {
            use rand::RngCore;
            let mut buf = vec![0u8; prefix_length as usize];
            rand::thread_rng().fill_bytes(&mut buf);
            Some(buf.iter().map(|b| format!("{:02x}", b)).collect())
        } else {
            None
        };
        let _ = prefix_percent; // stored at connect-time by upstream endpoint

        if generated_prefix.is_some() {
            change_rules(handle, |rules| {
                super::add_user_rule(
                    rules,
                    &vpn_username_for_body,
                    generated_prefix.as_deref(),
                    cidr.as_deref(),
                )
            })
            .await?;
        }

        // Step 3: generate deeplink with all TLV fields. This is the step that
        // can reject a bad `custom_sni` (endpoint CLI checks allowed_sni in
        // hosts.toml) — rollback kicks in when this returns Err.
        let deeplink = super::export_config_deeplink_advanced(
            app,
            handle,
            vpn_username_for_body.clone(),
            custom_sni_for_body,
            name_for_body,
            upstream_protocol_for_body,
            skip_verification,
            pin_b64_for_body,
            dns_upstreams_for_body,
        )
        .await?;

        Ok(deeplink)
    }
    .await;

    let deeplink = match body {
        Ok(dl) => dl,
        Err(e) => {
            // Rollback: remove the user from credentials.toml + rules.toml +
            // users-advanced.toml so the operator retries from a clean slate
            // rather than hunting for an orphan. Failures here are
            // best-effort logged — the outer error is what matters. The endpoint
            // has not read the new user yet, so nobody is cut off for this.
            emit_log(
                app,
                "warn",
                &format!("Add-user pipeline failed after credentials write, rolling back: {e}"),
            );
            let _ = remove_user_files(app, handle, vpn_username.clone()).await;
            return Err(format!("ADD_USER_ROLLED_BACK|{e}"));
        }
    };

    // Step 4 (FIX-NN): persist TLV params in our sidecar file so Edit /
    // FileText reopen / Download .toml can read them back later. Server
    // protocol doesn't store these — without this step the user's choices
    // evaporate the moment the modal closes (see 14.1-HANDOFF FIX-NN).
    //
    // Best-effort — the deeplink is already in the user's hand at this
    // point, so a write failure here must NOT undo Steps 1..3. Surface
    // via emit_log so the failure shows up in Activity Log without
    // poisoning the success path.
    let advanced = super::users_advanced::UserAdvanced {
        username: vpn_username,
        display_name: name,
        custom_sni,
        upstream_protocol,
        skip_verification,
        pin_cert_der_b64: pin_certificate_der_b64,
        dns_upstreams,
        anti_dpi,
    };
    if let Err(e) = super::users_advanced::upsert_user_advanced(app, handle, advanced).await {
        emit_log(
            app,
            "warn",
            &format!("users-advanced.toml write failed: {e}"),
        );
    }

    // Step 5: one restart for the whole add-user pipeline (WR-04). It covers
    // both credentials.toml and rules.toml, which the endpoint reads only at
    // its start. It comes last because it can cut the connection the steps
    // above need, and because the link names the IPv6 address only while the
    // endpoint listens on it. Until the endpoint starts again it refuses the
    // new user, so the panel says that instead of handing out the link.
    if let Err(e) = restart_endpoint(handle).await {
        emit_log(app, "warn", &format!("restart after the new user: {e}"));
        return Err(ADDED_BUT_NOT_RESTARTED.into());
    }
    Ok(deeplink)
}

/// Update per-user rules.toml entry: CIDR restriction and/or anti-DPI prefix.
///
/// B6 revision: accepts `anti_dpi: bool` and `regenerate_prefix: bool` flags rather than
/// a raw prefix string — the frontend never sees the prefix hex value directly.
///
/// A limit holds only together with the prefix, so without it the CIDR is dropped.
pub async fn server_update_user_config(
    _app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    username: String,
    cidr: Option<String>,
    anti_dpi: bool,
    regenerate_prefix: bool,
) -> Result<super::UserRule, String> {
    validate_vpn_username(&username)?;
    if let Some(c) = &cidr {
        crate::ssh::sanitize::validate_cidr(c)?;
    }
    let cidr = cidr.filter(|_| anti_dpi);

    let content = read_file(handle, RULES_FILE).await?.unwrap_or_default();
    let existing = super::find_user_rule(&content, &username)?;
    let new_prefix: Option<String> = if !anti_dpi {
        None // anti_dpi OFF → clear prefix
    } else if regenerate_prefix {
        use rand::RngCore;
        let mut buf = vec![0u8; 4];
        rand::thread_rng().fill_bytes(&mut buf);
        Some(buf.iter().map(|b| format!("{:02x}", b)).collect())
    } else {
        match existing
            .as_ref()
            .and_then(|r| r.client_random_prefix.clone())
        {
            Some(p) => Some(p),
            None => {
                use rand::RngCore;
                let mut buf = vec![0u8; 4];
                rand::thread_rng().fill_bytes(&mut buf);
                Some(buf.iter().map(|b| format!("{:02x}", b)).collect())
            }
        }
    };

    change_rules(handle, |rules| {
        super::set_user_rule(rules, &username, new_prefix.as_deref(), cidr.as_deref())
    })
    .await
    .map_err(|e| e.replace("SSH_RULES_WRITE_FAILED", "SSH_UPDATE_CONFIG_FAILED"))?;
    // CIDR / anti-DPI правила читаются upstream'ом только при старте
    // (`RulesEngine::from_config` в lib/src/settings.rs — не hot-reload).
    // Без рестарта изменённые rules.toml никогда не применяются — юзер
    // продолжает подключаться со старым allow-list. --no-block чтобы SSH
    // канал не висел пока systemd делает stop/start. Rules that the endpoint
    // has read already need no restart.
    restart_endpoint_for_rules(handle).await?;
    Ok(super::UserRule {
        client_random_prefix: new_prefix,
        cidr,
    })
}

/// TLS cert probe — does NOT use SSH. Takes handle for macro signature consistency.
///
/// FIX-OO-13: `hostname` is where to TCP-connect (the real endpoint —
/// usually sshParams.host). `sni_host` is the TLS SNI value; for the
/// anti-DPI use-case these differ, and the probe must connect to the
/// real endpoint's IP while sending a decoy SNI that the server whitelists
/// via its `allowed_sni` config. If `sni_host` is empty the probe uses
/// `hostname` for both — matching pre-FIX-OO-13 behavior.
pub async fn server_fetch_endpoint_cert(
    _app: &tauri::AppHandle,
    _handle: &client::Handle<SshHandler>,
    hostname: String,
    cert_port: u16,
    sni_host: Option<String>,
) -> Result<super::EndpointCertInfo, String> {
    let sni = sni_host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&hostname);
    super::fetch_endpoint_cert(&hostname, cert_port, sni).await
}

/// Read rules.toml for a single username and return their rule config. Most users have no rule;
/// `None` is only for the one who is no longer on the server.
pub async fn server_get_user_config(
    _app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    vpn_username: String,
) -> Result<Option<super::UserRule>, String> {
    validate_vpn_username(&vpn_username)?;
    let content = read_file(handle, RULES_FILE).await?.unwrap_or_default();
    if let Some(rule) = super::find_user_rule(&content, &vpn_username)? {
        return Ok(Some(rule));
    }
    let names = super::user_files::user_names(handle).await?;
    Ok(names.contains(&vpn_username).then(super::UserRule::default))
}

#[cfg(test)]
mod tests {
    use super::super::root_script::{wrap, END_TOKEN};
    use super::super::script_harness::{HarnessRun, ScriptHarness};
    use super::super::snapshot::PreInstallSnapshot;
    use super::{
        build_addon_marker_probe, build_fail2ban_deprovision, build_mtproto_keep_and_dir_removal,
        build_packages_wait, build_pkg_marker_probe, build_preexisting_cert_record,
        build_probe_script, build_removal_answer, build_stop_in_progress, build_ufw_deprovision,
        build_uninstall_extras, build_uninstall_script, cert_lineage_owned, derive_partial,
        dir_removed_condition, listen_port_of, packages_busy, parse_addon_marker_probe,
        parse_issued_domain_from_hosts_toml, parse_pkg_marker_probe, AddonOwnership,
        UninstallSelection, CERT_PREEXISTING_PATH, REMOVAL_RUNS, RENEWAL_JOB_SIGN,
    };

    // ── Phase 18 test helpers: build a UninstallSelection / PreInstallSnapshot with the
    //    one axis a test cares about, leaving the rest at a neutral default. ──

    /// A snapshot that PROVES ufw / fail2ban / telemt were ABSENT and BBR was OFF before
    /// us — i.e. everything is «ours», so every fold + purge is eligible. Individual tests
    /// override the single field they exercise.
    fn snapshot_all_ours() -> PreInstallSnapshot {
        PreInstallSnapshot {
            schema_version: 1,
            occupied_ports: vec![],
            ufw_present: false,
            ufw_active: false,
            ufw_rules: vec![],
            fail2ban_present: false,
            fail2ban_enabled: false,
            mtproto_present: false,
            bbr_value: "cubic".to_string(),
            ufw_manual: false,
            fail2ban_manual: false,
        }
    }

    // ── build_stop_in_progress: cancel must kill OUR deploy group, heal dpkg,
    //    and NEVER broad-kill the system's apt (05-UAT 2026-06-09) ──

    /// A restart cuts off everybody, so it happens only for rules that the endpoint has not read.
    #[test]
    fn the_endpoint_restarts_only_for_rules_it_has_not_read() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let script = wrap(&super::restart_for_rules());
        let restarts = |since: Option<&str>| {
            h.set_unit("trusttunnel", true, true);
            h.set_active_since("trusttunnel", since.unwrap_or_default());
            let run = h.run(&script);
            assert!(run.printed("RULES_READ"), "{since:?} {run:?}");
            let restarts = run.called("systemd-run");
            assert_eq!(run.printed("RESTART_SOON"), restarts, "{run:?}");
            restarts
        };
        assert!(
            !restarts(Some("Mon 2001-01-01 10:00:00 UTC")),
            "no rules at all"
        );
        h.write(
            "/opt/trusttunnel/rules.toml",
            "[[rule]]\naction = \"allow\"\n",
        );
        assert!(
            !restarts(Some("Wed 2098-01-01 10:00:00 UTC")),
            "started after the change"
        );
        assert!(
            restarts(Some("Mon 2001-01-01 10:00:00 UTC")),
            "started before the change"
        );
        assert!(restarts(Some("n/a")), "a date nobody can read");
        assert!(restarts(None), "never started");

        h.fail("systemd-run", "");
        h.fail("systemctl", "restart trusttunnel");
        let run = h.run(&script);
        assert!(
            run.printed(END_TOKEN) && !run.printed("RULES_READ"),
            "{run:?}"
        );
    }

    // ── 06-14 C-07 / D-29: the add-user failures emit translatable SSH_* codes and
    //    the duplicate-user code carries ONLY the username, never the password. ──

    #[test]
    fn test_add_user_emits_translatable_codes_carrying_no_secret() {
        let src = include_str!("server_install.rs");
        // The two raw-English add-user failures are now translatable codes.
        assert!(
            src.contains("\"SSH_CREDENTIALS_NOT_FOUND\""),
            "credentials-missing must emit SSH_CREDENTIALS_NOT_FOUND (C-07)"
        );
        assert!(
            src.contains("SSH_USER_ALREADY_EXISTS|"),
            "duplicate-user must emit SSH_USER_ALREADY_EXISTS|{{username}} (C-07)"
        );
        // The duplicate-user code interpolates ONLY the username, never the password.
        // Inspect the exact `format!("SSH_USER_ALREADY_EXISTS|...` line in the source so
        // the D-29 check cannot self-match other text elsewhere in this file.
        let dup_line = src
            .lines()
            .find(|l| l.contains("let msg = format!(\"SSH_USER_ALREADY_EXISTS|"))
            .expect("duplicate-user code line must exist");
        assert!(
            dup_line.contains("vpn_username"),
            "duplicate-user code must carry the username: {dup_line}"
        );
        assert!(
            !dup_line.contains("vpn_password") && !dup_line.contains("password"),
            "D-29: the duplicate-user code must NEVER carry the password: {dup_line}"
        );
        // The old raw-English LEAD strings are no longer RETURNED (scan only the
        // `let msg = ...` assignment lines so this guard cannot self-match its own text).
        let msg_lines: Vec<&str> = src
            .lines()
            .filter(|l| l.trim_start().starts_with("let msg ="))
            .collect();
        assert!(
            !msg_lines
                .iter()
                .any(|l| l.contains("credentials.toml not found")),
            "raw-English credentials-missing string must be replaced by a code"
        );
        assert!(
            !msg_lines
                .iter()
                .any(|l| l.contains("already exists on server")),
            "raw-English duplicate-user string must be replaced by a code"
        );
    }

    #[test]
    fn test_stop_in_progress_kills_recorded_group_and_heals_dpkg() {
        let s = build_stop_in_progress("sudo ");
        // Reads the PGID our deploy recorded, then TERM- then KILL-signals that GROUP
        // (negative pid). The -gt 1 guard prevents ever signalling our own group / 0.
        assert!(
            s.contains("/tmp/tt_deploy.pid"),
            "must read the recorded deploy PGID"
        );
        assert!(
            s.contains(r#"[ "$TT_PGID" -gt 1 ]"#),
            "must guard against pgid <= 1 (self/0)"
        );
        assert!(
            s.contains(r#"kill -s TERM -- -"$TT_PGID""#),
            "must TERM the recorded GROUP"
        );
        assert!(
            s.contains(r#"kill -s KILL -- -"$TT_PGID""#),
            "must KILL the group if TERM is ignored"
        );
        assert!(
            s.contains("dpkg --configure -a"),
            "must heal a half-finished dpkg transaction"
        );
    }

    #[test]
    fn test_stop_in_progress_never_broad_kills_system_apt() {
        // Scoping invariant: we only ever signal the recorded group — never a broad
        // `pkill apt` / `killall apt-get` that would hit the system's unattended-upgrades.
        let s = build_stop_in_progress("sudo ");
        assert!(
            !s.contains("pkill"),
            "must not broad-pkill (would hit system apt)"
        );
        assert!(
            !s.contains("killall"),
            "must not killall (would hit system apt)"
        );
        assert!(!s.contains("apt-get"), "must not signal apt-get by name");
    }

    // ── build_probe_script: probe SHELL pinned to the REAL artifact chain
    //    (round-2 finding A — mocked frontend flows do not cover this) ──

    #[test]
    fn probe_script_references_real_install_artifact_chain() {
        // Snapshot: the probe's per-stage construction must reference EVERY artifact
        // the deploy writes, so the server-verified resume model can never silently
        // drift from what deploy produced (closed end-to-end at the backend).
        let s = build_probe_script("sudo ", "PROBE_EOF_test");
        // Canonical install dir + the binary marker.
        assert!(
            s.contains("/opt/trusttunnel/trusttunnel_endpoint"),
            "missing install dir + binary: {s}"
        );
        // The four config files deploy_configure writes.
        assert!(s.contains("/opt/trusttunnel/credentials.toml"));
        assert!(s.contains("/opt/trusttunnel/rules.toml"));
        assert!(s.contains("/opt/trusttunnel/vpn.toml"));
        assert!(s.contains("/opt/trusttunnel/hosts.toml"));
        // The cert path — BOTH layouts (LE live/ symlink OR local certs/cert.pem).
        assert!(s.contains("/etc/letsencrypt/live/"));
        assert!(s.contains("/opt/trusttunnel/certs/cert.pem"));
        // The systemd unit file + the enable check (the `enable --now` chain, finding G).
        assert!(s.contains("/etc/systemd/system/trusttunnel.service"));
        assert!(s.contains("systemctl is-enabled trusttunnel"));
        // The processor decides which programs of the app fit (Phase 43).
        assert!(s.contains("ARCH=$(uname -m)"));
    }

    #[test]
    fn the_probe_reads_the_port_the_vpn_listens_on() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let script = build_probe_script("", "PROBE_EOF_test");
        for (settings, port) in [
            ("listen_address = \"0.0.0.0:443\"\n", Some(443)),
            (
                "# listen_address = \"0.0.0.0:443\"\nlisten_address = \"[::]:8443\"\nipv6_available = true\n",
                Some(8443),
            ),
            // The program's own default.
            ("ipv6_available = true\n", Some(443)),
            ("listen_address = \"everywhere\"\n", None),
            ("listen_address = \"127.0.0.1:8443\"\n", None),
            ("listen_address = \"[::1]:8443\"\n", None),
        ] {
            h.write("/opt/trusttunnel/vpn.toml", settings);
            let run = h.run(&script);
            assert_eq!(listen_port_of(&run.stdout), port, "{settings}{run:?}");
        }
        assert_eq!(listen_port_of("ARCH=x86_64\n"), None);
    }

    #[test]
    fn probe_script_uses_dynamic_uuid_heredoc_delim_not_static() {
        // round-2 finding J / WR-04: the probe heredoc delimiter is dynamic
        // (PROBE_EOF_<uuid>), never a static `USER_EOF`. The helper interpolates
        // whatever delim it is given — assert it uses THAT delim and carries no static
        // delimiter literal.
        let s = build_probe_script("sudo ", "PROBE_EOF_deadbeef");
        assert!(
            s.contains("<< 'PROBE_EOF_deadbeef'"),
            "delim not used in heredoc open: {s}"
        );
        assert!(
            s.trim_end().ends_with("PROBE_EOF_deadbeef"),
            "delim not used to close heredoc"
        );
        assert!(
            !s.contains("USER_EOF"),
            "static heredoc delimiter must not appear"
        );
    }

    #[test]
    fn uninstall_extras_references_systemd_and_full_lifecycle() {
        // the uninstall (combined with the systemd stop/disable in the
        // outer uninstall_script) must clean the SAME lifecycle the probe inspects —
        // here we pin the EXTRAS to the cert/firewall tail of that lifecycle (the
        // systemd unit removal lives in the outer script; the LE + firewall removal
        // is what build_uninstall_extras owns). Assert the LE + both firewall layers.
        let s = build_uninstall_extras("sudo ", 2222, Some("example.com"), false);
        assert!(s.contains("certbot delete"), "LE certbot delete missing");
        assert!(
            s.contains("/etc/letsencrypt/live/example.com"),
            "LE live dir removal missing"
        );
        assert!(
            s.contains("ufw status numbered"),
            "ownership-scoped ufw removal missing"
        );
        assert!(
            s.contains("--comment trusttunnel-managed"),
            "ownership-scoped iptables removal missing"
        );
    }

    // ── build_uninstall_extras: ownership-scoped full-clean uninstall (D-04,
    //    round-2 finding A + round-3 HIGH A) ──

    #[test]
    fn uninstall_extras_removes_letsencrypt_state() {
        let s = build_uninstall_extras("sudo ", 2222, Some("example.com"), false);
        // certbot delete for the host AND rm -rf of the LE state dirs.
        assert!(s.contains("certbot delete --cert-name example.com"));
        assert!(s.contains("/etc/letsencrypt/live/example.com"));
        assert!(s.contains("/etc/letsencrypt/archive/example.com"));
        assert!(s.contains("/etc/letsencrypt/renewal/example.com.conf"));
    }

    #[test]
    fn uninstall_extras_deletes_iptables_by_tag_not_by_port_shape() {
        let s = build_uninstall_extras("sudo ", 2222, Some("example.com"), false);
        // iptables removal must carry the ownership TAG on the -D for 80 AND 443.
        assert!(s.contains("iptables -D INPUT -p tcp --dport 80 -j ACCEPT -m comment --comment trusttunnel-managed"));
        assert!(s.contains("iptables -D INPUT -p tcp --dport 443 -j ACCEPT -m comment --comment trusttunnel-managed"));
        // NO-BROAD-DELETE assertion (round-3 HIGH A): an UNTAGGED iptables -D on
        // those ports would clobber a pre-existing admin ACCEPT rule. Prove no such
        // untagged delete line exists.
        for line in s.lines() {
            let l = line.trim();
            if l.contains("iptables -D") && l.contains("--dport 80") {
                assert!(
                    l.contains("-m comment --comment trusttunnel-managed"),
                    "untagged iptables -D on port 80 found (would clobber admin rule): {l}"
                );
            }
            if l.contains("iptables -D") && l.contains("--dport 443") {
                assert!(
                    l.contains("-m comment --comment trusttunnel-managed"),
                    "untagged iptables -D on port 443 found (would clobber admin rule): {l}"
                );
            }
        }
    }

    /// K9 / T-40-77 / T-40-78 (Phase 40, CONN-11): the IPv6 opening the wizard and the panel add
    /// is removed by its ownership tag only. The uninstall does not know the VPN port once the
    /// install folder is gone, so it walks the tagged rules instead of naming a port, and it never
    /// names the SSH port, an untagged rule or the ufw settings.
    #[test]
    fn uninstall_extras_deletes_ip6tables_by_tag_only() {
        let s = build_uninstall_extras("sudo ", 2222, Some("example.com"), false);
        let start = s
            .find("if command -v ip6tables")
            .expect("the ip6tables block");
        let block = &s[start..start + s[start..].find("\nfi\n").expect("block end")];
        assert!(block.contains("sudo ip6tables -S INPUT"), "{block}");
        assert!(
            block.contains("grep -E -- '--comment trusttunnel-managed( |$)'"),
            "only whole-word tagged lines are kept: {block}"
        );
        assert!(
            block.contains("sed -n 's/^-A INPUT /-D INPUT /p'"),
            "{block}"
        );
        assert!(block.contains("read -r tt_rule"), "{block}");
        assert!(
            block.contains("set -f") && block.contains("set +f"),
            "globbing is off while the rule is expanded: {block}"
        );
        assert!(block.contains("|| true"), "{block}");
        // a delete line always carries the tag pipeline, and the block names no port or ufw
        for line in block.lines() {
            if line.contains("ip6tables") && line.contains("-D") {
                assert!(line.contains("trusttunnel-managed"), "{line}");
            }
        }
        assert!(
            !block.contains("2222"),
            "the SSH port is never named: {block}"
        );
        assert!(!block.contains("--dport"), "{block}");
        assert!(!block.contains("ufw"), "{block}");
        assert!(!block.contains("/etc/default"), "{block}");
        // the IPv4 tagged deletes stay as they were
        assert!(s.contains("iptables -D INPUT -p tcp --dport 443 -j ACCEPT -m comment --comment trusttunnel-managed"));
    }

    #[test]
    fn uninstall_extras_deletes_ufw_by_comment_not_by_spec() {
        let s = build_uninstall_extras("sudo ", 2222, Some("example.com"), false);
        // ufw removal must scope to OUR comments via `ufw status numbered`.
        assert!(s.contains("ufw status numbered"));
        assert!(s.contains("trusttunnel-acme"));
        assert!(s.contains("trusttunnel-tls"));
        // NO-BROAD-DELETE assertion (round-3 HIGH A): a `ufw ... delete allow 80/tcp`
        // (or 443/tcp) matches an admin's bare rule and is FORBIDDEN. Prove absent.
        assert!(
            !s.contains("delete allow 80/tcp"),
            "forbidden broad ufw delete on 80/tcp"
        );
        assert!(
            !s.contains("delete allow 443/tcp"),
            "forbidden broad ufw delete on 443/tcp"
        );
    }

    #[test]
    fn uninstall_sweep_spares_the_d05_admin_service_preallows_h03() {
        // H-03: the Step 5c sweep must EXCLUDE the D-05 pre-allow rules (comment
        // 'pre-existing admin service (TrustTunnel)'). Those rules keep the ADMIN's
        // own services reachable through the ufw WE enabled; deleting them while ufw
        // stays active (user unchecked «Брандмауэр») firewalls the admin's service off.
        let s = build_uninstall_extras("sudo ", 2222, Some("example.com"), false);
        // The sweep pipeline carries an explicit exclusion for the pre-allow tag,
        // alongside the existing SSH-port exclusion.
        assert!(
            s.contains("grep -vE 'pre-existing admin service'"),
            "Step 5c must exclude the D-05 admin-service pre-allows: {s}"
        );
        // Sanity: the exclusion sits inside the same enumerate-then-delete loop that
        // still targets our own trusttunnel-tagged rules.
        let sweep_line = s
            .lines()
            .find(|l| l.contains("for tt_num in"))
            .expect("Step 5c sweep loop present");
        assert!(
            sweep_line.contains("grep -iE 'trusttunnel|HTTP cert renewal'"),
            "still sweeps our rules"
        );
        assert!(
            sweep_line.contains("pre-existing admin service"),
            "exclusion is part of the sweep pipeline"
        );
    }

    #[test]
    fn uninstall_extras_interpolates_validated_host_verbatim() {
        // host is validated upstream by validate_ssh_host (whitelist — no shell
        // metacharacters). A clean sample is interpolated verbatim into the certbot
        // delete + the LE state paths, so the host name itself introduces no
        // injection vector. (The script's own ufw loop legitimately uses `$(...)`/`;`
        // — that is OUR shell, not attacker-controlled host content.)
        let host = "vpn-1.example.com";
        let s = build_uninstall_extras("sudo ", 2222, Some(host), false);
        assert!(s.contains(&format!("--cert-name {host}")));
        assert!(s.contains(&format!("/etc/letsencrypt/renewal/{host}.conf")));
        // The validated host carries no metacharacters of its own.
        assert!(!host.contains(';'));
        assert!(!host.contains('`'));
        assert!(!host.contains('$'));
    }

    // ── Item 15 (30.1 milestone review): the teardown deletes the certificate that was
    //    ACTUALLY issued. Step 5b used to be keyed to `host` — the address the SSH
    //    session dialled — while the deploy issues with `certbot certonly -d
    //    {settings.hostname}`. Connect by IP, issue for a domain, and the uninstall
    //    deleted a lineage name that never existed: the real certificate, its archive and
    //    its renewal job all survived a "full" uninstall. ──

    #[test]
    fn le_teardown_names_the_issued_domain_not_the_ssh_host() {
        // The realistic shape: the user connected by IP and issued for a domain.
        let s = build_uninstall_extras("sudo ", 2222, Some("vpn.example.com"), false);
        assert!(
            s.contains("certbot delete --cert-name vpn.example.com"),
            "certbot must delete the issued lineage; got:\n{s}"
        );
        for dir in ["live", "archive"] {
            assert!(
                s.contains(&format!("/etc/letsencrypt/{dir}/vpn.example.com")),
                "LE {dir} path must be keyed to the domain; got:\n{s}"
            );
        }
        assert!(
            s.contains("/etc/letsencrypt/renewal/vpn.example.com.conf"),
            "got:\n{s}"
        );
        // And the SSH address must not appear as a certificate name anywhere.
        assert!(!s.contains("--cert-name 203.0.113.7"), "got:\n{s}");
        assert!(
            !s.contains("/etc/letsencrypt/live/203.0.113.7"),
            "got:\n{s}"
        );
    }

    #[test]
    fn le_teardown_omits_itself_entirely_when_no_domain_was_issued() {
        // No domain → NO certbot lines. Deleting a certificate name that was never
        // issued is a no-op that only pretends to clean up, and falling back to the SSH
        // host is exactly how this defect was born.
        let s = build_uninstall_extras("sudo ", 2222, None, false);
        assert!(
            !s.contains("certbot delete"),
            "certbot arm must be omitted; got:\n{s}"
        );
        assert!(
            !s.contains("/etc/letsencrypt/"),
            "no LE path removal at all; got:\n{s}"
        );
        assert!(
            !s.contains("Step 5b"),
            "the banner goes with the block; got:\n{s}"
        );
        // The rest of the teardown is unaffected.
        assert!(s.contains("ufw status numbered"), "got:\n{s}");
        assert!(s.contains("--comment trusttunnel-managed"), "got:\n{s}");
    }

    #[test]
    fn le_teardown_rejects_a_domain_that_fails_the_whitelist() {
        // A value read back from the server is UNTRUSTED input. Whitelist-first
        // (validate_fqdn_sni accepts only [A-Za-z0-9.-]), so every shell metacharacter is
        // rejected by omission and the hostile value never reaches the command text.
        let hostile = [
            "evil.com; rm -rf /",
            "$(id).example.com",
            "`whoami`.example.com",
            "a.example.com\nrm -rf /",
            "a b.example.com",
            "'quoted'.example.com",
        ];
        for value in hostile {
            let s = build_uninstall_extras("sudo ", 2222, Some(value), false);
            assert!(
                !s.contains("certbot delete"),
                "a value failing the whitelist must not produce a certbot arm: {value:?}"
            );
            assert!(
                !s.contains(value),
                "the rejected value must not appear in the command text at all: {value:?}"
            );
        }
        // Shapes that pass the character whitelist but cannot be a Let's Encrypt lineage:
        // Let's Encrypt does not issue for IP literals, and a bare label is not a domain.
        for value in ["203.0.113.7", "localhost", "", "   "] {
            let s = build_uninstall_extras("sudo ", 2222, Some(value), false);
            assert!(
                !s.contains("certbot delete"),
                "{value:?} cannot name a Let's Encrypt lineage — the arm must be omitted"
            );
        }
    }

    #[test]
    fn le_teardown_change_leaves_the_sacred_ssh_port_tail_byte_identical() {
        // SACRED SSH-PORT INVARIANT. The firewall re-assert (Step 5c's `ufw allow
        // {ssh_port}` before the sweep, plus the port-token exclusion) is what stops a
        // teardown bricking the server. It sits directly below the certbot lines, so the
        // one way this change could do real damage is by reordering it, folding it into a
        // branch, or making it conditional on the certbot arm running.
        //
        // Proven by comparison rather than by promise: everything from Step 5c onward
        // must be byte-identical across all three input shapes.
        let ssh_port = 2222;
        let tail = |issued: Option<&str>| -> String {
            let s = build_uninstall_extras("sudo ", ssh_port, issued, false);
            let idx = s
                .find("echo \"=== Step 5c")
                .expect("Step 5c banner present");
            s[idx..].to_string()
        };
        let with_domain = tail(Some("vpn.example.com"));
        let without_domain = tail(None);
        let with_rejected = tail(Some("evil.com; rm -rf /"));
        assert_eq!(
            with_domain, without_domain,
            "the firewall tail must not vary with the presence of an issued domain"
        );
        assert_eq!(
            with_domain, with_rejected,
            "the firewall tail must not vary with a rejected domain"
        );
        // And the tail genuinely still carries the SSH-port guards it is being pinned for
        // — otherwise this comparison would be three copies of nothing.
        assert!(
            with_domain.contains(&format!(
                "ufw allow {ssh_port}/tcp comment 'SSH keep active session'"
            )),
            "the SSH allow re-assert must survive; got:\n{with_domain}"
        );
        assert!(
            with_domain.contains(&format!("grep -vE '(^|[^0-9]){ssh_port}/tcp([^0-9]|$)'")),
            "the SSH-port exclusion must survive the sweep; got:\n{with_domain}"
        );
        // Step 5c must come after Step 5b, in the same order as before.
        let full = build_uninstall_extras("sudo ", ssh_port, Some("vpn.example.com"), false);
        assert!(
            full.find("Step 5b").unwrap() < full.find("Step 5c").unwrap(),
            "certbot lines must still precede the firewall block"
        );
    }

    #[test]
    fn issued_domain_is_read_out_of_the_servers_own_hosts_toml() {
        let toml = r#"
[[main_hosts]]
hostname = "vpn.example.com"
cert_chain_path = "/etc/letsencrypt/live/vpn.example.com/fullchain.pem"
private_key_path = "/etc/letsencrypt/live/vpn.example.com/privkey.pem"
"#;
        assert_eq!(
            parse_issued_domain_from_hosts_toml(toml),
            Some("vpn.example.com".to_string())
        );
    }

    #[test]
    fn issued_domain_soft_fails_to_none_on_absent_empty_or_corrupt() {
        // Soft-fail so a legacy or half-removed server still uninstalls; the certbot arm
        // is simply omitted (asserted above) rather than guessing at a lineage name.
        assert_eq!(parse_issued_domain_from_hosts_toml(""), None);
        assert_eq!(parse_issued_domain_from_hosts_toml("not = [ toml"), None);
        assert_eq!(
            parse_issued_domain_from_hosts_toml("[[main_hosts]]\n"),
            None
        );
        assert_eq!(
            parse_issued_domain_from_hosts_toml("[[main_hosts]]\nhostname = \"\"\n"),
            None
        );
    }

    #[test]
    fn the_uninstall_reads_the_issued_domain_before_building_the_script() {
        // Guards the CALL — the read has to happen in `uninstall_server`, BEFORE the
        // script runs, because the script removes {dir} and hosts.toml with it. A helper
        // that exists but is never called is the failure mode two of this phase's other
        // findings had.
        let source = include_str!("./server_install.rs");
        let body = source
            .split("pub async fn uninstall_server")
            .nth(1)
            .and_then(|s| s.split("\n// ═══").next())
            .unwrap_or("");
        assert!(
            !body.is_empty(),
            "uninstall_server not found — this guard has lost its subject"
        );
        let read_at = body
            .find("parse_issued_domain_from_hosts_toml(")
            .expect("the issued domain must be read back in uninstall_server");
        let build_at = body
            .find("build_uninstall_script(")
            .expect("the script build site must be present");
        assert!(
            read_at < build_at,
            "the hosts.toml read must precede the script build — the script deletes the \
             very file it is read from"
        );
        assert!(
            body.contains("issued_domain.as_deref()"),
            "the read-back value must actually be threaded into the builder"
        );
    }

    // ── Phase 39 plan 70 (G-39-33): a Let's Encrypt certificate that was on the server before
    //    a fresh install is not the app's, so the uninstall and the cancel rollback keep it. ──

    /// The hosts.toml of a server that serves the lineage itself, and of one that got its
    /// certificate as a file.
    const SERVES_LINEAGE: &str = "[[main_hosts]]\nhostname = \"vpn.example.com\"\ncert_chain_path = \"/etc/letsencrypt/live/vpn.example.com/fullchain.pem\"\n";
    const SERVES_FILE: &str =
        "[[main_hosts]]\nhostname = \"vpn.example.com\"\ncert_chain_path = \"certs/cert.pem\"\n";

    #[test]
    fn a_lineage_is_the_apps_unless_the_record_lists_its_domain() {
        let owned = |record: &str| cert_lineage_owned(record, SERVES_LINEAGE, "vpn.example.com");
        assert!(!owned("vpn.example.com\n"));
        assert!(owned("other.example.com\n"));
        // No record at all (a server installed before the record existed): the app issued it.
        assert!(owned(""));
        assert!(!owned("  vpn.example.com  \r\n"));
        assert!(!owned("other.example.com\nvpn.example.com\n"));
        // A longer or shorter name is another lineage.
        assert!(owned("example.com\n"));
        assert!(owned("vpn.example.com.evil\n"));
    }

    /// 3.2.0 set a server up with a certificate from a file, and the administrator holds a lineage
    /// of the same name for the web site: without a sign of ours it stays.
    #[test]
    fn a_missing_record_alone_does_not_make_a_lineage_the_apps() {
        let domain = "vpn.example.com";
        assert!(!cert_lineage_owned("", SERVES_FILE, domain));
        assert!(!cert_lineage_owned("", "", domain));
        // The panel switched the server to another certificate later: the renewal job is still ours.
        let job = format!("{RENEWAL_JOB_SIGN}\n");
        assert!(cert_lineage_owned(&job, SERVES_FILE, domain));
        // The record is stronger than every sign.
        let both = format!("{domain}\n{RENEWAL_JOB_SIGN}\n");
        assert!(!cert_lineage_owned(&both, SERVES_LINEAGE, domain));
        // The lineage of a longer name is not this one.
        assert!(!cert_lineage_owned("", SERVES_LINEAGE, "example.com"));
    }

    #[test]
    fn the_record_script_exists_only_for_a_whitelisted_certificate_name() {
        let s = build_preexisting_cert_record("sudo ", "vpn.example.com")
            .expect("a plain domain gets a record script");
        assert!(s.contains("vpn.example.com"), "{s}");
        assert!(s.contains(CERT_PREEXISTING_PATH), "{s}");
        for bad in [
            "203.0.113.7",
            "localhost",
            "",
            "host.example.com; rm -rf /",
            "$(id).example.com",
            "a b.example.com",
            "'q'.example.com",
        ] {
            assert!(
                build_preexisting_cert_record("sudo ", bad).is_none(),
                "{bad:?} must not reach a script"
            );
        }
    }

    #[test]
    fn harness_preexisting_certificate_is_recorded_on_a_fresh_server() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let script = build_preexisting_cert_record("sudo ", "vpn.example.com").expect("script");
        // No lineage: nothing is written.
        let none = h.run(&script);
        assert_eq!(none.status, 0, "{none:?}");
        assert!(!h.exists(CERT_PREEXISTING_PATH), "{none:?}");
        // A lineage that was there before the install is recorded, once, however often it runs.
        h.mkdir("/etc/letsencrypt/live/vpn.example.com");
        let first = h.run(&script);
        assert_eq!(first.status, 0, "{first:?}");
        assert_eq!(h.read(CERT_PREEXISTING_PATH), "vpn.example.com\n");
        let second = h.run(&script);
        assert_eq!(second.status, 0, "{second:?}");
        assert_eq!(h.read(CERT_PREEXISTING_PATH), "vpn.example.com\n");
        // Another domain's lineage does not count.
        let other = build_preexisting_cert_record("sudo ", "other.example.com").expect("script");
        assert_eq!(h.run(&other).status, 0);
        assert_eq!(h.read(CERT_PREEXISTING_PATH), "vpn.example.com\n");
    }

    #[test]
    fn harness_a_failed_record_write_fails_the_script_and_changes_nothing_else() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.mkdir("/etc/letsencrypt/live/vpn.example.com");
        // A regular file where the install folder should be: the record cannot be written.
        h.write("/opt/trusttunnel", "not a folder\n");
        let script = build_preexisting_cert_record("sudo ", "vpn.example.com").expect("script");
        let run = h.run(&script);
        assert_ne!(
            run.status, 0,
            "a record that was not written must fail: {run:?}"
        );
        assert_eq!(h.read("/opt/trusttunnel"), "not a folder\n");
        assert!(
            h.exists("/etc/letsencrypt/live/vpn.example.com"),
            "the certificate itself is never touched: {run:?}"
        );
    }

    /// The Let's Encrypt step of the uninstall for this issued domain (the text before the
    /// firewall step), as the uninstall builds it.
    fn le_step(issued: Option<&str>) -> String {
        let all = build_uninstall_extras("sudo ", 2222, issued, false);
        let end = all
            .find("echo \"=== Step 5c")
            .expect("firewall step banner");
        all[..end].to_string()
    }

    /// The rule of the Telegram proxy carries the app's name too. The box says that the proxy
    /// stays, and a proxy behind a closed port does not work.
    #[test]
    fn harness_the_sweep_leaves_the_port_of_a_proxy_that_stays_open() {
        let rules = "Status: active\n\n\
[ 1] 2222/tcp                   ALLOW IN    Anywhere                   # SSH (TrustTunnel)\n\
[ 2] 443                        ALLOW IN    Anywhere                   # VPN (TrustTunnel)\n\
[ 3] 8443/tcp                   ALLOW IN    Anywhere                   # TrustTunnel MTProto\n\
[ 4] 443 (v6)                   ALLOW IN    Anywhere (v6)              # VPN (TrustTunnel)\n\
[ 5] 8443/tcp (v6)              ALLOW IN    Anywhere (v6)              # TrustTunnel MTProto\n";
        for (proxy_stays, swept) in [(true, vec![2, 4]), (false, vec![2, 3, 4, 5])] {
            let Some(h) = ScriptHarness::new() else {
                return;
            };
            h.set_ufw_status(rules);
            let script = build_uninstall_extras("", 2222, None, proxy_stays);
            // Only the sweep, without its comments and with the port of the session written out: the
            // harness would take the text behind a port token for a path.
            let sweep: String = script
                .split("echo \"=== Step 5d")
                .next()
                .expect("the sweep comes first")
                .lines()
                .filter(|line| !line.trim_start().starts_with('#'))
                .map(|line| line.replace("${SSH_CONNECTION##* }", "2222") + "\n")
                .collect();
            let run = h.run(&sweep);
            let deleted: Vec<i32> = (1..=5)
                .filter(|number| run.called(&format!("ufw --force delete {number}")))
                .collect();
            assert_eq!(deleted, swept, "proxy stays: {proxy_stays}\n{run:?}");
        }
    }

    #[test]
    fn the_rule_of_the_proxy_goes_only_with_the_proxy() {
        const KEEP: &str = "grep -vF '# TrustTunnel MTProto'";
        let with_proxy = UninstallSelection::restore_all();
        let without_proxy = UninstallSelection {
            mtproto: false,
            ..UninstallSelection::restore_all()
        };
        // Ours and ticked: it goes. Ours and not ticked, or not ours: it stays with its rule.
        assert!(!script_with_marker(&with_proxy, None, 8443, true).contains(KEEP));
        assert!(script_with_marker(&without_proxy, None, 8443, true).contains(KEEP));
        assert!(script_with_marker(&with_proxy, None, 8443, false).contains(KEEP));
        // No proxy on the server: a rule that is left over goes with the rest.
        assert!(!script_with_marker(&with_proxy, None, 0, false).contains(KEEP));
    }

    fn seed_lineage(h: &ScriptHarness, domain: &str) {
        h.write(
            &format!("/etc/letsencrypt/live/{domain}/fullchain.pem"),
            "pem\n",
        );
        h.write(
            &format!("/etc/letsencrypt/archive/{domain}/fullchain1.pem"),
            "pem\n",
        );
        h.write(
            &format!("/etc/letsencrypt/renewal/{domain}.conf"),
            "renew\n",
        );
    }

    fn lineage_paths(domain: &str) -> [String; 3] {
        [
            format!("/etc/letsencrypt/live/{domain}"),
            format!("/etc/letsencrypt/archive/{domain}"),
            format!("/etc/letsencrypt/renewal/{domain}.conf"),
        ]
    }

    #[test]
    fn harness_uninstall_keeps_a_preexisting_certificate_and_removes_an_app_issued_one() {
        let domain = "vpn.example.com";
        // Recorded before the install: the filtered domain is None, so the step is not built.
        {
            let Some(h) = ScriptHarness::new() else {
                return;
            };
            seed_lineage(&h, domain);
            let record_script = build_preexisting_cert_record("sudo ", domain).expect("script");
            assert_eq!(h.run(&record_script).status, 0);
            let record = h.read(CERT_PREEXISTING_PATH);
            let issued = Some(domain).filter(|d| cert_lineage_owned(&record, SERVES_LINEAGE, d));
            assert_eq!(issued, None, "a recorded lineage is not the app's");
            let run = h.run(&format!("{}echo STEP_DONE\n", le_step(issued)));
            assert!(run.printed("STEP_DONE"), "{run:?}");
            assert!(!run.called("certbot"), "{run:?}");
            for p in lineage_paths(domain) {
                assert!(h.exists(&p), "{p} must stay: {run:?}");
            }
        }
        // No record: the app issued it, so the step deletes it as before.
        {
            let Some(h) = ScriptHarness::new() else {
                return;
            };
            seed_lineage(&h, domain);
            let record = "";
            let issued = Some(domain).filter(|d| cert_lineage_owned(record, SERVES_LINEAGE, d));
            assert_eq!(issued, Some(domain));
            let run = h.run(&format!("{}echo STEP_DONE\n", le_step(issued)));
            assert!(run.printed("STEP_DONE"), "{run:?}");
            assert!(
                run.called("certbot delete --cert-name vpn.example.com"),
                "{run:?}"
            );
            for p in lineage_paths(domain) {
                assert!(!h.exists(&p), "{p} must be gone: {run:?}");
            }
        }
    }

    #[test]
    fn the_uninstall_filters_the_issued_domain_by_the_record_before_the_script_is_built() {
        let source = include_str!("./server_install.rs");
        let body = source
            .split("pub async fn uninstall_server")
            .nth(1)
            .and_then(|s| s.split("\n// ═══").next())
            .unwrap_or("");
        assert!(!body.is_empty(), "uninstall_server not found");
        let read_at = body
            .find("CERT_PREEXISTING_PATH")
            .expect("the record must be read in uninstall_server");
        let build_at = body
            .find("build_uninstall_script(")
            .expect("the script build site must be present");
        assert!(
            read_at < build_at,
            "the record is read before the script runs"
        );
        assert!(
            body.contains("cert_lineage_owned("),
            "the issued domain must pass the record filter"
        );
        // Fail closed: a record that could not be read keeps the certificate.
        let flat: String = body.split_whitespace().collect();
        assert!(
            flat.contains("is_some_and(|r|cert_lineage_owned(r,&hosts_toml,d))"),
            "an unreadable record must leave the certificate alone: {flat}"
        );
    }

    // ── build_uninstall_script: the COMPLETE uninstall body, COCOON-complete
    //    (06-16 C-15/C-16/C-18/C-20). Pure helper extracted from uninstall_server. ──

    #[test]
    fn uninstall_removes_service_d_dropin_dir_before_daemon_reload() {
        // C-15: the systemd DROP-IN dir created by deploy.rs (mkdir -p
        // /etc/systemd/system/trusttunnel.service.d) must not survive a clean uninstall, and
        // the removal must come BEFORE `systemctl daemon-reload` so the reload re-reads
        // units without our drop-in. LS-P1 (D-23): only the app's own files go; the
        // directory goes with `rmdir`, which keeps it when the owner put a drop-in there.
        let s = build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            0,
            false,
            false,
            false,
            None,
            &AddonOwnership::default(),
            Some("example.com"),
            &UninstallSelection::restore_all(),
            None,
        );
        assert!(
            !s.contains("rm -rf /etc/systemd/system/trusttunnel.service.d"),
            "the whole drop-in dir would take the owner's own drop-ins with it: {s}"
        );
        let own_files = [
            "rm -f /etc/systemd/system/trusttunnel.service.d/10-execreload.conf",
            "rm -f /etc/systemd/system/trusttunnel.service.d/20-trusttunnel-journal.conf",
            "rm -f /etc/systemd/system/trusttunnel.service.d/40-tt-loglevel.conf",
        ];
        let rmdir_off = s
            .find("rmdir /etc/systemd/system/trusttunnel.service.d")
            .expect("the emptied drop-in dir is removed");
        let reload_off = s
            .find("systemctl daemon-reload")
            .expect("daemon-reload must be present");
        for own in own_files {
            let off = s.find(own).unwrap_or_else(|| panic!("{own} missing: {s}"));
            assert!(off < rmdir_off, "{own} goes before the rmdir");
        }
        assert!(
            rmdir_off < reload_off,
            "the .service.d removal must come BEFORE daemon-reload (rmdir_off={rmdir_off}, reload_off={reload_off})"
        );
    }

    #[test]
    fn uninstall_keeps_an_owner_drop_in_and_its_directory_when_a_shell_is_available() {
        use std::process::Command;
        if Command::new("sh").arg("-c").arg("true").output().is_err() {
            return;
        }
        let root =
            std::env::temp_dir().join(format!("tt-dropin-{}", uuid::Uuid::new_v4().simple()));
        let unit_dir = root.join("trusttunnel.service.d");
        std::fs::create_dir_all(&unit_dir).unwrap();
        for name in [
            "10-execreload.conf",
            "20-trusttunnel-journal.conf",
            "40-tt-loglevel.conf",
            "90-owner.conf",
        ] {
            std::fs::write(unit_dir.join(name), "[Service]\n").unwrap();
        }
        let s = build_uninstall_script(
            "",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            0,
            false,
            false,
            false,
            None,
            &AddonOwnership::default(),
            Some("example.com"),
            &UninstallSelection::restore_all(),
            None,
        );
        // Run only the drop-in lines of Step 3 against a copy of the directory.
        let posix = unit_dir.to_string_lossy().replace('\\', "/");
        let lines: Vec<String> = s
            .lines()
            .filter(|line| {
                line.contains("/etc/systemd/system/trusttunnel.service.d")
                    && !line.trim_start().starts_with('#')
            })
            .map(|line| line.replace("/etc/systemd/system/trusttunnel.service.d", &posix))
            .collect();
        assert!(!lines.is_empty());
        let out = Command::new("sh")
            .arg("-c")
            .arg(lines.join("\n"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let left: Vec<String> = std::fs::read_dir(&unit_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(left, vec!["90-owner.conf".to_string()]);

        // With no owner file left the emptied directory goes too.
        std::fs::remove_file(unit_dir.join("90-owner.conf")).unwrap();
        for name in [
            "10-execreload.conf",
            "20-trusttunnel-journal.conf",
            "40-tt-loglevel.conf",
        ] {
            std::fs::write(unit_dir.join(name), "[Service]\n").unwrap();
        }
        let out = Command::new("sh")
            .arg("-c")
            .arg(lines.join("\n"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!unit_dir.exists(), "an emptied drop-in dir is removed");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn uninstall_removes_the_app_journald_dropin_in_step_3_before_daemon_reload() {
        // D-23: the journald drop-in written by the install is removed with the unit drop-in,
        // before the reload; the unit drop-in itself already goes with the directory removal.
        let s = build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            0,
            false,
            false,
            false,
            None,
            &AddonOwnership::default(),
            Some("example.com"),
            &UninstallSelection::restore_all(),
            None,
        );
        let removal = super::super::server_journal::build_journal_defaults_removal("sudo ");
        assert!(!removal.is_empty());
        let removal_off = s
            .find(removal.as_str())
            .expect("journald removal snippet present");
        let unit_off = s
            .find("rm -f /etc/systemd/system/trusttunnel.service.d/10-execreload.conf")
            .expect("unit drop-in removal");
        let reload_off = s.find("systemctl daemon-reload").expect("daemon-reload");
        let step3_off = s
            .find("=== Step 3: Remove systemd units ===")
            .expect("Step 3 header");
        let step4_off = s.find("=== Step 4:").expect("Step 4 header");
        assert!(
            step3_off < removal_off && removal_off < step4_off,
            "inside Step 3"
        );
        assert!(
            unit_off < removal_off && removal_off < reload_off,
            "next to the unit drop-in, before daemon-reload"
        );
    }

    #[test]
    fn uninstall_never_removes_the_shared_journald_conf_d_directory() {
        let s = build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            0,
            false,
            false,
            false,
            None,
            &AddonOwnership::default(),
            Some("example.com"),
            &UninstallSelection::restore_all(),
            None,
        );
        assert!(!s.contains("rm -rf /etc/systemd/journald.conf.d"));
        for line in s.lines().filter(|l| l.contains("journald.conf.d")) {
            assert!(
                !line.contains("rm -r") && !line.contains("rmdir"),
                "a line naming journald.conf.d must not remove the directory: {line}"
            );
        }
    }

    #[test]
    fn uninstall_removes_local_sbin_cert_renew_helper() {
        // C-16: the cert-renew helper deploy.rs writes to /usr/local/sbin must be
        // removed. The glob must be prefixed with `trusttunnel` (OUR files only) —
        // never a bare /usr/local/sbin/* that could match a foreign admin script.
        let s = build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            0,
            false,
            false,
            false,
            None,
            &AddonOwnership::default(),
            Some("example.com"),
            &UninstallSelection::restore_all(),
            None,
        );
        assert!(
            s.contains("/usr/local/sbin/trusttunnel*"),
            "must remove the orphaned /usr/local/sbin/trusttunnel* cert-renew helper: {s}"
        );
        assert!(
            !s.contains("/usr/local/sbin/*"),
            "must NOT use a bare /usr/local/sbin/* glob (would match foreign files)"
        );
    }

    #[test]
    fn uninstall_smart_purges_ufw_fail2ban_only_when_marker_present_never_other_packages() {
        // post-UAT exception to C-20: ufw + fail2ban (which install_firewall /
        // install_fail2ban can apt-install) ARE purged — but ONLY inside the
        // ownership-marker branches. Admin-shared certbot/curl/iptables are STILL
        // never purged. M-01: the purge is now snapshot-gated too, so use a snapshot
        // that PROVES the packages were absent before us (None/legacy ⇒ no purge).
        let s = build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            0,
            false,
            false,
            false,
            None,
            &AddonOwnership::default(),
            Some("example.com"),
            &UninstallSelection::restore_all(),
            Some(&snapshot_all_ours()),
        );
        // The ufw/fail2ban purges exist…
        assert!(
            s.contains("apt-get purge -y fail2ban"),
            "fail2ban smart-purge missing"
        );
        assert!(
            s.contains("apt-get purge -y ufw"),
            "ufw smart-purge missing"
        );
        // …but ONLY gated behind the ownership markers (never unconditional).
        assert!(
            s.contains(r#"[ "$TT_INSTALLED_F2B" = "1" ]"#),
            "fail2ban purge must be marker-gated"
        );
        assert!(
            s.contains(r#"[ "$TT_INSTALLED_UFW" = "1" ]"#),
            "ufw purge must be marker-gated"
        );
        // Markers are read from {dir} BEFORE Step 4 removes it, and as root: the folder may be closed
        // to the login.
        assert_eq!(s.matches("[ -f /opt/trusttunnel/.tt-").count(), 0);
        assert!(
            s.contains("/opt/trusttunnel/.tt-installed-fail2ban"),
            "f2b marker read missing"
        );
        assert!(
            s.contains("/opt/trusttunnel/.tt-installed-ufw"),
            "ufw marker read missing"
        );
        assert!(
            s.contains("/opt/trusttunnel/.tt-enabled-ufw"),
            "ufw-enabled marker read missing"
        );
        // The marker read must come BEFORE the `rm -rfv {dir}` (else the markers are gone).
        let read_idx = s.find(".tt-installed-ufw").expect("marker read present");
        let rm_idx = s
            .find("rm -rfv /opt/trusttunnel")
            .expect("Step 4 rm present");
        assert!(
            read_idx < rm_idx,
            "markers must be read BEFORE the dir is removed"
        );
        // ufw is disabled before any purge → no SSH lock-out window.
        assert!(
            s.contains("ufw --force disable"),
            "ufw must be disabled before purge"
        );
        // Admin-shared packages are STILL never purged (C-20 boundary holds).
        assert!(
            !s.contains("purge -y certbot"),
            "must not purge certbot (C-20)"
        );
        assert!(!s.contains("purge -y curl"), "must not purge curl (C-20)");
        assert!(
            !s.contains("purge -y iptables"),
            "must not purge iptables (C-20)"
        );
    }

    #[test]
    fn ufw_rule_sweep_matches_real_install_comments_not_just_acme_tls() {
        // BUGFIX (post-UAT): the old sweep grepped only 'trusttunnel-acme|trusttunnel-tls',
        // which the install_firewall comments NEVER contain (they are 'SSH (TrustTunnel)',
        // 'TrustTunnel VPN/QUIC', 'HTTP cert renewal …') → on a live server NO ufw rule was
        // ever removed. The sweep must match the comments install_firewall actually writes.
        let s = build_uninstall_extras("sudo ", 2222, Some("example.com"), false);
        assert!(
            s.contains("grep -iE 'trusttunnel|HTTP cert renewal'"),
            "ufw sweep must match the real install_firewall comments (trusttunnel / HTTP cert renewal)"
        );
        assert!(
            !s.contains("grep -E 'trusttunnel-acme|trusttunnel-tls'"),
            "the old broken acme/tls-only grep must be gone"
        );
        // Still ownership-scoped: parse `ufw status numbered`, delete BY RULE NUMBER,
        // never a broad `delete allow <port>/tcp` by port spec.
        assert!(
            s.contains("ufw status numbered"),
            "ufw sweep must stay comment-scoped"
        );
        assert!(
            s.contains(r#"ufw --force delete "$tt_num""#),
            "ufw sweep must delete by rule number via --force (not `yes | ufw delete`)"
        );
        assert!(
            !s.contains("delete allow 80/tcp"),
            "no broad ufw delete on 80/tcp"
        );
        assert!(
            !s.contains("delete allow 443/tcp"),
            "no broad ufw delete on 443/tcp"
        );
    }

    #[test]
    fn uninstall_protects_active_ssh_port_never_deletes_reasserts_it() {
        // post-UAT server-brick fix: the active SSH port must be SACRED. The ufw sweep
        // must EXCLUDE it by an ANCHORED port token (so 22 never matches 2222), and the
        // port must be re-asserted `ufw allow` both before the sweep and as the final
        // word — so a marker-less / admin-pre-active ufw can never leave SSH closed.
        let extras = build_uninstall_extras("sudo ", 2222, Some("example.com"), false);
        assert!(
            extras.contains(r#"grep -vE '(^|[^0-9])2222/tcp([^0-9]|$)'"#),
            "sweep must exclude the SSH port by anchored token (not a bare digit): {extras}"
        );
        assert!(
            extras.contains("ufw allow 2222/tcp comment 'SSH keep active session'"),
            "must re-assert the SSH allow BEFORE the sweep (survives a conntrack flush)"
        );
        // Behind a router that forwards ports the rule is for the port of the session itself.
        assert!(
            extras
                .contains("ufw allow ${SSH_CONNECTION##* }/tcp comment 'SSH keep active session'")
                && extras.contains(r#"grep -vE "(^|[^0-9])${SSH_CONNECTION##* }/tcp([^0-9]|$)""#),
            "{extras}"
        );

        let s = build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            0,
            false,
            false,
            false,
            None,
            &AddonOwnership::default(),
            Some("example.com"),
            &UninstallSelection::restore_all(),
            None,
        );
        let reassert = "ufw allow 2222/tcp comment 'SSH keep active session'";
        // Re-asserted at least twice: pre-sweep (in extras) AND as the final word.
        assert!(
            s.matches(reassert).count() >= 2,
            "SSH allow must be re-asserted pre-sweep AND as the final word"
        );
        // The FINAL re-assert must come AFTER the marker-gated ufw disable/purge block.
        let last_reassert = s.rfind(reassert).expect("final SSH re-assert must exist");
        let disable_off = s.rfind("ufw --force disable").expect("ufw disable present");
        assert!(
            last_reassert > disable_off,
            "the FINAL SSH re-assert must come after the ufw disable/purge block"
        );
    }

    #[test]
    fn uninstall_fail2ban_unbans_before_stop_and_clears_ban_db_and_orphans() {
        // post-UAT brick fix: a fail2ban self-ban must never outlive uninstall. Unban
        // BEFORE stop (only a live daemon can unban), drop the persisted ban DB, and
        // sweep orphan f2b chains ONLY when the daemon is not active. M-01: the
        // we-installed (unban --all + purge) branch requires a snapshot proving fail2ban
        // was absent before us — pass one (None/legacy takes the conservative branch).
        let s = build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            0,
            false,
            false,
            false,
            None,
            &AddonOwnership::default(),
            Some("example.com"),
            &UninstallSelection::restore_all(),
            Some(&snapshot_all_ours()),
        );
        let unban = s
            .find("fail2ban-client unban --all")
            .expect("must unban-all in the we-installed branch");
        let stop = s
            .find("systemctl stop fail2ban")
            .expect("must stop fail2ban");
        assert!(
            unban < stop,
            "unban-all must come BEFORE systemctl stop (a live daemon is needed to unban)"
        );
        assert!(
            s.contains("rm -rf /var/lib/fail2ban"),
            "must drop the persisted ban DB (survives reboot otherwise)"
        );
        assert!(
            s.contains(r#"fail2ban-client set sshd unbanip "$TT_SSH_IP""#),
            "admin-preexisting branch must scope-unban THIS session's IP (never unban --all)"
        );
        assert!(
            s.contains("systemctl is-active --quiet fail2ban"),
            "orphan sweep must be gated on an INACTIVE fail2ban"
        );
        assert!(s.contains("f2b-"), "orphan sweep must target f2b-* chains");
    }

    #[test]
    fn uninstall_script_preserves_full_lifecycle_and_no_broad_firewall_delete() {
        // Behavior-preserving: the extraction into build_uninstall_script must keep
        // the same lifecycle (Step 0..7 + VERIFY) AND interpolate the
        // ownership-scoped extras (no broad firewall delete introduced).
        let s = build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            0,
            false,
            false,
            false,
            None,
            &AddonOwnership::default(),
            Some("example.com"),
            &UninstallSelection::restore_all(),
            None,
        );
        // Step 0 stop-in-progress (interpolated build_stop_in_progress)
        assert!(
            s.contains("/tmp/tt_deploy.pid"),
            "Step 0 stop-in-progress must be interpolated"
        );
        // Step 1 stop/disable, Step 2 kill, Step 4 rm dir, Step 5 cron
        assert!(
            s.contains("systemctl stop trusttunnel"),
            "Step 1 stop missing"
        );
        assert!(
            s.contains("killall -9 trusttunnel_endpoint"),
            "Step 2 kill missing"
        );
        assert!(
            s.contains("rm -rfv /opt/trusttunnel"),
            "Step 4 rm dir missing"
        );
        assert!(
            s.contains("/etc/cron.d/trusttunnel-cert-renew"),
            "Step 5 cron removal missing"
        );
        // Extras (build_uninstall_extras) interpolated: LE state + ownership-scoped firewall
        assert!(
            s.contains("certbot delete --cert-name example.com"),
            "LE state removal not interpolated"
        );
        assert!(
            s.contains("--comment trusttunnel-managed"),
            "ownership-scoped iptables not interpolated"
        );
        // NO-BROAD-DELETE invariant survives the extraction.
        assert!(
            !s.contains("delete allow 80/tcp"),
            "forbidden broad ufw delete on 80/tcp"
        );
        assert!(
            !s.contains("delete allow 443/tcp"),
            "forbidden broad ufw delete on 443/tcp"
        );
        // Step 7 find + VERIFY
        assert!(s.contains("-name '*trusttunnel*'"), "Step 7 find missing");
        assert!(s.contains("UNINSTALL_OK"), "VERIFY block missing");
    }

    // ── COCOON MANIFEST symmetry (06-16 C-18): install-writes(OWNED) ⊆ uninstall-
    //    removals. If a future deploy.rs write forgets its uninstall removal, CI
    //    goes red — the C-15/C-16 drift class cannot silently recur. ──

    #[test]
    fn cocoon_manifest_symmetry_every_owned_path_is_removed() {
        // The OWNED removal set — every server path the install can write (per the
        // COCOON MANIFEST in deploy.rs). build_uninstall_script (which interpolates
        // build_uninstall_extras) must contain a removal targeting EACH. Adding a fake
        // path here would turn the test red — that is the drift guard working.
        //
        // Phase 18 / WR-8: pass OUR ownership markers (mtproto_is_ours=true + .tt-bbr-prior
        // "cubic") + a real telemt port, so the MTProto + BBR folds are emitted and their owned
        // paths participate in the symmetry check. (Snapshot absence no longer authorizes the
        // folds — the marker is the sole authority.)
        let s = build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            8443,
            true,
            false,
            false,
            Some("cubic"),
            &AddonOwnership {
                nftables_pkg_ours: true,
                camouflage_site_ours: true,
                nginx_pkg_ours: false,
                relay_cert_domain: Some("relay.example.net".into()),
            },
            Some("example.com"),
            &UninstallSelection::restore_all(),
            Some(&snapshot_all_ours()),
        );
        let owned: &[&str] = &[
            // ENDPOINT_DIR — all config + certs + binaries (Step 4)
            "/opt/trusttunnel",
            // systemd unit (Step 3)
            "/etc/systemd/system/trusttunnel.service",
            // C-15: the .service.d drop-in DIR (Step 3, own files then rmdir)
            "/etc/systemd/system/trusttunnel.service.d",
            // C-16: the /usr/local/sbin cert-renew helper (Step 6)
            "/usr/local/sbin/trusttunnel",
            // OUR cron entry and the reload after every renewal (Step 5)
            "/etc/cron.d/trusttunnel-cert-renew /etc/cron.d/trusttunnel-relay-renew",
            "rm -f /etc/letsencrypt/renewal-hooks/deploy/trusttunnel-reload.sh",
            // Phase 42: the certificate the app asked for on behalf of a relay (Step 5j)
            "/etc/letsencrypt/live/relay.example.net",
            // The trusttunnel-decoy.service unit is no longer written; the site camouflage
            // paths are asserted further down (Step 5i, ownership-gated). Canonical record:
            // the COCOON MANIFEST in deploy.rs.
            // LE cert STATE for the host (extras Step 5b)
            "/etc/letsencrypt/live/example.com",
            // firewall ownership-scoped removal (extras Step 5c/5d): ufw rules swept
            // by comment + iptables by tag. (Pre-fix this listed the literal
            // 'trusttunnel-acme'/'trusttunnel-tls' comments; the ufw sweep now matches
            // ANY 'trusttunnel'/'HTTP cert renewal' comment — pinned by the dedicated
            // ufw_rule_sweep_matches_real_install_comments test.)
            "ufw status numbered",
            "trusttunnel-managed",
            // Phase 18 MTProto fold (Step 5g, ownership-gated): telemt binary + config +
            // working dirs + the system user removal (build_telemt_teardown).
            "/bin/telemt",
            "rm -rf /etc/telemt /opt/telemt",
            "userdel -r telemt",
            // Phase 39 MTProto connection fix (D-11): boot unit and its table, both removed
            // with the proxy; the rules and state files live under /opt/trusttunnel (Step 4).
            "tt-mtproto-fix.service",
            "nft delete table inet tt_mtproto_fix",
            // Phase 18 BBR fold (Step 5h, snapshot-off-gated): revert the running congestion
            // control + remove the persisted sysctl lines (build_bbr_revert).
            "net.ipv4.tcp_congestion_control=cubic",
            // Phase 39 site camouflage (Step 5i, ownership-gated): the web-server config and
            // the site folder the app wrote (build_site_files_removal).
            "/etc/nginx/conf.d/tt-camouflage.conf",
            "/var/www/tt-site",
            // Phase 39 (R2-MTP-WR-03): a backup the app will not restore is kept aside for a
            // manual way back; it holds the old secret, so the MTProto teardown removes it too.
            "/var/lib/tt-mtproto/.mtproto-backup.aside",
        ];
        for path in owned {
            assert!(
                s.contains(path),
                "COCOON drift: owned install-write `{path}` has no uninstall removal in build_uninstall_script — add the removal (and keep the deploy.rs COCOON MANIFEST in sync)"
            );
        }
    }

    #[test]
    fn cocoon_manifest_doc_comment_exists_in_deploy_and_lists_c15_c16_paths() {
        // C-18: the COCOON MANIFEST in deploy.rs is the single source of truth. Assert
        // the marker + the two previously-leaking paths (C-15 .service.d, C-16
        // /usr/local/sbin helper) so the doc stays authoritative for the D-18 UI.
        let deploy_src = include_str!("../deploy.rs");
        assert!(
            deploy_src.contains("COCOON MANIFEST"),
            "deploy.rs must carry the COCOON MANIFEST marker"
        );
        assert!(
            deploy_src.contains("/etc/systemd/system/trusttunnel.service.d"),
            "manifest must list the C-15 .service.d drop-in dir"
        );
        assert!(
            deploy_src.contains("/usr/local/sbin/trusttunnel-cert-renew.sh"),
            "manifest must list the C-16 /usr/local/sbin cert-renew helper"
        );
        // Phase 39 (D-11): the MTProto connection fix paths are listed too, in their home
        // outside the protocol folder, with the legacy place named.
        for owned in [
            "tt-mtproto-fix.service",
            "/var/lib/tt-mtproto",
            "mtproto-fix.nft",
            "tt_mtproto_fix",
            ".tt-mtproto-state",
            ".mtproto-backup",
            ".mtproto-backup.aside",
            ".tt-installed-nftables",
            ".tt-installed-mtproto",
            "/opt/trusttunnel/.tt-installed-mtproto",
        ] {
            assert!(
                deploy_src.contains(owned),
                "manifest must list the MTProto fix path {owned}"
            );
        }
        // C-20 boundary must be stated in the manifest (packages not purged).
        assert!(
            deploy_src.contains("ADMIN-SHARED") || deploy_src.contains("admin-shared"),
            "manifest must state the C-20 admin-shared not-purged boundary"
        );
    }

    // ── Phase 18 (18-04): component-selective, snapshot-evidence-gated FULL REVERT ──

    // Conceptually-named literals kept in the TEST file only (comment-text discipline):
    // the token a fold's presence is asserted by.
    const TELEMT_FOLD_TOKEN: &str = "systemctl stop telemt";
    const BBR_FOLD_TOKEN: &str = "net.ipv4.tcp_congestion_control=cubic";
    const SSH_REASSERT: &str = "ufw allow 2222/tcp comment 'SSH keep active session'";

    fn script_with(
        selection: &UninstallSelection,
        snapshot: Option<&PreInstallSnapshot>,
        telemt_port: u16,
    ) -> String {
        // mtproto_is_ours=false + no ufw/f2b/bbr install-markers → these tests exercise the
        // SNAPSHOT-gated ownership path exclusively (the 18-09/18-10 marker paths have their
        // own dedicated tests below).
        build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            telemt_port,
            false,
            false,
            false,
            None,
            &AddonOwnership::default(),
            Some("example.com"),
            selection,
            snapshot,
        )
    }

    // 18-09: variant that threads the MTProto ownership MARKER (mtproto_is_ours).
    fn script_with_marker(
        selection: &UninstallSelection,
        snapshot: Option<&PreInstallSnapshot>,
        telemt_port: u16,
        mtproto_is_ours: bool,
    ) -> String {
        build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            telemt_port,
            mtproto_is_ours,
            false,
            false,
            None,
            &AddonOwnership::default(),
            Some("example.com"),
            selection,
            snapshot,
        )
    }

    // 18-10: variant that threads the ufw/fail2ban INSTALL-markers + the .tt-bbr-prior
    // marker — the LEGACY (no-snapshot) ownership proofs for the package purge + BBR revert.
    fn script_with_legacy_markers(
        selection: &UninstallSelection,
        snapshot: Option<&PreInstallSnapshot>,
        ufw_pkg_ours: bool,
        fail2ban_pkg_ours: bool,
        bbr_prior_marker: Option<&str>,
    ) -> String {
        build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            0,
            false,
            ufw_pkg_ours,
            fail2ban_pkg_ours,
            bbr_prior_marker,
            &AddonOwnership::default(),
            Some("example.com"),
            selection,
            snapshot,
        )
    }

    // Both component-ownership markers present (mtproto_is_ours + .tt-bbr-prior) — the ONLY
    // authorization for the destructive telemt/BBR folds after the WR-8 tightening (snapshot
    // absence no longer authorizes). `bbr_marker` drives the revert to that recorded algo.
    fn script_full_ours(
        selection: &UninstallSelection,
        snapshot: Option<&PreInstallSnapshot>,
        telemt_port: u16,
        bbr_marker: Option<&str>,
    ) -> String {
        build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            telemt_port,
            true,
            false,
            false,
            bbr_marker,
            &AddonOwnership::default(),
            Some("example.com"),
            selection,
            snapshot,
        )
    }

    #[test]
    fn mtproto_fold_requires_the_marker_snapshot_absence_never_authorizes_wr8() {
        // WR-8 (18-UAT owner principle): the telemt fold fires ONLY on OUR `.tt-installed-mtproto`
        // marker (mtproto_is_ours). Snapshot "telemt was absent before us" NO LONGER authorizes —
        // an admin could have installed their own telemt after us, and first-touch absence would
        // wrongly destroy it. The marker path is covered by
        // `mtproto_fold_fires_on_ownership_marker_even_without_a_snapshot_18_09`.
        let sel = UninstallSelection::restore_all(); // mtproto = true

        // (1) snapshot proves telemt ABSENT but NO marker → NO fold (the WR-8 fix — was: folded).
        let absent = snapshot_all_ours(); // mtproto_present = false
        let s = script_with(&sel, Some(&absent), 8443);
        assert!(
            !s.contains(TELEMT_FOLD_TOKEN),
            "snapshot-absent alone must NOT authorize removing telemt (WR-8): {s}"
        );
        assert!(
            !s.contains("=== Step 5g:"),
            "no telemt fold header without the ownership marker: {s}"
        );

        // (2) snapshot shows telemt PRESENT (admin's own) + no marker → NO fold (D-05).
        let present = PreInstallSnapshot {
            mtproto_present: true,
            ..snapshot_all_ours()
        };
        let s = script_with(&sel, Some(&present), 8443);
        assert!(
            !s.contains(TELEMT_FOLD_TOKEN),
            "must NEVER remove a pre-existing (admin) telemt: {s}"
        );

        // (3) None snapshot (legacy) + no marker → NO fold (conservative).
        let s = script_with(&sel, None, 8443);
        assert!(
            !s.contains(TELEMT_FOLD_TOKEN),
            "legacy no-snapshot + no marker must not fold"
        );

        // (4) marker present but selection.mtproto UNCHECKED → NO fold (the checkbox still gates).
        let sel_no_mt = UninstallSelection {
            mtproto: false,
            ..UninstallSelection::restore_all()
        };
        let s = script_with_marker(&sel_no_mt, Some(&absent), 8443, true);
        assert!(
            !s.contains(TELEMT_FOLD_TOKEN),
            "unchecking MTProto must skip the fold"
        );
    }

    #[test]
    fn mtproto_fold_fires_on_ownership_marker_even_without_a_snapshot_18_09() {
        // 18-09: the LEGACY hole. A server with NO pre-install snapshot (installed before
        // the snapshot feature) whose MTProto WE installed carries the marker → the fold
        // MUST fire off the marker alone, closing the former «accepted D-06 tail».
        let sel = UninstallSelection::restore_all(); // mtproto = true

        // (1) LEGACY (snapshot=None) + marker present (ours) → fold FIRES.
        let s = script_with_marker(&sel, None, 8443, true);
        assert!(
            s.contains(TELEMT_FOLD_TOKEN),
            "legacy app-installed MTProto (marker present, no snapshot) must fold: {s}"
        );
        assert!(
            s.contains("=== Step 5g:"),
            "telemt fold step header missing under marker path"
        );

        // (2) LEGACY + NO marker (admin's own telemt, or not-yet-remarked) → NO fold (D-05).
        let s = script_with_marker(&sel, None, 8443, false);
        assert!(
            !s.contains(TELEMT_FOLD_TOKEN),
            "legacy with neither marker nor snapshot must NEVER fold (admin's telemt): {s}"
        );

        // (3) marker present but selection.mtproto UNCHECKED → NO fold (the checkbox still gates).
        let sel_no_mt = UninstallSelection {
            mtproto: false,
            ..UninstallSelection::restore_all()
        };
        let s = script_with_marker(&sel_no_mt, None, 8443, true);
        assert!(
            !s.contains(TELEMT_FOLD_TOKEN),
            "unchecking MTProto must skip the fold even with the marker"
        );

        // (4) marker AND snapshot-proves-present (admin's own, but we ALSO marked?) — marker
        //     wins the OR, so the fold fires. This is safe: OUR install only writes the marker
        //     when WE installed telemt, so a marker means it is genuinely ours regardless of
        //     what the snapshot recorded. Documents the OR semantics explicitly.
        let present = PreInstallSnapshot {
            mtproto_present: true,
            ..snapshot_all_ours()
        };
        let s = script_with_marker(&sel, Some(&present), 8443, true);
        assert!(
            s.contains(TELEMT_FOLD_TOKEN),
            "marker ownership must fold via the OR even if snapshot recorded present: {s}"
        );

        // (5) SACRED SSH-port re-assert stays LAST under the new marker branch too (D-INV-1).
        let last_reassert = s
            .rfind(SSH_REASSERT)
            .expect("final SSH re-assert must exist");
        let fold_off = s.find(TELEMT_FOLD_TOKEN).expect("telemt fold present");
        assert!(
            last_reassert > fold_off,
            "the FINAL SSH re-assert must come AFTER the marker-path MTProto fold (last={last_reassert}, fold={fold_off})"
        );
    }

    #[test]
    fn bbr_revert_requires_the_marker_snapshot_alone_never_authorizes_wr8() {
        // WR-8 (18-UAT owner principle): the BBR revert fires ONLY on OUR `.tt-bbr-prior` marker,
        // NOT the snapshot. A first-touch snapshot recording "BBR was off before us" does not
        // prove WE enabled the CURRENT BBR (an admin could have enabled it after us). The marker
        // path is covered by `bbr_fold_fires_on_prior_marker_even_without_a_snapshot_18_10`.
        let sel = UninstallSelection::restore_all(); // bbr = true

        // snapshot proves BBR was off (cubic) but NO marker → NO revert (was: reverted — WR-8 fix).
        let off = snapshot_all_ours(); // bbr_value = "cubic"
        let s = script_with(&sel, Some(&off), 0);
        assert!(
            !s.contains(BBR_FOLD_TOKEN),
            "snapshot-only (no marker) must NOT authorize a BBR revert (WR-8): {s}"
        );
        assert!(
            !s.contains("=== Step 5h:"),
            "no BBR fold header without the ownership marker: {s}"
        );

        // snapshot records reno, still no marker → NO revert.
        let reno = PreInstallSnapshot {
            bbr_value: "reno".to_string(),
            ..snapshot_all_ours()
        };
        let s = script_with(&sel, Some(&reno), 0);
        assert!(
            !s.contains("tcp_congestion_control=reno"),
            "snapshot alone must not drive a revert: {s}"
        );

        // None snapshot + no marker → NO revert.
        let s = script_with(&sel, None, 0);
        assert!(
            !s.contains(BBR_FOLD_TOKEN),
            "legacy no-snapshot + no marker must not revert BBR"
        );

        // marker present but selection.bbr UNCHECKED → NO revert (the checkbox still gates).
        let sel_no_bbr = UninstallSelection {
            bbr: false,
            ..UninstallSelection::restore_all()
        };
        let s = script_with_legacy_markers(&sel_no_bbr, Some(&off), false, false, Some("cubic"));
        assert!(
            !s.contains("=== Step 5h:"),
            "unchecking BBR must skip the revert even with the marker"
        );
    }

    #[test]
    fn bbr_fold_fires_on_prior_marker_even_without_a_snapshot_18_10() {
        // 18-10 legacy hole: a server with NO pre-install snapshot whose BBR WE enabled
        // carries the `.tt-bbr-prior` marker → the revert MUST fold off the marker alone,
        // restoring the recorded prior algo + deleting our sysctl lines + dropping the marker.
        let sel = UninstallSelection::restore_all(); // bbr = true

        // (1) LEGACY (snapshot=None) + marker "cubic" → fold FIRES, restores cubic, rm marker.
        let s = script_with_legacy_markers(&sel, None, false, false, Some("cubic"));
        assert!(
            s.contains("tcp_congestion_control=cubic"),
            "legacy marker must restore the recorded algo: {s}"
        );
        assert!(
            s.contains("=== Step 5h:"),
            "BBR fold step header missing under the marker path"
        );
        assert!(
            s.contains("rm -f /opt/trusttunnel/.tt-bbr-prior"),
            "the fold must drop the spent .tt-bbr-prior marker: {s}"
        );

        // (2) LEGACY + NO marker + NO snapshot → NO revert (conservative D-06).
        let s = script_with_legacy_markers(&sel, None, false, false, None);
        assert!(
            !s.contains("=== Step 5h:"),
            "legacy with neither marker nor snapshot must not revert BBR: {s}"
        );

        // (3) marker records an admin's own BBR (`bbr`) → NEVER reverted (whitelist refuses).
        let s = script_with_legacy_markers(&sel, None, false, false, Some("bbr"));
        assert!(
            !s.contains("=== Step 5h:"),
            "a marker recording 'bbr' must never revert (admin's BBR): {s}"
        );

        // (4) an unknown/garbage prior → NEVER reverted (not on the whitelist).
        let s = script_with_legacy_markers(&sel, None, false, false, Some("something-weird"));
        assert!(
            !s.contains("=== Step 5h:"),
            "an unknown prior algo must never revert: {s}"
        );

        // (5) marker present but selection.bbr UNCHECKED → NO revert (the checkbox still gates).
        let sel_no_bbr = UninstallSelection {
            bbr: false,
            ..UninstallSelection::restore_all()
        };
        let s = script_with_legacy_markers(&sel_no_bbr, None, false, false, Some("cubic"));
        assert!(
            !s.contains("=== Step 5h:"),
            "unchecking BBR must skip the revert even with the marker"
        );

        // (6) WR-8: the MARKER is the sole authority. Even with a snapshot recording cubic, the
        //     marker's recorded algo (reno) is what gets restored — the snapshot no longer drives.
        let off = snapshot_all_ours(); // bbr_value = "cubic" (ignored for the revert now)
        let s = script_with_legacy_markers(&sel, Some(&off), false, false, Some("reno"));
        assert!(
            s.contains("tcp_congestion_control=reno"),
            "the marker's recorded algo must be restored (WR-8): {s}"
        );
        assert!(
            !s.contains("tcp_congestion_control=cubic"),
            "the snapshot must not drive the revert when a marker exists: {s}"
        );
    }

    #[test]
    fn package_purge_fires_on_install_marker_even_without_a_snapshot_18_10() {
        // 18-10 legacy hole (FIX 2/3): a server with NO snapshot whose ufw/fail2ban WE
        // apt-installed carries the `.tt-installed-{ufw,fail2ban}` marker → the build-time
        // purge branch MUST be emitted off the marker alone (the in-shell $TT_INSTALLED_*
        // gate is the belt-and-suspenders second gate).
        let sel = UninstallSelection::restore_all();

        // (1) LEGACY + ufw install-marker (ours) → ufw purge emitted; fail2ban marker absent → not.
        let s = script_with_legacy_markers(&sel, None, true, false, None);
        assert!(
            s.contains("apt-get purge -y ufw"),
            "legacy ufw install-marker must emit the ufw purge: {s}"
        );
        assert!(
            !s.contains("apt-get purge -y fail2ban"),
            "no fail2ban marker ⇒ no fail2ban purge: {s}"
        );
        // Still marker-gated in-shell (double gate).
        assert!(
            s.contains(r#"[ "$TT_INSTALLED_UFW" = "1" ]"#),
            "ufw purge stays in-shell marker-gated"
        );

        // (2) LEGACY + fail2ban install-marker (ours) → fail2ban purge emitted; ufw absent → not.
        let s = script_with_legacy_markers(&sel, None, false, true, None);
        assert!(
            s.contains("apt-get purge -y fail2ban"),
            "legacy fail2ban install-marker must emit the fail2ban purge: {s}"
        );
        assert!(
            !s.contains("apt-get purge -y ufw"),
            "no ufw marker ⇒ no ufw purge: {s}"
        );

        // (3) LEGACY + NO markers (admin's pre-existing packages) → NEITHER purge (conservative).
        let s = script_with_legacy_markers(&sel, None, false, false, None);
        assert!(
            !s.contains("apt-get purge -y ufw"),
            "legacy without ufw marker ⇒ ufw kept (admin's): {s}"
        );
        assert!(
            !s.contains("apt-get purge -y fail2ban"),
            "legacy without fail2ban marker ⇒ fail2ban kept (admin's): {s}"
        );

        // (4) marker present but selection UNCHECKED → no purge (the checkbox still gates).
        let sel_keep = UninstallSelection {
            ufw: false,
            fail2ban: false,
            ..UninstallSelection::restore_all()
        };
        let s = script_with_legacy_markers(&sel_keep, None, true, true, None);
        assert!(
            !s.contains("apt-get purge -y ufw"),
            "unchecked ufw ⇒ no purge even with the marker"
        );
        assert!(
            !s.contains("apt-get purge -y fail2ban"),
            "unchecked fail2ban ⇒ no purge even with the marker"
        );

        // (5) admin-shared packages are STILL never purged (C-20 boundary holds under the marker path).
        let s = script_with_legacy_markers(&sel, None, true, true, None);
        assert!(
            !s.contains("purge -y certbot"),
            "must never purge certbot (C-20)"
        );
        assert!(!s.contains("purge -y curl"), "must never purge curl (C-20)");
        assert!(
            !s.contains("purge -y iptables"),
            "must never purge iptables (C-20)"
        );
    }

    #[test]
    fn pkg_marker_probe_reads_bare_test_f_and_parses_tokens_18_10() {
        // The probe must be a bare `test -f` (no content read → no leak, D-29) on the two
        // install-markers, and the parser must map the fixed tokens back to (ufw, fail2ban).
        let cmd = build_pkg_marker_probe("sudo ");
        assert!(
            cmd.contains("test -f /opt/trusttunnel/.tt-installed-ufw"),
            "must probe the ufw marker: {cmd}"
        );
        assert!(
            cmd.contains("test -f /opt/trusttunnel/.tt-installed-fail2ban"),
            "must probe the fail2ban marker: {cmd}"
        );
        assert!(
            !cmd.contains("cat "),
            "must NOT read marker content (bare test -f only): {cmd}"
        );
        assert_eq!(
            parse_pkg_marker_probe("UFW_PKG_OURS\nF2B_PKG_OURS"),
            (true, true)
        );
        assert_eq!(
            parse_pkg_marker_probe("UFW_PKG_NOT_OURS\nF2B_PKG_OURS"),
            (false, true)
        );
        assert_eq!(
            parse_pkg_marker_probe("UFW_PKG_OURS\nF2B_PKG_NOT_OURS"),
            (true, false)
        );
        assert_eq!(
            parse_pkg_marker_probe("UFW_PKG_NOT_OURS\nF2B_PKG_NOT_OURS"),
            (false, false)
        );
    }

    #[test]
    fn sacred_ssh_reassert_stays_last_under_the_legacy_marker_paths_18_10() {
        // D-INV-1 must hold for the new marker-driven branches too: the FINAL SSH re-assert
        // is the last firewall word even when the BBR revert + ufw purge fire off markers.
        let sel = UninstallSelection::restore_all();
        let s = script_with_legacy_markers(&sel, None, true, true, Some("cubic"));
        let last_reassert = s
            .rfind(SSH_REASSERT)
            .expect("final SSH re-assert must exist");
        let disable = s.rfind("ufw --force disable").expect("ufw disable present");
        assert!(
            last_reassert > disable,
            "SSH re-assert must be after the marker-driven ufw purge"
        );
        let step6 = s.find("=== Step 6:").expect("Step 6 present");
        assert!(last_reassert < step6, "final re-assert must precede Step 6");
    }

    #[test]
    fn uninstall_always_removes_the_whole_dir_and_verifies_absence() {
        // 18-UAT: users are part of the protocol → the teardown UNCONDITIONALLY removes the whole
        // install dir (the optional «keep users» preserve path was removed — owner decision). No
        // find-with-spares, no selection-aware verify: every uninstall blanket-removes {dir} and
        // success = {dir} gone.
        let s = script_with(
            &UninstallSelection::restore_all(),
            Some(&snapshot_all_ours()),
            0,
        );
        assert!(
            s.contains("rm -rfv /opt/trusttunnel"),
            "must blanket-remove the whole dir: {s}"
        );
        assert!(
            !s.contains("! -name credentials.toml"),
            "the keep-users preserve find must be gone: {s}"
        );
        assert!(
            s.contains("if ! test -d /opt/trusttunnel; then"),
            "verify success = dir absence: {s}"
        );
        assert!(
            s.contains("UNINSTALL_OK") && s.contains("UNINSTALL_FAILED"),
            "OK/FAILED sentinels present"
        );
        // The service is still torn down.
        assert!(
            s.contains("systemctl stop trusttunnel"),
            "service must still be stopped"
        );
        assert!(
            s.contains("rm -f /etc/systemd/system/trusttunnel.service"),
            "unit must still be removed"
        );

        // «код -1» fix: the CORE_REMOVED_OK sentinel must be emitted right after the dir removal
        // and BEFORE the ufw/Fail2ban teardown, so uninstall_server can confirm success from the
        // partial output even if that teardown resets the SSH connection mid-script.
        let core_ok = s
            .find("CORE_REMOVED_OK")
            .expect("CORE_REMOVED_OK sentinel present");
        let dir_rm = s
            .find("rm -rfv /opt/trusttunnel")
            .expect("dir removal present");
        // Anchor on the echo marker («=== Step 5e:»), not bare «Step 5e» which also appears in a
        // header comment far above the actual teardown step.
        let fw_teardown = s
            .find("=== Step 5e:")
            .expect("firewall teardown step present");
        assert!(
            dir_rm < core_ok,
            "core-removed sentinel must come AFTER the dir removal: {s}"
        );
        assert!(
            core_ok < fw_teardown,
            "core-removed sentinel must come BEFORE the firewall teardown: {s}"
        );
        assert!(
            s.contains("CORE_REMOVE_FAILED"),
            "the negative core-removal marker must also be present"
        );
    }

    #[test]
    fn sacred_ssh_reassert_is_last_firewall_op_under_every_selection() {
        // D-INV-1: for EVERY selection combo the FINAL SSH re-assert is the last firewall
        // statement — including after the MTProto fold (whose ufw delete-by-number runs).
        let combos: &[UninstallSelection] = &[
            UninstallSelection::restore_all(),
            UninstallSelection {
                ufw: false,
                fail2ban: false,
                bbr: false,
                mtproto: false,
            },
        ];
        let snap = snapshot_all_ours();
        for sel in combos {
            // WR-8: thread OUR markers so restore_all actually emits the telemt/BBR folds (the
            // snapshot alone no longer would); the all-false combo still folds nothing (selection
            // gates), so the `if let` below stays tolerant.
            let s = script_full_ours(sel, Some(&snap), 8443, Some("cubic"));
            let last_reassert = s
                .rfind(SSH_REASSERT)
                .expect("final SSH re-assert must exist");
            // Nothing that manipulates the firewall may come after the final re-assert.
            if let Some(disable) = s.rfind("ufw --force disable") {
                assert!(
                    last_reassert > disable,
                    "SSH re-assert must be after ufw disable ({sel:?})"
                );
            }
            if let Some(telemt) = s.rfind("=== Step 5g:") {
                assert!(
                    last_reassert > telemt,
                    "SSH re-assert must be after the MTProto fold ({sel:?})"
                );
            }
            // The final re-assert must sit before the non-firewall Step 6 binary removal.
            let step6 = s.find("=== Step 6:").expect("Step 6 present");
            assert!(
                last_reassert < step6,
                "final re-assert must precede Step 6 ({sel:?})"
            );
        }
    }

    #[test]
    fn component_folds_run_before_the_connection_resetting_step5e_cr2() {
        // CR-2 (Phase-18 re-review): the MTProto (5g) + BBR (5h) folds must be emitted BEFORE
        // Step 5e's fail2ban/ufw teardown. That teardown can reset THIS SSH channel (the «код -1»
        // case); a fold placed after it would silently never run while the app already reported
        // success — leaving telemt serving with a live secret / BBR still on.
        let snap = snapshot_all_ours();
        // WR-8: the folds now require OUR markers (mtproto_is_ours + .tt-bbr-prior), not the snapshot.
        let s = script_full_ours(
            &UninstallSelection::restore_all(),
            Some(&snap),
            8443,
            Some("cubic"),
        );
        let step5e = s.find("=== Step 5e:").expect("Step 5e present");
        let telemt = s
            .find("=== Step 5g:")
            .expect("MTProto fold present under restore_all+markers");
        let bbr = s
            .find("=== Step 5h:")
            .expect("BBR fold present under restore_all+markers");
        assert!(
            telemt < step5e,
            "MTProto fold (5g) must run BEFORE Step 5e: {s}"
        );
        assert!(bbr < step5e, "BBR fold (5h) must run BEFORE Step 5e: {s}");
    }

    #[test]
    fn package_purge_is_triple_gated_marker_and_snapshot_absent_and_selection() {
        // (a) snapshot proves the package was ABSENT + selection set ⇒ purge present
        //     (still marker-gated in-shell by $TT_INSTALLED_*).
        let sel = UninstallSelection::restore_all();
        let absent = snapshot_all_ours(); // ufw_present = fail2ban_present = false
        let s = script_with(&sel, Some(&absent), 0);
        assert!(
            s.contains("apt-get purge -y ufw"),
            "absent+selection ⇒ ufw purge present"
        );
        assert!(
            s.contains("apt-get purge -y fail2ban"),
            "absent+selection ⇒ fail2ban purge present"
        );
        assert!(
            s.contains(r#"[ "$TT_INSTALLED_UFW" = "1" ]"#),
            "ufw purge stays marker-gated in-shell"
        );
        assert!(
            s.contains(r#"[ "$TT_INSTALLED_F2B" = "1" ]"#),
            "fail2ban purge stays marker-gated in-shell"
        );

        // (b) snapshot proves the package was PRESENT pre-install ⇒ purge ABSENT (package kept).
        let present = PreInstallSnapshot {
            ufw_present: true,
            fail2ban_present: true,
            ..snapshot_all_ours()
        };
        let s = script_with(&sel, Some(&present), 0);
        assert!(
            !s.contains("apt-get purge -y ufw"),
            "snapshot-present ⇒ ufw kept (no purge)"
        );
        assert!(
            !s.contains("apt-get purge -y fail2ban"),
            "snapshot-present ⇒ fail2ban kept (no purge)"
        );

        // (c) M-01: None snapshot (legacy, no snapshot) ⇒ NEVER purge the package —
        //     matches CONTEXT D-07 + security-posture.md. (Was: purge present.)
        let s = script_with(&sel, None, 0);
        assert!(
            !s.contains("apt-get purge -y ufw"),
            "None (legacy) ⇒ ufw NEVER purged (D-07)"
        );
        assert!(
            !s.contains("apt-get purge -y fail2ban"),
            "None (legacy) ⇒ fail2ban NEVER purged (D-07)"
        );

        // selection UNCHECKED for a package ⇒ no purge for it even with snapshot-absent.
        let sel_keep = UninstallSelection {
            ufw: false,
            fail2ban: false,
            ..UninstallSelection::restore_all()
        };
        let s = script_with(&sel_keep, Some(&absent), 0);
        assert!(
            !s.contains("apt-get purge -y ufw"),
            "unchecked ufw ⇒ no purge"
        );
        assert!(
            !s.contains("apt-get purge -y fail2ban"),
            "unchecked fail2ban ⇒ no purge"
        );

        // (d) admin-shared packages are NEVER purged (C-20), under any gate combination.
        for snap in [Some(&absent), None] {
            let s = script_with(&sel, snap, 0);
            assert!(
                !s.contains("purge -y certbot"),
                "must never purge certbot (C-20)"
            );
            assert!(!s.contains("purge -y curl"), "must never purge curl (C-20)");
            assert!(
                !s.contains("purge -y iptables"),
                "must never purge iptables (C-20)"
            );
        }
    }

    #[test]
    fn deprovision_helpers_gate_purge_but_keep_rule_cleanup() {
        // build_fail2ban_deprovision(sudo, selected, emit_purge): selected+purge → full purge.
        let f2b_purge = build_fail2ban_deprovision("sudo ", true, true);
        assert!(f2b_purge.contains("apt-get purge -y fail2ban"));
        assert!(f2b_purge.contains("fail2ban-client unban --all"));
        // selected but NOT owned (conservative): keep the package but still remove OUR jail.local.
        let f2b_conservative = build_fail2ban_deprovision("sudo ", true, false);
        assert!(
            !f2b_conservative.contains("apt-get purge -y fail2ban"),
            "conservative must not purge"
        );
        assert!(
            !f2b_conservative.contains("systemctl stop fail2ban"),
            "conservative must not stop the admin daemon"
        );
        assert!(
            f2b_conservative.contains("rm -f /etc/fail2ban/jail.local"),
            "conservative still removes OUR jail"
        );
        assert!(
            f2b_conservative.contains(r#"set sshd unbanip "$TT_SSH_IP""#),
            "conservative scope-unbans this session IP"
        );

        // build_ufw_deprovision(sudo, selected, emit_purge): selected+purge → purge the package.
        let ufw_purge = build_ufw_deprovision("sudo ", true, true);
        assert!(ufw_purge.contains("apt-get purge -y ufw"));
        // selected but NOT owned (conservative): keep the package, only revert an enable WE made.
        let ufw_conservative = build_ufw_deprovision("sudo ", true, false);
        assert!(
            !ufw_conservative.contains("apt-get purge -y ufw"),
            "conservative must not purge ufw"
        );
        assert!(
            ufw_conservative.contains("ufw --force disable"),
            "conservative still reverts an enable WE made"
        );

        // M-01: the bare system-wide `apt-get autoremove -y` cascade is GONE from both
        // purge branches — we purge only the named package, never system orphans.
        assert!(
            !ufw_purge.contains("apt-get autoremove"),
            "ufw purge must not cascade-autoremove"
        );
        assert!(
            !f2b_purge.contains("apt-get autoremove"),
            "fail2ban purge must not cascade-autoremove"
        );
    }

    /// The administrator's fail2ban stays, and so does what stands in its settings. The app's own
    /// text goes in whatever values the panel has set, also the text of 3.2.0.
    #[test]
    fn harness_the_uninstall_deletes_only_its_own_jail_file() {
        const JAIL: &str = "/etc/fail2ban/jail.local";
        let ours = "[DEFAULT]\nignoreip = 127.0.0.1/8 ::1 203.0.113.7\n\n[sshd]\nbackend  = systemd\nenabled  = false\nport     = 2222\nfilter   = sshd\nmaxretry = 3\nbantime  = 3600\nfindtime = 600\n";
        let older = "[DEFAULT]\nbackend  = auto\nignoreip = 127.0.0.1/8 ::1\n\n[sshd]\nenabled  = true\nport     = ssh\nfilter   = sshd\nmaxretry = 5\nbantime  = 10m\nfindtime = 10m\n";
        let foreign = "[DEFAULT]\nbantime = 1h\n\n[sshd]\nenabled = true\n";
        let grown = format!("{ours}\n[nginx-http-auth]\nenabled = true\n");
        for emit_purge in [true, false] {
            for (text, goes) in [
                (ours, true),
                (older, true),
                (foreign, false),
                (grown.as_str(), false),
            ] {
                let Some(h) = ScriptHarness::new() else {
                    return;
                };
                h.write(JAIL, text);
                let step = build_fail2ban_deprovision("", true, emit_purge);
                let run = h.run(&format!(
                    "TT_INSTALLED_F2B=0; TT_SSH_IP=\nfail2ban-client() {{ true; }}\n{step}"
                ));
                assert_eq!(h.exists(JAIL), !goes, "{emit_purge}\n{text}\n{run:?}");
                assert_eq!(run.called("systemctl reload fail2ban"), goes, "{run:?}");
            }
        }
    }

    /// A server that installs its own updates holds the lock of dpkg. The package that stayed then
    /// keeps its settings: without the folder it does not start again, and the next install of the
    /// app has no place for its jail.
    #[test]
    fn harness_a_fail2ban_that_could_not_be_removed_keeps_its_settings() {
        const JAIL: &str = "/etc/fail2ban/jail.local";
        const OF_THE_PACKAGE: &str = "/etc/fail2ban/jail.conf";
        let ours = "[DEFAULT]\nbackend  = auto\nignoreip = 127.0.0.1/8 ::1\n\n[sshd]\nenabled  = true\nport     = ssh\nfilter   = sshd\nmaxretry = 5\nfindtime = 600\nbantime  = 600\n";
        for locked in [true, false] {
            let Some(h) = ScriptHarness::new() else {
                return;
            };
            h.write(JAIL, ours);
            h.write(OF_THE_PACKAGE, "[DEFAULT]\n");
            if locked {
                h.fail("apt-get", "purge");
            }
            let step = build_fail2ban_deprovision("", true, true);
            let run = h.run(&format!(
                "TT_INSTALLED_F2B=1; TT_SSH_IP=\nfail2ban-client() {{ true; }}\n{step}"
            ));
            assert!(
                run.called("apt-get purge -y fail2ban -o DPkg::Lock::Timeout=30"),
                "{run:?}"
            );
            assert_eq!(h.exists(OF_THE_PACKAGE), locked, "{run:?}");
            assert_eq!(run.printed("F2B_KEPT"), locked, "{run:?}");
            assert!(!h.exists(JAIL), "{run:?}");
        }
    }

    /// The script does not need the session it began in, and the app can ask later how it ended.
    #[test]
    fn a_removal_goes_on_without_its_session() {
        let s = script_with(
            &UninstallSelection::restore_all(),
            Some(&snapshot_all_ours()),
            0,
        );
        assert!(
            s.starts_with("trap '' HUP PIPE\nsudo touch /run/tt-removal "),
            "{s}"
        );
        assert!(
            s.trim_end()
                .ends_with("sudo rm -f /run/tt-removal 2>/dev/null || true"),
            "{s}"
        );
        // A purge that writes to a session nobody reads gives up halfway.
        let purges: Vec<&str> = s
            .lines()
            .filter(|line| line.contains("apt-get purge -y"))
            .collect();
        assert_eq!(purges.len(), 2, "{purges:?}");
        for purge in purges {
            assert!(
                purge.contains("-o DPkg::Lock::Timeout=30 </dev/null >/dev/null 2>&1"),
                "{purge}"
            );
        }
    }

    #[test]
    fn harness_the_answer_of_a_removal_waits_for_its_end() {
        let removed = dir_removed_condition("", "/opt/trusttunnel", false);
        let question = build_removal_answer("", &removed);
        for (left, answer) in [(false, "CORE_REMOVED_OK"), (true, "CORE_REMOVE_FAILED")] {
            let Some(h) = ScriptHarness::new() else {
                return;
            };
            h.write(REMOVAL_RUNS, "");
            if left {
                h.write("/opt/trusttunnel/vpn.toml", "");
            }
            let run = h.run(&format!(
                "n=0; sleep() {{ n=$((n+1)); [ \"$n\" -lt 3 ] || rm -f {REMOVAL_RUNS}; }}\n{question}\necho \"LOOKS=$n\""
            ));
            assert!(run.printed(answer) && run.printed("LOOKS=3"), "{run:?}");
        }
    }

    #[test]
    fn a_removal_that_takes_packages_away_waits_for_a_server_busy_with_its_updates() {
        let wait = build_packages_wait("sudo ");
        // An install of ours is ended first, or the app would wait for itself.
        let own = wait.find("=== Step 0: Stop any").expect("own install");
        let look = wait.find("apt-get -qq check").expect("look");
        assert!(own < look, "{wait}");
        assert!(
            wait.contains("-o DPkg::Lock::Timeout=180 </dev/null"),
            "{wait}"
        );

        const HELD: &str =
            "Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 7";
        assert_eq!(packages_busy("PACKAGES_FREE\n"), None);
        assert_eq!(
            packages_busy(&format!("Waiting for cache lock: {HELD}\nPACKAGES_FREE\n")),
            None,
            "it was held for a while only"
        );
        assert_eq!(
            packages_busy(&format!("E: {HELD}")),
            Some("SSH_DPKG_LOCKED".to_string())
        );
        for other in ["", "E: Unmet dependencies.", "env: 'apt-get': not found"] {
            assert_eq!(packages_busy(other), None, "{other}");
        }
    }

    #[test]
    fn the_wait_for_the_packages_comes_before_the_first_change() {
        let source = include_str!("./server_install.rs").replace("\r\n", "\n");
        let body: String = source
            .split("pub async fn uninstall_server(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("uninstall_server body")
            .split_whitespace()
            .collect();
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} missing: {body}"))
        };
        let built = at("letuninstall_script=build_uninstall_script(");
        let asked = at("ifuninstall_script.contains(\"apt-getpurge-y\")");
        let waited = at("build_packages_wait(sudo)");
        let refused = at("returnErr(busy)");
        let run = at("exec_command(&handle,app,&uninstall_script)");
        let came_back = at("answer_of_removal(app,&params,&question)");
        assert!(built < asked && asked < waited && waited < refused);
        assert!(refused < run && run < came_back);
    }

    #[test]
    fn unchecked_component_is_kept_as_is_not_disabled_or_stripped_wr1_wr2() {
        // WR-1/WR-2 (Phase-18 re-review): unchecking a component means «keep it». The keep-as-is
        // branch must NOT disable the firewall (WR-1) and must NOT delete our fail2ban jail.local
        // (WR-2 — it carries the admin-IP ignoreip self-ban whitelist).
        // ufw KEEP (selected=false): emit nothing that turns the firewall off.
        let ufw_keep = build_ufw_deprovision("sudo ", false, false);
        assert!(
            !ufw_keep.contains("ufw --force disable"),
            "keeping ufw must NOT disable it: {ufw_keep}"
        );
        assert!(
            !ufw_keep.contains("apt-get purge -y ufw"),
            "keeping ufw must NOT purge it: {ufw_keep}"
        );
        // fail2ban KEEP (selected=false): preserve jail.local + the ignoreip whitelist; no reload.
        let f2b_keep = build_fail2ban_deprovision("sudo ", false, false);
        assert!(
            !f2b_keep.contains("rm -f /etc/fail2ban/jail.local"),
            "keeping fail2ban must NOT delete jail.local (loses the ignoreip whitelist): {f2b_keep}"
        );
        assert!(
            !f2b_keep.contains("systemctl stop fail2ban"),
            "keeping fail2ban must NOT stop it: {f2b_keep}"
        );
        assert!(
            !f2b_keep.contains("apt-get purge -y fail2ban"),
            "keeping fail2ban must NOT purge it: {f2b_keep}"
        );
        // The whole-script view: unchecking both keeps them intact even with a snapshot-absent
        // record. Match the COMMAND form (`… 2>/dev/null`) so the assertion never trips on the
        // literal `ufw --force disable` that appears in the script's explanatory comments.
        let sel_keep = UninstallSelection {
            ufw: false,
            fail2ban: false,
            ..UninstallSelection::restore_all()
        };
        let s = script_with(&sel_keep, Some(&snapshot_all_ours()), 0);
        assert!(
            !s.contains("ufw --force disable 2>/dev/null"),
            "unchecked ufw must not be disabled at script level: {s}"
        );
        assert!(
            !s.contains("rm -f /etc/fail2ban/jail.local 2>/dev/null"),
            "unchecked fail2ban jail.local must survive: {s}"
        );
    }

    #[test]
    fn uninstall_teardown_reads_only_the_telemt_port_never_the_secret_c01() {
        // C-01 (RUNTIME, replaces the old source-grep D-29 test which was structurally
        // blind to exec_command's log echo): the uninstall path must resolve the telemt
        // port WITHOUT `cat`-ing the whole telemt.toml — otherwise exec_command echoes the
        // `[access.users] trusttunnel = "<hex>"` secret line into stderr + the deploy-log
        // event + app.log on EVERY uninstall.
        let cmd = super::super::server_mtproto::build_telemt_port_read("sudo ");
        assert!(
            !cmd.contains("cat /etc/telemt/telemt.toml"),
            "port read must NOT cat the whole telemt.toml (that leaks the secret): {cmd}"
        );
        assert!(
            cmd.contains("/etc/telemt/telemt.toml"),
            "port read must target telemt.toml: {cmd}"
        );

        // The parser turns the grep output (bare digits) into the integer.
        assert_eq!(
            super::super::server_mtproto::parse_telemt_port_line("8443\n"),
            8443
        );
        assert_eq!(super::super::server_mtproto::parse_telemt_port_line(""), 0);

        // Belt-and-suspenders: even a leaked telemt secret LINE is redacted by the log
        // sanitizer before any emit, so a future accidental full-file read cannot leak it.
        let hex = "0123456789abcdef0123456789abcdef";
        let leaked = format!("trusttunnel = \"{hex}\"");
        assert!(
            !crate::logging::sanitize(&leaked).contains(hex),
            "telemt secret must be redacted by sanitize before any emit"
        );
    }

    // ── derive_partial: server-verified resume probe (WIZARD-02, finding G) ──

    #[test]
    fn derive_partial_binary_only_is_partial() {
        // Binary present but nothing else → partial install.
        assert!(derive_partial(
            true, // binary
            false, false, false, false, false, // creds/rules/vpn/hosts/cert
            false, false, false, // unit_exists/unit_enabled/unit_active
        ));
    }

    #[test]
    fn derive_partial_binary_present_no_credentials_is_partial() {
        // binaryInstalled && !credentialsExist ⇒ partial=true (the canonical case).
        assert!(derive_partial(
            true,  // binary
            false, // credentials MISSING
            true, true, true, true, // rules/vpn/hosts/cert
            true, true, true, // unit present + enabled + active
        ));
    }

    #[test]
    fn derive_partial_all_present_enabled_active_is_complete() {
        // Everything present + unit enabled + active ⇒ partial=false (done-eligible).
        assert!(!derive_partial(
            true, // binary
            true, true, true, true, true, // creds/rules/vpn/hosts/cert
            true, // unit_exists
            true, // unit_enabled
            true, // unit_active
        ));
    }

    #[test]
    fn derive_partial_unit_present_but_not_enabled_is_partial() {
        // FINDING G: unit EXISTS but is NOT enabled (everything else present) ⇒
        // partial=true. The `systemctl enable --now` step is not done.
        assert!(derive_partial(
            true, // binary
            true, true, true, true, true,  // all config + cert present
            true,  // unit_exists
            false, // unit_enabled — NOT enabled
            true,  // unit_active (running but not enabled — still partial)
        ));
    }

    #[test]
    fn derive_partial_not_installed_is_not_partial() {
        // No binary → clean slate, NOT partial.
        assert!(!derive_partial(
            false, // binary
            false, false, false, false, false, false, false, false,
        ));
    }

    #[test]
    fn derive_partial_enabled_but_not_active_is_partial() {
        // Unit enabled but the service is not running ⇒ partial=true.
        assert!(derive_partial(
            true, // binary
            true, true, true, true, true, true,  // unit_exists
            true,  // unit_enabled
            false, // unit_active — NOT running
        ));
    }

    // ── Phase 39 plan 05, task 2: the overview learns about a due MTProto upgrade ──
    #[test]
    fn server_info_carries_the_mtproto_fix_flag() {
        let source = include_str!("./server_install.rs");
        let marker = concat!("pub async fn ", "check_server_installation(");
        let body = source
            .split(marker)
            .nth(1)
            // First column-0 brace is the function end; CRLF checkouts keep this working.
            .and_then(|s| s.split("\n}").next())
            .unwrap_or("");
        assert!(!body.is_empty(), "check_server_installation not found");
        assert!(
            body.contains("\"mtprotoFixAvailable\""),
            "server info must expose mtprotoFixAvailable"
        );
        assert!(
            body.contains("probe_mtproto_fix_available("),
            "the flag comes from the one read-only probe"
        );
    }

    #[test]
    fn a_server_without_a_running_vpn_is_asked_whether_it_is_a_relay() {
        let source = include_str!("./server_install.rs").replace("\r\n", "\n");
        let body = source
            .split("pub async fn check_server_installation(")
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .unwrap_or_default();
        assert!(body.contains("\"relay\": relay,"));
        // Never next to a running VPN: one more round trip on every look, for nothing.
        let asked = body
            .find("relay_self(&handle, sudo)")
            .expect("the question");
        let active = body
            .find("let relay = if service_active {")
            .expect("the condition");
        assert!(active < asked);
    }

    // ── Phase 39 plan 24, task 1: removing only the VPN keeps the proxy's files (gap 3) ──

    fn only_the_vpn() -> UninstallSelection {
        UninstallSelection {
            mtproto: false,
            ..UninstallSelection::restore_all()
        }
    }

    /// `<PREFIX>_EOF_<32 lowercase hex>` delimiter opened as `<<'...'` in the script.
    fn heredoc_delimiters(script: &str, prefix: &str) -> Vec<String> {
        let open = format!("<<'{prefix}_EOF_");
        script
            .match_indices(&open)
            .map(|(at, _)| {
                let rest = &script[at + 3..];
                rest[..rest.find('\'').unwrap_or(0)].to_string()
            })
            .collect()
    }

    #[test]
    fn uninstall_keeps_the_mtproto_fix_when_only_the_vpn_is_removed() {
        let s = mtproto_script(
            &AddonOwnership {
                nftables_pkg_ours: true,
                ..AddonOwnership::default()
            },
            &only_the_vpn(),
        );
        let step3m = s
            .find("=== Step 3m")
            .expect("the keep step is in the script");
        let migrate = s
            .find("install -d -m 0755 /var/lib/tt-mtproto")
            .expect("the migration text");
        let step4 = s.find("Step 4: Remove").expect("step 4");
        let remove = s.find("rm -rfv /opt/trusttunnel").expect("dir removal");
        assert!(
            step3m < migrate && migrate < step4 && step4 <= remove,
            "{s}"
        );
        assert!(s.contains("MTPROTO_HOME_OK"), "{s}");
        // The root heredoc has a fresh uuid delimiter.
        let found = heredoc_delimiters(&s, "MTPROTO_KEEP");
        assert_eq!(found.len(), 1, "{found:?}");
        let hex = found[0].strip_prefix("MTPROTO_KEEP_EOF_").unwrap_or("");
        assert!(
            hex.len() == 32 && hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
            "{found:?}"
        );
        // No fix removal and no proxy teardown.
        assert!(
            !s.contains("systemctl disable --now tt-mtproto-fix.service"),
            "{s}"
        );
        assert!(!s.contains("systemctl stop telemt"), "{s}");
        assert!(!s.contains("=== Step 5g"), "{s}");
    }

    #[test]
    fn uninstall_with_the_mtproto_box_ticked_tears_down_and_does_not_migrate() {
        let s = mtproto_script(
            &AddonOwnership::default(),
            &UninstallSelection::restore_all(),
        );
        assert!(s.contains("=== Step 5g"), "{s}");
        assert!(
            s.contains("systemctl disable --now tt-mtproto-fix.service"),
            "{s}"
        );
        assert!(
            s.contains("rm -rf /var/lib/tt-mtproto"),
            "both places go:\n{s}"
        );
        assert!(!s.contains("=== Step 3m"), "{s}");
        assert!(!s.contains("MTPROTO_KEEP_EOF_"), "{s}");
        assert!(!s.contains("MTPROTO_HOME_OK"), "{s}");
    }

    #[test]
    fn uninstall_of_a_proxy_that_is_not_ours_neither_migrates_nor_tears_down() {
        for selection in [only_the_vpn(), UninstallSelection::restore_all()] {
            let s = script_with(&selection, None, 8443);
            assert!(!s.contains("=== Step 3m"), "{s}");
            assert!(!s.contains("MTPROTO_KEEP_EOF_"), "{s}");
            assert!(!s.contains("=== Step 5g"), "{s}");
            assert!(!s.contains("/var/lib/tt-mtproto"), "{s}");
        }
    }

    // ── Phase 39 plan 35, task 2 (R2-MTP-WR-03 part 2): the keep step fails closed ──

    /// A server that still has the 3.2.0 layout: VPN files and the five MTProto names, all inside
    /// the VPN folder.
    fn seed_legacy_layout(h: &ScriptHarness) {
        h.write(
            "/opt/trusttunnel/vpn.toml",
            "listen_address = \"0.0.0.0:443\"\n",
        );
        h.write("/opt/trusttunnel/credentials.toml", "[[client]]\n");
        h.write("/opt/trusttunnel/hosts.toml", "[[main_hosts]]\n");
        h.write("/opt/trusttunnel/.tt-installed-mtproto", "");
        h.write("/opt/trusttunnel/.tt-mtproto-state", "fix=on\n");
        h.write(
            "/opt/trusttunnel/mtproto-fix.nft",
            "table inet tt_mtproto_fix {}\n",
        );
        h.write("/opt/trusttunnel/.tt-installed-nftables", "");
        h.write("/opt/trusttunnel/.mtproto-backup/telemt.toml", "old\n");
    }

    const LEGACY_NAMES: [&str; 5] = [
        ".tt-installed-mtproto",
        ".tt-mtproto-state",
        "mtproto-fix.nft",
        ".tt-installed-nftables",
        ".mtproto-backup",
    ];

    fn keep_and_remove(h: &ScriptHarness) -> HarnessRun {
        let script = format!(
            "{}\nif {}; then echo DIR_DONE; else echo DIR_LEFT; fi\n",
            build_mtproto_keep_and_dir_removal("", "/opt/trusttunnel", true),
            dir_removed_condition("", "/opt/trusttunnel", true),
        );
        h.run(&script)
    }

    #[test]
    fn harness_keep_step_moves_the_files_and_removes_the_folder() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        seed_legacy_layout(&h);
        let run = keep_and_remove(&h);
        assert!(run.printed("MTPROTO_HOME_OK"), "{run:?}");
        assert!(!run.printed("MTPROTO_KEEP_FAILED"), "{run:?}");
        assert!(!h.exists("/opt/trusttunnel"), "the folder is gone: {run:?}");
        for moved in [
            "/var/lib/tt-mtproto/.tt-installed-mtproto",
            "/var/lib/tt-mtproto/.tt-mtproto-state",
            "/var/lib/tt-mtproto/mtproto-fix.nft",
            "/var/lib/tt-mtproto/.tt-installed-nftables",
            "/var/lib/tt-mtproto/.mtproto-backup/telemt.toml",
        ] {
            assert!(h.exists(moved), "{moved}: {run:?}");
        }
        assert!(run.printed("DIR_DONE"), "{run:?}");
    }

    #[test]
    fn harness_keep_step_failure_keeps_the_mtproto_files_only() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        seed_legacy_layout(&h);
        // A regular file where the home folder should be: every move fails.
        h.write("/var/lib/tt-mtproto", "not a folder\n");
        let run = keep_and_remove(&h);
        assert!(run.printed("MTPROTO_HOME_FAILED"), "{run:?}");
        assert!(run.printed("MTPROTO_KEEP_FAILED"), "{run:?}");
        for gone in ["vpn.toml", "credentials.toml", "hosts.toml"] {
            assert!(
                !h.exists(&format!("/opt/trusttunnel/{gone}")),
                "{gone}: {run:?}"
            );
        }
        for kept in LEGACY_NAMES {
            assert!(
                h.exists(&format!("/opt/trusttunnel/{kept}")),
                "{kept} must stay so the proxy keeps its marker: {run:?}"
            );
        }
        // The protocol counts as removed: only the MTProto names are left.
        assert!(run.printed("DIR_DONE"), "{run:?}");
    }

    #[test]
    fn harness_dir_removed_condition_is_true_only_for_what_the_step_may_leave() {
        if ScriptHarness::new().is_none() {
            return;
        }
        // The folder holds the five MTProto names, plus a VPN file when `extra` is set.
        let probe = |keep_ok: u8, extra: bool| {
            let h = ScriptHarness::new().expect("harness");
            for name in LEGACY_NAMES {
                h.write(&format!("/opt/trusttunnel/{name}/x"), "");
            }
            if extra {
                h.write("/opt/trusttunnel/vpn.toml", "left over\n");
            }
            h.run(&format!(
                "TT_MTP_KEEP_OK={keep_ok}\nif {}; then echo DIR_DONE; else echo DIR_LEFT; fi\n",
                dir_removed_condition("", "/opt/trusttunnel", true)
            ))
        };
        let failed_keep = probe(0, false);
        assert!(failed_keep.printed("DIR_DONE"), "{failed_keep:?}");
        let failed_keep_with_vpn = probe(0, true);
        assert!(
            failed_keep_with_vpn.printed("DIR_LEFT"),
            "a VPN file left behind is a failed removal: {failed_keep_with_vpn:?}"
        );
        let moved_ok_but_folder_left = probe(1, false);
        assert!(
            moved_ok_but_folder_left.printed("DIR_LEFT"),
            "after a good move the folder itself must be gone: {moved_ok_but_folder_left:?}"
        );
    }

    #[test]
    fn without_the_keep_step_step_four_is_the_plain_removal() {
        let plain = build_mtproto_keep_and_dir_removal("sudo ", "/opt/trusttunnel", false);
        assert!(
            plain.contains("=== Step 4: Remove /opt/trusttunnel"),
            "{plain}"
        );
        assert!(plain.contains("sudo rm -rfv /opt/trusttunnel"), "{plain}");
        for absent in ["Step 3m", "MTPROTO_KEEP", "MTPROTO_HOME", "find "] {
            assert!(!plain.contains(absent), "{absent}: {plain}");
        }
        assert_eq!(
            dir_removed_condition("sudo ", "/opt/trusttunnel", false),
            "! test -d /opt/trusttunnel"
        );
    }

    #[test]
    fn the_keep_step_captures_the_migration_output_and_step_four_reads_it() {
        let keep = build_mtproto_keep_and_dir_removal("sudo ", "/opt/trusttunnel", true);
        let at = |needle: &str| {
            keep.find(needle)
                .unwrap_or_else(|| panic!("{needle} missing:\n{keep}"))
        };
        assert!(at("=== Step 3m") < at("TT_MTP_KEEP_OK=0"));
        assert!(at("TT_MTP_KEEP_OK=0") < at("TT_MTP_KEEP_OUT=$(sudo bash <<'MTPROTO_KEEP_EOF_"));
        assert!(at("TT_MTP_KEEP_OUT=$(") < at("install -d -m 0755 /var/lib/tt-mtproto"));
        assert!(at("install -d -m 0755 /var/lib/tt-mtproto") < at("=== Step 4: Remove"));
        assert!(at("=== Step 4: Remove") < at("if [ \"$TT_MTP_KEEP_OK\" = 1 ]; then"));
        assert!(at("if [ \"$TT_MTP_KEEP_OK\" = 1 ]; then") < at("MTPROTO_KEEP_FAILED"));
        // The failed branch removes everything but the five names, by name and at depth one.
        for name in LEGACY_NAMES {
            assert!(
                keep.contains(&format!("! -name '{name}'")),
                "{name}: {keep}"
            );
        }
        assert!(keep.contains("-mindepth 1 -maxdepth 1"), "{keep}");
        assert_eq!(
            keep.matches("rm -rfv /opt/trusttunnel").count(),
            1,
            "{keep}"
        );
        let delims = heredoc_delimiters(&keep, "MTPROTO_KEEP");
        assert_eq!(delims.len(), 1, "{delims:?}");
    }

    #[test]
    fn the_core_sentinel_and_the_verify_block_use_the_dir_removed_condition() {
        let sentinel = |cond: &str| {
            format!(
                "if {cond}; then echo \"CORE_REMOVED_OK\"; else echo \"CORE_REMOVE_FAILED\"; fi"
            )
        };
        let verify = |cond: &str| {
            format!("if {cond}; then\n    echo \"UNINSTALL_OK\"\nelse\n    echo \"UNINSTALL_FAILED\"\nfi")
        };
        let kept = mtproto_script(&AddonOwnership::default(), &only_the_vpn());
        let kept_cond = dir_removed_condition("sudo ", "/opt/trusttunnel", true);
        assert!(kept.contains(&sentinel(&kept_cond)), "{kept}");
        assert!(kept.contains(&verify(&kept_cond)), "{kept}");
        let plain = script_with(&UninstallSelection::restore_all(), None, 0);
        let plain_cond = dir_removed_condition("sudo ", "/opt/trusttunnel", false);
        assert!(plain.contains(&sentinel(&plain_cond)), "{plain}");
        assert!(plain.contains(&verify(&plain_cond)), "{plain}");
        assert!(!plain.contains("MTPROTO_KEEP_FAILED"), "{plain}");
    }

    // ── Phase 39 plan 35, task 3 (R2-CAM-WR-07): a removal waits at most 5 minutes for the site step ──

    use super::super::server_camouflage::acquire_site_lock;
    use super::{wait_for_site_lock, SITE_LOCK_WAIT};
    use std::time::Duration;

    #[test]
    fn the_site_lock_wait_is_exactly_five_minutes() {
        // The owner's rule: no wait is longer than 5 minutes.
        assert_eq!(SITE_LOCK_WAIT, Duration::from_secs(300));
    }

    #[tokio::test]
    async fn wait_for_site_lock_returns_the_guard_once_the_holder_lets_go() {
        let held = acquire_site_lock("lock-wait-a.invalid", 22).expect("the first lock");
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(held);
        });
        let got = tokio::time::timeout(
            Duration::from_secs(3),
            wait_for_site_lock("lock-wait-a.invalid", 22, Duration::from_secs(2)),
        )
        .await
        .expect("the wait ends inside its bound");
        assert!(got.is_some(), "the lock was free after 200 ms");
        releaser.await.expect("releaser");
    }

    #[tokio::test]
    async fn wait_for_site_lock_gives_up_at_its_bound_when_the_lock_stays_held() {
        let held = acquire_site_lock("lock-wait-b.invalid", 22).expect("the first lock");
        let started = std::time::Instant::now();
        let got = wait_for_site_lock("lock-wait-b.invalid", 22, Duration::from_millis(300)).await;
        assert!(got.is_none(), "a held lock is not taken");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the bound is respected: {:?}",
            started.elapsed()
        );
        drop(held);
    }

    #[test]
    fn the_uninstall_waits_for_the_site_lock_after_the_idle_wait_and_before_it_connects() {
        let source = include_str!("./server_install.rs").replace("\r\n", "\n");
        let body: String = source
            .split("pub async fn uninstall_server(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("uninstall_server body")
            .split_whitespace()
            .collect();
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} missing: {body}"))
        };
        // One clock for the whole pre-connect wait: the lock wait gets what the idle wait left of
        // the 5 minutes.
        assert!(at("Instant::now()") < at("await_deploy_idle(4000)"));
        assert!(at("await_deploy_idle(4000)") < at("wait_for_site_lock("));
        assert!(at("wait_for_site_lock(") < at("connect_with_app("));
        assert!(body.contains("SITE_LOCK_WAIT.saturating_sub("), "{body}");
        // A lock that stays held ends the removal before anything on the server is touched.
        let waiting = &body[at("wait_for_site_lock(")..at("connect_with_app(")];
        assert!(
            waiting.contains("emit_step(app,\"uninstall\",\"error\",UNINSTALL_SITE_BUSY)"),
            "{waiting}"
        );
        assert!(
            waiting.contains("returnErr(UNINSTALL_SITE_BUSY.to_string())"),
            "{waiting}"
        );
        // The guard is kept to the end of the function (a `_` binding would drop it at once).
        assert!(body.contains("let_site_lock="), "{body}");
        assert!(!body.contains("let_="), "{body}");
    }

    // ── Phase 39 plan 05, task 3: nftables ownership in the full uninstall (D-23) ──

    #[test]
    fn addon_marker_probe_is_a_bare_test_with_fixed_tokens() {
        let cmd = build_addon_marker_probe("sudo ");
        assert!(
            cmd.contains("test -f /var/lib/tt-mtproto/.tt-installed-nftables"),
            "probe:\n{cmd}"
        );
        // An install of an earlier build keeps its marker in the VPN folder.
        assert!(
            cmd.contains("test -f /opt/trusttunnel/.tt-installed-nftables"),
            "probe:\n{cmd}"
        );
        assert!(cmd.contains("NFT_PKG_OURS") && cmd.contains("NFT_PKG_NOT_OURS"));
        assert!(!cmd.contains("cat "), "no content read, D-29:\n{cmd}");
    }

    #[test]
    fn addon_marker_parser_reads_only_whole_line_tokens() {
        assert!(parse_addon_marker_probe("NFT_PKG_OURS\n").nftables_pkg_ours);
        assert!(!parse_addon_marker_probe("NFT_PKG_NOT_OURS\n").nftables_pkg_ours);
        assert!(!parse_addon_marker_probe("").nftables_pkg_ours);
        assert!(!parse_addon_marker_probe("echo NFT_PKG_OURS later").nftables_pkg_ours);
    }

    fn mtproto_script(addons: &AddonOwnership, selection: &UninstallSelection) -> String {
        build_uninstall_script(
            "sudo ",
            "/opt/trusttunnel",
            "trusttunnel_endpoint",
            2222,
            8443,
            true,
            false,
            false,
            None,
            addons,
            None,
            selection,
            None,
        )
    }

    #[test]
    fn full_uninstall_purges_nftables_only_when_the_app_installed_it() {
        let ours = AddonOwnership {
            nftables_pkg_ours: true,
            ..AddonOwnership::default()
        };
        let s = mtproto_script(&ours, &UninstallSelection::restore_all());
        assert!(s.contains("apt-get purge -y nftables"), "script:\n{s}");
        let s = mtproto_script(
            &AddonOwnership::default(),
            &UninstallSelection::restore_all(),
        );
        assert!(!s.contains("apt-get purge -y nftables"), "script:\n{s}");
    }

    #[test]
    fn full_uninstall_keeps_nftables_when_the_proxy_is_not_selected() {
        let ours = AddonOwnership {
            nftables_pkg_ours: true,
            ..AddonOwnership::default()
        };
        let mut selection = UninstallSelection::restore_all();
        selection.mtproto = false;
        let s = mtproto_script(&ours, &selection);
        assert!(!s.contains("apt-get purge -y nftables"), "script:\n{s}");
    }

    #[test]
    fn a_proxy_with_web_alone_goes_with_the_protocol() {
        let toml = |ip: &str, enabled: bool| {
            format!(
                "[server]\nport = 8443\n[[server.listeners]]\nip = \"{ip}\"\nport = 8443\n\
                 [[server.listeners]]\nip = \"127.0.0.1\"\nport = 18080\ntransport = \"web\"\n\
                 [web]\nenabled = {enabled}\n"
            )
        };
        for (telemt_toml, goes) in [
            (toml("127.0.0.1", true), true),
            (toml("0.0.0.0", true), false),
            // Somebody put MTProto behind a program of their own.
            (toml("127.0.0.1", false), false),
            (String::new(), false),
        ] {
            let mut unticked = UninstallSelection::restore_all();
            unticked.mtproto = false;
            assert_eq!(
                unticked.with_a_proxy_of_web_alone(&telemt_toml).mtproto,
                goes,
                "{telemt_toml}"
            );
            assert!(
                UninstallSelection::restore_all()
                    .with_a_proxy_of_web_alone(&telemt_toml)
                    .mtproto
            );
        }
    }

    #[test]
    fn full_uninstall_removes_the_fix_with_the_proxy() {
        let s = mtproto_script(
            &AddonOwnership::default(),
            &UninstallSelection::restore_all(),
        );
        assert!(s.contains("systemctl disable --now tt-mtproto-fix.service"));
        assert!(s.contains("nft delete table inet tt_mtproto_fix"));
        assert!(s.contains("/opt/trusttunnel/.tt-mtproto-state"));
    }

    #[test]
    fn uninstall_server_reads_the_addon_markers_before_building_the_script() {
        let source = include_str!("./server_install.rs");
        let marker = concat!("pub async fn ", "uninstall_server(");
        let body = source
            .split(marker)
            .nth(1)
            .and_then(|s| s.split("\n}").next())
            .unwrap_or("");
        assert!(!body.is_empty(), "uninstall_server not found");
        let read = body
            .find("build_addon_marker_probe(")
            .expect("the add-on markers must be read in uninstall_server");
        let build = body
            .find("build_uninstall_script(")
            .expect("script build site");
        assert!(
            read < build,
            "Step 4 removes /opt/trusttunnel, so the markers are read first"
        );
        assert!(body.contains("&addons"), "the ownership reaches the script");
    }

    // ── Phase 39 plan 12, task 3: the app's site goes with the server (D-21, D-11) ──

    #[test]
    fn addon_marker_probe_also_reports_the_nginx_marker_and_the_site_state() {
        let cmd = build_addon_marker_probe("sudo ");
        assert!(
            cmd.contains("test -f /opt/trusttunnel/.tt-installed-nginx"),
            "probe:\n{cmd}"
        );
        assert!(cmd.contains("NGINX_PKG_OURS") && cmd.contains("NGINX_PKG_NOT_OURS"));
        assert!(
            cmd.contains("test -f /opt/trusttunnel/camouflage/state"),
            "probe:\n{cmd}"
        );
        assert!(cmd.contains("CAMO_STATE_PRESENT") && cmd.contains("CAMO_STATE_ABSENT"));
        assert!(!cmd.contains("cat "), "no content read, D-29:\n{cmd}");
    }

    #[test]
    fn addon_marker_parser_fills_the_site_fields_from_whole_line_tokens() {
        let both =
            parse_addon_marker_probe("NFT_PKG_NOT_OURS\nNGINX_PKG_OURS\nCAMO_STATE_PRESENT\n");
        assert!(both.camouflage_site_ours && both.nginx_pkg_ours && !both.nftables_pkg_ours);
        let neither = parse_addon_marker_probe("NGINX_PKG_NOT_OURS\nCAMO_STATE_ABSENT\n");
        assert!(!neither.camouflage_site_ours && !neither.nginx_pkg_ours);
        let prose = parse_addon_marker_probe("echo CAMO_STATE_PRESENT NGINX_PKG_OURS later");
        assert!(!prose.camouflage_site_ours && !prose.nginx_pkg_ours);
        let empty = parse_addon_marker_probe("");
        assert!(!empty.camouflage_site_ours && !empty.nginx_pkg_ours);
    }

    fn site_script(camouflage_site_ours: bool, nginx_pkg_ours: bool) -> String {
        mtproto_script(
            &AddonOwnership {
                camouflage_site_ours,
                nginx_pkg_ours,
                ..AddonOwnership::default()
            },
            &UninstallSelection::restore_all(),
        )
    }

    #[test]
    fn full_uninstall_removes_the_apps_site_only_when_its_state_exists() {
        let ours = site_script(true, false);
        assert!(ours.contains("Step 5i"), "script:\n{ours}");
        assert!(
            ours.contains(&super::super::server_camouflage::build_site_files_removal(
                false
            )),
            "the removal text of the site builder is folded in:\n{ours}"
        );
        assert!(ours.contains("rm -f /etc/nginx/conf.d/tt-camouflage.conf"));
        assert!(ours.contains("rm -rf /var/www/tt-site"));

        let foreign = site_script(false, true);
        assert!(!foreign.contains("Step 5i"), "script:\n{foreign}");
        assert!(
            !foreign.contains("tt-camouflage.conf"),
            "script:\n{foreign}"
        );
        assert!(!foreign.contains("/var/www/tt-site"), "script:\n{foreign}");
    }

    #[test]
    fn full_uninstall_purges_the_web_server_only_under_the_apps_marker() {
        let installed_by_app = site_script(true, true);
        assert!(
            installed_by_app.contains("apt-get purge -y \"$TT_NGX_PKG\" nginx-common"),
            "script:\n{installed_by_app}"
        );
        let admin_web_server = site_script(true, false);
        assert!(
            !admin_web_server.contains("apt-get purge -y \"$TT_NGX_PKG\""),
            "a web server the app did not install is never purged:\n{admin_web_server}"
        );
        assert!(
            admin_web_server.contains("nginx -t"),
            "only a checked reload"
        );
    }

    #[test]
    fn site_removal_runs_as_root_in_a_random_heredoc_before_the_marker_folder_goes() {
        let s = site_script(true, true);
        let step = s.find("Step 5i").expect("Step 5i");
        let step4 = s.find("=== Step 4:").expect("Step 4");
        assert!(
            step < step4,
            "the nginx marker lives in /opt/trusttunnel, which Step 4 removes"
        );
        let after = &s[step..];
        assert!(
            after.contains("sudo bash <<'CAMO_TEARDOWN_EOF_"),
            "script:\n{s}"
        );
        let delim_start = after.find("CAMO_TEARDOWN_EOF_").unwrap();
        let delim: String = after[delim_start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        assert!(
            delim.len() > "CAMO_TEARDOWN_EOF_".len() + 8,
            "uuid suffix: {delim}"
        );
        assert_eq!(
            after.matches(delim.as_str()).count(),
            2,
            "opened and closed once"
        );
    }

    #[test]
    fn two_scripts_use_different_site_heredoc_delimiters() {
        let pick = |s: &str| {
            let i = s.find("CAMO_TEARDOWN_EOF_").unwrap();
            s[i..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect::<String>()
        };
        assert_ne!(
            pick(&site_script(true, false)),
            pick(&site_script(true, false))
        );
    }

    #[test]
    fn the_install_script_comments_no_longer_call_the_camouflage_dropped() {
        let source = include_str!("./server_install.rs").replace("\r\n", "\n");
        let marker = ["CAMOUFLAGE", " REMOVED"].concat();
        assert_eq!(source.matches(marker.as_str()).count(), 0);
    }
}
