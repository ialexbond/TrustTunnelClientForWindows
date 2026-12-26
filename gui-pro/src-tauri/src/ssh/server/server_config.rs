use super::super::sanitize::{
    validate_client_name, validate_display_name, validate_dns_list, validate_fqdn_sni,
    validate_ssh_host,
};
use super::super::*;
use super::server_camouflage::{CAMOUFLAGE_CHANGE_DONE, CAMOUFLAGE_VPN_BACKUP};
use super::user_files::{read_file, RULES_FILE};
use super::users_advanced::UserAdvanced;
use russh::client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The endpoint restart after a vpn.toml write could not be queued (LS-03). Named at the top of
/// the file: the error-code guard reads only the text before the first test module.
pub(crate) const ERR_VPN_TOML_RESTART_FAILED: &str = "VPN_TOML_RESTART_FAILED";

/// S-5 (04-SECURITY-REVIEW.md): the `endpoint_hostname` we read from the server's
/// `hosts.toml` (and the `hostname -f` fallback) is server-controlled and gets
/// interpolated UNQUOTED into the `-a {host:port}` arg of the deeplink-export
/// command. A malicious / compromised server could return a hostname containing
/// shell metacharacters (`a.com; rm -rf /`) and run arbitrary commands under the
/// operator's `sudo`. Before using such a hostname we run it through the existing
/// whitelist `validate_ssh_host` (hostname / IPv4 / IPv6 charset only). On failure
/// we return `None` so the caller falls through to its safe fallback instead of
/// interpolating attacker-controlled bytes. Whitelist-first per CLAUDE.md SAFETY-01.
fn validated_server_host(hostname: &str) -> Option<&str> {
    let h = hostname.trim();
    if h.is_empty() || h == "trusttunnel.local" {
        return None;
    }
    match validate_ssh_host(h) {
        Ok(()) => Some(h),
        Err(_) => None,
    }
}

/// WR-01 (04-REVIEW.md): the anti-DPI `client_random_prefix` we read back from the
/// server's `rules.toml` (via `find_user_rule`) is interpolated UNQUOTED into the
/// export command as `-r {prefix}`. Like `validated_server_host` (S-5), this value
/// crosses back from the remote host into a shell argument, so it MUST be
/// whitelist-validated before interpolation — not merely assumed-hex because of who
/// is supposed to have written the file. `rules.toml` lives on the remote and can be
/// edited out-of-band; a value like `aa; reboot` would otherwise inject a command
/// under the same `sudo` context. We require a non-empty, <=64-char string of ASCII
/// hex digits (the canonical shape `server_rules.rs` emits via `format!("{:02x}", ...)`)
/// and return `None` otherwise so the caller simply omits the `-r` flag.
/// Whitelist-first per CLAUDE.md SAFETY-01.
fn validated_hex_prefix(p: &str) -> Option<&str> {
    (!p.is_empty() && p.len() <= 64 && p.chars().all(|c| c.is_ascii_hexdigit())).then_some(p)
}

// ── REQ-15.1: Typed vpn.toml parser with extras preservation ───────────────
//
// Pattern follows `commands/config.rs::ClientConfig` (Phase 14.1 — known fields
// typed for safety, unknown fields preserved via `#[serde(flatten)] extra` so
// upstream sidecar additions don't get silently dropped on roundtrip).

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct VpnConfigKnown {
    // Quick Settings (D-1) — фокус Plan 04
    pub listen_address: String,
    pub ipv6_available: bool,
    pub allow_private_network_connections: bool,
    pub log_level: Option<String>,
    pub auth_failure_status_code: u16,

    // Already-shipped Overview toggles (D-1 — НЕ дублировать в Quick Settings UI;
    // парсятся для полноты bundle, но frontend Configuration не редактирует)
    pub ping_enable: bool,
    pub speedtest_enable: bool,
    pub ping_path: String,
    pub speedtest_path: String,

    // Required paths
    pub credentials_file: String,

    // Catch-all для всего остального (timeouts, listen_protocols.*, forward_protocol,
    // reverse_proxy, icmp, metrics) — preserved verbatim для Advanced editor
    #[serde(flatten)]
    pub extra: HashMap<String, toml::Value>,
}

impl Default for VpnConfigKnown {
    fn default() -> Self {
        Self {
            listen_address: "0.0.0.0:443".into(),
            ipv6_available: true,
            allow_private_network_connections: false,
            log_level: None,
            auth_failure_status_code: 407,
            ping_enable: false,
            speedtest_enable: false,
            ping_path: "/ping".into(),
            speedtest_path: "/speedtest".into(),
            credentials_file: "credentials.toml".into(),
            extra: HashMap::new(),
        }
    }
}

// REQ-15.1 extended: ConfigBundle covers 4 TOML files + service status (Phase 15.1).
// Plan 15.1-01 D-PRE-1: schema-driven editor reads vpn.toml + hosts.toml +
// credentials.toml + rules.toml in a single SSH channel (Pitfall 4 mitigation).
#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ConfigBundle {
    pub vpn_toml: String,
    pub hosts_toml: String,
    pub credentials_toml: String, // NEW Phase 15.1 — D-2.1 read-only preview (full content, masked at frontend D-11.1)
    pub rules_toml: String,       // NEW Phase 15.1 — D-2.3 editable с frontend-side ownership merge
    pub typed: VpnConfigKnown,
    pub allowed_sni: Vec<AllowedSniHost>,
    pub service_status: String,
}

/// Pure helper: parse raw vpn.toml string into typed struct, soft-failing to default
/// (so a corrupt server config doesn't break the entire UI).
pub fn parse_vpn_config_known(raw: &str) -> VpnConfigKnown {
    toml::from_str::<VpnConfigKnown>(raw).unwrap_or_default()
}

/// The port to put in the exported config address, read from the server's `listen_address`
/// text (E-18, P1). The text is server-controlled and reaches a `sudo` command, so it passes
/// `validate_export_port`; an empty answer (no `listen_address` line) keeps the default 443 and
/// anything else that is not a plain port stops the export with `SSH_EXPORT_PORT_INVALID`.
fn export_port_from_listen(listen_raw: &str) -> Result<u16, String> {
    let listen_addr = listen_raw.trim();
    if listen_addr.is_empty() {
        return Ok(443);
    }
    crate::ssh::sanitize::validate_export_port(listen_addr).map_err(str::to_string)
}

/// The `-a` arguments of a panel export command (R-08, D-24). The first entry is the IPv4 address
/// or name, the second (only for a server with a verified dual-stack listener) the IPv6 address,
/// so profiles and `tt://` links carry `[IPv4, IPv6]` and `addresses[0]` readers keep the IPv4
/// entry. Callers pass a whitelisted `first` (validated server host, validated SSH host or the
/// validated domain) and the `u16` from `export_port_from_listen`. The IPv6 value is a parsed
/// `Ipv6Addr` formatted through `Display`, never server text, and always bracketed (an unbracketed
/// `host:port` form is ambiguous for IPv6).
pub(crate) fn export_address_args(
    first: &str,
    port: u16,
    v6: Option<std::net::Ipv6Addr>,
) -> String {
    match v6 {
        Some(addr) => format!("-a {first}:{port} -a [{addr}]:{port}"),
        None => format!("-a {first}:{port}"),
    }
}

/// Pure helper: format-preserving listen_address mutation. Tested in isolation.
/// Layer 1 = char whitelist (returns Err with shell-metachar); Layer 2 = toml_edit parse (returns Err on malformed TOML).
pub fn update_listen_address_in_toml(raw_toml: &str, new_addr: &str) -> Result<String, String> {
    crate::ssh::sanitize::validate_listen_address(new_addr)?;
    let mut doc: toml_edit::DocumentMut = raw_toml
        .parse()
        .map_err(|e: toml_edit::TomlError| format!("Parse vpn.toml: {e}"))?;
    doc["listen_address"] = toml_edit::value(new_addr);
    Ok(doc.to_string())
}

/// Bundle parser: split raw &&-chained shell output into 5 sections by markers.
/// Returns (vpn_toml, hosts_toml, credentials_toml, rules_toml, service_status).
/// All five default to "" if marker missing (forward-compatible — Phase 15.1).
pub fn parse_config_bundle_output(raw: &str) -> (String, String, String, String, String) {
    let mut vpn = String::new();
    let mut hosts = String::new();
    let mut credentials = String::new();
    let mut rules = String::new();
    let mut service = String::new();
    let mut state: u8 = 0; // 0=skip, 1=vpn, 2=hosts, 3=credentials, 4=rules, 5=service
    for line in raw.lines() {
        match line.trim() {
            "---VPN_TOML---" => {
                state = 1;
                continue;
            }
            "---HOSTS_TOML---" => {
                state = 2;
                continue;
            }
            "---CREDENTIALS_TOML---" => {
                state = 3;
                continue;
            }
            "---RULES_TOML---" => {
                state = 4;
                continue;
            }
            "---SERVICE---" => {
                state = 5;
                continue;
            }
            _ => {}
        }
        match state {
            1 => {
                vpn.push_str(line);
                vpn.push('\n');
            }
            2 => {
                hosts.push_str(line);
                hosts.push('\n');
            }
            3 => {
                credentials.push_str(line);
                credentials.push('\n');
            }
            4 => {
                rules.push_str(line);
                rules.push('\n');
            }
            5 => {
                service.push_str(line.trim());
            }
            _ => {}
        }
    }
    (vpn, hosts, credentials, rules, service)
}

// ── M-01: allowed_sni discovery for Custom SNI autocomplete ─────────────────

/// One `[[main_hosts]]` entry from `/opt/trusttunnel/hosts.toml`, trimmed to the
/// two fields the frontend autocomplete needs: the hostname (implicitly always
/// valid as SNI) and the explicit `allowed_sni` whitelist.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowedSniHost {
    pub hostname: String,
    pub allowed_sni: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct HostsFile {
    #[serde(default)]
    main_hosts: Vec<HostsEntry>,
}

#[derive(Debug, Deserialize)]
struct HostsEntry {
    #[serde(default)]
    hostname: String,
    #[serde(default)]
    allowed_sni: Vec<String>,
}

/// Read `/opt/trusttunnel/hosts.toml`, parse `[[main_hosts]]` blocks, return the
/// hostname + allowed_sni list per host. Powers Custom SNI autocomplete in
/// UserModal (M-01) — so the user doesn't have to guess which SNI values the
/// server will accept before FIX-OO-14 rolls them back.
///
/// Soft-fail: empty file / parse error returns `Ok(vec![])` so the UI falls
/// back to "no suggestions, validator silent" instead of blocking the modal.
pub async fn get_allowed_sni_list(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
) -> Result<Vec<AllowedSniHost>, String> {
    let sudo = detect_sudo(handle, app).await;
    let dir = ENDPOINT_DIR;
    let (content, _) = exec_command(
        handle,
        app,
        &format!("{sudo}cat {dir}/hosts.toml 2>/dev/null || echo ''"),
    )
    .await?;
    Ok(parse_allowed_sni_from_hosts_toml(&content))
}

fn parse_allowed_sni_from_hosts_toml(content: &str) -> Vec<AllowedSniHost> {
    let Ok(parsed) = toml::from_str::<HostsFile>(content) else {
        return Vec::new();
    };
    parsed
        .main_hosts
        .into_iter()
        .filter(|h| !h.hostname.is_empty())
        .map(|h| AllowedSniHost {
            hostname: h.hostname,
            allowed_sni: h.allowed_sni,
        })
        .collect()
}

/// Render a REJECTED client name so it is safe to put in a `CODE|detail` payload.
///
/// Phase 25 (WR-01): `SSH_CLIENT_NAME_INVALID|{name}` exists to tell the user WHICH name was
/// refused — but the name is here precisely because it failed `validate_client_name`'s
/// whitelist, so it may hold anything the frontend (or a hand-edited server
/// `credentials.toml`) put there: the `|` that separates code from detail, newlines, or
/// megabytes of text. Both would be at the sender's discretion in the user's snackbar.
///
/// Per the project's whitelist-not-blacklist rule this keeps only the characters the
/// validator itself accepts and replaces every other one with `?`, then caps the result at
/// the validator's own 64-character limit (a name longer than that is invalid by definition,
/// so nothing legitimate is ever truncated). The `…` marks the cut so the user can tell a
/// truncated echo from a short name.
fn echo_safe_client_name(s: &str) -> String {
    const MAX_ECHO: usize = 64; // == validate_client_name's own upper bound
    let mut out: String = s
        .chars()
        .take(MAX_ECHO)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@') {
                c
            } else {
                '?'
            }
        })
        .collect();
    if s.chars().nth(MAX_ECHO).is_some() {
        out.push('…');
    }
    out
}

/// Connect to a server where TrustTunnel is already installed,
/// export the client config via trusttunnel_endpoint, and save it locally.
/// NOTE: This function uses direct connect (NOT pooled) — deploy-style flow with emit_step.
pub async fn fetch_server_config(
    app: &tauri::AppHandle,
    params: SshParams,
    client_name: String,
    // #22: the frontend's per-run generation (same stamp rationale as deploy_server). The
    // post-deploy FINALIZE re-export passes the SAME op_id as the deploy run so its
    // re-emitted connect/auth/check/export/save/done cycle is stamped with the run that is
    // on screen; a standalone fetch passes its own fresh op_id.
    op_id: u64,
    // Best-effort GeoIP country code (Tauri maps JS `countryCode`) used ONLY to brand the
    // LOCAL config filename `[<CC>_]TrustTunnel_<login>.toml` so a re-export writes the
    // SAME branded name the Save-As dialog defaults to. None when unknown → no prefix.
    // client_config_filename ignores any non-2-ASCII-letter value, so it is safe unvalidated.
    country_code: Option<String>,
    // Phase 19 UAT: the Users-tab «Скачать конфиг» is a SAVE-to-a-chosen-location action, NOT an
    // "add to app". When Some(true) the export stages into the protected staging folder (E-08)
    // instead of user_data_dir(), so the folder-as-truth adoption scan (which only reads the data dir) never
    // sees it → no unwanted Connection-tab card, and no in-place overwrite of a same-named tracked
    // config. The wizard's FINALIZE re-export omits this (None) → still writes the active config into
    // the data dir as before. (Tauri maps JS `stageToTemp`.)
    stage_to_temp: Option<bool>,
) -> Result<String, String> {
    super::super::set_deploy_op_id(op_id);
    emit_step(app, "connect", "progress", "Connecting to server...");
    let handle = params
        .connect_with_app(app.clone())
        .await
        .inspect_err(|e| {
            emit_step(app, "connect", "error", e);
        })?;
    emit_step(app, "connect", "ok", "Connected to server");
    emit_step(app, "auth", "ok", "Authentication successful");

    // Check TrustTunnel is installed
    emit_step(
        app,
        "check",
        "progress",
        "Checking TrustTunnel on server...",
    );

    // As root: a folder closed to this login would read as «not installed».
    let sudo = detect_sudo(&handle, app).await;
    let (bin_check, _) = exec_command(
        &handle,
        app,
        &format!(
            "{sudo}test -f {bin} && echo TT_EXISTS || echo TT_MISSING",
            bin = ENDPOINT_BINARY
        ),
    )
    .await?;

    if !bin_check.contains("TT_EXISTS") {
        // Phase 25 (WR-01 / D-05): the STEP channel and the RETURN value deliberately carry
        // different text — do not "simplify" them back into one `msg` binding.
        //   • The step payload keeps the human sentence, because `DeployingStep.tsx:233`
        //     renders `step.message` VERBATIM for an errored row. Feeding it a bare
        //     `SSH_…|…` would put machine text on the wizard's progress list.
        //   • The Err is what reaches the Users-tab download snackbar, which translates by
        //     stable code (`translateSshError`). Before this it returned English prose with
        //     no code at all, so neither translator could touch it and the user read
        //     «TrustTunnel not found on server (/opt/…)» in English.
        // The binary path stays in the code's detail slot so the activity log keeps
        // everything the old message carried; the Russian copy does not render it (a
        // non-technical reader cannot act on an absolute server path).
        emit_step(
            app,
            "check",
            "error",
            &format!(
                "TrustTunnel not found on server ({bin})",
                bin = ENDPOINT_BINARY
            ),
        );
        return Err(format!(
            "SSH_ENDPOINT_NOT_INSTALLED|{bin}",
            bin = ENDPOINT_BINARY
        ));
    }

    // Check config files exist
    let (cfg_check, _) = exec_command(
        &handle,
        app,
        &format!(
            "{sudo}test -f {dir}/vpn.toml && {sudo}test -f {dir}/hosts.toml && echo CFG_OK || echo CFG_MISSING",
            dir = ENDPOINT_DIR
        ),
    )
    .await?;

    if !cfg_check.contains("CFG_OK") {
        // Same step/return split as the binary check above. No detail slot: the two file
        // names are a compile-time constant of the endpoint layout, so the Russian sentence
        // can name them itself instead of interpolating a value that never varies.
        emit_step(
            app,
            "check",
            "error",
            "Configuration files not found on server (vpn.toml / hosts.toml)",
        );
        return Err("SSH_ENDPOINT_CONFIG_MISSING".into());
    }

    emit_step(app, "check", "ok", "TrustTunnel installed, config found");

    // Determine the server's listen address for the export command
    let (listen_raw, _) = exec_command(
        &handle,
        app,
        &format!(
            r#"{sudo}grep -oP 'listen_address\s*=\s*"\K[^"]+' {cfg} 2>/dev/null || echo '0.0.0.0:443'"#,
            cfg = ENDPOINT_CONFIG
        ),
    )
    .await?;
    let listen_port = export_port_from_listen(&listen_raw)?;

    // Try to determine the address the endpoint uses (domain from hosts.toml or fallback to host IP)
    let (hostname_raw, _) = exec_command(
        &handle,
        app,
        &format!(
            r#"{sudo}grep -oP 'hostname\s*=\s*"\K[^"]+' {dir}/hosts.toml 2>/dev/null | head -1"#,
            dir = ENDPOINT_DIR
        ),
    )
    .await?;
    // S-5: validate the server-returned hostname before interpolating it into
    // the `-a` flag; on reject, fall back to the operator-provided `params.host`
    // (which is itself validated by validate_ssh_host at the connect layer).
    let export_host = match validated_server_host(hostname_raw.trim()) {
        Some(h) => h.to_string(),
        None => params.host.clone(),
    };

    emit_step(app, "export", "progress", "Exporting client config...");

    // R-08: the second `-a` comes only from a verified dual-stack listener. A probe error leaves
    // `v6` empty so the export goes on with one address (D-23a); the probe result is never logged.
    let v6 = crate::ssh::server::server_ipv6::probe_ipv6(app, &handle)
        .await
        .ok()
        .and_then(|p| crate::ssh::server::server_ipv6::export_ipv6_for(&p));

    // Pre-check: list available usernames from credentials.toml
    let available_users = super::user_files::user_names(&handle).await?;

    // Use provided client_name, or auto-pick first available user from credentials.toml
    let name = if !client_name.trim().is_empty() {
        client_name.trim().to_string()
    } else if let Some(first) = available_users.first() {
        first.to_string()
    } else {
        "client".to_string()
    };

    // IN-04 (04-REVIEW.md): validate the client name BEFORE it is logged or used.
    // When `name` is auto-picked from `available_users` it is a value read off the
    // server's credentials.toml — a malicious username there would otherwise reach
    // the deploy-log event (emit_log is sanitized for `key = value` secrets, but a
    // username is not secret-shaped) before the validation gate. Validate first so
    // the auto-picked username is never logged unvalidated.
    //
    // Phase 25 (WR-01 / D-05): wrap the shared validator's English prose in a stable code.
    // `validate_client_name` itself is left ALONE on purpose. Its other two production
    // callers are the deeplink exports (`export_config_deeplink` / `..._advanced`), whose
    // failure lands in `UserConfigModal`'s `setDeeplinkError(formatError(e))` and is rendered
    // RAW (`message={effectiveError}`, UserConfigModal.tsx:414). Changing the validator
    // globally would swap an English sentence for a bare machine code on that surface —
    // a regression, not a fix. So the code is minted at THIS call site only.
    validate_client_name(&name).map_err(|e| {
        // The log/step channel keeps the validator's own reason (which of the two rules
        // was broken); the returned code carries the refused NAME, which is what the user
        // has to change. Neither channel loses information the other had.
        emit_step(app, "export", "error", &format!("Invalid client name: {e}"));
        format!("SSH_CLIENT_NAME_INVALID|{}", echo_safe_client_name(&name))
    })?;

    if client_name.trim().is_empty() && !available_users.is_empty() {
        emit_log(
            app,
            "info",
            &format!("Client name not specified, using: {name}"),
        );
    }

    if !available_users.is_empty() {
        emit_log(
            app,
            "info",
            &format!("Available users: {}", available_users.join(", ")),
        );
        if !available_users.contains(&name) {
            let available = available_users.join(", ");
            // Same step/return split. BOTH details survive into the code — which user was
            // asked for and which ones the server actually has is the whole actionable
            // content of this failure, so the Russian copy renders them (dropping them
            // would leave the user with "not found" and nothing to do about it).
            // `name` is whitelist-validated above; the available list is server-controlled
            // (the frontend rejoins everything past the second `|`, so a username
            // containing a separator cannot truncate the list — see translateSshError).
            emit_step(
                app,
                "export",
                "error",
                &format!("User '{name}' not found in credentials.toml. Available: {available}"),
            );
            return Err(format!("SSH_USER_NOT_IN_CREDENTIALS|{name}|{available}"));
        }
    }

    // FIX-OO-4: pull the user's anti-DPI prefix out of rules.toml so we can
    // pass it to the CLI via `-r <prefix>`. Same reason as the deeplink
    // export path — without the flag, the CLI emits `client_random_prefix = ""`
    // (empty), the overlay-normalizer leaves `client_random = ""`, sidecar
    // sends no prefix, and a prefix-requiring server rule rejects the
    // connection during TLS handshake with "Failed to verify certificate".
    let rules_content_for_prefix = read_file(&handle, RULES_FILE).await?.unwrap_or_default();
    let stored_prefix = super::find_user_rule(&rules_content_for_prefix, &name)
        .ok()
        .flatten()
        .and_then(|r| r.client_random_prefix);
    // WR-01: whitelist-validate the server-read prefix (hex only) before it
    // becomes an unquoted shell argument. An out-of-band-edited rules.toml could
    // otherwise smuggle `aa; reboot` into the sudo'd export command.
    let r_flag = stored_prefix
        .as_deref()
        .and_then(validated_hex_prefix)
        .map(|p| format!(" -r {p}"))
        .unwrap_or_default();

    let export_cmd = format!(
        "{program} -c {name} {addr_args}{r_flag} --format toml 2>&1",
        program = endpoint_command(sudo),
        addr_args = export_address_args(&export_host, listen_port, v6)
    );

    let (export_output, export_code) = exec_command_quiet(&handle, &export_cmd).await?;

    if let Err(message) = validate_config_export_result(&export_output, export_code) {
        // Endpoint output may contain passwords even on failure. It must never
        // become diagnostic prose, whether prefixed, truncated or redacted.
        emit_log(app, "error", "Client configuration export failed");
        emit_step(app, "export", "error", &message);
        return Err(message);
    }

    // Extract only the TOML part
    let endpoint_section: String = export_output
        .lines()
        .skip_while(|l| !l.starts_with('#') && !l.starts_with("hostname"))
        .collect::<Vec<_>>()
        .join("\n");

    let server_host = &params.host;
    let mut client_toml = build_client_config(
        &endpoint_section,
        &format!("Fetched from server {server_host}"),
    );

    // FIX-OO-3: upstream naming drift. The endpoint CLI's `compose_toml`
    // (lib/src/client_config.rs — first seen at v1.0.33, re-checked at the
    // v1.1.0 pin on 2026-09-04 and STILL the case) writes the anti-DPI hex value as
    // `client_random_prefix = "..."`, but the client sidecar parses
    // `client_random = "..."` (trusttunnel/src/config.cpp:140 — also what
    // the client-side README documents). Result: every client downloaded
    // from `--format toml` silently has the prefix stripped on parse,
    // anti-DPI goes unused, and if the server's rules require matching
    // prefix the connection is rejected before TLS settles. Rename here
    // so the written file matches the parser's expectation.
    //
    // Same class of upstream divergence: `server_display_name` → `name`
    // and `dns_servers` → `dns_upstreams` (upstream PR 668 renamed them).
    // Handle both legacy emissions just in case the server is on a
    // pre-rename endpoint build.
    client_toml = normalize_legacy_field_names(&client_toml);

    // The endpoint CLI reads its configured certificate on the SSH server and
    // exports it in this TOML. Its output already arrived over the confirmed SSH
    // connection; never replace that trust anchor with an unauthenticated probe.
    let advanced = super::users_advanced::get_user_advanced(app, &handle, name.clone()).await?;
    client_toml = apply_authenticated_export_policy(&client_toml, advanced.as_ref())?;

    emit_step(app, "export", "ok", "Config received");

    // Save locally
    emit_step(app, "save", "progress", "Saving configuration...");

    // The file name, the folder choice and the atomic write live in `save_exported_client_config`
    // so both branches are testable without an SSH session.
    let client_config_path = save_exported_client_config(
        stage_to_temp.unwrap_or(false),
        &name,
        country_code.as_deref(),
        &client_toml,
        &params.host,
    )?;
    let config_path_str = client_config_path.to_string_lossy().to_string();
    // D-29 / E-10: the progress line names the file only. The staging and data folders are paths
    // of the user's account and stay out of the log.
    let saved_name = client_config_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    emit_log(app, "info", &format!("Config saved: {saved_name}"));
    emit_step(app, "save", "ok", "Configuration saved");

    handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();

    emit_step(
        app,
        "done",
        "ok",
        "Config successfully fetched from server!",
    );

    Ok(config_path_str)
}

/// Write the exported client config and return its path (the save step of `fetch_server_config`).
///
/// `stage_to_temp = false` is the wizard re-export: the branded file goes directly into the data
/// root, where the profile store keeps the password in the protected store and out of the file
/// (E-01). `stage_to_temp = true` is the Users-tab download (Phase 19 UAT): the file goes to the
/// protected staging folder, never into the data root (so adoption never turns it into a card)
/// and never into the user-writable `%TEMP%` (E-08, T-38-30). It keeps `[endpoint].password`: it is
/// the connectable copy the user is about to save. A staging folder that cannot be made safe
/// fails with `SSH_STAGING_UNSAFE|<class>` and nothing is written anywhere else.
///
/// UAT 2026-06-19 (R1 consistency): the file carries the SAME branded per-login
/// `[<CC>_]TrustTunnel_<login>.toml` name that an install-time deploy writes, so a post-deploy
/// re-export lands in the same file and the on-disk name matches the Save-As default. `name` is
/// the validated first-user login; a BARE file name is joined onto the folder (never interpolated
/// into a path) and `client_config_filename` adds the branding, the degenerate-name and Windows
/// reserved-name guards, and ignores a malformed country. In the data root the profile of another
/// server under that name stays (`wizard_profile_path`, where `ssh_host` is explained); a staged
/// download keeps the plain name, because the user is asked where to save it.
///
/// PP-1: the write is atomic, so a crash can never leave the password-bearing file truncated.
fn save_exported_client_config(
    stage_to_temp: bool,
    name: &str,
    country_code: Option<&str>,
    client_toml: &str,
    ssh_host: &str,
) -> Result<std::path::PathBuf, String> {
    let config_dir = if stage_to_temp {
        // The protected folder is created and validated by `staging_dir`; a class of failure is all
        // that crosses (D-29).
        crate::protected_dir::staging_dir().map_err(|e| {
            let class = e.rsplit('|').next().unwrap_or("");
            format!("SSH_STAGING_UNSAFE|{class}")
        })?
    } else {
        let dir = user_data_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("SSH_MKDIR_FAILED|{e}"))?;
        dir
    };
    let file_name = super::super::deploy::client_config_filename(name, country_code);
    let mut path = config_dir.join(&file_name);
    // G-39-50: the wizard re-export lands in the adopted data folder, so it is marked pending (the
    // card comes only from «Добавить конфиг»). The Users-tab staging copy is never adopted: no marker.
    if !stage_to_temp {
        path = crate::commands::manifest::wizard_profile_path(
            &config_dir,
            &file_name,
            client_toml,
            ssh_host,
        );
        crate::commands::manifest::mark_wizard_pending(&config_dir, &path)
            .map_err(|e| format!("SSH_WRITE_CONFIG_FAILED|{e}"))?;
    }
    // `config_dir` is the data dir or the staging folder: confine to whichever it is.
    crate::profile_store::create_file_in(&config_dir, &path, client_toml.as_bytes())
        .map_err(|e| format!("SSH_WRITE_CONFIG_FAILED|{e}"))?;
    Ok(path)
}

/// Read the raw vpn.toml configuration from the remote server.
pub async fn get_server_config(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
) -> Result<String, String> {
    let sudo = detect_sudo(handle, app).await;

    let (output, code) = ended(
        exec_command_quiet(handle, &format!("{sudo}cat {cfg}", cfg = ENDPOINT_CONFIG)).await?,
    )?;

    if code != 0 {
        return Err("SSH_READ_CONFIG_FAILED".into());
    }

    Ok(output)
}

/// Failure diagnostics are restricted to a fixed code and numeric exit status.
/// SSH command output is credential-bearing, including unsuccessful CLI output.
/// Keep the check pure so failed-output disclosure is tested without SSH.
pub(crate) fn validate_config_export_result(output: &str, exit_code: i32) -> Result<(), String> {
    if exit_code != 0 || output.trim().is_empty() {
        return Err(format!("SSH_EXPORT_FAILED|{exit_code}"));
    }
    Ok(())
}

fn extract_exported_deeplink(output: &str, exit_code: i32) -> Result<String, String> {
    validate_config_export_result(output, exit_code)?;
    output
        .lines()
        .map(str::trim)
        .rfind(|line| line.starts_with("trusttunnel://") || line.starts_with("tt://"))
        .map(super::tlv_encoder::open_to_older_clients)
        .ok_or_else(|| format!("SSH_EXPORT_FAILED|{exit_code}"))
}

/// Export a client configuration as a deeplink URL from the remote server.
pub async fn export_config_deeplink(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    client_name: String,
) -> Result<String, String> {
    let sudo = detect_sudo(handle, app).await;

    // Get listen address from vpn.toml
    let (listen_raw, _) = exec_command(
        handle,
        app,
        &format!(r#"{sudo}grep -oP 'listen_address\s*=\s*"\K[^"]+' {cfg} 2>/dev/null || echo '0.0.0.0:443'"#, cfg = ENDPOINT_CONFIG),
    )
    .await?;
    let listen_port = export_port_from_listen(&listen_raw)?;

    // Try to determine hostname from hosts.toml, fallback to connection host
    let (hostname_raw, _) = exec_command(
        handle,
        app,
        &format!(
            r#"{sudo}grep -oP 'hostname\s*=\s*"\K[^"]+' {dir}/hosts.toml 2>/dev/null | head -1"#,
            dir = ENDPOINT_DIR
        ),
    )
    .await?;
    // S-5: validate the server-returned hostname from hosts.toml; if it is absent
    // or fails the whitelist, fall back to the server's own `hostname -f` (also
    // server-controlled → validated too); if that is unusable, default to localhost.
    let export_host = match validated_server_host(hostname_raw.trim()) {
        Some(h) => h.to_string(),
        None => {
            // Fallback: use the hostname from the server's perspective
            let (host_raw, _) = exec_command(handle, app, "hostname -f 2>/dev/null || hostname")
                .await
                .unwrap_or_default();
            match validated_server_host(host_raw.trim()) {
                Some(fb) => fb.to_string(),
                None => "localhost".to_string(),
            }
        }
    };

    // R-08: the second `-a` comes only from a verified dual-stack listener. A probe error leaves
    // `v6` empty so the export goes on with one address (D-23a); the probe result is never logged.
    let v6 = crate::ssh::server::server_ipv6::probe_ipv6(app, handle)
        .await
        .ok()
        .and_then(|p| crate::ssh::server::server_ipv6::export_ipv6_for(&p));

    // Validate client name before interpolating into shell command
    validate_client_name(&client_name)?;

    // The same as in the profile export: a rule of the server that asks for the prefix refuses
    // whoever comes without it.
    let rules = read_file(handle, RULES_FILE).await?.unwrap_or_default();
    let r_flag = super::find_user_rule(&rules, &client_name)
        .ok()
        .flatten()
        .and_then(|rule| rule.client_random_prefix)
        .as_deref()
        .and_then(validated_hex_prefix)
        .map(|prefix| format!(" -r {prefix}"))
        .unwrap_or_default();

    let export_cmd = format!(
        "{program} -c {client_name} {addr_args}{r_flag} --format deeplink 2>&1",
        program = endpoint_command(sudo),
        addr_args = export_address_args(&export_host, listen_port, v6)
    );

    // A deeplink contains the client password encoded in its payload. Do not
    // echo it into deploy events or diagnostic history.
    let (export_output, export_code) = exec_command_quiet(handle, &export_cmd).await?;

    extract_exported_deeplink(&export_output, export_code)
}

/// Toggle a boolean feature in vpn.toml (ping_enable, speedtest_enable, ipv6_available)
pub async fn update_config_feature(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    feature: String,
    enabled: bool,
) -> Result<(), String> {
    // Whitelist: only known feature names may be interpolated into shell commands
    let allowed_features = ["ping_enable", "speedtest_enable", "ipv6_available"];
    if !allowed_features.contains(&feature.as_str()) {
        return Err(format!("Invalid feature name: {}", feature));
    }

    let sudo = detect_sudo(handle, app).await;
    // R2-CAM-WR-06: an unfinished site change restores its saved copy over this edit.
    refuse_while_site_change_pending(handle, sudo).await?;

    let value = if enabled { "true" } else { "false" };

    // Try to replace the key if it already exists; if not, append it at the top of the file
    // (before any [section] headers). This handles both fresh configs that lack the key
    // entirely and configs where the key was previously set.
    let cmd = format!(
        r#"{sudo}grep -q "^[[:space:]]*{feature}[[:space:]]*=" {cfg} && \
           {sudo}sed -i "s/^[[:space:]]*{feature}[[:space:]]*=.*/{feature} = {value}/" {cfg} || \
           {sudo}sed -i "1i {feature} = {value}" {cfg}"#,
        cfg = ENDPOINT_CONFIG
    );

    let (_, code) = exec_command(handle, app, &cmd).await?;

    if code != 0 {
        return Err(format!(
            "Failed to update {feature} in vpn.toml (code {code})"
        ));
    }

    let _ = restart_endpoint(app, handle, sudo).await;

    Ok(())
}

/// Advanced deeplink export with the optional TLV fields the panel offers.
///
/// # Path branching (per memory/users-tab-upstream-audit-phase14.1.md — Path A chosen)
///
/// Path A (active): CLI produces base deeplink via supported CLI flags (0x03, 0x0B, 0x0C, 0x0D),
/// then `tlv_encoder::append_missing_tlvs` post-appends the 3 gap TLVs:
/// - 0x07 skip_verification
/// - 0x08 certificate DER
/// - 0x09 upstream_protocol
///
/// Path B (not active): Would return base deeplink only; 3 gap params discarded.
/// Path C: Phase paused; this function would not ship.
#[allow(clippy::too_many_arguments)]
pub async fn export_config_deeplink_advanced(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    client_name: String,
    custom_sni: Option<String>,
    name: Option<String>,
    upstream_protocol: Option<String>,
    skip_verification: bool,
    // CR-01: Base64-encoded DER leaf cert. Decoded once via `decode_cert_der_b64`
    // (which enforces MAX_CERT_DER_BYTES) before being handed to `tlv_encoder`.
    pin_certificate_der: Option<String>,
    dns_upstreams: Vec<String>,
) -> Result<String, String> {
    validate_client_name(&client_name)?;
    if let Some(sni) = &custom_sni {
        validate_fqdn_sni(sni)?;
    }
    if let Some(n) = &name {
        // CR-02 mitigation — block shell metachars in display name before interpolating
        // into the `-n "..."` arg of the endpoint CLI.
        validate_display_name(n)?;
    }
    validate_dns_list(&dns_upstreams)?;

    let sudo = detect_sudo(handle, app).await;

    // FIX-N: mirror the proven basic `export_config_deeplink` flow —
    // without `-a <host:port>` the upstream CLI silently emits nothing on
    // `--format deeplink`, which we previously mis-classified as a corrupted
    // deeplink. Read listen_address from vpn.toml and hostname from
    // hosts.toml (fallback: `hostname -f`) and pass them together as `-a`.
    let (listen_raw, _) = exec_command(
        handle,
        app,
        &format!(
            r#"{sudo}grep -oP 'listen_address\s*=\s*"\K[^"]+' {cfg} 2>/dev/null || echo '0.0.0.0:443'"#,
            cfg = ENDPOINT_CONFIG
        ),
    )
    .await?;
    let listen_port = export_port_from_listen(&listen_raw)?;

    // CF-02: read the server's `ipv6_available` flag from vpn.toml so we can
    // forward it into the deeplink. Spec default is `true` (TLV 0x04 omitted);
    // we only emit `has_ipv6 = false` when the server has IPv6 disabled. The grep
    // matches `ipv6_available = false` (whitespace-tolerant); anything else
    // (true, missing, malformed) leaves the default `true` — the safe assumption
    // that keeps existing servers behaving exactly as before this change.
    let (ipv6_raw, _) = exec_command(
        handle,
        app,
        &format!(
            r#"{sudo}grep -oP 'ipv6_available\s*=\s*\K(true|false)' {cfg} 2>/dev/null | head -1 || echo 'true'"#,
            cfg = ENDPOINT_CONFIG
        ),
    )
    .await
    .unwrap_or((String::from("true"), 0));
    let ipv6_available = ipv6_raw.trim() != "false";

    let (hostname_raw, _) = exec_command(
        handle,
        app,
        &format!(
            r#"{sudo}grep -oP 'hostname\s*=\s*"\K[^"]+' {dir}/hosts.toml 2>/dev/null | head -1"#,
            dir = ENDPOINT_DIR
        ),
    )
    .await?;
    // S-5: validate the server-returned hostname before it crosses into the
    // unquoted `-a {host:port}` arg of the deeplink-export command; reject →
    // fall back to the server's `hostname -f` (validated) → localhost.
    let export_host = match validated_server_host(hostname_raw.trim()) {
        Some(h) => h.to_string(),
        None => {
            let (host_raw, _) = exec_command(handle, app, "hostname -f 2>/dev/null || hostname")
                .await
                .unwrap_or_default();
            match validated_server_host(host_raw.trim()) {
                Some(fb) => fb.to_string(),
                None => "localhost".to_string(),
            }
        }
    };

    // R-08: the second `-a` comes only from a verified dual-stack listener. A probe error leaves
    // `v6` empty so the export goes on with one address (D-23a); the probe result is never logged.
    let v6 = crate::ssh::server::server_ipv6::probe_ipv6(app, handle)
        .await
        .ok()
        .and_then(|p| crate::ssh::server::server_ipv6::export_ipv6_for(&p));

    // FIX-OO-4: read the user's anti-DPI prefix from rules.toml so we can
    // pass it to the CLI via `-r <prefix>`. Without this flag the CLI emits
    // a deeplink WITHOUT TLV 0x0B — clients end up with `client_random = ""`,
    // no prefix is sent on the wire, and any rule that requires a matching
    // prefix rejects the handshake before TLS completes. The prefix exists
    // in rules.toml (Pro wrote it during server_add_user_advanced) — we
    // just need to carry it forward to every deeplink export path.
    let rules_content = read_file(handle, RULES_FILE).await?.unwrap_or_default();
    let stored_prefix = super::find_user_rule(&rules_content, &client_name)
        .ok()
        .flatten()
        .and_then(|r| r.client_random_prefix);

    // Build CLI args for fields supported by upstream CLI.
    // All interpolated values are pre-validated above (validate_*). No additional escaping
    // is performed: validators reject every shell metachar so the unquoted form is safe.
    let mut cli_args = format!(
        "-c {client_name} {}",
        export_address_args(&export_host, listen_port, v6)
    );
    if let Some(sni) = &custom_sni {
        if !sni.is_empty() {
            cli_args.push_str(&format!(" -s {sni}"));
        }
    }
    if let Some(n) = &name {
        if !n.is_empty() {
            // Quoted form preserves spaces in display names. Validator rejects ", `, $, \,
            // newlines and shell metachars, so `n` cannot escape the double-quoted context.
            cli_args.push_str(&format!(" -n \"{n}\""));
        }
    }
    // WR-01: the stored prefix is server-controlled (read from rules.toml on the
    // remote host) and interpolated UNQUOTED as `-r {prefix}`. Do NOT trust the
    // "always hex because server_rules.rs wrote it" assumption — rules.toml can be
    // edited out-of-band. Whitelist-validate (hex only) before interpolation; a
    // non-hex value simply drops the `-r` flag instead of injecting under sudo.
    if let Some(prefix) = stored_prefix.as_deref().and_then(validated_hex_prefix) {
        cli_args.push_str(&format!(" -r {prefix}"));
    }
    // SAFETY-DNS-01: `validate_dns_list` above admits only `[A-Za-z0-9._:/-]`, so no quote can
    // be inside; the single quotes are a second wall should that validator ever widen.
    for dns in &dns_upstreams {
        let t = dns.trim();
        if !t.is_empty() {
            cli_args.push_str(&format!(" -d '{t}'"));
        }
    }

    // FIX-N: drop the ad-hoc `grep -oE 'tt://...' | head -1` pipeline.
    // Basic export_config_deeplink parses lines and accepts BOTH `tt://`
    // AND `trusttunnel://` prefixes — mirror that so a CLI whose output
    // format rotates does not silently return empty strings.
    let export_cmd = format!(
        "{} {cli_args} --format deeplink 2>&1",
        endpoint_command(sudo)
    );

    let (output, code) = exec_command_quiet(handle, &export_cmd).await?;
    let mut base_deeplink = extract_exported_deeplink(&output, code)?;
    // The shared parser accepts both upstream schemes; the TLV encoder expects tt://.
    if let Some(rest) = base_deeplink.strip_prefix("trusttunnel://") {
        base_deeplink = format!("tt://{rest}");
    }

    // CR-01: decode the base64 DER cert here so the tlv_encoder sees raw bytes.
    let pin_certificate_der_bytes: Option<Vec<u8>> = match pin_certificate_der {
        Some(ref s) if !s.is_empty() => Some(super::decode_cert_der_b64(s)?),
        _ => None,
    };

    // PATH A — post-encode the gap TLVs via tlv_encoder. `ipv6_available` is
    // forwarded so CF-02 (0x04 has_ipv6=false) emits when the server has IPv6
    // disabled; CF-01 (0x00 version=1) is prepended inside append_missing_tlvs.
    super::tlv_encoder::append_missing_tlvs(
        &base_deeplink,
        ipv6_available,
        skip_verification,
        upstream_protocol.as_deref(),
        pin_certificate_der_bytes.as_deref(),
    )
}

/// Overlay saved TLV params onto the `[endpoint]` table of a client .toml.
///
/// Used by `fetch_server_config` so the downloaded config carries everything
/// the user entered on Add/Edit — otherwise the endpoint CLI's `--format toml`
/// output would only know about username / password / anti_dpi (CLI-default),
/// losing display_name / custom_sni / upstream_protocol / skip_verification /
/// pin_cert / dns_upstreams.
///
/// # Endpoint field names
/// The sidecar's `Endpoint` struct (in `trusttunnel/settings/src/lib.rs`) is
/// the consumer of this file. Field naming quirks:
/// - `name` (not `display_name`) — matches TLV 0x0C target field.
/// - `certificate` is PEM (not DER base64) — we convert on write.
/// - `upstream_protocol` values are `"http2"` / `"http3"` — our UI carries
///   `"h2"` / `"h3"` (shorthand from the deeplink encoder); we remap here.
///
/// # Conservative contract (FIX-OO revision)
/// Post-FIX-NN UAT surfaced a regression: adding `skip_verification = false`
/// explicitly to a TOML that previously omitted it changed the sidecar's
/// cert-verification behaviour on self-signed endpoints — the pre-FIX-NN
/// omission defaulted to "lenient", the explicit-`false` after FIX-NN
/// switched to "strict" and broke the handshake.
///
/// Lesson: this overlay must be **additive, not authoritative**. Only write
/// a field when the user explicitly set it to a NON-DEFAULT value; otherwise
/// leave whatever the CLI produced (or absent) as-is, matching pre-FIX-NN
/// behaviour for default-only users.
///
/// Field-by-field rules:
/// - `anti_dpi`: stays as `build_client_config` wrote it (`true`). The saved
///   flag says whether the server gives this user a mark (`client_random_prefix`);
///   how the client greets a server that does not answer has nothing to do with it.
/// - `skip_verification`: default = false / absent. Only write when user
///   opted in (true).
/// - `name`, `custom_sni`, `certificate`, `upstream_protocol`, `dns_upstreams`:
///   Write when user provided a value; otherwise do not touch.
///
/// Empty-string / `"auto"` values are treated as "not set" and skipped.
pub fn inject_advanced_into_endpoint(
    client_toml: &str,
    advanced: &UserAdvanced,
) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = client_toml
        .parse()
        .map_err(|e: toml_edit::TomlError| format!("Parse client.toml: {e}"))?;
    let endpoint = doc
        .get_mut("endpoint")
        .and_then(|v| v.as_table_mut())
        .ok_or("client.toml missing [endpoint] table")?;

    if let Some(s) = advanced.display_name.as_deref() {
        if !s.is_empty() {
            endpoint.insert("name", toml_edit::value(s));
        }
    }
    // "h2"/"h3" TLV shorthand → sidecar's "http2"/"http3" identifier.
    let proto_value = match advanced.upstream_protocol.as_deref() {
        Some("h2") => Some("http2"),
        Some("h3") => Some("http3"),
        Some(other) if !other.is_empty() && other != "auto" => Some(other),
        _ => None,
    };
    if let Some(v) = proto_value {
        endpoint.insert("upstream_protocol", toml_edit::value(v));
    }
    if !advanced.dns_upstreams.is_empty() {
        let mut arr = toml_edit::Array::new();
        for dns in &advanced.dns_upstreams {
            arr.push(dns.as_str());
        }
        endpoint.insert("dns_upstreams", toml_edit::value(arr));
    }

    // Preserve explicit manual-pin behavior. A missing manual pin leaves the
    // authenticated SSH-exported certificate in place, including its chain;
    // the public-CA export path already supplies an empty certificate.
    let authenticated_certificate = endpoint.get("certificate").cloned();
    let has_manual_pin = advanced
        .pin_cert_der_b64
        .as_deref()
        .is_some_and(|s| !s.is_empty());
    let pinned_pem = match advanced.pin_cert_der_b64.as_deref() {
        Some(s) if !s.is_empty() => Some(der_b64_to_pem(s)?),
        _ => None,
    };
    let policy = InstallCertPolicy {
        // skip_verification: only write when user opted IN (additive contract).
        skip_verification: advanced.skip_verification,
        pinned_pem,
        // custom_sni: only written when non-empty (empty ⇒ untouched).
        custom_sni: advanced
            .custom_sni
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string(),
    };
    let updated = apply_install_cert_policy(&doc.to_string(), &policy)?;
    if has_manual_pin {
        return Ok(updated);
    }
    // No manual pin means use the endpoint's authenticated export, not an
    // instruction to erase a self-signed trust anchor or its issuer chain.
    let mut updated: toml_edit::DocumentMut = updated
        .parse()
        .map_err(|_| "SSH_CERT_INVALID".to_string())?;
    if let Some(certificate) = authenticated_certificate {
        updated["endpoint"]["certificate"] = certificate;
    }
    Ok(updated.to_string())
}

/// Explicit advanced certificate settings. Automatic exports preserve the
/// authenticated endpoint output through `apply_authenticated_export_policy`.
pub(crate) struct InstallCertPolicy {
    /// An explicit opt-in writes true; otherwise remove the key (false by default).
    pub skip_verification: bool,
    /// `None` ⇒ strip `[endpoint].certificate`. `Some(pem)` ⇒ pin it when the
    /// PEM is a single BEGIN-block (self-signed leaf); strip it when the PEM is
    /// a multi-block chain (a CA chain is handled by the OS trust store —
    /// pinning an intermediate fails OpenSSL chain-walking, see
    /// `inject_advanced_into_endpoint` case 2).
    pub pinned_pem: Option<String>,
    /// Written only when non-empty; empty leaves the key untouched.
    pub custom_sni: String,
}

/// Apply the install-time cert policy to a client TOML's `[endpoint]` table.
///
/// Reuses the leaf-vs-chain discrimination already proven in
/// `inject_advanced_into_endpoint`:
///   - `Some(pem)` with exactly one `-----BEGIN CERTIFICATE-----` block ⇒
///     insert as-is (self-signed leaf, pin it). `toml_edit` renders a value
///     containing newlines as a multi-line (triple-quoted) string, so the PEM
///     lands as `certificate = """…"""` and re-parses byte-for-byte.
///   - `Some(pem)` with more than one block ⇒ strip `certificate` (a chain —
///     let the OS store verify; pinning an intermediate breaks chain-walking).
///   - `None` ⇒ strip `certificate`.
///
/// Only these three `[endpoint]` scalar fields are touched. `[listener.tun]`,
/// `killswitch_enabled`, routing, and every other field are left untouched
/// (T-16-06-01) — the C++ core owns the tunnel.
pub(crate) fn apply_install_cert_policy(
    client_toml: &str,
    policy: &InstallCertPolicy,
) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = client_toml
        .parse()
        .map_err(|e: toml_edit::TomlError| format!("Parse client.toml: {e}"))?;
    let endpoint = doc
        .get_mut("endpoint")
        .and_then(|v| v.as_table_mut())
        .ok_or("client.toml missing [endpoint] table")?;

    // Apply the explicit advanced choice. The automatic export path removes
    // server defaults before this overlay; only an intentional persisted opt-in
    // may disable verification. Absence means false in the native parser.
    if policy.skip_verification {
        endpoint.insert("skip_verification", toml_edit::value(true));
    } else {
        endpoint.remove("skip_verification");
    }

    // Certificate: identical leaf-vs-chain logic to inject_advanced_into_endpoint
    // — one BEGIN-block = self-signed leaf (pin), >1 = chain (strip).
    match policy.pinned_pem.as_deref() {
        Some(pem) if !pem.is_empty() => {
            let block_count = pem.matches("-----BEGIN CERTIFICATE-----").count();
            if block_count > 1 {
                endpoint.remove("certificate");
            } else {
                endpoint.insert("certificate", toml_edit::value(pem));
            }
        }
        _ => {
            endpoint.remove("certificate");
        }
    }

    // custom_sni: written only when non-empty.
    if !policy.custom_sni.is_empty() {
        endpoint.insert("custom_sni", toml_edit::value(policy.custom_sni.as_str()));
    }

    Ok(doc.to_string())
}

/// Apply safe defaults only to a newly exported configuration. The endpoint CLI
/// reads `main_hosts[0].cert_chain_path` and returns its PEM over authenticated SSH;
/// a public-CA certificate may be omitted by that CLI for system-store validation.
/// Existing local profiles are never read or rewritten by this pure helper.
///
/// Certificate parsing is structural only. The native core remains responsible for
/// chain, validity-date and hostname verification, including its existing CN support.
/// A stricter Rustls hostname gate here would reject legacy certificates the native
/// verifier can authenticate. No network connection or Windows root-store query is
/// performed here.
pub(crate) fn apply_authenticated_export_policy(
    client_toml: &str,
    advanced: Option<&UserAdvanced>,
) -> Result<String, String> {
    use rustls_pki_types::{pem::PemObject, CertificateDer};

    let mut doc: toml_edit::DocumentMut = client_toml
        .parse()
        .map_err(|_| "SSH_CERT_INVALID".to_string())?;
    let endpoint = doc
        .get_mut("endpoint")
        .and_then(|v| v.as_table_mut())
        .ok_or_else(|| "SSH_CERT_INVALID".to_string())?;

    let manual_certificate_policy = advanced.is_some_and(|a| {
        a.skip_verification || a.pin_cert_der_b64.as_deref().is_some_and(|p| !p.is_empty())
    });
    if !manual_certificate_policy {
        let pem = match endpoint.get("certificate") {
            Some(value) => value
                .as_str()
                .ok_or_else(|| "SSH_CERT_INVALID".to_string())?,
            None => "",
        };
        if !pem.trim().is_empty() {
            // Match the DER limit used for manual certificate pins, with enough
            // space for PEM armor. Reject malformed/oversized data before save.
            const MAX_PEM_BYTES: usize = 64 * 1024;
            if pem.len() > MAX_PEM_BYTES || pem.contains("PRIVATE KEY") {
                return Err("SSH_CERT_INVALID".to_string());
            }
            let certs = CertificateDer::pem_slice_iter(pem.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| "SSH_CERT_INVALID".to_string())?;
            if certs.is_empty()
                || certs.iter().map(|cert| cert.len()).sum::<usize>()
                    > super::cert_probe::MAX_CERT_DER_BYTES
            {
                return Err("SSH_CERT_INVALID".to_string());
            }
            let mut parsed = tokio_rustls::rustls::RootCertStore::empty();
            for cert in certs {
                parsed
                    .add(cert)
                    .map_err(|_| "SSH_CERT_INVALID".to_string())?;
            }
            // Keep the authenticated chain verbatim. In contrast to a live TLS
            // probe, its origin is authenticated by the confirmed SSH host key.
        } else {
            // The native parser distinguishes an absent certificate from a
            // nonempty invalid PEM. Normalize whitespace-only system-trust exports.
            endpoint.remove("certificate");
        }
    }
    // A server export is not an explicit user decision to skip verification.
    // Remove any such default; only a persisted advanced opt-in may restore it.
    endpoint.remove("skip_verification");
    let secure = doc.to_string();
    match advanced {
        Some(options) => inject_advanced_into_endpoint(&secure, options),
        None => Ok(secure),
    }
}

#[cfg(test)]
mod authenticated_export_tests {
    use super::*;

    // Synthetic self-signed EC certificate, CN=vpn.example.test and no SAN.
    // Only public test material is stored; the discarded private key is never used.
    const LEGACY_CN_PEM: &str = "-----BEGIN CERTIFICATE-----\n\
MIIBJDCBy6ADAgECAgEBMAoGCCqGSM49BAMCMBsxGTAXBgNVBAMMEHZwbi5leGFt\n\
cGxlLnRlc3QwIBcNMjAwMTAxMDAwMDAwWhgPMjA1MDAxMDEwMDAwMDBaMBsxGTAX\n\
BgNVBAMMEHZwbi5leGFtcGxlLnRlc3QwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNC\n\
AARVqnK6f/FdIrzbyW7OB8xq4wPd5jNziWeHZf1Pg4Y4AbUWlK223Rc5rbPCnhkr\n\
ZvFsZ7E8wCOGynB6ANK9LFXZMAoGCCqGSM49BAMCA0gAMEUCIQCRiyJXdsZaO02Q\n\
aXBAL2Dq6IC1VlR091I5CdjvGYOTXAIgC1VH4MfJ13IblIZJvyLHh3oYssalqk/w\n\
pUnnfYe6cBQ=\n\
-----END CERTIFICATE-----\n";

    fn exported(pem: &str) -> String {
        let mut doc: toml_edit::DocumentMut = "vpn_mode = \"general\"\n\
            killswitch_enabled = true\n\
            [endpoint]\n\
            hostname = \"vpn.example.test\"\n\
            username = \"fake-user\"\n\
            password = \"fake-password\"\n\
            client_random = \"aabb\"\n\
            addresses = [\"203.0.113.7:443\"]\n\
            [listener.tun]\n\
            mtu_size = 1350\n"
            .parse()
            .unwrap();
        doc["endpoint"]["certificate"] = toml_edit::value(pem);
        doc.to_string()
    }

    fn options() -> UserAdvanced {
        UserAdvanced {
            username: "fake-user".into(),
            display_name: None,
            custom_sni: None,
            upstream_protocol: None,
            skip_verification: false,
            pin_cert_der_b64: None,
            dns_upstreams: Vec::new(),
            anti_dpi: true,
        }
    }

    #[test]
    fn failed_exports_never_return_passwords_pem_or_encoded_links_in_diagnostics() {
        let fake_password = "EXPORT_FAILURE_CANARY_PASSWORD";
        for output in [
            format!("password = \"{fake_password}\""),
            format!("failed for {fake_password}:\n{LEGACY_CN_PEM}"),
            format!("tt://{fake_password}\ntrusttunnel://{fake_password}"),
        ] {
            assert_eq!(
                validate_config_export_result(&output, 1).unwrap_err(),
                "SSH_EXPORT_FAILED|1"
            );
            assert_eq!(
                extract_exported_deeplink(&output, 1).unwrap_err(),
                "SSH_EXPORT_FAILED|1"
            );
        }
        // A zero exit status must not turn arbitrary CLI output into a link.
        assert_eq!(
            extract_exported_deeplink(&format!("password = {fake_password}"), 0).unwrap_err(),
            "SSH_EXPORT_FAILED|0",
        );
        assert_eq!(
            validate_config_export_result("   ", 0).unwrap_err(),
            "SSH_EXPORT_FAILED|0"
        );
    }

    #[test]
    fn successful_export_parsing_returns_only_an_actual_connection_link() {
        let output = "warning\npassword = fake-password\n  trusttunnel://fake-encoded-link\n";
        assert_eq!(
            extract_exported_deeplink(output, 0).unwrap(),
            "trusttunnel://fake-encoded-link"
        );
        assert!(validate_config_export_result("hostname = \"vpn.example.test\"", 0).is_ok());
    }

    #[test]
    fn authenticated_export_preserves_legacy_cn_certificate_without_disabling_verification() {
        let output = apply_authenticated_export_policy(&exported(LEGACY_CN_PEM), None).unwrap();
        let doc: toml_edit::DocumentMut = output.parse().unwrap();
        assert_eq!(doc["endpoint"]["certificate"].as_str(), Some(LEGACY_CN_PEM));
        assert!(doc["endpoint"].get("skip_verification").is_none());
        assert_eq!(doc["endpoint"]["password"].as_str(), Some("fake-password"));
        assert_eq!(doc["endpoint"]["client_random"].as_str(), Some("aabb"));
        assert_eq!(doc["listener"]["tun"]["mtu_size"].as_integer(), Some(1350));
        assert_eq!(doc["killswitch_enabled"].as_bool(), Some(true));
    }

    #[test]
    fn authenticated_export_keeps_chain_when_advanced_has_no_manual_pin() {
        let chain = format!("{LEGACY_CN_PEM}{LEGACY_CN_PEM}");
        let output =
            apply_authenticated_export_policy(&exported(&chain), Some(&options())).unwrap();
        let doc: toml_edit::DocumentMut = output.parse().unwrap();
        assert_eq!(
            doc["endpoint"]["certificate"].as_str(),
            Some(chain.as_str())
        );
        assert!(doc["endpoint"].get("skip_verification").is_none());
    }

    #[test]
    fn authenticated_export_system_store_path_never_degrades_to_skipping_verification() {
        for pem in ["", "   "] {
            let output = apply_authenticated_export_policy(&exported(pem), None).unwrap();
            assert!(!output.contains("skip_verification"));
            let parsed: toml_edit::DocumentMut = output.parse().unwrap();
            assert!(parsed["endpoint"].get("certificate").is_none());
        }
        let output = apply_authenticated_export_policy(
            "[endpoint]\nhostname = \"vpn.example.test\"\nskip_verification = true\n",
            None,
        )
        .unwrap();
        assert!(!output.contains("skip_verification"));
        assert!(!output.contains("certificate"));
    }

    #[test]
    fn authenticated_export_clears_automatic_skip_but_keeps_explicit_manual_opt_in() {
        let input = exported(LEGACY_CN_PEM)
            .replace("[endpoint]\n", "[endpoint]\nskip_verification = true\n");
        assert!(!apply_authenticated_export_policy(&input, None)
            .unwrap()
            .contains("skip_verification"));
        let mut explicit = options();
        explicit.skip_verification = true;
        assert!(apply_authenticated_export_policy(&input, Some(&explicit))
            .unwrap()
            .contains("skip_verification = true"));
    }

    #[test]
    fn authenticated_export_keeps_explicit_sni_without_erasing_authenticated_certificate() {
        let mut explicit = options();
        explicit.custom_sni = Some("cover.example.test".into());
        explicit.upstream_protocol = Some("h3".into());
        let output =
            apply_authenticated_export_policy(&exported(LEGACY_CN_PEM), Some(&explicit)).unwrap();
        let doc: toml_edit::DocumentMut = output.parse().unwrap();
        assert_eq!(
            doc["endpoint"]["custom_sni"].as_str(),
            Some("cover.example.test")
        );
        assert_eq!(doc["endpoint"]["upstream_protocol"].as_str(), Some("http3"));
        assert_eq!(doc["endpoint"]["certificate"].as_str(), Some(LEGACY_CN_PEM));
        assert!(doc["endpoint"].get("skip_verification").is_none());
    }

    #[test]
    fn authenticated_export_keeps_explicit_manual_pin() {
        let mut explicit = options();
        explicit.pin_cert_der_b64 = Some("MAMBAgM=".into());
        let output =
            apply_authenticated_export_policy(&exported(LEGACY_CN_PEM), Some(&explicit)).unwrap();
        let doc: toml_edit::DocumentMut = output.parse().unwrap();
        assert_eq!(
            doc["endpoint"]["certificate"].as_str(),
            Some(der_b64_to_pem("MAMBAgM=").unwrap().as_str())
        );
        assert!(doc["endpoint"].get("skip_verification").is_none());
    }

    #[test]
    fn authenticated_export_rejects_bad_certificates_without_returning_secret_data() {
        for pem in [
            "not a certificate: fake-password",
            "-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n",
            "-----BEGIN CERTIFICATE-----\nMAMBAgM=\n-----END CERTIFICATE-----\n",
            "-----BEGIN PRIVATE KEY-----\nfake-password\n-----END PRIVATE KEY-----\n",
        ] {
            assert_eq!(
                apply_authenticated_export_policy(&exported(pem), None).unwrap_err(),
                "SSH_CERT_INVALID",
            );
        }
        let oversized = "x".repeat(64 * 1024 + 1);
        assert_eq!(
            apply_authenticated_export_policy(&exported(&oversized), None).unwrap_err(),
            "SSH_CERT_INVALID",
        );
    }

    #[test]
    fn authenticated_export_rejects_invalid_toml_and_certificate_type() {
        for input in [
            "[endpoint]\npassword = \"fake-password",
            "[endpoint]\ncertificate = false\n",
            "[listener.tun]\nmtu_size = 1350\n",
        ] {
            assert_eq!(
                apply_authenticated_export_policy(input, None).unwrap_err(),
                "SSH_CERT_INVALID"
            );
        }
    }
}

/// Rename legacy upstream field names to the ones the sidecar actually parses.
///
/// Upstream `client_config.rs` uses `client_random_prefix` when writing the
/// exported client .toml, but the shipped sidecar (`trusttunnel/src/config.cpp`
/// line 140 and the client-side README §Settings) reads `client_random`.
/// Without this rename the anti-DPI prefix never reaches the sidecar and any
/// server rule that requires a matching prefix rejects the handshake — a
/// long-standing upstream divergence we patch client-side.
///
/// `server_display_name` → `name` and `dns_servers` → `dns_upstreams` are the
/// second class of rename (upstream PR 668). Older endpoint builds may still
/// emit the legacy keys; normalize them so all four fields (name,
/// dns_upstreams, client_random, certificate) land under the parser's
/// expected identifiers.
///
/// Uses `toml_edit` rather than string replace so a substring match inside
/// a value (e.g. a display_name containing the literal word
/// "client_random_prefix") cannot corrupt the document.
pub fn normalize_legacy_field_names(client_toml: &str) -> String {
    let Ok(mut doc) = client_toml.parse::<toml_edit::DocumentMut>() else {
        // Unparseable input: leave as-is, the caller will surface the parse
        // failure downstream. Normalization is a belt-and-braces pass.
        return client_toml.to_string();
    };
    if let Some(endpoint) = doc.get_mut("endpoint").and_then(|v| v.as_table_mut()) {
        rename_key(endpoint, "client_random_prefix", "client_random");
        rename_key(endpoint, "server_display_name", "name");
        rename_key(endpoint, "dns_servers", "dns_upstreams");
    }
    doc.to_string()
}

fn rename_key(table: &mut toml_edit::Table, from: &str, to: &str) {
    if table.contains_key(to) {
        // Parser already has the canonical key — drop the legacy one so
        // duplicates don't shadow each other.
        table.remove(from);
        return;
    }
    if let Some(item) = table.remove(from) {
        table.insert(to, item);
    }
}

/// Convert a Base64-encoded DER certificate bundle into PEM armor.
///
/// The input may be a single cert OR a concatenation of leaf + intermediates
/// (which is what `fetch_endpoint_cert` returns post-FIX-OO-6). We delegate
/// to `trusttunnel_deeplink::cert::der_to_pem` — it walks ASN.1 SEQUENCE
/// boundaries in the decoded bytes and emits a separate
/// `-----BEGIN CERTIFICATE-----` block per cert. The sidecar's
/// `PEM_read_bio_X509` loop then loads each block into `X509_STORE`,
/// so OpenSSL has every link of the chain (leaf + intermediate) as trust
/// anchors and verification succeeds.
///
/// FIX-OO-8 (prior bug): earlier revision re-base64'd the whole decoded
/// buffer as a single PEM block. `PEM_read_bio_X509` stopped after the
/// first ASN.1 SEQUENCE (the leaf) and silently dropped the intermediate,
/// leaving the store with just the leaf — which then failed verification
/// with `unable to get local issuer certificate` the moment the sidecar
/// tried to walk the chain.
pub(crate) fn der_b64_to_pem(der_b64: &str) -> Result<String, String> {
    // Round-trip through decode_cert_der_b64 so we reject bad/oversized
    // payloads before shipping them into the client config.
    let bytes = super::decode_cert_der_b64(der_b64)?;
    trusttunnel_settings::trusttunnel_deeplink::cert::der_to_pem(&bytes)
        .map_err(|e| format!("der → pem: {e}"))
}

// ── REQ-15.2: Phase 15 typed mutation commands ─────────────────────────────
//
// Each mutation:
//   1. Validate input via char-whitelist (sanitize.rs) — S-02 layer 1
//   2. Read current vpn.toml via SSH (single channel)
//   3. Edit via toml_edit::DocumentMut (preserves comments + order) — S-02 layer 2
//   4. Write via UUID-randomized heredoc tee — S-04
//   5. Restart of the endpoint (`ssh::restart`)
//   6. Return Ok or detailed error code

pub(crate) async fn write_vpn_toml_via_heredoc(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    new_content: &str,
    field_label: &str,
) -> Result<(), String> {
    write_vpn_toml_file(app, handle, new_content, field_label).await?;
    let sudo = detect_sudo(handle, app).await;
    // LS-03: a restart that could not even be queued (sudo needs a password, a broken unit)
    // leaves the old process running with the old file, so it is an error, not a silent Ok.
    if restart_endpoint(app, handle, sudo).await {
        Ok(())
    } else {
        Err(ERR_VPN_TOML_RESTART_FAILED.to_string())
    }
}

/// Shell text that replaces `<dir>/<filename>` with `content` atomically (LS-P3).
///
/// Why a temp file and `mv`: a `tee` straight into the live file truncates it first, so a channel
/// that dies mid-write leaves a cut config the endpoint refuses at its next start. `mktemp` creates
/// the temp file inside the same root-owned directory (so the `mv` is a rename on one file system
/// and no other local user can pre-create the name); the owner and mode of the old file are copied
/// over before the rename. Any failed step removes the temp file and exits non-zero.
///
/// Why one trailing newline is dropped: the heredoc ends every body line with a newline, so the
/// body `content` plus the line break before the delimiter wrote one extra blank line per save.
/// The delimiter must be an `<NAME>_EOF_<uuid>` value, so the content cannot close it early.
pub(crate) fn build_atomic_file_write(
    sudo: &str,
    dir: &str,
    filename: &str,
    delim: &str,
    content: &str,
) -> String {
    let body = content.strip_suffix('\n').unwrap_or(content);
    format!(
        "TT_TMP=$({sudo}mktemp {dir}/.{filename}.XXXXXX) || exit 1\n\
         {sudo}tee \"$TT_TMP\" > /dev/null << '{delim}' || {{ {sudo}rm -f \"$TT_TMP\"; exit 1; }}\n\
         {body}\n\
         {delim}\n\
         {sudo}chown --reference={dir}/{filename} \"$TT_TMP\" 2>/dev/null || true\n\
         {sudo}chmod --reference={dir}/{filename} \"$TT_TMP\" 2>/dev/null || {sudo}chmod 600 \"$TT_TMP\"\n\
         {sudo}mv -f \"$TT_TMP\" {dir}/{filename} || {{ {sudo}rm -f \"$TT_TMP\"; exit 1; }}"
    )
}

/// Write `vpn.toml` without restarting the endpoint. The caller restarts and checks the restart.
pub(crate) async fn write_vpn_toml_file(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    new_content: &str,
    field_label: &str,
) -> Result<(), String> {
    let sudo = detect_sudo(handle, app).await;
    let delim = format!("VPN_TOML_EOF_{}", uuid::Uuid::new_v4().simple());
    let cmd = build_atomic_file_write(sudo, ENDPOINT_DIR, "vpn.toml", &delim, new_content);
    let (_, code) = exec_command(handle, app, &cmd).await?;
    if code != 0 {
        return Err(format!("VPN_TOML_WRITE_FAILED|{field_label}|code={code}"));
    }
    Ok(())
}

// ── Unfinished site change (R2-CAM-WR-06, D-19) ─────────────────────────────
//
// A site change keeps a copy of vpn.toml until it is verified. While that copy exists without
// the done marker, the change is unfinished and the guard (or a retry) restores the copy over
// whatever vpn.toml holds then. A writer outside the change would be wiped out by that restore,
// so the writers below ask first and refuse with CAMOUFLAGE_BUSY. The site change itself writes
// vpn.toml through its own guarded root step, never through these entry points, so the refusal
// cannot block the change it protects. `write_vpn_toml_file` stays free of the check for the
// same reason: it is the shared low-level helper and the journal cleanup (which skips instead
// of failing the level switch) goes through it.

/// Read-only root probe: `SITE_CHANGE_PENDING` when the saved copy exists and the done marker
/// does not (a change in progress, or one whose restore was not confirmed), otherwise
/// `SITE_CHANGE_NONE`. It only asks, so it changes nothing and prints no file text.
///
/// A switch to IPv6 that was cut off holds a copy of vpn.toml as well, and its guard puts it back
/// within two minutes: as long as that guard runs, a write would be lost in the same way.
pub(crate) fn build_site_change_pending_probe(sudo: &str) -> String {
    use super::server_ipv6::{IPV6_GUARD_UNIT, IPV6_VPN_BACKUP};
    let copy = CAMOUFLAGE_VPN_BACKUP;
    let done = CAMOUFLAGE_CHANGE_DONE;
    format!(
        "if {sudo}test -f {copy} && ! {sudo}test -f {done}; then echo SITE_CHANGE_PENDING; \
elif {sudo}test -f {IPV6_VPN_BACKUP} && {{ {sudo}systemctl is-active --quiet {IPV6_GUARD_UNIT}.timer || {sudo}systemctl is-active --quiet {IPV6_GUARD_UNIT}.service; }}; then echo SITE_CHANGE_PENDING; \
else echo SITE_CHANGE_NONE; fi"
    )
}

/// `Some(true)` for a whole-line `SITE_CHANGE_PENDING`, `Some(false)` for `SITE_CHANGE_NONE`;
/// neither, or both, is no answer.
pub(crate) fn parse_site_change_pending(out: &str) -> Option<bool> {
    let has = |token: &str| out.lines().any(|line| line.trim() == token);
    match (has("SITE_CHANGE_PENDING"), has("SITE_CHANGE_NONE")) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    }
}

/// Is a site change unfinished on the server? A quiet exec (the probe prints no text of the
/// file); an exec error is returned as it is.
pub(crate) async fn site_change_pending(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> Result<Option<bool>, String> {
    let (out, _) = exec_command_quiet(handle, &build_site_change_pending_probe(sudo)).await?;
    Ok(parse_site_change_pending(&out))
}

/// Refuse a vpn.toml writer while a site change is unfinished. Fail closed: an unreadable
/// answer refuses too, because writing blind is how a stale copy ends up over a newer edit.
pub(crate) async fn refuse_while_site_change_pending(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> Result<(), String> {
    match site_change_pending(handle, sudo).await? {
        Some(false) => Ok(()),
        _ => Err("CAMOUFLAGE_BUSY".to_string()),
    }
}

/// Queue an endpoint restart and say whether systemd took the job. The restart comes a second later
/// (`ssh::restart`); the caller confirms the new process itself.
pub(crate) async fn restart_endpoint(
    _app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> bool {
    matches!(restart::restart_endpoint(handle, sudo).await, Ok(true))
}

// The six per-field vpn.toml setters (update_listen_address / update_log_level /
// update_allow_private / update_auth_status / update_ping_path /
// update_speedtest_path) were REMOVED — the Configuration tab now persists vpn.toml
// exclusively via the generic save_config_file path, so they had zero frontend
// invoke() callers. Their shared helpers stay because they have other live callers:
// update_listen_address_in_toml (above) is still exercised by unit tests,
// write_vpn_toml_via_heredoc backs write_vpn_toml_raw, and the validators
// (validate_listen_address / validate_auth_status_code / validate_url_path) are still
// used by deploy.rs.

// ── REQ-15.3: Raw write fallback for Advanced editor ───────────────────────
//
// Frontend can supply a fully edited vpn.toml string (e.g. from "Show raw TOML"
// modal). Backend re-parses for validation (corrupt TOML rejected) then writes
// + restarts. Used ONLY for edge cases not covered by typed mutations above.
pub async fn write_vpn_toml_raw(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    content: String,
) -> Result<(), String> {
    if content.is_empty() {
        return Err("vpn.toml content cannot be empty".into());
    }
    if content.len() > 65536 {
        return Err("vpn.toml content too large (max 64 KiB)".into());
    }
    // Validate TOML syntax before writing — refuse to commit corrupt config
    let _: toml_edit::DocumentMut = content
        .parse()
        .map_err(|e: toml_edit::TomlError| format!("Invalid TOML: {e}"))?;
    // R2-CAM-WR-06: refused while a site change is unfinished (its restore would undo this write).
    let sudo = detect_sudo(handle, app).await;
    refuse_while_site_change_pending(handle, sudo).await?;
    write_vpn_toml_via_heredoc(app, handle, &content, "raw_write").await
}

// ── REQ-15.0 + REQ-15.7 + REQ-15.8: Generic per-file save (Phase 15.1) ─────
//
// Schema-driven editor (Phase 15.1) batches edits across vpn.toml / hosts.toml /
// rules.toml через единый IPC. file_name accepts "vpn" / "hosts" / "rules" only —
// credentials.toml rejected at this layer to enforce D-2.1 (read-only preview,
// edited via Users tab).
//
// Defence stack (S-02 + S-04):
//   - file_name whitelist {"vpn", "hosts", "rules"} blocks path traversal /
//     credentials write (D-2.1 + T-15.1-04 + T-15.1-08).
//   - Per-file content validator (sanitize.rs) — size cap + toml_edit parse +
//     defence-in-depth checks (e.g. cidr fields в rules.toml).
//   - UUID-randomized heredoc delimiter `{prefix}_EOF_{uuid}` — user content
//     cannot collide с delimiter (T-15.1-01).
//
// V13 invariant: backend re-validates даже если frontend pre-validated. Tauri IPC
// is the trust boundary; frontend is untrusted at this layer.
//
// NOTE: This function does NOT trigger systemctl restart automatically. The
// Configuration tab orchestrates batch save + single restart via the existing
// `server_restart_service` command (D-4.1 unified batch flow).

// Discriminator tuple for save_config_file: (filename on disk, heredoc prefix,
// validator fn). Extracted to a named alias to satisfy `clippy::type_complexity`
// (Phase 19 post-ship regression — single-site signature, fields stable per D-2.1).
type ConfigFileSpec = (&'static str, &'static str, fn(&str) -> Result<(), String>);

pub async fn save_config_file(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    file_name: String,
    raw_content: String,
) -> Result<(), String> {
    // Step 1: validate file_name whitelist (V13 trust boundary).
    // Tuple maps file_name → (filename on disk, heredoc prefix, validator).
    let (filename, prefix, validator): ConfigFileSpec = match file_name.as_str() {
        "vpn" => (
            "vpn.toml",
            "VPN_TOML",
            crate::ssh::sanitize::validate_vpn_toml_content,
        ),
        "hosts" => (
            "hosts.toml",
            "HOSTS_TOML",
            crate::ssh::sanitize::validate_hosts_toml_content,
        ),
        "rules" => (
            "rules.toml",
            "RULES_TOML",
            crate::ssh::sanitize::validate_rules_toml_content,
        ),
        "credentials" => {
            return Err("credentials.toml is read-only — edit via Users tab (D-2.1)".into());
        }
        other => {
            return Err(format!(
                "Invalid file_name '{other}' (allowed: vpn, hosts, rules)"
            ));
        }
    };

    // Step 2: per-file content validator (S-02 Layer 1 size cap + Layer 2 toml_edit parse).
    validator(&raw_content)?;

    // Step 3: heredoc write via UUID delim (S-04 invariant) — same pattern as
    // write_vpn_toml_via_heredoc helper above, generalized for arbitrary file.
    let sudo = detect_sudo(handle, app).await;
    // R2-CAM-WR-06: only vpn.toml is restored by a site change, so only its writes are refused.
    if filename == "vpn.toml" {
        refuse_while_site_change_pending(handle, sudo).await?;
    }
    let delim = format!("{prefix}_EOF_{}", uuid::Uuid::new_v4().simple());
    let cmd = build_atomic_file_write(sudo, ENDPOINT_DIR, filename, &delim, &raw_content);
    let (_, code) = exec_command(handle, app, &cmd).await?;
    if code != 0 {
        return Err(format!("CONFIG_FILE_WRITE_FAILED|{filename}|code={code}"));
    }

    // Step 4: NO automatic restart here — frontend orchestrates batch + restart
    // via server_restart_service after all pending file writes succeed (D-4.1).
    Ok(())
}

// ── REQ-15.0 + REQ-15.1: Single-channel bundle reader (Pitfall 4 mitigation) ─────
//
// Mount of the Configuration tab would naively fire 3-5 parallel SSH commands
// (vpn.toml read, hosts.toml read, service status). With CHANNEL_OPEN_GATE=5
// and other tabs already in flight (Overview, Users), this risks
// `SSH_CHANNEL_FAILED|ConnectFailed`. Bundle reads everything in ONE channel
// via && shell pipeline.
//
// Phase 15.1 extension: bundle now covers 4 TOML files (vpn / hosts / credentials
// / rules) + service status — all through ONE SSH channel. Configuration tab
// fires только ОДИН SSH command вместо 4 — устраняет channel stampede (Pitfall 4).
pub async fn get_config_bundle(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
) -> Result<ConfigBundle, String> {
    let sudo = detect_sudo(handle, app).await;
    let dir = ENDPOINT_DIR;
    let cmd = format!(
        "echo '---VPN_TOML---' && {sudo}cat {dir}/vpn.toml && \
         echo '---HOSTS_TOML---' && {sudo}cat {dir}/hosts.toml 2>/dev/null && \
         echo '---CREDENTIALS_TOML---' && {sudo}cat {dir}/credentials.toml 2>/dev/null && \
         echo '---RULES_TOML---' && {sudo}cat {dir}/rules.toml 2>/dev/null && \
         echo '---SERVICE---' && systemctl is-active trusttunnel"
    );
    let (output, _) = ended(exec_command_quiet(handle, &cmd).await?)?;
    let (vpn_toml, hosts_toml, credentials_toml, rules_toml, service_status) =
        parse_config_bundle_output(&output);
    let typed = parse_vpn_config_known(&vpn_toml);
    let allowed_sni = parse_allowed_sni_from_hosts_toml(&hosts_toml);
    Ok(ConfigBundle {
        vpn_toml,
        hosts_toml,
        credentials_toml,
        rules_toml,
        typed,
        allowed_sni,
        service_status,
    })
}

#[cfg(test)]
mod tests {
    use super::UserAdvanced;
    use super::*;

    fn sample_toml() -> String {
        // Minimal client toml with [endpoint] block produced by build_client_config.
        "# header\n\nloglevel = \"info\"\n\n[endpoint]\nhost = \"1.2.3.4\"\nport = 443\nusername = \"alice\"\npassword = \"secret\"\nanti_dpi = true\n\n[listener.tun]\nmtu_size = 1280\n".to_string()
    }

    // ── LS-P3: a config file is replaced atomically and keeps its exact text ─────

    /// The heredoc body of an atomic-write command: the lines between the `<< '<delim>'` line and
    /// the delimiter line, joined as the shell writes them (each line plus a newline).
    fn heredoc_body(cmd: &str, delim: &str) -> String {
        let opener = format!("<< '{delim}'");
        let mut lines = cmd.lines();
        lines
            .by_ref()
            .find(|line| line.contains(&opener))
            .expect("heredoc opener");
        let mut body = String::new();
        for line in lines {
            if line == delim {
                return body;
            }
            body.push_str(line);
            body.push('\n');
        }
        panic!("heredoc never closed");
    }

    #[test]
    fn a_config_write_goes_through_a_temp_file_and_an_atomic_move() {
        let cmd = build_atomic_file_write(
            "sudo ",
            "/opt/trusttunnel",
            "vpn.toml",
            "VPN_TOML_EOF_0123abcd",
            "loglevel = \"debug\"\n",
        );
        assert!(
            cmd.contains("mktemp /opt/trusttunnel/.vpn.toml.XXXXXX"),
            "{cmd}"
        );
        assert!(cmd.contains("tee \"$TT_TMP\""), "{cmd}");
        assert!(
            cmd.contains("sudo mv -f \"$TT_TMP\" /opt/trusttunnel/vpn.toml"),
            "{cmd}"
        );
        assert!(
            !cmd.contains("tee /opt/trusttunnel/vpn.toml"),
            "the live file is never truncated in place: {cmd}"
        );
    }

    #[test]
    fn a_config_write_adds_no_blank_line_at_the_end() {
        for content in ["a = 1\n", "a = 1\n\n", "a = 1", "# only\n[x]\nb = 2\n"] {
            let cmd = build_atomic_file_write("", "/d", "f.toml", "F_EOF_1", content);
            let written = heredoc_body(&cmd, "F_EOF_1");
            let expected = if content.ends_with('\n') {
                content.to_string()
            } else {
                format!("{content}\n")
            };
            assert_eq!(written, expected, "{content:?}");
        }
    }

    #[test]
    fn a_config_write_replaces_the_file_with_exactly_its_text_when_a_shell_is_available() {
        use std::process::Command;
        if Command::new("sh").arg("-c").arg("true").output().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("tt-atomic-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("vpn.toml");
        std::fs::write(&target, "old = 1\n").unwrap();
        let posix_dir = dir.to_string_lossy().replace('\\', "/");
        for _ in 0..3 {
            let cmd = build_atomic_file_write(
                "",
                &posix_dir,
                "vpn.toml",
                "VPN_TOML_EOF_5a5a",
                "loglevel = \"debug\"\n",
            );
            let out = Command::new("sh").arg("-c").arg(&cmd).output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "loglevel = \"debug\"\n",
            "three writes keep the text exact, with no blank line added"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name != "vpn.toml")
            .collect();
        assert!(leftovers.is_empty(), "no temp file stays: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn both_config_writers_use_the_atomic_write() {
        let source = include_str!("server_config.rs").replace("\r\n", "\n");
        for name in [
            "pub(crate) async fn write_vpn_toml_file(",
            "pub async fn save_config_file(",
        ] {
            let body = source
                .split(name)
                .nth(1)
                .and_then(|rest| rest.split("\n}\n").next())
                .expect("writer body")
                .split_whitespace()
                .collect::<String>();
            assert!(body.contains("build_atomic_file_write("), "{name}");
            assert!(!body.contains("tee{"), "{name} writes in place");
        }
    }

    // ── S-5: server-returned hostname validation ───────────────────────────
    #[test]
    fn validated_server_host_accepts_clean_host() {
        assert_eq!(
            validated_server_host("vpn.example.com"),
            Some("vpn.example.com")
        );
        assert_eq!(validated_server_host("203.0.113.7"), Some("203.0.113.7"));
        assert_eq!(
            validated_server_host("  vpn.example.com  "),
            Some("vpn.example.com")
        );
        assert_eq!(
            validated_server_host("[2001:db8::1]"),
            Some("[2001:db8::1]")
        );
    }

    #[test]
    fn validated_server_host_rejects_injection_and_placeholders() {
        // A compromised server cannot smuggle shell metachars into the `-a` arg.
        assert_eq!(validated_server_host("host; rm -rf /"), None);
        assert_eq!(validated_server_host("$(whoami)"), None);
        assert_eq!(validated_server_host("a`id`b"), None);
        assert_eq!(validated_server_host("host with space"), None);
        // Empty and the local placeholder fall through to the caller's fallback.
        assert_eq!(validated_server_host(""), None);
        assert_eq!(validated_server_host("   "), None);
        assert_eq!(validated_server_host("trusttunnel.local"), None);
    }

    // ── WR-01: server-read anti-DPI prefix validation ──────────────────────
    #[test]
    fn validated_hex_prefix_accepts_hex() {
        assert_eq!(validated_hex_prefix("aabbcc"), Some("aabbcc"));
        assert_eq!(validated_hex_prefix("0011ff"), Some("0011ff"));
        assert_eq!(validated_hex_prefix("ABCDEF0123"), Some("ABCDEF0123"));
        // 64-char boundary (max length) is accepted.
        let max = "a".repeat(64);
        assert_eq!(validated_hex_prefix(&max), Some(max.as_str()));
    }

    #[test]
    fn validated_hex_prefix_rejects_injection_and_malformed() {
        // The injection payload from the finding: a non-hex prefix must NOT
        // produce a `-r` flag (returns None → caller omits the flag).
        assert_eq!(validated_hex_prefix("aa; reboot"), None);
        assert_eq!(validated_hex_prefix("$(whoami)"), None);
        assert_eq!(validated_hex_prefix("aa bb"), None);
        // 'g' is not a hex digit.
        assert_eq!(validated_hex_prefix("aagg"), None);
        // Empty and over-length are rejected.
        assert_eq!(validated_hex_prefix(""), None);
        assert_eq!(validated_hex_prefix(&"a".repeat(65)), None);
    }

    fn sample_advanced() -> UserAdvanced {
        UserAdvanced {
            username: "alice".into(),
            display_name: Some("Home".into()),
            custom_sni: Some("cdn.example.com".into()),
            upstream_protocol: Some("h2".into()),
            skip_verification: true,
            // FIX-OO-8: minimum valid ASN.1 SEQUENCE so `der_to_pem` from
            // `trusttunnel_deeplink::cert` can walk the structure. Matches the
            // same synthetic shape used by the upstream crate's own tests
            // (`vec![0x30, 0x03, 0x01, 0x02, 0x03]`). Base64-STANDARD encoded
            // with padding because `decode_cert_der_b64` requires `=`-padding.
            pin_cert_der_b64: Some("MAMBAgM=".into()),
            dns_upstreams: vec!["8.8.8.8".into(), "1.1.1.1".into()],
            anti_dpi: false,
        }
    }

    fn default_advanced() -> UserAdvanced {
        // User who opened Add modal, didn't touch any field, hit Submit.
        // This is the common case — overlay must be a no-op for these users.
        UserAdvanced {
            username: "alice".into(),
            display_name: None,
            custom_sni: None,
            upstream_protocol: None, // UI "auto" → None
            skip_verification: false,
            pin_cert_der_b64: None,
            dns_upstreams: vec![],
            anti_dpi: false, // default_deeplink in UserModal
        }
    }

    #[test]
    fn inject_writes_all_user_customized_fields() {
        let out = inject_advanced_into_endpoint(&sample_toml(), &sample_advanced()).unwrap();
        // `name` (not `display_name`) — sidecar field.
        assert!(out.contains("name = \"Home\""));
        assert!(out.contains("custom_sni = \"cdn.example.com\""));
        // h2 → http2 remapping for sidecar.
        assert!(out.contains("upstream_protocol = \"http2\""));
        assert!(out.contains("skip_verification = true"));
        // Certificate is wrapped as PEM, not DER base64.
        assert!(out.contains("-----BEGIN CERTIFICATE-----"));
        assert!(out.contains("-----END CERTIFICATE-----"));
        assert!(out.contains("\"8.8.8.8\""));
        assert!(out.contains("\"1.1.1.1\""));
        // Listener table preserved.
        assert!(out.contains("[listener.tun]"));
    }

    #[test]
    fn inject_remaps_h3_to_http3() {
        let mut adv = sample_advanced();
        adv.upstream_protocol = Some("h3".into());
        let out = inject_advanced_into_endpoint(&sample_toml(), &adv).unwrap();
        assert!(out.contains("upstream_protocol = \"http3\""));
    }

    #[test]
    fn inject_is_noop_for_default_user() {
        // FIX-OO regression test: a user with no advanced customization
        // must get the exact same TOML as pre-FIX-NN flow — in particular,
        // no `skip_verification = false` (which switches sidecar from
        // lenient to strict mode on self-signed endpoints).
        let before = sample_toml();
        let after = inject_advanced_into_endpoint(&before, &default_advanced()).unwrap();
        // No new booleans added (anti_dpi stays where build_client_config put it).
        assert!(!after.contains("skip_verification"));
        // No optional strings added.
        assert!(!after.contains("\nname = "));
        assert!(!after.contains("custom_sni"));
        assert!(!after.contains("upstream_protocol"));
        assert!(!after.contains("certificate"));
        assert!(!after.contains("dns_upstreams"));
        // anti_dpi line is untouched from input (build_client_config wrote true).
        assert!(after.contains("anti_dpi = true"));
    }

    /// The saved flag is about the mark of the user on the server; the client keeps its second try.
    #[test]
    fn a_user_without_a_mark_keeps_the_second_try_of_the_client() {
        let mut adv = default_advanced();
        for marked in [true, false] {
            adv.anti_dpi = marked;
            let out = inject_advanced_into_endpoint(&sample_toml(), &adv).unwrap();
            assert!(out.contains("anti_dpi = true"), "{marked}");
        }
    }

    #[test]
    fn inject_writes_skip_verification_only_when_user_opted_in() {
        let mut adv = default_advanced();
        adv.skip_verification = true;
        let out = inject_advanced_into_endpoint(&sample_toml(), &adv).unwrap();
        assert!(out.contains("skip_verification = true"));
    }

    #[test]
    fn inject_preserves_existing_endpoint_fields() {
        let out = inject_advanced_into_endpoint(&sample_toml(), &sample_advanced()).unwrap();
        assert!(out.contains("host = \"1.2.3.4\""));
        assert!(out.contains("username = \"alice\""));
        assert!(out.contains("password = \"secret\""));
    }

    #[test]
    fn inject_errors_when_endpoint_missing() {
        let broken = "[other]\nfoo = 1\n";
        assert!(inject_advanced_into_endpoint(broken, &sample_advanced()).is_err());
    }

    #[test]
    fn inject_errors_on_bad_cert_b64() {
        let mut adv = sample_advanced();
        adv.pin_cert_der_b64 = Some("!!!not-base64!!!".into());
        assert!(inject_advanced_into_endpoint(&sample_toml(), &adv).is_err());
    }

    #[test]
    fn normalize_renames_client_random_prefix_to_client_random() {
        let input = "[endpoint]\nhostname = \"h\"\nclient_random_prefix = \"aabbccdd\"\n";
        let out = normalize_legacy_field_names(input);
        assert!(out.contains("client_random = \"aabbccdd\""));
        assert!(!out.contains("client_random_prefix"));
    }

    #[test]
    fn normalize_renames_server_display_name_and_dns_servers() {
        let input = "[endpoint]\nhostname = \"h\"\nserver_display_name = \"Home\"\ndns_servers = [\"1.1.1.1\"]\n";
        let out = normalize_legacy_field_names(input);
        assert!(out.contains("name = \"Home\""));
        assert!(out.contains("dns_upstreams ="));
        assert!(!out.contains("server_display_name"));
        assert!(!out.contains("dns_servers"));
    }

    #[test]
    fn normalize_keeps_canonical_wins_over_legacy() {
        // If both the new name and the legacy name appear (unusual but
        // possible during a migration window) keep the canonical and drop
        // the legacy one — the sidecar only reads the canonical.
        let input =
            "[endpoint]\nclient_random = \"canonical\"\nclient_random_prefix = \"legacy\"\n";
        let out = normalize_legacy_field_names(input);
        assert!(out.contains("client_random = \"canonical\""));
        assert!(!out.contains("client_random_prefix"));
        assert!(!out.contains("\"legacy\""));
    }

    #[test]
    fn normalize_is_noop_when_no_legacy_keys() {
        let input = "[endpoint]\nhostname = \"h\"\nclient_random = \"aabb\"\nname = \"Home\"\n";
        let out = normalize_legacy_field_names(input);
        assert!(out.contains("client_random = \"aabb\""));
        assert!(out.contains("name = \"Home\""));
    }

    #[test]
    fn normalize_handles_unparseable_input() {
        // Malformed TOML shouldn't panic; return unchanged so the caller
        // surfaces the parse error downstream.
        let input = "not = [valid toml";
        assert_eq!(normalize_legacy_field_names(input), input);
    }

    #[test]
    fn inject_preserves_cli_certificate_when_user_did_not_pin() {
        // Opening advanced settings without supplying a manual pin must not
        // erase the certificate obtained through the confirmed SSH connection.
        let with_cli_cert = "[endpoint]\nhostname = \"h\"\ncertificate = \"\"\"-----BEGIN CERTIFICATE-----\\nabc\\n-----END CERTIFICATE-----\\n\"\"\"\nanti_dpi = true\n";
        let out = inject_advanced_into_endpoint(with_cli_cert, &default_advanced()).unwrap();
        assert!(
            out.contains("certificate"),
            "authenticated certificate was erased: {out}"
        );
    }

    #[test]
    fn der_b64_to_pem_single_cert() {
        // Minimal ASN.1 SEQUENCE: tag 0x30, length 3, body 0x01 0x02 0x03.
        let der_b64 = "MAMBAgM=";
        let pem = der_b64_to_pem(der_b64).unwrap();
        assert!(pem.starts_with("-----BEGIN CERTIFICATE-----\n"));
        assert!(pem.trim_end().ends_with("-----END CERTIFICATE-----"));
        assert_eq!(pem.matches("-----BEGIN CERTIFICATE-----").count(), 1);
    }

    // ── gap 5b: apply_install_cert_policy shared helper ───────────────────
    //
    // These cover the install-time cert policy in isolation from the async
    // probe. A single-block leaf PEM is produced via the same der_b64_to_pem
    // the fetch path uses ("MAMBAgM=" ⇒ one BEGIN block); a two-block chain
    // via the FIX-OO-8 fixture ("MAMBAgMwBAQFBgc=" ⇒ two blocks).

    fn leaf_pem() -> String {
        // Single-block self-signed leaf PEM (same fixture as der_b64_to_pem_single_cert).
        der_b64_to_pem("MAMBAgM=").unwrap()
    }

    fn chain_pem() -> String {
        // Two-block chain PEM (leaf + intermediate) — must be STRIPPED, not pinned.
        der_b64_to_pem("MAMBAgMwBAQFBgc=").unwrap()
    }

    #[test]
    fn policy_writes_skip_verification_only_when_true() {
        let on = apply_install_cert_policy(
            &sample_toml(),
            &InstallCertPolicy {
                skip_verification: true,
                pinned_pem: None,
                custom_sni: String::new(),
            },
        )
        .unwrap();
        assert!(on.contains("skip_verification = true"));

        let off = apply_install_cert_policy(
            &sample_toml(),
            &InstallCertPolicy {
                skip_verification: false,
                pinned_pem: None,
                custom_sni: String::new(),
            },
        )
        .unwrap();
        // FIX-OO additive contract: skip_verification=false ⇒ key ABSENT, never explicit false.
        assert!(
            !off.contains("skip_verification"),
            "false must not emit the key; got: {off}"
        );
    }

    #[test]
    fn policy_pins_single_block_leaf() {
        let out = apply_install_cert_policy(
            &sample_toml(),
            &InstallCertPolicy {
                skip_verification: true,
                pinned_pem: Some(leaf_pem()),
                custom_sni: String::new(),
            },
        )
        .unwrap();
        // Exactly one BEGIN block, present as a triple-quoted multi-line TOML string.
        assert_eq!(out.matches("-----BEGIN CERTIFICATE-----").count(), 1);
        assert!(
            out.contains("certificate = \"\"\""),
            "leaf must be a triple-quoted string; got: {out}"
        );
        // Re-parse: valid TOML and the PEM round-trips byte-for-byte.
        let doc: toml_edit::DocumentMut = out.parse().expect("output must re-parse as valid TOML");
        let cert = doc["endpoint"]["certificate"]
            .as_str()
            .expect("certificate is a string");
        assert_eq!(
            cert,
            leaf_pem(),
            "PEM must survive the TOML round-trip byte-for-byte"
        );
    }

    #[test]
    fn policy_strips_multi_block_chain() {
        let out = apply_install_cert_policy(
            &sample_toml(),
            &InstallCertPolicy {
                skip_verification: false,
                pinned_pem: Some(chain_pem()),
                custom_sni: String::new(),
            },
        )
        .unwrap();
        // Chain ⇒ stripped (let the OS store verify), matching inject case 2.
        assert!(
            !out.contains("certificate"),
            "chain must be stripped; got: {out}"
        );
    }

    #[test]
    fn policy_strips_certificate_when_pem_none() {
        // sample_toml has no certificate, but a config that DID carry one must
        // get it removed when policy.pinned_pem is None.
        let with_cert = "[endpoint]\nhostname = \"h\"\ncertificate = \"\"\"-----BEGIN CERTIFICATE-----\\nabc\\n-----END CERTIFICATE-----\\n\"\"\"\nanti_dpi = true\n";
        let out = apply_install_cert_policy(
            with_cert,
            &InstallCertPolicy {
                skip_verification: false,
                pinned_pem: None,
                custom_sni: String::new(),
            },
        )
        .unwrap();
        assert!(
            !out.contains("certificate"),
            "None must strip certificate; got: {out}"
        );
    }

    #[test]
    fn policy_writes_custom_sni_only_when_non_empty() {
        let with_sni = apply_install_cert_policy(
            &sample_toml(),
            &InstallCertPolicy {
                skip_verification: false,
                pinned_pem: None,
                custom_sni: "trusttunnel.local".to_string(),
            },
        )
        .unwrap();
        assert!(with_sni.contains("custom_sni = \"trusttunnel.local\""));

        let no_sni = apply_install_cert_policy(
            &sample_toml(),
            &InstallCertPolicy {
                skip_verification: false,
                pinned_pem: None,
                custom_sni: String::new(),
            },
        )
        .unwrap();
        assert!(
            !no_sni.contains("custom_sni"),
            "empty custom_sni must not write the key; got: {no_sni}"
        );
    }

    #[test]
    fn policy_leaves_listener_tun_untouched() {
        let out = apply_install_cert_policy(
            &sample_toml(),
            &InstallCertPolicy {
                skip_verification: true,
                pinned_pem: Some(leaf_pem()),
                custom_sni: "trusttunnel.local".to_string(),
            },
        )
        .unwrap();
        // The C++ core owns the tunnel — [listener.tun] scalars are never touched.
        assert!(out.contains("[listener.tun]"));
        assert!(out.contains("mtu_size = 1280"));
    }

    #[test]
    fn policy_errors_when_endpoint_missing() {
        let broken = "[other]\nfoo = 1\n";
        assert!(apply_install_cert_policy(
            broken,
            &InstallCertPolicy {
                skip_verification: true,
                pinned_pem: None,
                custom_sni: String::new()
            },
        )
        .is_err());
    }

    #[test]
    fn policy_matches_owner_confirmed_self_hosted_shape() {
        // STRUCTURAL fixture for the confirmed-working self-hosted config
        // (build q4m8xt): the generated config PLUS exactly three [endpoint] fields —
        //   custom_sni = "trusttunnel.local"  (= hostname, no real domain)
        //   skip_verification = true
        //   certificate = """<single-block self-signed leaf PEM>"""
        //
        // We assert the SHAPE, not a byte-exact owner PEM (transcription/staleness
        // risk). A real q4m8xt leaf began
        //   MIIBjjCCATOgAwIBAgIU...
        // — kept here as an ILLUSTRATIVE reference only, never the asserted value.
        let out = apply_install_cert_policy(
            &sample_toml(),
            &InstallCertPolicy {
                skip_verification: true,
                pinned_pem: Some(leaf_pem()),
                custom_sni: "trusttunnel.local".to_string(),
            },
        )
        .unwrap();

        // (a) skip_verification == true
        assert!(out.contains("skip_verification = true"));
        // (b) custom_sni == "trusttunnel.local"
        assert!(out.contains("custom_sni = \"trusttunnel.local\""));
        // (c) certificate present as a SINGLE triple-quoted PEM block, re-parsing
        //     as valid TOML with the PEM preserved.
        assert!(out.contains("certificate = \"\"\""));
        assert_eq!(out.matches("-----BEGIN CERTIFICATE-----").count(), 1);
        let doc: toml_edit::DocumentMut = out.parse().expect("owner-shape output must re-parse");
        assert_eq!(doc["endpoint"]["certificate"].as_str().unwrap(), leaf_pem());
        assert_eq!(doc["endpoint"]["skip_verification"].as_bool(), Some(true));
        assert_eq!(
            doc["endpoint"]["custom_sni"].as_str(),
            Some("trusttunnel.local")
        );
        // (d) [listener.tun] + its scalars unchanged.
        assert!(out.contains("[listener.tun]"));
        assert!(out.contains("mtu_size = 1280"));
    }

    // ── M-01: allowed_sni parser tests ──────────────────────────────────

    #[test]
    fn allowed_sni_parses_single_host_with_whitelist() {
        let content = r#"
[[main_hosts]]
hostname = "main.example.com"
cert_chain_path = "certs/cert.pem"
private_key_path = "certs/key.pem"
allowed_sni = ["cdn.example.com", "www.google.com"]
"#;
        let parsed = parse_allowed_sni_from_hosts_toml(content);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].hostname, "main.example.com");
        assert_eq!(
            parsed[0].allowed_sni,
            vec!["cdn.example.com", "www.google.com"]
        );
    }

    #[test]
    fn allowed_sni_defaults_to_empty_when_omitted() {
        // Pristine deploy.rs output has hostname + cert paths, no allowed_sni.
        let content = r#"
[[main_hosts]]
hostname = "main.example.com"
cert_chain_path = "certs/cert.pem"
private_key_path = "certs/key.pem"
"#;
        let parsed = parse_allowed_sni_from_hosts_toml(content);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].hostname, "main.example.com");
        assert!(parsed[0].allowed_sni.is_empty());
    }

    #[test]
    fn allowed_sni_parses_multiple_hosts() {
        let content = r#"
[[main_hosts]]
hostname = "vpn1.example.com"
cert_chain_path = "certs/cert.pem"
private_key_path = "certs/key.pem"
allowed_sni = ["cdn1.example.com"]

[[main_hosts]]
hostname = "vpn2.example.com"
cert_chain_path = "certs/cert.pem"
private_key_path = "certs/key.pem"
"#;
        let parsed = parse_allowed_sni_from_hosts_toml(content);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].hostname, "vpn1.example.com");
        assert_eq!(parsed[0].allowed_sni, vec!["cdn1.example.com"]);
        assert_eq!(parsed[1].hostname, "vpn2.example.com");
        assert!(parsed[1].allowed_sni.is_empty());
    }

    #[test]
    fn allowed_sni_ignores_ping_and_speedtest_hosts() {
        // Only [[main_hosts]] feeds the Custom SNI whitelist — ping_hosts
        // / speedtest_hosts / reverse_proxy_hosts are for different flows
        // and the CLI doesn't consult them for the `custom_sni` check.
        let content = r#"
[[main_hosts]]
hostname = "main.example.com"

[[ping_hosts]]
hostname = "ping.example.com"
allowed_sni = ["should.be.ignored"]

[[speedtest_hosts]]
hostname = "speed.example.com"
"#;
        let parsed = parse_allowed_sni_from_hosts_toml(content);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].hostname, "main.example.com");
    }

    #[test]
    fn allowed_sni_returns_empty_on_malformed_input() {
        // Soft-fail: empty file, blank string, garbage — UI falls back to
        // "no suggestions" rather than blocking the modal with a parse error.
        assert!(parse_allowed_sni_from_hosts_toml("").is_empty());
        assert!(parse_allowed_sni_from_hosts_toml("not = [valid toml").is_empty());
    }

    #[test]
    fn allowed_sni_skips_entries_without_hostname() {
        // Defensive: an empty hostname would be useless in an autocomplete
        // list. toml's `#[serde(default)]` fills in "", we filter those out.
        let content = r#"
[[main_hosts]]
allowed_sni = ["orphan.example.com"]

[[main_hosts]]
hostname = "valid.example.com"
"#;
        let parsed = parse_allowed_sni_from_hosts_toml(content);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].hostname, "valid.example.com");
    }

    #[test]
    fn der_b64_to_pem_splits_concatenated_chain() {
        // FIX-OO-8 regression guard: input bytes are TWO ASN.1 SEQUENCEs
        // concatenated (leaf + intermediate). Output MUST emit two separate
        // PEM blocks so the sidecar's `PEM_read_bio_X509` loop loads both
        // into X509_STORE. Earlier revision re-base64'd the whole buffer
        // into a single block and lost the intermediate, breaking cert
        // pinning with `unable to get local issuer certificate`.
        //
        // Concat of 5-byte [0x30, 0x03, 0x01, 0x02, 0x03] + 6-byte
        // [0x30, 0x04, 0x04, 0x05, 0x06, 0x07]. Base64-STANDARD (padding
        // required by decode_cert_der_b64) → "MAMBAgMwBAQFBgc=".
        let der_b64 = "MAMBAgMwBAQFBgc=";
        let pem = der_b64_to_pem(der_b64).unwrap();
        assert_eq!(pem.matches("-----BEGIN CERTIFICATE-----").count(), 2);
        assert_eq!(pem.matches("-----END CERTIFICATE-----").count(), 2);
    }

    // ── REQ-15.1 / REQ-15.2: VpnConfigKnown + ConfigBundle + helpers ──

    #[test]
    fn vpn_config_known_default_listen_is_0_0_0_0_443() {
        let cfg = VpnConfigKnown::default();
        assert_eq!(cfg.listen_address, "0.0.0.0:443");
        assert_eq!(cfg.auth_failure_status_code, 407);
        assert!(cfg.ipv6_available);
    }

    #[test]
    fn vpn_config_known_parses_minimal_config() {
        let raw = r#"
listen_address = "0.0.0.0:8443"
ipv6_available = false
"#;
        let cfg = parse_vpn_config_known(raw);
        assert_eq!(cfg.listen_address, "0.0.0.0:8443");
        assert!(!cfg.ipv6_available);
        // Defaults remain for unspecified fields
        assert_eq!(cfg.auth_failure_status_code, 407);
    }

    #[test]
    fn vpn_config_known_preserves_extras() {
        let raw = r#"
listen_address = "0.0.0.0:443"

[forward_protocol]
foo = "bar"
"#;
        let cfg = parse_vpn_config_known(raw);
        assert!(cfg.extra.contains_key("forward_protocol"));
    }

    #[test]
    fn parse_config_bundle_extracts_three_sections() {
        // Plan 15-01 carry-forward — verify 3-section subset still works after
        // Phase 15.1 5-marker extension (forward-compatibility for legacy fixtures).
        let raw = "---VPN_TOML---\nlisten_address = \"0.0.0.0:443\"\n---HOSTS_TOML---\n[[main_hosts]]\nhostname = \"a.example.com\"\n---SERVICE---\nactive";
        let (vpn, hosts, _creds, _rules, service) = parse_config_bundle_output(raw);
        assert!(vpn.contains("listen_address"));
        assert!(hosts.contains("main_hosts"));
        assert_eq!(service, "active");
    }

    #[test]
    fn parse_config_bundle_output_handles_5_markers() {
        // REQ-15.1 extended (Phase 15.1): bundle reader covers vpn / hosts /
        // credentials / rules + service status — all через единую &&-цепочку.
        let input = "\
---VPN_TOML---
listen_address = \"0.0.0.0:443\"
---HOSTS_TOML---
[[main_hosts]]
hostname = \"a.com\"
---CREDENTIALS_TOML---
[[client]]
username = \"u\"
password = \"p\"
---RULES_TOML---
[[rule]]
cidr = \"10.0.0.0/8\"
action = \"allow\"
---SERVICE---
active
";
        let (vpn, hosts, creds, rules, svc) = parse_config_bundle_output(input);
        assert!(vpn.contains("listen_address"));
        assert!(hosts.contains("main_hosts"));
        assert!(creds.contains("username"));
        assert!(rules.contains("cidr"));
        assert!(svc.contains("active"));
    }

    #[test]
    fn parse_config_bundle_output_missing_markers_returns_empty() {
        // Forward-compatibility: missing markers (e.g. server без credentials.toml
        // or rules.toml) → empty string, NOT error. Lets bundle reader survive
        // partial-config servers.
        let input = "---VPN_TOML---\nlisten_address = \"0.0.0.0:443\"\n---SERVICE---\nactive\n";
        let (vpn, hosts, creds, rules, svc) = parse_config_bundle_output(input);
        assert!(vpn.contains("listen_address"));
        assert!(hosts.is_empty());
        assert!(creds.is_empty());
        assert!(rules.is_empty());
        assert!(svc.contains("active"));
    }

    #[test]
    fn toml_edit_roundtrip_preserves_listen_address_change() {
        let raw = "# my server\nlisten_address = \"0.0.0.0:443\"\nipv6_available = true\n";
        let updated = update_listen_address_in_toml(raw, "0.0.0.0:8443").unwrap();
        assert!(updated.contains("listen_address = \"0.0.0.0:8443\""));
        assert!(updated.contains("# my server"), "comment must be preserved");
        assert!(
            updated.contains("ipv6_available"),
            "other fields must remain"
        );
    }

    #[test]
    fn validators_called_before_shell_interpolation_listen_address() {
        let raw = "listen_address = \"0.0.0.0:443\"\n";
        let result = update_listen_address_in_toml(raw, "0.0.0.0:443; rm -rf /");
        assert!(
            result.is_err(),
            "shell metachars must reject before parser runs"
        );
    }

    // ── Phase 25 (WR-01): the echo carried by SSH_CLIENT_NAME_INVALID|{name} ────────────
    //
    // The detail slot exists so the snackbar can name the refused value, but the value is
    // by definition one that failed the whitelist. These pin the two properties the
    // `CODE|detail` wire format depends on: the separator can never appear in the echo,
    // and the echo can never be unbounded.

    #[test]
    fn echo_safe_client_name_keeps_the_validator_whitelist_verbatim() {
        // A name that only LOOKS invalid to the caller (e.g. it was too long, or the
        // rejection came from a different rule) must round-trip unchanged — the echo is a
        // diagnostic, not a second validator.
        assert_eq!(echo_safe_client_name("client-01"), "client-01");
        assert_eq!(echo_safe_client_name("my_device.2"), "my_device.2");
        assert_eq!(
            echo_safe_client_name("user@example.com"),
            "user@example.com"
        );
    }

    #[test]
    fn echo_safe_client_name_neutralizes_the_code_separator() {
        // The `|` is the ONLY character whose survival would corrupt the payload shape:
        // translateSshError splits on it, so an echoed `|` would fabricate a third field.
        // `_` is inside the validator's whitelist, so only the separator itself changes —
        // the echo is not a sanitizer with its own opinion, it is the SAME whitelist.
        assert_eq!(
            echo_safe_client_name("evil|SSH_AUTH_FAILED"),
            "evil?SSH_AUTH_FAILED"
        );
        // Newlines / spaces / shell metacharacters get the same treatment — one whitelist,
        // no per-character special cases to keep in sync.
        assert_eq!(echo_safe_client_name("a b\nc;d"), "a?b?c?d");
        assert!(!echo_safe_client_name("пользователь|x").contains('|'));
    }

    #[test]
    fn echo_safe_client_name_is_bounded_at_the_validators_own_limit() {
        // 64 == validate_client_name's upper bound, so nothing VALID is ever truncated…
        let exactly_64 = "a".repeat(64);
        assert_eq!(echo_safe_client_name(&exactly_64), exactly_64);
        assert!(!echo_safe_client_name(&exactly_64).ends_with('…'));

        // …but a megabyte of text cannot become a megabyte of snackbar.
        let huge = "a".repeat(10_000);
        let echoed = echo_safe_client_name(&huge);
        assert_eq!(
            echoed.chars().count(),
            65,
            "64 kept chars + the truncation marker"
        );
        assert!(echoed.ends_with('…'), "the cut is visible to the reader");
    }

    // ── E-01 / E-08 (38-11): where the exported client config is saved ──────────────────────────

    const EXPORT_TOML: &str = "[endpoint]\nhostname = \"h.example\"\nusername = \"u\"\npassword = \"pw\"\n\n[listener.tun]\nmtu_size = 1280\n";

    /// The address the wizard signs in to.
    const SSH_HOST: &str = "203.0.113.1";

    /// A login no other test uses, and removal of everything a save under it can leave behind.
    struct ExportLogin {
        login: String,
    }

    impl ExportLogin {
        fn new() -> Self {
            Self {
                login: format!("e01x{}", uuid::Uuid::new_v4().simple()),
            }
        }

        fn file_name(&self) -> String {
            crate::ssh::deploy::client_config_filename(&self.login, None)
        }
    }

    impl Drop for ExportLogin {
        fn drop(&mut self) {
            let name = self.file_name();
            for dir in [
                user_data_dir(),
                crate::protected_dir::staging_dir().unwrap_or_default(),
            ] {
                let path = dir.join(&name);
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_file(path.with_extension("toml.pending"));
                let _ = crate::profile_store::forget_password(&path);
            }
        }
    }

    #[test]
    fn the_wizard_re_export_leaves_the_password_only_in_the_store_e01() {
        let fx = ExportLogin::new();
        let path = save_exported_client_config(false, &fx.login, None, EXPORT_TOML, SSH_HOST)
            .expect("the re-export is written");
        assert_eq!(path.parent(), Some(user_data_dir().as_path()));
        crate::profile_store::assert_stripped_and_stored(&path, "pw");
    }

    #[test]
    fn a_second_server_with_the_same_login_leaves_the_first_profile_and_password() {
        let fx = ExportLogin::new();
        let export = |text: &str, ssh_host: &str| {
            save_exported_client_config(false, &fx.login, None, text, ssh_host).expect("written")
        };
        let first = export(EXPORT_TOML, SSH_HOST);
        let other = EXPORT_TOML
            .replace("h.example", "two.example")
            .replace("password = \"pw\"", "password = \"pw-two\"");
        assert_ne!(other, EXPORT_TOML);
        let before = std::fs::read_to_string(&first).unwrap();
        let second = export(&other, "203.0.113.2");
        let again = export(EXPORT_TOML, SSH_HOST);
        let kept = std::fs::read_to_string(&first).unwrap();
        crate::profile_store::assert_stripped_and_stored(&first, "pw");
        crate::profile_store::assert_stripped_and_stored(&second, "pw-two");
        std::fs::remove_file(&second).ok();
        std::fs::remove_file(second.with_extension("toml.pending")).ok();
        crate::profile_store::forget_password(&second).ok();

        assert_ne!(first, second);
        assert_eq!(kept, before, "the first profile is untouched");
        assert_eq!(again, first, "the next export meets its own file");
    }

    #[test]
    fn a_download_is_staged_in_the_protected_folder_and_keeps_its_password_e08() {
        let fx = ExportLogin::new();
        let path = save_exported_client_config(true, &fx.login, None, EXPORT_TOML, SSH_HOST)
            .expect("the download is staged");
        let staging = crate::protected_dir::staging_dir().expect("the staging folder");
        assert_eq!(path.parent(), Some(staging.as_path()));
        assert_ne!(path.parent(), Some(std::env::temp_dir().as_path()));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("password = \"pw\""),
            "the user's download keeps its password: {text}"
        );
        assert_eq!(
            crate::secret_store::get(
                crate::secret_store::SecretKind::VpnPassword,
                &crate::profile_store::vpn_secret_key(&path)
            ),
            crate::secret_store::Lookup::Missing,
            "a staged export is not a profile and owns no stored secret"
        );
    }

    #[test]
    fn an_unsafe_staging_folder_fails_with_its_code_and_writes_nothing_e08() {
        let fx = ExportLogin::new();
        crate::protected_dir::force_failure_for_test(Some("test_class"));
        let result = save_exported_client_config(true, &fx.login, None, EXPORT_TOML, SSH_HOST);
        crate::protected_dir::force_failure_for_test(None);
        let error = result.expect_err("an unsafe staging folder must fail");
        assert!(error.starts_with("SSH_STAGING_UNSAFE|"), "{error}");
        assert!(!std::env::temp_dir().join(fx.file_name()).exists());
        assert!(!user_data_dir().join(fx.file_name()).exists());
    }

    // ── E-18 / P1: the server's port reaches no command as raw text ─────

    #[test]
    fn the_export_port_comes_from_a_plain_number_or_the_default() {
        assert_eq!(export_port_from_listen("[::]:8443\n"), Ok(8443));
        assert_eq!(export_port_from_listen("0.0.0.0:443"), Ok(443));
        // No listen_address line at all: today's default.
        assert_eq!(export_port_from_listen(""), Ok(443));
        assert_eq!(export_port_from_listen("  \n"), Ok(443));
    }

    #[test]
    fn a_server_port_with_shell_text_stops_the_export_with_its_own_code() {
        for bad in [
            "0.0.0.0:443; id",
            "0.0.0.0:443 && reboot",
            "0.0.0.0:$(id)",
            "0.0.0.0:0",
            "0.0.0.0:65536",
            "[::1]",
        ] {
            assert_eq!(
                export_port_from_listen(bad),
                Err("SSH_EXPORT_PORT_INVALID".to_string()),
                "must refuse {bad:?}"
            );
        }
    }

    /// R-08 / D-24: one builder for the `-a` arguments. IPv4 (or name) first, IPv6 second with
    /// brackets, both on the same validated port; no IPv6 means exactly one `-a`.
    #[test]
    fn export_address_args_orders_brackets_and_ports() {
        let v6: std::net::Ipv6Addr = "2001:db8::10".parse().unwrap();
        assert_eq!(
            export_address_args("203.0.113.10", 443, None),
            "-a 203.0.113.10:443"
        );
        assert_eq!(
            export_address_args("203.0.113.10", 443, Some(v6)),
            "-a 203.0.113.10:443 -a [2001:db8::10]:443"
        );
        assert_eq!(
            export_address_args("vpn.example.com", 8443, Some(v6)),
            "-a vpn.example.com:8443 -a [2001:db8::10]:8443"
        );
        // A long form is re-formatted from the parsed address, never passed through as text.
        let long: std::net::Ipv6Addr = "2001:0db8:0000:0000:0000:0000:0000:0010".parse().unwrap();
        assert_eq!(
            export_address_args("203.0.113.10", 443, Some(long)),
            "-a 203.0.113.10:443 -a [2001:db8::10]:443"
        );
        let out = export_address_args("203.0.113.10", 8443, Some(v6));
        let v4_at = out.find("203.0.113.10:8443").unwrap();
        let v6_at = out.find("[2001:db8::10]:8443").unwrap();
        assert!(v4_at < v6_at, "IPv4 entry first: {out}");
    }

    /// All three export builders read the port through `validate_export_port` and none keeps the old
    /// raw `split(':')` text, so no builder can format the server's text into a command.
    #[test]
    fn every_export_builder_takes_the_port_through_the_validator() {
        let source = include_str!("server_config.rs").replace("\r\n", "\n");
        let production = source
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("the production half");
        assert_eq!(
            production
                .matches("export_port_from_listen(&listen_raw)")
                .count(),
            3
        );
        assert!(
            !production.contains("listen_addr.split(':')"),
            "the raw split of the server's listen address is gone"
        );
        assert!(!production.contains("let listen_port = listen_addr"));
    }

    /// R-08: the three panel exports take their `-a` arguments from one builder, the IPv6 entry
    /// comes only from `export_ipv6_for`, and a probe error never fails the export.
    #[test]
    fn every_export_site_builds_addresses_through_one_builder() {
        let source = include_str!("server_config.rs").replace("\r\n", "\n");
        let production = source
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("the production half");
        assert_eq!(
            production.matches("export_address_args(").count()
                - production.matches("fn export_address_args(").count(),
            3,
            "three call sites"
        );
        assert_eq!(production.matches("export_ipv6_for(").count(), 3);
        // Built from pieces so this test's own text is not what a grep for the stale name finds.
        let stale = format!("{{export_{}}}", "address");
        assert!(
            !production.contains(&stale),
            "no hand-built one-address interpolation"
        );
        for header in [
            "pub async fn fetch_server_config(",
            "pub async fn export_config_deeplink(",
            "pub async fn export_config_deeplink_advanced(",
        ] {
            let body = production_fn_flat(header);
            let probe = position(&body, "probe_ipv6(");
            assert!(
                probe < position(&body, "export_address_args("),
                "{header} probes before it builds the arguments"
            );
            let tail = &body[probe..];
            let close = tail.find(')').expect("the probe call closes");
            assert!(
                tail[close + 1..].starts_with(".await.ok()"),
                "{header}: a probe error must not fail the export"
            );
        }
    }

    /// The save step names no OS temp folder, and the progress line names the file only (D-29).
    #[test]
    fn the_save_step_never_uses_the_os_temp_folder_and_logs_only_the_file_name() {
        let source = include_str!("server_config.rs").replace("\r\n", "\n");
        let production = source
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("the production half");
        assert!(
            !production.contains("std::env::temp_dir()"),
            "the export staging must not touch the OS temp folder"
        );
        let line = production
            .lines()
            .find(|l| l.contains("Config saved:"))
            .expect("the progress line");
        assert!(line.contains("{saved_name}"), "{line}");
        assert!(!line.contains("config_path_str"), "{line}");
    }

    // ── R2-CAM-WR-06: no vpn.toml writer runs under an unfinished site change ──

    use crate::ssh::server::script_harness::ScriptHarness;
    use crate::ssh::server::server_camouflage::{CAMOUFLAGE_CHANGE_DONE, CAMOUFLAGE_VPN_BACKUP};

    const GUARD_TIMER: &str = "tt-camouflage-guard.timer";

    #[test]
    fn parse_site_change_pending_reads_whole_line_tokens_only() {
        assert_eq!(
            parse_site_change_pending("SITE_CHANGE_PENDING\n"),
            Some(true)
        );
        assert_eq!(
            parse_site_change_pending("  SITE_CHANGE_PENDING  \r\n"),
            Some(true)
        );
        assert_eq!(parse_site_change_pending("SITE_CHANGE_NONE\n"), Some(false));
        // Nothing, both tokens, or a token inside a longer line is not an answer.
        assert_eq!(parse_site_change_pending(""), None);
        assert_eq!(
            parse_site_change_pending("SITE_CHANGE_PENDING\nSITE_CHANGE_NONE\n"),
            None
        );
        assert_eq!(parse_site_change_pending("x SITE_CHANGE_NONE\n"), None);
        assert_eq!(parse_site_change_pending("garbage\n"), None);
    }

    #[test]
    fn harness_site_change_probe_reports_a_copy_without_the_done_marker_as_pending() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(CAMOUFLAGE_VPN_BACKUP, "original\n");
        let run = h.run(&build_site_change_pending_probe(""));
        assert_eq!(run.status, 0, "{run:?}");
        assert!(run.printed("SITE_CHANGE_PENDING"), "{run:?}");
        assert_eq!(parse_site_change_pending(&run.stdout), Some(true));
    }

    #[test]
    fn harness_site_change_probe_reports_pending_with_the_guard_timer_running() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(CAMOUFLAGE_VPN_BACKUP, "original\n");
        h.set_unit(GUARD_TIMER, true, false);
        let run = h.run(&build_site_change_pending_probe(""));
        assert_eq!(
            parse_site_change_pending(&run.stdout),
            Some(true),
            "{run:?}"
        );
    }

    #[test]
    fn harness_site_change_probe_treats_a_copy_with_the_done_marker_as_finished() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        h.write(CAMOUFLAGE_VPN_BACKUP, "stale original\n");
        h.write(CAMOUFLAGE_CHANGE_DONE, "");
        let run = h.run(&build_site_change_pending_probe(""));
        assert!(run.printed("SITE_CHANGE_NONE"), "{run:?}");
        assert_eq!(parse_site_change_pending(&run.stdout), Some(false));
    }

    #[test]
    fn harness_site_change_probe_waits_for_the_guard_of_a_cut_off_ipv6_switch() {
        use super::super::server_ipv6::IPV6_VPN_BACKUP;
        for (unit, pending) in [
            (Some("tt-ipv6-guard.timer"), true),
            (Some("tt-ipv6-guard.service"), true),
            // The guard went with a reboot: the copy is a leftover that nothing puts back.
            (None, false),
        ] {
            let Some(h) = ScriptHarness::new() else {
                return;
            };
            h.write(IPV6_VPN_BACKUP, "original\n");
            if let Some(unit) = unit {
                h.set_unit(unit, true, false);
            }
            let run = h.run(&build_site_change_pending_probe(""));
            assert_eq!(
                parse_site_change_pending(&run.stdout),
                Some(pending),
                "{unit:?}: {run:?}"
            );
        }
    }

    #[test]
    fn harness_site_change_probe_reports_none_on_a_server_without_a_copy() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let run = h.run(&build_site_change_pending_probe(""));
        assert!(run.printed("SITE_CHANGE_NONE"), "{run:?}");
        assert_eq!(parse_site_change_pending(&run.stdout), Some(false));
    }

    /// Whitespace-free body of one production function of this file.
    fn production_fn_flat(header: &str) -> String {
        let source = include_str!("server_config.rs").replace("\r\n", "\n");
        source
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .expect("the production half")
            .split(header)
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .unwrap_or_else(|| panic!("{header} missing"))
            .split_whitespace()
            .collect()
    }

    fn position(body: &str, needle: &str) -> usize {
        body.find(needle)
            .unwrap_or_else(|| panic!("{needle} missing: {body}"))
    }

    #[test]
    fn save_config_file_refuses_only_the_vpn_file_after_the_validator_and_before_the_write() {
        let body = production_fn_flat("pub async fn save_config_file(");
        assert!(
            body.contains(
                "iffilename==\"vpn.toml\"{refuse_while_site_change_pending(handle,sudo).await?;}"
            ),
            "{body}"
        );
        assert_eq!(body.matches("refuse_while_site_change_pending(").count(), 1);
        assert!(
            position(&body, "validator(&raw_content)?")
                < position(&body, "refuse_while_site_change_pending(")
        );
        assert!(
            position(&body, "refuse_while_site_change_pending(")
                < position(&body, "build_atomic_file_write(")
        );
    }

    #[test]
    fn the_raw_write_and_the_feature_toggle_refuse_before_they_write() {
        let raw = production_fn_flat("pub async fn write_vpn_toml_raw(");
        assert!(
            position(&raw, "refuse_while_site_change_pending(")
                < position(&raw, "write_vpn_toml_via_heredoc(")
        );
        assert!(
            position(&raw, "detect_sudo(") < position(&raw, "refuse_while_site_change_pending(")
        );
        let feature = production_fn_flat("pub async fn update_config_feature(");
        assert!(
            position(&feature, "refuse_while_site_change_pending(")
                < position(&feature, "exec_command(handle,app,&cmd)")
        );
        assert!(
            position(&feature, "detect_sudo(")
                < position(&feature, "refuse_while_site_change_pending(")
        );
    }

    #[test]
    fn the_shared_vpn_toml_file_helper_stays_free_of_the_refusal() {
        // The site change writes vpn.toml through this helper's sibling (its own guarded root
        // step), and the journal cleanup skips instead of failing; a refusal here would block
        // the change it protects.
        let body = production_fn_flat("pub(crate) async fn write_vpn_toml_file(");
        assert!(!body.contains("site_change_pending("), "{body}");
        let heredoc = production_fn_flat("pub(crate) async fn write_vpn_toml_via_heredoc(");
        assert!(!heredoc.contains("site_change_pending("), "{heredoc}");
    }

    #[test]
    fn an_unreadable_or_pending_probe_refuses_with_the_camouflage_busy_code() {
        let body = production_fn_flat("pub(crate) async fn refuse_while_site_change_pending(");
        assert!(body.contains("Some(false)=>Ok(())"), "{body}");
        assert!(body.contains("\"CAMOUFLAGE_BUSY\""), "{body}");
        assert!(
            body.contains("site_change_pending(handle,sudo).await?"),
            "{body}"
        );
    }
}
