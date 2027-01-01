pub(crate) mod camouflage_site;
pub mod deploy;
pub(crate) mod endpoint_release;
pub(crate) mod login_key;
pub mod pool;
pub mod process;
pub(crate) mod restart;
pub mod sanitize;
pub mod server;
pub(crate) mod vpn_change;

use russh::client;
use russh::ChannelMsg;
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};
use tauri::Emitter;
use tokio::sync::{oneshot, Semaphore};

// Re-export everything that lib.rs uses
pub use deploy::{deploy_server, diagnose_server};
pub use pool::SshPool;
pub use process::{check_process_conflict, kill_existing_process};
pub use server::{
    add_server_user,
    check_server_installation,
    // MtProtoInstallStep is internal-only (emitted via app.emit, not used in signatures)
    detect_bbr_status,
    disable_bbr,
    // Phase 16 — certbot.timer (D-5.3)
    enable_bbr,
    enable_certbot_timer,
    export_config_deeplink,
    export_config_deeplink_advanced,
    fail2ban_ban,
    fail2ban_set_jail_config,
    fail2ban_tail_log,
    fail2ban_unban,
    fetch_server_config,
    firewall_add_rule,
    firewall_delete_rule,
    firewall_tail_log,
    // M-01 — Custom SNI autocomplete
    get_allowed_sni_list,
    get_cert_info,
    get_certbot_timer_status,
    // Phase 15 — vpn.toml bundle reader + raw write (Plan 01). The per-field typed
    // setters (update_listen_address / _log_level / _allow_private / _auth_status /
    // _ping_path / _speedtest_path) were REMOVED — superseded by the generic
    // save_config_file path, zero frontend callers remained.
    get_config_bundle,
    get_security_status,
    get_server_config,
    get_server_geoip,
    install_fail2ban,
    install_firewall,
    mtproto_check_domain,
    mtproto_get_status,
    mtproto_install,
    mtproto_probe_foreign,
    mtproto_reinstall_clean,
    mtproto_replace_foreign,
    mtproto_set_fix,
    // UAT 2026-05-21 — pooled toggle verbs for the new Start/Stop buttons.
    mtproto_start,
    mtproto_stop,
    mtproto_uninstall_alone,
    mtproto_upgrade_alone,
    renew_cert,
    // Phase 17 — Server Benchmark Check.Place (simplified: no parse_signal/BenchmarkProgress)
    run_benchmark,
    // Phase 15.1 — generic per-file config save (REQ-15.0 + 15.7 + 15.8)
    save_config_file,
    server_add_user_advanced,
    // Phase 40 (CONN-11) — read-only IPv6 detection
    server_detect_ipv6,
    server_fetch_endpoint_cert,
    server_get_logs,
    server_get_stats,
    server_get_uptime,
    server_get_user_config,
    server_reboot,
    server_remove_user,
    server_restart_service,
    // Phase 14.1 — advanced user config
    server_rotate_user_password,
    server_start_service,
    server_stop_service,
    server_update_user_config,
    start_fail2ban,
    start_firewall,
    stop_fail2ban,
    stop_firewall,
    uninstall_fail2ban,
    uninstall_server,
    update_config_feature,
    // Phase 15 — hosts.toml allowed_sni mutation (Plan 02, REQ-15.A)
    update_hosts_allowed_sni,
    // Phase 18 — sidecar update flow (Plan 18-05, REQ-18-UPDATE-FLOW-03..07)
    update_sidecar,
    // FIX-NN — server-side TLV persistence
    users_advanced,
    verify_certbot_renewal,
    write_vpn_toml_raw,
    AddUserRequest,
    AllowedSniHost,
    BenchmarkResult,
    EndpointCertInfo,
    JailConfigUpdate,
    // UAT 2026-05-20 — re-export MtProtoStatus so the manual #[tauri::command]
    // for `mtproto_install` in commands/ssh_commands.rs can name its return type.
    MtProtoStatus,
    NewFirewallRule,
    UninstallSelection,
    UserAdvanced,
    UserRule,
};
// Phase 39 (D-05): the install command passes its own options (the plain `mtproto_install`
// keeps the defaults).
pub use server::server_ssh_key::keyring_clear_pem as ssh_key_keyring_clear_pem;
pub(crate) use server::{run_telemt_install, InstallOptions, SecretPolicy};
// Phase 47 (TG-01, TG-02): MTProto, WEB or both.
pub(crate) use server::server_camouflage::acquire_proxy_lock;
pub(crate) use server::server_web_proxy::Kinds;
pub(crate) use server::server_web_proxy_flow::telegram_proxy_set;
// Phase 40 (CONN-11, R-08): the panel switch of an existing server to dual-stack.
pub use server::server_ipv6::server_enable_ipv6;

// ── Server path constants ──
pub const ENDPOINT_DIR: &str = "/opt/trusttunnel";
pub const ENDPOINT_BINARY: &str = "/opt/trusttunnel/trusttunnel_endpoint";
pub const ENDPOINT_CONFIG: &str = "/opt/trusttunnel/vpn.toml";
pub const ENDPOINT_SERVICE: &str = "trusttunnel_endpoint";

/// The start of a command that runs the server's program as root in its own folder; the arguments
/// follow, quoted for the shell of the login. The folder may be closed to that login (the umask of
/// an administrator is enough), so a `cd` in front of `sudo` would fail there.
pub(crate) fn endpoint_command(sudo: &str) -> String {
    format!(
        r#"{sudo}sh -c 'cd "$1" && shift && exec "$@"' sh {ENDPOINT_DIR} ./{ENDPOINT_SERVICE} vpn.toml hosts.toml"#
    )
}

// ─── SSH connection parameters ─────────────────────

#[derive(Clone, Deserialize)]
pub struct SshParams {
    pub host: String,
    pub port: u16,
    pub ssh_user: String,
    pub ssh_password: String,
    pub key_path: Option<String>,
    /// PEM-encoded private key content (alternative to key_path).
    #[serde(default)]
    pub key_data: Option<String>,
    /// EXPLICIT single auth choice from the wizard ("password" | "key"), D-06.
    /// When `Some`, `ssh_connect` attempts ONLY that method — sending BOTH a
    /// password and a key was the root cause of "key rejected even though the
    /// password works" (the backend silently preferred the key). `#[serde(default)]`
    /// keeps every existing internal caller (which never sets it) backward-compatible:
    /// `None` ⇒ the legacy try-key-then-password sequence (Pitfall 2).
    #[serde(default)]
    pub auth_method: Option<String>,
}

/// LS-P4 (D-29): `{:?}` of the connection parameters names only the port, the auth choice and
/// whether each secret is present. The password, the key, the key path (a user path) and the user
/// and host names (typed text) never reach a log through a debug print.
impl std::fmt::Debug for SshParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshParams")
            .field("host", &"***")
            .field("port", &self.port)
            .field("ssh_user", &"***")
            .field("ssh_password_set", &!self.ssh_password.is_empty())
            .field("key_path_set", &self.key_path.is_some())
            .field("key_data_set", &self.key_data.is_some())
            .field("auth_method", &self.auth_method)
            .finish()
    }
}

impl SshParams {
    /// A connection with no app window. An unknown server key is rejected here (E-17 / H2): there
    /// is no user to ask, so nothing can be pinned.
    pub async fn connect(&self) -> Result<client::Handle<SshHandler>, String> {
        ssh_connect(
            &self.host,
            self.port,
            &self.ssh_user,
            &self.ssh_password,
            self.key_path.as_deref(),
            self.key_data.as_deref(),
            self.auth_method.as_deref(),
            None,
        )
        .await
    }

    pub async fn connect_with_app(
        &self,
        app: tauri::AppHandle,
    ) -> Result<client::Handle<SshHandler>, String> {
        ssh_connect(
            &self.host,
            self.port,
            &self.ssh_user,
            &self.ssh_password,
            self.key_path.as_deref(),
            self.key_data.as_deref(),
            self.auth_method.as_deref(),
            Some(app),
        )
        .await
    }
}

// ─── Single-auth-method decision (D-06 root fix) ───
//
// The PURE decision of which auth method `ssh_connect` should attempt, factored
// out so the D-06 fix is unit-testable WITHOUT a live SSH server (the live
// `authenticate_*` calls need a server; the DECISION does not). What a refusal
// means is decided by `judge_login`, from the methods the server still takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthAttempt {
    /// Attempt publickey ONLY (from key_path or key_data) — never fall through.
    KeyOnly,
    /// Attempt password ONLY — never try the key.
    PasswordOnly,
    /// Legacy back-compat: try key (path/data) then password in sequence.
    /// Used by every internal (non-wizard) caller that passes no auth_method.
    LegacySequence,
}

/// Pure decision helper: given the explicit `auth_method` (if any) and which
/// credentials are present, decide what `ssh_connect` attempts. The wizard always
/// passes `Some("password")` / `Some("key")` so exactly one method crosses the
/// boundary (D-06); internal callers pass `None` and keep the legacy sequence.
pub fn auth_plan(auth_method: Option<&str>, _has_key: bool, _has_password: bool) -> AuthAttempt {
    match auth_method {
        Some("key") => AuthAttempt::KeyOnly,
        Some("password") => AuthAttempt::PasswordOnly,
        _ => AuthAttempt::LegacySequence,
    }
}

/// The server takes no password at all, only a key.
const PASSWORD_LOGIN_OFF: &str = "SSH_PASSWORD_LOGIN_OFF";
/// The server took this login and wants another one on top: a key and a password together.
const ANOTHER_LOGIN_REQUIRED: &str = "SSH_ANOTHER_LOGIN_REQUIRED";

/// What the answer to one login means. `refused` is the code for a login that the server takes in
/// general and refused this time.
fn judge_login(
    answer: russh::client::AuthResult,
    tried: russh::MethodKind,
    refused: &str,
) -> Result<(), String> {
    use russh::{client::AuthResult, MethodKind};
    let (left, one_of_several) = match answer {
        AuthResult::Success => return Ok(()),
        AuthResult::Failure {
            remaining_methods,
            partial_success,
        } => (remaining_methods, partial_success),
    };
    if one_of_several {
        return Err(ANOTHER_LOGIN_REQUIRED.into());
    }
    // A server that asks for the password in a dialog of its own takes passwords too.
    let takes_passwords =
        left.contains(&MethodKind::Password) || left.contains(&MethodKind::KeyboardInteractive);
    let only_keys = left.contains(&MethodKind::PublicKey) && !takes_passwords;
    if tried == MethodKind::Password && only_keys {
        return Err(PASSWORD_LOGIN_OFF.into());
    }
    Err(refused.into())
}

// ─── The application's data root ──────────────────────────────────────────────
//
// WHERE THE DATA LIVES
//   `user_data_dir()` resolves to `%LOCALAPPDATA%\TrustTunnel Client Pro` — the per-user folder
//   named after the product. Every runtime artifact lives there: the client `.toml` configs,
//   `configs.json`, `ssh_credentials.json`, `known_hosts.json`, the routing rules, the geodata,
//   the logs and the WebView2 profile.
//
// THE ROOT IS NAMED, NOT DERIVED — AND THAT IS A CONFIDENTIALITY REQUIREMENT
//   The folder is spelled out: not built from `CARGO_PKG_NAME`, and above all not taken from the
//   executable's own location. `resolve_data_root` is still HANDED the executable and
//   deliberately IGNORES it (see its doc comment below for why the parameter survives).
//
//   The reason is an ACL, measured rather than assumed:
//
//       C:\Program Files
//         S-1-5-32-545 (BUILTIN\Users) | ReadAndExecute, Synchronize | Allow | inherit=None
//         S-1-5-32-545 (BUILTIN\Users) | 0xA0000000 (GENERIC_READ|GENERIC_EXECUTE)
//                                      | Allow | inherit=ContainerInherit, ObjectInherit
//                                              propagate=InheritOnly
//       %LOCALAPPDATA%
//         no S-1-5-32-545 ACE at all
//
//   Phase 32 moved the INSTALL into `Program Files` (`installMode: perMachine`, D-03). The second
//   ACE above is inherit-only over BOTH child containers and child objects, so a data root
//   derived from the executable now falls inside that inheritance — and the plaintext
//   `ssh_credentials.json` would be readable by every account on the machine. A rule that follows
//   the binary cannot be used once the binary lives somewhere the data must not.
//
//   The users' files did not have to move for this, which is the whole reason it was affordable:
//   the pre-32 install directory and the data root are THE SAME PATH, so the binaries left the
//   folder and the data stayed exactly where it was (D-05).
//
// WHY IT IS *NOT* A SEPARATE `%LOCALAPPDATA%\TrustTunnel\ClientPro`
//   Phase 30.1 plan 08 moved it there. The move was REVERTED on 2026-08-28. Two independent
//   reasons, and the first alone is sufficient:
//
//   1. THE DECISION, and it is final. The folder a user finds under `%LOCALAPPDATA%`
//      must carry the product's own name — «TrustTunnel Client Pro», one folder — not an
//      invented vendor\edition pair. That is a product call, not an engineering trade. Do not
//      reintroduce the split, and do not keep half of it "just in case".
//
//   2. THE MOVE SHIPPED A REGRESSION on a real Windows install. `configs.json` stores each server
//      as an ABSOLUTE path. The first-launch migration copied that file as an opaque blob
//      without rewriting the paths inside it, so all five entries still pointed at the old
//      root. The path-confinement guard — which follows THIS helper by construction, see
//      `user_data_dir` below — then refused every one of them and «Подключить» did nothing, in
//      silence. The same migration also copied the `.toml` files, which the folder-as-truth
//      reconciler adopted as brand-new servers: ten manifest rows for five real servers, of
//      which the UI showed the dead twin. Diagnosed in full, 33 verified findings, in
//      `.planning/milestones/v3.0-phases/30.1-*/30.1-REGRESSION.md`.
//
//      THE STANDING RULE THAT REGRESSION LEFT BEHIND, and it outlived the revert: any change to
//      this helper's answer must bring the DATA with it and REWRITE the absolute paths inside
//      `configs.json` rather than copy the file. Phase 32 escaped that cost only because its old
//      and new answers name the same directory — it was a rule change, not a migration. A future
//      change without that property inherits the entire defect, so it is recorded here rather
//      than rediscovered in production.

// RECORDED LIMITATION — WHOSE local-app-data location? (32-FIX-03)
//
// The rule below says «the product folder under the per-user application-data location». It does
// not say WHICH user, and on one configuration that is not the person using the app.
//
// The manifest is `requireAdministrator` (`trusttunnel.exe.manifest`, embedded by `build.rs`).
// Under OVER-THE-SHOULDER UAC on a standard-user machine — the person at the keyboard is not an
// administrator and somebody else supplies the credentials — Windows runs this process as the
// SUPPLYING ADMINISTRATOR, with that administrator's profile and environment. So `LOCALAPPDATA`
// names the administrator's folder, `data_adoption.rs`'s HKCU lookup reads the administrator's
// hive, and `task_scheduler::current_user_id` (32-FIX-01) reads the administrator's SID off the
// process token. Three answers, one substituted identity.
//
// BEFORE PHASE 32 THIS COULD NOT HAPPEN: the data root was one fixed absolute path, identical for
// every account. The relocation is what introduced the question.
//
// IT IS INVISIBLE ON A MACHINE WHERE THE USER IS A LOCAL ADMINISTRATOR — split-token elevation
// keeps the same SID, the same `%LOCALAPPDATA%` and the same `HKCU` — which is why no gate here
// catches it and why it is written down instead. Blast radius, named rather than gestured at:
//   1. the user's servers, passwords and settings live in the administrator's profile;
//   2. a DIFFERENT elevating administrator next time is a different root — «my servers vanished»;
//   3. the logon task fires at the administrator's logon, so the switch promises a startup that
//      will not happen — the exact defect this phase existed to fix, in the one case it cannot
//      see;
//   4. first-launch adoption repeats per elevating administrator (its marker is per-profile too).
//
// WHY THIS IS RECORDED AND NOT «FIXED». Every way to identify the real interactive user from an
// elevated process is the heuristic `32-CONTEXT.md` D-08 rejected — and D-08's ground, «a
// heuristic adjacent to a data-destroying step is not a fix», is STRONGER here, not weaker: the
// data root sits next to `data_adoption`, which copies and rolls back the credential store, and a
// wrong answer is not «slightly off», it is that same «my servers vanished». D-08 was about the
// INSTALLER, and its answer was D-07 — adoption inside the app, «the only mechanism that runs as
// the real user BY CONSTRUCTION». Over-the-shoulder elevation is the single case where that «by
// construction» is false. The discovery is therefore not that the heuristic became acceptable; it
// is that D-07's premise is narrower than it was written.
//
// WHAT WOULD ACTUALLY CLOSE IT (backlog, not here): drop `requireAdministrator` from the manifest
// and elevate only the operations that need it, so the process always runs as the real user and
// the question disappears instead of being guessed at. That is real work — the VPN core spawn,
// the WinTUN adapter and the route edits all depend on those rights today.
//
// Full record, with the ACL measurements: `memory/security-posture.md`, «повышение через плечо».
// Made diagnosable rather than merely written down: `diagnostics.rs::data_root_report` prints the
// process account beside the resolved root.

/// The folder the user's data lives in, under the local-app-data location.
///
/// Spelled out rather than derived from `CARGO_PKG_NAME` (`trusttunnel`) or from the executable's
/// file name, because it must match the NSIS `PRODUCTNAME` define — `tauri.conf.json`'s
/// `productName`, "TrustTunnel Client Pro" — which is what the pre-32 install directory was named
/// and therefore where existing users' files already are. A derived name that differed by one
/// character would present as an empty server list with every `.toml` still on disk.
///
/// Stable because the application version is frozen and the product name with it. Light's mirror
/// will carry "TrustTunnel Client Light" here; the two editions must never share a data root.
pub(crate) const PRODUCT_DATA_FOLDER: &str = "TrustTunnel Client Pro";

/// Where the data root was resolved FROM. Reported by diagnostics so the answer a running app is
/// actually using is nameable rather than inferred.
///
/// The variant IS the diagnostic. That is why phase 32 added a new one rather than reusing
/// `ExecutableDir` for the new source: a machine that answered from the local-app-data location
/// and a machine that answered from beside the executable are in genuinely different states, and
/// a diagnostics bundle that spelled both the same way could not tell them apart.
///
/// **There is exactly one production variant, and that is the point** (32-FIX-03). A failed
/// lookup no longer has an origin because it no longer has a path — see [`DataRootRefusal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataRootOrigin {
    /// `%LOCALAPPDATA%\TrustTunnel Client Pro` — the expected answer on every install.
    LocalAppData,
    //
    // `WorkingDirFallback` USED TO LIVE HERE and was DELETED by 32-FIX-03, deliberately, rather
    // than left as a variant nothing constructs. It named «the process working directory, because
    // the local-app-data location could not be resolved» — a state that can no longer exist,
    // because that answer is now a [`DataRootRefusal`] instead of a path. The variant is gone so
    // the degraded root is unrepresentable by TYPE rather than forbidden by comment: a future
    // edit cannot re-introduce the fallback without also re-introducing a name for it, and the
    // absence of the name is where the reader asks why.
    //
    /// A test override. Only reachable under `cfg(test)`.
    #[cfg(test)]
    TestOverride,
}

/// Why the data root could not be resolved — the one answer that must NEVER be a path.
///
/// A failure gets its own vocabulary rather than a degraded path, for the reason the phase-32
/// adversarial probe measured rather than guessed: with `LOCALAPPDATA` and `USERPROFILE` unset,
/// the rule answered a RELATIVE `"."`, and this phase's own logon Scheduled Task sets the process
/// working directory to the INSTALL directory. So on that branch the app wrote the plaintext
/// credential store, the known hosts and the routing rules into `Program Files` — where, by the
/// ACL measured in the module comment above, every account on the machine can read them. The
/// path-confinement guard canonicalized the same relative root and followed the data there, so it
/// defended the wrong directory instead of catching the move.
///
/// That is precisely the trade `30.1-*/deferred-items.md` § item 6 forbids: «relocating the
/// install without also moving the data converts a local-elevation fix into a credential-
/// disclosure regression». This phase performed the relocation; the degraded branch quietly
/// undid it. Refusing is strictly better than starting: an application that does not start is a
/// visible, reversible failure, and silently writing secrets into a world-readable directory is
/// neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataRootRefusal {
    /// Neither `LOCALAPPDATA` nor `USERPROFILE` named a location at all.
    LocalAppDataUnresolvable,
    /// One of them answered, but with something that is not an ABSOLUTE path.
    ///
    /// A separate arm because it is a separate hazard and the `None` check alone does not cover
    /// it. The variables are inherited and whatever launched this process chooses them, so
    /// `LOCALAPPDATA=.`, `LOCALAPPDATA=\Users\bob\AppData\Local` (rooted, but on whichever drive
    /// happens to be current) and `LOCALAPPDATA=C:AppData` (drive-relative, resolved against the
    /// current directory on C:) all reach the same destination as the `None` branch — a data root
    /// that moves with the working directory — while passing an `is_some()` test.
    LocalAppDataNotAbsolute,
}

/// What the user is told when the data root cannot be resolved.
///
/// A pure function, compiled in both builds, so the one message a user will ever see for this
/// failure is assertable — [`refuse_to_start`] itself ends the process and cannot be unit-tested.
///
/// **D-29.** It carries no path and no file name: not the credential store's, not the data root's
/// (there is none — that is the failure), not the working directory it would otherwise have
/// degraded to. The cause is named by ENVIRONMENT VARIABLE NAME, which is public knowledge and
/// cannot echo anything the user typed.
pub(crate) fn refusal_message(why: DataRootRefusal) -> String {
    let cause = match why {
        DataRootRefusal::LocalAppDataUnresolvable => {
            "Windows не сообщил, где находится личная папка пользователя — переменные \
             LOCALAPPDATA и USERPROFILE пусты."
        }
        DataRootRefusal::LocalAppDataNotAbsolute => {
            "Windows сообщил расположение личной папки пользователя не полным путём — \
             переменные LOCALAPPDATA и USERPROFILE указывают не на абсолютный путь."
        }
    };
    format!(
        "Не удалось определить папку для данных программы.\n\n{cause}\n\nПрограмма не будет \
         запущена. Иначе она сохранила бы ваши серверы, пароли и настройки рядом с собой — в \
         папке, которую могут прочитать все учётные записи этого компьютера."
    )
}

/// Refuse to start, having told the user why, because there is nowhere safe to keep the data.
///
/// **Why refusing beats every alternative.** Continuing would write the plaintext credential
/// store into the process working directory, which under this phase's own logon Scheduled Task is
/// the install directory under `Program Files`. Degrading to some other absolute fallback would
/// be the same silent substitution wearing a tidier hat — the user's servers would appear to have
/// vanished, with no error anywhere, which is the exact failure mode the `DataRootOrigin`
/// diagnostics were added to make explicable.
///
/// The message goes to a native message box rather than to `app.log`, and that is forced rather
/// than chosen: the log file itself lives under the data root, so at this point there is nowhere
/// to write it. `MessageBoxW` costs no new dependency — `windows-sys` already carries
/// `Win32_UI_WindowsAndMessaging` for the icon extraction in `processes.rs`.
///
/// Unreachable in a test build (`cfg(not(test))`), which is deliberate: a unit test that reached
/// it would take the whole test binary down with it.
#[cfg(not(test))]
fn refuse_to_start(why: DataRootRefusal) -> ! {
    let text = refusal_message(why);
    eprintln!("[data-root] {text}");

    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND,
        };
        let wide = |s: &str| {
            s.encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<u16>>()
        };
        let body = wide(&text);
        let caption = wide("TrustTunnel Client Pro");
        MessageBoxW(
            std::ptr::null_mut(),
            body.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }

    std::process::exit(1);
}

/// The local-app-data location for the CURRENT user, or `None` if the environment will not say.
///
/// `USERPROFILE\AppData\Local` is tried second because `LOCALAPPDATA` is absent in a few real
/// contexts — a service account's minimal environment, some CI containers — while `USERPROFILE`
/// survives them. Both are read rather than resolved through `SHGetKnownFolderPath` because this
/// stays a pure-enough rule with no FFI, and because the two answers agree on every desktop
/// Windows install; the degraded origin below covers the case where neither answers.
fn local_app_data_dir() -> Option<std::path::PathBuf> {
    if let Some(v) = std::env::var_os("LOCALAPPDATA") {
        if !v.is_empty() {
            return Some(std::path::PathBuf::from(v));
        }
    }
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(|v| std::path::PathBuf::from(v).join("AppData").join("Local"))
}

/// The rule itself, with the one lookup that can fail hoisted into the caller's hands.
///
/// Separated from [`resolve_data_root`] so the REFUSING branches are assertable WITHOUT mutating
/// the process environment: forcing `LOCALAPPDATA` to be absent would mean `std::env::set_var`,
/// which races every other test in the binary and is `unsafe` from Rust 2024 for that exact
/// reason. Handing this function its input directly states the same fact with no shared state —
/// and, for this module above all, resolves no real data root while doing so.
///
/// **Every `Ok` answer is an ABSOLUTE path, and that is the contract 32-FIX-03 added.** The rule
/// used to hand back `"."` when the environment said nothing; under this phase's logon Scheduled
/// Task the process working directory is the install directory, so that answer wrote the
/// plaintext credential store into `Program Files`. Both refusal arms exist because both reach
/// that destination — one by saying nothing, one by saying something relative.
fn data_root_from(
    local_app_data: Option<std::path::PathBuf>,
) -> Result<(std::path::PathBuf, DataRootOrigin), DataRootRefusal> {
    let dir = local_app_data.ok_or(DataRootRefusal::LocalAppDataUnresolvable)?;

    // The second arm, and it is not the same check twice. `Path::is_absolute` on Windows requires
    // BOTH a prefix and a root, so it rejects the three shapes an `is_some()` test waves through:
    // a plainly relative value, a rooted-but-driveless `\Users\...` (which lands on whichever
    // drive is current) and a drive-relative `C:AppData` (which lands on the current directory of
    // C:). All three move with the working directory exactly as `"."` did.
    if !dir.is_absolute() {
        return Err(DataRootRefusal::LocalAppDataNotAbsolute);
    }

    Ok((dir.join(PRODUCT_DATA_FOLDER), DataRootOrigin::LocalAppData))
}

/// The resolution rule: where does the user's data go?
///
/// **The data root is NAMED, not derived.** It is `%LOCALAPPDATA%\TrustTunnel Client Pro`, and
/// the executable's own location has no say in it. Before phase 32 this function answered the
/// executable's parent directory, which was the same folder — the install itself lived under
/// `%LOCALAPPDATA%`. The install moves to Program Files with `installMode: perMachine`, and that
/// directory's ACL grants `BUILTIN\Users` read by inheritance over both child containers and
/// child objects (measured; see the module comment above). A data root left beside the executable
/// there would put the plaintext `ssh_credentials.json` where every account on the machine can
/// read it. Hence the rule changes in the same commit as the install-mode flip, never separately.
///
/// **The user's files do not move.** The pre-32 install directory and the new data root are the
/// same path — `%LOCALAPPDATA%\TrustTunnel Client Pro` — so on an existing machine the binaries
/// leave the folder and the data stays exactly where it is. That identity is D-05 and it is what
/// makes this a rule change rather than a migration.
///
/// Split out from [`user_data_dir_with_origin`] for one reason — the production branch of that
/// function is `cfg(not(test))`, so a unit test cannot reach it. This helper is compiled in
/// both builds, so the rule is directly assertable instead of being taken on trust. It does
/// no filesystem I/O; creating the directory is the caller's job.
///
/// `pub(crate)` for one further reason: `lifecycle.rs` asserts that the data root and the pid
/// directory are NOT the same place, which is the invariant refusing the pre-32 identity. That
/// assertion has to be able to call this from outside the module.
///
/// **The parameter is retained although the answer no longer depends on it.** It is what lets
/// that invariant test say «given THIS executable, the data root is not its directory» — a
/// function that did not accept an executable could not express the negative at all, and the
/// negative is the whole point. It also keeps every call site compiling unchanged.
pub(crate) fn resolve_data_root(
    _exe: Option<std::path::PathBuf>,
) -> Result<(std::path::PathBuf, DataRootOrigin), DataRootRefusal> {
    data_root_from(local_app_data_dir())
}

/// Resolve the data root and report which source answered.
///
/// Kept separate from [`user_data_dir`] so diagnostics can report a degraded origin without
/// re-deriving it.
pub fn user_data_dir_with_origin() -> (std::path::PathBuf, DataRootOrigin) {
    #[cfg(test)]
    {
        // Test isolation, and the reason it is `cfg(test)`-gated rather than a plain env read:
        // an environment variable that redirects where the app keeps its SSH credentials is an
        // injection surface, and this binary runs elevated (`requireAdministrator`). Gating it
        // to the test build removes the question entirely — the production binary contains no
        // such branch.
        //
        // The DEFAULT under test is a per-process temp directory, not whatever the production
        // rule would answer. Under `cargo test --lib` the executable is the test binary, so the
        // production rule points at `target/debug/deps` — shared by every test in the run, and
        // the same directory on a second concurrent `cargo test`. Tests that write configs and
        // credential files would collide there; worse, a test binary ever run from an INSTALL
        // directory would write into the user's live data. The sandbox removes both.
        if let Ok(o) = std::env::var("TT_DATA_DIR_OVERRIDE") {
            if !o.is_empty() {
                return (
                    ensure_dir(std::path::PathBuf::from(o)),
                    DataRootOrigin::TestOverride,
                );
            }
        }
        let sandbox = std::env::temp_dir().join(format!("tt-test-data-{}", std::process::id()));
        (ensure_dir(sandbox), DataRootOrigin::TestOverride)
    }

    #[cfg(not(test))]
    {
        // The executable is still handed in although the rule no longer reads it — see
        // `resolve_data_root`'s doc comment for why the parameter is kept. Passing what
        // production actually has keeps this call identical in shape to the one the tests
        // exercise, so there is no untested spelling of the production path.
        //
        // The refusal is REACHED HERE and nowhere else, which is what makes it the whole
        // application's answer rather than one call site's: every artifact goes through
        // `user_data_dir()`, and `main()`'s FIRST statement is `init_data_root_early()`, whose
        // first act is to call it. So the refusal happens before Tauri, before WebView2, before
        // logging — before anything has written a byte.
        match resolve_data_root(std::env::current_exe().ok()) {
            Ok((root, origin)) => (ensure_dir(root), origin),
            Err(why) => refuse_to_start(why),
        }
    }
}

/// Create the root if it is missing and hand back the same path either way.
///
/// Best-effort on purpose: a caller that genuinely needs the directory (every writer) reports
/// its own error with far better context than a path helper could. What this buys is that the
/// directory EXISTS by the time the first writer runs — `save_sidecar_pid` uses a bare
/// `fs::write`, and `std::fs::canonicalize` (which every path-confinement root goes through)
/// fails outright on a missing directory, which would silently widen the guard to its
/// un-canonicalized fallback.
fn ensure_dir(p: std::path::PathBuf) -> std::path::PathBuf {
    let _ = std::fs::create_dir_all(&p);
    p
}

/// The application's data root. Every artifact the app writes at runtime lives here.
///
/// This is the single funnel: ~40 call sites and, critically, EVERY path-confinement root
/// (`commands/paths.rs`, `commands/config.rs`) derives from it, so the guards follow the data
/// automatically. That coupling is load-bearing IN BOTH DIRECTIONS, which is the lesson plan
/// 08 paid for: a guard left pointing at the old root refuses every config the app just wrote,
/// and DATA left pointing at the old root is refused by a guard that correctly moved. Whenever
/// this helper's answer changes, the data must be brought with it.
///
/// Phase 32 is the case where that cost nothing: the answer changed from «the executable's own
/// directory» to «`%LOCALAPPDATA%\TrustTunnel Client Pro`», and on every existing machine those
/// are the SAME path — the install lived there. The rule moved; the files did not (D-05).
///
/// **Do not add a second accessor beside this one**, not even "just for the migration". The
/// funnel is what makes the guards follow the data by construction; a parallel lookup is how
/// half the crate ends up pointing at the old root with nothing to catch it.
///
/// The read-only shipped resources (the sidecar binary, `wintun.dll`, the vcruntime DLLs) are
/// resolved separately even though they land in the same place today; see
/// `commands/vpn.rs::own_sidecar_path`, which resolves them from the executable directly
/// because it must stay byte-identical to what the spawner computes.
pub fn user_data_dir() -> std::path::PathBuf {
    user_data_dir_with_origin().0
}

// ── TOFU Host Key Verification ───────────────────

/// The one fingerprint question waiting for the user, with the key it is about (H1).
///
/// There is a single global slot, so the answer has to say WHICH question it answers: a stale
/// answer to a dialog that already timed out, or to a second server asked about at about the same
/// time, must not decide the pending one. The entry therefore carries the host and the
/// fingerprint the user was shown, and `answer_pending` applies an answer only when both match.
struct PendingVerify {
    host: String,
    fingerprint: String,
    /// Everybody who waits for this answer (see [`set_pending`]).
    answers: Vec<oneshot::Sender<bool>>,
}

impl PendingVerify {
    fn is_about(&self, host: &str, fingerprint: &str) -> bool {
        self.host == host && self.fingerprint == fingerprint
    }
}

static PENDING_HOST_VERIFY: StdMutex<Option<PendingVerify>> = StdMutex::new(None);

/// The slot, also after a panic in a thread that held it (WR-05): `.unwrap()` would then take the
/// whole app down on the next answer.
fn pending_question() -> std::sync::MutexGuard<'static, Option<PendingVerify>> {
    PENDING_HOST_VERIFY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Puts a question into the slot. Returns where its answer arrives, and whether a window has to
/// open for it.
///
/// The same question from another connect joins the one on the screen, and one answer is good for
/// both: at the start of the app the panel and the update check connect to the saved server at the
/// same moment, and the first of them was refused before the user had read anything. A different
/// question that still waits there is dropped with its senders, which makes its `check_server_key`
/// see a closed channel and reject.
fn set_pending(
    slot: &mut Option<PendingVerify>,
    host: &str,
    fingerprint: &str,
) -> (oneshot::Receiver<bool>, bool) {
    let (tx, rx) = oneshot::channel();
    match slot {
        Some(entry) if entry.is_about(host, fingerprint) => {
            entry.answers.push(tx);
            (rx, false)
        }
        _ => {
            *slot = Some(PendingVerify {
                host: host.to_string(),
                fingerprint: fingerprint.to_string(),
                answers: vec![tx],
            });
            (rx, true)
        }
    }
}

/// Takes a question nobody answered in time out of the slot, with everybody who joined it: its
/// window closes now. A newer question stays.
fn expire_pending(slot: &mut Option<PendingVerify>, host: &str, fingerprint: &str) {
    if slot
        .as_ref()
        .is_some_and(|entry| entry.is_about(host, fingerprint))
    {
        *slot = None;
    }
}

/// Delivers `accepted` to the pending question when `host` and `fingerprint` are the ones it
/// asked about, and reports whether it did. A mismatch changes nothing: the pending question
/// stays, and if nobody answers it the check times out and rejects. The values are public, so a
/// plain comparison is enough.
fn answer_pending(
    slot: &mut Option<PendingVerify>,
    accepted: bool,
    host: &str,
    fingerprint: &str,
) -> bool {
    match slot.take() {
        Some(entry) if entry.is_about(host, fingerprint) => {
            for waiting in entry.answers {
                let _ = waiting.send(accepted);
            }
            true
        }
        other => {
            *slot = other;
            false
        }
    }
}

#[derive(Clone, serde::Serialize)]
struct HostKeyVerifyPayload {
    host: String,
    fingerprint: String,
}

// ─── Event Payloads ────────────────────────────────

// #22 (06-uat) per-run generation stamp. The deploy-step / deploy-log events carry
// NO information about WHICH install run produced them, so the frontend listener could
// not distinguish a late/buffered event from a just-cancelled run from a fresh run's
// own event. After cancel→re-install that bled the old run's step rows into the new
// run's progress map (two yellow steps at once, a stale green/skipped row). The fix
// stamps every deploy event with the CURRENT run's opId; the frontend captures the
// opId it passed to deploy_server / fetch_server_config and drops any event whose opId
// does not match — so cross-run bleed is structurally impossible.
//
// CURRENT_DEPLOY_OP_ID holds the opId of the run that is allowed to emit right now.
// deploy_server / fetch_server_config STORE their op_id here at entry (before the first
// emit_step), and emit_step / emit_log READ it when building the payload. This is safe
// against a stale-run overwrite because the frontend is single-flight (the no-overlap
// guard in handleDeploy means only one deploy command runs at a time) AND cancel awaits
// uninstall_server, which kills the old deploy's server-side process group BEFORE the
// new run starts — so the old emitter is dead before the new run sets this value. A
// value of 0 means "unstamped" (no deploy run has set it, or a legacy caller that did
// not pass an opId); the frontend treats 0 as "accept" so existing flows are unchanged.
pub static CURRENT_DEPLOY_OP_ID: AtomicU64 = AtomicU64::new(0);

/// Set the active deploy generation so subsequent emit_step / emit_log events are
/// stamped with this run's opId. Called once at the top of deploy_server /
/// fetch_server_config, before any event is emitted.
pub(crate) fn set_deploy_op_id(op_id: u64) {
    CURRENT_DEPLOY_OP_ID.store(op_id, Ordering::SeqCst);
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployStepPayload {
    pub step: String,
    pub status: String,
    pub message: String,
    // #22: the run generation this event belongs to (0 = unstamped; see CURRENT_DEPLOY_OP_ID).
    pub op_id: u64,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployLogPayload {
    pub message: String,
    pub level: String,
    // #22: the run generation this event belongs to (0 = unstamped; see CURRENT_DEPLOY_OP_ID).
    pub op_id: u64,
}

// ─── Endpoint Settings (from GUI wizard) ───────────

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointSettings {
    pub listen_address: String,
    pub vpn_username: String,
    pub vpn_password: String,
    pub cert_type: String,
    pub domain: String,
    // DC-01: the `client_name` field was REMOVED — nothing read it. The client config
    // filename is derived from `vpn_username` via client_config_filename(&vpn_username).
    // Serde has no deny_unknown_fields, so a frontend still sending `clientName` is
    // harmlessly ignored.
    #[serde(default)]
    pub email: String,
    // 06-uat install-wizard slimming: the ICMP and IPv6 toggles were HIDDEN in the
    // wizard (rarely useful for a non-technical operator) but their feature stays ON.
    // Their `icmp_enable` / `ipv6_available` EndpointSettings fields were REMOVED — the
    // safe ON defaults are now hard-coded as the constants ICMP_ENABLE_DEFAULT /
    // IPV6_AVAILABLE_DEFAULT in deploy.rs's build_intended_vpn_toml + build_configure_commands,
    // so the written vpn.toml ([icmp] section + ipv6_available = true) is unchanged. The
    // Metrics (Prometheus), SOCKS5 upstream and Allow-private-network settings were
    // REMOVED from the wizard entirely (UI + state + validators + their fields here);
    // allow_private_network_connections is now hard-coded `false` in build_intended_vpn_toml.
    #[serde(default)]
    pub cert_chain_path: String,
    #[serde(default)]
    pub cert_key_path: String,
    // D-10 (06-09): the auth-failure code chooser (top-level, default 407), value-constrained by
    // the EXISTING sanitize::validate_auth_status_code (no duplicate validator). Schema-exact per
    // CONFIGURATION.md at the pinned release (`endpoint_release::OFFICIAL_VERSION`), where the
    // accepted set is 403|404|405|407. The install wizard offers 404/403/405/407
    // for `non_connect_auth_failure_status_code` below, while this CONNECT code stays fixed at 407.
    #[serde(default = "default_407")]
    pub auth_failure_status_code: u16,
    // CAM-01: the answer for requests without valid credentials that are NOT VPN CONNECTs
    // (browsers, scanners). Optional so older callers and exported configs keep working; when
    // absent no line is written. The CONNECT code above stays 407 so the core still reports a
    // wrong VPN password (it raises the auth error only on 407). Whitelist-validated by the
    // same validate_auth_status_code.
    #[serde(default)]
    pub non_connect_auth_failure_status_code: Option<u16>,
    // Site camouflage: the old reverse-proxy fields (reverse_proxy_enable, reverse_proxy_auto,
    // reverse_proxy_address, reverse_proxy_path_mask, reverse_proxy_h3_compat) are gone for good.
    // The current mechanism (Phase 39) and the install's own site step (`camouflage_enabled`
    // below) are described in the SITE CAMOUFLAGE record at the top of `ssh/deploy.rs`.
    // build_intended_vpn_toml never emits a `[reverse_proxy]` section. Serde has no
    // deny_unknown_fields, so a frontend still sending the old `reverseProxy*` keys is harmlessly
    // ignored.
    // Best-effort GeoIP country code (serde camelCase → JS key `countryCode`) used ONLY
    // to brand the LOCAL client-config filename `[<CC>_]TrustTunnel_<login>.toml` in
    // deploy_export_config, matching the Save-As dialog default. Optional/unvalidated
    // here on purpose: client_config_filename only accepts an exactly-two-ASCII-letter
    // value and ignores anything else, so a junk/None value never reaches the path.
    #[serde(default)]
    pub country_code: Option<String>,
    // WIZARD-06 / D-01: install-time server-hardening toggles, default ON. These are the
    // recommended secure baseline (ufw + fail2ban), so a legacy/omitting payload must STILL
    // provision them — hence `#[serde(default = "default_true")]`, not bare `#[serde(default)]`
    // (which would default a missing key to `false` and silently skip hardening).
    //
    // SAFETY-01 rationale (RESEARCH Pitfall 2): these are `bool` — they cannot carry shell
    // metacharacters and only GATE a call, so they add NO new SSH-reaching string surface and
    // need NO new `sanitize.rs` validator. The only string reaching the firewall command is
    // `params.port: u16`, already typed and validated at the `ssh_connect` chokepoint.
    #[serde(default = "default_true")]
    pub enable_firewall: bool,
    #[serde(default = "default_true")]
    pub enable_fail2ban: bool,
    // Phase 39 / D-14: the wizard's «show a site to strangers» choice. Default OFF so an older
    // payload installs exactly as before. It only GATES a call (a bool carries no shell text),
    // and the deploy honours it for a Let's Encrypt install with a domain only (D-25).
    #[serde(default)]
    pub camouflage_enabled: bool,
}

fn default_407() -> u16 {
    407
}
fn default_true() -> bool {
    true
}

// ─── Known Hosts (TOFU) ───────────────────────────

const KNOWN_HOSTS_FILE: &str = "known_hosts.json";

/// The stable code for a pin store that cannot be trusted as it stands: it is present but cannot
/// be read or parsed, its folder cannot be made safe, or a new pin cannot be written. The frontend
/// maps it to a sentence (E-16).
const KNOWN_HOSTS_UNREADABLE: &str = "SSH_KNOWN_HOSTS_UNREADABLE";

type KnownHosts = std::collections::HashMap<String, String>;

/// One reader-and-writer of the pin store at a time: two connects that waited for the same answer
/// pin at the same moment, and then one change could undo the other or fail on the file.
static PIN_STORE_LOCK: StdMutex<()> = StdMutex::new(());

fn lock_pin_store() -> std::sync::MutexGuard<'static, ()> {
    PIN_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where the pinned keys live: next to this account's secrets in the protected tree (SEC-BIND-01).
/// A saved password goes to every server whose key matches its pin, so whoever can write the pins
/// can have it sent to a server of their own.
fn known_hosts_path() -> Result<std::path::PathBuf, &'static str> {
    let dir = crate::protected_dir::secrets_dir().map_err(|_| KNOWN_HOSTS_UNREADABLE)?;
    pin_store_in(
        &dir,
        &user_data_dir().join(KNOWN_HOSTS_FILE),
        crate::data_adoption::first_launch_offer_pending,
    )
}

/// Builds up to 3.2.0 kept the pins in the data folder (`old`), which any program of the account
/// can write. They are taken over once. The protected file is made even when there are none: its
/// presence says that `old` is not to be read again, whatever is planted there later. That holds
/// for a damaged `old` too: it leaves an empty file, which is no store either, so every connection
/// is refused until the user forgets the keys (E-16). One that cannot be read at this moment is
/// asked for again. `old` stays as it is for a step back to such a build.
///
/// While the first-launch offer waits for an answer, the pins of the other install may still
/// arrive in `old`, so that file is used and nothing is taken over yet.
fn pin_store_in(
    dir: &std::path::Path,
    old: &std::path::Path,
    offer_pending: impl FnOnce() -> bool,
) -> Result<std::path::PathBuf, &'static str> {
    let _turn = lock_pin_store();
    let file = dir.join(KNOWN_HOSTS_FILE);
    if file.try_exists().map_err(|_| KNOWN_HOSTS_UNREADABLE)? {
        return Ok(file);
    }
    if offer_pending() {
        return Ok(old.to_path_buf());
    }
    match read_known_hosts_at(old)? {
        Some(hosts) => save_known_hosts_at(&file, &hosts)?,
        None => write_known_hosts_at(&file, b"")?,
    }
    Ok(file)
}

/// Takes the pins of an earlier build over now and not at the first SSH connection, so that no
/// program has until then to change them. A failure stops nothing here: the connection meets it
/// again and reports it.
pub(crate) fn take_over_pins() {
    let _ = known_hosts_path();
}

/// What the file at `path` holds. `Ok(None)`: it is there and is no pin store (cut off by a crash,
/// damaged). `Err`: it cannot be read at this moment. A MISSING file is an empty store (first run).
fn read_known_hosts_at(path: &std::path::Path) -> Result<Option<KnownHosts>, &'static str> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(KnownHosts::new())),
        Err(_) => Err(KNOWN_HOSTS_UNREADABLE),
    }
}

/// Reads the pin store. A MISSING file is an empty store (first run); a file that is present but
/// cannot be read or parsed is an ERROR and never an empty map (E-16, Pitfall 10).
///
/// The old code turned every failure into an empty map, so one truncated or locked file quietly
/// reset every pinned server to "first use": the next connection would show the first-use prompt
/// for a server that had a pinned key, which is exactly the downgrade a changed-key check exists
/// to prevent. The caller rejects the connection instead and nothing is rewritten.
fn load_known_hosts_at(path: &std::path::Path) -> Result<KnownHosts, &'static str> {
    read_known_hosts_at(path)?.ok_or(KNOWN_HOSTS_UNREADABLE)
}

/// Writes the store so that a crash leaves either the old file or the new one, never a truncated
/// mix (E-16).
fn save_known_hosts_at(path: &std::path::Path, hosts: &KnownHosts) -> Result<(), &'static str> {
    let json = serde_json::to_string_pretty(hosts).map_err(|_| KNOWN_HOSTS_UNREADABLE)?;
    write_known_hosts_at(path, json.as_bytes())
}

fn write_known_hosts_at(path: &std::path::Path, bytes: &[u8]) -> Result<(), &'static str> {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Err(KNOWN_HOSTS_UNREADABLE);
    };
    crate::protected_dir::write_atomic_in(folder, name, bytes).map_err(|_| KNOWN_HOSTS_UNREADABLE)
}

/// Reads the store, lets `change` edit it, and writes it back when `change` says it did.
fn change_known_hosts_at(
    path: &std::path::Path,
    change: impl FnOnce(&mut KnownHosts) -> bool,
) -> Result<(), &'static str> {
    let _turn = lock_pin_store();
    let mut hosts = load_known_hosts_at(path)?;
    if change(&mut hosts) {
        save_known_hosts_at(path, &hosts)?;
    }
    Ok(())
}

/// Removes one pinned key. No key can be read out of a damaged store, so there this starts an empty
/// one, and every server asks for its key again. That is the only way out of the refusal to connect,
/// and only the user takes it, with a button that says so: the app by itself never turns a damaged
/// store into an empty one (E-16). A store that cannot be read or written stays an error.
fn forget_known_host_at(path: &std::path::Path, host: &str, port: u16) -> Result<(), &'static str> {
    let _turn = lock_pin_store();
    let hosts = match read_known_hosts_at(path)? {
        Some(mut hosts) => {
            if hosts.remove(&format!("{host}:{port}")).is_none() {
                return Ok(());
            }
            hosts
        }
        None => KnownHosts::new(),
    };
    save_known_hosts_at(path, &hosts)
}

pub fn forget_known_host(host: &str, port: u16) -> Result<(), &'static str> {
    forget_known_host_at(&known_hosts_path()?, host, port)
}

/// The pinned fingerprint of `host:port` as the store holds it now. `Ok(None)` = no pin;
/// `Err` = the store is unreadable. The pool calls this on every reuse (G-38-14).
pub(crate) fn pinned_fingerprint(host: &str, port: u16) -> Result<Option<String>, &'static str> {
    Ok(load_known_hosts_at(&known_hosts_path()?)?.remove(&format!("{host}:{port}")))
}

/// Whether a STORED host fingerprint differs from the LIVE one presented by the
/// server (D-09). Pure fn so the changed-key decision is unit-testable
/// under `cargo test --lib` without a live SSH session. A differing fingerprint means
/// the server's host key changed (reinstall — or, in the worst case, a MITM), which
/// `check_server_key` records on the SshHandler flag so `ssh_connect` can surface
/// `SSH_HOST_KEY_CHANGED` distinctly from an unknown (never-seen) key.
pub(crate) fn fingerprints_differ(stored: &str, live: &str) -> bool {
    stored != live
}

/// The user's answer to the fingerprint dialog.
///
/// H1: the answer is bound to its question. There is one global pending slot, and `host` and
/// `fingerprint` are the ones the dialog showed; an answer for any other question is ignored
/// and the pending check then times out and rejects.
#[tauri::command]
pub fn confirm_host_key(accepted: bool, host: String, fingerprint: String) {
    answer_pending(&mut pending_question(), accepted, &host, &fingerprint);
}

// ─── SSH Handler ───────────────────────────────────

/// What `check_server_key` does with a server key it has never seen (E-17 / H2).
///
/// A first-use trust decision belongs to the user. Without an app window there is nobody to ask,
/// and "nobody to ask" is a rejection, never an acceptance: the old `None` arm pinned the key
/// silently, so a connection opened without the UI was exactly the one an attacker could answer.
/// `AcceptForTest` exists only in a test build, so the production binary has no accepting branch
/// that skips the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnknownKeyPolicy {
    /// Show the fingerprint dialog and wait for the user (needs the app window).
    AskUser,
    /// No user to ask: refuse the connection and write nothing.
    Reject,
    /// Test builds only: take the key as the user's accepted answer.
    #[cfg(test)]
    AcceptForTest,
}

/// Opens the first-use fingerprint window.
const HOST_KEY_ASK_EVENT: &str = "ssh-host-key-verify";
/// Closes it again: the time to answer is over, so a click there would decide nothing.
const HOST_KEY_EXPIRED_EVENT: &str = "ssh-host-key-verify-expired";

/// Carries one of the two events above to the app window. A closure and not the app handle, so a
/// test can stand in for the window.
type HostKeyWindow = Box<dyn Fn(&'static str, HostKeyVerifyPayload) + Send + Sync>;

/// The stable code for a new server key that nobody confirmed: declined, no answer in time, or no
/// window to ask through. Nothing was trusted and the key did not change, so it must not read like
/// `SSH_HOST_KEY_CHANGED`, whose sentence warns of an interception.
const HOST_KEY_NOT_ACCEPTED: &str = "SSH_HOST_KEY_NOT_ACCEPTED";

/// The waits of one connect, and how long a server may be silent after it. A value and not
/// constants, so a test can shorten them.
#[derive(Clone, Copy)]
pub(crate) struct ConnectLimits {
    /// The network part, the key exchange included.
    network: Duration,
    /// The user's answer to the first-use window. Long enough to look the fingerprint up in the
    /// panel of the hosting provider. The server may hang up meanwhile: see `connect_checked`.
    answer: Duration,
    /// The login. A server that looks up the name of the client first, in vain, takes half a minute.
    login: Duration,
    /// The pause between two signs of life. After three of them without an answer the connection
    /// ends, and with it every command that waits for something over it.
    keepalive: Duration,
}

/// For work that takes minutes: a small server that installs something can be slow to answer.
const CONNECT_LIMITS: ConnectLimits = ConnectLimits {
    network: Duration::from_secs(15),
    answer: Duration::from_secs(180),
    login: Duration::from_secs(45),
    keepalive: Duration::from_secs(30),
};

/// For the panel: the user looks at a card that is being read, and a connection that was cut on the
/// way must not keep it for two minutes.
pub(crate) const PANEL_LIMITS: ConnectLimits = ConnectLimits {
    keepalive: Duration::from_secs(10),
    ..CONNECT_LIMITS
};

/// The first-use question as the connect around it sees it. `check_server_key` waits for the user
/// inside the key exchange, so the connect has to know when a person is reading the window, and
/// the error it reports has to say when that person did not confirm the key.
#[derive(Default)]
struct FirstUseQuestion {
    window: StdMutex<QuestionWindow>,
    /// The user confirmed the key, and it is pinned.
    confirmed: AtomicBool,
    /// Nobody confirmed the key.
    refused: AtomicBool,
}

#[derive(Clone, Copy, Default)]
enum QuestionWindow {
    #[default]
    NotOpened,
    Open,
    ClosedAt(Instant),
    /// The connect ran out of time. russh runs its session in a task of its own, so the key can
    /// still arrive after that; a window would then ask about a connection nobody waits for.
    TooLate,
}

impl FirstUseQuestion {
    fn window(&self) -> std::sync::MutexGuard<'_, QuestionWindow> {
        self.window.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// False when it is too late to ask.
    fn open(&self) -> bool {
        let mut window = self.window();
        if matches!(*window, QuestionWindow::TooLate) {
            return false;
        }
        *window = QuestionWindow::Open;
        true
    }

    fn close(&self) {
        *self.window() = QuestionWindow::ClosedAt(Instant::now());
    }

    /// How much longer the connect may run when a wait has just passed: a whole `limit` while the
    /// window is open, and a whole `limit` from the moment it closed. `None`: the time is up, and
    /// no window opens any more.
    fn time_left(&self, limit: Duration) -> Option<Duration> {
        let mut window = self.window();
        let left = match *window {
            QuestionWindow::Open => Some(limit),
            QuestionWindow::ClosedAt(at) => limit
                .checked_sub(at.elapsed())
                .filter(|left| !left.is_zero()),
            QuestionWindow::NotOpened | QuestionWindow::TooLate => None,
        };
        if left.is_none() {
            *window = QuestionWindow::TooLate;
        }
        left
    }

    /// Nobody waits for the connect any more: no window opens for it from now on.
    fn give_up(&self) {
        let mut window = self.window();
        if matches!(*window, QuestionWindow::NotOpened) {
            *window = QuestionWindow::TooLate;
        }
    }
}

/// The one who waits for a connect. It can go away in the middle of it, when the panel is left.
struct Waiting<'a>(&'a FirstUseQuestion);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.give_up();
    }
}

/// Runs `connect` for at most `limit`, without counting the time the first-use window is open.
/// `None` when the time is up.
///
/// The limit used to cover the window as well: a user who read the fingerprint for longer than
/// 15 seconds got «the server did not answer» with the question still on the screen.
async fn within_connect_limit<T>(
    connect: impl std::future::Future<Output = T>,
    limit: Duration,
    question: &FirstUseQuestion,
) -> Option<T> {
    let _waiting = Waiting(question);
    tokio::pin!(connect);
    let mut wait = limit;
    loop {
        match tokio::time::timeout(wait, &mut connect).await {
            Ok(done) => return Some(done),
            Err(_) => wait = question.time_left(limit)?,
        }
    }
}

/// What the unknown-key arm does for a policy. A pure fn so the table is unit-testable without a
/// live SSH session.
#[derive(Debug, PartialEq, Eq)]
enum UnknownKeyAction {
    Ask,
    Reject,
    #[cfg(test)]
    AcceptAndRecord,
}

impl UnknownKeyPolicy {
    /// The policy a connection gets from the app: a window to ask through means ask, anything
    /// else means reject (E-17).
    fn for_app_presence(has_app: bool) -> Self {
        if has_app {
            Self::AskUser
        } else {
            Self::Reject
        }
    }

    fn action(self) -> UnknownKeyAction {
        match self {
            Self::AskUser => UnknownKeyAction::Ask,
            Self::Reject => UnknownKeyAction::Reject,
            #[cfg(test)]
            Self::AcceptForTest => UnknownKeyAction::AcceptAndRecord,
        }
    }
}

pub struct SshHandler {
    host_key: String,
    /// The way to the app window. `None`: there is nobody to ask.
    window: Option<HostKeyWindow>,
    /// How long the user has to answer in that window (`ConnectLimits::answer`).
    answer_limit: Duration,
    /// Shared with the connect: the handler moves into russh and can only return a bool.
    first_use: Arc<FirstUseQuestion>,
    /// Decided once, from the app window, when the connection is built (E-17 / H2).
    unknown_key: UnknownKeyPolicy,
    /// Where the pinned keys live. A field, not a call to `known_hosts_path()` inside the check,
    /// so a test can point a handler at its own file instead of the shared one (E-16).
    known_hosts_file: std::path::PathBuf,
    // E-16: set when the pin store cannot be read, parsed or written, so `ssh_connect` can report
    // `SSH_KNOWN_HOSTS_UNREADABLE` (same mechanism and reason as `host_key_changed` below: the
    // trait method can only return a bool).
    known_hosts_unreadable: Arc<AtomicBool>,
    // D-09 / `check_server_key` is a russh trait method that can only
    // return a bool — when it detects a CHANGED host key it returns Ok(false) but the
    // "why" never reaches `ssh_connect`. This shared flag carries that signal out: the
    // changed-key arm sets it true before returning Ok(false), and `ssh_connect` reads
    // it AFTER the connection aborts to map the failure to SSH_HOST_KEY_CHANGED
    // (authoritative — does NOT depend on the unreliable russh 0.46 error string,
    // RESEARCH Pitfall 5). An Arc<AtomicBool> so it survives the move into russh and is
    // readable from the connecting task after the handler is consumed.
    host_key_changed: Arc<AtomicBool>,
    /// The fingerprint this connection was verified with (a pin that matched, or a key the user
    /// just accepted). The pool keeps it next to the connection and compares it with the pin on
    /// every reuse, so a pin that changed or was removed afterwards is never skipped (G-38-14).
    verified_fingerprint: Arc<std::sync::Mutex<Option<String>>>,
}

fn bare_host_key_fingerprint(key: &russh::keys::PublicKeyOrCertificate) -> Option<String> {
    match key {
        russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } => Some(
            key.fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
                .to_string(),
        ),
        // Host-certificate authorities are not configured by this application.
        // Never silently treat a certificate as a trusted bare host key.
        russh::keys::PublicKeyOrCertificate::Certificate(_) => None,
    }
}

async fn signing_key<H: client::Handler>(
    handle: &client::Handle<H>,
    key: russh::keys::PrivateKey,
) -> Result<russh::keys::PrivateKeyWithHashAlg, russh::Error> {
    let hash_alg = if key.algorithm().is_rsa() {
        handle.best_supported_rsa_hash().await?.flatten()
    } else {
        None
    };
    Ok(russh::keys::PrivateKeyWithHashAlg::new(
        Arc::new(key),
        hash_alg,
    ))
}

impl SshHandler {
    fn record_verified(&self, fingerprint: &str) {
        *self
            .verified_fingerprint
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(fingerprint.to_string());
    }

    /// Pins the key the user has just confirmed. The store is read again: the answer can take
    /// minutes, and what was written there meanwhile must not be undone. A pin that appeared for
    /// this very server is not replaced either (D-12): when it names another key, this key counts
    /// as a changed one. False, with the reason in the flags of this handler, when nothing was
    /// pinned.
    fn pin_confirmed(&self, fingerprint: &str) -> bool {
        let mut another_key = false;
        let written = change_known_hosts_at(&self.known_hosts_file, |hosts| {
            if let Some(stored) = hosts.get(&self.host_key) {
                another_key = fingerprints_differ(stored, fingerprint);
                return false;
            }
            hosts.insert(self.host_key.clone(), fingerprint.to_string());
            true
        });
        if written.is_err() {
            self.known_hosts_unreadable.store(true, Ordering::SeqCst);
        }
        if another_key {
            self.host_key_changed.store(true, Ordering::SeqCst);
        }
        written.is_ok() && !another_key
    }
}

impl client::Handler for SshHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // Preserve the existing SHA-256 known-host entries across the upgrade.
        let Some(fingerprint) = bare_host_key_fingerprint(server_public_key) else {
            return Ok(false);
        };
        // E-16: an unreadable pin store is not an empty one. Reject and say why; nothing is
        // written, so the damaged file stays as it is for the user to deal with.
        let Ok(hosts) = load_known_hosts_at(&self.known_hosts_file) else {
            self.known_hosts_unreadable.store(true, Ordering::SeqCst);
            return Ok(false);
        };

        match hosts.get(&self.host_key) {
            None => match self.unknown_key.action() {
                UnknownKeyAction::Ask => {
                    // AskUser is only built from a present app window; a missing one is still a
                    // rejection rather than a panic or an acceptance.
                    let Some(ref window) = self.window else {
                        self.first_use.refused.store(true, Ordering::SeqCst);
                        return Ok(false);
                    };
                    if !self.first_use.open() {
                        return Ok(false);
                    }
                    let question = HostKeyVerifyPayload {
                        host: self.host_key.clone(),
                        fingerprint: fingerprint.clone(),
                    };
                    let (answer, is_new) = set_pending(
                        &mut pending_question(),
                        &question.host,
                        &question.fingerprint,
                    );
                    if is_new {
                        window(HOST_KEY_ASK_EVENT, question.clone());
                    }

                    // No answer in time and a dropped channel (a newer question took the slot)
                    // are both a rejection.
                    let answer = tokio::time::timeout(self.answer_limit, answer).await;
                    self.first_use.close();
                    if answer.is_err() {
                        expire_pending(
                            &mut pending_question(),
                            &question.host,
                            &question.fingerprint,
                        );
                        window(HOST_KEY_EXPIRED_EVENT, question);
                    }
                    if !matches!(answer, Ok(Ok(true))) {
                        self.first_use.refused.store(true, Ordering::SeqCst);
                        return Ok(false);
                    }
                    // A key the user accepted but that could not be pinned is not a success:
                    // connecting unpinned would ask again next time and hide the failure.
                    if !self.pin_confirmed(&fingerprint) {
                        return Ok(false);
                    }
                    self.first_use.confirmed.store(true, Ordering::SeqCst);
                    self.record_verified(&fingerprint);
                    Ok(true)
                }
                // E-17 / H2: a trust decision with no user is a rejection. Nothing is written and
                // nothing is logged (no host, no fingerprint: E-10 / D-29).
                UnknownKeyAction::Reject => {
                    self.first_use.refused.store(true, Ordering::SeqCst);
                    Ok(false)
                }
                #[cfg(test)]
                UnknownKeyAction::AcceptAndRecord => {
                    if !self.pin_confirmed(&fingerprint) {
                        return Ok(false);
                    }
                    self.record_verified(&fingerprint);
                    Ok(true)
                }
            },
            Some(stored) if stored == &fingerprint => {
                eprintln!("[SSH] Host {} fingerprint verified", self.host_key);
                self.record_verified(&fingerprint);
                Ok(true)
            }
            // A stored fingerprint that DIFFERS from the live one → CHANGED host key
            // (the equal case is handled above). fingerprints_differ is the pure,
            // unit-tested predicate (D-09).
            Some(stored) if fingerprints_differ(stored, &fingerprint) => {
                eprintln!(
                    "[SSH] WARNING: Host key for {} has CHANGED!\n  Expected: {stored}\n  Got:      {fingerprint}\n  \
                     Connection rejected. If the server was reinstalled, trust the new key via the recovery screen.",
                    self.host_key
                );
                // D-09 / record the CHANGED-key signal so ssh_connect can
                // surface SSH_HOST_KEY_CHANGED after the connection aborts. We return
                // Ok(false) (reject) — trust is NEVER granted silently here; it happens
                // only via the explicit RecoveryStep "trust the new key" action
                // (round-2 finding B: the old auto-forget is removed).
                self.host_key_changed.store(true, Ordering::SeqCst);
                Ok(false)
            }
            // Logically unreachable (the two guards above partition the Some space on
            // equality), but the compiler cannot prove guard exhaustiveness — a safe
            // reject keeps the match total without ever silently accepting a key.
            Some(_) => Ok(false),
        }
    }
}

// ─── Shared SSH helpers ──────────────────────────────

/// Detect whether the SSH session is root. Returns "" if root, "sudo " otherwise.
///
/// LS-11 (D-29): the probe is quiet. `whoami` prints the SSH account name, which the user typed;
/// the echoing exec copied it to stderr, the `deploy-log` event and app.log on every call. The
/// `app` parameter stays so the many callers keep their shape.
pub async fn detect_sudo(
    handle: &client::Handle<SshHandler>,
    _app: &tauri::AppHandle,
) -> &'static str {
    quiet_sudo(handle).await
}

/// "Are we root?" without echoing the answer anywhere. Returns "" if root, "sudo " otherwise.
pub(crate) async fn quiet_sudo<H: client::Handler>(handle: &client::Handle<H>) -> &'static str {
    match exec_command_quiet(handle, "whoami").await {
        Ok((whoami, _)) if whoami.trim() == "root" => "",
        _ => "sudo ",
    }
}

/// A login other than root works only with a sudo that asks for no password: there is nobody on the
/// server to type one. Asked before the first step, which would otherwise fail for a reason of its
/// own.
pub(crate) async fn require_sudo<H: client::Handler>(
    handle: &client::Handle<H>,
    sudo: &str,
) -> Result<(), String> {
    if sudo.is_empty() {
        return Ok(());
    }
    // A connection that broke before the answer says nothing about the login.
    match ended(exec_command_quiet(handle, "sudo -n true 2>/dev/null").await?)? {
        (_, 0) => Ok(()),
        _ => Err("SSH_ROOT_REQUIRED".into()),
    }
}

/// For a command whose text is the answer. A connection that is cut ends it without an exit code,
/// and what came until then would read as an answer too: «not installed», «no users».
pub(crate) fn ended((text, code): (String, i32)) -> Result<(String, i32), String> {
    if code == -1 {
        return Err("SSH_EXEC_FAILED|no exit status".into());
    }
    Ok((text, code))
}

/// Build a complete client TOML config wrapping an endpoint section.
/// `source_comment` is embedded in the file header (e.g. "Setup Wizard", "server 1.2.3.4").
/// Applies anti_dpi=true normalization automatically: in this app the flag only allows a second
/// form of the TLS hello when the server gives no answer to the usual one, so every connection may
/// have it, whatever the server's program or a link says.
pub fn build_client_config(endpoint_section: &str, source_comment: &str) -> String {
    let config = format!(
        r#"# TrustTunnel Client Configuration
# {source_comment}

loglevel = "info"
vpn_mode = "general"
killswitch_enabled = true
killswitch_allow_ports = [67, 68]
post_quantum_group_enabled = true

[endpoint]
{endpoint_section}

[listener.tun]
mtu_size = 1350
change_system_dns = true
included_routes = ["0.0.0.0/0", "::/1", "8000::/1"] # pii-gate-allow: Required IPv6 half-space route, not a server address.
excluded_routes = ["::1/128", "fe80::/10", "ff00::/8", "fc00::/7"]
"#
    );
    config.replace("anti_dpi = false", "anti_dpi = true")
}

// ─── Helpers ───────────────────────────────────────

pub(crate) fn emit_step(app: &tauri::AppHandle, step: &str, status: &str, message: &str) {
    eprintln!("[deploy] step={step} status={status} msg={message}");
    // #22: stamp the event with the active run generation so the frontend can drop a
    // late/stale event from a previous (cancelled) run instead of bleeding it into a
    // fresh run's progress map.
    let op_id = CURRENT_DEPLOY_OP_ID.load(Ordering::SeqCst);
    app.emit(
        "deploy-step",
        DeployStepPayload {
            step: step.into(),
            status: status.into(),
            message: message.into(),
            op_id,
        },
    )
    .ok();
}

/// Sink-formatting seam for the deploy-log channel (S-3 / SAFETY-02 / D-29).
///
/// This is the single point that produces the FINAL strings handed to BOTH
/// deploy-log sinks. It returns the two shapes the sinks actually consume:
///
/// - `.0` = the `eprintln!` stderr line, `[deploy-log] [{level}] {message}`
///   (prefix preserved byte-identical so nothing that scrapes stderr changes
///   shape).
/// - `.1` = the bare message that goes into the `deploy-log` Tauri event
///   payload's `message` field (the frontend renders this verbatim and parses
///   `\b(\d+)\s*%`; it must stay prefix-free, so we keep it bare).
///
/// `emit_log` routes both sinks through this seam so the redaction below cannot
/// be bypassed on one of the two paths.
///
/// `diagnose_server` / `get_server_config` stream the output of
/// `cat .../vpn.toml` (which contains `password = "…"` lines) through `emit_log`
/// line by line. Before this seam sanitized, the raw line reached stderr and the
/// frontend event unredacted. We apply `crate::logging::sanitize` here — the SAME
/// redaction the activity-log file-writer (`commands::activity_log`) uses — so the
/// secret never crosses the host log boundary on either sink. sanitize() is a
/// no-op on lines that are not `key = value`-shaped, so non-secret log lines are
/// unchanged.
///
/// Returns `(stderr_line, event_message)`.
fn format_deploy_log_line(level: &str, message: &str) -> (String, String) {
    let safe = crate::logging::sanitize(message);
    let stderr_line = format!("[deploy-log] [{level}] {safe}");
    (stderr_line, safe)
}

pub(crate) fn emit_log(app: &tauri::AppHandle, level: &str, message: &str) {
    if message.trim().is_empty() {
        return;
    }
    // Both sinks consume the seam's sanitized output so the redaction is
    // identical and cannot be bypassed on one path (S-3 / SAFETY-02).
    let (stderr_line, event_message) = format_deploy_log_line(level, message);
    eprintln!("{stderr_line}");
    // #22: stamp the log event with the active run generation (same rationale as emit_step).
    let op_id = CURRENT_DEPLOY_OP_ID.load(Ordering::SeqCst);
    app.emit(
        "deploy-log",
        DeployLogPayload {
            // Bare sanitized message — frontend renders this verbatim and parses
            // it for percent; the stderr prefix must NOT leak into the UI.
            message: event_message,
            level: level.into(),
            op_id,
        },
    )
    .ok();
}

// ─── SSH Connection ────────────────────────────────

// Adding the D-06 `auth_method` param pushed this past clippy's 7-arg threshold.
// These are flat connection inputs mirroring the SSH handshake (host/port/user/
// password/key_path/key_data/auth_method/app); bundling them into a struct buys
// nothing here, so we silence the lint for this one function (matches the
// module-wide allow on ssh_commands.rs).
#[allow(clippy::too_many_arguments)]
pub async fn ssh_connect(
    host: &str,
    port: u16,
    ssh_user: &str,
    ssh_password: &str,
    key_path: Option<&str>,
    key_data: Option<&str>,
    auth_method: Option<&str>,
    app: Option<tauri::AppHandle>,
) -> Result<client::Handle<SshHandler>, String> {
    ssh_connect_verified(
        host,
        port,
        ssh_user,
        ssh_password,
        key_path,
        key_data,
        auth_method,
        app,
        CONNECT_LIMITS,
    )
    .await
    .map(|(handle, _)| handle)
}

/// An open connection before the login, with the fingerprint its key was verified with.
type CheckedConnection = (client::Handle<SshHandler>, Arc<StdMutex<Option<String>>>);

/// Opens the connection and has the server key judged; the login comes after it.
///
/// The user answers the first-use question inside the key exchange, and the server counts that time
/// as part of the login: OpenSSH hangs up after `LoginGraceTime`, two minutes by default and often
/// 30 seconds on a hardened server. russh notices that only at the login, where a correct password
/// then reads as a refused one. So the connection a key was confirmed over is never used: the login
/// goes over a second one, which is judged by the pin the answer left and has nothing to ask.
async fn connect_checked(
    host: &str,
    port: u16,
    window: Option<HostKeyWindow>,
    known_hosts_file: std::path::PathBuf,
    limits: ConnectLimits,
) -> Result<CheckedConnection, String> {
    let first_use = Arc::new(FirstUseQuestion::default());
    let first = connect_once(host, port, window, &known_hosts_file, limits, &first_use).await;
    if !first_use.confirmed.load(Ordering::SeqCst) {
        return first;
    }
    // Also after an error: a server that hung up during the answer can end the first one with it.
    if let Ok((handle, _)) = first {
        handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await
            .ok();
    }
    connect_once(host, port, None, &known_hosts_file, limits, &Arc::default()).await
}

/// One connection for [`connect_checked`]. The reason of a refused key is mapped here, because
/// russh only learns that the handler said no.
async fn connect_once(
    host: &str,
    port: u16,
    window: Option<HostKeyWindow>,
    known_hosts_file: &std::path::Path,
    limits: ConnectLimits,
    first_use: &Arc<FirstUseQuestion>,
) -> Result<CheckedConnection, String> {
    // A command that prints nothing for five minutes (a large system upgrade) used to end the whole
    // connection, and the step after it failed. The answer of the server to a keepalive counts as
    // activity, so only a server that is gone runs into the limit.
    let config = Arc::new(client::Config {
        inactivity_timeout: Some(Duration::from_secs(300)),
        keepalive_interval: Some(limits.keepalive),
        ..Default::default()
    });

    // D-09 / share a host_key_changed flag with the handler so we can read
    // it AFTER the connection aborts and surface SSH_HOST_KEY_CHANGED authoritatively
    // (the russh error string does not cleanly separate changed-vs-unknown keys —
    // RESEARCH Pitfall 5). The Arc lets the flag outlive the handler's move into russh.
    let host_key_changed = Arc::new(AtomicBool::new(false));
    let known_hosts_unreadable = Arc::new(AtomicBool::new(false));
    let verified_fingerprint = Arc::new(std::sync::Mutex::new(None));
    let connect_fut = client::connect(
        config,
        (host, port),
        SshHandler {
            host_key: format!("{host}:{port}"),
            unknown_key: UnknownKeyPolicy::for_app_presence(window.is_some()),
            window,
            answer_limit: limits.answer,
            first_use: first_use.clone(),
            known_hosts_file: known_hosts_file.to_path_buf(),
            known_hosts_unreadable: known_hosts_unreadable.clone(),
            host_key_changed: host_key_changed.clone(),
            verified_fingerprint: verified_fingerprint.clone(),
        },
    );
    let handle = within_connect_limit(connect_fut, limits.network, first_use)
        .await
        .ok_or_else(|| format!("SSH_TIMEOUT|{host}:{port}"))?
        .map_err(|e| {
            // AUTHORITATIVE changed-key signal: if check_server_key recorded a
            // CHANGED host key, the connection aborts here — read the flag first and map to
            // SSH_HOST_KEY_CHANGED regardless of what the russh error string says. The
            // UnknownKey string match below stays only as a best-effort fallback.
            if host_key_changed.load(Ordering::SeqCst) {
                return "SSH_HOST_KEY_CHANGED".to_string();
            }
            // E-16: the pin store could not be read or written; the key was never judged.
            if known_hosts_unreadable.load(Ordering::SeqCst) {
                return KNOWN_HOSTS_UNREADABLE.to_string();
            }
            // A new key that nobody confirmed. russh words it like every key it was told to
            // refuse, and that wording is shown as a changed key.
            if first_use.refused.load(Ordering::SeqCst) {
                return HOST_KEY_NOT_ACCEPTED.to_string();
            }
            let msg = e.to_string();
            let lower = msg.to_lowercase();
            if msg.contains("UnknownKey") || msg.contains("unknown key") {
                "SSH_HOST_KEY_CHANGED".to_string()
            } else if lower.contains("failed to lookup address")
                || lower.contains("dns error")
                || lower.contains("name or service not known")
                || lower.contains("no such host is known")
            {
                format!("SSH_DNS_FAILED|{host}")
            } else if lower.contains("network is unreachable") || lower.contains("enetunreach") {
                format!("SSH_NETWORK_UNREACHABLE|{host}")
            } else if lower.contains("connection refused")
                || lower.contains("econnrefused")
                || lower.contains("actively refused")
            {
                format!("SSH_CONNECTION_REFUSED|{host}|{port}")
            } else if lower.contains("handshake")
                || lower.contains("key exchange")
                || lower.contains("kex")
                || lower.contains("negotiate")
            {
                format!("SSH_TLS_HANDSHAKE_FAILED|{host}")
            } else {
                format!("SSH_CONNECT_FAILED|{e}")
            }
        })?;
    Ok((handle, verified_fingerprint))
}

/// `ssh_connect` that also returns the fingerprint the server key was verified with. The pool
/// stores it with the connection to re-check the pin on reuse (G-38-14).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ssh_connect_verified(
    host: &str,
    port: u16,
    ssh_user: &str,
    ssh_password: &str,
    key_path: Option<&str>,
    key_data: Option<&str>,
    auth_method: Option<&str>,
    app: Option<tauri::AppHandle>,
    limits: ConnectLimits,
) -> Result<(client::Handle<SshHandler>, Option<String>), String> {
    // SAFETY-01 (S-04) — validate the operator-typed connect inputs at the IPC
    // boundary BEFORE they are used. `host` reaches a remote shell command later
    // (the `-a {addr}` export, deploy.rs) and `ssh_user` crosses into russh's native
    // userauth + the pool cache key; whitelist-validate both here so a metacharacter
    // payload (`host;rm -rf /`) is refused at the single connect chokepoint rather
    // than relying on each downstream call site to re-validate. `auth_method` is
    // constrained to the explicit enum here (finding H) — `None` is allowed (the
    // legacy/internal Option<String> back-compat path, round-3 LOW E).
    sanitize::validate_ssh_host(host).map_err(|e| format!("SSH_INVALID_HOST|{e}"))?;
    sanitize::validate_ssh_user(ssh_user).map_err(|e| format!("SSH_INVALID_USER|{e}"))?;
    sanitize::validate_auth_method(auth_method)
        .map_err(|e| format!("SSH_INVALID_AUTH_METHOD|{e}"))?;

    // D-06: send ONLY the chosen auth method. Sending both a password AND a key
    // (the legacy sequence below) was the root cause of "key rejected even though
    // the password works" — the backend tried the key first and reported its
    // rejection. The wizard now passes an explicit `auth_method`; internal callers
    // pass None and keep the legacy sequence (back-compat).
    let has_key = key_path.map(|k| !k.is_empty()).unwrap_or(false)
        || key_data.map(|k| !k.is_empty()).unwrap_or(false);
    let has_password = !ssh_password.is_empty();
    let plan = auth_plan(auth_method, has_key, has_password);
    // The key is read before the network: a file that is gone or a key with a passphrase needs no
    // server to be told so.
    let key = match plan {
        AuthAttempt::PasswordOnly => None,
        // The user chose "key" but no usable key material reached us — ask
        // them to re-select/re-paste rather than silently using a password.
        AuthAttempt::KeyOnly => Some(
            login_key::load(key_path, key_data)?
                .ok_or_else(|| login_key::provide_again("missing"))?,
        ),
        AuthAttempt::LegacySequence => login_key::load(key_path, key_data)?,
    };

    let known_hosts = known_hosts_path()?;
    let (mut handle, verified_fingerprint) = restart::reach(|| {
        let window = app.clone().map(|app| -> HostKeyWindow {
            Box::new(move |event, question| {
                app.emit(event, question).ok();
            })
        });
        connect_checked(host, port, window, known_hosts.clone(), limits)
    })
    .await?;

    // The handshake is over and the key was judged: read what it was verified with.
    let verified = || {
        verified_fingerprint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    };

    log_in(
        &mut handle,
        &format!("{host}:{port}"),
        ssh_user,
        ssh_password,
        key,
        plan,
        limits.login,
    )
    .await?;
    Ok((handle, verified()))
}

/// Whether the connection broke while the login was under way. russh tells that like a refusal, only
/// without the logins that are left. A server that hangs up because of the login says goodbye first:
/// that one stays a refusal.
async fn broke_off(
    answer: &russh::client::AuthResult,
    handle: &mut client::Handle<SshHandler>,
) -> bool {
    let nothing_left = matches!(
        answer,
        russh::client::AuthResult::Failure { remaining_methods, .. } if remaining_methods.is_empty()
    );
    nothing_left
        && matches!(
            tokio::time::timeout(Duration::from_secs(1), handle).await,
            Ok(Err(_))
        )
}

/// Before the login SSH sends no signs of life, so a connection that is cut at this point would be
/// waited for until its inactivity limit of five minutes.
async fn log_in(
    handle: &mut client::Handle<SshHandler>,
    target: &str,
    user: &str,
    password: &str,
    key: Option<russh::keys::PrivateKey>,
    plan: AuthAttempt,
    limit: Duration,
) -> Result<(), String> {
    let login = async {
        // With a key ONLY publickey is attempted, NEVER a fall through to the password; the
        // internal callers' sequence tries the password only when the login names no key.
        if let Some(key) = key {
            // Negotiate SHA-2 for existing RSA keys when the server supports it.
            let key = signing_key(handle, key)
                .await
                .map_err(|e| format!("SSH_KEY_AUTH_ERROR|{e}"))?;
            let answer = handle
                .authenticate_publickey(user, key)
                .await
                .map_err(|e| format!("SSH_KEY_AUTH_ERROR|{e}"))?;
            if broke_off(&answer, handle).await {
                return Err("SSH_KEY_AUTH_ERROR|connection lost".into());
            }
            return judge_login(answer, russh::MethodKind::PublicKey, "SSH_KEY_REJECTED");
        }
        let answer = handle
            .authenticate_password(user, password)
            .await
            .map_err(|e| format!("SSH_AUTH_ERROR|{e}"))?;
        if broke_off(&answer, handle).await {
            return Err("SSH_AUTH_ERROR|connection lost".into());
        }
        let refused = match plan {
            // DISTINCT from SSH_KEY_REJECTED so D-07 can steer toward the key.
            AuthAttempt::PasswordOnly => "SSH_PASSWORD_REJECTED",
            AuthAttempt::KeyOnly | AuthAttempt::LegacySequence => "SSH_AUTH_FAILED",
        };
        judge_login(answer, russh::MethodKind::Password, refused)
    };
    tokio::time::timeout(limit, login)
        .await
        .unwrap_or_else(|_| Err(format!("SSH_TIMEOUT|{target}")))
}

// ─── Command Execution ─────────────────────────────

/// Global limiter на одновременные channel_open. sshd default MaxSessions=10 —
/// без ограничения ~10 параллельных panel-mount команд упирались в этот
/// лимит и получали `Error::ChannelOpenFailure(ConnectFailed)`, даже при
/// успешной установленной SSH-сессии (например `users.displayname_fetch_failed`
/// и `overview.security.failed` через 400ms после panel.load.completed при
/// первой авторизации в новый сервер, см. D-bug-ssh-pool-stampede).
///
/// Permit=5 оставляет 5 слотов в запас для keepalive heartbeats + ad-hoc
/// команд (kill-sidecar, cancel operations). Semaphore гарантирует что
/// стампиду 10+ команд physically не перегружают sshd — retry остаётся
/// как mitigation для реальных transient failures (network hiccup, forking
/// latency при cold sshd).
static CHANNEL_OPEN_GATE: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(5));

/// Open a session channel with a global concurrency gate + transient-failure retries.
///
/// Panel mount fires ~10 parallel pooled SSH commands on the shared handle
/// (OverviewSection: stats + uptime + security, UsersSection: displayname,
/// ServerSettings + SecurityTab each re-load security via useSecurityState,
/// Utilities: BBR + MTProto). When sshd can't keep up (small VPS, default
/// MaxSessions=10, fork latency) it replies SSH_MSG_CHANNEL_OPEN_FAILURE
/// with reason=ConnectFailed or ResourceShortage — russh surfaces these as
/// `Error::ChannelOpenFailure(_)`.
///
/// Two-layer defence:
///   1. **Gate (Semaphore):** физически ограничивает parallel channel_open до
///      5. Остальные команды ждут permit. Никогда не перегружаем sshd.
///   2. **Retry with jittered backoff:** для случаев когда sshd всё-равно
///      вернул transient failure (gate не защищает от sshd-side race).
///      6 attempts × (50/100/200/400/800 ms + 0-99ms jitter) = up to ~1.8s
///      total retry window — достаточно для cold fork latency recovery.
pub(crate) async fn open_session_with_retry<H: client::Handler>(
    handle: &client::Handle<H>,
) -> Result<russh::Channel<russh::client::Msg>, russh::Error> {
    const MAX_ATTEMPTS: u32 = 6; // 1 initial try + 5 retries

    // Acquire permit ДО попытки. Если gate закрыт — ждём пока освободится
    // слот. Permit дропается при return (через RAII) => следующая команда
    // сможет войти.
    let _permit = CHANNEL_OPEN_GATE
        .acquire()
        .await
        .expect("CHANNEL_OPEN_GATE never closed");

    let mut attempt: u32 = 0;
    loop {
        match handle.channel_open_session().await {
            Ok(ch) => return Ok(ch),
            Err(e) => {
                let transient = matches!(&e, russh::Error::ChannelOpenFailure(_));
                attempt += 1;
                if !transient || attempt >= MAX_ATTEMPTS {
                    return Err(e);
                }
                // Exponential backoff 50/100/200/400/800 ms + 0-99ms jitter
                // so parallel retries fan out instead of thundering together.
                let base_ms: u64 = 50u64 * (1u64 << (attempt - 1));
                let jitter_ms: u64 = rand::random::<u64>() % 100;
                let delay_ms = base_ms + jitter_ms;
                eprintln!(
                    "[SSH] channel_open_session transient fail ({e}); retry {attempt}/{} in {delay_ms}ms",
                    MAX_ATTEMPTS - 1
                );
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
        }
    }
}

/// Debian gives a login that is not root a path without the system folders: `ufw`, `iptables`,
/// `sysctl` and `nginx` look as if they were not installed.
const SYSTEM_PATH: &str = r#"export PATH="$PATH:/usr/local/sbin:/usr/sbin:/sbin"; "#;

async fn start_command(channel: &russh::Channel<client::Msg>, command: &str) -> Result<(), String> {
    channel
        .exec(true, format!("{SYSTEM_PATH}{command}"))
        .await
        .map_err(|e| format!("SSH_EXEC_FAILED|{e}"))
}

pub(crate) async fn exec_command(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    command: &str,
) -> Result<(String, i32), String> {
    let mut channel = open_session_with_retry(handle)
        .await
        .map_err(|e| format!("SSH_CHANNEL_FAILED|{e}"))?;

    start_command(&channel, command).await?;

    let mut answer = Answer::default();
    let mut exit_code: i32 = -1;

    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { ref data } => {
                let text = String::from_utf8_lossy(data);
                for line in text.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        emit_log(app, "info", trimmed);
                    }
                }
                answer.add(data)?;
            }
            ChannelMsg::ExtendedData { ref data, .. } => {
                let text = String::from_utf8_lossy(data);
                for line in text.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        emit_log(app, "warn", trimmed);
                    }
                }
                answer.add(data)?;
            }
            ChannelMsg::ExitStatus { exit_status } => {
                exit_code = exit_status as i32;
            }
            _ => {}
        }
    }

    Ok((answer.text(), exit_code))
}

/// The longest answer of one command. What the app reads is far below it; a server that never
/// stops talking must not fill the memory of this computer.
const LONGEST_ANSWER: usize = 64 * 1024 * 1024;

/// What a command has printed. It becomes text only as a whole: a packet may end in the middle of
/// a letter, and some of these texts are written back to the server.
#[derive(Default)]
struct Answer(Vec<u8>);

impl Answer {
    fn add(&mut self, piece: &[u8]) -> Result<(), String> {
        if self.0.len() + piece.len() > LONGEST_ANSWER {
            return Err("SSH_EXEC_FAILED|the answer does not end".into());
        }
        self.0.extend_from_slice(piece);
        Ok(())
    }

    fn text(self) -> String {
        String::from_utf8_lossy(&self.0).into_owned()
    }
}

/// Like [`exec_command`], but NEVER echoes the command's stdout/stderr to the log
/// channel (C-01 / D-INV-2 / D-29). Use this for reads of files that carry a secret
/// — e.g. `/etc/telemt/telemt.toml`, whose `[access.users] trusttunnel = "<hex>"`
/// line is the MTProto proxy secret. Plain `exec_command` line-echoes every stdout
/// line through `emit_log` (→ stderr + `deploy-log` event + app.log); for a
/// secret-bearing read that echo is a leak, even though `logging::sanitize` now
/// redacts the known key shapes as belt-and-suspenders. The transport path is
/// identical to `exec_command`; only the per-line `emit_log` is dropped.
///
/// Returns stdout only (LS-P2). The callers parse what they read: a whole-output
/// equality (`active`), a first line (the relay-chain exit host) or a TOML body. A
/// server whose `sudo` cannot resolve its own host name prints a warning on stderr and
/// still exits 0, so merged stderr made those parsers fail on a healthy server. A
/// command that wants its diagnostics in the text says so with an explicit `2>&1`
/// (the config exports do); stderr is otherwise dropped without being read.
pub(crate) async fn exec_command_quiet<H: client::Handler>(
    handle: &client::Handle<H>,
    command: &str,
) -> Result<(String, i32), String> {
    exec_command_watched(handle, command, &|_| {}).await
}

/// [`exec_command_quiet`] that hands every line on as soon as it is there, so that a long script
/// can show where it is. The lines reach nobody but the caller.
pub(crate) async fn exec_command_watched<H: client::Handler>(
    handle: &client::Handle<H>,
    command: &str,
    seen: &(dyn Fn(&str) + Sync),
) -> Result<(String, i32), String> {
    let mut channel = open_session_with_retry(handle)
        .await
        .map_err(|e| format!("SSH_CHANNEL_FAILED|{e}"))?;

    start_command(&channel, command).await?;

    let mut answer = Answer::default();
    let mut handed_on = 0;
    let mut exit_code: i32 = -1;

    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { ref data } => {
                // NO emit_log here — the whole point of the quiet variant.
                let before = answer.0.len();
                answer.add(data)?;
                if let Some(at) = data.iter().rposition(|byte| *byte == b'\n') {
                    let end = before + at;
                    String::from_utf8_lossy(&answer.0[handed_on..end])
                        .lines()
                        .for_each(seen);
                    handed_on = end + 1;
                }
            }
            ChannelMsg::ExitStatus { exit_status } => {
                exit_code = exit_status as i32;
            }
            _ => {}
        }
    }

    Ok((answer.text(), exit_code))
}

/// Run `command` on an exec channel and feed `data` to its stdin, then close stdin. This is how
/// the app puts file bytes on a server (the site upload): the bytes never ride in a command line
/// and the command is never echoed. Like [`exec_command_quiet`] it writes nothing to the log
/// channel (D-29): a file name or a file body is user content.
///
/// Returns stdout and the exit code. The caller decides what a non-zero code means.
pub(crate) async fn exec_with_stdin_quiet<H: client::Handler>(
    handle: &client::Handle<H>,
    command: &str,
    data: &[u8],
) -> Result<(String, i32), String> {
    exec_with_stdin_watched(handle, command, data, &|_| {}).await
}

/// [`exec_with_stdin_quiet`] that says after every piece how many bytes are on their way.
pub(crate) async fn exec_with_stdin_watched<H: client::Handler>(
    handle: &client::Handle<H>,
    command: &str,
    data: &[u8],
    sent: &(dyn Fn(usize) + Sync),
) -> Result<(String, i32), String> {
    let mut channel = open_session_with_retry(handle)
        .await
        .map_err(|e| format!("SSH_CHANNEL_FAILED|{e}"))?;

    start_command(&channel, command).await?;

    // The server reads stdin only after the command started; the data is queued on the channel.
    let mut on_the_way = 0;
    for piece in data.chunks(64 * 1024) {
        channel
            .data(piece)
            .await
            .map_err(|e| format!("SSH_EXEC_FAILED|{e}"))?;
        on_the_way += piece.len();
        sent(on_the_way);
    }
    channel
        .eof()
        .await
        .map_err(|e| format!("SSH_EXEC_FAILED|{e}"))?;

    let mut answer = Answer::default();
    let mut exit_code: i32 = -1;

    while let Some(msg) = channel.wait().await {
        match msg {
            // NO emit_log here, the same as the quiet exec.
            ChannelMsg::Data { ref data } => answer.add(data)?,
            ChannelMsg::ExitStatus { exit_status } => {
                exit_code = exit_status as i32;
            }
            _ => {}
        }
    }

    Ok((answer.text(), exit_code))
}

/// True when the active deploy generation no longer matches `expected` — the run was
/// cancelled (`cancel_deploy` bumps `CURRENT_DEPLOY_OP_ID`) or superseded by a newer
/// deploy. `expected == 0` means "no run captured" → never superseded (so non-deploy
/// callers and legacy unstamped flows are unaffected).
pub(crate) fn deploy_superseded(expected: u64) -> bool {
    expected != 0 && CURRENT_DEPLOY_OP_ID.load(Ordering::SeqCst) != expected
}

/// Like [`exec_command`], but ABORTS the moment the active deploy generation changes.
///
/// 06-uat cancel→reinstall blocker: plain `exec_command` blocks on `channel.wait()`
/// with no cancellation branch, so a cancelled `deploy_server` kept running its long
/// server-side stages (apt / install.sh / certbot). Its `configure` then raced the
/// cancel's `uninstall_server` rollback (`rm -rf /opt/trusttunnel` mid-configure) and
/// a fresh install piled on top → "наслоение процессов". This variant polls
/// `CURRENT_DEPLOY_OP_ID` every 250 ms via `tokio::select!`; on a generation change it
/// drops the channel (russh closes it on drop) and returns `SSH_DEPLOY_CANCELLED` so
/// the local future unwinds immediately — freeing the backend single-flight guard. The
/// remote process tree is killed separately by `uninstall_server`'s
/// `build_stop_in_progress` (the negative-PGID kill). Used only by the long deploy
/// stages; the short probes keep plain `exec_command`.
pub(crate) async fn exec_command_cancellable(
    handle: &client::Handle<SshHandler>,
    app: &tauri::AppHandle,
    command: &str,
) -> Result<(String, i32), String> {
    // Capture the generation this exec belongs to (the run's op_id, set by
    // set_deploy_op_id at deploy_server entry). 0 = unstamped → not cancellable.
    let expected = CURRENT_DEPLOY_OP_ID.load(Ordering::SeqCst);

    let mut channel = open_session_with_retry(handle)
        .await
        .map_err(|e| format!("SSH_CHANNEL_FAILED|{e}"))?;

    start_command(&channel, command).await?;

    let mut answer = Answer::default();
    let mut exit_code: i32 = -1;

    // A short cancellation poll. The first tick fires immediately, so consume it before
    // the loop — otherwise we would spuriously check before any work has begun.
    let mut poll = tokio::time::interval(std::time::Duration::from_millis(250));
    poll.tick().await;

    loop {
        tokio::select! {
            maybe_msg = channel.wait() => {
                match maybe_msg {
                    Some(ChannelMsg::Data { ref data }) => {
                        let text = String::from_utf8_lossy(data);
                        for line in text.lines() {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() { emit_log(app, "info", trimmed); }
                        }
                        answer.add(data)?;
                    }
                    Some(ChannelMsg::ExtendedData { ref data, .. }) => {
                        let text = String::from_utf8_lossy(data);
                        for line in text.lines() {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() { emit_log(app, "warn", trimmed); }
                        }
                        answer.add(data)?;
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => { exit_code = exit_status as i32; }
                    Some(_) => {}
                    None => break,
                }
            }
            _ = poll.tick() => {
                if deploy_superseded(expected) {
                    // Cancelled / superseded — returning drops `channel`, which russh
                    // closes; the local future stops here. The server-side process is
                    // reaped by uninstall_server's PID-group kill.
                    return Err("SSH_DEPLOY_CANCELLED|superseded".to_string());
                }
            }
        }
    }

    Ok((answer.text(), exit_code))
}

#[cfg(test)]
mod compatibility_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_read_whole_and_ends_somewhere() {
        // The first packet ends inside a two-byte letter.
        let text = "# User: Иван\n".as_bytes();
        let mut answer = Answer::default();
        answer.add(&text[..9]).unwrap();
        answer.add(&text[9..]).unwrap();
        assert_eq!(answer.text(), "# User: Иван\n");

        let mut endless = Answer(vec![b'.'; LONGEST_ANSWER]);
        assert!(endless
            .add(b".")
            .unwrap_err()
            .starts_with("SSH_EXEC_FAILED|"));
    }

    #[test]
    fn a_debug_print_of_the_ssh_params_carries_no_secret_or_typed_text() {
        let params = SshParams {
            host: "vpn.example.com".to_string(),
            port: 2222,
            ssh_user: "alice".to_string(),
            ssh_password: "hunter2".to_string(),
            key_path: Some(r"C:\Users\Alice\.ssh\id_ed25519".to_string()),
            key_data: Some("-----BEGIN OPENSSH PRIVATE KEY-----AAAA".to_string()),
            auth_method: Some("password".to_string()),
        };
        let printed = format!("{params:?} {params:#?}");
        for leaked in [
            "vpn.example.com",
            "alice",
            "Alice",
            "hunter2",
            "id_ed25519",
            "AAAA",
        ] {
            assert!(!printed.contains(leaked), "{leaked} leaked: {printed}");
        }
        assert!(printed.contains("2222"));
        assert!(printed.contains("ssh_password_set: true"));
    }

    #[test]
    fn build_client_config_uses_upstream_mtu_default() {
        let config = build_client_config(
            "hostname = \"vpn.example.com\"\naddresses = [\"192.0.2.1:443\"]\nanti_dpi = false",
            "Setup Wizard",
        );
        let parsed: toml::Value = toml::from_str(&config).expect("generated config must parse");

        assert_eq!(
            parsed["listener"]["tun"]["mtu_size"].as_integer(),
            Some(1350)
        );
        assert_eq!(
            parsed["endpoint"]["hostname"].as_str(),
            Some("vpn.example.com")
        );
        assert_eq!(parsed["endpoint"]["anti_dpi"].as_bool(), Some(true));
    }

    #[test]
    fn build_client_config_captures_ipv6_and_keeps_local_control_outside() {
        let config = build_client_config(
            "hostname = \"vpn.example.com\"\naddresses = [\"192.0.2.1:443\"]",
            "Setup Wizard",
        );
        let parsed: toml::Value = toml::from_str(&config).expect("generated config must parse");
        let tun = &parsed["listener"]["tun"];

        assert_eq!(
            tun["included_routes"].as_array().unwrap(),
            &vec![
                toml::Value::String("0.0.0.0/0".into()),
                toml::Value::String("::/1".into()),
                toml::Value::String("8000::/1".into()), // pii-gate-allow: Required IPv6 half-space route, not a server address.
            ]
        );
        assert_eq!(
            tun["excluded_routes"].as_array().unwrap(),
            &vec![
                toml::Value::String("::1/128".into()),
                toml::Value::String("fe80::/10".into()),
                toml::Value::String("ff00::/8".into()),
                toml::Value::String("fc00::/7".into()),
            ]
        );
    }

    // ── D-05 (phase 32): the data root is NAMED, not derived from the executable ──

    /// The rule this phase installs, in one line: the data root is
    /// `%LOCALAPPDATA%\TrustTunnel Client Pro`, and the executable's own location has no say in
    /// it.
    ///
    /// Until phase 32 the two were the same folder, and that was safe only because the install
    /// itself lived under `%LOCALAPPDATA%`. The install now moves to Program Files
    /// (`installMode: perMachine`), whose ACL grants `BUILTIN\Users` read by inheritance over
    /// both child containers AND child objects — measured, see the module comment. A data root
    /// left beside the executable there would put `ssh_credentials.json`, in plaintext, in a
    /// directory every account on the machine can read. That is why the rule is named rather
    /// than derived, and why it must change in the SAME commit as the install-mode flip.
    ///
    /// The subject is the pure rule rather than `user_data_dir()` itself, because the production
    /// branch of the resolver is `cfg(not(test))` and a unit test cannot reach it. The executable
    /// handed in is a SYNTHETIC path under Program Files on purpose: that is the input which used
    /// to decide the answer, so an answer that ignores it is the entire point of the test.
    #[test]
    fn the_data_root_is_named_and_does_not_follow_the_executable() {
        let exe =
            std::path::Path::new("C:\\Program Files\\TrustTunnel Client Pro\\trusttunnel.exe");
        let (root, origin) = resolve_data_root(Some(exe.to_path_buf()))
            .expect("a Windows test host always has an absolute local-app-data location");

        let want = local_app_data_dir()
            .expect("a Windows test host always has a local-app-data location")
            .join(PRODUCT_DATA_FOLDER);
        assert_eq!(
            root, want,
            "the data root must be the named per-user folder, not something derived at runtime"
        );
        assert_eq!(
            origin,
            DataRootOrigin::LocalAppData,
            "the origin IS the diagnostic — the normal answer must be nameable as such"
        );
        assert_ne!(
            root,
            exe.parent().unwrap(),
            "the data root must never be the executable's own directory again: under Program \
             Files that folder is world-readable and it holds the plaintext credential store"
        );
    }

    /// **A data root that would be RELATIVE is refused, never answered.**
    ///
    /// This is the phase-32 adversarial probe's critical finding, as a contract. The rule used to
    /// answer `"."` when the environment said nothing, and this phase's own logon Scheduled Task
    /// sets the process working directory to the INSTALL directory — so that branch wrote the
    /// plaintext credential store into `Program Files`, which the measured ACL in the module
    /// comment says every account on the machine can read. The path-confinement guard
    /// canonicalized the same relative root and followed the data there rather than catching it.
    ///
    /// Asserted against the inner rule rather than `resolve_data_root`, because forcing the
    /// environment lookup to fail would mean mutating `LOCALAPPDATA` for the whole test process —
    /// a cross-test race, and `std::env::set_var` is `unsafe` from Rust 2024 for exactly that
    /// reason. Handing the inner rule its input directly states the same fact with no shared
    /// state, and — the point of this workstream's safety rule — resolves no real data root.
    ///
    /// The four non-absolute spellings are not padding. Each reaches the same destination as the
    /// `None` branch while passing an `is_some()` test, so a fix that only checked for `None`
    /// would leave the hole open to anything that controls the inherited environment.
    #[test]
    fn a_data_root_that_would_be_relative_is_refused_rather_than_answered() {
        let got = data_root_from(None);
        assert_eq!(
            got,
            Err(DataRootRefusal::LocalAppDataUnresolvable),
            "an unresolvable local-app-data location must REFUSE; answering a relative root puts \
             the plaintext credential store in the process working directory, which under this \
             phase's logon task is the install directory. Got: {got:?}"
        );

        for spelling in [
            ".",                            // the literal working directory
            "AppData\\Local",               // plainly relative
            "\\Users\\bob\\AppData\\Local", // rooted, but on whichever drive is current
            "C:AppData\\Local",             // drive-relative: the current dir ON C:
        ] {
            let got = data_root_from(Some(std::path::PathBuf::from(spelling)));
            assert_eq!(
                got,
                Err(DataRootRefusal::LocalAppDataNotAbsolute),
                "«{spelling}» is not an absolute path, so a data root built on it moves with the \
                 working directory — it must be refused, not joined. Got: {got:?}"
            );
        }

        // The positive control. Without it every assertion above would still pass if the rule
        // simply refused everything, which would be a different bug wearing this fix's clothes.
        let (root, origin) = data_root_from(Some(std::path::PathBuf::from(
            "C:\\Users\\bob\\AppData\\Local",
        )))
        .expect("an absolute local-app-data location must still resolve");
        assert!(
            root.is_absolute(),
            "the resolved data root must itself be absolute: {}",
            root.display()
        );
        assert_eq!(origin, DataRootOrigin::LocalAppData);
    }

    /// The one sentence a user will ever see for this failure carries no path (D-29).
    ///
    /// `refuse_to_start` ends the process and cannot be unit-tested, so the message it shows is
    /// factored out and asserted here instead. The bound is deliberately coarse — no backslash,
    /// no drive-letter colon — because the failure being guarded is a future edit that helpfully
    /// formats «the folder we tried» into the text, and the folder in question is the one that
    /// holds `ssh_credentials.json`.
    #[test]
    fn the_refusal_message_names_the_cause_and_no_path() {
        for why in [
            DataRootRefusal::LocalAppDataUnresolvable,
            DataRootRefusal::LocalAppDataNotAbsolute,
        ] {
            let msg = refusal_message(why);
            assert!(
                !msg.contains('\\') && !msg.contains(":\\") && !msg.contains('/'),
                "the refusal must not carry a path: {msg}"
            );
            assert!(
                msg.contains("LOCALAPPDATA") && msg.contains("USERPROFILE"),
                "the refusal must name the cause the user can act on: {msg}"
            );
            assert!(
                msg.contains("не будет запущена"),
                "the refusal must say the program will not start, not merely that something \
                 went wrong: {msg}"
            );
        }
    }

    /// The root must EXIST by the time a caller uses it. `save_sidecar_pid` writes with a bare
    /// `fs::write` (no `create_dir_all`), and every path-confinement root goes through
    /// `std::fs::canonicalize`, which fails outright on a missing directory and silently widens
    /// the guard to its un-canonicalized fallback.
    #[test]
    fn the_data_root_exists_after_resolution() {
        let root = user_data_dir();
        assert!(
            root.is_dir(),
            "the data root must exist and be a directory: {}",
            root.display()
        );
    }

    /// Pro and Light still never share a data root — but what separates them has CHANGED, and
    /// that is why this test had to be re-derived rather than left alone.
    ///
    /// It used to be the install directory: each edition installed somewhere else, so each
    /// resolved its own root, and handing the rule two different executables proved it. The rule
    /// no longer reads the executable, so that proof would now be a green tick over nothing —
    /// both calls would return this build's own folder and the assertion would pass for a reason
    /// that has nothing to do with what it claims.
    ///
    /// The separation is now the product folder name compiled into each edition. So that is what
    /// is pinned, plus the fact that no executable path can talk this build into Light's folder.
    ///
    /// This is the property `lifecycle::SIDECAR_PID_BASENAME` (D-07) was the belt-and-braces
    /// half of — one edition's stale-cleanup must never be able to kill the other edition's live
    /// VPN. The per-edition basename stays regardless; this pins the root half.
    #[test]
    fn the_two_editions_do_not_share_a_data_root() {
        // The exact-list pin, and NOTHING derived from it (WR-04). A follow-up
        // `assert_ne!(PRODUCT_DATA_FOLDER, "TrustTunnel Client Light")` used to sit here, and it
        // could not fail: once the line above holds, that one compares two distinct string
        // literals. Worse, it read as the test's whole point while asserting nothing — any edit
        // that would have violated it reddens the pin first, so it never ran on a failing tree.
        // An exact-list pin plus a property derived from that same list tests one thing, not two.
        // The property is carried below, where it is genuinely reachable.
        assert_eq!(PRODUCT_DATA_FOLDER, "TrustTunnel Client Pro");

        // THE REACHABLE HALF. The rule is handed the OTHER edition's executable on purpose. This
        // fails the moment anybody re-derives the data root from the executable's own directory —
        // which is what it did before phase 32, and is the shared-root hazard the deleted line was
        // gesturing at: one edition's cleanup reaching the other's live VPN state.
        let (root, _) = resolve_data_root(Some(std::path::PathBuf::from(
            "C:\\Program Files\\TrustTunnel Client Light\\trusttunnel.exe",
        )))
        .expect("a Windows test host always has an absolute local-app-data location");
        assert!(
            root.ends_with(PRODUCT_DATA_FOLDER),
            "no executable path may talk this build into the other edition's data root: {}",
            root.display()
        );
    }

    // ── host-key-changed detection (D-09) ──

    /// A DIFFERENT stored vs live fingerprint is a CHANGED host key (the reinstalled-
    /// server / MITM case) — fingerprints_differ returns true, which check_server_key
    /// uses to set the host_key_changed flag so ssh_connect surfaces
    /// SSH_HOST_KEY_CHANGED.
    #[test]
    fn host_key_changed_when_fingerprints_differ() {
        assert!(fingerprints_differ("SHA256:aaa", "SHA256:bbb"));
    }

    /// The SAME stored vs live fingerprint is NOT a change — an unchanged key must
    /// never be mis-flagged as changed (it would falsely route into the recovery
    /// trust-new-key path).
    #[test]
    fn host_key_unchanged_when_fingerprints_match() {
        assert!(!fingerprints_differ("SHA256:aaa", "SHA256:aaa"));
    }

    /// 06-uat cancel→reinstall: `deploy_superseded` drives `exec_command_cancellable`'s
    /// abort. A run is superseded when the active generation changed from the one the
    /// exec captured (cancel_deploy bumps it / a newer deploy sets its own). An
    /// `expected == 0` (unstamped) exec is NEVER superseded so non-deploy callers and
    /// legacy flows are unaffected.
    #[test]
    fn deploy_superseded_tracks_generation_changes() {
        set_deploy_op_id(7);
        assert!(
            !deploy_superseded(7),
            "matching generation is not superseded"
        );
        assert!(
            deploy_superseded(6),
            "an older captured generation is superseded"
        );
        // cancel_deploy bumps the active generation → the in-flight exec (captured 7) aborts.
        CURRENT_DEPLOY_OP_ID.fetch_add(1, Ordering::SeqCst);
        assert!(
            deploy_superseded(7),
            "after a cancel bump, the captured run is superseded"
        );
        // expected == 0 is the unstamped sentinel — never cancellable.
        assert!(
            !deploy_superseded(0),
            "unstamped (0) exec is never superseded"
        );
    }

    /// S-3 / SAFETY-02 / D-29 regression: a `password = "…"` line streamed from
    /// `cat vpn.toml` through `emit_log` must NOT carry the secret into either
    /// deploy-log sink. We assert on the REAL sink output — the exact `(stderr,
    /// event)` strings produced by `format_deploy_log_line`, the single seam both
    /// `eprintln!` and the event emit consume — not on `sanitize()` in isolation,
    /// so a future change that bypasses the seam fails this test.
    #[test]
    fn deploy_log_seam_redacts_password_before_both_sinks() {
        let secret = "S3cr3t";
        let message = format!("password = \"{secret}\"");

        let (stderr_line, event_message) = format_deploy_log_line("info", &message);

        assert!(
            !stderr_line.contains(secret),
            "stderr sink leaked the password: {stderr_line}"
        );
        assert!(
            !event_message.contains(secret),
            "deploy-log event sink leaked the password: {event_message}"
        );
    }

    /// The seam must not mangle ordinary (non-secret) log lines — sanitize is a
    /// no-op on lines that are not `key = value`-shaped, and the stderr prefix
    /// stays byte-identical so nothing scraping stderr/percent-parsing changes.
    #[test]
    fn deploy_log_seam_preserves_plain_lines() {
        let (stderr_line, event_message) =
            format_deploy_log_line("info", "Installing systemd unit 60%");

        assert_eq!(
            stderr_line,
            "[deploy-log] [info] Installing systemd unit 60%"
        );
        assert_eq!(event_message, "Installing systemd unit 60%");
    }

    // ── WIZARD-06 / D-01: enable_firewall / enable_fail2ban serde defaults ──

    /// D-01: a deploy payload that OMITS the two hardening keys must still default
    /// them to ON — a legacy wizard (pre-WIZARD-06) that never sends them must STILL
    /// provision ufw + fail2ban, not silently skip them. A payload that explicitly
    /// sends `false` must be honoured (operator opted out). This pins the
    /// `#[serde(default = "default_true")]` contract: missing → true, false → false.
    #[test]
    fn endpoint_settings_security_defaults() {
        // Minimal payload OMITTING enable_firewall / enable_fail2ban → both default ON.
        let omitted = r#"{
            "listenAddress": "0.0.0.0:443",
            "vpnUsername": "user",
            "vpnPassword": "secret",
            "certType": "letsencrypt",
            "domain": "vpn.example.com"
        }"#;
        let s: EndpointSettings =
            serde_json::from_str(omitted).expect("omitted payload deserializes");
        assert!(
            s.enable_firewall,
            "omitted enable_firewall must default to true (D-01)"
        );
        assert!(
            s.enable_fail2ban,
            "omitted enable_fail2ban must default to true (D-01)"
        );

        // Payload that explicitly opts OUT → both false (operator's choice honoured).
        let disabled = r#"{
            "listenAddress": "0.0.0.0:443",
            "vpnUsername": "user",
            "vpnPassword": "secret",
            "certType": "selfsigned",
            "domain": "",
            "enableFirewall": false,
            "enableFail2ban": false
        }"#;
        let s: EndpointSettings =
            serde_json::from_str(disabled).expect("disabled payload deserializes");
        assert!(
            !s.enable_firewall,
            "explicit enableFirewall=false must be honoured"
        );
        assert!(
            !s.enable_fail2ban,
            "explicit enableFail2ban=false must be honoured"
        );
    }

    // ── single-auth-method decision (D-06 — the auth-bleed root fix) ──

    /// D-06: an explicit "password" choice attempts ONLY the password — even if a
    /// key is ALSO present (the wizard's pre-fix bleed: both fields populated). This
    /// is the exact "key rejected even though the password works" scenario: with the
    /// fix, the key is never tried.
    #[test]
    fn auth_plan_password_attempts_password_only_even_with_key_present() {
        assert_eq!(
            auth_plan(
                Some("password"),
                /*has_key=*/ true,
                /*has_password=*/ true
            ),
            AuthAttempt::PasswordOnly
        );
    }

    /// D-06: an explicit "key" choice attempts ONLY the key — even if a password is
    /// ALSO present. The backend never falls through to the password.
    #[test]
    fn auth_plan_key_attempts_key_only_even_with_password_present() {
        assert_eq!(
            auth_plan(
                Some("key"),
                /*has_key=*/ true,
                /*has_password=*/ true
            ),
            AuthAttempt::KeyOnly
        );
    }

    #[test]
    fn a_refused_login_says_what_the_server_takes_instead() {
        use russh::client::AuthResult;
        use russh::MethodKind::{KeyboardInteractive, Password, PublicKey};
        let refusal = |left: &[russh::MethodKind], partial_success, tried| {
            let answer = AuthResult::Failure {
                remaining_methods: left.into(),
                partial_success,
            };
            judge_login(answer, tried, "REFUSED").unwrap_err()
        };
        assert_eq!(
            judge_login(AuthResult::Success, Password, "REFUSED"),
            Ok(())
        );
        for left in [
            &[PublicKey, Password][..],
            &[PublicKey, KeyboardInteractive],
            &[],
        ] {
            assert_eq!(refusal(left, false, Password), "REFUSED", "{left:?}");
            assert_eq!(refusal(left, false, PublicKey), "REFUSED", "{left:?}");
        }
        assert_eq!(refusal(&[PublicKey], false, Password), PASSWORD_LOGIN_OFF);
        assert_eq!(refusal(&[PublicKey], false, PublicKey), "REFUSED");
        // The first half of a login that takes a key and a password.
        for (left, tried) in [(Password, PublicKey), (PublicKey, Password)] {
            assert_eq!(refusal(&[left], true, tried), ANOTHER_LOGIN_REQUIRED);
        }
    }

    /// Port 1 of this PC answers nothing: whatever is wrong with the key is said before that.
    #[tokio::test]
    async fn a_key_that_cannot_be_used_is_refused_before_the_network() {
        let gone = "stored-key:0123456789abcdef0123456789abcdef";
        for (path, data, method, code) in [
            (Some("C:/no/such/key.pem"), None, None, "file"),
            (Some(gone), None, Some("key"), "stored"),
            (None, Some("ssh-ed25519 AAAA"), None, "public"),
            (None, None, Some("key"), "missing"),
        ] {
            let user = "operator";
            let (host, limits) = ("127.0.0.1", CONNECT_LIMITS);
            let answer = ssh_connect_verified(host, 1, user, "", path, data, method, None, limits);
            let error = answer.await.err().expect("no login");
            assert_eq!(error, format!("SSH_KEY_REENTER_REQUIRED|{code}"));
        }
    }

    /// Back-compat: an internal caller passing no auth_method keeps the legacy
    /// try-key-then-password sequence (so existing non-wizard flows are unchanged).
    #[test]
    fn auth_plan_none_is_legacy_sequence() {
        assert_eq!(auth_plan(None, true, true), AuthAttempt::LegacySequence);
        // An unrecognized value is treated conservatively as legacy, not a panic.
        assert_eq!(
            auth_plan(Some("bogus"), true, true),
            AuthAttempt::LegacySequence
        );
    }
}

#[cfg(test)]
mod host_key_trust_tests {
    //! SEC-09 regression tests for the host-key approval paths (see 38-SSH-AUDIT.md).
    use super::compatibility_tests::{generated_key, LoopbackServer, WayToServer};
    use super::server::server_ssh_key::generate_ssh_keypair;
    use super::*;

    const HOST: &str = "server.example.test:22";

    /// A server key as the handshake would offer it, plus its fingerprint.
    fn offered_key() -> (russh::keys::PublicKeyOrCertificate, String) {
        let generated = generate_ssh_keypair("host-key-trust-test").expect("generate server key");
        let parsed = russh::keys::decode_secret_key(&generated.private_pem, None)
            .expect("parse generated key");
        (
            russh::keys::PublicKeyOrCertificate::from(parsed.public_key().clone()),
            generated.fingerprint,
        )
    }

    /// A pin-store path in a temp folder of its own. The folder is removed when the value is
    /// dropped, so no run leaves a folder per test behind.
    struct PinStore {
        dir: std::path::PathBuf,
        file: std::path::PathBuf,
    }

    impl std::ops::Deref for PinStore {
        type Target = std::path::Path;

        fn deref(&self) -> &std::path::Path {
            &self.file
        }
    }

    impl AsRef<std::path::Path> for PinStore {
        fn as_ref(&self) -> &std::path::Path {
            &self.file
        }
    }

    impl Drop for PinStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A pin-store path no other test shares (one folder per test, in the temp folder).
    fn store_path(tag: &str) -> PinStore {
        let dir = std::env::temp_dir().join(format!("tt-hostkey-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("test folder");
        let file = dir.join("known_hosts.json");
        PinStore { dir, file }
    }

    fn handler(file: &std::path::Path, policy: UnknownKeyPolicy) -> SshHandler {
        SshHandler {
            host_key: HOST.to_string(),
            window: None,
            answer_limit: CONNECT_LIMITS.answer,
            first_use: Arc::default(),
            unknown_key: policy,
            known_hosts_file: file.to_path_buf(),
            known_hosts_unreadable: Arc::new(AtomicBool::new(false)),
            host_key_changed: Arc::new(AtomicBool::new(false)),
            verified_fingerprint: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    fn pinned(file: &std::path::Path) -> Option<String> {
        load_known_hosts_at(file).ok()?.get(HOST).cloned()
    }

    #[test]
    fn a_connection_without_an_app_window_gets_the_reject_policy() {
        assert_eq!(
            UnknownKeyPolicy::for_app_presence(false),
            UnknownKeyPolicy::Reject
        );
        assert_eq!(
            UnknownKeyPolicy::for_app_presence(true),
            UnknownKeyPolicy::AskUser
        );
    }

    #[test]
    fn each_policy_maps_to_its_own_unknown_key_action() {
        assert_eq!(UnknownKeyPolicy::Reject.action(), UnknownKeyAction::Reject);
        assert_eq!(UnknownKeyPolicy::AskUser.action(), UnknownKeyAction::Ask);
        assert_eq!(
            UnknownKeyPolicy::AcceptForTest.action(),
            UnknownKeyAction::AcceptAndRecord
        );
    }

    #[tokio::test]
    async fn an_unknown_key_with_no_user_to_ask_is_rejected_and_not_pinned() {
        let file = store_path("reject");
        let (key, _fingerprint) = offered_key();
        let mut h = handler(&file, UnknownKeyPolicy::Reject);
        let accepted = client::Handler::check_server_key(&mut h, &key)
            .await
            .expect("the check itself does not fail");
        assert!(!accepted, "a key nobody approved must not be trusted");
        assert!(!file.exists(), "a rejected key must not create a pin store");
        assert!(
            !h.host_key_changed.load(Ordering::SeqCst),
            "an unknown key is not a changed key"
        );
    }

    #[tokio::test]
    async fn the_test_only_policy_accepts_and_records_an_unknown_key() {
        let file = store_path("accept");
        let (key, fingerprint) = offered_key();
        let mut h = handler(&file, UnknownKeyPolicy::AcceptForTest);
        let accepted = client::Handler::check_server_key(&mut h, &key)
            .await
            .expect("the check itself does not fail");
        assert!(accepted);
        assert_eq!(pinned(&file), Some(fingerprint));
    }

    #[tokio::test]
    async fn a_judged_key_records_the_fingerprint_the_pool_re_checks() {
        // G-38-14: the pool compares this value with the pin on every reuse.
        let file = store_path("verified-record");
        let (key, fingerprint) = offered_key();
        let mut h = handler(&file, UnknownKeyPolicy::AcceptForTest);
        assert!(client::Handler::check_server_key(&mut h, &key)
            .await
            .unwrap());
        let seen = h.verified_fingerprint.lock().unwrap().clone();
        assert_eq!(seen, Some(fingerprint.clone()), "accepted key is recorded");

        let mut again = handler(&file, UnknownKeyPolicy::Reject);
        assert!(client::Handler::check_server_key(&mut again, &key)
            .await
            .unwrap());
        let seen = again.verified_fingerprint.lock().unwrap().clone();
        assert_eq!(seen, Some(fingerprint), "a matching pin is recorded");

        let (other, _) = offered_key();
        let mut changed = handler(&file, UnknownKeyPolicy::Reject);
        assert!(!client::Handler::check_server_key(&mut changed, &other)
            .await
            .unwrap());
        assert_eq!(
            *changed.verified_fingerprint.lock().unwrap(),
            None,
            "a rejected key is never recorded as verified"
        );
    }

    #[tokio::test]
    async fn a_changed_key_is_still_rejected_under_every_policy() {
        // D-12: no policy accepts a key that differs from the pinned one.
        let file = store_path("changed");
        let (first, fingerprint) = offered_key();
        let (second, _) = offered_key();
        let mut h = handler(&file, UnknownKeyPolicy::AcceptForTest);
        assert!(client::Handler::check_server_key(&mut h, &first)
            .await
            .unwrap());
        let mut h = handler(&file, UnknownKeyPolicy::AcceptForTest);
        assert!(!client::Handler::check_server_key(&mut h, &second)
            .await
            .unwrap());
        assert!(h.host_key_changed.load(Ordering::SeqCst));
        assert_eq!(
            pinned(&file),
            Some(fingerprint),
            "the pin keeps the first key"
        );
    }

    #[test]
    fn the_cancel_benchmark_connection_asks_the_user_like_every_other_door() {
        // H2: the one production caller that used to pass `None`.
        // A CRLF working copy (core.autocrlf) must not break the "\n}\n" end marker.
        let source = include_str!("../commands/ssh_commands.rs").replace("\r\n", "\n");
        let start = source
            .find("pub async fn server_cancel_benchmark")
            .expect("the command exists");
        let end = source[start..].find("\n}\n").expect("end of fn") + start;
        let body = &source[start..end];
        assert!(body.contains("app: tauri::AppHandle"));
        assert!(body.contains(".acquire(&params, Some(app.clone()))"));
        assert!(!body.contains(".acquire(&params, None)"));
    }

    #[test]
    fn the_unknown_key_arm_has_no_log_line_naming_the_host_or_fingerprint() {
        // E-10 / D-29: the old auto-accept line printed both.
        let source = include_str!("mod.rs");
        let start = source
            .find("impl client::Handler for SshHandler")
            .expect("handler impl");
        let end = source[start..]
            .find("// \u{2500}\u{2500}\u{2500} Shared SSH helpers")
            .unwrap()
            + start;
        let arm = &source[start..end];
        assert!(!arm.contains("auto-accepted"));
        assert!(!arm.contains("New host"));
    }

    // ── E-16 / H8: the pin store survives a crash and a damaged file never resets it ──

    fn put(file: &std::path::Path, text: &str) {
        std::fs::write(file, text).expect("write fixture");
    }

    fn leftover_temp_files(file: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect()
    }

    #[test]
    fn a_missing_pin_store_reads_as_empty_a_truncated_one_is_an_error() {
        let file = store_path("load");
        assert_eq!(load_known_hosts_at(&file), Ok(KnownHosts::new()));

        put(&file, "{");
        assert_eq!(
            load_known_hosts_at(&file),
            Err("SSH_KNOWN_HOSTS_UNREADABLE")
        );

        put(&file, "");
        assert_eq!(
            load_known_hosts_at(&file),
            Err("SSH_KNOWN_HOSTS_UNREADABLE"),
            "an empty file is a crash remnant, not a store with no pins"
        );

        put(&file, r#"{"a.example.test:22":"SHA256:abc"}"#);
        let loaded = load_known_hosts_at(&file).expect("valid store");
        assert_eq!(
            loaded.get("a.example.test:22").map(String::as_str),
            Some("SHA256:abc")
        );
    }

    #[test]
    fn a_pin_store_that_cannot_be_opened_as_a_file_is_an_error_not_an_empty_map() {
        // A folder where the file should be: present, but not readable as the store.
        let file = store_path("load-dir");
        std::fs::create_dir(&file).expect("folder in place of the file");
        assert_eq!(
            load_known_hosts_at(&file),
            Err("SSH_KNOWN_HOSTS_UNREADABLE")
        );
    }

    #[tokio::test]
    async fn a_corrupt_pin_store_rejects_the_connection_and_stays_byte_identical() {
        for policy in [UnknownKeyPolicy::Reject, UnknownKeyPolicy::AcceptForTest] {
            let file = store_path("corrupt-check");
            put(&file, "{\"server.example.test:22\": \"SHA256:pinned");
            let before = std::fs::read(&file).unwrap();
            let (key, _) = offered_key();
            let mut h = handler(&file, policy);
            let accepted = client::Handler::check_server_key(&mut h, &key)
                .await
                .unwrap();
            assert!(
                !accepted,
                "a key must not be judged against a damaged store"
            );
            assert!(h.known_hosts_unreadable.load(Ordering::SeqCst));
            assert!(!h.host_key_changed.load(Ordering::SeqCst));
            assert_eq!(std::fs::read(&file).unwrap(), before);
            assert!(leftover_temp_files(&file).is_empty());
        }
    }

    #[tokio::test]
    async fn an_accepted_key_that_cannot_be_pinned_still_rejects_the_connection() {
        // The folder does not exist, so the pin cannot be written: no unpinned success.
        let store = store_path("unwritable");
        let file = store
            .parent()
            .unwrap()
            .join("missing-folder")
            .join("known_hosts.json");
        let (key, _) = offered_key();
        let mut h = handler(&file, UnknownKeyPolicy::AcceptForTest);
        let accepted = client::Handler::check_server_key(&mut h, &key)
            .await
            .unwrap();
        assert!(!accepted);
        assert!(h.known_hosts_unreadable.load(Ordering::SeqCst));
    }

    #[test]
    fn a_saved_pin_store_round_trips_and_leaves_no_temp_file() {
        let file = store_path("save");
        let mut hosts = KnownHosts::new();
        hosts.insert(HOST.to_string(), "SHA256:one".to_string());
        save_known_hosts_at(&file, &hosts).expect("save");
        assert_eq!(load_known_hosts_at(&file), Ok(hosts.clone()));
        hosts.insert("b.example.test:22".to_string(), "SHA256:two".to_string());
        save_known_hosts_at(&file, &hosts).expect("overwrite");
        assert_eq!(load_known_hosts_at(&file), Ok(hosts));
        assert!(leftover_temp_files(&file).is_empty());
    }

    #[test]
    fn a_failed_write_leaves_the_previous_pin_store_intact_and_no_temp_file() {
        let file = store_path("save-fails");
        let mut old = KnownHosts::new();
        old.insert(HOST.to_string(), "SHA256:old".to_string());
        save_known_hosts_at(&file, &old).expect("first save");
        let before = std::fs::read(&file).unwrap();

        let mut new = KnownHosts::new();
        new.insert(HOST.to_string(), "SHA256:new".to_string());
        // Somebody holds the file and shares neither writing nor deleting, so it cannot be replaced.
        let held = std::os::windows::fs::OpenOptionsExt::share_mode(
            std::fs::OpenOptions::new().read(true),
            1,
        )
        .open(&*file)
        .expect("hold the file");
        assert_eq!(
            save_known_hosts_at(&file, &new),
            Err("SSH_KNOWN_HOSTS_UNREADABLE")
        );
        drop(held);
        assert_eq!(std::fs::read(&file).unwrap(), before);
        assert!(leftover_temp_files(&file).is_empty());
    }

    // ── SEC-BIND-01: the pins lie in the protected tree ──

    /// The place of an earlier build and the protected folder of one test.
    fn two_places(tag: &str) -> (PinStore, std::path::PathBuf) {
        let old = store_path(tag);
        let dir = old.dir.join("protected");
        std::fs::create_dir(&dir).expect("the protected folder");
        (old, dir)
    }

    const PIN: &str = r#"{"server.example.test:22":"SHA256:pinned"}"#;
    const PLANTED: &str = r#"{"server.example.test:22":"SHA256:planted"}"#;

    #[test]
    fn the_pins_of_an_earlier_build_are_taken_over_once() {
        let (old, dir) = two_places("takeover");
        put(&old, PIN);
        let file = pin_store_in(&dir, &old, || false).expect("taken over");
        assert_eq!(file, dir.join("known_hosts.json"));
        assert_eq!(pinned(&file).as_deref(), Some("SHA256:pinned"));
        assert_eq!(std::fs::read_to_string(&*old).unwrap(), PIN, "left alone");

        put(&old, PLANTED);
        let again = pin_store_in(&dir, &old, || panic!("asked for nothing")).expect("the store");
        assert_eq!(pinned(&again).as_deref(), Some("SHA256:pinned"));
        assert!(leftover_temp_files(&file).is_empty());
    }

    #[test]
    fn a_file_planted_after_a_start_without_pins_hands_in_no_key() {
        let (old, dir) = two_places("takeover-none");
        let file = pin_store_in(&dir, &old, || false).expect("an empty store");
        assert_eq!(load_known_hosts_at(&file), Ok(KnownHosts::new()));
        assert!(file.exists() && !old.exists());

        put(&old, PLANTED);
        assert_eq!(pin_store_in(&dir, &old, || false).as_ref(), Ok(&file));
        assert_eq!(pinned(&file), None);
    }

    #[test]
    fn a_damaged_old_store_is_never_an_empty_one_and_is_not_read_again() {
        let (old, dir) = two_places("takeover-damaged");
        put(&old, "{ not json");
        let file = pin_store_in(&dir, &old, || false).expect("the protected file");
        let refused = Err("SSH_KNOWN_HOSTS_UNREADABLE");
        assert_eq!(load_known_hosts_at(&file), refused);

        put(&old, PLANTED);
        assert_eq!(pin_store_in(&dir, &old, || false).as_ref(), Ok(&file));
        assert_eq!(load_known_hosts_at(&file), refused, "the old place is read");
        // The way out is the user's: every server asks for its key again.
        assert_eq!(
            forget_known_host_at(&file, "server.example.test", 22),
            Ok(())
        );
        assert_eq!(load_known_hosts_at(&file), Ok(KnownHosts::new()));
    }

    #[test]
    fn an_old_store_somebody_holds_is_taken_over_later() {
        let (old, dir) = two_places("takeover-held");
        put(&old, PIN);
        let held = std::os::windows::fs::OpenOptionsExt::share_mode(
            std::fs::OpenOptions::new().read(true),
            0,
        )
        .open(&*old)
        .expect("hold the file");
        assert_eq!(
            pin_store_in(&dir, &old, || false),
            Err("SSH_KNOWN_HOSTS_UNREADABLE")
        );
        assert!(!dir.join("known_hosts.json").exists(), "asked again later");
        drop(held);
        let file = pin_store_in(&dir, &old, || false).expect("taken over");
        assert_eq!(pinned(&file).as_deref(), Some("SHA256:pinned"));
    }

    #[test]
    fn while_the_first_launch_offer_waits_the_old_store_is_used_and_not_taken_over() {
        let (old, dir) = two_places("takeover-offer");
        assert_eq!(pin_store_in(&dir, &old, || true), Ok(old.file.clone()));
        assert!(!dir.join("known_hosts.json").exists());
        // The answer brings the pins of the other install.
        put(&old, PIN);
        let file = pin_store_in(&dir, &old, || false).expect("taken over");
        assert_eq!(pinned(&file).as_deref(), Some("SHA256:pinned"));
    }

    #[test]
    fn without_a_safe_folder_nothing_is_trusted() {
        crate::protected_dir::force_failure_for_test(Some("acl"));
        let answers = (
            known_hosts_path().err(),
            pinned_fingerprint("server.example.test", 22).err(),
            forget_known_host("server.example.test", 22).err(),
        );
        crate::protected_dir::force_failure_for_test(None);
        let refused = Some("SSH_KNOWN_HOSTS_UNREADABLE");
        assert_eq!(answers, (refused, refused, refused));
    }

    #[test]
    fn forgetting_a_key_in_a_damaged_store_starts_an_empty_one() {
        for damaged in ["{ not json", ""] {
            let file = store_path("forget-corrupt");
            put(&file, damaged);
            assert_eq!(
                forget_known_host_at(&file, "server.example.test", 22),
                Ok(())
            );
            assert_eq!(load_known_hosts_at(&file), Ok(KnownHosts::new()));
            assert!(leftover_temp_files(&file).is_empty());
        }

        // A store that cannot be read is not a damaged one: it may still hold every pin.
        let folder = store_path("forget-dir");
        std::fs::create_dir(&*folder).expect("folder in place of the file");
        assert_eq!(
            forget_known_host_at(&folder, "server.example.test", 22),
            Err("SSH_KNOWN_HOSTS_UNREADABLE")
        );
        assert!(folder.is_dir());
    }

    #[test]
    fn forgetting_a_key_removes_only_that_entry() {
        let file = store_path("forget-ok");
        let mut hosts = KnownHosts::new();
        hosts.insert(HOST.to_string(), "SHA256:one".to_string());
        hosts.insert(
            "other.example.test:22".to_string(),
            "SHA256:two".to_string(),
        );
        save_known_hosts_at(&file, &hosts).unwrap();

        assert_eq!(
            forget_known_host_at(&file, "server.example.test", 22),
            Ok(())
        );
        let left = load_known_hosts_at(&file).unwrap();
        assert!(!left.contains_key(HOST));
        assert!(left.contains_key("other.example.test:22"));

        // Nothing pinned, no file at all: nothing to forget, and no file is created.
        let none = store_path("forget-missing");
        assert_eq!(
            forget_known_host_at(&none, "server.example.test", 22),
            Ok(())
        );
        assert!(!none.exists());
    }

    #[test]
    fn the_forget_command_reports_a_failure_to_the_frontend() {
        // Line-ending agnostic: the literal below is LF, a CRLF working copy is not.
        let source = include_str!("../commands/ssh_commands.rs").replace("\r\n", "\n");
        assert!(source.contains(
            "host: String,
    port: u16,
) -> Result<(), String> {
    // E-16"
        ));
    }

    // ── The connect around the check: what it waits for and what it reports ──

    /// The slot for the pending question is one for the whole process, so the tests that open a
    /// window take turns.
    static ONE_WINDOW: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    type Shown = Arc<StdMutex<Vec<(&'static str, String, String)>>>;

    /// Stands in for the app window: keeps every event with its host and fingerprint, and gives
    /// the answer after the pause. `None`: nobody answers.
    fn window_that_answers(answer: Option<(Duration, bool)>) -> (HostKeyWindow, Shown) {
        let shown = Shown::default();
        let seen = shown.clone();
        let window: HostKeyWindow = Box::new(move |event, question| {
            seen.lock()
                .unwrap()
                .push((event, question.host.clone(), question.fingerprint.clone()));
            if event != HOST_KEY_ASK_EVENT {
                return;
            }
            if let Some((pause, accepted)) = answer {
                tokio::spawn(async move {
                    tokio::time::sleep(pause).await;
                    confirm_host_key(accepted, question.host, question.fingerprint);
                });
            }
        });
        (window, shown)
    }

    /// Enough for a key exchange on this machine under load, short enough to outwait.
    const TEST_LIMITS: ConnectLimits = ConnectLimits {
        network: Duration::from_secs(2),
        answer: Duration::from_secs(20),
        ..CONNECT_LIMITS
    };

    async fn connect_to(
        server: &LoopbackServer,
        window: Option<HostKeyWindow>,
        file: &std::path::Path,
        limits: ConnectLimits,
    ) -> Result<Option<String>, String> {
        let host = server.address.ip().to_string();
        connect_checked(
            &host,
            server.address.port(),
            window,
            file.to_path_buf(),
            limits,
        )
        .await
        .map(|(_, verified)| verified.lock().unwrap().clone())
    }

    fn pin_of(server: &LoopbackServer, file: &std::path::Path) -> Option<String> {
        load_known_hosts_at(file)
            .ok()?
            .remove(&server.address.to_string())
    }

    #[tokio::test]
    async fn a_user_who_reads_longer_than_the_connect_limit_still_connects() {
        let _turn = ONE_WINDOW.lock().await;
        let server = LoopbackServer::start(&generated_key()).await;
        let file = store_path("slow-reader");
        let pause = TEST_LIMITS.network + Duration::from_secs(1);
        let (window, shown) = window_that_answers(Some((pause, true)));

        let verified = connect_to(&server, Some(window), &file, TEST_LIMITS).await;

        assert_eq!(verified, Ok(Some(server.fingerprint.clone())));
        assert_eq!(pin_of(&server, &file), Some(server.fingerprint.clone()));
        assert_eq!(
            *shown.lock().unwrap(),
            [(
                HOST_KEY_ASK_EVENT,
                server.address.to_string(),
                server.fingerprint.clone()
            )],
            "an answered window is not closed a second time"
        );
    }

    #[tokio::test]
    async fn a_declined_key_is_not_reported_as_a_changed_one() {
        let _turn = ONE_WINDOW.lock().await;
        let server = LoopbackServer::start(&generated_key()).await;
        let file = store_path("declined");
        let (window, shown) = window_that_answers(Some((Duration::ZERO, false)));

        let refused = connect_to(&server, Some(window), &file, TEST_LIMITS).await;

        assert_eq!(refused, Err("SSH_HOST_KEY_NOT_ACCEPTED".to_string()));
        assert!(!file.exists(), "a declined key is not pinned");
        assert_eq!(shown.lock().unwrap().len(), 1);
        assert_eq!(server.auth_attempts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_window_nobody_answered_is_closed_and_its_late_answer_pins_nothing() {
        let _turn = ONE_WINDOW.lock().await;
        let server = LoopbackServer::start(&generated_key()).await;
        let file = store_path("unanswered");
        let (window, shown) = window_that_answers(None);
        let limits = ConnectLimits {
            answer: Duration::from_millis(100),
            ..TEST_LIMITS
        };

        let refused = connect_to(&server, Some(window), &file, limits).await;

        assert_eq!(refused, Err("SSH_HOST_KEY_NOT_ACCEPTED".to_string()));
        let question = |event| {
            (
                event,
                server.address.to_string(),
                server.fingerprint.clone(),
            )
        };
        assert_eq!(
            *shown.lock().unwrap(),
            [
                question(HOST_KEY_ASK_EVENT),
                question(HOST_KEY_EXPIRED_EVENT)
            ],
            "the window closes with the question it asked"
        );
        confirm_host_key(true, server.address.to_string(), server.fingerprint.clone());
        assert!(!file.exists(), "a late answer pins nothing");
    }

    #[tokio::test]
    async fn a_new_key_with_no_window_to_ask_through_is_not_reported_as_a_changed_one() {
        let server = LoopbackServer::start(&generated_key()).await;
        let file = store_path("no-window");
        assert_eq!(
            connect_to(&server, None, &file, TEST_LIMITS).await,
            Err("SSH_HOST_KEY_NOT_ACCEPTED".to_string())
        );
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn a_changed_key_keeps_its_own_code_and_opens_no_window() {
        let server = LoopbackServer::start(&generated_key()).await;
        let file = store_path("changed-connect");
        let pinned = KnownHosts::from([(server.address.to_string(), "SHA256:old".to_string())]);
        save_known_hosts_at(&file, &pinned).expect("save");
        let (window, shown) = window_that_answers(Some((Duration::ZERO, true)));

        let refused = connect_to(&server, Some(window), &file, TEST_LIMITS).await;

        assert_eq!(refused, Err("SSH_HOST_KEY_CHANGED".to_string()));
        assert!(shown.lock().unwrap().is_empty());
        assert_eq!(load_known_hosts_at(&file), Ok(pinned));
        assert_eq!(server.auth_attempts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_failed_connect_names_the_unreadable_store_code() {
        // The check itself returns a bool, so the connect maps the handler flag to the code.
        let server = LoopbackServer::start(&generated_key()).await;
        let file = store_path("damaged-connect");
        put(&file, "{ damaged");
        let (window, shown) = window_that_answers(Some((Duration::ZERO, true)));

        let refused = connect_to(&server, Some(window), &file, TEST_LIMITS).await;

        assert_eq!(refused, Err("SSH_KNOWN_HOSTS_UNREADABLE".to_string()));
        assert!(shown.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_server_that_says_nothing_still_ends_at_the_connect_limit() {
        let silent = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback");
        let port = silent.local_addr().unwrap().port();
        let limits = ConnectLimits {
            network: Duration::from_millis(100),
            ..TEST_LIMITS
        };
        let result = connect_checked(
            "127.0.0.1",
            port,
            None,
            store_path("silent").to_path_buf(),
            limits,
        )
        .await;
        assert_eq!(
            result.map(|_| ()),
            Err(format!("SSH_TIMEOUT|127.0.0.1:{port}"))
        );
    }

    /// A connection whose key is known, up to the login, over a way that can be cut.
    async fn connection_over(
        way: &WayToServer,
        server: &LoopbackServer,
        limits: ConnectLimits,
    ) -> client::Handle<SshHandler> {
        // Several tests come here at the same time, and each way has a port of its own.
        let file = store_path(&format!("cut-on-the-way-{}", way.address.port()));
        let pinned = KnownHosts::from([(way.address.to_string(), server.fingerprint.clone())]);
        save_known_hosts_at(&file, &pinned).expect("save");
        let (host, port) = (way.address.ip().to_string(), way.address.port());
        let connected = connect_checked(&host, port, None, file.to_path_buf(), limits).await;
        connected.map_err(|code| panic!("{code}")).unwrap().0
    }

    async fn password_login(
        handle: &mut client::Handle<SshHandler>,
        server: &LoopbackServer,
        limit: Duration,
    ) -> Result<(), String> {
        let (target, user, plan) = ("host:22", "operator", AuthAttempt::PasswordOnly);
        log_in(handle, target, user, &server.password, None, plan, limit).await
    }

    #[tokio::test]
    async fn a_login_that_is_cut_on_the_way_ends_at_its_limit() {
        let server = LoopbackServer::start(&generated_key()).await;
        let way = WayToServer::to(server.address).await;
        let mut handle = connection_over(&way, &server, TEST_LIMITS).await;
        way.cut();

        let limit = Duration::from_millis(200);
        let login = password_login(&mut handle, &server, limit).await;

        assert_eq!(login, Err("SSH_TIMEOUT|host:22".to_string()));
        assert_eq!(server.auth_attempts.load(Ordering::SeqCst), 0);
    }

    /// Told to every card that waits, a wrong password would send the user looking for another one.
    #[tokio::test]
    async fn a_login_that_breaks_off_is_no_wrong_password() {
        let server = LoopbackServer::start(&generated_key()).await;
        let way = WayToServer::to(server.address).await;
        let mut handle = connection_over(&way, &server, TEST_LIMITS).await;
        way.cut();

        let (login, ()) = tokio::join!(
            password_login(&mut handle, &server, TEST_LIMITS.login),
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                drop(way);
            }
        );

        assert_eq!(login, Err("SSH_AUTH_ERROR|connection lost".to_string()));
        assert_eq!(server.auth_attempts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_server_that_hangs_up_on_a_wrong_password_has_refused_it() {
        let server = LoopbackServer::start_with_attempts(&generated_key(), 1).await;
        let way = WayToServer::to(server.address).await;
        let mut handle = connection_over(&way, &server, TEST_LIMITS).await;
        let refused = Err("SSH_PASSWORD_REJECTED".to_string());

        for _ in 0..2 {
            let plan = AuthAttempt::PasswordOnly;
            let login = log_in(
                &mut handle,
                "host:22",
                "operator",
                "wrong",
                None,
                plan,
                TEST_LIMITS.login,
            );
            assert_eq!(login.await, refused);
        }
        assert!(handle.is_closed(), "the second one came after the goodbye");
        assert_eq!(server.auth_attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_server_without_a_free_session_is_alive() {
        let server = LoopbackServer::start(&generated_key()).await;
        let way = WayToServer::to(server.address).await;
        let mut handle = connection_over(&way, &server, TEST_LIMITS).await;
        let login = password_login(&mut handle, &server, TEST_LIMITS.login).await;
        assert_eq!(login, Ok(()));

        server.no_free_session.store(true, Ordering::SeqCst);

        assert!(restart::still_answers(&handle).await);
    }

    #[tokio::test]
    async fn a_command_over_a_connection_that_is_cut_ends_with_the_signs_of_life() {
        let server = LoopbackServer::start(&generated_key()).await;
        let way = WayToServer::to(server.address).await;
        let limits = ConnectLimits {
            keepalive: Duration::from_millis(100),
            ..TEST_LIMITS
        };
        let mut handle = connection_over(&way, &server, limits).await;
        let login = password_login(&mut handle, &server, TEST_LIMITS.login).await;
        assert_eq!(login, Ok(()));
        // The answers count: a server that is there keeps its connection.
        tokio::time::sleep(limits.keepalive * 8).await;
        let answer = exec_command_quiet(&handle, "read-panel-status").await;
        assert_eq!(answer, Ok(("panel-output\n".to_string(), 7)));

        way.cut();
        let command = exec_command_quiet(&handle, "read-panel-status");
        let ended = tokio::time::timeout(Duration::from_secs(5), command).await;

        let error = ended.expect("the command ends").expect_err("no answer");
        assert!(error.starts_with("SSH_CHANNEL_FAILED|"), "{error}");
        assert!(handle.is_closed(), "the pool makes a new one");
    }

    #[tokio::test]
    async fn after_the_answer_the_connect_gets_one_whole_limit_and_no_more() {
        let limit = Duration::from_millis(60);
        let question = FirstUseQuestion::default();
        let closed = StdMutex::new(None);
        let hangs_after_the_answer = async {
            assert!(question.open());
            tokio::time::sleep(limit * 4).await;
            question.close();
            *closed.lock().unwrap() = Some(Instant::now());
            std::future::pending::<()>().await
        };

        let done = within_connect_limit(hangs_after_the_answer, limit, &question).await;

        assert!(done.is_none(), "a connect that hangs is given up");
        let since_the_answer = closed.lock().unwrap().expect("the window was answered");
        assert!(since_the_answer.elapsed() >= limit);
    }

    /// russh goes on without the one who asked: the key can arrive after the panel was left.
    #[tokio::test]
    async fn a_connect_that_nobody_waits_for_any_more_opens_no_window() {
        let question = FirstUseQuestion::default();
        let hangs = std::future::pending::<()>();
        let left = tokio::time::timeout(
            Duration::from_millis(20),
            within_connect_limit(hangs, Duration::from_secs(60), &question),
        );
        assert!(left.await.is_err());
        assert!(!question.open());
    }

    #[tokio::test]
    async fn a_correct_password_works_after_the_server_hung_up_during_the_answer() {
        let _turn = ONE_WINDOW.lock().await;
        // Stands for a short `LoginGraceTime`: the server closes a connection it hears nothing on.
        let patience = Duration::from_secs(1);
        let server = LoopbackServer::start_with_patience(&generated_key(), patience).await;
        let file = store_path("server-hung-up");
        let (window, shown) = window_that_answers(Some((patience * 2, true)));

        let (mut handle, _) = connect_checked(
            &server.address.ip().to_string(),
            server.address.port(),
            Some(window),
            file.to_path_buf(),
            TEST_LIMITS,
        )
        .await
        .map_err(|code| panic!("{code}"))
        .unwrap();
        let login = handle
            .authenticate_password("operator", server.password.as_str())
            .await;

        assert!(
            matches!(login, Ok(client::AuthResult::Success)),
            "{login:?}"
        );
        assert_eq!(server.auth_attempts.load(Ordering::SeqCst), 1);
        assert_eq!(
            shown.lock().unwrap().len(),
            1,
            "the key is asked about once"
        );
    }

    #[tokio::test]
    async fn two_connects_to_one_new_server_share_the_question_and_the_answer() {
        let _turn = ONE_WINDOW.lock().await;
        let server = LoopbackServer::start(&generated_key()).await;
        let file = store_path("two-connects");
        let answer = Some((Duration::from_millis(500), true));
        let (one_window, one_shown) = window_that_answers(answer);
        let (other_window, other_shown) = window_that_answers(answer);

        let (one, other) = tokio::join!(
            connect_to(&server, Some(one_window), &file, TEST_LIMITS),
            connect_to(&server, Some(other_window), &file, TEST_LIMITS),
        );

        assert_eq!(one, Ok(Some(server.fingerprint.clone())));
        assert_eq!(other, Ok(Some(server.fingerprint.clone())));
        let windows = one_shown.lock().unwrap().len() + other_shown.lock().unwrap().len();
        assert_eq!(windows, 1, "one window for both");
        assert!(pending_question().is_none());
    }

    #[tokio::test]
    async fn a_connect_that_gave_up_opens_no_window_and_pins_nothing() {
        let _turn = ONE_WINDOW.lock().await;
        let file = store_path("gave-up");
        let (window, shown) = window_that_answers(Some((Duration::ZERO, true)));
        let (key, _) = offered_key();
        let mut late = SshHandler {
            window: Some(window),
            ..handler(&file, UnknownKeyPolicy::AskUser)
        };
        assert_eq!(late.first_use.time_left(TEST_LIMITS.network), None);

        let accepted = client::Handler::check_server_key(&mut late, &key).await;

        assert!(matches!(accepted, Ok(false)));
        assert!(shown.lock().unwrap().is_empty());
        assert!(!file.exists());
    }

    #[test]
    fn keys_confirmed_at_the_same_moment_are_all_pinned() {
        let file = store_path("same-moment");
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|threads| {
            for n in 0..8 {
                let (file, start) = (&file, &start);
                threads.spawn(move || {
                    // Every key twice: two connects to one server share the answer.
                    let mut h = handler(file, UnknownKeyPolicy::AskUser);
                    h.host_key = format!("server-{}.example.test:22", n / 2);
                    start.wait();
                    assert!(h.pin_confirmed("SHA256:new"));
                });
            }
        });
        assert_eq!(load_known_hosts_at(&file).map(|hosts| hosts.len()), Ok(4));
    }

    #[test]
    fn a_confirmed_key_leaves_the_pins_written_meanwhile_alone() {
        let file = store_path("confirmed-late");
        let h = handler(&file, UnknownKeyPolicy::AskUser);
        let other = "other.example.test:22".to_string();
        let written_meanwhile = KnownHosts::from([(other.clone(), "SHA256:other".to_string())]);
        save_known_hosts_at(&file, &written_meanwhile).expect("save");
        assert!(h.pin_confirmed("SHA256:new"));
        let both = KnownHosts::from([
            (other, "SHA256:other".to_string()),
            (HOST.to_string(), "SHA256:new".to_string()),
        ]);
        assert_eq!(load_known_hosts_at(&file), Ok(both.clone()));

        // Another key was pinned for this server meanwhile: it is a changed key now (D-12).
        assert!(!h.pin_confirmed("SHA256:third"));
        assert!(h.host_key_changed.load(Ordering::SeqCst));
        assert_eq!(load_known_hosts_at(&file), Ok(both));
    }

    // ── H1: an answer applies only to the question it was given for ──

    fn pending_for(
        host: &str,
        fingerprint: &str,
    ) -> (Option<PendingVerify>, oneshot::Receiver<bool>) {
        let mut slot = None;
        let (rx, is_new) = set_pending(&mut slot, host, fingerprint);
        assert!(is_new);
        (slot, rx)
    }

    #[test]
    fn an_answer_for_the_same_host_and_fingerprint_is_delivered() {
        let (mut slot, mut rx) = pending_for("a.example.test:22", "SHA256:x");
        assert!(answer_pending(
            &mut slot,
            true,
            "a.example.test:22",
            "SHA256:x"
        ));
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(slot.is_none(), "an answered question is taken");
    }

    #[test]
    fn a_decline_for_the_same_question_is_delivered_as_false() {
        let (mut slot, mut rx) = pending_for("a.example.test:22", "SHA256:x");
        assert!(answer_pending(
            &mut slot,
            false,
            "a.example.test:22",
            "SHA256:x"
        ));
        assert_eq!(rx.try_recv(), Ok(false));
    }

    #[test]
    fn a_mismatched_host_or_fingerprint_delivers_nothing_and_keeps_the_question() {
        for (host, fingerprint) in [
            ("b.example.test:22", "SHA256:x"),
            ("a.example.test:22", "SHA256:y"),
            ("", ""),
        ] {
            let (mut slot, mut rx) = pending_for("a.example.test:22", "SHA256:x");
            assert!(!answer_pending(&mut slot, true, host, fingerprint));
            assert!(slot.is_some(), "the pending question stays");
            assert_eq!(
                rx.try_recv(),
                Err(oneshot::error::TryRecvError::Empty),
                "nothing was delivered, so the check will time out and reject"
            );
        }
    }

    #[test]
    fn answering_with_nothing_pending_does_nothing() {
        let mut slot = None;
        assert!(!answer_pending(
            &mut slot,
            true,
            "a.example.test:22",
            "SHA256:x"
        ));
        assert!(slot.is_none());
    }

    #[test]
    fn a_second_question_replaces_the_first_and_the_first_check_rejects() {
        let (mut slot, mut first_rx) = pending_for("a.example.test:22", "SHA256:x");
        let (mut second_rx, is_new) = set_pending(&mut slot, "b.example.test:22", "SHA256:y");
        assert!(is_new);
        assert_eq!(
            first_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed),
            "the dropped sender closes the first channel, which check_server_key reads as reject"
        );
        // The first dialog's late answer must not decide the second question.
        assert!(!answer_pending(
            &mut slot,
            true,
            "a.example.test:22",
            "SHA256:x"
        ));
        assert_eq!(
            second_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        assert!(answer_pending(
            &mut slot,
            true,
            "b.example.test:22",
            "SHA256:y"
        ));
        assert_eq!(second_rx.try_recv(), Ok(true));
    }

    #[test]
    fn a_question_that_ran_out_of_time_goes_with_everybody_who_joined_it() {
        let (mut slot, _first_rx) = pending_for("a.example.test:22", "SHA256:x");
        let (mut joined, is_new) = set_pending(&mut slot, "a.example.test:22", "SHA256:x");
        assert!(!is_new, "its window is open already");
        assert_eq!(
            joined.try_recv(),
            Err(oneshot::error::TryRecvError::Empty),
            "the same question waits with the first one"
        );

        // The time of an older question ran out: the one on the screen stays.
        expire_pending(&mut slot, "b.example.test:22", "SHA256:x");
        assert!(slot.is_some());

        expire_pending(&mut slot, "a.example.test:22", "SHA256:x");
        assert!(slot.is_none());
        assert_eq!(
            joined.try_recv(),
            Err(oneshot::error::TryRecvError::Closed),
            "nobody waits for a window that is gone"
        );
    }
}
