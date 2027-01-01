// SSH command functions intentionally take many flat parameters because
// they mirror the frontend `invoke()` argument shape (host, port, user,
// password, key_path, key_data + per-command extras). Bundling them into
// a struct would force the React layer to construct it on every call site
// without functional benefit, so we silence `too_many_arguments` for the
// whole module.
#![allow(clippy::too_many_arguments)]

use crate::ssh;

// ─── Macro to eliminate SshParams boilerplate (direct connect) ─────

/// Generates a `#[tauri::command]` that constructs `SshParams` from the
/// standard (host, port, user, password, key_path) arguments and delegates
/// to an `ssh::` function.  Used for long-running / one-shot commands
/// (deploy, install, upgrade, uninstall) that should NOT reuse pooled connections.
macro_rules! ssh_command {
    ($name:ident, $method:path $(, $extra_param:ident : $extra_type:ty)*) => {
        #[tauri::command]
        pub async fn $name(
            app: tauri::AppHandle,
            host: String,
            port: u16,
            user: String,
            password: String,
            key_path: Option<String>,
            key_data: Option<String>,
            // D-06: the wizard's explicit single auth choice. Threading it
            // through the macro is the load-bearing fix — without it the frontend can
            // never deliver auth_method to SshParams. `#[serde(default)]` on the struct
            // field keeps callers that omit it (non-wizard) working with None ⇒ legacy.
            auth_method: Option<String>,
            $($extra_param: $extra_type,)*
        ) -> Result<impl serde::Serialize, String> {
            let params = ssh::SshParams { host, port, ssh_user: user, ssh_password: password, key_path, key_data, auth_method };
            $method(&app, params $(, $extra_param)*).await
        }
    };
}

// ─── Macro for pooled SSH commands ────────────────────────────────

/// Like `ssh_command!` but uses the SshPool to reuse persistent connections.
/// Acquires a connection from the pool (creating one if needed) and passes
/// `&Handle` to the server function. Does NOT disconnect after — pool manages lifecycle.
macro_rules! ssh_pool_command {
    ($name:ident, $method:path $(, $extra_param:ident : $extra_type:ty)*) => {
        #[tauri::command]
        pub async fn $name(
            app: tauri::AppHandle,
            pool: tauri::State<'_, crate::ssh::SshPool>,
            host: String,
            port: u16,
            user: String,
            password: String,
            key_path: Option<String>,
            key_data: Option<String>,
            // D-06: explicit single auth choice threaded through the pooled
            // macro too, so wizard-facing pooled commands deliver it to SshParams.
            auth_method: Option<String>,
            $($extra_param: $extra_type,)*
        ) -> Result<serde_json::Value, String> {
            let params = ssh::SshParams { host, port, ssh_user: user, ssh_password: password, key_path, key_data, auth_method };
            let handle = pool.acquire(&params, Some(app.clone())).await?;
            let result = $method(&app, &*handle $(, $extra_param)*).await?;
            serde_json::to_value(&result).map_err(|e| format!("Serialize error: {e}"))
        }
    };
}

/// Like `ssh_pool_command!`, for a command that only reads: one that was cut by a change of the VPN
/// is done once more.
macro_rules! ssh_pool_read {
    ($name:ident, $method:path) => {
        #[tauri::command]
        pub async fn $name(
            app: tauri::AppHandle,
            pool: tauri::State<'_, crate::ssh::SshPool>,
            host: String,
            port: u16,
            user: String,
            password: String,
            key_path: Option<String>,
            key_data: Option<String>,
            auth_method: Option<String>,
        ) -> Result<serde_json::Value, String> {
            let params = ssh::SshParams {
                host,
                port,
                ssh_user: user,
                ssh_password: password,
                key_path,
                key_data,
                auth_method,
            };
            let result = ssh::vpn_change::read_again(|| async {
                let handle = pool.acquire(&params, Some(app.clone())).await?;
                $method(&app, &*handle).await
            })
            .await?;
            serde_json::to_value(&result).map_err(|e| format!("Serialize error: {e}"))
        }
    };
}

/// Like `ssh_pool_command!`, over a connection of its own: for what installs or removes packages or
/// waits for a certificate. The pooled connection is given up after 40 seconds without an answer,
/// and closed when the user leaves the panel; either would stop the work on the server halfway.
macro_rules! ssh_own_command {
    ($name:ident, $method:path) => {
        #[tauri::command]
        pub async fn $name(
            app: tauri::AppHandle,
            host: String,
            port: u16,
            user: String,
            password: String,
            key_path: Option<String>,
            key_data: Option<String>,
            auth_method: Option<String>,
        ) -> Result<serde_json::Value, String> {
            let params = ssh::SshParams {
                host,
                port,
                ssh_user: user,
                ssh_password: password,
                key_path,
                key_data,
                auth_method,
            };
            let handle = params.connect_with_app(app.clone()).await?;
            let result = $method(&app, &handle).await;
            ssh::pool::close(&handle).await;
            serde_json::to_value(result?).map_err(|e| format!("Serialize error: {e}"))
        }
    };
}

// ─── Direct-connect commands (long-running / one-shot) ────────────

// overwrite_config (round-3 LOW C, finding C): the ONLY frontend overwrite
// surface. The 05-03 "apply my settings" recovery action calls
// invoke("deploy_server", { ..., overwriteConfig: true }); deploy_configure stays
// internal (never a Tauri command). Default false on a normal deploy.
// #22 (06-uat): deploy_server / fetch_server_config take a per-run `op_id` so the
// streamed deploy events can be stamped with the run that produced them and the frontend
// can drop a stale event from a cancelled run (see ssh/mod.rs CURRENT_DEPLOY_OP_ID).
ssh_command!(deploy_server, ssh::deploy_server, settings: ssh::EndpointSettings, overwrite_config: bool, op_id: u64);

/// Cancel the in-flight deploy (06-uat cancel→reinstall race). Bumps the active deploy
/// generation so every `exec_command_cancellable` in the running deploy_server aborts
/// (~250 ms) and the run unwinds — freeing the backend single-flight guard so the next
/// install is clean. The frontend then awaits `uninstall_server` for the server-side
/// kill + rollback. No SSH params: a pure local signal.
#[tauri::command]
pub fn cancel_deploy() {
    crate::ssh::CURRENT_DEPLOY_OP_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

ssh_command!(diagnose_server, ssh::diagnose_server);
ssh_command!(check_server_installation, ssh::check_server_installation);
// Phase 18 (UN-1, plan 18-05): the uninstall is a MANUAL command (not the `ssh_command!`
// macro) so the per-component `selection` payload is an explicit, documented part of the
// command surface the frontend dialog (plan 18-06) wires to. It KEEPS the DIRECT one-shot
// connect model — the connect happens inside `ssh::uninstall_server`, NOT via the pool
// (destructive op → never reuse a pooled connection).
//
// `selection` stays `Option` so pre-18-05 callers (the wizard cancel-rollback + the
// DangerZone «удалить протокол» button) that invoke WITHOUT a selection keep working — an
// omitted payload defaults to restore-to-pre-install (D-03) inside `uninstall_server`.
// `auth_method` is threaded exactly like the macro so the wizard's single explicit auth
// choice (D-06) still reaches `SshParams`; hardcoding None here would silently drop it and
// fall back to the legacy try-key-then-password sequence.
//
// D-INV-3: NO new free-text SSH field is introduced — `selection` is five booleans and
// host/port are already validated upstream (`validate_ssh_host` / u16 port), so NO new
// `sanitize.rs` validator is required for this command.
#[tauri::command]
pub async fn uninstall_server(
    app: tauri::AppHandle,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    auth_method: Option<String>,
    selection: Option<ssh::UninstallSelection>,
) -> Result<(), String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method,
    };
    // Direct one-shot connect happens inside ssh::uninstall_server (no pool.acquire).
    ssh::uninstall_server(&app, params, selection).await
}

/// Phase 18 (UN-2, plan 18-05, D-06/D-07): read the pre-install snapshot evidence so the
/// uninstall dialog can decide which package-purge checkboxes are eligible. This is a
/// POOLED read (non-destructive) — it mirrors `security_get_status`, reusing the persistent
/// connection, in contrast to the destructive `uninstall_server` which stays a direct connect.
///
/// Returns the snapshot serialized as JSON, or JSON `null` when the server has no snapshot
/// (a legacy server installed before this feature — D-06 → the dialog treats it as
/// no-evidence and disables the snapshot-gated purge checkboxes).
///
/// D-29 / T-18-17: the snapshot carries ONLY ports / package-present booleans / sysctl and
/// ufw rule-comment strings — there is no secret-bearing field by construction (see
/// `PreInstallSnapshot`), so this response cannot leak a credential or the telemt secret.
#[tauri::command]
pub async fn read_server_snapshot(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    let sudo = ssh::detect_sudo(&handle, &app).await;
    // Option<PreInstallSnapshot>: None (legacy server) → serde_json null (D-06); Some → object.
    let snapshot =
        crate::ssh::server::snapshot::read_preinstall_snapshot(&app, &handle, sudo).await?;
    serde_json::to_value(&snapshot).map_err(|e| format!("Serialize error: {e}"))
}

/// Phase 18 (18-10): read the install/enable OWNERSHIP MARKERS the uninstall dialog needs to
/// offer removal of ufw/fail2ban (package) + BBR on a LEGACY server that has no pre-install
/// snapshot. Companion to `read_server_snapshot` (a pooled, non-destructive read) — kept a
/// SEPARATE command because the markers matter MOST on legacy servers where the snapshot is
/// `null`, so they cannot be piggy-backed on the (null) snapshot response.
///
/// Returns `{ ufwInstalledMarker, fail2banInstalledMarker, bbrPriorMarker, bbrSnapshotRevertable }`.
/// The frontend ANDs each with its own «detected now» probe; the backend still independently
/// re-gates the actual teardown (defence in depth — never trusts this UI).
///
/// D-29: every marker is read with a bare `test -f` (no content) and the struct is secret-free
/// by shape (see `OwnershipMarkers`), so this response cannot leak a credential or the telemt
/// secret.
#[tauri::command]
pub async fn read_server_ownership_markers(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    let sudo = ssh::detect_sudo(&handle, &app).await;
    let markers = crate::ssh::server::snapshot::read_ownership_markers(&app, &handle, sudo).await?;
    serde_json::to_value(&markers).map_err(|e| format!("Serialize error: {e}"))
}

// country_code (Option<String>, Tauri maps JS `countryCode`): best-effort GeoIP code used
// only to brand the LOCAL config filename `[<CC>_]TrustTunnel_<login>.toml` so a re-export
// writes the SAME name the Save-As dialog defaults to. Optional → omitting it (legacy
// callers) yields None ⇒ unbranded-by-country, still a valid branded filename.
ssh_command!(fetch_server_config, ssh::fetch_server_config, client_name: String, op_id: u64, country_code: Option<String>, stage_to_temp: Option<bool>);

// ─── Pooled server management commands ────────────────────────────

ssh_pool_read!(server_get_stats, ssh::server_get_stats);
ssh_pool_read!(server_get_uptime, ssh::server_get_uptime);
ssh_pool_command!(get_server_geoip, ssh::get_server_geoip);
ssh_pool_read!(server_get_config, ssh::get_server_config);
ssh_pool_read!(server_get_cert_info, ssh::get_cert_info);
ssh_pool_command!(server_get_logs, ssh::server_get_logs);
ssh_own_command!(server_renew_cert, ssh::renew_cert);
ssh_pool_command!(server_update_config_feature, ssh::update_config_feature, feature: String, enabled: bool);
ssh_pool_command!(server_export_config_deeplink, ssh::export_config_deeplink, client_name: String);
// Phase 37.1 (D-11): the endpoint journal of a time window, in the PC's time, masked.
ssh_pool_command!(
    server_get_journal_window,
    ssh::server::server_journal::get_journal_window,
    since_epoch: i64,
    until_epoch: i64
);
// Phase 37.1 (D-18, E-02, E-13): the endpoint verbose journal. The level is read from the
// server each time; the switch is the only edit path (the Configuration tab is read-only).
ssh_pool_command!(
    server_get_journal_status,
    ssh::server::server_journal::read_journal_status
);
// Manual (not the macro): the switch restarts the endpoint and may need a new connection after that.
#[tauri::command]
pub async fn server_set_endpoint_loglevel(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    auth_method: Option<String>,
    verbose: bool,
) -> Result<bool, String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    ssh::server::server_journal::set_endpoint_loglevel(&app, &handle, &params, verbose).await
}
ssh_pool_command!(server_restart_service, ssh::server_restart_service);
// Manual (not the macro): the stop asks whether the app reaches the server through its own VPN.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn server_stop_service(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    auth_method: Option<String>,
) -> Result<(), String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    ssh::server_stop_service(&app, &handle, &params).await
}
ssh_pool_command!(server_start_service, ssh::server_start_service);
ssh_pool_command!(server_reboot, ssh::server_reboot);
ssh_pool_command!(server_remove_user, ssh::server_remove_user, vpn_username: String);
ssh_pool_command!(add_server_user, ssh::add_server_user, vpn_username: String, vpn_password: String);

// ─── Phase 15: vpn.toml Quick Settings + Bundle reader (REQ-15.0, 15.2) ───
ssh_pool_read!(server_get_config_bundle, ssh::get_config_bundle);
// The per-field vpn.toml setter commands (server_update_listen_address /
// _log_level / _allow_private / _auth_status / _ping_path / _speedtest_path) were
// REMOVED — the Configuration tab now persists vpn.toml exclusively via the generic
// server_save_config_file command, so these had zero frontend invoke() callers.

// ─── Phase 15: Advanced raw TOML write (REQ-15.3) ─────────────────────────
ssh_pool_command!(server_write_vpn_toml_raw, ssh::write_vpn_toml_raw, content: String);

// ─── Phase 15: hosts.toml allowed_sni mutation (REQ-15.A) ─────────────────
ssh_pool_command!(
    server_update_hosts_allowed_sni,
    ssh::update_hosts_allowed_sni,
    hostname: String,
    allowed_sni: Vec<String>
);

// ─── Phase 15.1: schema-driven generic save (REQ-15.0, 15.7, 15.8) ────────
ssh_pool_command!(
    server_save_config_file,
    ssh::save_config_file,
    file_name: String,
    raw_content: String
);

// ─── Pooled security commands ─────────────────────────────────────

// security_get_status and security_install_firewall are manual because they
// need `port` (the SSH port) passed as an extra parameter to the server function,
// but `port` is already part of the standard SSH params (no extra frontend field needed).

#[tauri::command]
pub async fn security_get_status(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    let result = ssh::vpn_change::read_again(|| async {
        let handle = pool.acquire(&params, Some(app.clone())).await?;
        ssh::get_security_status(&app, &handle, port).await
    })
    .await?;
    serde_json::to_value(&result).map_err(|e| format!("Serialize error: {e}"))
}

#[tauri::command]
pub async fn security_install_firewall(
    app: tauri::AppHandle,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    keep_http_open: bool,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    // A connection of its own, for the reason given at `ssh_own_command!`.
    let handle = params.connect_with_app(app.clone()).await?;
    let installed = ssh::install_firewall(&app, &handle, port, keep_http_open).await;
    ssh::pool::close(&handle).await;
    installed.map(|()| serde_json::Value::Null)
}

// Blocker 3 (30.1 milestone review): security_install_fail2ban — manual (extra ssh_port
// param), exactly like security_install_firewall above. The Control Panel security door
// is the SECOND caller of install_fail2ban (the wizard is the first); нужен реальный SSH
// port, чтобы jail сторожил тот порт, на котором сервер действительно слушает, а не alias
// `ssh` (= 22). Macro-bound it could not see the port, so a server hardened onto a
// non-standard port got a jail watching nothing while the UI reported it protected.
#[tauri::command]
pub async fn security_install_fail2ban(
    app: tauri::AppHandle,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    // A connection of its own, for the reason given at `ssh_own_command!`.
    let handle = params.connect_with_app(app.clone()).await?;
    let installed = ssh::install_fail2ban(&app, &handle, port).await;
    ssh::pool::close(&handle).await;
    installed.map(|settings_kept| serde_json::json!({ "settingsKept": settings_kept }))
}
ssh_own_command!(security_uninstall_fail2ban, ssh::uninstall_fail2ban);
ssh_pool_command!(security_start_fail2ban, ssh::start_fail2ban);
ssh_pool_command!(security_stop_fail2ban, ssh::stop_fail2ban);
// P UAT 2026-05-04: security_start_firewall — manual (extra ssh_port param).
// Previously macro-based; now нужен SSH port для defensive rule add перед enable.
#[tauri::command]
pub async fn security_start_firewall(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<(), String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        // Internal (non-wizard) caller — keep the legacy try-key-then-password
        // sequence; the D-06 single-method choice only flows from the wizard.
        auth_method: None,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    ssh::start_firewall(&app, &handle, port).await
}
ssh_pool_command!(security_stop_firewall, ssh::stop_firewall);
ssh_pool_command!(security_fail2ban_unban, ssh::fail2ban_unban, jail: String, ip: String);
ssh_pool_command!(security_fail2ban_ban, ssh::fail2ban_ban, jail: String, ip: String);
ssh_pool_command!(security_fail2ban_set_jail, ssh::fail2ban_set_jail_config, jail: String, config: ssh::JailConfigUpdate);
ssh_pool_command!(security_fail2ban_tail_log, ssh::fail2ban_tail_log, lines: u32);
ssh_pool_command!(security_firewall_add_rule, ssh::firewall_add_rule, rule: ssh::NewFirewallRule);
// SACRED SSH PORT (post-UAT brick fix): manual (not macro) so the connected SSH `port`
// is threaded to firewall_delete_rule, which refuses to delete the active SSH port's
// rule — deleting it (with ufw default-deny) would lock the admin out entirely.
#[tauri::command]
pub async fn security_firewall_delete_rule(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    // D-06 parity (LOW-7): thread auth_method exactly like the ssh_pool_command!
    // macro so this command shares the SAME pooled connection key as the other security_*
    // commands — the pool fingerprint hashes auth_method, so hardcoding None here would
    // fork a second connection if the security tab ever starts sending it.
    auth_method: Option<String>,
    number: u32,
) -> Result<(), String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    ssh::firewall_delete_rule(&app, &handle, number, port).await
}
ssh_pool_command!(security_firewall_tail_log, ssh::firewall_tail_log, lines: u32);

// ─── MTProto proxy commands ──────────────────────────────────────

// UAT 2026-05-20 — `mtproto_install` is cancellable. Replaces `ssh_command!` macro
// (which can't reach AppState) so we can read the shared `mtproto_install_cancel`
// flag and reset it on every exit path. See `mtproto_cancel_install` below.
#[tauri::command]
pub async fn mtproto_install(
    app: tauri::AppHandle,
    cancel_state: tauri::State<'_, crate::AppState>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    mtproto_port: u16,
    // Phase 39 (D-05): a Fake-TLS domain chosen by the user (JS `tlsDomain`). `None` keeps the
    // hostname-derived default. The value is validated inside the install, before any change.
    tls_domain: Option<String>,
) -> Result<crate::ssh::MtProtoStatus, String> {
    use std::sync::atomic::Ordering;
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        // Internal (non-wizard) caller — keep the legacy try-key-then-password
        // sequence; the D-06 single-method choice only flows from the wizard.
        auth_method: None,
    };
    let _alone = ssh::acquire_proxy_lock(&params.host, params.port)?;
    // Reset cancel flag at start (in case it was left set by a previous cancel
    // before this install kicked off). The reset gives a clean slate per-attempt.
    cancel_state
        .mtproto_install_cancel
        .store(false, Ordering::SeqCst);
    let flag = cancel_state.mtproto_install_cancel.clone();
    let options = ssh::InstallOptions {
        tls_domain,
        secret: ssh::SecretPolicy::ReuseIfValid,
        // The plain install never replaces a proxy it did not install (D-09).
        ..ssh::InstallOptions::default()
    };
    let result = ssh::run_telemt_install(&app, params, mtproto_port, options, flag).await;
    // Cleanup on every exit path (success / cancel / error) so a subsequent
    // install isn't pre-cancelled by stale state.
    cancel_state
        .mtproto_install_cancel
        .store(false, Ordering::SeqCst);
    result
}

// Phase 39 (D-24, D-05) -- the confirmed clean reinstall: a new secret (every shared link stops
// working), the given port and an optional chosen domain. It shares the install's cancel flag and
// resets it on every exit path. The UI calls it only after the user confirmed the warning.
#[tauri::command]
pub async fn mtproto_reinstall_clean(
    app: tauri::AppHandle,
    cancel_state: tauri::State<'_, crate::AppState>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    mtproto_port: u16,
    tls_domain: Option<String>,
) -> Result<crate::ssh::MtProtoStatus, String> {
    use std::sync::atomic::Ordering;
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    let _alone = ssh::acquire_proxy_lock(&params.host, params.port)?;
    cancel_state
        .mtproto_install_cancel
        .store(false, Ordering::SeqCst);
    let flag = cancel_state.mtproto_install_cancel.clone();
    let result = ssh::mtproto_reinstall_clean(&app, params, mtproto_port, tls_domain, flag).await;
    cancel_state
        .mtproto_install_cancel
        .store(false, Ordering::SeqCst);
    result
}

// Phase 39 (D-09) -- what the confirmation dialog shows before a proxy the app did not install is
// replaced. Read only and pooled like `mtproto_get_status`; the result holds counts, flags and the
// port, never a secret.
#[tauri::command]
pub async fn mtproto_probe_foreign(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    let result = ssh::mtproto_probe_foreign(&app, &handle).await?;
    serde_json::to_value(&result).map_err(|e| format!("Serialize error: {e}"))
}

// Phase 39 (D-09) -- replace a proxy the app did not install. It shares the install's cancel flag
// and resets it on every exit path. The UI calls it only after the user confirmed the dialog; no
// other command or flow passes the replace flag.
#[tauri::command]
pub async fn mtproto_replace_foreign(
    app: tauri::AppHandle,
    cancel_state: tauri::State<'_, crate::AppState>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<crate::ssh::MtProtoStatus, String> {
    use std::sync::atomic::Ordering;
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    let _alone = ssh::acquire_proxy_lock(&params.host, params.port)?;
    cancel_state
        .mtproto_install_cancel
        .store(false, Ordering::SeqCst);
    let flag = cancel_state.mtproto_install_cancel.clone();
    let result = ssh::mtproto_replace_foreign(&app, params, flag).await;
    cancel_state
        .mtproto_install_cancel
        .store(false, Ordering::SeqCst);
    result
}

/// UAT 2026-05-20 — request cancellation of an in-progress MTProto install.
///
/// Sets the shared AppState flag; the install loop checks it between each
/// `exec_command` and returns `"MTPROTO_INSTALL_CANCELLED"` at the next
/// checkpoint. Safe to call when no install is running — the flag will be
/// reset by the next install start.
#[tauri::command]
pub async fn mtproto_cancel_install(
    cancel_state: tauri::State<'_, crate::AppState>,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    cancel_state
        .mtproto_install_cancel
        .store(true, Ordering::SeqCst);
    Ok(())
}

// Phase 47 (TG-01, TG-02) -- MTProto, WEB or both: a new install that has WEB, and every change of
// an installed proxy. The run takes its locks and shares the install's cancel flag. Its steps reach
// the window as `telegram-proxy-step` events; the window reads the status after it, because a step
// that was finished stays even when a later one failed.
#[tauri::command]
pub async fn telegram_proxy_set(
    app: tauri::AppHandle,
    cancel_state: tauri::State<'_, crate::AppState>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    mtproto: bool,
    web: bool,
    // For a new install only: an installed proxy keeps its port and its domain.
    mtproto_port: Option<u16>,
    tls_domain: Option<String>,
) -> Result<(), String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    let kinds = ssh::Kinds { mtproto, web };
    let cancel = cancel_state.mtproto_install_cancel.clone();
    ssh::telegram_proxy_set(&app, params, kinds, mtproto_port, tls_domain, cancel).await
}

ssh_command!(mtproto_uninstall, ssh::mtproto_uninstall_alone);

// Phase 39 (MTP-03, D-07) -- user-triggered upgrade of an app-installed proxy. Direct connect
// like `mtproto_install`; no cancel flag: the window is short and the UI locks close while
// it runs. Nothing else calls it.
ssh_command!(mtproto_upgrade, ssh::mtproto_upgrade_alone);

// ─── Phase 39 — site camouflage (CAM-02) ──────────────────────────
//
// Direct connect like the other long server operations: the change restarts the endpoint, which
// can drop a pooled session, so the pipeline owns its connection and may reconnect once.
// Progress reaches the window through `camouflage-step` events (step keys and a status only).
// The switch-on and the replacement of a hand-made site are cancellable (G-39-9): the macro
// cannot reach AppState, so they pass the shared `camouflage_cancel` flag to the run, which resets
// it once it holds the site lock and on every exit path. The last cancel boundary is before the
// endpoint restart.
#[tauri::command]
pub async fn camouflage_enable(
    app: tauri::AppHandle,
    cancel_state: tauri::State<'_, crate::AppState>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    auth_method: Option<String>,
) -> Result<ssh::server::server_camouflage::CamouflageStatus, String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method,
    };
    // The run resets the flag itself once it holds the site lock and on every exit (R4-2).
    let flag = cancel_state.camouflage_cancel.clone();
    ssh::server::server_camouflage::camouflage_enable(&app, params, flag).await
}
ssh_command!(
    camouflage_disable,
    ssh::server::server_camouflage::camouflage_disable
);
#[tauri::command]
pub async fn camouflage_replace_manual(
    app: tauri::AppHandle,
    cancel_state: tauri::State<'_, crate::AppState>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    auth_method: Option<String>,
) -> Result<ssh::server::server_camouflage::CamouflageStatus, String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method,
    };
    let flag = cancel_state.camouflage_cancel.clone();
    ssh::server::server_camouflage::camouflage_replace_manual(&app, params, flag).await
}

/// Ask the running site switch-on or replacement to stop at its next step boundary (G-39-9).
/// Sets the shared AppState flag only: no SSH arguments, nothing logged. Safe to call when
/// nothing runs; the next start resets the flag.
#[tauri::command]
pub async fn camouflage_cancel(
    cancel_state: tauri::State<'_, crate::AppState>,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    cancel_state.camouflage_cancel.store(true, Ordering::SeqCst);
    Ok(())
}
// Pooled and read-only: the site row polls it with the other panel reads.
ssh_pool_command!(
    camouflage_get_status,
    ssh::server::server_camouflage::camouflage_get_status
);

// Phase 39 (CAM-03, D-16) -- the user's own site. Inspecting a chosen file needs no server: the
// size is read from the file's metadata first, the content goes through the same allow-list as
// the publish, and only a count, a size and a preview come back (no name or path).
#[tauri::command]
pub async fn camouflage_inspect_site(
    path: String,
) -> Result<ssh::server::server_camouflage::SiteInspection, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ssh::server::server_camouflage::inspect_site_file(std::path::Path::new(&path))
    })
    .await
    .map_err(|_| "SITE_UNREADABLE".to_string())?
}
// Publishing re-reads and re-validates the file, so a file that changed after the inspection is
// never trusted. Direct connect like the other site operations; the endpoint is not restarted.
ssh_command!(
    camouflage_publish_custom,
    ssh::server::server_camouflage::camouflage_publish_custom,
    path: String
);
// Back to the built-in page, regenerated from the seed the server's state keeps.
ssh_command!(
    camouflage_restore_builtin,
    ssh::server::server_camouflage::camouflage_restore_builtin
);
// The explicit way back after CAMOUFLAGE_ROLLBACK_FAILED: it runs the same idempotent restore as
// the rollback and changes nothing on a server that has no unfinished change.
ssh_command!(
    camouflage_retry_restore,
    ssh::server::server_camouflage::camouflage_retry_restore
);

// The server program: another official release, the app's own build, and back (Phase 43).
ssh_command!(
    update_sidecar,
    ssh::update_sidecar,
    target_version: String
);

// mtproto_get_status needs host for proxy link construction -- manual command like security_get_status
#[tauri::command]
pub async fn mtproto_get_status(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host: host.clone(),
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    let result = ssh::mtproto_get_status(&app, &handle, &host).await?;
    serde_json::to_value(&result).map_err(|e| format!("Serialize error: {e}"))
}

// UAT 2026-05-21 — Start/Stop verbs for the MtProtoModal toggle.
// Same pooled pattern as `mtproto_get_status` (host is needed to rebuild
// the proxy_link in the returned MtProtoStatus).
#[tauri::command]
pub async fn mtproto_start(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host: host.clone(),
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    let result = ssh::mtproto_start(&app, &handle, &host).await?;
    serde_json::to_value(&result).map_err(|e| format!("Serialize error: {e}"))
}

#[tauri::command]
pub async fn mtproto_stop(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host: host.clone(),
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    let result = ssh::mtproto_stop(&app, &handle, &host).await?;
    serde_json::to_value(&result).map_err(|e| format!("Serialize error: {e}"))
}

// Phase 39 (D-06) — switch the MTProto connection fix off or on. Pooled like the other
// MTProto verbs; `port` is the SSH port of this session (the apply script refuses it).
#[tauri::command]
pub async fn mtproto_set_fix(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    enabled: bool,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host: host.clone(),
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    let result = ssh::mtproto_set_fix(&app, &handle, &host, port, enabled).await?;
    serde_json::to_value(&result).map_err(|e| format!("Serialize error: {e}"))
}

// Phase 39 (D-05) -- does the proxy's Fake-TLS domain work for iPhone (X25519MLKEM768)? Pooled
// and read-only: it reads the proxy's domain (or the install default) and probes it from the
// app; nothing on the server changes. `host` is the install default's fallback.
#[tauri::command]
pub async fn mtproto_check_domain(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host: host.clone(),
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method: None,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    let result = ssh::mtproto_check_domain(&app, &handle, &host).await?;
    serde_json::to_value(&result).map_err(|e| format!("Serialize error: {e}"))
}

// ─── BBR optimization commands ───────────────────────────────────────

ssh_pool_read!(detect_bbr_status, ssh::detect_bbr_status);
ssh_pool_command!(enable_bbr, ssh::enable_bbr);
ssh_pool_command!(disable_bbr, ssh::disable_bbr);

// Phase 40 (CONN-11, D-23a): read-only IPv6 detection; the answer carries a state word only.
ssh_pool_read!(server_detect_ipv6, ssh::server_detect_ipv6);

// Phase 40 (CONN-11, R-08): switch an existing server to dual-stack
// Manual (not the macro) because the SSH host and port name the per-server lock and the profile
// match, and the restart may need a new connection. The answer is two counts; the IPv6 address
// never leaves the Rust side (D-29).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn server_enable_ipv6(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
    auth_method: Option<String>,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        auth_method,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;
    let outcome = ssh::server_enable_ipv6(&app, &handle, &params).await?;
    serde_json::to_value(&outcome).map_err(|e| format!("Serialize error: {e}"))
}

// ─── Server Benchmark (Phase 17) — streaming SSH execution ──────────

/// Start an IP.Check.Place benchmark on the remote server.
///
/// Collects full stdout and returns on completion (may run 1-3 minutes).
///
/// **B7 Tauri camelCase ↔ snake_case convention:**
/// TypeScript caller sends `{ host, port, user, password, keyPath, keyData }` (camelCase).
/// Tauri 2 default auto-rename converts to snake_case in this Rust signature.
/// Matches existing `security_install_firewall` and `mtproto_install` patterns.
///
/// **Single-flight invariant (D-1.1):**
/// Returns `Err("BENCHMARK_ALREADY_RUNNING")` immediately if another benchmark is in progress.
/// The `benchmark_cancel_tx` slot in `AppState` is cleared on ALL exit paths.
///
/// **Cancel support:**
/// `server_cancel_benchmark` sends a `()` through the oneshot channel stored in `AppState`,
/// which triggers the biased cancel branch in `run_benchmark`.
///
/// **B5:** Returns `BenchmarkResult { raw_stdout, duration_seconds }` — NO parsed sections.
/// Frontend TypeScript owns section parsing via `parseBenchmarkOutput()` (Plan 17-02).
///
/// **UAT-F16 overall timeout:** a real check completes in 1-3 minutes; 300s gives
/// generous headroom (including the auto-install of missing deps) while still bounding
/// any unexpected hang so the single-flight slot is freed.
const BENCHMARK_OVERALL_TIMEOUT_SECS: u64 = 300;

#[tauri::command]
pub async fn server_run_benchmark(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    cancel_state: tauri::State<'_, crate::AppState>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<serde_json::Value, String> {
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        // Internal (non-wizard) caller — keep the legacy try-key-then-password
        // sequence; the D-06 single-method choice only flows from the wizard.
        auth_method: None,
    };
    let handle = pool.acquire(&params, Some(app.clone())).await?;

    // Single-flight guard: reject concurrent benchmark invocations (D-1.1 / T-17-01).
    let (tx, rx) = tokio::sync::oneshot::channel();
    {
        let mut guard = cancel_state.benchmark_cancel_tx.lock().await;
        if guard.is_some() {
            return Err("BENCHMARK_ALREADY_RUNNING".into());
        }
        *guard = Some(tx);
    }

    // Run the streaming benchmark (may take 1-3 minutes).
    // run_benchmark is re-exported via ssh::server::mod.rs pub use server_benchmark::*
    //
    // UAT-F16 defense-in-depth: the `-y` / stdin-/dev/null guards in run_benchmark's
    // command (see server_benchmark.rs) eliminate the KNOWN deps-missing hang. This
    // outer timeout bounds ANY residual/unknown hang so the single-flight slot is
    // always freed and the frontend gets a distinct, actionable result instead of
    // spinning forever. A real check completes well under this ceiling (1-3 min).
    let start = std::time::Instant::now();
    let timed = tokio::time::timeout(
        tokio::time::Duration::from_secs(BENCHMARK_OVERALL_TIMEOUT_SECS),
        ssh::run_benchmark(&app, &handle, rx),
    )
    .await;

    // Cleanup on ALL exit paths: success / cancel / error / watchdog-forced / overall-timeout
    // (cleanup invariant — the slot MUST be cleared whether the inner future completed,
    // errored, or the outer timeout elapsed, so a future benchmark can start).
    *cancel_state.benchmark_cancel_tx.lock().await = None;

    let result = match timed {
        Ok(inner) => inner,
        // Overall timeout elapsed — return a DISTINCT error the frontend can detect,
        // mirroring the existing BENCHMARK_CANCELLED|dur=N format for parser consistency.
        Err(_) => {
            let dur = start.elapsed().as_secs();
            return Err(format!("BENCHMARK_TIMEOUT|dur={dur}"));
        }
    };

    // Surface error to TypeScript (BENCHMARK_CANCELLED|dur=N or BENCHMARK_CANCELLED|dur=N|forced).
    let res: ssh::BenchmarkResult = result?;
    serde_json::to_value(&res).map_err(|e| format!("Serialize error: {e}"))
}

/// Cancel an in-progress benchmark by sending through the oneshot channel AND
/// opening a second SSH channel to kill the remote process group via PID file.
///
/// Two-layer kill strategy:
/// 1. Send `()` through the oneshot → `run_benchmark` sends `Sig::TERM` + `Sig::INT`
///    to the bash entry-point (effective when script is simple, may not reach subprocesses).
/// 2. Open a second SSH channel → `kill -TERM -- -$PID` → kills the entire process
///    group including curl/dig/traceroute spawned by the IPQuality script.
///    `set -m` in the run command makes $$ the PGID leader. The PID file is written
///    as the very first command before exec: `echo $$ > /tmp/tt-benchmark.pid`.
///
/// SSH params are passed from the frontend (same params used in server_run_benchmark),
/// so the pool can reuse the existing connection for the kill channel.
///
/// Best-effort: errors from the second channel are silently ignored (PID file may
/// already be gone if the benchmark finished on its own before cancel arrived).
///
/// Safe to call when no benchmark is running — `guard.take()` on `None` is a no-op.
#[tauri::command]
pub async fn server_cancel_benchmark(
    app: tauri::AppHandle,
    pool: tauri::State<'_, crate::ssh::SshPool>,
    cancel_state: tauri::State<'_, crate::AppState>,
    host: String,
    port: u16,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<(), String> {
    // Step 1: Signal the oneshot to trigger Sig::TERM in the streaming loop.
    {
        let mut guard = cancel_state.benchmark_cancel_tx.lock().await;
        if let Some(tx) = guard.take() {
            let _ = tx.send(());
        }
    }

    // Step 2: Open a second SSH channel and kill the process group.
    // Best-effort: silently ignore errors — benchmark may already be terminating.
    let params = ssh::SshParams {
        host,
        port,
        ssh_user: user,
        ssh_password: password,
        key_path,
        key_data,
        // Internal (non-wizard) caller — keep the legacy try-key-then-password
        // sequence; the D-06 single-method choice only flows from the wizard.
        auth_method: None,
    };

    let kill_result: Result<(), String> = async {
        let handle = pool
            // E-17 / H2: this connection asks the user like every other door; with no app handle
            // an unknown server key would be rejected, never pinned silently.
            .acquire(&params, Some(app.clone()))
            .await
            .map_err(|e| format!("kill_channel_acquire: {e}"))?;
        let mut kill_chan = crate::ssh::open_session_with_retry(&handle)
            .await
            .map_err(|e| format!("kill_channel_open: {e}"))?;
        // Read PID from file, send SIGTERM to process group (-PGID), wait 1s,
        // then SIGKILL the group, and clean up the PID file.
        let kill_cmd = "PID=$(cat /tmp/tt-benchmark.pid 2>/dev/null); \
            [ -n \"$PID\" ] && kill -TERM -- -$PID 2>/dev/null; \
            sleep 1; \
            [ -n \"$PID\" ] && kill -KILL -- -$PID 2>/dev/null; \
            rm -f /tmp/tt-benchmark.pid";
        kill_chan
            .exec(true, kill_cmd.as_bytes())
            .await
            .map_err(|e| format!("kill_exec: {e}"))?;
        // Drain channel to completion (best-effort, 3s timeout).
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(3), async {
            while kill_chan.wait().await.is_some() {
                // drain
            }
        })
        .await;
        Ok(())
    }
    .await;

    if let Err(e) = kill_result {
        // Non-fatal: log to stderr but do not surface to frontend.
        eprintln!("[benchmark_cancel] kill-pgroup best-effort failed: {e}");
    }

    Ok(())
}

// ─── Non-macro SSH commands ────────────────────────────────────────

#[tauri::command]
pub async fn forget_ssh_host_key(
    pool: tauri::State<'_, crate::ssh::SshPool>,
    host: String,
    port: u16,
) -> Result<(), String> {
    // E-16: a pin store that cannot be read or written is reported (`SSH_KNOWN_HOSTS_UNREADABLE`).
    ssh::forget_known_host(&host, port).map_err(str::to_string)?;
    // G-38-14: a connection verified with the forgotten pin must not outlive it.
    pool.invalidate().await;
    Ok(())
}

/// «Отключиться от сервера»: closes the pooled SSH connection so the next connect makes a new
/// handshake and the server key is checked again (G-38-14). Plain command: no SSH, no arguments,
/// nothing that could reach a log (D-29).
#[tauri::command]
pub async fn ssh_disconnect_server(
    pool: tauri::State<'_, crate::ssh::SshPool>,
) -> Result<(), String> {
    crate::ssh::restart::forget_restart();
    crate::ssh::vpn_change::forget();
    pool.invalidate().await;
    Ok(())
}

/// The panel stays, but its connection may be dead: the next command makes a new one.
#[tauri::command]
pub async fn ssh_drop_connection(
    pool: tauri::State<'_, crate::ssh::SshPool>,
) -> Result<(), String> {
    pool.renew().await;
    Ok(())
}

// ─── SSH Credential Storage (protected store + JSON metadata) ────

use base64::Engine;
use std::collections::BTreeSet;

use crate::secret_store::{self, MigrationKind, SecretKind};
use crate::ssh::login_key;

// D-02 (SEC-07): SSH passwords live in the protected secret store, not in Windows Credential
// Manager. Credential Manager entries are readable by every process of the same account; the
// store's folder is limited to administrators. The helpers below keep their old `keyring_*` names
// so their callers did not change.
//
// Entries written by 3.2.0 and earlier are still in Credential Manager under this service. They
// are read through into the store on first use and moved at startup
// ([`migrate_legacy_ssh_secrets`]); nothing is ever written there again. The test build uses a
// service of its own (still legacy-shaped, so the verified delete accepts it) and unique users, so
// a test never touches a saved credential of the developer account.

/// The `keyring` service of the old SSH password entries (target `{key}.TrustTunnel`).
#[cfg(not(test))]
const KEYRING_SERVICE: &str = "TrustTunnel";
#[cfg(test)]
const KEYRING_SERVICE: &str = "tt-test.TrustTunnel";

pub(super) fn ssh_creds_path() -> std::path::PathBuf {
    ssh::user_data_dir().join("ssh_credentials.json")
}

/// Stable keyring entry name for an SSH (host, port, user) triple.
///
/// SEC-04 (09-RESEARCH-security.md §5): the previous shape `ssh-{host}:{port}-{user}`
/// was AMBIGUOUS because its `-` and `:` separators ALSO occur inside the field
/// values themselves — IPv6 hosts carry `:` and hyphenated logins carry `-`. Two
/// distinct triples could therefore serialize to the same string (e.g.
/// `("a","22-x","b")` and `("a","22","x-b")` both → `ssh-a:22-x-b`), so one
/// server's stored SSH password could be served for a different server
/// (T-09-SC-3, Information Disclosure). The fix uses a `|`-delimited, field-tagged
/// shape: `|` is in NEITHER the host whitelist (`validate_ssh_host`:
/// `[a-zA-Z0-9.-:[]]`) NOR the user whitelist (`validate_ssh_user`:
/// `[a-zA-Z0-9._$-]`), so it can never appear inside a real field — the mapping
/// from (host,port,user) → key is now injective (mirror of the CR-04 delimiter
/// discipline). NOTE: changing the shape makes pre-existing keyring entries under
/// the OLD key unreadable — the user is re-prompted ONCE for the password, which
/// is then written under the new key (recoverable; documented in 09-18-SUMMARY).
/// We deliberately add NO old-key fallback (accepting the one-time re-prompt is
/// simpler than carrying legacy-key migration logic). The SSH-KEY entries are keyed by a
/// single bare-host field and are unaffected. The same string is now the store key.
fn keyring_key(host: &str, port: &str, user: &str) -> String {
    format!("ssh|h={host}|p={port}|u={user}")
}

// ─── Per-host credential store (v2) ──────────────────────────────
//
// 06-19 / D-15 / C-23: the JSON metadata store is now keyed per host:port:user.
// Previously `ssh_credentials.json` held a SINGLE `{host,port,user,keyPath}`
// object, so saving credentials for server B clobbered server A's record. On a
// machine that has touched multiple servers the Control Panel / wizard could
// then install/connect/auto-connect against the WRONG server (C-23, HIGH).
//
// v2 shape:
//   { "version": 2,
//     "last_active": "<id>" | null,
//     "records": { "<id>": { "host", "port", "user", "keyPath" } },
//     "relays": { "<main host>": ... } }   (Phase 42, `relay.rs`; absent without a relay)
// where `<id>` = record_id(host,port,user) and uses the SAME identity shape as
// `keyring_key` so the JSON record id and the per-host keyring entry stay aligned.
// The password is NEVER stored in this file — the protected secret store is the only at-rest
// secret store (D-02, D-29 / T-06-19-2). The one exception is a legacy v1 password the store
// could not take yet: it stays on its record as `PENDING_PASSWORD` until a read moves it (D-04).

/// Field of a record that still holds its legacy v1 password, as the v1 file wrote it, while the
/// protected store cannot take it. Every read retries the move and drops the field only after the
/// store wrote and read the password back; writers carry the field along, so a rewrite never
/// drops the only copy (D-04). Forgetting the record removes it with the record.
const PENDING_PASSWORD: &str = "pendingPassword";

/// Stable per-record identity. MUST mirror `keyring_key`'s identity shape so the
/// JSON record id and the keyring entry refer to the same host:port:user.
fn record_id(host: &str, port: &str, user: &str) -> String {
    keyring_key(host, port, user)
}

/// Read and parse the v2 store at `path`. Migrates a legacy v1 single-object
/// file (top-level `host`, no `version`/`records`) into a v2 records map first,
/// and moves any record's pending legacy password into the protected store.
/// Returns an empty v2 store if the file is missing or unparseable.
pub(super) fn read_store_at(path: &std::path::Path) -> serde_json::Map<String, serde_json::Value> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return empty_store(),
    };
    let parsed: serde_json::Map<String, serde_json::Value> = match serde_json::from_str(&content) {
        Ok(m) => m,
        Err(_) => return empty_store(),
    };
    let is_v2 = parsed.contains_key("records") || parsed.contains_key("version");
    let mut store = if is_v2 { parsed } else { legacy_to_v2(parsed) };
    let (moved, pending) = lift_pending_passwords(&mut store);
    // A read rewrites the file only once no password is left waiting: until the store holds it,
    // the file is its only copy, and a v1 file then stays exactly as it was (D-04). A writer that
    // rewrites the file earlier keeps the password on its record (`PENDING_PASSWORD`).
    if !pending && (moved || !is_v2) {
        let _ = write_store_at(path, &store);
    }
    store
}

fn empty_store() -> serde_json::Map<String, serde_json::Value> {
    let mut m = serde_json::Map::new();
    m.insert("version".into(), serde_json::Value::from(2));
    m.insert("last_active".into(), serde_json::Value::Null);
    m.insert(
        "records".into(),
        serde_json::Value::Object(serde_json::Map::new()),
    );
    m
}

/// Serialize-or-error write. Carries the WR-06 fix forward: on a serialization
/// error we return Err and do NOT clobber the file with an empty string.
///
/// The file is replaced whole (temp file, flush, rename): while a record holds a pending v1
/// password, this file is that password's only copy (D-04), and a truncate-then-write cut short by
/// a crash or power loss would lose it.
pub(super) fn write_store_at(
    path: &std::path::Path,
    store: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let s = serde_json::to_string_pretty(&serde_json::Value::Object(store.clone()))
        .map_err(|e| format!("Failed to serialize credentials: {e}"))?;
    crate::commands::manifest::write_bytes_atomic(path, s.as_bytes())
        .map_err(|e| format!("Failed to save credentials: {e}"))
}

/// Delete what a hard crash inside [`write_store_at`] left beside the credentials file:
/// `ssh_credentials.json.<pid>.<n>.tmp`, the temp `manifest::atomic_write` fills before its
/// rename. It holds the whole store, a pending v1 password included, in plain text (D-04), and
/// `atomic_write` never sweeps its own temps. Returns how many files were removed; logs nothing
/// (D-29).
///
/// Runs at startup before anything can rewrite the store. A temp whose pid is a running process
/// is kept: a second instance can get this far too (started at the same moment, or in another
/// Windows session), and the first one may be in the middle of a rewrite.
pub fn sweep_stale_credentials_temps() -> usize {
    sweep_stale_credentials_temps_in(&ssh::user_data_dir(), crate::sidecar::process_is_alive)
}

/// Removes only regular files named exactly `ssh_credentials.json.<digits>.<digits>.tmp`. A link
/// or any other reparse point is neither followed nor removed.
fn sweep_stale_credentials_temps_in(
    dir: &std::path::Path,
    is_running: impl Fn(u32) -> bool,
) -> usize {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(credentials_temp_pid) else {
            continue;
        };
        // On Windows a directory entry's metadata describes the entry itself, never a target.
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        if is_running(pid) {
            continue;
        }
        if std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The writer pid in an `ssh_credentials.json.<pid>.<n>.tmp` name; `None` for any other name.
fn credentials_temp_pid(name: &str) -> Option<u32> {
    let middle = name
        .strip_prefix("ssh_credentials.json.")?
        .strip_suffix(".tmp")?;
    let (pid, seq) = middle.split_once('.')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(pid) || !digits(seq) {
        return None;
    }
    pid.parse().ok()
}

/// Lift a legacy v1 single-object `{host,port,user,keyPath[,password]}` into a v2
/// records map. A stranded `password` (`b64:`-prefixed or plaintext) goes onto the
/// record as `PENDING_PASSWORD`, for [`lift_pending_passwords`] to move into the
/// protected store. A v1 file without a host yields an empty store: there is no
/// record a password could be loaded for.
fn legacy_to_v2(
    legacy: serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let host = legacy
        .get("host")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let port = legacy
        .get("port")
        .and_then(|v| v.as_str())
        .unwrap_or("22")
        .to_string();
    let user = legacy
        .get("user")
        .and_then(|v| v.as_str())
        .unwrap_or("root")
        .to_string();
    let key_path = legacy
        .get("keyPath")
        .cloned()
        .unwrap_or(serde_json::Value::String(String::new()));
    let password = legacy
        .get("password")
        .and_then(|v| v.as_str())
        .filter(|p| !p.is_empty());

    let mut store = empty_store();
    if !host.is_empty() {
        let id = record_id(&host, &port, &user);
        let mut record = serde_json::Map::new();
        record.insert("host".into(), serde_json::Value::String(host));
        record.insert("port".into(), serde_json::Value::String(port));
        record.insert("user".into(), serde_json::Value::String(user));
        record.insert("keyPath".into(), key_path);
        if let Some(password) = password {
            record.insert(
                PENDING_PASSWORD.into(),
                serde_json::Value::String(password.to_string()),
            );
        }
        if let Some(records) = store.get_mut("records").and_then(|v| v.as_object_mut()) {
            records.insert(id.clone(), serde_json::Value::Object(record));
        }
        store.insert("last_active".into(), serde_json::Value::String(id));
    }
    store
}

/// Move every record's `PENDING_PASSWORD` into the protected store and drop the field, but only
/// after the store wrote the password and read it back (D-04). A failed move keeps the field and
/// is noted for the D-05 warning; the next read tries again. Returns whether a field was dropped
/// and whether one is still waiting.
fn lift_pending_passwords(store: &mut serde_json::Map<String, serde_json::Value>) -> (bool, bool) {
    let mut moved = false;
    let mut pending = false;
    let Some(records) = store.get_mut("records").and_then(|v| v.as_object_mut()) else {
        return (moved, pending);
    };
    for record in records.values_mut() {
        let Some(record) = record.as_object_mut() else {
            continue;
        };
        let Some(raw) = record.get(PENDING_PASSWORD) else {
            continue;
        };
        if let Some(raw) = raw.as_str().filter(|p| !p.is_empty()) {
            let text = |key: &str, default: &'static str| {
                record
                    .get(key)
                    .and_then(|v| v.as_str())
                    .unwrap_or(default)
                    .to_string()
            };
            let key = keyring_key(
                &text("host", ""),
                &text("port", "22"),
                &text("user", "root"),
            );
            let decoded = decode_legacy_password(raw);
            if let Err(code) = secret_store::put_verified(SecretKind::SshPassword, &key, &decoded) {
                pending = true;
                secret_store::note_migration_failure(MigrationKind::Ssh, &code);
                continue;
            }
        }
        record.remove(PENDING_PASSWORD);
        moved = true;
    }
    (moved, pending)
}

/// Decode a legacy stored password: `b64:`-prefixed → base64-decoded, else plaintext.
fn decode_legacy_password(pwd_str: &str) -> String {
    if let Some(b64_payload) = pwd_str.strip_prefix("b64:") {
        base64::engine::general_purpose::STANDARD
            .decode(b64_payload)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_else(|| pwd_str.to_string())
    } else {
        pwd_str.to_string()
    }
}

/// Build the combined frontend-facing bundle (host/port/user/password/keyPath)
/// for a single v2 record, pulling the password from that record's store entry.
fn record_to_bundle(record: &serde_json::Value) -> Option<serde_json::Value> {
    let host = record.get("host").and_then(|v| v.as_str())?.to_string();
    let port = record
        .get("port")
        .and_then(|v| v.as_str())
        .unwrap_or("22")
        .to_string();
    let user = record
        .get("user")
        .and_then(|v| v.as_str())
        .unwrap_or("root")
        .to_string();
    let key_path = record
        .get("keyPath")
        .cloned()
        .unwrap_or(serde_json::Value::String(String::new()));
    let password = keyring_load(&host, &port, &user)
        .ok()
        .flatten()
        .unwrap_or_default();

    let mut result = serde_json::Map::new();
    result.insert("host".into(), serde_json::Value::String(host));
    result.insert("port".into(), serde_json::Value::String(port));
    result.insert("user".into(), serde_json::Value::String(user));
    result.insert("password".into(), serde_json::Value::String(password));
    result.insert("keyPath".into(), key_path);
    Some(serde_json::Value::Object(result))
}

/// The pasted keys this file refers to by their marker: those of the records and those of the
/// relays.
pub(super) fn stored_keys(store: &serde_json::Map<String, serde_json::Value>) -> BTreeSet<String> {
    ["records", super::relay::RELAYS]
        .into_iter()
        .filter_map(|section| store.get(section)?.as_object())
        .flat_map(serde_json::Map::values)
        .filter_map(|entry| entry.get("keyPath")?.as_str())
        .filter(|path| login_key::is_marker(path))
        .map(str::to_string)
        .collect()
}

/// Remove the pasted keys that were in use `before` and that nothing in `store` refers to any more.
/// Two records can share one: the wizard takes the login of the panel over to another server.
pub(super) fn forget_unused_keys(
    before: &BTreeSet<String>,
    store: &serde_json::Map<String, serde_json::Value>,
) {
    for marker in before.difference(&stored_keys(store)) {
        login_key::forget(marker);
    }
}

/// Save a login that passed the check. A pasted key goes to the protected store; the answer is the
/// `keyPath` to use from now on, the marker of that key or the path that came in.
fn save_login_at(
    path: &std::path::Path,
    (host, port, user): (&str, &str, &str),
    password: &str,
    key_path: Option<String>,
    key_data: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(pasted) = key_data.filter(|text| !text.trim().is_empty()) else {
        save_creds_at(path, host, port, user, password, key_path.clone())?;
        return Ok(key_path);
    };
    let marker = login_key::store(pasted)?;
    save_creds_at(path, host, port, user, password, Some(marker.clone()))
        .inspect_err(|_| login_key::forget(&marker))?;
    Ok(Some(marker))
}

/// Upsert a record into the store at `path` and mark it `last_active`. Other
/// records are untouched (per-host isolation — T-06-19-4). Password goes to the
/// protected store (when non-empty); only metadata is written to disk.
pub(super) fn save_creds_at(
    path: &std::path::Path,
    host: &str,
    port: &str,
    user: &str,
    password: &str,
    key_path: Option<String>,
) -> Result<(), String> {
    // Read first: reading lifts a legacy v1 password into the store, and that older password
    // must not land over the one saved here.
    let mut store = read_store_at(path);
    let keys_before = stored_keys(&store);
    if !password.is_empty() {
        keyring_save(host, port, user, password)?;
    }
    let id = record_id(host, port, user);
    let mut record = serde_json::Map::new();
    record.insert("host".into(), serde_json::Value::String(host.to_string()));
    record.insert("port".into(), serde_json::Value::String(port.to_string()));
    record.insert("user".into(), serde_json::Value::String(user.to_string()));
    record.insert(
        "keyPath".into(),
        serde_json::Value::String(key_path.unwrap_or_default()),
    );
    // Saved without a password, a record keeps the one it has. A legacy password the store has not
    // taken yet goes along, or this write would drop its only copy (D-04); a new password
    // replaces it.
    if password.is_empty() {
        let pending = store
            .get("records")
            .and_then(|r| r.get(&id))
            .and_then(|r| r.get(PENDING_PASSWORD))
            .cloned();
        if let Some(pending) = pending {
            record.insert(PENDING_PASSWORD.into(), pending);
        }
    }
    if let Some(records) = store.get_mut("records").and_then(|v| v.as_object_mut()) {
        records.insert(id.clone(), serde_json::Value::Object(record));
    }
    store.insert("last_active".into(), serde_json::Value::String(id));
    write_store_at(path, &store)?;
    forget_unused_keys(&keys_before, &store);
    Ok(())
}

/// Load the `last_active` record's bundle from the store at `path`.
fn load_active_at(path: &std::path::Path) -> Option<serde_json::Value> {
    let store = read_store_at(path);
    let id = store.get("last_active").and_then(|v| v.as_str())?;
    let record = store.get("records").and_then(|v| v.as_object())?.get(id)?;
    record_to_bundle(record)
}

/// Load a specific host's record bundle from the store at `path`.
fn load_for_at(
    path: &std::path::Path,
    host: &str,
    port: &str,
    user: &str,
) -> Option<serde_json::Value> {
    let store = read_store_at(path);
    let id = record_id(host, port, user);
    let record = store.get("records").and_then(|v| v.as_object())?.get(&id)?;
    record_to_bundle(record)
}

/// A server key that an earlier version kept in the app belongs to the server and not to one login:
/// it goes with the last record of that server.
fn forget_key_without_record(store: &serde_json::Map<String, serde_json::Value>, host: &str) {
    let known = store
        .get("records")
        .and_then(|v| v.as_object())
        .is_some_and(|records| {
            records
                .values()
                .filter_map(|record| record.get("host").and_then(|v| v.as_str()))
                .any(|other| normalize_host(other) == normalize_host(host))
        });
    if !known {
        let _ = crate::ssh::ssh_key_keyring_clear_pem(host);
    }
}

/// Clear the active record (+ its keyring entry) from the store at `path`,
/// leaving other hosts' records intact. The file is removed only when the store
/// becomes empty (T-06-19-4: no global clobber).
pub(super) fn clear_active_at(path: &std::path::Path) {
    // Removing the record also removes a legacy password still waiting for the store: the user
    // asked for it to be gone. Other records keep theirs (D-04).
    let mut store = read_store_at(path);
    let keys_before = stored_keys(&store);
    let active_id = store
        .get("last_active")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let Some(id) = active_id else {
        forget_unused_keys(&keys_before, &serde_json::Map::new());
        let _ = std::fs::remove_file(path);
        return;
    };
    let host = store
        .get("records")
        .and_then(|v| v.get(&id)?.get("host")?.as_str())
        .map(str::to_string);
    // Pull host/port/user from the record to clear its keyring entry.
    if let Some(record) = store
        .get("records")
        .and_then(|v| v.as_object())
        .and_then(|r| r.get(&id))
    {
        let host = record
            .get("host")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let port = record.get("port").and_then(|v| v.as_str()).unwrap_or("22");
        let user = record
            .get("user")
            .and_then(|v| v.as_str())
            .unwrap_or("root");
        let _ = keyring_clear(host, port, user);
    }
    let remaining = if let Some(records) = store.get_mut("records").and_then(|v| v.as_object_mut())
    {
        records.remove(&id);
        records.len()
    } else {
        0
    };
    if let Some(host) = &host {
        forget_key_without_record(&store, host);
    }
    super::relay::forget_orphans(&mut store);
    forget_unused_keys(&keys_before, &store);
    if remaining == 0 {
        // Nothing left — remove the file entirely.
        let _ = std::fs::remove_file(path);
        return;
    }
    // Point last_active at an arbitrary surviving record.
    let next = store
        .get("records")
        .and_then(|v| v.as_object())
        .and_then(|r| r.keys().next().cloned());
    store.insert(
        "last_active".into(),
        next.map(serde_json::Value::String)
            .unwrap_or(serde_json::Value::Null),
    );
    let _ = write_store_at(path, &store);
}

/// Clear a SPECIFIC host:port:user record (+ its keyring entry) from the store
/// at `path`, leaving every other record — including `last_active` when it is a
/// different record — intact (WR-04). The file is removed only when the store
/// becomes empty. No-op when the target record does not exist.
pub(super) fn clear_for_at(path: &std::path::Path, host: &str, port: &str, user: &str) {
    let id = record_id(host, port, user);
    // Removing the record also removes a legacy password still waiting for the store: the user
    // asked for it to be gone. Other records keep theirs (D-04).
    let mut store = read_store_at(path);
    // Nothing to do if the target record is absent.
    let present = store
        .get("records")
        .and_then(|v| v.as_object())
        .is_some_and(|r| r.contains_key(&id));
    if !present {
        return;
    }
    let keys_before = stored_keys(&store);
    // Drop the keyring entry for the targeted identity (best-effort).
    let _ = keyring_clear(host, port, user);
    let remaining = if let Some(records) = store.get_mut("records").and_then(|v| v.as_object_mut())
    {
        records.remove(&id);
        records.len()
    } else {
        0
    };
    forget_key_without_record(&store, host);
    super::relay::forget_orphans(&mut store);
    forget_unused_keys(&keys_before, &store);
    if remaining == 0 {
        let _ = std::fs::remove_file(path);
        return;
    }
    // If last_active pointed at the cleared record, re-point it at a survivor;
    // otherwise leave it untouched (we only re-keyed an inactive old-port entry).
    let active_is_cleared = store
        .get("last_active")
        .and_then(|v| v.as_str())
        .is_some_and(|a| a == id);
    if active_is_cleared {
        let next = store
            .get("records")
            .and_then(|v| v.as_object())
            .and_then(|r| r.keys().next().cloned());
        store.insert(
            "last_active".into(),
            next.map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null),
        );
    }
    let _ = write_store_at(path, &store);
}

/// Store the SSH password of one (host, port, user). The error is a stable code, never the host,
/// user or password (E-10, D-29).
fn keyring_save(host: &str, port: &str, user: &str, password: &str) -> Result<(), String> {
    secret_store::put_verified(
        SecretKind::SshPassword,
        &keyring_key(host, port, user),
        password,
    )
    .map_err(|_| "SSH_SECRET_SAVE_FAILED".to_string())
}

/// The stored SSH password, `None` when there is none. A password that only exists in the old
/// Credential Manager entry is moved into the store here (read-through, D-02, E-05). With the store
/// unreadable, the old entry's value is returned without being moved (the entry stays); only when
/// there is no old entry does it load as "no password" like a missing one (D-06), and the caller
/// then asks again.
fn keyring_load(host: &str, port: &str, user: &str) -> Result<Option<String>, String> {
    secret_store::load_through_legacy(
        SecretKind::SshPassword,
        &keyring_key(host, port, user),
        KEYRING_SERVICE,
    )
    .map_err(|_| "SSH_SECRET_LOAD_FAILED".to_string())
}

/// Remove the stored password and any old Credential Manager entry, so it cannot come back
/// through the read-through.
fn keyring_clear(host: &str, port: &str, user: &str) -> Result<(), String> {
    secret_store::delete_with_legacy(
        SecretKind::SshPassword,
        &keyring_key(host, port, user),
        KEYRING_SERVICE,
    )
    .map_err(|_| "SSH_SECRET_CLEAR_FAILED".to_string())
}

/// The old Credential Manager entries a list of targets stands for. The service is the part of
/// the target after the user, as `keyring` wrote it; targets of anything else are left out.
fn legacy_entries_from_targets(targets: &[String]) -> Vec<secret_store::LegacyEntry> {
    targets
        .iter()
        .filter_map(|target| {
            let (kind, user) = secret_store::legacy_target_kind(target)?;
            let service = target.get(user.len() + 1..)?.to_string();
            Some(secret_store::LegacyEntry {
                kind,
                user,
                service,
            })
        })
        .collect()
}

/// Startup migration of every saved SSH password and SSH key out of Windows Credential Manager
/// into the protected store (D-02). Each old entry is deleted only after its own verified copy; a
/// failure keeps that entry and is noted for the D-05 warning. Returns the number of failures.
/// Logs nothing (D-29).
pub fn migrate_legacy_ssh_secrets() -> usize {
    match secret_store::legacy_credentials() {
        Ok(targets) => secret_store::migrate_legacy_entries(&legacy_entries_from_targets(&targets)),
        Err(code) => {
            secret_store::note_migration_failure(MigrationKind::Ssh, &code);
            1
        }
    }
}

/// A second look into the old Windows password store in the same run, for a start at which Windows
/// did not let the app read it (SECRETS-NOTICE-01: seen only a few seconds after the sign-in).
/// Moves what it finds, as the start does, and answers what
/// [`secret_store::take_secret_migration_warning`] would answer now.
#[tauri::command]
pub async fn retry_ssh_secret_migration() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        migrate_legacy_ssh_secrets();
        secret_store::take_secret_migration_warning()
    })
    .await
    .unwrap_or_default()
}

/// Returns the `keyPath` the window uses from now on: for a pasted key (`key_data`) that is the
/// marker it lies under in the protected store, so the key itself never goes back to the window.
#[tauri::command]
pub fn save_ssh_credentials(
    host: String,
    port: String,
    user: String,
    password: String,
    key_path: Option<String>,
    key_data: Option<String>,
) -> Result<Option<String>, String> {
    // Per-host upsert: writing server B never clobbers server A's record
    // (06-19 / D-15 / T-06-19-4). Password goes to the protected store; only metadata
    // is written to disk (D-29 / T-06-19-2). Note: no secret is ever logged.
    save_login_at(
        &ssh_creds_path(),
        (&host, &port, &user),
        &password,
        key_path,
        key_data.as_deref(),
    )
}

#[tauri::command]
pub fn load_ssh_credentials() -> Option<serde_json::Value> {
    // Back-compat no-arg read: returns the last-active record's bundle.
    // Reading the store migrates a legacy v1 single-object file on first touch.
    load_active_at(&ssh_creds_path())
}

/// Host-keyed read (06-19 / D-15 / C-23): return the EXACT target's bundle so a
/// caller that knows its host:port:user never receives a different server's
/// last-saved credentials. Returns None when no record exists for the target.
#[tauri::command]
pub fn load_ssh_credentials_for(
    host: String,
    port: String,
    user: String,
) -> Option<serde_json::Value> {
    load_for_at(&ssh_creds_path(), &host, &port, &user)
}

#[tauri::command]
pub fn clear_ssh_credentials() {
    // Clears only the active record (+ its stored password); other hosts' records
    // survive. The file is removed only when the store becomes empty.
    clear_active_at(&ssh_creds_path());
}

/// Clear a SPECIFIC host:port:user record (+ its stored password) (WR-04). Used
/// when the SSH port changes: the orchestrator saves the NEW host:port:user
/// record and then clears the OLD one so the per-host store does not accumulate
/// orphaned old-port records / stored passwords. No-op when the record is absent.
#[tauri::command]
pub fn clear_ssh_credentials_for(host: String, port: String, user: String) {
    clear_for_at(&ssh_creds_path(), &host, &port, &user);
}

#[tauri::command]
pub fn check_process_conflict() -> Option<String> {
    ssh::check_process_conflict()
}

#[tauri::command]
pub fn kill_existing_process() -> Result<(), String> {
    ssh::kill_existing_process()
}

// server_get_certbot_timer_status — read systemctl + cron file state (D-5.3).
ssh_pool_command!(
    server_get_certbot_timer_status,
    ssh::get_certbot_timer_status
);

// server_enable_certbot_timer — systemctl enable --now + fallback к cron file.
ssh_pool_command!(server_enable_certbot_timer, ssh::enable_certbot_timer);

// P UAT 2026-05-04 — verify auto-renewal works (certbot renew --dry-run, no rate limit hit).
ssh_own_command!(server_verify_certbot_renewal, ssh::verify_certbot_renewal);

// ─── Phase 14.1 — advanced user config commands ──────────────────

ssh_pool_command!(
    server_rotate_user_password,
    ssh::server_rotate_user_password,
    vpn_username: String,
    new_password: String
);

// Audit CQ-4 (ln-624): 12 individual extras → single typed `req: AddUserRequest`.
// The struct lives in `ssh::server::server_install` and is re-exported through
// `ssh::mod.rs`. Frontend sends `{ ...sshParams, req: { camelCaseFields... } }`.
ssh_pool_command!(
    server_add_user_advanced,
    ssh::server_add_user_advanced,
    req: ssh::AddUserRequest
);

ssh_pool_command!(
    server_update_user_config,
    ssh::server_update_user_config,
    username: String,
    cidr: Option<String>,
    anti_dpi: bool,
    regenerate_prefix: bool
);

ssh_pool_command!(
    server_fetch_endpoint_cert,
    ssh::server_fetch_endpoint_cert,
    hostname: String,
    cert_port: u16,
    // FIX-OO-13: optional TLS SNI distinct from the TCP destination.
    // Frontend passes `customSni` here when the user opted into an
    // anti-DPI setup; omitted/empty means "use hostname for both".
    sni_host: Option<String>
);

ssh_pool_command!(
    server_export_config_deeplink_advanced,
    ssh::export_config_deeplink_advanced,
    client_name: String,
    custom_sni: Option<String>,
    name: Option<String>,
    upstream_protocol: Option<String>,
    skip_verification: bool,
    // CR-01: Base64-encoded DER bytes (string).
    pin_certificate_der: Option<String>,
    dns_upstreams: Vec<String>
);

ssh_pool_command!(
    server_get_user_config,
    ssh::server_get_user_config,
    vpn_username: String
);

// M-01 — Custom SNI autocomplete: feed the Add/Edit modal with the server's
// actual allowed_sni whitelist so the user doesn't have to guess what
// hosts.toml accepts before the FIX-OO-14 rollback trips.
ssh_pool_command!(server_get_allowed_sni_list, ssh::get_allowed_sni_list);

// FIX-NN — server-side TLV persistence (/opt/trusttunnel/users-advanced.toml)
// The upstream protocol doesn't store display_name / SNI / skip_verify /
// upstream_protocol / pin_cert / dns_upstreams, so we keep them in our own
// sidecar file. Edit / FileText reopen / Download .toml all read back from it.

ssh_pool_command!(
    server_get_user_advanced,
    ssh::users_advanced::get_user_advanced,
    username: String
);

// A: batch read of users-advanced.toml for the Users tab list view
// (renders display_name next to the username, one SSH roundtrip for all).
ssh_pool_read!(
    server_list_user_advanced,
    ssh::users_advanced::list_user_advanced
);

// M-11: sweep orphan entries from users-advanced.toml. Pro calls this from
// UsersSection when the tab is activated — hygiene, no functional effect.
ssh_pool_command!(
    server_reconcile_users_advanced,
    ssh::users_advanced::reconcile_users_advanced
);

ssh_pool_command!(
    server_set_user_advanced,
    ssh::users_advanced::upsert_user_advanced,
    params: ssh::UserAdvanced
);

// ─── Per-host credential store tests (06-19 / D-15 / C-23) ───────
//
// These exercise the path-based store helpers directly with a temp file, so they
// never touch the real portable data dir. The keyring (Windows DPAPI) is not
// available headlessly, so the security-load-bearing assertions are on the
// ON-DISK JSON (no `password` field, per-host isolation, lossless migration) and
// on store routing (records map / last_active). The keyring round-trip itself is
// covered by manual multi-server UAT (see plan <verification>).
// ─── Saved SSH access for a VPN profile (Phase 37.1, D-22, E-06) ──────────────
//
// The incident report and the server panel need the SSH access the owner already saved for the
// server a VPN profile points at. The lookup stays in Rust: the password never passes through
// the webview and is never formatted into a log line or an error (D-29).

/// Lowercase, without IPv6 brackets: the spelling used to compare a profile host with a saved one.
pub(super) fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase()
}

/// SSH parameters of one stored record: the password comes from the keyring, the key by path.
fn record_to_params(record: &serde_json::Value) -> Option<ssh::SshParams> {
    let bundle = record_to_bundle(record)?;
    let text = |key: &str| {
        bundle
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let key_path = Some(text("keyPath")).filter(|p| !p.is_empty());
    Some(ssh::SshParams {
        host: text("host"),
        port: text("port").parse().unwrap_or(22),
        ssh_user: text("user"),
        ssh_password: text("password"),
        key_path,
        key_data: None,
        auth_method: None,
    })
}

/// The saved SSH access for `host` in the store at `store_path`, whatever its port and user. A
/// host differing only in case matches. The `last_active` record wins when several match.
pub(crate) fn find_saved_ssh_for_host_at(
    store_path: &std::path::Path,
    host: &str,
) -> Option<ssh::SshParams> {
    let want = normalize_host(host);
    if want.is_empty() {
        return None;
    }
    let store = read_store_at(store_path);
    let records = store.get("records")?.as_object()?;
    let matches = |record: &serde_json::Value| {
        record
            .get("host")
            .and_then(|v| v.as_str())
            .is_some_and(|h| normalize_host(h) == want)
    };
    let active = store
        .get("last_active")
        .and_then(|v| v.as_str())
        .and_then(|id| records.get(id))
        .filter(|record| matches(record));
    let record = active.or_else(|| records.values().find(|record| matches(record)))?;
    record_to_params(record)
}

/// The saved SSH access for `host` in the app's credential store (the incident report reads a
/// relay chain's exit server through it).
pub(crate) fn find_saved_ssh_for_host(host: &str) -> Option<ssh::SshParams> {
    find_saved_ssh_for_host_at(&ssh_creds_path(), host)
}

/// The saved SSH access for a profile's text, matched through any of its endpoint hosts.
fn saved_ssh_for_config_at(
    store_path: &std::path::Path,
    profile_text: &str,
) -> Option<ssh::SshParams> {
    crate::commands::ping::profile_endpoint_hosts(profile_text)
        .iter()
        .find_map(|host| find_saved_ssh_for_host_at(store_path, host))
}

/// The saved SSH access for the VPN profile at `config_path`, if one is saved (the incident report
/// reads the journal of the servers a period involves through it).
pub(crate) fn saved_ssh_for_config(config_path: &str) -> Option<ssh::SshParams> {
    let text = crate::profile_store::read_text(std::path::Path::new(config_path)).ok()?;
    saved_ssh_for_config_at(&ssh_creds_path(), &text)
}

/// True when the live profile's endpoint is `host`.
pub(crate) fn session_uses_host(live_profile_text: &str, host: &str) -> bool {
    let want = normalize_host(host);
    !want.is_empty()
        && crate::commands::ping::profile_endpoint_hosts(live_profile_text).contains(&want)
}

/// True while a session exists or is being re-established: restarting that server would cut it.
pub(crate) fn status_is_live(status: crate::commands::vpn::VpnStatus) -> bool {
    use crate::commands::vpn::VpnStatus;
    matches!(
        status,
        VpnStatus::Connected
            | VpnStatus::Connecting
            | VpnStatus::Reconnecting
            | VpnStatus::Recovering
    )
}

/// Tell the server panel whether the live VPN session uses `host`, so it can warn before a
/// restart that would cut the owner's own connection (E-06). The host is checked against the SSH
/// host whitelist first (SAFETY-01); anything else answers false. Reads only the live status and
/// the live profile's endpoint hosts; nothing is logged.
#[tauri::command]
pub fn server_session_is_live_on(
    host: String,
    state: tauri::State<'_, crate::commands::vpn::AppState>,
) -> bool {
    if crate::ssh::sanitize::validate_ssh_host(&host).is_err() {
        return false;
    }
    let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
    if !status_is_live(status) {
        return false;
    }
    let Some(config_path) = state.config_path.lock().ok().and_then(|g| g.clone()) else {
        return false;
    };
    crate::profile_store::read_text(std::path::Path::new(&config_path))
        .map(|text| session_uses_host(&text, &host))
        .unwrap_or(false)
}

/// The longest the chain read may take: connect, sudo probe, one `sed`, disconnect.
const CHAIN_ENTRY_READ_BOUND: std::time::Duration = std::time::Duration::from_secs(20);

/// E-13: is the relay-chain exit the entry's config names the server `host` (same comparison as the
/// live-session check: case and brackets ignored)? Nothing read, or an empty value, is no.
pub(crate) fn chain_exit_is(exit: Option<&str>, host: &str) -> bool {
    let want = normalize_host(host);
    !want.is_empty() && exit.is_some_and(|exit| normalize_host(exit) == want)
}

/// Relay chain (E-13): when the live session enters a chain through another server and `host` is
/// that chain's exit, answer the SSH host of the entry the session runs through; otherwise `None`.
/// The server panel announces a restart of the exit with the entry's host, so the planned-restart
/// window covers the chain session (the entry's tunnel stays up but passes nothing while the exit
/// is away). Best effort: it needs saved SSH access to the entry, and anything missing, slow or
/// refused answers `None`, which announces nothing. The read uses its own connection, never the
/// pooled one the panel works on, and bounds itself. It asks the user nothing: a window about the
/// key of another server than the one on the screen would come out of nowhere, so an entry whose key
/// is not pinned answers `None` too. The host is checked against the SSH host whitelist first
/// (SAFETY-01); no credential, host or path is logged.
#[tauri::command]
pub async fn server_live_chain_entry_of(
    host: String,
    state: tauri::State<'_, crate::commands::vpn::AppState>,
) -> Result<Option<String>, ()> {
    if crate::ssh::sanitize::validate_ssh_host(&host).is_err() {
        return Ok(None);
    }
    let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
    if !status_is_live(status) {
        return Ok(None);
    }
    let Some(config_path) = state.config_path.lock().ok().and_then(|g| g.clone()) else {
        return Ok(None);
    };
    let Ok(profile) = crate::profile_store::read_text(std::path::Path::new(&config_path)) else {
        return Ok(None);
    };
    // The session runs through this very server: the direct case, not a chain.
    if session_uses_host(&profile, &host) {
        return Ok(None);
    }
    // A relay the app set up is known here, without asking its server.
    let hosts = crate::commands::ping::profile_endpoint_hosts(&profile);
    if let Some(domain) = super::relay::relay_in_use(&ssh_creds_path(), &host, &hosts) {
        return Ok(Some(domain));
    }
    let Some(entry) = saved_ssh_for_config_at(&ssh_creds_path(), &profile) else {
        return Ok(None);
    };
    let read = async {
        let handle = ssh::ssh_connect(
            &entry.host,
            entry.port,
            &entry.ssh_user,
            &entry.ssh_password,
            entry.key_path.as_deref(),
            entry.key_data.as_deref(),
            entry.auth_method.as_deref(),
            None,
        )
        .await
        .ok()?;
        let sudo = ssh::quiet_sudo(&handle).await;
        let exit = ssh::server::server_journal::read_chain_exit_host(&handle, sudo).await;
        handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await
            .ok();
        exit
    };
    let exit = tokio::time::timeout(CHAIN_ENTRY_READ_BOUND, read)
        .await
        .ok()
        .flatten();
    Ok(chain_exit_is(exit.as_deref(), &host).then_some(entry.host))
}

#[cfg(test)]
mod chain_entry_tests {
    use super::*;

    #[test]
    fn only_the_exit_the_entry_names_is_the_chain_exit() {
        assert!(chain_exit_is(Some("203.0.113.9"), "203.0.113.9"));
        assert!(chain_exit_is(Some("Exit.Example.com"), "exit.example.com"));
        assert!(chain_exit_is(Some("2001:db8::9"), "[2001:db8::9]"));
        assert!(!chain_exit_is(Some("203.0.113.9"), "203.0.113.10"));
        assert!(!chain_exit_is(None, "203.0.113.9"));
        assert!(!chain_exit_is(Some(""), ""));
        assert!(!chain_exit_is(Some("203.0.113.9"), ""));
    }

    #[test]
    fn the_chain_read_uses_its_own_connection_and_a_bound() {
        // The pooled connection belongs to the panel the user is working in: a read of another
        // server through it would drop that session. A source guard on this command only.
        let source = include_str!("ssh_commands.rs");
        let start = source
            .find("pub async fn server_live_chain_entry_of")
            .unwrap();
        let end = source[start..].find("#[cfg(test)]").unwrap() + start;
        let body = &source[start..end];
        assert!(body.contains("ssh::ssh_connect("));
        assert!(!body.contains("SshPool"));
        assert!(!body.contains(".acquire("));
        assert!(body.contains("CHAIN_ENTRY_READ_BOUND"));
    }
}

#[cfg(test)]
mod cred_store_tests {
    use super::*;
    use std::path::PathBuf;

    /// Unique temp credential-store path per test (no external tempfile dep).
    fn temp_store(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut p = std::env::temp_dir();
        p.push(format!(
            "tt_creds_test_{tag}_{nanos}_{:?}.json",
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn records_count(path: &std::path::Path) -> usize {
        let store = read_store_at(path);
        store
            .get("records")
            .and_then(|v| v.as_object())
            .map(|r| r.len())
            .unwrap_or(0)
    }

    fn disk_json(path: &std::path::Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn saving_b_does_not_clobber_a() {
        let path = temp_store("coexist");
        // No password → keyring is never touched; store records still coexist.
        save_creds_at(&path, "10.0.0.1", "22", "root", "", Some("".into())).unwrap();
        save_creds_at(&path, "10.0.0.2", "22", "deploy", "", Some("/k.pem".into())).unwrap();

        assert_eq!(records_count(&path), 2, "both host records must coexist");

        let a = load_for_at(&path, "10.0.0.1", "22", "root").expect("A record present");
        assert_eq!(a.get("host").and_then(|v| v.as_str()), Some("10.0.0.1"));
        assert_eq!(a.get("user").and_then(|v| v.as_str()), Some("root"));

        let b = load_for_at(&path, "10.0.0.2", "22", "deploy").expect("B record present");
        assert_eq!(b.get("user").and_then(|v| v.as_str()), Some("deploy"));
        assert_eq!(b.get("keyPath").and_then(|v| v.as_str()), Some("/k.pem"));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_for_returns_target_or_none() {
        let path = temp_store("loadfor");
        save_creds_at(&path, "10.0.0.1", "22", "root", "", None).unwrap();
        save_creds_at(&path, "10.0.0.2", "22", "deploy", "", None).unwrap();

        assert!(load_for_at(&path, "10.0.0.1", "22", "root").is_some());
        assert!(load_for_at(&path, "10.0.0.2", "22", "deploy").is_some());
        assert!(
            load_for_at(&path, "9.9.9.9", "22", "nobody").is_none(),
            "unknown target must return None"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn legacy_v1_object_migrates_to_v2_with_last_active() {
        let path = temp_store("migrate");
        // Write a legacy v1 single-object file (no version/records).
        let legacy = serde_json::json!({
            "host": "203.0.113.5",
            "port": "2222",
            "user": "admin",
            "keyPath": "/home/admin/key.pem"
        });
        std::fs::write(&path, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();

        // Reading migrates it.
        let store = read_store_at(&path);
        assert_eq!(store.get("version").and_then(|v| v.as_u64()), Some(2));
        let id = record_id("203.0.113.5", "2222", "admin");
        assert_eq!(
            store.get("last_active").and_then(|v| v.as_str()),
            Some(id.as_str()),
            "last_active points at the migrated record"
        );
        let rec = store
            .get("records")
            .and_then(|v| v.as_object())
            .and_then(|r| r.get(&id))
            .expect("migrated record present");
        assert_eq!(
            rec.get("keyPath").and_then(|v| v.as_str()),
            Some("/home/admin/key.pem")
        );

        // No-arg load returns the migrated record (back-compat).
        let active = load_active_at(&path).expect("active bundle present");
        assert_eq!(
            active.get("host").and_then(|v| v.as_str()),
            Some("203.0.113.5")
        );
        assert_eq!(active.get("user").and_then(|v| v.as_str()), Some("admin"));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn legacy_password_is_dropped_from_disk_on_migration() {
        let path = temp_store("migrate_pwd");
        // Legacy file carrying a stranded plaintext password.
        let legacy = serde_json::json!({
            "host": "198.51.100.7",
            "port": "22",
            "user": "root",
            "keyPath": "",
            "password": "super-secret-plaintext"
        });
        std::fs::write(&path, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();

        // Migration runs on read into the sandbox store; the security claim is that the
        // password is NOT on disk afterwards.
        let _ = read_store_at(&path);

        let on_disk = disk_json(&path);
        assert!(
            !on_disk.contains("password"),
            "rewritten v2 store must contain NO password field"
        );
        assert!(
            !on_disk.contains("super-secret-plaintext"),
            "the secret value must never appear on disk"
        );
        // The record itself survived (lossless metadata migration).
        assert!(on_disk.contains("198.51.100.7"));

        let _ = keyring_clear("198.51.100.7", "22", "root");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn legacy_b64_password_is_dropped_from_disk() {
        let path = temp_store("migrate_b64");
        let encoded = base64::engine::general_purpose::STANDARD.encode("b64-secret");
        let legacy = serde_json::json!({
            "host": "198.51.100.8",
            "port": "22",
            "user": "root",
            "keyPath": "",
            "password": format!("b64:{encoded}")
        });
        std::fs::write(&path, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();

        let _ = read_store_at(&path);

        let on_disk = disk_json(&path);
        assert!(!on_disk.contains("password"), "no password field on disk");
        assert!(
            !on_disk.contains(&encoded),
            "encoded secret must not be on disk"
        );

        // decode_legacy_password correctly decodes the b64 form (unit check).
        assert_eq!(
            decode_legacy_password(&format!("b64:{encoded}")),
            "b64-secret"
        );

        let _ = keyring_clear("198.51.100.8", "22", "root");
        let _ = std::fs::remove_file(&path);
    }

    // ─── Temp files a crashed rewrite left behind ────────────────────

    /// A private folder that stands in for the data folder; removed on every exit path.
    struct TempDataDir(PathBuf);

    impl TempDataDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tt_creds_sweep_{tag}_{}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDataDir(dir)
        }
    }

    impl Drop for TempDataDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_startup_sweep_removes_only_crash_leftovers_of_the_credentials_file() {
        // A crash between create and rename inside `atomic_write` leaves
        // `ssh_credentials.json.<pid>.<n>.tmp`, which can hold a pending v1 password in plain text.
        assert!(
            include_str!("manifest.rs").contains("\"{name}.{}.{}.tmp\""),
            "the sweep matches the temp name `atomic_write` uses"
        );
        let data = TempDataDir::new("names");
        let leftovers = [
            "ssh_credentials.json.4321.0.tmp",
            "ssh_credentials.json.4321.17.tmp",
        ];
        let kept = [
            "ssh_credentials.json",
            "ssh_credentials.json.tmp",
            "ssh_credentials.json.4321.tmp",
            "ssh_credentials.json.4321.0.1.tmp",
            "ssh_credentials.json.4321.0.tmp.bak",
            "ssh_credentials.json..0.tmp",
            "ssh_credentials.json.+1.0.tmp",
            "ssh_credentials.json.a1.0.tmp",
            "ssh_credentials.json.99999999999.0.tmp",
            "known_hosts.json.4321.0.tmp",
            "configs.json.4321.0.tmp",
            // A process that is still running may be writing it right now (a second instance that
            // was started at the same moment, or in another Windows session).
            "ssh_credentials.json.777.3.tmp",
        ];
        for name in leftovers.iter().chain(kept.iter()) {
            std::fs::write(data.0.join(name), "{\"pendingPassword\":\"pw\"}").unwrap();
        }
        // Only regular files: a folder with a matching name stays.
        std::fs::create_dir(data.0.join("ssh_credentials.json.4321.5.tmp")).unwrap();

        let removed = sweep_stale_credentials_temps_in(&data.0, |pid| pid == 777);

        assert_eq!(removed, leftovers.len());
        for name in leftovers {
            assert!(!data.0.join(name).exists(), "{name} is removed");
        }
        for name in kept {
            assert!(data.0.join(name).is_file(), "{name} is kept");
        }
        assert!(data.0.join("ssh_credentials.json.4321.5.tmp").is_dir());
    }

    #[test]
    fn the_startup_sweep_never_follows_a_link() {
        let data = TempDataDir::new("link");
        let outside = TempDataDir::new("target");
        let target = outside.0.join("keep.json");
        std::fs::write(&target, "{}").unwrap();
        let link = data.0.join("ssh_credentials.json.4321.0.tmp");
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            eprintln!("SKIP: creating a symlink needs Developer Mode or elevation");
            return;
        }

        assert_eq!(sweep_stale_credentials_temps_in(&data.0, |_| false), 0);
        assert!(std::fs::symlink_metadata(&link).is_ok(), "the link stays");
        assert!(target.is_file(), "its target is untouched");
    }

    #[test]
    fn a_missing_data_folder_sweeps_nothing() {
        let data = TempDataDir::new("missing");
        assert_eq!(
            sweep_stale_credentials_temps_in(&data.0.join("absent"), |_| false),
            0
        );
    }

    #[test]
    fn setup_sweeps_credentials_temps_before_the_ssh_migration() {
        let lib = include_str!("../lib.rs").replace("\r\n", "\n");
        let call = "commands::ssh_commands::sweep_stale_credentials_temps()";
        assert_eq!(lib.matches(call).count(), 1);
        let at = lib.find(call).unwrap();
        let adoption = lib
            .find("data_adoption::run_first_launch_adoption()")
            .unwrap();
        let migration = lib
            .find("commands::ssh_commands::migrate_legacy_ssh_secrets()")
            .unwrap();
        assert!(adoption < at && at < migration);
    }

    // ─── D-02: SSH passwords live in the protected store ─────────────
    //
    // The tests run against the cfg(test) sandbox store. Hosts are unique per test so parallel
    // tests never share an entry.

    use crate::secret_store::{self, Lookup, SecretKind};

    fn unique_host() -> String {
        format!("tt-test-{}.example", uuid::Uuid::new_v4().simple())
    }

    fn stored_password(host: &str, port: &str, user: &str) -> Lookup {
        secret_store::get(SecretKind::SshPassword, &keyring_key(host, port, user))
    }

    fn migration_lock() -> std::sync::MutexGuard<'static, ()> {
        secret_store::MIGRATION_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Makes every store call on this thread fail with `SECRET_FOLDER_UNSAFE`.
    struct StoreDown;

    impl StoreDown {
        fn new() -> Self {
            crate::protected_dir::force_failure_for_test(Some("acl"));
            StoreDown
        }
    }

    impl Drop for StoreDown {
        fn drop(&mut self) {
            crate::protected_dir::force_failure_for_test(None);
        }
    }

    #[test]
    fn a_saved_password_goes_to_the_store_and_loads_back_from_it() {
        let path = temp_store("store_roundtrip");
        let host = unique_host();
        save_creds_at(&path, &host, "22", "root", "pw", None).unwrap();

        let bundle = load_for_at(&path, &host, "22", "root").expect("record present");
        assert_eq!(bundle.get("password").and_then(|v| v.as_str()), Some("pw"));
        assert_eq!(
            stored_password(&host, "22", "root"),
            Lookup::Found("pw".to_string())
        );

        keyring_clear(&host, "22", "root").unwrap();
        assert_eq!(stored_password(&host, "22", "root"), Lookup::Missing);
        assert_eq!(keyring_load(&host, "22", "root"), Ok(None));
        let _ = std::fs::remove_file(&path);
    }

    fn pasted_key() -> String {
        crate::ssh::server::server_ssh_key::generate_ssh_keypair("saved-login-test")
            .unwrap()
            .private_pem
    }

    fn has_key(marker: &str) -> bool {
        login_key::load(Some(marker), None).is_ok()
    }

    /// Saves a login with a pasted key and returns the marker the window gets for it.
    fn save_pasted(path: &std::path::Path, host: &str, pem: &str) -> String {
        save_login_at(path, (host, "22", "root"), "", None, Some(pem))
            .unwrap()
            .expect("a marker")
    }

    #[test]
    fn a_pasted_key_is_kept_and_only_its_marker_leaves_the_store() {
        let path = temp_store("pasted");
        let host = unique_host();
        let pem = pasted_key();
        let marker = save_pasted(&path, &host, &pem);

        let file = std::fs::read_to_string(&path).unwrap();
        let secret = pem.lines().nth(1).unwrap();
        assert!(file.contains(&marker) && !file.contains(secret));
        let bundle = load_active_at(&path).expect("the panel signs in by itself");
        assert_eq!(bundle["keyPath"], marker.as_str());
        assert_eq!(bundle["password"], "");
        assert!(!bundle.to_string().contains(secret));
        assert!(has_key(&marker));

        // The wizard saves the login of the panel again: the same marker, the same key.
        let again = save_login_at(&path, (&host, "22", "root"), "", Some(marker.clone()), None);
        assert_eq!(again.unwrap().as_deref(), Some(marker.as_str()));
        assert!(has_key(&marker));

        let newer = save_pasted(&path, &host, &pasted_key());
        assert!(has_key(&newer) && !has_key(&marker), "the old key is gone");
        save_login_at(&path, (&host, "22", "root"), "pw", None, None).unwrap();
        assert!(!has_key(&newer), "a login by password needs no key");
        clear_active_at(&path);
    }

    #[test]
    fn a_pasted_key_goes_with_the_last_login_that_uses_it() {
        let path = temp_store("pasted_shared");
        let (first, second) = (unique_host(), unique_host());
        let marker = save_pasted(&path, &first, &pasted_key());
        save_creds_at(&path, &second, "22", "root", "", Some(marker.clone())).unwrap();

        clear_for_at(&path, &first, "22", "root");
        assert!(has_key(&marker), "the other server still signs in with it");
        clear_active_at(&path);
        assert!(!has_key(&marker));
        assert!(!path.exists());
    }

    #[test]
    fn a_key_that_cannot_be_kept_makes_no_record() {
        let path = temp_store("pasted_store_down");
        let host = unique_host();
        let save = |text: &str| save_login_at(&path, (&host, "22", "root"), "", None, Some(text));
        let refused = {
            let _down = StoreDown::new();
            save(&pasted_key())
        };
        assert_eq!(refused, Err("SSH_SECRET_SAVE_FAILED".to_string()));
        assert_eq!(
            save("half a key"),
            Err("SSH_KEY_REENTER_REQUIRED|pasted".to_string())
        );
        assert!(!path.exists());
    }

    #[test]
    fn clearing_a_record_removes_its_stored_password() {
        let path = temp_store("store_clear");
        let host = unique_host();
        save_creds_at(&path, &host, "22", "root", "pw", None).unwrap();
        assert_eq!(
            stored_password(&host, "22", "root"),
            Lookup::Found("pw".to_string())
        );
        clear_for_at(&path, &host, "22", "root");
        assert_eq!(stored_password(&host, "22", "root"), Lookup::Missing);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_stored_server_key_goes_with_the_last_record_of_its_server() {
        let path = temp_store("key_clear");
        let host = unique_host();
        let kind = crate::secret_store::SecretKind::SshKey;
        let key = || crate::secret_store::get(kind, &host);
        crate::secret_store::put_verified(kind, &host, "old key").unwrap();
        save_creds_at(&path, &host, "22", "root", "pw", None).unwrap();
        save_creds_at(&path, &host, "2222", "admin", "pw", None).unwrap();

        clear_for_at(&path, &host, "22", "root");
        assert_eq!(key(), Lookup::Found("old key".to_string()));
        clear_active_at(&path);
        assert_eq!(key(), Lookup::Missing);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_legacy_v1_password_moves_into_the_store_and_the_file_loses_it() {
        let path = temp_store("v1_lift");
        let host = unique_host();
        let legacy = serde_json::json!({
            "host": host,
            "port": "22",
            "user": "root",
            "keyPath": "",
            "password": "lifted-pw"
        });
        std::fs::write(&path, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();

        let _ = read_store_at(&path);

        assert_eq!(
            stored_password(&host, "22", "root"),
            Lookup::Found("lifted-pw".to_string())
        );
        let on_disk = disk_json(&path);
        assert!(!on_disk.contains("lifted-pw"), "{on_disk}");
        assert!(!on_disk.contains("password"), "{on_disk}");
        assert!(on_disk.contains(&host), "the record survived");
        keyring_clear(&host, "22", "root").unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_failed_store_write_leaves_the_v1_file_untouched_and_sets_the_warning() {
        let _m = migration_lock();
        let _ = secret_store::take_secret_migration_warning();
        let path = temp_store("v1_lift_fails");
        let host = unique_host();
        let legacy = serde_json::json!({
            "host": host,
            "port": "22",
            "user": "root",
            "keyPath": "",
            "password": "kept-pw"
        });
        let original = serde_json::to_string_pretty(&legacy).unwrap();
        std::fs::write(&path, &original).unwrap();

        {
            let _down = StoreDown::new();
            let _ = read_store_at(&path);
        }

        assert_eq!(
            disk_json(&path),
            original,
            "the v1 file keeps the password until a verified copy exists"
        );
        assert_eq!(stored_password(&host, "22", "root"), Lookup::Missing);
        let warning = secret_store::take_secret_migration_warning()
            .expect("the failure is noted for the D-05 warning");
        assert!(
            warning.starts_with("SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=1"),
            "{warning}"
        );
        assert!(warning.ends_with("cause=SECRET_FOLDER_UNSAFE"), "{warning}");

        // The next read, with the store back, finishes the move.
        let _ = read_store_at(&path);
        assert_eq!(
            stored_password(&host, "22", "root"),
            Lookup::Found("kept-pw".to_string())
        );
        assert!(!disk_json(&path).contains("kept-pw"));
        keyring_clear(&host, "22", "root").unwrap();
        let _ = std::fs::remove_file(&path);
    }

    /// A legacy v1 file for `host` whose password is waiting for the store.
    fn write_pending_v1(path: &std::path::Path, host: &str) {
        let legacy = serde_json::json!({
            "host": host,
            "port": "22",
            "user": "root",
            "keyPath": "",
            "password": "pending-pw"
        });
        std::fs::write(path, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();
    }

    #[test]
    fn forgetting_the_record_of_a_pending_v1_password_removes_the_password_from_disk() {
        let _m = migration_lock();
        let _ = secret_store::take_secret_migration_warning();
        let host = unique_host();
        let by_host = temp_store("v1_pending_clear_for");
        let active = temp_store("v1_pending_clear_active");
        write_pending_v1(&by_host, &host);
        write_pending_v1(&active, &host);

        {
            let _down = StoreDown::new();
            clear_for_at(&by_host, &host, "22", "root");
            clear_active_at(&active);
        }

        for path in [&by_host, &active] {
            assert!(
                !disk_json(path).contains("pending-pw"),
                "the user asked for the password to be forgotten"
            );
            assert_eq!(records_count(path), 0);
        }
        // Nothing is left for a later read to move into the store.
        assert_eq!(stored_password(&host, "22", "root"), Lookup::Missing);
        let _ = secret_store::take_secret_migration_warning();
        let _ = std::fs::remove_file(&by_host);
        let _ = std::fs::remove_file(&active);
    }

    #[test]
    fn a_key_save_for_another_host_succeeds_while_a_v1_password_is_pending() {
        let _m = migration_lock();
        let _ = secret_store::take_secret_migration_warning();
        let path = temp_store("v1_pending_other_save");
        let host = unique_host();
        let other = unique_host();
        write_pending_v1(&path, &host);

        {
            let _down = StoreDown::new();
            save_creds_at(&path, &other, "22", "root", "", Some("key.pem".into())).unwrap();
            assert_eq!(records_count(&path), 2);
            // A clear of a host that has no record leaves the pending password alone.
            clear_for_at(&path, &unique_host(), "22", "root");
        }
        assert!(
            disk_json(&path).contains("pending-pw"),
            "the v1 password stays on disk until the store holds it (D-04)"
        );
        let _ = secret_store::take_secret_migration_warning();

        // With the store back, the next read moves the password and keeps both records.
        let store = read_store_at(&path);
        assert_eq!(
            stored_password(&host, "22", "root"),
            Lookup::Found("pending-pw".to_string())
        );
        assert!(!disk_json(&path).contains("pending-pw"));
        assert_eq!(records_count(&path), 2);
        assert_eq!(
            store.get("last_active").and_then(|v| v.as_str()),
            Some(record_id(&other, "22", "root").as_str())
        );
        keyring_clear(&host, "22", "root").unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_pending_v1_password_survives_a_save_of_its_own_record_without_a_password() {
        let _m = migration_lock();
        let _ = secret_store::take_secret_migration_warning();
        let path = temp_store("v1_pending_own_save");
        let host = unique_host();
        write_pending_v1(&path, &host);

        {
            let _down = StoreDown::new();
            save_creds_at(&path, &host, "22", "root", "", Some("key.pem".into())).unwrap();
        }
        assert!(
            disk_json(&path).contains("pending-pw"),
            "a save without a password keeps the record's password (D-04)"
        );
        let _ = secret_store::take_secret_migration_warning();

        let bundle = load_for_at(&path, &host, "22", "root").expect("record present");
        assert_eq!(
            bundle.get("keyPath").and_then(|v| v.as_str()),
            Some("key.pem")
        );
        assert_eq!(
            stored_password(&host, "22", "root"),
            Lookup::Found("pending-pw".to_string())
        );
        assert!(!disk_json(&path).contains("pending-pw"));
        keyring_clear(&host, "22", "root").unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_new_password_is_not_replaced_by_a_stale_v1_password_of_the_same_host() {
        let path = temp_store("v1_stale_vs_new");
        let host = unique_host();
        let legacy = serde_json::json!({
            "host": host,
            "port": "22",
            "user": "root",
            "keyPath": "",
            "password": "stale-pw"
        });
        std::fs::write(&path, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();

        save_creds_at(&path, &host, "22", "root", "new-pw", None).unwrap();

        assert_eq!(
            stored_password(&host, "22", "root"),
            Lookup::Found("new-pw".to_string())
        );
        assert!(!disk_json(&path).contains("stale-pw"));
        keyring_clear(&host, "22", "root").unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_install_command_takes_an_optional_tls_domain_and_builds_the_options_with_it() {
        // D-05: a domain the user chose replaces the hostname-derived default; without one the
        // install behaves as before. Validation stays inside the install (before any change).
        let source = include_str!("ssh_commands.rs").replace("\r\n", "\n");
        let body = source
            .split(concat!("pub async fn ", "mtproto_install("))
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("install command body");
        assert!(body.contains("tls_domain: Option<String>"), "{body}");
        assert!(body.contains("run_telemt_install("), "{body}");
        assert!(body.contains("InstallOptions {"), "{body}");
        assert!(body.contains("SecretPolicy::ReuseIfValid"), "{body}");
    }

    #[test]
    fn a_change_of_the_telegram_proxy_is_refused_before_it_touches_the_cancel_flag() {
        // The flag belongs to the run that goes on: a second one must not reset it.
        let source = include_str!("ssh_commands.rs").replace("\r\n", "\n");
        for name in ["install", "reinstall_clean", "replace_foreign"] {
            let body = source
                .split(&format!("pub async fn mtproto_{name}("))
                .nth(1)
                .and_then(|rest| rest.split("\n}\n").next())
                .expect(name);
            let lock = body.find("acquire_proxy_lock(").expect(name);
            let flag = body.find(".mtproto_install_cancel").expect(name);
            assert!(lock < flag, "{body}");
        }
        for name in ["uninstall", "upgrade"] {
            let command = format!("ssh_command!(mtproto_{name}, ssh::mtproto_{name}_alone);");
            assert!(source.contains(&command), "{command}");
        }
    }

    #[test]
    fn the_store_file_is_replaced_whole_never_truncated_in_place() {
        // While a v1 password waits for the protected store, this file is its only copy (D-04),
        // and any save or clear of another record rewrites it. A truncate-then-write cut short
        // by a crash or power loss would lose that password; a temp file renamed over the old
        // one leaves either the old file or the new one.
        let source = include_str!("ssh_commands.rs").replace("\r\n", "\n");
        let body = source
            .split(&format!("fn {}(", "write_store_at"))
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("writer body");
        assert!(body.contains("write_bytes_atomic("), "{body}");
        assert!(!body.contains("fs::write("), "{body}");
    }

    #[test]
    fn a_rewrite_keeps_the_pending_password_and_leaves_no_temp_file() {
        let _m = migration_lock();
        let _ = secret_store::take_secret_migration_warning();
        let path = temp_store("v1_pending_atomic");
        let host = unique_host();
        write_pending_v1(&path, &host);

        {
            let _down = StoreDown::new();
            save_creds_at(&path, &unique_host(), "22", "root", "", None).unwrap();
        }

        let store: serde_json::Value =
            serde_json::from_str(&disk_json(&path)).expect("the file is whole JSON");
        assert_eq!(
            store["records"][record_id(&host, "22", "root")][PENDING_PASSWORD],
            "pending-pw"
        );
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let temps: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|f| f.starts_with(&format!("{name}.")))
            .collect();
        assert!(temps.is_empty(), "no temp file stays: {temps:?}");
        let _ = secret_store::take_secret_migration_warning();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn helper_errors_are_stable_codes_without_the_host_user_or_password() {
        let host = unique_host();
        let _down = StoreDown::new();
        let save = keyring_save(&host, "22", "alice", "hunter2-secret").unwrap_err();
        assert_eq!(save, "SSH_SECRET_SAVE_FAILED");
        let clear = keyring_clear(&host, "22", "alice").unwrap_err();
        assert_eq!(clear, "SSH_SECRET_CLEAR_FAILED");
        // An unreadable store loads as "no password", like a missing one (D-06).
        assert_eq!(keyring_load(&host, "22", "alice"), Ok(None));
        for text in [&save, &clear] {
            assert!(!text.contains(&host) && !text.contains("alice") && !text.contains("hunter2"));
        }
    }

    // ─── D-02 / E-05: read-through and startup migration ─────────────
    //
    // The legacy entries are written under the cfg(test) service name with a unique user part,
    // so a test never reads, moves or deletes a real saved credential (T-38-38).

    use crate::secret_store::LegacyEntry;

    #[test]
    fn a_password_only_in_credential_manager_is_read_through_into_the_store() {
        let host = unique_host();
        let key = keyring_key(&host, "22", "root");
        let _cleanup = secret_store::legacy_fixture::Cleanup::new(KEYRING_SERVICE, &key);
        secret_store::legacy_fixture::put(KEYRING_SERVICE, &key, "old-pw");

        assert_eq!(
            keyring_load(&host, "22", "root"),
            Ok(Some("old-pw".to_string()))
        );
        assert_eq!(
            stored_password(&host, "22", "root"),
            Lookup::Found("old-pw".to_string())
        );
        assert!(
            !secret_store::legacy_fixture::exists(KEYRING_SERVICE, &key),
            "the Credential Manager entry is gone after the verified copy"
        );
        keyring_clear(&host, "22", "root").unwrap();
    }

    #[test]
    fn a_stale_credential_manager_entry_never_overrides_the_store() {
        let host = unique_host();
        let key = keyring_key(&host, "22", "root");
        let _cleanup = secret_store::legacy_fixture::Cleanup::new(KEYRING_SERVICE, &key);
        secret_store::legacy_fixture::put(KEYRING_SERVICE, &key, "stale-pw");
        keyring_save(&host, "22", "root", "new-pw").unwrap();

        assert_eq!(
            keyring_load(&host, "22", "root"),
            Ok(Some("new-pw".to_string()))
        );
        keyring_clear(&host, "22", "root").unwrap();
        assert!(
            !secret_store::legacy_fixture::exists(KEYRING_SERVICE, &key),
            "clearing a record also removes the old entry, so it cannot come back"
        );
        assert_eq!(keyring_load(&host, "22", "root"), Ok(None));
    }

    #[test]
    fn with_the_store_down_the_old_password_still_loads_and_the_entry_stays() {
        let _m = migration_lock();
        let _ = secret_store::take_secret_migration_warning();
        let host = unique_host();
        let key = keyring_key(&host, "22", "root");
        let _cleanup = secret_store::legacy_fixture::Cleanup::new(KEYRING_SERVICE, &key);
        secret_store::legacy_fixture::put(KEYRING_SERVICE, &key, "old-pw");

        {
            let _down = StoreDown::new();
            assert_eq!(
                keyring_load(&host, "22", "root"),
                Ok(Some("old-pw".to_string()))
            );
        }
        assert!(secret_store::legacy_fixture::exists(KEYRING_SERVICE, &key));
        let warning = secret_store::take_secret_migration_warning()
            .expect("the unmoved entry is noted for the D-05 warning");
        assert!(
            warning.starts_with("SECRET_MIGRATION_INCOMPLETE|vpn=0,ssh=1"),
            "{warning}"
        );
        assert!(!warning.contains(&host) && !warning.contains("old-pw"));
    }

    fn legacy_entry(kind: SecretKind, user: &str) -> LegacyEntry {
        LegacyEntry {
            kind,
            user: user.to_string(),
            service: KEYRING_SERVICE.to_string(),
        }
    }

    #[test]
    fn migration_moves_every_legacy_entry_and_deletes_each_after_its_copy() {
        let _m = migration_lock();
        let _ = secret_store::take_secret_migration_warning();
        let host = unique_host();
        let password_key = keyring_key(&host, "22", "root");
        let key_user = format!("key-{host}");
        let _c1 = secret_store::legacy_fixture::Cleanup::new(KEYRING_SERVICE, &password_key);
        let _c2 = secret_store::legacy_fixture::Cleanup::new(KEYRING_SERVICE, &key_user);
        secret_store::legacy_fixture::put(KEYRING_SERVICE, &password_key, "pw-1");
        secret_store::legacy_fixture::put(KEYRING_SERVICE, &key_user, "pem-text");

        let failures = secret_store::migrate_legacy_entries(&[
            legacy_entry(SecretKind::SshPassword, &password_key),
            legacy_entry(SecretKind::SshKey, &key_user),
        ]);

        assert_eq!(failures, 0);
        assert_eq!(
            secret_store::get(SecretKind::SshPassword, &password_key),
            Lookup::Found("pw-1".to_string())
        );
        assert_eq!(
            secret_store::get(SecretKind::SshKey, &key_user),
            Lookup::Found("pem-text".to_string())
        );
        assert!(!secret_store::legacy_fixture::exists(
            KEYRING_SERVICE,
            &password_key
        ));
        assert!(!secret_store::legacy_fixture::exists(
            KEYRING_SERVICE,
            &key_user
        ));
        assert_eq!(secret_store::take_secret_migration_warning(), None);
        secret_store::delete(SecretKind::SshPassword, &password_key).unwrap();
        secret_store::delete(SecretKind::SshKey, &key_user).unwrap();
    }

    #[test]
    fn legacy_targets_become_entries_with_the_service_taken_from_the_target() {
        let entries = legacy_entries_from_targets(&[
            "ssh|h=a.example|p=22|u=root.TrustTunnel".to_string(),
            "a.example.trusttunnel-sshkey".to_string(),
            "unrelated.Other".to_string(),
        ]);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, SecretKind::SshPassword);
        assert_eq!(entries[0].user, "ssh|h=a.example|p=22|u=root");
        assert_eq!(entries[0].service, "TrustTunnel");
        assert_eq!(entries[1].kind, SecretKind::SshKey);
        assert_eq!(entries[1].user, "a.example");
        assert_eq!(entries[1].service, "trusttunnel-sshkey");
    }

    #[test]
    fn setup_runs_the_ssh_migration_after_the_vpn_migration() {
        let lib = include_str!("../lib.rs").replace("\r\n", "\n");
        let call = "commands::ssh_commands::migrate_legacy_ssh_secrets()";
        assert_eq!(lib.matches(call).count(), 1);
        let at = lib.find(call).unwrap();
        let absorb = lib.find("profile_store::absorb_all_profiles()").unwrap();
        let sweep = lib
            .find("profile_store::sweep_orphan_vpn_secrets()")
            .unwrap();
        let egress = lib.find("net_egress::sweep_stale_overrides()").unwrap();
        assert!(
            absorb < at && sweep < at,
            "after the VPN migration and sweep"
        );
        assert!(at < egress, "before anything can connect");
    }

    #[test]
    fn no_production_code_writes_to_credential_manager() {
        // Built from pieces so this test's own lines do not match.
        let write = concat!(".set_", "password(");
        for (name, source) in [
            ("ssh_commands.rs", include_str!("ssh_commands.rs")),
            ("secret_store.rs", include_str!("../secret_store.rs")),
            (
                "server_ssh_key.rs",
                include_str!("../ssh/server/server_ssh_key.rs"),
            ),
        ] {
            let production = source
                .replace("\r\n", "\n")
                .split("#[cfg(test)]\nmod tests {")
                .next()
                .unwrap_or_default()
                .to_string();
            assert!(!production.contains(write), "{name} writes to the vault");
        }
    }

    #[test]
    fn save_never_writes_password_to_disk() {
        let path = temp_store("nopwd");
        // Even when a non-empty password is supplied, the on-disk JSON must not
        // contain it (the protected store is the only at-rest secret store).
        let _ = save_creds_at(&path, "10.0.0.9", "22", "root", "topsecretpw", None);
        let on_disk = disk_json(&path);
        assert!(
            !on_disk.contains("topsecretpw"),
            "password must not be on disk"
        );
        assert!(
            !on_disk.contains("\"password\""),
            "no password field on disk"
        );
        let _ = keyring_clear("10.0.0.9", "22", "root");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn clear_active_removes_only_active_record() {
        let path = temp_store("clear");
        save_creds_at(&path, "10.0.0.1", "22", "root", "", None).unwrap();
        save_creds_at(&path, "10.0.0.2", "22", "deploy", "", None).unwrap();
        // last_active is now B (last saved).
        assert_eq!(records_count(&path), 2);

        clear_active_at(&path);
        // B removed, A survives.
        assert_eq!(records_count(&path), 1, "only the active record is cleared");
        assert!(
            load_for_at(&path, "10.0.0.1", "22", "root").is_some(),
            "A survives"
        );
        assert!(
            load_for_at(&path, "10.0.0.2", "22", "deploy").is_none(),
            "B cleared"
        );

        // Clearing the last record removes the file entirely.
        clear_active_at(&path);
        assert!(!path.exists(), "file removed when store becomes empty");

        let _ = std::fs::remove_file(&path);
    }

    // WR-04 regression: changing the SSH port re-keys the per-host record
    // (host:port:user). Saving under the NEW port must not leave the OLD-port
    // record orphaned — `clear_for_at(old)` removes exactly that record (+ its
    // keyring entry) while leaving every other host's record intact.
    #[test]
    fn clear_for_removes_only_the_targeted_record() {
        let path = temp_store("clear_for");
        // Old-port record for host X, plus an unrelated host Y.
        save_creds_at(&path, "10.0.0.1", "22", "root", "", None).unwrap();
        save_creds_at(&path, "10.0.0.9", "22", "deploy", "", None).unwrap();
        assert_eq!(records_count(&path), 2);

        // Simulate the port change: save the NEW-port record, then clear the OLD.
        save_creds_at(&path, "10.0.0.1", "2222", "root", "", None).unwrap();
        assert_eq!(records_count(&path), 3, "new-port record was added");
        clear_for_at(&path, "10.0.0.1", "22", "root");

        // The orphaned old-port record is gone…
        assert!(
            load_for_at(&path, "10.0.0.1", "22", "root").is_none(),
            "old-port record cleared"
        );
        // …the new-port record survives…
        assert!(
            load_for_at(&path, "10.0.0.1", "2222", "root").is_some(),
            "new-port record survives"
        );
        // …and the unrelated host is untouched.
        assert!(
            load_for_at(&path, "10.0.0.9", "22", "deploy").is_some(),
            "unrelated host untouched"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn clear_for_keeps_last_active_when_it_is_not_the_cleared_record() {
        let path = temp_store("clear_for_active");
        save_creds_at(&path, "10.0.0.1", "22", "root", "", None).unwrap();
        // last_active points at the new-port record (last saved).
        save_creds_at(&path, "10.0.0.1", "2222", "root", "", None).unwrap();
        let active_before = read_store_at(&path)
            .get("last_active")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        clear_for_at(&path, "10.0.0.1", "22", "root");

        let active_after = read_store_at(&path)
            .get("last_active")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        assert_eq!(
            active_before, active_after,
            "active record pointer preserved"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn record_id_matches_keyring_key() {
        // The JSON record id and the keyring entry MUST share identity.
        assert_eq!(
            record_id("h", "22", "u"),
            keyring_key("h", "22", "u"),
            "record_id and keyring_key must stay aligned"
        );
    }

    // ─── SEC-04: keyring_key disambiguation ───────────────────────────
    //
    // The OLD key shape `ssh-{host}:{port}-{user}` is AMBIGUOUS because `-` and
    // `:` both appear INSIDE the field values themselves (IPv6 hosts carry `:`,
    // hyphenated logins carry `-`). Two distinct (host,port,user) triples could
    // therefore serialize to the same string and have one server's SSH password
    // served for another (T-09-SC-3, Information Disclosure). The fix uses `|`
    // plus field tags — `|` is in NEITHER the host whitelist (`validate_ssh_host`:
    // `[a-zA-Z0-9.-:[]]`) NOR the user whitelist (`validate_ssh_user`:
    // `[a-zA-Z0-9._$-]`), so it can never appear in a real field and the mapping
    // from (host,port,user) → key becomes injective.

    #[test]
    fn keyring_key_disambiguates_hyphen_bearing_fields() {
        // Old-shape collision via the `-{user}` hyphen separator: both
        // ("a","22-x","b") and ("a","22","x-b") serialized to `ssh-a:22-x-b`.
        // The new shape keeps each field tagged + `|`-delimited, so they differ.
        assert_ne!(
            keyring_key("a", "22-x", "b"),
            keyring_key("a", "22", "x-b"),
            "hyphen-bearing port/user triples must not collide"
        );
    }

    #[test]
    fn keyring_key_disambiguates_colon_bearing_fields() {
        // Old shape collision via the IPv6 colon: `ssh-fe80::1:22-u` == `ssh-fe80::1:22-u`.
        // ("fe80::1","22","u") and ("fe80",":1:22","u") MUST map to distinct keys.
        assert_ne!(
            keyring_key("fe80::1", "22", "u"),
            keyring_key("fe80", ":1:22", "u"),
            "colon-bearing (IPv6) host/port triples must not collide"
        );
    }
}

#[cfg(test)]
mod saved_access_tests {
    use super::*;
    use crate::commands::vpn::VpnStatus;
    use std::path::PathBuf;

    fn temp_store(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut p = std::env::temp_dir();
        p.push(format!(
            "tt_saved_access_{tag}_{nanos}_{:?}.json",
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    const PROFILE: &str = "[endpoint]\nhostname = \"vpn.example.com\"\naddresses = [\"203.0.113.5:443\"]\npassword = \"p\"\n";

    #[test]
    fn a_saved_record_is_found_by_host_with_any_port_and_user() {
        let path = temp_store("by_host");
        save_creds_at(
            &path,
            "203.0.113.5",
            "2222",
            "deploy",
            "",
            Some("/keys/k.pem".into()),
        )
        .unwrap();
        let found = find_saved_ssh_for_host_at(&path, "203.0.113.5").expect("record");
        assert_eq!(found.host, "203.0.113.5");
        assert_eq!(found.port, 2222);
        assert_eq!(found.ssh_user, "deploy");
        assert_eq!(found.key_path.as_deref(), Some("/keys/k.pem"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_host_match_ignores_case_and_ipv6_brackets() {
        let path = temp_store("case");
        save_creds_at(&path, "Vpn.Example.COM", "22", "root", "", None).unwrap();
        save_creds_at(&path, "2001:db8::7", "22", "root", "", None).unwrap();
        assert!(find_saved_ssh_for_host_at(&path, "vpn.example.com").is_some());
        assert!(find_saved_ssh_for_host_at(&path, "[2001:DB8::7]").is_some());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_unknown_host_or_a_missing_store_gives_none() {
        let path = temp_store("none");
        assert!(
            find_saved_ssh_for_host_at(&path, "203.0.113.5").is_none(),
            "no store file"
        );
        save_creds_at(&path, "198.51.100.9", "22", "root", "", None).unwrap();
        assert!(find_saved_ssh_for_host_at(&path, "203.0.113.5").is_none());
        assert!(find_saved_ssh_for_host_at(&path, "").is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_last_active_record_wins_when_several_match() {
        let path = temp_store("active");
        save_creds_at(&path, "203.0.113.5", "22", "alice", "", None).unwrap();
        save_creds_at(&path, "203.0.113.5", "22", "bob", "", None).unwrap();
        let found = find_saved_ssh_for_host_at(&path, "203.0.113.5").expect("record");
        assert_eq!(found.ssh_user, "bob");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_missing_port_defaults_to_22() {
        let path = temp_store("port");
        save_creds_at(&path, "203.0.113.5", "22", "root", "", None).unwrap();
        let mut store = read_store_at(&path);
        for record in store
            .get_mut("records")
            .and_then(|v| v.as_object_mut())
            .expect("records")
            .values_mut()
        {
            record.as_object_mut().expect("record").remove("port");
        }
        let params = record_to_params(
            store["records"]
                .as_object()
                .unwrap()
                .values()
                .next()
                .unwrap(),
        )
        .expect("params");
        assert_eq!(params.port, 22);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_profile_finds_saved_access_through_any_of_its_hosts() {
        let path = temp_store("profile");
        save_creds_at(&path, "203.0.113.5", "22", "root", "", None).unwrap();
        let by_address = saved_ssh_for_config_at(&path, PROFILE).expect("by address");
        assert_eq!(by_address.host, "203.0.113.5");
        let other = temp_store("profile2");
        save_creds_at(&other, "VPN.example.com", "22", "root", "", None).unwrap();
        let by_name = saved_ssh_for_config_at(&other, PROFILE).expect("by name");
        assert_eq!(by_name.host, "VPN.example.com");
        assert!(
            saved_ssh_for_config_at(&path, "[endpoint]\nhostname = \"x.example.org\"\n").is_none()
        );
        assert!(saved_ssh_for_config_at(&path, "not toml [").is_none());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&other);
    }

    #[test]
    fn the_live_session_uses_a_server_only_when_the_profile_names_it() {
        assert!(session_uses_host(PROFILE, "vpn.example.com"));
        assert!(session_uses_host(PROFILE, "VPN.Example.com"));
        assert!(session_uses_host(PROFILE, "203.0.113.5"));
        assert!(!session_uses_host(PROFILE, "198.51.100.9"));
        assert!(!session_uses_host(PROFILE, ""));
        assert!(!session_uses_host("not toml [", "vpn.example.com"));
    }

    #[test]
    fn only_a_present_or_returning_session_is_live() {
        for live in [
            VpnStatus::Connected,
            VpnStatus::Connecting,
            VpnStatus::Reconnecting,
            VpnStatus::Recovering,
        ] {
            assert!(status_is_live(live), "{live:?}");
        }
        for idle in [
            VpnStatus::Disconnected,
            VpnStatus::Disconnecting,
            VpnStatus::Error,
        ] {
            assert!(!status_is_live(idle), "{idle:?}");
        }
    }
}
