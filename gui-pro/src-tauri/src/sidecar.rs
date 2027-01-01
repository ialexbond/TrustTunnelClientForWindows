use chrono::{DateTime, Local};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tauri::Emitter;
use tauri::Manager;
use tauri_plugin_shell::process::{CommandChild, CommandEvent};
use tauri_plugin_shell::ShellExt;

use crate::commands::{
    vpn::{set_vpn_status, VpnStatus},
    AppState,
};

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x08000000;

// ─── Phase 2 Plan 05 (D-08/D-09/D-11): lifecycle markers ─────────────────────
//
// The observability slice surfaces the minimum lifecycle event set on the
// existing `vpn-log` channel so a DEV build can mirror them to the F12 console
// (D-08) and the user can paste them back. EVERY new marker is a FIXED/derived
// phrase — built only from compile-time text + a non-secret PID (A2) — so a
// credential or raw config text can NEVER reach the channel (D-09 / D-29 /
// CR-01 / Pitfall 6). The marker builders below are the single source of those
// phrases; their secret-safety is spy-tested in this module's `tests`.
//
// D-11: these verbose lifecycle markers are a DEV-build-only aid. The emit sites
// gate the `vpn-log` emission behind `cfg!(debug_assertions)` (via
// `emit_lifecycle_marker`) so a shipped RELEASE build never streams them — only
// the markers that already drive REAL behavior (e.g. the connect-timeout /
// reconnect-gave-up status flow) keep emitting unconditionally.

/// Fixed "connect start" marker (no config path / credential — D-09).
fn connect_start_marker() -> &'static str {
    "[vpn] connect start"
}

/// Derived "sidecar spawned, pid {pid}" marker. The PID is the real OS PID of
/// trusttunnel_client.exe — non-secret (A2, already taskkill'd by PID elsewhere)
/// — and is the ONLY interpolated value; the config path is never included.
fn spawn_pid_marker(pid: u32) -> String {
    format!("[vpn] sidecar spawned, pid {pid}")
}

/// Fixed "handshake / connected" marker. ASCII-only (the markers are ASCII
/// diagnostic phrases — the user-facing wording lives in frontend i18n, not here).
fn handshake_marker() -> &'static str {
    "[vpn] handshake complete - connection up"
}

/// Fixed "connection drop detected" marker.
fn drop_detected_marker() -> &'static str {
    "[vpn] connection drop detected"
}

/// Fixed "sidecar killed on exit" marker.
fn killed_on_exit_marker() -> &'static str {
    "[vpn] sidecar killed on exit"
}

/// D-08 lifecycle marker (1): emit "connect start" on the `vpn-log` channel.
/// Public so `vpn_connect` (commands/vpn.rs) can fire it. Fixed phrase — no
/// config path / credential (D-09). DEV-gated (D-11).
pub fn emit_connect_start_marker(app: &tauri::AppHandle) {
    emit_lifecycle_marker(app, connect_start_marker(), "info");
}

/// D-08 lifecycle marker (8): emit "sidecar killed on exit" on the `vpn-log`
/// channel. Public so the kill call sites (vpn_disconnect command + tray quit
/// path) can fire it next to `kill_sidecar`, where the `AppHandle` is in scope
/// (`kill_sidecar` itself takes only the `SidecarChild`). DEV-gated (D-11).
pub fn emit_killed_on_exit_marker(app: &tauri::AppHandle) {
    emit_lifecycle_marker(app, killed_on_exit_marker(), "info");
}

/// Fixed "pre-flight offline" marker (02-09, UAT Gap #2). Emitted by `vpn_connect`
/// when the non-blocking pre-flight saw the network as unreachable. A FIXED phrase
/// — no config / server text (D-09/D-29) — DEV-gated (D-11). Public so the command
/// layer can fire it.
fn preflight_offline_marker() -> &'static str {
    "[vpn] pre-flight: network appears offline (connecting anyway)"
}

/// 02-09 (UAT Gap #2): emit the pre-flight-offline warning marker on the `vpn-log`
/// channel. WARNING ONLY — the connect proceeds regardless (cross-AI: never block).
pub fn emit_preflight_offline_marker(app: &tauri::AppHandle) {
    emit_lifecycle_marker(app, preflight_offline_marker(), "warn");
}

/// Emit a DEV-only verbose lifecycle marker on the `vpn-log` channel (D-11).
///
/// The marker is ALSO routed through `logging::sanitize()` as a defence-in-depth
/// belt (D-09) — the builders already produce fixed/derived phrases, so this is a
/// no-op in practice but guarantees the invariant holds even if a builder is
/// later edited carelessly. In a RELEASE build (`debug_assertions` off) this is a
/// no-op: the verbose mirror never streams in production.
fn emit_lifecycle_marker(app: &tauri::AppHandle, message: &str, level: &str) {
    if !cfg!(debug_assertions) {
        return;
    }
    let safe = crate::logging::sanitize(message);
    crate::logging::log_app(level.to_uppercase().as_str(), &safe);
    app.emit(
        "vpn-log",
        serde_json::json!({ "message": safe, "level": level }),
    )
    .ok();
}

/// Map a fatal sidecar log marker to a short, DERIVED error message for the
/// authoritative `VpnStatus::Error` event (RESEARCH A3, so the frontend can stop
/// guessing status from log text in plan 03).
///
/// D-29 / D-10 invariant: the returned string is a FIXED phrase keyed off the
/// marker kind — it NEVER echoes the raw matched log line, so it can never carry
/// a credential. The user-facing Russian text is still rendered by the frontend
/// i18n layer from the same status; this backend string is the authoritative,
/// secret-free signal.
///
/// Returns `None` when the line matches no known fatal marker.
///
/// The WinTUN adapter failure is deliberately NOT a fatal marker any more (G-03.1-7): it is not
/// final, so the app restarts the core instead of writing an immediate Error — see
/// `adapter_creation_failed` and the Terminated arm. Its trailing «Failed to create listener»
/// line is silenced by `handle_fatal_markers` when the reader task already saw the adapter failure.
fn fatal_marker_error(line: &str) -> Option<&'static str> {
    if line.contains("Authorization Required") {
        Some(crate::lifecycle::AUTHORIZATION_FAILED_PHRASE)
    } else if line.contains("Failed to create listener") {
        Some("Failed to start VPN tunnel")
    } else if line.contains("Connection refused") || line.contains("connection refused") {
        Some("Server refused the connection")
    } else {
        None
    }
}

/// Authoritative backend `VpnStatus::Error` detection for the fatal markers the
/// frontend used to guess from log text (RESEARCH A3 / CR-01). Routing these
/// through `set_vpn_status` is the safety pre-condition that lets the frontend
/// log-parse be deleted without regressing error visibility.
///
/// CR-01 fix: the sidecar emits and parses log lines on BOTH stdout and stderr,
/// and the deleted frontend code matched these markers on EVERY `vpn-log` event
/// regardless of source. Relying on "errors only go to stderr" was an unverified
/// assumption about the external sidecar binary, so this helper is called from
/// both the Stdout and Stderr arms — a fatal marker on EITHER stream now sets
/// `VpnStatus::Error`.
///
/// WR-02 fix: the fatal-marker check and the config-parse check are mutually
/// exclusive (`else if` + single early return) so one line can never emit two
/// conflicting status events.
///
/// D-29 / D-10 invariant: the surfaced message is a fixed DERIVED phrase keyed off
/// the marker kind — it NEVER echoes a raw credential.
///
/// HIGH (01-REVIEWS.md): the config-parse branch USED to forward a
/// sliced RAW backend message (`&trimmed[pos..]` — everything from "Failed parsing
/// configuration" onward) wrapped as "Config error: ...". A malformed config TOML
/// can embed a credential (e.g. an auth/password field), so that raw slice could
/// carry a secret into the `error` field of the `vpn-status` event AND into the
/// frontend trace log (useVpnEvents.ts). That broke D-29's "no secrets in the log
/// channel" the same way an un-sanitized fatal marker would. The fix: hold the
/// config-parse branch to the SAME rule as the four fatal markers — emit a fixed,
/// secret-free DERIVED phrase, never the raw backend text.
const CONFIG_PARSE_ERROR: &str = "Configuration parse error. Check your config file.";

fn config_parse_error(line: &str) -> Option<&'static str> {
    if line.contains("Failed parsing configuration") {
        Some(CONFIG_PARSE_ERROR)
    } else {
        None
    }
}

/// The core's own tag on the line it prints when Windows did not create the WinTUN adapter
/// (`os_tunnel_win.cpp`: `WintunCreateAdapter: <strerror>`).
const ADAPTER_CREATE_TAG: &str = "WintunCreateAdapter:";

/// The core's own text on the follow-up line of the same failure
/// (`client.cpp`: `Failed to initialize tunnel: Unable to create wintun adapter`).
const ADAPTER_UNABLE_TAG: &str = "Unable to create wintun adapter";

/// Is this core log line part of the «Windows did not create the WinTUN adapter» failure
/// (G-03.1-7)?
///
/// Matches the core's own fixed tags only. The `<strerror>` half of the first line is the text
/// Windows itself produces, so it is localized (English «cannot find the file», Russian «Не удается
/// найти указанный файл»); depending on it would make the classifier work on one Windows language
/// only. The normal path's `WintunOpenAdapter:` debug line carries a similar strerror but is NOT a
/// failure, and «Unable to init wintun library» is a missing DLL, a different failure that a
/// retry cannot fix — neither contains these tags.
fn adapter_creation_failed(line: &str) -> bool {
    line.contains(ADAPTER_CREATE_TAG) || line.contains(ADAPTER_UNABLE_TAG)
}

/// The fixed app.log phrase for one scheduled adapter retry. D-29: numbers only — no core text,
/// no path, no secret.
fn adapter_retry_log_line(attempt: u32, max: u32) -> String {
    format!(
        "[vpn] WinTUN adapter was not created — restarting the core, retry {attempt} of {max} (G-03.1-7)"
    )
}

/// Latch the adapter failure for this reader task and log the first sighting once.
///
/// Called from both stream arms before `handle_fatal_markers`, so a failure line on either stream
/// counts and the trailing «Failed to create listener» that follows it is already silenced. The
/// phrase is fixed (D-29); the core's own line stays in the sidecar log where it already goes.
fn note_adapter_failure(line: &str, adapter_failure_seen: &mut bool) {
    if !*adapter_failure_seen && adapter_creation_failed(line) {
        *adapter_failure_seen = true;
        crate::logging::log_app(
            "INFO",
            "[vpn] Windows did not create the WinTUN adapter — the core will exit; the app decides on a retry (G-03.1-7)",
        );
    }
}

/// Parse the core's own `Error: <code> <text>` line (`errlog(g_logger, "Error: {} {}",
/// event->error.code, text)` in `trusttunnel_client.cpp`, emitted right before
/// `stop_trusttunnel_client()`) into a stable, secret-free ASCII reason code (AUD-08 /
/// D-04). Only a FIXED set of `VpnErrorCode` values (`core/include/vpn/vpn.h`) map to a
/// known reason; every other code — AND the code itself, AND the `text` half of the
/// line — is discarded (D-29/D-10). `None` means either no `"Error: "` marker was found
/// on this line, or the code after it is not one of the paired core's known failures.
///
/// Deliberately does NOT match the recovery line's `error=N` shape (`Waiting recovery:
/// to next=…ms error=N …`) — that string never contains the literal `"Error: "` marker
/// (different case, no colon-space after the field name), so the search finds nothing
/// on it and this function correctly returns `None`.
///
/// The marker must also START a word: the core writes it after `": "` or a space, while a
/// Win32 diagnostic such as `GetLastError: 5 (Access is denied.)` ends in the same seven
/// bytes with a letter before them — and 5 there is ERROR_ACCESS_DENIED, not the core's
/// auth failure. A bare substring search would have named the wrong cause (deep review of
/// AUD-08, L-1), so an occurrence glued to a preceding letter or digit is skipped and the
/// next one on the line is tried.
pub(crate) fn core_exit_error_reason(line: &str) -> Option<&'static str> {
    const MARKER: &str = "Error: ";
    let (at, _) = line
        .match_indices(MARKER)
        .find(|(i, _)| *i == 0 || !line.as_bytes()[*i - 1].is_ascii_alphanumeric())?;
    let after = &line[at + MARKER.len()..];
    let bytes = after.as_bytes();
    // At most 2 ASCII digits (the paired v1.3.0 core uses 0-11) — longer runs (e.g. a
    // Windows socket error like "10054") must NOT truncate-match a shorter known code.
    let mut len = 0usize;
    while len < bytes.len() && len < 2 && bytes[len].is_ascii_digit() {
        len += 1;
    }
    if len == 0 {
        return None;
    }
    if bytes.get(len).is_some_and(u8::is_ascii_digit) {
        return None; // a 3rd digit follows — this is a longer number, not a known code
    }
    // IN-01 (03-REVIEW.md): a zero-padded 2-digit run ("07") is not, strictly, one of the
    // exact textual codes this function's own doc comment promises to recognise — the core
    // never emits a leading zero in practice, but reject it explicitly rather than silently
    // parsing it the same as its unpadded form ("7").
    if len == 2 && bytes[0] == b'0' {
        return None;
    }
    // The digit run must end at whitespace or end-of-line (the format is "N text" or
    // just "N"), never run straight into other characters ("Error: abc" has zero
    // leading digits already caught above; this guards a form like "Error: 6x").
    if !matches!(bytes.get(len), None | Some(b' ')) {
        return None;
    }
    let code: u8 = after[..len].parse().ok()?;
    match code {
        6 | 10 => Some(crate::lifecycle::CORE_SERVER_UNREACHABLE_REASON),
        5 => Some(crate::lifecycle::CORE_AUTH_FAILED_REASON),
        7 => Some(crate::lifecycle::CORE_CERTIFICATE_FAILED_REASON),
        8 => Some(crate::lifecycle::CORE_CERTIFICATE_NOT_YET_VALID_REASON),
        9 => Some(crate::lifecycle::SIDECAR_EXIT_REASON),
        2 => Some(crate::lifecycle::CORE_INVALID_SETTINGS_REASON),
        3 => Some(crate::lifecycle::CORE_ADDRESS_IN_USE_REASON),
        11 => Some(crate::lifecycle::CORE_FATAL_CONNECTIVITY_REASON),
        _ => None,
    }
}

/// The core's line about a server that took the TCP connection and gave the first TLS message no
/// answer (`net/src/tcp_socket.cpp`, `on_no_answer`). It asks twice, in two forms.
const HELLO_UNANSWERED_TAG: &str = "ClientHello is not answered";

/// How app.log begins the line about a connection that did not come about. The incident report looks
/// for it.
pub(crate) const NOT_CONNECTED_TAG: &str = "[vpn] not connected: ";

/// Says in app.log which connection did not come about and why. `reason` is the code or the fixed
/// phrase the window gets.
pub(crate) fn log_not_connected(
    state: &crate::commands::AppState,
    config_name: &str,
    reason: &str,
) {
    let protocol = {
        let ctx = state.session_context.lock();
        let ctx = ctx.unwrap_or_else(|e| e.into_inner());
        ctx.facts
            .as_ref()
            .and_then(|facts| crate::session_override::protocol_in_use(facts, false))
    };
    let whom = crate::drop_journal::server_and_protocol(Some(config_name), protocol);
    crate::logging::log_app(
        "WARN",
        &format!("{NOT_CONNECTED_TAG}{whom}, reason={reason}"),
    );
}

fn handle_fatal_markers(
    trimmed: &str,
    app: &tauri::AppHandle,
    my_generation: u64,
    // Phase 19 UAT (G-19-6, Option B): THIS session's config DISPLAY NAME, captured at reader-task
    // spawn, so a SUPERSEDED session's failure plate can name the server that ACTUALLY failed rather
    // than the live config_path (which has moved to the fallback server). D-29: display name only.
    my_config_name: &str,
    // G-19-6 (Option B): a per-reader-task latch so a burst of fatal lines from a dead session fires
    // the superseded error plate AT MOST ONCE (the normal-path Error write is edge-triggered by
    // maybe_fire, so only the superseded direct-fire path needs this).
    superseded_error_plate_fired: &mut bool,
    // G-03.1-7: the reader task already saw this core's WinTUN adapter failure. Its exit is decided
    // by the retry logic in the Terminated arm (restart, or one honest error when the budget is
    // used up), so the trailing «Failed to create listener» line of the same failure must write
    // no Error of its own — that would end «Подключение...» before the retry could run.
    adapter_failure_seen: bool,
    // G-03.1-10 (deep review #4): a user stop is in progress. The core now stops through its own
    // Ctrl+C handler and prints its teardown lines; one of them may carry a pending error. A stop
    // the user asked for must never raise an error plate or an Error status.
    user_stop_in_progress: bool,
) {
    if adapter_failure_seen {
        return;
    }
    if user_stop_in_progress {
        return;
    }
    // A fatal marker (auth/refused/…) OR the config-parse marker. Both write the SAME fixed DERIVED
    // phrase — NEVER the raw `&trimmed[pos..]` slice, which could carry a credential out of a malformed
    // config (D-29). `.or_else` keeps the original precedence (fatal markers first) and the
    // single early return keeps a line from double-emitting (WR-02).
    // Record the clock diagnosis before process-exit polling can observe a dead child.
    // Both log streams use this path, and the existing intent/generation guards apply.
    let Some(derived) = fatal_marker_error(trimmed)
        .or_else(|| config_parse_error(trimmed))
        .or_else(|| {
            core_exit_error_reason(trimmed)
                .filter(|reason| *reason == crate::lifecycle::CORE_CERTIFICATE_NOT_YET_VALID_REASON)
        })
    else {
        return;
    };
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    // 3.1 R-GEN (Phase 19 UAT G-19-6): gate the fatal-marker Error write on THIS session's
    // generation, exactly like the Terminated arm (terminated_arm_may_write_status) and the
    // connect-timeout watchdog already do. This was the ONE Error writer missing the guard. Without
    // it, a SUPERSEDED sidecar's late fatal log line — drained by this reader task AFTER a newer
    // connect (a fallback / seamless-switch revert / auto-switch to a healthy server) bumped the
    // generation and repointed AppState.config_path — wrote Error onto a session it no longer owns.
    // That both (a) NAMED THE WRONG SERVER in the desktop error plate (notify::maybe_fire resolves the
    // plate name from the LIVE config_path, now the healthy server) and (b) flipped the fresh session's
    // Connecting/Connected back to Error.
    let live_generation = state
        .connection_generation
        .load(std::sync::atomic::Ordering::SeqCst);
    if !crate::lifecycle::is_current_generation(my_generation, live_generation) {
        // SUPERSEDED: this session is dead — its pid-gated housekeeping still runs in the Terminated
        // arm. Do NOT write vpn_status (it would corrupt the fresh session that now owns the adapter).
        // Option B (owner): still tell the user the FAILED server's name via a dedicated plate path
        // that names `my_config_name` (the config THIS session connected), NOT the live config_path.
        // Fire at most once per reader task (the latch) so a fatal-line burst cannot spam.
        crate::logging::log_app(
            "INFO",
            "[sidecar] superseded sidecar fatal marker — dropping Error status; firing a correctly-named error plate for the failed server (3.1 R-GEN, G-19-6)",
        );
        if !*superseded_error_plate_fired {
            *superseded_error_plate_fired = true;
            crate::notify::fire_superseded_error_plate(app, my_config_name);
        }
        return;
    }
    // R3/WR-01 + G-19-6 v5 (D2): a terminal Error already on `vpn_status` is AUTHORITATIVE — the
    // FIRST specific reason wins. A SECOND fatal marker from the SAME process must NOT re-stamp or
    // re-write: an Error→Error is not an edge, so maybe_fire's edge-triggered take would NOT consume the
    // re-stamp — it would LINGER with this dead server's name for a later unrelated Error to inherit.
    // Mirror the Terminated arm's `already_error` guard (which exists for the same reason) so the
    // CURRENT branch also stamps + writes AT MOST ONCE per failure.
    let already_error = state
        .vpn_status
        .lock()
        .ok()
        .map(|g| *g == VpnStatus::Error)
        .unwrap_or(false);
    if already_error {
        crate::logging::log_app(
            "INFO",
            "[sidecar] repeat fatal marker after a terminal Error — keeping the authoritative reason + stamp (R3/WR-01, G-19-6 D2)",
        );
        return;
    }
    // CURRENT session's genuine failure. G-19-6 v5: stamp THIS session's captured name so
    // notify::maybe_fire names the ConnectionError plate after the config that FAILED — NOT the live
    // config_path, which a CONCURRENT reconnect/switch-back can repoint to the healthy server between
    // this Error being decided and maybe_fire resolving the name (the wrong-server-name bug the log
    // proved: [fatal CURRENT my_name="16166"] → [maybe_fire … resolved_name="US relay7 PL"]). The
    // stamp is take-once (maybe_fire's edge-triggered take consumes/clears it). D-29: a display name only.
    if let Ok(mut g) = state.pending_error_config_name.lock() {
        *g = Some(my_config_name.to_string());
    }
    set_vpn_status(app, &state, VpnStatus::Error, Some(derived.to_string()));
}

/// Under a live reconnect supervisor the end of a core is no news for the status, and the
/// supervisor reads `last_error` as soon as the core is gone. So a refused certificate is written
/// down together with its line: without it the report calls a server unreachable that did answer.
/// No status is written, and only the core that holds the slot has a say.
fn note_refused_certificate(app: &tauri::AppHandle, my_generation: u64, my_pid: u32, reason: &str) {
    if reason != crate::lifecycle::CORE_CERTIFICATE_FAILED_REASON {
        return;
    }
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let live = state
        .connection_generation
        .load(std::sync::atomic::Ordering::SeqCst);
    let mine = state
        .sidecar_child
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|core| core.child.pid() == my_pid);
    if mine
        && crate::lifecycle::is_current_generation(my_generation, live)
        && state.reconnect_in_progress.is_live(my_generation)
    {
        crate::commands::vpn::record_failure_cause(&state, reason);
    }
}

pub struct SidecarChild {
    pub child: CommandChild,
    pub disconnecting: Arc<Mutex<bool>>,
    /// RAII handle to the KILL_ON_JOB_CLOSE Job Object this sidecar is assigned
    /// to (D-06 / STATUS-04). Keeping it alive == the OS kill stays armed for the
    /// connection's lifetime; dropping the `SidecarChild` (on kill or session
    /// end) closes the handle exactly once via `OwnedJobHandle::drop` — so there
    /// is NO manual `CloseHandle` anywhere.
    ///
    /// `None` is the explicit DEGRADED MODE: the job could not be assigned (the
    /// parent is already in a job under a debugger / CI / some launchers). That
    /// is logged + tolerated, never fatal — the PID-file fallback still cleans up.
    ///
    /// `#[allow(dead_code)]`: this field is a DROP-GUARD. It is never *read* — its
    /// entire purpose is to live as long as the `SidecarChild` so that
    /// `OwnedJobHandle::drop` runs (closing the handle == arming/triggering the OS
    /// kill) at exactly the right moment. clippy's dead-code lint can't see the
    /// Drop side-effect, so we silence it deliberately rather than weaken the type.
    #[allow(dead_code)]
    pub job: Option<crate::job_object::OwnedJobHandle>,
    /// Drop guard for the throwaway profile copy this core was started with (E-11). The reader
    /// releases it at the core's first start line (`release_runtime_copy`, D-03); otherwise it
    /// deletes the copy when the `SidecarChild` is dropped (kill, exit, teardown). `None` when the
    /// real profile was spawned or the copy was already released.
    pub override_copy: Option<crate::session_override::OverrideCopy>,
}

impl SidecarChild {
    /// Ends the core at once and does not wait for its end.
    ///
    /// `CommandChild::kill` did exactly this until tauri-plugin-shell 2.6; now it waits as well, and
    /// without a limit. A process that Windows cannot finish (a driver that keeps its I/O) would hold
    /// the caller with it: a disconnect, or the exit with the restore of the DNS settings still ahead.
    /// Whoever needs the end waits for it with a limit of its own (`kill_sidecar`).
    pub(crate) fn end_now(&self) -> bool {
        // `child` keeps a handle of the process open, so its number belongs to nobody else.
        terminate(self.child.pid())
    }
}

fn core_version_is_compatible(output: &str) -> bool {
    output.trim() == "trusttunnel_client 1.3.0"
}

async fn run_core_probe(
    binary: &std::path::Path,
    argument: &str,
) -> Result<std::process::Output, &'static str> {
    let mut probe = tokio::process::Command::new(binary);
    probe.arg(argument).kill_on_drop(true);
    #[cfg(windows)]
    probe.creation_flags(CREATE_NO_WINDOW);
    tokio::time::timeout(std::time::Duration::from_secs(5), probe.output())
        .await
        .map_err(|_| crate::lifecycle::CORE_VERSION_MISMATCH_REASON)?
        .map_err(|_| crate::lifecycle::CORE_VERSION_MISMATCH_REASON)
}

fn core_policy_help_is_compatible(exit_code: Option<i32>, output: &str) -> bool {
    // The official CLI prints --help and exits 1, while --version exits 0.
    matches!(exit_code, Some(0 | 1)) && crate::routing_policy::core_supports_overrides(output)
}

fn core_policy_version_is_compatible(exit_code: Option<i32>, output: &str) -> bool {
    exit_code == Some(0) && output.trim() == "1"
}

async fn verify_core_compatibility(binary: &std::path::Path) -> Result<(), &'static str> {
    // One total budget covers all probes. Dropping a timed-out probe kills its
    // process; none of these commands receives a config or opens a tunnel.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let version = run_core_probe(binary, "--version").await?;
        if !version.status.success()
            || !core_version_is_compatible(&String::from_utf8_lossy(&version.stdout))
        {
            return Err(crate::lifecycle::CORE_VERSION_MISMATCH_REASON);
        }
        let help = run_core_probe(binary, "--help").await?;
        if !core_policy_help_is_compatible(
            help.status.code(),
            &String::from_utf8_lossy(&help.stdout),
        ) {
            return Err(crate::lifecycle::CORE_VERSION_MISMATCH_REASON);
        }
        // An old CLI may treat an unknown argument as a request to start its
        // default config, so query only after help advertised this capability.
        let policy = run_core_probe(binary, "--routing-policy-version").await?;
        if !core_policy_version_is_compatible(
            policy.status.code(),
            &String::from_utf8_lossy(&policy.stdout),
        ) {
            return Err(crate::lifecycle::CORE_VERSION_MISMATCH_REASON);
        }
        Ok(())
    })
    .await
    .map_err(|_| crate::lifecycle::CORE_VERSION_MISMATCH_REASON)?
}

/// The core's `-l` level for one spawn (37.1 D-19, E-03): the ONE place a level is decided.
/// `spawn_trusttunnel` calls it, so every door (window, tray, auto-connect, failover walk,
/// recovery respawn, stall restart, adapter retry) gets the same answer and a fourth door can
/// never forget the verbose setting.
///
/// - `verbose` (the stored client verbose setting) wins and means `debug`. Not `trace`: trace
///   dumps a line per packet, which buries the drop it was switched on to explain (A11).
/// - Otherwise the door's requested level is kept, with `error` and `warn` raised to `info`:
///   «Successfully connected to endpoint» is an INFO line, and the app detects a connect from it,
///   so a quieter core would never report Connected.
/// - Anything else becomes `info`. The level is a process argument, so only fixed words get
///   through, never the requested text (SAFETY-01, whitelist first).
pub(crate) fn core_level(requested: &str, verbose: bool) -> &'static str {
    if verbose {
        return "debug";
    }
    match requested {
        "debug" => "debug",
        "trace" => "trace",
        _ => "info",
    }
}

pub async fn spawn_trusttunnel(
    app: &tauri::AppHandle,
    config_path: &str,
    log_level: &str,
    child_state: Arc<Mutex<Option<SidecarChild>>>,
    disconnecting: Arc<Mutex<bool>>,
    // 3.1 R-GEN (F12): the connection_generation of the session this sidecar belongs to (captured by
    // the caller AFTER its pre-spawn generation bump). The reader task uses it to drop the status
    // side effects of a SUPERSEDED child's late exit (see terminated_arm_may_write_status).
    session_generation: u64,
) -> Result<SidecarChild, Box<dyn std::error::Error>> {
    let shell = app.shell();

    // Numeric error codes changed in v1.1.11. Check every spawn, including
    // profiles without routing metadata, before the executable can open a tunnel.
    let binary = std::env::current_exe()
        .map_err(|_| crate::lifecycle::CORE_VERSION_MISMATCH_REASON)?
        .with_file_name(if cfg!(windows) {
            "trusttunnel_client.exe"
        } else {
            "trusttunnel_client"
        });
    verify_core_compatibility(&binary).await?;

    // Old cores ignore !entries. Refuse the mixed GUI/core pair before starting a tunnel.
    let policy_text = std::fs::read_to_string(config_path)
        .map_err(|_| "Could not read routing policy metadata")?;
    let policy_doc: toml::Value = policy_text
        .parse()
        .map_err(|_| "Could not parse routing policy metadata")?;
    if let Some(version) = policy_doc
        .get("routing_policy_version")
        .and_then(toml::Value::as_integer)
    {
        if version != 1 {
            return Err(crate::lifecycle::CORE_VERSION_MISMATCH_REASON.into());
        }
    }
    let my_hosts = crate::commands::ping::profile_endpoint_hosts(&policy_text);

    eprintln!("[sidecar] Spawning trusttunnel_client with prepared configuration");
    // G-03.1-10: never start a core while an earlier one is still running its own cleanup — it
    // would reuse the adapter that cleanup is about to remove (see CORE_STOPS_IN_FLIGHT).
    wait_for_core_stops_in_flight().await;
    let current = app.try_state::<AppState>().is_some_and(|state| {
        crate::lifecycle::respawn_may_store(
            session_generation,
            state
                .connection_generation
                .load(std::sync::atomic::Ordering::SeqCst),
            state
                .user_disconnect_requested
                .load(std::sync::atomic::Ordering::SeqCst),
        )
    });
    if !current {
        return Err("connect-superseded".into());
    }
    // G-03.1-10: the core must inherit "Ctrl+C enabled", or `kill_sidecar`'s graceful stop never
    // reaches its SIGINT handler (console_ctrl.rs).
    crate::console_ctrl::prepare_spawn();
    // 37.1 D-19 / E-03: the stored verbose setting is read here, at spawn time, so it reaches
    // every door and a running core is never touched by flipping it.
    let verbose = crate::app_settings::load_app_settings().client_verbose;
    let level = core_level(log_level, verbose);
    if verbose {
        eprintln!("[sidecar] core started with the verbose level (D-19)");
        crate::logging::log_app(
            "INFO",
            "[sidecar] core started with the verbose level (D-19)",
        );
    }
    // The event by which the app asks a core to hold the hotspot devices to the tunnel.
    let (name, value) = crate::hotspot::guard::core_env();
    let (mut rx, child) = shell
        .sidecar("trusttunnel_client")
        .map_err(|e| format!("Failed to create sidecar command: {e}"))?
        .args(["-c", config_path, "-l", level])
        .env(name, value)
        .spawn()
        .map_err(|e| format!("Failed to spawn sidecar: {e}"))?;
    crate::hotspot::guard::note_core_started(child.pid());
    eprintln!("[sidecar] Process spawned successfully");
    // IN-03: a new core starts with no stale stop mark. A mark of a process that is gone is undone;
    // one of a process still alive stays, because its reader may not have handled its exit yet and
    // still needs it for `stop=app-restart` and the teardown fold (round 2).
    reset_stale_stop_mark(&STOPPING_PID, process_is_alive);

    // D-08 lifecycle marker (2): sidecar spawn + PID. The PID is the only
    // interpolated value (non-secret — A2); the config path is never logged here.
    // DEV-gated via emit_lifecycle_marker (D-11).
    emit_lifecycle_marker(app, &spawn_pid_marker(child.pid()), "info");

    // D-06 / STATUS-04 — assign the freshly-spawned sidecar to a KILL_ON_JOB_CLOSE
    // Job Object so the OS terminates it whenever this app dies for ANY reason
    // (graceful quit, tray quit, panic, hard crash). `child.pid()` is the real OS
    // PID of trusttunnel_client.exe — the same PID `kill_sidecar` already taskkills
    // (A2). We keep the returned handle alive in `SidecarChild.job`.
    //
    // EXPLICIT degraded mode: if the assign fails (parent already
    // in a job under a debugger / CI / some launchers), we DO NOT abort the
    // connect. We log a fixed phrase + the failed Win32 call name (no secret, the
    // PID is non-secret — D-09) noting the Job Object is unavailable and cleanup
    // falls back to the PID file, then continue with `job: None`. A Job failure
    // must NEVER block connecting (D-06); the PID-file stale-cleanup still applies.
    let job = match crate::job_object::assign_to_kill_on_close_job(child.pid()) {
        Ok(handle) => {
            let msg = format!(
                "[vpn] sidecar PID {} assigned to KILL_ON_JOB_CLOSE job",
                child.pid()
            );
            eprintln!("{msg}");
            crate::logging::log_app("INFO", &msg);
            app.emit(
                "vpn-log",
                serde_json::json!({ "message": msg, "level": "info" }),
            )
            .ok();
            Some(handle)
        }
        Err(call) => {
            // `call` is a FIXED phrase naming the failed Win32 call (e.g.
            // "AssignProcessToJobObject failed") — never config text or a secret.
            let msg = format!(
                "[vpn] Job Object unavailable ({call}); falling back to PID-file cleanup (degraded mode)"
            );
            eprintln!("{msg}");
            crate::logging::log_app("WARN", &msg);
            app.emit(
                "vpn-log",
                serde_json::json!({ "message": msg, "level": "warn" }),
            )
            .ok();
            None
        }
    };

    let app_handle = app.clone();
    let disc_for_child = Arc::clone(&disconnecting);
    let disc_for_task = Arc::clone(&disc_for_child);
    let spawn_time = Instant::now();
    // AUDIT-2026-06-11 #4: capture THIS child's pid before spawning its reader
    // task. The Terminated arm uses it as the identity key for every shared-state
    // side effect (PID-file removal / sidecar_child slot clear / status write), so
    // a LATE Terminated from an OLD child can never act on a NEWER session's state.
    let my_pid = child.pid();
    // 3.1 R-GEN (F12): capture THIS session's generation alongside my_pid; the Terminated arm gates
    // its status writes on it so a superseded child's late exit cannot corrupt a newer session.
    let my_generation = session_generation;
    // Phase 19 UAT (G-19-6, Option B): capture THIS session's config DISPLAY NAME at spawn — resolved
    // from the config path this sidecar connected — so a SUPERSEDED session's fatal marker can fire an
    // error plate naming the server that ACTUALLY failed. By the time a superseded marker is drained,
    // the live AppState.config_path (what notify::maybe_fire reads) has moved to the fallback server,
    // so the live path names the WRONG server. D-29: display name only (never the .toml/host/password).
    let my_config_name =
        crate::commands::manifest::current_display_name(config_path).unwrap_or_default();
    tokio::spawn(async move {
        let mut dns_proxy_ready = false;
        // Connected gate: this sidecar starts the readiness probe (and so emits Connected) EXACTLY
        // ONCE per process lifetime, and only after it reported BOTH the endpoint handshake and its
        // TUN listener ready, in either order (G-03.1-7). The core creates the WinTUN adapter in
        // parallel with the endpoint connect, so the endpoint line alone does not prove a tunnel
        // exists. Without the once-per-process latch, `check_sidecar_markers` re-asserted Connected
        // on the NEXT stdout line after the connectivity monitor had moved the status to
        // Recovering/Reconnecting on a drop. A still-alive sidecar (e.g. the physical adapter was
        // disabled but the process is not dead yet) keeps logging; each line saw status !=
        // Connected and re-emitted Connected, overwriting «Восстановление» back to «Подключено» —
        // the stuck-green bug from UAT build 65692c test 4 (status said Connected while the network
        // was gone). The monitor/supervisor own every status transition after the first connect; a
        // respawned sidecar gets its own fresh task with a fresh gate and emits Connected for the
        // new session. Both stream arms feed the same value.
        let mut readiness = ConnectReadiness::default();

        // G-19-6 (Option B): fire the SUPERSEDED-session error plate AT MOST ONCE per reader task, so
        // a burst of fatal log lines from a dead session cannot spam the desktop with duplicate error
        // plates. The normal (current-generation) Error write is already edge-triggered by maybe_fire.
        let mut superseded_error_plate_fired = false;

        // G-03.1-7: latched when this core reported that Windows did not create the WinTUN adapter.
        // The core exits right after, never having connected; the Terminated arm reads the latch to
        // decide on a bounded restart. Both stream arms feed it, before `handle_fatal_markers`.
        let mut adapter_failure_seen = false;

        // AUD-08 / D-04: the core's own parsed reason, latched per reader task. A never-connected
        // exit's `Error: <code> <text>` line arrives on Stdout/Stderr BEFORE the `Terminated` event
        // that reads this latch, so it is captured here (last one wins) and consumed once in the Terminated arm below.
        let mut core_exit_reason: Option<&'static str> = None;
        let mut server_is_silent = false;

        // D-08 (supersedes the T-32 single-key collapse): one folder shared by both streams. When the
        // tunnel dies the C++ core emits THOUSANDS of identical "DNS proxy request id=N failed"
        // lines within milliseconds, and a process-routed app logs one `[ROUTE] ...` line per
        // connection; they push every useful line out of the 500-line panel buffer and bloat the
        // file. The first line of a key passes, its repeats are counted, and one `[fold] ...`
        // summary with the count and the first and last time replaces them. Marker/fatal parsing
        // below is NOT gated: it still sees every line.
        let mut folder = LineFolder::new();
        // DIAG-01: the core's own teardown flood (tens of thousands of lines in about a second) is
        // counted instead of written, but only while THIS core is the one being stopped.
        let mut teardown = TeardownFold::new();

        loop {
            // D-08: wake on an idle tick as well as on a core line. A run followed by silence (for
            // example right before a drop) must still get its summary, and without the tick it
            // would wait for the next core line, which may never come. This is safe because the
            // receiver is a tokio mpsc channel (tauri::async_runtime::Receiver is
            // tokio::sync::mpsc::Receiver), whose `recv` is cancel safe: an elapsed tick never
            // loses a line.
            let event = match tokio::time::timeout(FOLD_TICK, rx.recv()).await {
                Err(_) => {
                    let mut pending: Vec<FoldSummary> = teardown.flush().into_iter().collect();
                    pending.extend(folder.flush_quiet(Instant::now()));
                    emit_fold_summaries(&app_handle, &pending);
                    continue;
                }
                Ok(None) => break,
                Ok(Some(event)) => event,
            };
            match event {
                CommandEvent::Stdout(line) => {
                    let line_str = String::from_utf8_lossy(&line);
                    let trimmed = line_str.trim();

                    let received = Local::now();
                    let step = fold_core_line(
                        &mut teardown,
                        &mut folder,
                        trimmed,
                        STOPPING_PID.load(std::sync::atomic::Ordering::SeqCst) == my_pid,
                        Instant::now(),
                        &fold_clock(received),
                        received,
                    );
                    emit_fold_summaries(&app_handle, &step.summaries);

                    if step.pass {
                        emit_core_line(
                            &app_handle,
                            "[sidecar stdout]",
                            trimmed,
                            parse_log_level(trimmed),
                        );
                    }

                    // DD-11: record the core's DISCONNECTED line here, before the marker handling:
                    // check_sidecar_markers returns early on a user disconnect, and the state never
                    // goes through observe_core_state.
                    if is_disconnected_line(trimmed) {
                        note_core_disconnected(my_pid, Instant::now());
                    }

                    // D-03 / R-03: the core has read its profile once it logs its start line.
                    release_runtime_copy(&child_state, my_pid, trimmed);

                    check_sidecar_markers(
                        trimmed,
                        &app_handle,
                        &disc_for_task,
                        &mut dns_proxy_ready,
                        &mut readiness,
                        &spawn_time,
                        my_generation,
                        my_pid,
                    )
                    .await;

                    // G-03.1-7: latch the WinTUN adapter failure BEFORE the fatal-marker check so the
                    // trailing «Failed to create listener» of the same failure writes no Error.
                    note_adapter_failure(trimmed, &mut adapter_failure_seen);

                    // CR-01: a fatal marker can arrive on stdout too — run the
                    // authoritative Error detection here as well, not only on stderr.
                    // G-19-6: pass this session's generation + captured config name so a
                    // superseded child's late marker names the failed server (see handle_fatal_markers).
                    handle_fatal_markers(
                        trimmed,
                        &app_handle,
                        my_generation,
                        &my_config_name,
                        &mut superseded_error_plate_fired,
                        adapter_failure_seen,
                        disc_for_task.lock().map(|g| *g).unwrap_or(false)
                            || stopping_for_stall_restart(&app_handle, my_pid),
                    );

                    // AUD-08 / D-04: latch the core's own parsed reason (if this line is one).
                    if let Some(r) = core_exit_error_reason(trimmed) {
                        core_exit_reason = Some(r);
                        note_refused_certificate(&app_handle, my_generation, my_pid, r);
                    }
                    server_is_silent |= trimmed.contains(HELLO_UNANSWERED_TAG);
                }
                CommandEvent::Stderr(line) => {
                    let line_str = String::from_utf8_lossy(&line);
                    let trimmed = line_str.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let received = Local::now();
                    let step = fold_core_line(
                        &mut teardown,
                        &mut folder,
                        trimmed,
                        STOPPING_PID.load(std::sync::atomic::Ordering::SeqCst) == my_pid,
                        Instant::now(),
                        &fold_clock(received),
                        received,
                    );
                    emit_fold_summaries(&app_handle, &step.summaries);
                    if step.pass {
                        emit_core_line(
                            &app_handle,
                            "[sidecar stderr]",
                            trimmed,
                            parse_log_level(trimmed),
                        );
                    }

                    // DD-11: record the core's DISCONNECTED line here, before the marker handling:
                    // check_sidecar_markers returns early on a user disconnect, and the state never
                    // goes through observe_core_state.
                    if is_disconnected_line(trimmed) {
                        note_core_disconnected(my_pid, Instant::now());
                    }

                    // D-03 / R-03: the core has read its profile once it logs its start line.
                    release_runtime_copy(&child_state, my_pid, trimmed);

                    check_sidecar_markers(
                        trimmed,
                        &app_handle,
                        &disc_for_task,
                        &mut dns_proxy_ready,
                        &mut readiness,
                        &spawn_time,
                        my_generation,
                        my_pid,
                    )
                    .await;

                    // G-03.1-7: same latch as the Stdout arm, before the fatal-marker check.
                    note_adapter_failure(trimmed, &mut adapter_failure_seen);

                    // Authoritative backend Error for the fatal markers the frontend
                    // used to guess from log text (RESEARCH A3). Same helper as the
                    // Stdout arm (CR-01) — one place, both streams, single early
                    // return so a line can never double-emit (WR-02).
                    // G-19-6: superseded-marker guard + captured config name (Option B).
                    handle_fatal_markers(
                        trimmed,
                        &app_handle,
                        my_generation,
                        &my_config_name,
                        &mut superseded_error_plate_fired,
                        adapter_failure_seen,
                        disc_for_task.lock().map(|g| *g).unwrap_or(false)
                            || stopping_for_stall_restart(&app_handle, my_pid),
                    );

                    // AUD-08 / D-04: latch the core's own parsed reason (if this line is one) —
                    // same latch as the Stdout arm (both streams, CR-01's precedent).
                    if let Some(r) = core_exit_error_reason(trimmed) {
                        core_exit_reason = Some(r);
                        note_refused_certificate(&app_handle, my_generation, my_pid, r);
                    }
                    server_is_silent |= trimmed.contains(HELLO_UNANSWERED_TAG);
                }
                CommandEvent::Terminated(payload) => {
                    // Its firewall filters went with the process.
                    crate::hotspot::guard::note_core_ended(my_pid);
                    // D-08: the core is gone, so write what is still folded before anything else
                    // about the exit; a run of repeats right before the drop keeps its count.
                    let mut pending: Vec<FoldSummary> = teardown.flush().into_iter().collect();
                    pending.extend(folder.flush_all());
                    emit_fold_summaries(&app_handle, &pending);
                    // 37.2-10: read the app's own stop of THIS core before the marker is cleared; it
                    // names an app-initiated stop in the Terminated line below.
                    let stop_in_flight =
                        STOPPING_PID.load(std::sync::atomic::Ordering::SeqCst) == my_pid;
                    // DIAG-01: this pid has exited, so its stop is over. Only our own pid is
                    // cleared: a newer stop of another core must keep its marker.
                    let _ = STOPPING_PID.compare_exchange(
                        my_pid,
                        0,
                        std::sync::atomic::Ordering::SeqCst,
                        std::sync::atomic::Ordering::SeqCst,
                    );

                    // Clear PID file — process is gone.
                    //
                    // CR-01 (Phase 2 review): the PID is SAVED to the per-edition file
                    // `.sidecar-pro.pid` (via `sidecar_pid_path()` →
                    // `lifecycle::SIDECAR_PID_BASENAME`), but this arm used to remove the
                    // OLD shared name `.sidecar.pid`. That file never exists, so the
                    // removal was a no-op and `.sidecar-pro.pid` was left on disk pointing
                    // at a now-dead (and possibly OS-recycled) PID. The next connect's
                    // `kill_stale_sidecar()` would then `taskkill /F /PID <stale>` — which
                    // on Windows (PIDs recycle) could hit ANOTHER process, including a
                    // co-installed Light sidecar: exactly the cross-edition kill D-07 was
                    // added to prevent. Clean up the SAME per-edition basename we wrote.
                    //
                    // Phase 32: this used to compose the path itself by joining the basename
                    // onto the data root. It now calls the ONE accessor, because the data root
                    // and the pid directory stopped being the same folder in that phase — a
                    // second composition site here would have silently kept writing the pid
                    // file where the uninstaller no longer looks.
                    //
                    // 32-FIX-08: the accessor answers `None` when the executable's own directory
                    // cannot be resolved, in which case nothing was ever written — «no path» and
                    // «no file» are the same fact here, so both take the same do-nothing branch.
                    if let Some(pid_path) = crate::commands::vpn::sidecar_pid_path() {
                        // AUDIT-2026-06-11 #4: delete the PID file ONLY when it still records
                        // OUR OWN pid. A supervisor respawn (`respawn_sidecar`) or a fast
                        // manual reconnect may have already saved the NEW child's pid into the
                        // same per-edition file; this OLD child's late Terminated removing it
                        // unconditionally would strip the new session's crash-cleanup fallback
                        // (the next launch's `kill_stale_sidecar` would find nothing to sweep).
                        let pid_file_is_ours = std::fs::read_to_string(&pid_path)
                            .map(|contents| pid_file_records_pid(&contents, my_pid))
                            .unwrap_or(false);
                        if pid_file_is_ours {
                            let _ = std::fs::remove_file(&pid_path);
                        }
                    }

                    // Read "was connected" from the single owner (vpn_status), not a
                    // parallel bool — the mutator keeps both in sync this phase.
                    let state_opt = app_handle.try_state::<AppState>();
                    let was_connected = state_opt
                        .as_ref()
                        .and_then(|s| s.vpn_status.lock().ok().map(|g| *g == VpnStatus::Connected))
                        .unwrap_or(false);
                    let exit_code = payload.code.unwrap_or(-1);
                    let was_intentional = disconnecting.lock().map(|g| *g).unwrap_or(false);
                    let stop = stop_reason(stop_in_flight, was_intentional);
                    eprintln!("[sidecar] Process terminated with code {exit_code} (stop={stop}, was_connected={was_connected})");
                    crate::logging::log_app("INFO", &format!("Sidecar terminated: code={exit_code}, stop={stop}, was_connected={was_connected}"));

                    // Clear the sidecar child so VPN can be reconnected — but ONLY when
                    // the slot is empty (this child was already taken out: intentional
                    // disconnect / respawn kill) or still holds OUR OWN pid.
                    //
                    // AUDIT-2026-06-11 #4: this clear used to be UNCONDITIONAL. A LATE
                    // Terminated from an OLD child (its reader task can be queued behind
                    // a backlog of buffered Stdout events — the T-32 log spam) can run
                    // AFTER `respawn_sidecar` stored the NEW session's child. `*guard =
                    // None` then DROPS that new `SidecarChild`; the drop closes its
                    // KILL_ON_JOB_CLOSE `OwnedJobHandle` and the OS kills the freshly
                    // respawned sidecar mid-handshake — each killed child's late
                    // Terminated could poison the next attempt until the supervisor burnt
                    // all 10 attempts → Error("reconnect-gave-up"). Identity-gate the
                    // clear (and, below, every trailing side effect). Check + clear run
                    // under ONE lock acquisition so a respawn storing the new child can
                    // never interleave between them (same TOCTOU rule as WR-05).
                    let owns_shared_state = {
                        let mut guard = child_state.lock().unwrap_or_else(|e| e.into_inner());
                        let stored_pid = guard.as_ref().map(|c| c.child.pid());
                        let owns = terminated_arm_owns_state(my_pid, stored_pid);
                        if owns && stored_pid.is_some() {
                            *guard = None;
                            eprintln!("[sidecar] Cleared sidecar_child state");
                        }
                        owns
                    };
                    // 3.1 R-GEN (F12): the pid-gated PID-file cleanup + slot clear above are this
                    // child's own housekeeping and run regardless. But the SESSION-STATUS side effects
                    // below (Error/Disconnected write, supervisor handoff) must fire ONLY when this
                    // child still owns the LIVE session — it owns the slot (identity) AND its captured
                    // generation is still live. Under a rapid disconnect→connect churn the slot is
                    // TRANSIENTLY empty (owns==true) yet the generation has already advanced, so an OLD
                    // child's late non-zero exit would otherwise write Error("sidecar-exit") onto the
                    // fresh Connecting (the churn-log F12 window: the error lands between "Spawning..."
                    // and the new PID line). Read the live generation and gate both dimensions.
                    let live_generation = state_opt
                        .as_ref()
                        .map(|s| {
                            use std::sync::atomic::Ordering;
                            s.connection_generation.load(Ordering::SeqCst)
                        })
                        .unwrap_or(my_generation); // no AppState (unit context) → treat as current
                    if !crate::lifecycle::terminated_arm_may_write_status(
                        owns_shared_state,
                        my_generation,
                        live_generation,
                    ) {
                        if !owns_shared_state {
                            // AUDIT-2026-06-11 #4: a NEWER live child is STORED — that session owns
                            // the shared state now and its OWN reader task reports for it. Acting here
                            // would flip the new session's fresh Connecting to Error("sidecar-exit"),
                            // or hand a competing supervisor a drop that belongs to a dead session.
                            crate::logging::log_app(
                                "INFO",
                                "[sidecar] late Terminated from an old child — a newer child owns the state; skipping cleanup/status (AUDIT #4)",
                            );
                        } else {
                            // 3.1 R-GEN (F12): this child owns the (transiently empty) slot, but a
                            // newer session generation is live — a disconnect→connect churn superseded
                            // it. Drop the status write / supervisor handoff so its exit cannot corrupt
                            // the fresh Connecting. Its pid-gated cleanup already ran above.
                            crate::logging::log_app(
                                "INFO",
                                "[sidecar] superseded sidecar exit — a newer session generation is live; dropping status/supervisor (3.1 R-GEN, F12)",
                            );
                        }
                        continue;
                    }

                    // CORE-H3-02, CONN-DNS-03: this core was stopped to be restarted inside its connect. The
                    // restart owns the session: this exit must not write «Ошибка» or «Отключено»
                    // over «Подключение...», and must not start a supervisor next to the restart.
                    // The mark lives in the contact record keyed by this pid, so the next core's
                    // own exit is never mistaken for it.
                    if stopping_for_stall_restart(&app_handle, my_pid) {
                        crate::logging::log_app(
                            "INFO",
                            "[sidecar] core stopped for a restart inside the connect — the restart owns the session",
                        );
                        continue;
                    }

                    // Phase 40 (D-09, E-01, HOLD-CRASH, A2): the dying core is the hold core. It is
                    // asked about BEFORE the supervisor check below, because a give-up still holds
                    // the supervisor's slot while the hold core starts, and a hold core that dies in
                    // that moment must not go unnoticed behind a «held» label. Not an app stop (a
                    // respawn kill, the user's disconnect), which are not a death of the hold.
                    if !was_intentional && !stop_in_flight {
                        if let Some(state) = state_opt.as_ref() {
                            let (hold_core_dying, connected_once, profile, started_at) = {
                                let ctx = state
                                    .session_context
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                (
                                    ctx.overrides.hold_core,
                                    ctx.session_connected_once,
                                    ctx.facts.as_ref().map(|f| f.profile.clone()),
                                    ctx.hold_core_started_at,
                                )
                            };
                            if hold_core_dying {
                                let status_now =
                                    *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
                                let terminal = status_now == VpnStatus::Error
                                    || core_exit_reason
                                        .is_some_and(crate::lifecycle::is_terminal_reason);
                                let durable_intent = state
                                    .user_disconnect_requested
                                    .load(std::sync::atomic::Ordering::SeqCst);
                                let decision = crate::kill_switch_hold::hold_decision(
                                    &crate::connectivity::hold_facts_for(
                                        crate::kill_switch_hold::GiveUpPath::SidecarTerminated,
                                        connected_once,
                                        profile.as_ref(),
                                        terminal,
                                        durable_intent,
                                    ),
                                );
                                if hold_core_restart_due(
                                    decision,
                                    started_at,
                                    Instant::now(),
                                    crate::connectivity::core_finds_a_way_out(),
                                ) {
                                    crate::logging::log_app(
                                        "WARN",
                                        "[hold] the hold core ended, starting one more (HOLD-CRASH)",
                                    );
                                    // The block was installed before the adapter and died with this
                                    // core, so «held» must not stay up for a core that is gone (EC-66).
                                    // The status is not Connected, so the falling edge raises no plate;
                                    // the new hold core raises it again with its own marker.
                                    crate::commands::vpn::set_held(&app_handle, false);
                                    crate::connectivity::restart_hold_core(
                                        app_handle.clone(),
                                        my_generation,
                                    );
                                    continue;
                                }
                                crate::logging::log_app("WARN", hold_core_end_log_line(decision));
                                // End the session with the error shown. NOT a supervisor reconnect
                                // and NOT another hold core: both would give up again and start a
                                // hold core through the ungated give-up start, which would defeat
                                // the one-restart-per-300-s limit.
                                state
                                    .session_context
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .overrides
                                    .hold_core = false;
                                crate::commands::vpn::set_held(&app_handle, false);
                                if status_now != VpnStatus::Error {
                                    if let Ok(mut g) = state.pending_error_config_name.lock() {
                                        *g = Some(my_config_name.to_string());
                                    }
                                    set_vpn_status(
                                        &app_handle,
                                        state,
                                        VpnStatus::Error,
                                        Some(
                                            core_exit_reason
                                                .unwrap_or(
                                                    crate::connectivity::RECONNECT_GAVE_UP_REASON,
                                                )
                                                .to_string(),
                                        ),
                                    );
                                }
                                crate::connectivity::teardown_in_background(app_handle.clone());
                                continue;
                            }
                        }
                    }

                    // STATUS-05 / D-04 (Plan 04, trigger A — PROCESS DEATH): an
                    // UNEXPECTED drop of a working VPN (the user did NOT disconnect AND
                    // we were Connected) hands off to the WINDOW-INDEPENDENT Rust
                    // reconnect supervisor instead of just setting Disconnected — so a
                    // closed-to-tray / tray-started session recovers without a mounted
                    // React effect (the old React reconnect is deleted in this same
                    // plan, Task 3). `should_reconnect` gates exactly the
                    // `was_connected && !was_intentional` case (D-04); a user disconnect
                    // or a never-connected startup failure keeps the old behavior below.
                    // CR-02: if a reconnect supervisor is ALREADY live, it OWNS recovery
                    // for this drop — this Terminated event is its OWN respawned child
                    // dying again (server still down). Do NOT spawn a SECOND supervisor:
                    // two supervisors would race (both respawning, both killing each
                    // other's child), and the generation guard does NOT separate them
                    // because respawn_sidecar shares the captured generation. The live
                    // supervisor's own bounded-3 loop will retry this drop. A genuine NEW
                    // drop AFTER the supervisor gave up clears the flag (RAII guard), so
                    // this branch fires normally then.
                    let supervisor_live = state_opt
                        .as_ref()
                        .is_some_and(|s| s.reconnect_in_progress.is_live(my_generation));

                    if supervisor_live {
                        // WR-01 (G-03.1-7): a supervised respawn that died on the WinTUN adapter
                        // writes NO status here (the supervisor owns it), but it must say WHY: the
                        // loop reads `last_error` after the attempt to bound its adapter retries
                        // and to keep the diagnosis for its final Error. `record_failure_cause`
                        // touches `last_error` alone — it is not a second status writer (D-01).
                        // Past the generation/identity gate above, so only the live session's own
                        // core records. Done BEFORE the log write below on purpose: the slot was
                        // cleared a few statements ago and the supervisor's poll may already see
                        // the core gone, so the cause should land as close to that as possible.
                        if adapter_failure_seen {
                            if let Some(state) = state_opt.as_ref() {
                                crate::commands::vpn::record_failure_cause(
                                    state,
                                    crate::lifecycle::ADAPTER_CREATION_FAILED_REASON,
                                );
                            }
                        }
                        crate::logging::log_app(
                            "INFO",
                            "[reconnect] sidecar exit while supervisor live — supervisor owns recovery, not spawning a second",
                        );
                    } else if crate::lifecycle::should_reconnect(was_intentional, was_connected) {
                        // D-08 lifecycle marker (4): connection drop detected —
                        // fixed phrase (no exit code / config text), DEV-gated.
                        emit_lifecycle_marker(&app_handle, drop_detected_marker(), "warn");
                        if let Some(state) = state_opt.as_ref() {
                            // Capture the CURRENT generation (window-independent — read
                            // from AppState, NOT localStorage) so the supervisor
                            // neutralizes itself if a manual reconnect / disconnect bumps
                            // it. Read the saved config/log level the same
                            // way a tray-initiated connect does.
                            use std::sync::atomic::Ordering;
                            let generation = state.connection_generation.load(Ordering::SeqCst);
                            let config_path = state.config_path.lock().ok().and_then(|g| g.clone());
                            let log_level = state
                                .log_level
                                .lock()
                                .map(|g| g.clone())
                                .unwrap_or_else(|_| "info".to_string());
                            match config_path {
                                Some(config_path) => {
                                    crate::logging::log_app(
                                        "INFO",
                                        "[reconnect] unexpected sidecar exit — starting supervisor",
                                    );
                                    // OWNER RULING (28-UAT test 9) — the hybrid. The sidecar PROCESS
                                    // died, which says nothing about whether the user's servers are
                                    // reachable, so the origin is retried FIRST with the full
                                    // RECONNECT_MAX_ATTEMPTS budget — that is what preserves the
                                    // reboot-recovery guarantee, and the origin is the server the user
                                    // actually chose. Only when it has genuinely refused to come back
                                    // does the walk move on to the other participating servers.
                                    //
                                    // WHAT THIS REPLACES, AND WHY. The queue used to be a single entry,
                                    // on an executor's reading of D-01: that decision contrasts
                                    // `tunnel-lost` (failover) with `internet-lost` (no failover) and
                                    // never mentions this THIRD drop class, so «no failover» here was a
                                    // guess nobody had been asked to confirm. Its failure mode was the
                                    // bad one: with «Авто-режим» ON, a crash the origin could not
                                    // recover from ended in a dead session and untried servers, and the
                                    // user watching it had every reason to think the feature was broken.
                                    //
                                    // The opposite extreme was rejected too — walking immediately would
                                    // move a person to a different exit country over a local process
                                    // crash, and would break reboot recovery, where waiting for the
                                    // origin is exactly right. `WalkKind` is what lets one walk
                                    // machine serve both: it changes ONLY the origin's budget.
                                    //
                                    // `build_failover_queue` still applies every existing guard — the
                                    // master toggle, per-server participation, `should_failover` — so a
                                    // user with failover off, or with no other participating server,
                                    // gets the one-entry queue and byte-identical behaviour.
                                    let queue = crate::connectivity::failover_queue_for_drop(
                                        &app_handle,
                                        crate::connectivity::TUNNEL_LOST_REASON,
                                        &config_path,
                                    );
                                    crate::logging::log_app(
                                        "INFO",
                                        &format!(
                                            "[reconnect] sidecar exit — retrying the same server first, then {} other candidate(s) (owner ruling 2026-08-26)",
                                            queue.len().saturating_sub(1)
                                        ),
                                    );
                                    // D-07: the core process died under a live session: the drop's
                                    // summary opens here and the walk closes it. A planned
                                    // stop or a stall restart `continue`d above, so only an
                                    // unexpected exit of the current core reaches this point.
                                    crate::connectivity::open_drop_draft(
                                        &app_handle,
                                        crate::drop_journal::DropCause::CoreExited,
                                    );
                                    crate::connectivity::start_reconnect_supervisor(
                                        app_handle.clone(),
                                        queue,
                                        log_level,
                                        generation,
                                        crate::lifecycle::WalkKind::LocalProcessDeath,
                                    );
                                }
                                None => {
                                    // No saved config to respawn from — fall back to an
                                    // honest Disconnected rather than leaving the UI hung.
                                    crate::logging::log_app(
                                        "WARN",
                                        "[reconnect] no saved config path — cannot supervise; setting Disconnected",
                                    );
                                    set_vpn_status(
                                        &app_handle,
                                        state,
                                        VpnStatus::Disconnected,
                                        None,
                                    );
                                }
                            }
                        }
                    } else {
                        // AUD-08 / D-03: a never-connected exit is classified by the
                        // program's OWN INTENT STATE, never by the exit code. The C++
                        // core exits 0 on a terminal failure (upstream
                        // `trusttunnel_client.cpp`, not changed here), so a zero code
                        // says nothing about who ended the session — the old condition
                        // (an OR of `was_intentional` with a zero-exit-code comparison)
                        // read that zero as "the person disconnected" on every
                        // never-connected startup failure, which is exactly the «VPN
                        // отключён» lie AUD-08 reports. `was_intentional` here is the
                        // TRANSIENT `disconnecting` flag — process-wide, the same Arc
                        // every spawn door passes in, NOT owned by this child; reading
                        // it is safe only because every deliberate kill of an older
                        // child also bumps the generation, which dropped that child's
                        // exit above. `durable_intent` below reads the
                        // DURABLE `AppState.user_disconnect_requested` flag (same
                        // transient-OR-durable shape `connect_cancelled` already uses)
                        // — either one means the person asked, and the exit is an
                        // honest `Disconnected`. Nobody asked → an honest `Error`
                        // carrying a STABLE, secret-free ASCII REASON CODE:
                        //   - the core's own parsed reason (D-04,
                        //     `core_exit_error_reason`) when the reader task's latch
                        //     caught an `Error: <code> <text>` line and the code is one
                        //     the server answered with or a local one — the pre-flight
                        //     probe's guess never overrides those,
                        //   - `NO_INTERNET_REASON` when the pre-flight saw the network
                        //     as offline and the core said only "server unreachable" or
                        //     nothing (offline makes every server look unreachable),
                        //   - "server unreachable" itself when the pre-flight was online,
                        //   - `SIDECAR_EXIT_REASON` otherwise (generic VPN-core
                        //     failure — also covers an AV-kill / manual Task-Manager
                        //     kill of the sidecar during connect, the same
                        //     never-connected non-zero exit).
                        //
                        // G-03.1-7: ONE never-connected failure is not final and is decided before
                        // that classification runs — Windows did not create the WinTUN adapter (the
                        // core's own lines, `adapter_failure_seen`). Windows finishes or releases the
                        // adapter within seconds, so the app restarts the core up to
                        // `ADAPTER_RETRY_MAX_ATTEMPTS` times per connect and writes NO status while it
                        // does: «Подключение...» holds, and the only Error is the exhausted one below.
                        // The restart goes through `respawn_sidecar` (`start_adapter_retry`), the
                        // existing reconnect door, so no fourth spawn door exists and its intent and
                        // generation re-checks apply. A live supervisor never reaches this branch (the
                        // `supervisor_live` arm above defers to its own bounded loop).
                        let durable_intent = state_opt
                            .as_ref()
                            .map(|s| {
                                s.user_disconnect_requested
                                    .load(std::sync::atomic::Ordering::SeqCst)
                            })
                            .unwrap_or(false);
                        // R3 / WR-01: a terminal Error already on `vpn_status` is
                        // AUTHORITATIVE — the FIRST specific reason wins. Whatever set it
                        // (the connect-timeout watchdog, a fatal marker, the reconnect
                        // supervisor give-up, or the recovery-timeout) chose a precise
                        // reason code; a later process-exit Terminated must NOT overwrite it
                        // with the generic `sidecar-exit` / `no-internet` (or a Disconnected).
                        // The earlier guard also required `was_intentional`, but the
                        // connect-timeout watchdog kills WITHOUT setting the (shared) intent
                        // flag — so its precise reason could be clobbered depending on the
                        // kill/Terminated ordering. Gating on `already_error` alone closes
                        // that without touching the process-wide `disconnecting` flag.
                        let already_error = state_opt
                            .as_ref()
                            .and_then(|s| s.vpn_status.lock().ok().map(|g| *g == VpnStatus::Error))
                            .unwrap_or(false);
                        // WR-02: the whole decision — including «an Error already stands» — is the
                        // pure `adapter_arm_outcome`; this match only maps its answer to effects.
                        let adapter_outcome = match state_opt.as_ref() {
                            Some(state) => {
                                let used = crate::lifecycle::adapter_retries_used(
                                    *state
                                        .adapter_retry_ledger
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()),
                                    my_generation,
                                );
                                crate::lifecycle::adapter_arm_outcome(
                                    already_error,
                                    adapter_failure_seen,
                                    was_intentional,
                                    durable_intent,
                                    used,
                                )
                            }
                            None => crate::lifecycle::AdapterFailureOutcome::NotAdapter,
                        };
                        match (adapter_outcome, state_opt.as_ref()) {
                            (
                                crate::lifecycle::AdapterFailureOutcome::Retry { attempt },
                                Some(state),
                            ) => {
                                // Record the attempt for THIS generation BEFORE scheduling, so the
                                // restarted core's own exit reads it and the budget cannot loop.
                                *state
                                    .adapter_retry_ledger
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) = (my_generation, attempt);
                                crate::logging::log_app(
                                    "INFO",
                                    &adapter_retry_log_line(
                                        attempt,
                                        crate::lifecycle::ADAPTER_RETRY_MAX_ATTEMPTS,
                                    ),
                                );
                                crate::commands::vpn::start_adapter_retry(
                                    app_handle.clone(),
                                    my_generation,
                                    attempt,
                                    my_config_name.clone(),
                                );
                                continue;
                            }
                            (crate::lifecycle::AdapterFailureOutcome::Exhausted, Some(state)) => {
                                crate::logging::log_app(
                                    "INFO",
                                    &format!(
                                        "[vpn] WinTUN adapter was not created after {} retries — showing the error (G-03.1-7)",
                                        crate::lifecycle::ADAPTER_RETRY_MAX_ATTEMPTS
                                    ),
                                );
                                // Same stamp the generic Error path below writes (G-19-6 v3): the
                                // error plate names the config that FAILED.
                                if let Ok(mut g) = state.pending_error_config_name.lock() {
                                    *g = Some(my_config_name.to_string());
                                }
                                let reason = crate::lifecycle::ADAPTER_CREATION_FAILED_REASON;
                                log_not_connected(state, &my_config_name, reason);
                                set_vpn_status(
                                    &app_handle,
                                    state,
                                    VpnStatus::Error,
                                    Some(reason.to_string()),
                                );
                                crate::commands::vpn::give_dns_back(&app_handle, my_generation);
                                continue;
                            }
                            _ => {}
                        }
                        let (status, error_msg): (VpnStatus, Option<String>) = {
                            use std::sync::atomic::Ordering;
                            let preflight_offline = state_opt
                                .as_ref()
                                .map(|s| s.last_preflight_offline.load(Ordering::SeqCst))
                                .unwrap_or(false);
                            match crate::lifecycle::never_connected_exit_reason(
                                was_intentional,
                                durable_intent,
                                // A server that took the connection was reached over the internet.
                                preflight_offline && !server_is_silent,
                                core_exit_reason,
                            ) {
                                None => (VpnStatus::Disconnected, None),
                                Some(reason) => {
                                    // What ended this connect may have been written down before the
                                    // core was gone: the 60 s limit, a line about the config.
                                    let known = state_opt.as_ref().and_then(|s| {
                                        let known = s.last_error.lock();
                                        known.unwrap_or_else(|e| e.into_inner()).clone()
                                    });
                                    let reason = known.unwrap_or_else(|| {
                                        let facts = state_opt.as_ref().and_then(|s| {
                                            let ctx = s.session_context.lock();
                                            ctx.unwrap_or_else(|e| e.into_inner()).facts.clone()
                                        });
                                        crate::session_override::name_the_protocol(
                                            reason,
                                            facts.as_ref(),
                                            server_is_silent,
                                            || crate::commands::relay::is_a_relay(&my_hosts),
                                        )
                                        .to_string()
                                    });
                                    if let Some(state) = state_opt.as_ref() {
                                        log_not_connected(state, &my_config_name, &reason);
                                    }
                                    (VpnStatus::Error, Some(reason))
                                }
                            }
                        };
                        // `already_error` (R3 / WR-01, read above the adapter decision) keeps the
                        // authoritative first reason.
                        if already_error {
                            crate::logging::log_app(
                                "INFO",
                                "[sidecar] exit after a terminal Error — keeping the authoritative reason (R3/WR-01)",
                            );
                        } else if let Some(state) = state_opt {
                            // G-19-6 v3: for an Error exit, stamp THIS session's captured name so
                            // maybe_fire names the ConnectionError plate after the config that FAILED,
                            // not a config_path a concurrent reconnect/switch-back already repointed.
                            if status == VpnStatus::Error {
                                if let Ok(mut g) = state.pending_error_config_name.lock() {
                                    *g = Some(my_config_name.to_string());
                                }
                            }
                            set_vpn_status(&app_handle, &state, status, error_msg);
                        }
                        crate::commands::vpn::give_dns_back(&app_handle, my_generation);
                    }
                }
                _ => {}
            }
        }
    });

    // `job` is kept alive here for the connection's lifetime — dropping the
    // SidecarChild (on kill / session end) closes the handle once and arms the
    // OS kill. No manual CloseHandle anywhere (OwnedJobHandle::drop owns it).
    Ok(SidecarChild {
        child,
        disconnecting: disc_for_child,
        job,
        override_copy: None,
    })
}

/// How long the sidecar is given to run its OWN cleanup-on-exit (WFP / route /
/// killswitch teardown, all owned by the C++ sidecar — Rust cannot remove those
/// filters itself) after a GRACEFUL terminate signal, before we fall back to the
/// guaranteed hard kill. Short and bounded (T-22 B1): a hung sidecar must still be
/// hard-killed promptly so a stuck adapter / killswitch never strands the machine.
/// The hard kill + the KILL_ON_JOB_CLOSE Job Object remain the guaranteed fallback;
/// this window only ADDS a chance for a graceful self-teardown FIRST, it never
/// replaces the hard kill.
///
/// G-03.1-10: the stop request is now a Ctrl+C the core really receives (console_ctrl.rs), and
/// the core answers it by running `client->disconnect()` — adapter, routes and killswitch
/// removed — before it exits with 0. The old request (`taskkill /PID` without `/F`) never
/// reached the windowless core, so this window used to be pure dead-wait and was cut to
/// 1500ms; now it is the time the core's own cleanup may take, so it must be long enough not
/// to cut that cleanup off with a hard kill halfway through. The loop below breaks the moment
/// the core exits, so a normal disconnect costs only the cleanup itself; the full ceiling is
/// paid only by a core that is stuck (e.g. blocked inside a failing adapter creation), which
/// then gets the same hard kill as before.
const GRACEFUL_SHUTDOWN_TIMEOUT_MS: u64 = 5000;
/// Poll cadence while waiting for the graceful terminate to take effect.
const GRACEFUL_SHUTDOWN_POLL_MS: u64 = 100;

/// DET-05: how long a core that has already removed its own adapter gets to exit before the hard
/// kill. The 1.5-2.5 s of the research (A5) was for the VPN_SS_DISCONNECTED signal, which is raised
/// at the START of the shutdown; this code never uses that signal to shorten a stop.
/// `GRACEFUL_SHUTDOWN_TIMEOUT_MS` (5 s) and the hard-kill confirm stay unchanged for a core that
/// never closes its adapter (the 15:13 case), which the stop line measures instead of cutting short.
/// Why 500 ms: the adapter disappears in the deinit of the tunnel (`m_tunnel->deinit()`, the LAST
/// step of `TrustTunnelClient::disconnect`, trusttunnel/src/client.cpp:221-234) and `main` returns
/// right after it (trusttunnel_client.cpp:337-339), so once the row is gone only destructors and
/// the process exit remain.
const ADAPTER_GONE_EXIT_GRACE_MS: u64 = 500;

/// 3.2 R-KILL (F13): after the HARD kill, how long to poll for the process to actually EXIT before
/// reporting the teardown complete. `end_now` (TerminateProcess) only INITIATES termination and
/// `taskkill /F` waits for the taskkill TOOL, not the target's exit — so a fast reconnect that lands
/// while the .exe is still terminating (and the WinTUN adapter still releasing) races the teardown
/// (F13). 5s is a generous ceiling for a TerminateProcess to finish; the common case breaks out of
/// the poll in a few ticks.
const HARD_KILL_CONFIRM_TIMEOUT_MS: u64 = 5000;
/// Poll cadence while confirming the hard kill took effect.
const HARD_KILL_CONFIRM_POLL_MS: u64 = 100;

/// G-03.1-10: the app-exit paths get a shorter graceful window than a disconnect. They block the
/// event-loop thread (and Windows gives a session end only a few seconds), while the core's own
/// cleanup takes a fraction of a second; a core that needs longer is stuck and gets the hard kill.
const EXIT_GRACEFUL_TIMEOUT_MS: u64 = 2500;

/// G-03.1-10 (deep review #1): core stops still in progress. The core opens its WinTUN adapter by a
/// fixed name, so a new core started while the previous one is still running its graceful cleanup
/// would reuse that adapter — and the old core's cleanup would then remove it from under the new
/// one. With the old hard kill the overlap was the few milliseconds of TerminateProcess; the graceful
/// stop takes as long as the core's cleanup. Every stop counts itself here for its whole duration,
/// and every spawn waits until the count is zero (`wait_for_core_stops_in_flight`), whichever path
/// (window, tray, supervisor, exit) started the stop.
static CORE_STOPS_IN_FLIGHT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// DIAG-01: the pid whose graceful stop is in progress, 0 when none. `request_graceful_stop` sets it
/// before Ctrl+C goes out and the stopping core's reader clears it when that pid exits. The reader
/// arms its `TeardownFold` only while this equals its own pid, so a core that is merely running (or
/// another core) never has lines folded as teardown.
static STOPPING_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// IN-03: undo the stop mark of `pid` when its process is already gone. The reader of a process that
/// exited clears the mark itself, but a stop request can store it after that clear, and the mark
/// would then outlive its process: once Windows reuses the pid, a new core's closure lines would be
/// folded as teardown and its later exit logged as `stop=app-restart`. Only the mark of `pid`
/// itself is undone (a newer stop of another core keeps its own).
fn settle_stop_mark(slot: &std::sync::atomic::AtomicU32, pid: u32, process_alive: bool) {
    if !process_alive {
        let _ = slot.compare_exchange(
            pid,
            0,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        );
    }
}

/// IN-03: at a core spawn, undo the stop mark left in `slot` only when its process is gone (a pid
/// Windows may reuse). A mark whose process is still alive belongs to an old reader that has not yet
/// handled its `Terminated` event: clearing it here would lose `stop=app-restart` and the teardown
/// folding for that exit.
fn reset_stale_stop_mark(slot: &std::sync::atomic::AtomicU32, is_alive: impl Fn(u32) -> bool) {
    let pid = slot.load(std::sync::atomic::Ordering::SeqCst);
    if pid != 0 {
        settle_stop_mark(slot, pid, is_alive(pid));
    }
}

/// Longest a spawn waits for earlier stops: the wait for the hotspot, a full graceful window, the
/// hard-kill confirm poll and a margin. Past it the spawn proceeds anyway — never worse than before
/// the gate existed.
const WAIT_FOR_CORE_STOPS_MAX_MS: u64 = crate::hotspot::TUNNEL_LIMIT.as_millis() as u64
    + GRACEFUL_SHUTDOWN_TIMEOUT_MS
    + HARD_KILL_CONFIRM_TIMEOUT_MS
    + 1000;

/// DET-05: has the own adapter been gone long enough that the process should have exited? Takes
/// only the time since the adapter disappeared: no other signal can end the wait, and
/// VPN_SS_DISCONNECTED in particular is not an input.
fn early_end_due(adapter_gone_for: Option<std::time::Duration>) -> bool {
    adapter_gone_for.is_some_and(|gone| gone.as_millis() >= u128::from(ADAPTER_GONE_EXIT_GRACE_MS))
}

/// One read of the adapter list, as far as the stop cares about the app's own WinTUN adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnAdapter {
    Present,
    Absent,
    /// The read failed; counts as «adapter present».
    Unknown,
}

/// Classify one adapter list given as «is this row the own tunnel» flags. `enumerate_adapters`
/// answers with an empty list when the call fails, and a Windows machine always has at least its
/// loopback row, so an empty list is a failed read and never «the adapter is gone».
fn own_adapter_from_flags(own_flags: &[bool]) -> OwnAdapter {
    if own_flags.is_empty() {
        OwnAdapter::Unknown
    } else if own_flags.iter().any(|own| *own) {
        OwnAdapter::Present
    } else {
        OwnAdapter::Absent
    }
}

/// Read the adapter list once (blocking, a few milliseconds).
fn read_own_adapter() -> OwnAdapter {
    let flags: Vec<bool> = crate::net_egress::enumerate_adapters()
        .iter()
        .map(|a| a.is_own_tunnel())
        .collect();
    own_adapter_from_flags(&flags)
}

/// Watches the own adapter during a stop. The «gone» time counts only after the adapter was SEEN
/// present during this stop: a core that never had an adapter (or lost it before the stop) gives no
/// post-deinit signal, so its stop keeps the full graceful window. A failed read counts as
/// «present» and restarts the grace.
struct AdapterWatch {
    seen_present: bool,
    gone_at: Option<Instant>,
}

impl AdapterWatch {
    fn new() -> Self {
        AdapterWatch {
            seen_present: false,
            gone_at: None,
        }
    }

    fn observe(&mut self, read: OwnAdapter, now: Instant) {
        match read {
            OwnAdapter::Present => {
                self.seen_present = true;
                self.gone_at = None;
            }
            OwnAdapter::Unknown => self.gone_at = None,
            OwnAdapter::Absent => {
                if self.seen_present && self.gone_at.is_none() {
                    self.gone_at = Some(now);
                }
            }
        }
    }

    fn gone_at(&self) -> Option<Instant> {
        self.gone_at
    }

    fn gone_for(&self, now: Instant) -> Option<std::time::Duration> {
        self.gone_at.map(|at| now.saturating_duration_since(at))
    }
}

/// Why a core stopped, for the Terminated line. `in_flight` is the app's own stop of THIS core
/// (`STOPPING_PID`, read before the reader clears it); the respawn kill is deliberately not latched
/// as intentional, so without this it was logged as «intentional=false» (FINDINGS, misleading line).
fn stop_reason(in_flight: bool, intentional: bool) -> &'static str {
    if intentional {
        "user"
    } else if in_flight {
        "app-restart"
    } else {
        "unexpected"
    }
}

/// RAII count of one stop in progress (dropped on every return path of the stop).
struct CoreStopInFlight;

impl CoreStopInFlight {
    fn begin() -> Self {
        CORE_STOPS_IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        CoreStopInFlight
    }
}

impl Drop for CoreStopInFlight {
    fn drop(&mut self) {
        CORE_STOPS_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Wait (bounded) until no earlier core is still stopping. Returns at once in the common case.
async fn wait_for_core_stops_in_flight() {
    let in_flight = || CORE_STOPS_IN_FLIGHT.load(std::sync::atomic::Ordering::SeqCst);
    if in_flight() == 0 {
        return;
    }
    let mut waited_ms: u64 = 0;
    while in_flight() > 0 && waited_ms < WAIT_FOR_CORE_STOPS_MAX_MS {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        waited_ms += 50;
    }
    crate::logging::log_app(
        "INFO",
        &format!(
            "[vpn] spawn waited {waited_ms}ms for the previous core to finish its own cleanup (still stopping: {}) (G-03.1-10)",
            in_flight()
        ),
    );
}

/// 3.8 delay-green (owner decision): how long to HOLD «Подключение» while waiting for real
/// traffic-readiness (a DNS-INDEPENDENT raw-IP HTTPS round-trip through the tunnel) after the C++ core's "Successfully connected"
/// handshake edge, before emitting Connected anyway as an honest fallback. The handshake edge is
/// tunnel-UP, not traffic-READY — on http3/QUIC the tunnel can be up while real traffic does not flow
/// for ~30-40s. `dns_probe` polls every 500ms and returns the moment traffic works, so http2 (already
/// traffic-ready) flips green ~instantly; only http3's warmup shows «Подключение» up to this cap. We
/// cannot wait forever, so at the cap we flip green (better than an endless «Подключение») with a
/// notice that no site has answered yet, or leave this server when a walk has another one to go to.
///
/// MUST stay BELOW `lifecycle::CONNECT_TIMEOUT` (60s): the connect-timeout watchdog waits for the
/// Connected STATUS and kills the session if it never arrives within 60s. Since delay-green DELAYS
/// that status, the cap has to emit Connected (at the latest) before the watchdog's deadline — 45s
/// leaves a comfortable margin while still covering the ~30-40s http3 warmup.
/// 28-02: `pub(crate)` so the relationship can be ASSERTED rather than described.
/// `lifecycle::RECONNECT_ATTEMPT_WINDOW`'s doc comment already names this constant as if it were
/// reachable — but while it was private that reference resolved to nothing, so the comment
/// described a link the compiler could not see and nothing stopped a future edit from breaking it.
/// The `attempt_window_must_stay_above_the_traffic_readiness_cap` tripwire now holds it.
pub(crate) const TRAFFIC_READINESS_CAP: std::time::Duration = std::time::Duration::from_secs(45);

/// 3.8 F-3 (review): safety margin between the traffic-readiness fallback emit and the
/// connect-timeout watchdog's deadline. The honest Connected fallback must land at least this
/// long BEFORE the watchdog would fire, so a nearly-ready session is never killed a hair before
/// it flips green.
const TRAFFIC_READINESS_WATCHDOG_MARGIN: std::time::Duration = std::time::Duration::from_secs(5);

/// 3.8 F-3: the ACTUAL traffic-readiness probe budget, bounded so the honest fallback emit always
/// precedes the connect-timeout watchdog deadline.
///
/// The watchdog (`lifecycle::CONNECT_TIMEOUT`, 60s) runs from the CONNECT and kills the session if
/// the Connected STATUS never arrives. This probe, however, starts at the HANDSHAKE — `elapsed`
/// after the child spawned. The old code always waited the flat `TRAFFIC_READINESS_CAP` (45s) from
/// the handshake, so a LATE handshake (e.g. flaky QUIC retries land it at T+20s) pushed the honest
/// fallback emit to T+65s — PAST the 60s deadline — and the watchdog killed a healthy, nearly-ready
/// session (the "45s < 60s" comment was a wrong-origin invariant: it only held when the handshake
/// landed within the first ~15s). Budget = min(CAP, CONNECT_TIMEOUT − elapsed − margin): a late
/// handshake SHRINKS the budget instead of overrunning the watchdog. Pure so the cap-vs-watchdog
/// invariant is unit-tested (`traffic_readiness_budget_stays_under_watchdog`).
fn traffic_readiness_budget(elapsed_since_spawn: std::time::Duration) -> std::time::Duration {
    let watchdog_budget = crate::lifecycle::CONNECT_TIMEOUT
        .saturating_sub(elapsed_since_spawn)
        .saturating_sub(TRAFFIC_READINESS_WATCHDOG_MARGIN);
    std::cmp::min(TRAFFIC_READINESS_CAP, watchdog_budget)
}

/// Is the core of this session the one that keeps the Kill Switch block up after a give-up?
fn holds_the_block(app: &tauri::AppHandle) -> bool {
    app.try_state::<AppState>().is_some_and(|state| {
        let ctx = state.session_context.lock();
        ctx.unwrap_or_else(|e| e.into_inner()).overrides.hold_core
    })
}

/// Pure decision for T-22 B2 (honest `kill_sidecar`): given the outcomes of the
/// two HARD-kill paths (the in-process `end_now` == `TerminateProcess`, and
/// the out-of-band `taskkill /F /PID`), should `kill_sidecar` report FAILURE?
///
/// It is a failure ONLY when BOTH hard paths reported failure — in that case the
/// sidecar may still be alive holding the fail-closed killswitch / WinTUN adapter,
/// and the caller (`vpn_disconnect`) MUST surface that instead of believing the
/// teardown succeeded (the old code returned `Ok(())` unconditionally — T-22 leak,
/// deferred IN-02). If EITHER hard path succeeded the process is dead, so it is a
/// success regardless of the graceful attempt's outcome. Free of any IO so the
/// decision is unit-testable without a real process.
fn kill_succeeded(hard_kill_ok: bool, taskkill_ok: bool) -> bool {
    hard_kill_ok || taskkill_ok
}

/// 3.2 R-KILL (F13): after the bounded post-hard-kill liveness poll, is the sidecar teardown
/// CONFIRMED complete? `end_now`/`taskkill` only INITIATE termination, so the ONLY authoritative
/// signal is the process actually being GONE (`!alive_after_poll`). The kill-call outcomes are
/// advisory (the caller logs them): a reported success with the process still alive is NOT confirmed
/// (it did not take — a fast reconnect would race a live sidecar holding the killswitch/adapter); a
/// reported failure with the process gone IS confirmed (it exited on its own between the poll and the
/// calls). Pure + IO-free so the alive/gone decision is unit-testable without a real process.
fn hard_kill_confirmed(alive_after_poll: bool) -> bool {
    !alive_after_poll
}

/// Is the process with `pid` still alive? Windows-only liveness probe used to tell
/// whether the GRACEFUL terminate (T-22 B1) let the sidecar exit on its own before
/// we escalate to the hard kill. Returns `false` (treat as gone) on any probe error
/// so we never BLOCK escalation on a flaky query — a false "gone" only means we skip
/// the redundant hard kill on an already-dead process, and the Job Object still
/// guarantees no zombie.
// 3.8 F-2: pub(crate) so the reconnect supervisor (connectivity.rs) can detect a respawned
// child's death directly. During a reconnect attempt the supervisor holds `reconnect_in_progress`,
// so the Terminated arm DEFERS and the status stays `Reconnecting` — a dead respawn is invisible
// via status alone, so respawn_and_wait probes the PID's liveness to fail the attempt promptly.
#[cfg(windows)]
pub(crate) fn process_is_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE,
    };
    // SAFETY: FFI into documented Win32 APIs. We open the process for query +
    // synchronize, check both the wait state and the exit code, and always close
    // the handle. A null handle (process gone / access denied) ⇒ treat as not alive.
    unsafe {
        let handle = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if handle.is_null() {
            // Could not open ⇒ most likely already exited (or no rights). Either way
            // we do not block escalation: report "not alive" so the caller proceeds.
            return false;
        }
        // WaitForSingleObject(0) returns WAIT_TIMEOUT while the process is still
        // running, and WAIT_OBJECT_0 (0) once it has signaled (exited).
        let waited = WaitForSingleObject(handle, 0);
        let mut exit_code: u32 = 0;
        let got_code = GetExitCodeProcess(handle, &mut exit_code) != 0;
        CloseHandle(handle);
        // Alive == the wait timed out AND the exit code is still STILL_ACTIVE.
        waited == WAIT_TIMEOUT && got_code && exit_code == STILL_ACTIVE as u32
    }
}

#[cfg(not(windows))]
pub(crate) fn process_is_alive(_pid: u32) -> bool {
    // Non-Windows builds don't run the real sidecar; assume gone so the kill path
    // is a no-op-friendly success (mirrors the job_object non-windows twin).
    false
}

/// `TerminateProcess`: true when Windows took the request or the process had already ended.
#[cfg(windows)]
fn terminate(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };
    // SAFETY: documented Win32 calls on a handle opened here and closed on every path.
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let taken = TerminateProcess(handle, 1) != 0;
        let ended = taken || WaitForSingleObject(handle, 0) == WAIT_OBJECT_0;
        CloseHandle(handle);
        ended
    }
}

#[cfg(not(windows))]
fn terminate(_pid: u32) -> bool {
    false
}

/// G-03.1-10: ask the core to stop through its own Ctrl+C handler (delivered by the one-shot
/// helper, `console_ctrl::send_ctrl_c`) and log the outcome. Returns whether the request was
/// delivered; a `false` means waiting for a graceful exit is pointless and the caller goes straight
/// to the hard kill. Blocks for the helper (normally tens of milliseconds, at most 3 s), so async
/// callers run it on the blocking pool. Only the PID and numbers are logged (D-29).
fn request_graceful_stop(pid: u32) -> bool {
    // DIAG-01: record the pid BEFORE Ctrl+C goes out, so the first teardown line is already folded.
    // The core's reader clears it when that pid exits (also after a hard-kill fallback).
    STOPPING_PID.store(pid, std::sync::atomic::Ordering::SeqCst);
    // IN-03: checked AFTER the store. If the process ended before the store, its reader has already
    // cleared nothing, so the mark is undone here; if it ends after this check, its reader clears it.
    settle_stop_mark(&STOPPING_PID, pid, process_is_alive(pid));
    match crate::console_ctrl::send_ctrl_c(pid) {
        Ok(()) => {
            crate::logging::log_app(
                "INFO",
                &format!(
                    "[vpn] kill_sidecar: requested graceful shutdown for PID {pid} (requested=true, Ctrl+C) — waiting up to {GRACEFUL_SHUTDOWN_TIMEOUT_MS}ms for the sidecar to run its own adapter/route/killswitch cleanup (T-22 B1, G-03.1-10)"
                ),
            );
            true
        }
        Err(e) => {
            crate::logging::log_app(
                "WARN",
                &format!("[vpn] kill_sidecar: graceful shutdown request for PID {pid} not delivered ({e}) — hard kill"),
            );
            false
        }
    }
}

/// Phase 41: the first step of every stop of a core. Windows turns a hotspot off by itself when the
/// tunnel it shares goes, and may then give the devices of every later hotspot no internet until the
/// computer is restarted. So a hotspot that shares this tunnel is turned off first, at most `limit` is
/// waited for that, and until the answer is dropped none is started through the tunnel.
fn hotspot_goes_first(pid: u32, limit: std::time::Duration) -> crate::hotspot::CoreGoes {
    let goes = crate::hotspot::core_goes();
    let began = Instant::now();
    if let Some(in_time) = goes.wait(limit) {
        let ms = began.elapsed().as_millis();
        let (level, what) = if in_time {
            ("INFO", "is off")
        } else {
            ("WARN", "is not off yet, the core goes anyway")
        };
        crate::logging::log_app(
            level,
            &format!(
                "[vpn] kill_sidecar: PID {pid}: the hotspot on its tunnel {what} after {ms}ms"
            ),
        );
    }
    goes
}

/// Windows itself is closing the session. It leaves the app a few seconds, and the DNS settings are
/// restored only after the core.
fn windows_is_closing() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};
    // SAFETY: reads one number of the system; no pointer is involved.
    unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
}

/// Blocking twin of `kill_sidecar` for the app-exit paths (`kill_sidecar_from_state`: tray
/// «Выход», the exit events, the update install), which run on the event-loop thread with nothing
/// to await on. Until G-03.1-10 they hard-killed the core outright, so every quit left the adapter,
/// routes and killswitch for Windows to clean up, and a connect right after the next start could
/// hit the WinTUN adapter failure. Now the core gets the same graceful stop as a disconnect, and
/// the hard kill stays as the fallback (the KILL_ON_JOB_CLOSE job still ends it with the app).
pub fn stop_sidecar_on_exit(sidecar: SidecarChild) {
    let pid = sidecar.child.pid();
    // The shared `disconnecting` flag is deliberately NOT latched here (review WR-05): the update
    // path keeps running when the install fails after this call, and a latched flag would leave the
    // tray on «Отключение…». Quit already bumps the generation (`begin_shutdown`), which silences the
    // core's late exit; the other callers are the process exiting.
    let _in_flight = CoreStopInFlight::begin();
    let limit = if windows_is_closing() {
        std::time::Duration::ZERO
    } else {
        crate::hotspot::TUNNEL_LIMIT
    };
    let _hotspot = hotspot_goes_first(pid, limit);
    if request_graceful_stop(pid) {
        let mut waited_ms: u64 = 0;
        while waited_ms < EXIT_GRACEFUL_TIMEOUT_MS {
            if !process_is_alive(pid) {
                crate::logging::log_app(
                    "INFO",
                    &format!("[vpn] kill_sidecar: PID {pid} exited gracefully on app exit — its own cleanup ran (G-03.1-10)"),
                );
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(GRACEFUL_SHUTDOWN_POLL_MS));
            waited_ms += GRACEFUL_SHUTDOWN_POLL_MS;
        }
        crate::logging::log_app(
            "WARN",
            &format!("[vpn] kill_sidecar: PID {pid} did not exit gracefully within {EXIT_GRACEFUL_TIMEOUT_MS}ms on app exit — hard kill"),
        );
    }
    sidecar.end_now();
}

/// Tear down the session's sidecar (T-22 B1 + B2).
///
/// The sidecar owns the WinTUN adapter, routes and process-scoped Windows filters.
/// Closing its filtering session removes those dynamic filters, including after a
/// process crash. Graceful shutdown also restores its adapter and route state
/// before the next connection starts. A hard kill cannot run the core's own DNS
/// cleanup, so the GUI's disconnect and exit paths restore the saved DNS settings.
/// There is no separate network-blocking process or persistent GUI-owned filter.
///
/// So we now:
///   1. B1 — send a GRACEFUL stop first: a Ctrl+C into the core's own console
///      (`console_ctrl::send_ctrl_c`, G-03.1-10), which runs the core's SIGINT handler
///      and its `client->disconnect()` — adapter, routes and killswitch removed — and
///      WAIT a bounded window (`GRACEFUL_SHUTDOWN_TIMEOUT_MS`) for it to exit on its own.
///   2. FALLBACK (zombie-kill guarantee PRESERVED) — if it is still alive after that
///      window, escalate to the existing HARD kill: the in-process `end_now`
///      (`TerminateProcess`) AND `taskkill /F /PID`. The KILL_ON_JOB_CLOSE Job Object
///      (job_object.rs) remains armed via the `SidecarChild` drop, so a hung sidecar
///      is ALWAYS killed regardless — we only ADDED a graceful attempt before it.
///   3. B2 — if BOTH hard paths fail, the process may still be alive holding the
///      killswitch: return `Err` (the old code swallowed this as `Ok(())` — deferred
///      IN-02) so the caller surfaces the failure instead of believing teardown won.
///
/// The graceful leg is proven on a real windowless console process by the
/// `console_ctrl` tests; the stop request used until G-03.1-10 (`taskkill /PID`
/// without `/F`) never reached the windowless core and is kept there as a negative test.
pub async fn kill_sidecar(sidecar: SidecarChild) -> Result<(), Box<dyn std::error::Error>> {
    let pid = sidecar.child.pid();
    // G-03.1-10: counted until this function returns — no new core starts meanwhile.
    let _in_flight = CoreStopInFlight::begin();
    let _hotspot =
        tokio::task::spawn_blocking(move || hotspot_goes_first(pid, crate::hotspot::TUNNEL_LIMIT))
            .await
            .ok();

    // ── 1. B1 — graceful stop FIRST, then a bounded wait ──────────
    // We keep `sidecar` so the hard `end_now` fallback is still available if the
    // graceful stop does not take.
    let requested = tokio::task::spawn_blocking(move || request_graceful_stop(pid))
        .await
        .unwrap_or(false);
    // DET-05: every stage of this stop is measured from here.
    let ctrl_c_at = Instant::now();

    // Poll for the process to exit on its own within the bounded window. An undelivered request
    // skips the wait: nothing will make the core exit by itself, so waiting only delays the kill.
    let mut waited_ms: u64 = 0;
    let mut exited_gracefully = false;
    let mut exit_after: Option<std::time::Duration> = None;
    let mut adapter_watch = AdapterWatch::new();
    let mut ended_early = false;
    while requested && waited_ms < GRACEFUL_SHUTDOWN_TIMEOUT_MS {
        if !process_is_alive(pid) {
            exited_gracefully = true;
            exit_after = Some(ctrl_c_at.elapsed());
            break;
        }
        // DET-05: the one signal that may end the wait early comes AFTER the adapter deinit: the own
        // adapter row is gone and the process still lives past the grace. DISCONNECTED never does.
        if early_end_due(adapter_watch.gone_for(Instant::now())) {
            ended_early = true;
            crate::logging::log_app(
                "INFO",
                &format!("[vpn] kill_sidecar: PID {pid} closed its adapter but did not exit within {ADAPTER_GONE_EXIT_GRACE_MS}ms — hard kill after cleanup (DET-05)"),
            );
            break;
        }
        let read = tokio::task::spawn_blocking(read_own_adapter)
            .await
            .unwrap_or(OwnAdapter::Unknown);
        adapter_watch.observe(read, Instant::now());
        tokio::time::sleep(std::time::Duration::from_millis(GRACEFUL_SHUTDOWN_POLL_MS)).await;
        waited_ms += GRACEFUL_SHUTDOWN_POLL_MS;
    }

    if exited_gracefully {
        // The sidecar exited on its own → it had the chance to tear down its
        // WFP/route/killswitch filters. No hard kill needed; teardown succeeded.
        crate::logging::log_app(
            "INFO",
            &format!(
                "[vpn] kill_sidecar: PID {pid} exited gracefully — its own cleanup ran (T-22 B1)"
            ),
        );
        log_stop_line(pid, ctrl_c_at, adapter_watch.gone_at(), exit_after, false);
        return Ok(());
    }

    // ── 2. FALLBACK — guaranteed HARD kill (zombie-kill guarantee preserved) ──
    // Still alive after the graceful window (or no graceful handler) → hard-kill.
    // This is the SAME guaranteed teardown as before, now reached only AFTER the
    // graceful attempt. The KILL_ON_JOB_CLOSE Job Object also stays armed via the
    // SidecarChild drop, so a hung sidecar can never become a zombie.
    if requested && !ended_early {
        crate::logging::log_app(
            "WARN",
            &format!("[vpn] kill_sidecar: PID {pid} did not exit gracefully within {GRACEFUL_SHUTDOWN_TIMEOUT_MS}ms — escalating to hard kill (fallback preserved)"),
        );
    }
    // In-process TerminateProcess.
    let hard_kill_ok = sidecar.end_now();
    // Force-kill by PID as the belt-and-braces second hard path.
    let taskkill_ok = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    // ── 3. R-KILL (F13) — CONFIRM the process is actually GONE before reporting success ──
    // `end_now` (TerminateProcess) only INITIATES termination and `taskkill /F` waits for the
    // taskkill TOOL, not the target's exit — so both can "report success" while the .exe is still
    // terminating and the WinTUN adapter still releasing. The old code returned Ok as soon as EITHER
    // reported success (kill_succeeded), so `vpn_disconnect` wrote Disconnected while teardown was
    // still in flight → a fast reconnect raced it ("connection failed" + the churn-log WINTUN
    // "adapter not found" on the very next spawn — F13). Poll `process_is_alive` for a bounded window
    // and report success ONLY when the process is provably gone. The kill_succeeded outcomes are now
    // advisory (logged); the liveness poll is authoritative. The KILL_ON_JOB_CLOSE Job Object stays
    // armed via the SidecarChild drop as the last-resort guarantee. PID is non-secret (A2 / D-29 ok).
    let mut confirm_waited_ms: u64 = 0;
    let mut alive_after_poll = true;
    while confirm_waited_ms < HARD_KILL_CONFIRM_TIMEOUT_MS {
        if !process_is_alive(pid) {
            alive_after_poll = false;
            exit_after = Some(ctrl_c_at.elapsed());
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(HARD_KILL_CONFIRM_POLL_MS)).await;
        confirm_waited_ms += HARD_KILL_CONFIRM_POLL_MS;
    }
    if !hard_kill_confirmed(alive_after_poll) {
        // Still alive after the confirm window → genuinely stuck; it may still hold the fail-closed
        // killswitch / WinTUN adapter. Surface the honest failure so the disconnect does not claim a
        // completed teardown (the Job Object remains the last-resort kill on app exit).
        let msg = format!(
            "[vpn] kill_sidecar: PID {pid} still alive {HARD_KILL_CONFIRM_TIMEOUT_MS}ms after hard kill (hard_kill_ok={hard_kill_ok}, taskkill_ok={taskkill_ok}) — sidecar may still hold the killswitch/adapter"
        );
        crate::logging::log_app("WARN", &msg);
        if requested {
            log_stop_line(pid, ctrl_c_at, adapter_watch.gone_at(), None, true);
        }
        return Err(msg.into());
    }
    if !kill_succeeded(hard_kill_ok, taskkill_ok) {
        // Confirmed gone even though neither kill call reported success — it exited on its own
        // between the poll and the calls. Teardown still succeeded (the process is provably gone).
        crate::logging::log_app(
            "INFO",
            &format!("[vpn] kill_sidecar: PID {pid} confirmed gone though no kill path reported success (raced exit)"),
        );
    }
    crate::logging::log_app(
        "INFO",
        &format!(
            "[vpn] kill_sidecar: PID {pid} confirmed gone after hard kill (T-22 B2 / 3.2 R-KILL)"
        ),
    );
    if requested {
        log_stop_line(pid, ctrl_c_at, adapter_watch.gone_at(), exit_after, true);
    }
    Ok(())
}

/// Spawn the sidecar with given args, wait for it to finish, and return combined output.
pub async fn spawn_with_args(
    app: &tauri::AppHandle,
    args: &[&str],
) -> Result<String, Box<dyn std::error::Error>> {
    let shell = app.shell();

    let output = shell
        .sidecar("trusttunnel_client")
        .map_err(|e| format!("Failed to create sidecar command: {e}"))?
        .args(args)
        .output()
        .await
        .map_err(|e| format!("Failed to execute sidecar: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    let mut result = stdout;
    if !stderr.is_empty() {
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str(&stderr);
    }

    Ok(result)
}

/// The core's own log text that marks its TUN listener (i.e. the WinTUN adapter) as ready. There are
/// TWO such lines, and either one is enough (WR-03):
/// - upstream `core/src/vpn_manager.cpp` `vpn_listen` logs «vpn_listen: [0] ...» when it starts and
///   «vpn_listen: [0] Done» after the start-listening transition returned;
/// - upstream `core/src/vpn_fsm.cpp` `start_listening` logs «start_listening: [0] Client has been
///   successfully prepared to run» only when `listen` returned without an error.
///
/// Both follow the creation of the adapter (`make_tun_listener` runs before `vpn_listen`) and neither
/// is printed on the failure path, so accepting both means a core update that rewords or re-levels
/// ONE of them cannot hold every connect on «Подключение...» until the 60 s timeout — the app would
/// need both to change at once.
///
/// **These literals, `ENDPOINT_CONNECTED_MARKER` and `CONNECT_START_TAG`, are a contract with a binary that is not in
/// git.** A Rust test cannot read the core on `master`, so nothing here notices a core bump: the
/// core-sync checklist (`.planning/release/upstream-1.1.7-audit.md`, «Core log lines the app
/// parses», and the core section of `CLAUDE.md`) lists them, and re-checking them is a step of
/// every core sync.
const TUN_LISTENER_TAG: &str = "VPNCORE vpn_listen:";
const TUN_LISTENER_DONE_SUFFIX: &str = "] Done";
const TUN_LISTENER_PREPARED_TAG: &str = "VPNCORE start_listening:";
const TUN_LISTENER_PREPARED_SUFFIX: &str = "successfully prepared to run";
/// The core's endpoint-handshake line (upstream `trusttunnel_client.cpp`).
const ENDPOINT_CONNECTED_MARKER: &str = "Successfully connected to endpoint";
/// The core's endpoint-contact START line: `vpn_connect` (`core/src/vpn_manager.cpp`) logs
/// «vpn_connect: [0] ...» first, through the `log_vpn` macro (`vpn_manager.h`) that prefixes the
/// session id, and «vpn_connect: [0] Done» when it returns. Only the opener starts the walk's 5 s
/// first-answer clock (`lifecycle::FAILOVER_FIRST_ANSWER_LIMIT`): it comes after process boot,
/// config parse and the endpoint DNS resolve, so none of that local setup is counted.
const CONNECT_START_TAG: &str = "VPNCORE vpn_connect:";
const CONNECT_START_SUFFIX: &str = "] ...";
/// The core's endpoint-choice line (`core/src/vpn_fsm.cpp` `pinger_handler`, through `log_vpn`):
/// «VPNCORE pinger_handler: [0] Using endpoint: name=..., ping=95ms». The server answered the
/// core's ping, so a session that does not open soon after it is a stalled handshake, not an
/// unreachable server: it arms the handshake-stall watch (CORE-H3-02). Same contract as the lines
/// above: re-check it at every core sync.
const ENDPOINT_CHOSEN_TAG: &str = "VPNCORE pinger_handler:";
const ENDPOINT_CHOSEN_MARKER: &str = "Using endpoint:";
/// The core's state-change line (`core/src/vpn_fsm.cpp` `raise_state`, through `log_vpn`):
/// «VPNCORE raise_state: [0] VPN_SS_WAITING_RECOVERY». The state name is the last token. The names
/// are the `VPN_SS_*` values of `core/include/vpn/vpn.h`. Like the lines above, these literals are a
/// contract with a binary that is not in git: re-check them at every core sync (G-36-2).
const RAISE_STATE_TAG: &str = "VPNCORE raise_state:";
const STATE_WAITING_RECOVERY: &str = "VPN_SS_WAITING_RECOVERY";
const STATE_RECOVERING: &str = "VPN_SS_RECOVERING";
const STATE_CONNECTED: &str = "VPN_SS_CONNECTED";
/// The core raises this at the START of its shutdown, before the adapter deinit, so it is only a
/// timeline marker for the stop line (DET-05) and never a reason to cut a stop short.
const STATE_DISCONNECTED: &str = "VPN_SS_DISCONNECTED";

/// What the core says about its own session (G-36-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoreState {
    /// The core lost its endpoint and is trying to get it back.
    Recovering,
    /// The core reports an established session.
    Connected,
}

/// Classify one core log line: `Some` only for a «VPNCORE raise_state:» line whose LAST token is
/// exactly a recovery state or CONNECTED. An exact token match, so `VPN_SS_CONNECTING` never counts
/// as connected, and a line that merely mentions a state elsewhere is nothing.
fn core_state_of(line: &str) -> Option<CoreState> {
    if !line.contains(RAISE_STATE_TAG) {
        return None;
    }
    match line.split_whitespace().last()? {
        STATE_WAITING_RECOVERY | STATE_RECOVERING => Some(CoreState::Recovering),
        STATE_CONNECTED => Some(CoreState::Connected),
        _ => None,
    }
}

/// Is this the «VPNCORE raise_state: [0] VPN_SS_DISCONNECTED» line? Same exact-last-token rule as
/// `core_state_of`, so `VPN_SS_DISCONNECTING` and a line that only names the state in its text are
/// nothing.
fn is_disconnected_line(line: &str) -> bool {
    line.contains(RAISE_STATE_TAG) && line.split_whitespace().last() == Some(STATE_DISCONNECTED)
}

/// DD-11: the newest core's DISCONNECTED time, keyed by its pid. The reader writes it before the
/// generation and pid gates of `observe_core_state`: a superseded generation (the stop of a
/// respawn bumps it) must not lose the line, and this state never goes through
/// `observe_core_state`. `kill_sidecar` reads it by pid when it writes the stop line.
static LAST_DISCONNECTED: Mutex<Option<(u32, Instant)>> = Mutex::new(None);

/// Record that the core with `pid` raised DISCONNECTED at `at`. A newer note replaces the slot.
pub(crate) fn note_core_disconnected(pid: u32, at: Instant) {
    *LAST_DISCONNECTED.lock().unwrap_or_else(|e| e.into_inner()) = Some((pid, at));
}

/// When the core with `pid` raised DISCONNECTED, or `None` when it did not (or another core's note
/// replaced the slot).
fn disconnected_at(pid: u32) -> Option<Instant> {
    let slot = *LAST_DISCONNECTED.lock().unwrap_or_else(|e| e.into_inner());
    slot.filter(|(noted, _)| *noted == pid).map(|(_, at)| at)
}

/// D-11a: when the newest core state line arrived, so a held core that falls silent can be told
/// from one that is merely recovering against a dead server (E-04). A pure clock: the reader and
/// the monitor pass `now` in, tests use instances and never the process-wide one.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct CoreStateLineClock {
    at: Option<Instant>,
}

impl CoreStateLineClock {
    /// A state line arrived at `now`.
    pub(crate) fn note(&mut self, now: Instant) {
        self.at = Some(now);
    }

    /// Start the count again at `now`: a fresh hold-core spawn, a resume from suspend or a passing
    /// probe. The next stuck verdict then needs a full silence window from here.
    pub(crate) fn restart(&mut self, now: Instant) {
        self.at = Some(now);
    }

    /// Time since the newest line or restart; `None` until one of them happened, which never counts
    /// as stuck. Saturating, so a read before the stamp is zero.
    pub(crate) fn silence(&self, now: Instant) -> Option<std::time::Duration> {
        self.at.map(|at| now.saturating_duration_since(at))
    }
}

/// The process-wide clock the reader writes and the held monitor reads (one live core at a time
/// matters; a stale stamp of an older session is replaced by the spawn's restart).
static CORE_STATE_LINE_CLOCK: Mutex<CoreStateLineClock> =
    Mutex::new(CoreStateLineClock { at: None });

/// The reader saw a core state line at `now`.
pub(crate) fn note_core_state_line(now: Instant) {
    CORE_STATE_LINE_CLOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .note(now);
}

/// Restart the silence count at `now` (hold-core spawn, resume from suspend, passing probe).
pub(crate) fn restart_core_state_line_clock(now: Instant) {
    CORE_STATE_LINE_CLOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .restart(now);
}

/// How long the core has been silent, `None` when unknown.
pub(crate) fn core_state_line_silence(now: Instant) -> Option<std::time::Duration> {
    CORE_STATE_LINE_CLOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .silence(now)
}

/// K3: is this a line the held monitor counts as «the core is working on it»: a classified
/// «VPNCORE raise_state:» line or a «Waiting recovery:» line. The core logs them at INFO and the
/// app never runs it below INFO (`core_level`), so they always reach the reader (A4).
fn is_core_state_line(line: &str) -> bool {
    core_state_of(line).is_some() || line.contains("Waiting recovery:")
}

/// The stages of one core stop, each measured from the moment Ctrl+C went out (DET-05, DD-11). A
/// stage that was not seen is `None` and reads «not seen» in the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StopTimes {
    /// Ctrl+C to the core's VPN_SS_DISCONNECTED line.
    pub disconnected: Option<std::time::Duration>,
    /// Ctrl+C to the moment the core's own WinTUN adapter was gone from the adapter list.
    pub adapter_gone: Option<std::time::Duration>,
    /// Ctrl+C to the moment the process was seen gone.
    pub exit: Option<std::time::Duration>,
    /// The process needed the hard kill.
    pub hard: bool,
}

/// The one fixed line every core stop writes, so the next drop report shows where the wait went.
/// Only milliseconds and fixed words (D-29).
pub(crate) fn stop_line(times: &StopTimes) -> String {
    fn part(d: Option<std::time::Duration>) -> String {
        match d {
            Some(d) => format!("{} ms", d.as_millis()),
            None => "not seen".to_string(),
        }
    }
    format!(
        "[vpn] core stop: ctrl-c to disconnected {}, to adapter-gone {}, to exit {}, {}",
        part(times.disconnected),
        part(times.adapter_gone),
        part(times.exit),
        if times.hard { "hard" } else { "graceful" }
    )
}

/// Write the stop line of the core `pid`, whose Ctrl+C went out at `ctrl_c_at`. DISCONNECTED is read
/// by pid; a note older than the Ctrl+C is not a part of this stop and reads «not seen».
fn log_stop_line(
    pid: u32,
    ctrl_c_at: Instant,
    adapter_gone_at: Option<Instant>,
    exit: Option<std::time::Duration>,
    hard: bool,
) {
    let since = |at: Option<Instant>| at.and_then(|t| t.checked_duration_since(ctrl_c_at));
    let times = StopTimes {
        disconnected: since(disconnected_at(pid)),
        adapter_gone: since(adapter_gone_at),
        exit,
        hard,
    };
    crate::logging::log_app("INFO", &stop_line(&times));
}

/// The line the core logs once its Kill Switch block is installed (`net/src/os_tunnel_win.cpp`).
/// The app raises `held` only after the hold core says it (K3): until then the old state is shown.
/// A test pins the text against the core source.
pub(crate) const KILL_SWITCH_BLOCK_MARKER: &str = "Kill switch block installed";

/// K3: may the app say «held» for this block line? Only when the core that logged it is the hold
/// core, belongs to the current session generation and is the newest core of it. A block line of
/// an ordinary core, a superseded session or an older core never raises the flag.
fn should_raise_held(hold_core: bool, current_generation: bool, newest_core: bool) -> bool {
    hold_core && current_generation && newest_core
}

/// A2 / HOLD-CRASH: is a dying hold core replaced? Only when the hold rule still says Hold and the
/// one limiter allows it: at most one start per `STUCK_RESTART_MIN_INTERVAL_SECS` since the last
/// hold-core start. `last_start` is `SessionContext.hold_core_started_at`, the same clock 40-16's
/// stuck restart reads; there is no loop-local clock.
///
/// A core that finds no way out of this PC ends at once. That is no crash and the limiter does not
/// count it: the replacement waits for the network before it is started (`start_hold_core`).
fn hold_core_restart_due(
    decision: crate::kill_switch_hold::HoldDecision,
    last_start: Option<Instant>,
    now: Instant,
    way_out: bool,
) -> bool {
    decision == crate::kill_switch_hold::HoldDecision::Hold
        && (!way_out || crate::kill_switch_hold::stuck_restart_allowed(last_start, now))
}

/// The log line for a dying hold core that is NOT replaced. A Release (terminal reason, user
/// intent) and a refused restart (rate limit) are different facts and need different fixed lines.
fn hold_core_end_log_line(decision: crate::kill_switch_hold::HoldDecision) -> &'static str {
    match decision {
        crate::kill_switch_hold::HoldDecision::Hold => {
            "[hold] the hold core ended again within 300 s, ending the hold"
        }
        crate::kill_switch_hold::HoldDecision::Release => {
            "[hold] the hold core ended and the hold rule says release, ending the hold"
        }
    }
}

/// K3: a core logged its block line. Applies the same generation and newest-pid gates as
/// `observe_core_state`, reads the hold-core mark with the session lock released before the call,
/// and lets `set_held` be the single writer of the flag.
fn observe_hold_block(app: &tauri::AppHandle, session_generation: u64, my_pid: u32) {
    let Some(app_state) = app.try_state::<AppState>() else {
        return;
    };
    let live = app_state
        .connection_generation
        .load(std::sync::atomic::Ordering::SeqCst);
    let current_generation = crate::lifecycle::is_current_generation(session_generation, live);
    let (hold_core, newest_core) = {
        let ctx = app_state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        (
            ctx.overrides.hold_core,
            !ctx.contact.pid.is_some_and(|pid| pid != my_pid),
        )
    };
    if should_raise_held(hold_core, current_generation, newest_core) {
        crate::commands::vpn::set_held(app, true);
    }
}

/// G-36-2: record a core state line in the session context, for the CURRENT session's core only.
/// A recovery line of an HTTP/3 core stamps the session and wakes the monitor, which declares the
/// tunnel loss if the core is still recovering after its grace; the core's own CONNECTED line ends
/// the episode. A line of a superseded session or of another core process changes nothing, and
/// every spawn record clears the stamp as well. A fixed phrase only is logged (D-29).
///
/// D-07: a recovery line of the current core also opens the drop summary, for every spawned
/// protocol, and the same core's CONNECTED line closes it as recovered. A declaration of the
/// monitor, the uplink-loss path or a core exit takes the draft over (`adopt_drop`).
fn observe_core_state(
    app: &tauri::AppHandle,
    state: CoreState,
    session_generation: u64,
    my_pid: u32,
) {
    let Some(app_state) = app.try_state::<AppState>() else {
        return;
    };
    let live = app_state
        .connection_generation
        .load(std::sync::atomic::Ordering::SeqCst);
    if !crate::lifecycle::is_current_generation(session_generation, live) {
        return;
    }
    let mut ctx = app_state
        .session_context
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // The contact record is keyed by the pid of the newest core: a late line of an older core of
    // the same session must not stamp the newer one.
    if ctx.contact.pid.is_some_and(|pid| pid != my_pid) {
        return;
    }
    match state {
        CoreState::Connected => {
            crate::session_override::note_core_connected(&mut ctx);
            crate::session_override::note_core_up(&mut ctx);
            crate::session_override::note_core_connected_line(&mut ctx, Instant::now());
            let http2_before = ctx.core_runs_http2_after_recovery;
            let marked = crate::session_override::note_core_protocol_event(
                &mut ctx,
                crate::session_override::CoreProtocolEvent::Connected,
            );
            crate::commands::ping::note_server_connected();
            // D-21: the HTTP/3 phase ends here. Its length is read from the phase clock before the
            // clock restarts for the HTTP/2 phase.
            let now = Instant::now();
            let http3_lived = if marked {
                crate::session_override::session_secs_at(&ctx, now)
            } else {
                None
            };
            if marked {
                crate::session_override::note_protocol_phase(&mut ctx, now);
            }
            let config_path = if marked {
                app_state.config_path.lock().ok().and_then(|g| g.clone())
            } else {
                None
            };
            // The mark also goes off when a later recovery pinged again, so any change counts.
            let protocol_changed = ctx.core_runs_http2_after_recovery != http2_before;
            // D-07: the core's own CONNECTED line closes the self-recovery draft it opened.
            let recovered = crate::session_override::take_self_recovery(&mut ctx, my_pid);
            drop(ctx);
            if marked {
                // D-21: one line per end. A self-recovery that closes on this same line writes the
                // end in its drop summary below and says there that the core moved to HTTP/2; a
                // separate move line would repeat the moment with a second length.
                if recovered.is_none() {
                    // The manifest is read after the session lock is released. A name that cannot
                    // be found is no name, never an error.
                    let name = config_path
                        .as_deref()
                        .and_then(crate::connectivity::config_id_for_path)
                        .and_then(|id| crate::drop_journal::server_name(&id));
                    log_core_moved_to_http2(name.as_deref(), http3_lived);
                }
                crate::notify::fire_http2_switch_plate(app);
            }
            if protocol_changed {
                crate::session_override::notify_session_overrides_changed(app);
            }
            if let Some(draft) = recovered {
                crate::connectivity::record_drop_draft(
                    app,
                    draft,
                    crate::drop_journal::DropAction::Recovered,
                    None,
                    marked,
                );
                let msg = "[vpn] the core recovered by itself - drop summary written (D-07)";
                eprintln!("{msg}");
                crate::logging::log_app("INFO", msg);
            }
        }
        CoreState::Recovering => {
            // CORE-H3-01: the protocol bookkeeping follows every recovery line, before the
            // HTTP/3 check below, because the mark itself checks the spawned protocol.
            crate::session_override::note_core_protocol_event(
                &mut ctx,
                crate::session_override::CoreProtocolEvent::RecoveryStarted,
            );
            let http3 = ctx
                .facts
                .as_ref()
                .is_some_and(|f| f.protocol == crate::session_override::ProfileProtocol::Http3);
            // The monitor's grace stamp is for HTTP/3 spawns only (the stamp is also cleared by
            // `end_core_recovery_episode`), so it cannot be the signal of a self-recovery summary.
            let first =
                http3 && crate::session_override::note_core_recovering(&mut ctx, Instant::now());
            // Owner check V1: every protocol starts the clock of the long-recovery verdict.
            let first_down = crate::session_override::note_core_down(&mut ctx, Instant::now());
            drop(ctx);
            // D-07 (clarified 2026-10-28): every spawned protocol gets its summary, so the draft
            // opens on the recovery line itself, with the guard released (it reads the manifest).
            crate::connectivity::open_self_recovery_draft(app, my_pid);
            if first {
                let msg = "[vpn] core reports recovery on the live session (G-36-2)";
                eprintln!("{msg}");
                crate::logging::log_app("INFO", msg);
                crate::connectivity::wake_monitor_for_core_state();
            } else if first_down {
                // The monitor times the long-recovery verdict from this moment, not from the end
                // of its current poll sleep.
                crate::connectivity::wake_monitor_for_core_state();
            }
        }
    }
}

/// CORE-H3-01 / D-21: the one log line for the moment the session is marked as running HTTP/2 after
/// a recovery without a new ping: server, how long HTTP/3 lived, and that the core ended it. Fixed
/// phrases, a number and the cleaned server name only (D-29).
fn log_core_moved_to_http2(server_name: Option<&str>, http3_lived_secs: Option<u64>) {
    let msg = crate::drop_journal::core_moved_to_http2_line(server_name, http3_lived_secs);
    eprintln!("{msg}");
    crate::logging::log_app("INFO", &msg);
}

/// True for the core's «VPNCORE vpn_connect: [N] ...» opener and for nothing else: its «Done»
/// line and every other core line, including the `vpn_listen` openers, are rejected.
fn is_connect_start_line(line: &str) -> bool {
    let line = line.trim_end();
    line.contains(CONNECT_START_TAG) && line.ends_with(CONNECT_START_SUFFIX)
}

/// D-03 / R-03: the runtime copy holds the password, so it lives only until the core has read it.
/// Core 1.3.0 parses the profile once in `run_client`, before it logs `vpn_connect` (see
/// `trusttunnel/src/trusttunnel_client.cpp:267-276`), so the first start line of a core means the
/// file is no longer needed. Takes the guard out of `copy` and drops it, which deletes the file;
/// `true` only when a copy was released. Any other line, or a copy that is already gone, does
/// nothing. `OverrideCopy`'s `Drop` stays the fallback when no start line ever arrives.
fn take_copy_on_start(
    line: &str,
    copy: &mut Option<crate::session_override::OverrideCopy>,
) -> bool {
    is_connect_start_line(line) && copy.take().is_some()
}

/// The reader's side of [`take_copy_on_start`]: release the copy held by THIS core's child, found
/// in the shared child slot by pid. A child of another core (a superseded one still reading, or a
/// newer one) is never touched: deleting a newer core's copy before it read the file would make it
/// fail. If the door has not stored the child yet the copy simply stays until `Drop`. D-29: logs
/// nothing, the path names a password-bearing file.
fn release_runtime_copy(child_state: &Mutex<Option<SidecarChild>>, my_pid: u32, line: &str) {
    if !is_connect_start_line(line) {
        return;
    }
    let mut guard = child_state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(child) = guard.as_mut() {
        if child.child.pid() == my_pid {
            take_copy_on_start(line, &mut child.override_copy);
        }
    }
}

/// CORE-H3-02, CONN-DNS-03: is `my_pid`'s core being stopped for a restart inside its own connect (a
/// stalled handshake, or silent names next to AdGuard)? Its teardown lines
/// may carry a pending connect error; like a user stop, that must raise no Error and no plate,
/// because the restart owns the session.
fn stopping_for_stall_restart(app: &tauri::AppHandle, my_pid: u32) -> bool {
    app.try_state::<AppState>().is_some_and(|state| {
        let ctx = state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::session_override::stopped_for_stall_restart(&ctx.contact, my_pid)
    })
}

/// True for the core's «VPNCORE pinger_handler: [N] Using endpoint: ...» line and for nothing
/// else: another `pinger_handler` line or a «Using endpoint» text elsewhere does not count.
fn is_endpoint_chosen_line(line: &str) -> bool {
    line.find(ENDPOINT_CHOSEN_TAG)
        .is_some_and(|at| line[at..].contains(ENDPOINT_CHOSEN_MARKER))
}

/// The round trip at the end of that line: «..., ping=95ms». A server next door answers in less than
/// one, and a zero would read as «no ping».
fn endpoint_ping_ms(line: &str) -> Option<u32> {
    let (_, ping) = line.trim_end().rsplit_once(", ping=")?;
    let ms: u32 = ping.strip_suffix("ms")?.parse().ok()?;
    Some(ms.max(1))
}

/// True for the core's two TUN-listener-ready lines — «VPNCORE vpn_listen: [0] Done» and «VPNCORE
/// start_listening: [0] Client has been successfully prepared to run» — and for nothing else: the
/// «...» openers, the failure line of `start_listening`, and every other «Done» line (vpn_open /
/// vpn_connect / vpn_stop / vpn_close) are rejected.
fn is_tun_listener_ready_line(line: &str) -> bool {
    let line = line.trim_end();
    (line.contains(TUN_LISTENER_TAG) && line.ends_with(TUN_LISTENER_DONE_SUFFIX))
        || (line.contains(TUN_LISTENER_PREPARED_TAG)
            && line.ends_with(TUN_LISTENER_PREPARED_SUFFIX))
}

/// G-03.1-7: the Connected gate of ONE core process. The core creates the WinTUN adapter on its main
/// thread in parallel with the endpoint connect, so the endpoint line alone does not mean a tunnel
/// exists: a traffic probe started on it can pass over the physical network while the adapter is
/// still being created, and the app would report a working VPN with no tunnel and no killswitch.
/// The gate therefore opens only once BOTH lines were seen, in either order, and opens exactly once
/// (the once-per-process latch that keeps a still-alive core's later log lines — including its own
/// recovery's second «Successfully connected to endpoint» — from re-asserting Connected).
/// A respawned core gets a fresh value (`Default` is closed). Pure, so the rule is unit-testable.
#[derive(Default)]
struct ConnectReadiness {
    endpoint_connected: bool,
    tun_listener_ready: bool,
    probe_started: bool,
    /// CONN-DNS-03: does this core see the names of the PC?
    names_watch: crate::adguard::NamesWatch,
}

impl ConnectReadiness {
    /// Feed one core log line. Returns true exactly once: on the first line after which both the
    /// endpoint and the listener have been seen.
    fn observe(&mut self, line: &str) -> bool {
        if line.contains(ENDPOINT_CONNECTED_MARKER) {
            self.endpoint_connected = true;
        }
        if is_tun_listener_ready_line(line) {
            self.tun_listener_ready = true;
        }
        if self.endpoint_connected && self.tun_listener_ready && !self.probe_started {
            self.probe_started = true;
            return true;
        }
        false
    }
}

/// Check sidecar log lines for connection milestones. The traffic-readiness probe starts only after the
/// SAME core process reported BOTH the endpoint handshake AND its TUN listener ready (`ConnectReadiness`,
/// either order — G-03.1-7); then "connected" is emitted once a real traffic-readiness probe succeeds
/// (3.8 delay-green) — a DNS-independent raw-IP HTTPS round-trip through the tunnel — capped
/// at TRAFFIC_READINESS_CAP, then emitted anyway as an honest fallback so http2 stays fast while http3
/// holds «Подключение» until traffic actually flows. A core that reaches the endpoint but never
/// reports its listener stays «Подключение...» and the connect-timeout watchdog ends it.
// Internal reader-task helper: the args are the line + the app handle + the shared disconnecting Arc +
// the per-lifetime state (dns flag + the Connected gate) + spawn_time + the session generation (3.1b).
// They are all genuinely distinct inputs threaded straight from the reader loop; bundling them into a
// struct would only move the noise, so allow the arg count here.
#[allow(clippy::too_many_arguments)]
async fn check_sidecar_markers(
    line: &str,
    app: &tauri::AppHandle,
    disconnecting: &Arc<Mutex<bool>>,
    dns_proxy_ready: &mut bool,
    readiness: &mut ConnectReadiness,
    spawn_time: &Instant,
    // 3.1b R-GEN (F14): the generation of the session this reader task belongs to. Used to gate the
    // Connected emit (both the sync and the detached-probe path) against a superseded/cancelled
    // session — a buffered "Successfully connected" from a dead session must not write a bogus
    // Connected (the sync path previously had no staleness guard at all).
    session_generation: u64,
    // The pid of the core this reader belongs to: the contact record is keyed by it (FAIL-07), so a
    // late line of a superseded core can never feed the clock of the core that replaced it.
    my_pid: u32,
) {
    let cancelled = disconnecting.lock().map(|g| *g).unwrap_or(false);
    if cancelled {
        return;
    }

    // FAIL-07 / E-08 / E-09: publish the endpoint-contact facts the walk's 5 s rule reads. The
    // start line opens the clock, the handshake line closes it for good. Milliseconds only in the
    // log (D-29).
    let contact_line = if is_connect_start_line(line) {
        Some(crate::session_override::ContactLine::Start)
    } else if is_endpoint_chosen_line(line) {
        Some(crate::session_override::ContactLine::EndpointChosen {
            ping_ms: endpoint_ping_ms(line),
        })
    } else if line.contains(ENDPOINT_CONNECTED_MARKER) {
        Some(crate::session_override::ContactLine::Answered)
    } else {
        None
    };
    if let Some(kind) = contact_line {
        let first_choice = match app.try_state::<crate::commands::AppState>() {
            Some(state) => {
                let live = state
                    .connection_generation
                    .load(std::sync::atomic::Ordering::SeqCst);
                let mut ctx = state
                    .session_context
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let first = crate::session_override::observe_contact(
                    &mut ctx.contact,
                    my_pid,
                    kind,
                    Instant::now(),
                );
                // CORE-H3-01: a new ping inside a recovery means the core opens its next session
                // with the HTTP/3 connector it just made. Only the newest core of the current
                // session may say so: the contact record is keyed by its pid.
                if matches!(
                    kind,
                    crate::session_override::ContactLine::EndpointChosen { .. }
                ) && crate::lifecycle::is_current_generation(session_generation, live)
                    && ctx.contact.pid == Some(my_pid)
                {
                    crate::session_override::note_core_protocol_event(
                        &mut ctx,
                        crate::session_override::CoreProtocolEvent::EndpointChosen,
                    );
                }
                first
            }
            None => false,
        };
        // CORE-H3-02: the server answered this core's ping; restart the core if the session does
        // not open within the limit. The watch decides on its own whether it still owns the
        // session (a first connect only), so arming it here costs nothing on a reconnect.
        if first_choice {
            crate::commands::vpn::start_handshake_stall_watch(
                app.clone(),
                session_generation,
                my_pid,
            );
        }
        if kind == crate::session_override::ContactLine::Start {
            let elapsed = spawn_time.elapsed().as_millis();
            let msg = format!("[vpn] T+{elapsed}ms: endpoint contact started");
            eprintln!("{msg}");
            crate::logging::log_app("INFO", &msg);
        }
    }

    crate::adguard::note_core_line(app, &mut readiness.names_watch, line, session_generation);

    // G-36-2: the core's own recovery lines.
    if let Some(core_state) = core_state_of(line) {
        observe_core_state(app, core_state, session_generation, my_pid);
    }

    // D-11a: a state line of the current session proves the core is working; the held monitor's
    // stuck verdict counts silence from the newest one.
    if is_core_state_line(line) {
        if let Some(app_state) = app.try_state::<AppState>() {
            let live = app_state
                .connection_generation
                .load(std::sync::atomic::Ordering::SeqCst);
            if crate::lifecycle::is_current_generation(session_generation, live) {
                note_core_state_line(Instant::now());
            }
        }
    }

    // K3: the hold core's block is up, so the app may say «held».
    if line.contains(KILL_SWITCH_BLOCK_MARKER) {
        observe_hold_block(app, session_generation, my_pid);
    }
    // What this core says about the share guard of the hotspot.
    crate::hotspot::guard::note_core_line(line, my_pid);

    // Track DNS proxy readiness from sidecar logs
    if !*dns_proxy_ready
        && (line.contains("DNS proxy listening") || line.contains("System DNS proxy listening"))
    {
        *dns_proxy_ready = true;
        let elapsed = spawn_time.elapsed().as_millis();
        let msg = format!("[vpn] T+{elapsed}ms: DNS proxy ready");
        eprintln!("{msg}");
        crate::logging::log_app("INFO", &msg);
    }

    // Track the two Connected preconditions (endpoint handshake, TUN listener). The gate observes the
    // line; the fixed phrases below are logged once, when the matching flag flips (D-29: a
    // millisecond count only, never core log text).
    let had_endpoint = readiness.endpoint_connected;
    let had_listener = readiness.tun_listener_ready;
    let both_seen = readiness.observe(line);
    if !had_endpoint && readiness.endpoint_connected {
        let elapsed = spawn_time.elapsed().as_millis();
        let msg = format!("[vpn] T+{elapsed}ms: handshake complete");
        eprintln!("{msg}");
        crate::logging::log_app("INFO", &msg);
    }
    if !had_listener && readiness.tun_listener_ready {
        let elapsed = spawn_time.elapsed().as_millis();
        let msg = format!("[vpn] T+{elapsed}ms: TUN listener ready");
        eprintln!("{msg}");
        crate::logging::log_app("INFO", &msg);
        // CONN-DNS-03: the core has just written the tunnel's DNS servers; Windows may not notice.
        if crate::connectivity::session_sets_system_dns(app) {
            crate::dns_client::tell_dns_client();
        }
        // D-12: a respawn stamped the previous core's exit. This line comes after the new core
        // installed its Kill Switch filters, so the interval is an upper bound of the time traffic
        // was unprotected. Milliseconds only (D-29).
        let gap = app
            .try_state::<crate::commands::AppState>()
            .and_then(|state| {
                let mut ctx = state
                    .session_context
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                crate::session_override::take_gap(&mut ctx, Instant::now())
            });
        if let Some(ms) = gap {
            let msg = format!("[vpn] protection gap between cores: ~{ms} ms");
            eprintln!("{msg}");
            crate::logging::log_app("INFO", &msg);
        }
    }

    // Start the readiness probe when the endpoint AND the TUN listener were both seen — ONCE per
    // sidecar lifetime (`ConnectReadiness::observe` opens exactly once). The old guard was ONLY
    // `!is_already_connected`, so after the connectivity monitor moved the status to
    // Recovering/Reconnecting on a drop, the NEXT stdout line from this still-alive sidecar saw
    // status != Connected and re-emitted Connected — overwriting «Восстановление»/«Переподключение»
    // back to «Подключено» (the stuck-green bug, UAT 65692c test 4). Latching the emit means the
    // monitor and the reconnect supervisor own every status transition after the first connect; a
    // respawned sidecar has its own fresh gate and connects the new session.
    if both_seen && !is_already_connected(app) {
        // The gate has already latched (a burst of stdout lines cannot re-enter);
        // emit_connected's own is_already_connected guard still prevents a duplicate
        // "vpn-status" event.
        // 3.8 delay-green (owner decision — HOLD «Подключение» until traffic actually flows): the
        // "Successfully connected" handshake edge is TUNNEL-UP, not TRAFFIC-READY. On http3/QUIC the
        // tunnel can be up while real traffic does not flow for ~30-40s (the «зелёная карточка
        // ≠ рабочий интернет»). So instead of flipping to Connected on the handshake edge, ALWAYS run a
        // traffic-readiness probe first (a DNS-independent raw-IP HTTPS round-trip through the tunnel — with killswitch ON it fails
        // exactly as long as real traffic fails, so it is honest by construction), capped at
        // TRAFFIC_READINESS_CAP, and emit Connected on success OR at the cap (honest fallback — we
        // cannot hold «Подключение» forever, so a notice says that no site has answered yet). For
        // http2 the probe succeeds ~instantly, so it stays fast; only http3's warmup shows
        // «Подключение» longer. `dns_proxy_ready` is still tracked and logged above but no longer
        // gates the emit — the probe implicitly waits for the DNS proxy too (it resolves through it).
        //
        // AUDIT-2026-06-11 #1 / 3.1b R-GEN: this probe task is DETACHED and calls emit_connected up to
        // TRAFFIC_READINESS_CAP later. It captures the SESSION identity NOW (the disconnecting Arc +
        // THIS session's generation) and re-checks it via probe_task_may_emit right before emitting —
        // a cancel / a newer session / a terminal Error during the window can never let a stale
        // Connected through (this is the risk the review flagged for the delay-green variant).
        {
            let app_clone = app.clone();
            let t = *spawn_time;
            let disc_for_probe = Arc::clone(disconnecting);
            // 3.1b R-GEN (F14): gate the detached probe against THIS session's generation (captured by
            // the reader task at spawn) rather than re-reading the live generation here — if the
            // generation already advanced by the time this marker was processed, a re-read would
            // capture the NEW generation and wrongly pass the gate for a superseded session.
            let captured_generation = Some(session_generation);
            tokio::spawn(async move {
                // 3.8 F-3: bound the probe budget so the honest fallback emit precedes the 60s
                // connect-timeout watchdog. The cap alone (measured from the handshake) could
                // exceed the deadline on a late handshake and let the watchdog kill a nearly-ready
                // session. `t.elapsed()` here is the time since spawn at probe-start (≈ handshake).
                // No watchdog waits for a core that holds the Kill Switch, and its server may answer
                // an hour after its start: it gets the whole time, or it would turn green unasked.
                let gate_started = Instant::now();
                let probe_budget = if holds_the_block(&app_clone) {
                    TRAFFIC_READINESS_CAP
                } else {
                    traffic_readiness_budget(t.elapsed())
                };
                let probe_ok = dns_probe(probe_budget).await;
                // G-38-12: the pinned probe passes while the profile DNS is dead, so after it one
                // name lookup that cannot come from the resolver cache must be answered through the
                // tunnel (NXDOMAIN counts). It only delays green, inside the same budget plus a
                // floor that stays within the watchdog margin; when nothing answers, Connected is
                // still emitted below and a stable notice is raised instead (never a disconnect).
                // CONN-DNS-03: AdGuard does not start to answer by itself, so next to it the check
                // is short, and the first connect restarts its core once instead of waiting.
                let names = if probe_ok {
                    let name_budget =
                        crate::name_check::name_check_budget(probe_budget, gate_started.elapsed());
                    let sets_dns = crate::connectivity::session_sets_system_dns(&app_clone);
                    Some(crate::name_check::names_at_the_gate(name_budget, sets_dns).await)
                } else {
                    None
                };
                let names_answered = names.map(|names| names.answered);
                let names = names.unwrap_or_default();
                crate::name_check::note_names_after_reconnect(
                    session_generation,
                    names_answered,
                    gate_started.elapsed(),
                );
                if names.adguard
                    && !names.refused
                    && crate::commands::vpn::restart_for_silent_names(
                        &app_clone,
                        session_generation,
                        my_pid,
                    )
                {
                    return;
                }
                let elapsed = t.elapsed().as_millis();
                if probe_ok && names_answered == Some(true) {
                    crate::logging::log_app("INFO", &format!("[vpn] T+{elapsed}ms: traffic-ready (probe ok, names ok) — emitting Connected (3.8 delay-green)"));
                } else if probe_ok {
                    crate::logging::log_app("WARN", &format!("[vpn] T+{elapsed}ms: traffic-ready (probe ok) but no name lookup was answered — emitting Connected with a DNS notice (G-38-12)"));
                } else {
                    crate::logging::log_app("WARN", &format!("[vpn] T+{elapsed}ms: traffic-readiness cap reached — nothing came back through the VPN (3.8 delay-green)"));
                }
                // AUDIT-2026-06-11 #1: bail when the session this latch belonged to is
                // no longer live. All four signals are needed: the transient
                // `disconnecting` covers an IN-FLIGHT cancel; the durable
                // `user_disconnect_requested` covers a COMPLETED cancel (the transient
                // flag is reset at the end of vpn_disconnect — WR-01/T-31); the
                // generation covers any newer connect/disconnect; and the in-progress
                // status check covers a terminal Error (connect-timeout), which does
                // NOT bump the generation. Status writes still route ONLY through
                // set_vpn_status — this gate just stops a stale actor from writing
                // (D-01 single-mutator invariant untouched).
                let disconnecting_now = disc_for_probe.lock().map(|g| *g).unwrap_or(false);
                let may_emit = match (app_clone.try_state::<AppState>(), captured_generation) {
                    (Some(state), Some(captured)) => {
                        use std::sync::atomic::Ordering;
                        let durable = state.user_disconnect_requested.load(Ordering::SeqCst);
                        let live = state.connection_generation.load(Ordering::SeqCst);
                        let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
                        // A walk goes from server to server in one generation: the gate of a server
                        // it has left says nothing about the next one.
                        let core = state.sidecar_child.lock();
                        let core = core.unwrap_or_else(|e| e.into_inner());
                        let core = core.as_ref().map(|c| c.child.pid());
                        probe_task_may_emit(disconnecting_now, durable, captured, live, status)
                            && gate_speaks_for_the_core(my_pid, core, process_is_alive)
                    }
                    // No AppState / no captured generation ⇒ the session's liveness
                    // cannot be proven — suppress rather than risk a stale Connected.
                    _ => false,
                };
                if !may_emit {
                    crate::logging::log_app(
                        "INFO",
                        &format!("[vpn] T+{elapsed}ms: readiness probe finished but the session is stale/cancelled — suppressing Connected (AUDIT #1)"),
                    );
                    return;
                }
                // Nothing came back through the VPN in all this time. While the walk has another
                // server to go to, this one has had its turn.
                if !probe_ok && crate::connectivity::pass_over_silent_server(&app_clone) {
                    return;
                }
                // G-36-2: a probe that really passed is the proof the monitor's fresh-HTTP/3 check
                // is armed by. A cap fallback proves nothing and records nothing, so the Kill
                // Switch warm-up rule keeps protecting such a session. The lock is released before
                // the emit; nothing awaits under it.
                if probe_ok {
                    if let Some(state) = app_clone.try_state::<AppState>() {
                        let mut ctx = state
                            .session_context
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        crate::session_override::confirm_traffic(&mut ctx, Instant::now());
                    }
                }
                // Asked while the status is still that of the connect (CONN-DNS-04).
                let restarted = crate::commands::vpn::restarted_for_silent_names(
                    &app_clone,
                    session_generation,
                );
                emit_connected(&app_clone, &t);
                // After the green emit, so the notice rides a session the window already shows as
                // Connected; the watcher clears it when a later lookup is answered.
                if !probe_ok {
                    crate::name_check::raise_no_answer_notice(&app_clone, session_generation);
                } else if gate_raises_dns_notice(probe_ok, names_answered) {
                    if let Some(generation) = captured_generation {
                        crate::name_check::raise_notice(
                            &app_clone,
                            generation,
                            names.adguard,
                            restarted,
                        );
                    }
                }
            });
        }
    }
}

/// G-38-12: does the gate raise the «DNS не отвечает» notice? Only when the traffic probe passed and
/// no name lookup was answered before the budget ended. A cap fallback without a passed probe says
/// nothing about names and raises nothing; answered names raise nothing.
fn gate_raises_dns_notice(probe_ok: bool, names_answered: Option<bool>) -> bool {
    probe_ok && names_answered == Some(false)
}

/// AUDIT-2026-06-11 #1: pure staleness gate for the detached DNS-probe task.
///
/// The probe task latches at handshake time (`check_sidecar_markers`) but emits up
/// to 10s later — after the user may have cancelled, or the connect-timeout
/// watchdog may have set a terminal Error. It may emit Connected ONLY while:
/// - no disconnect is in flight (transient `disconnecting` flag), AND
/// - no COMPLETED manual disconnect happened (durable `user_disconnect_requested`,
///   T-31 — the transient flag is already reset at the end of vpn_disconnect), AND
/// - the connection generation captured at latch time is still the live one (any
///   newer connect/disconnect advances it — `lifecycle::is_current_generation`), AND
/// - the live status is still an IN-PROGRESS connect state (Connecting for a first
///   connect, Reconnecting for a supervisor respawn). A terminal Error (e.g.
///   connect-timeout at T+60s with the handshake at ~T+55s) does NOT bump the
///   generation, so this status check is what protects it; Disconnected/Recovering/
///   Connected are owned by other actors and must not be overwritten either.
///
/// Pure (no IO / no locks) so the decision matrix is unit-testable.
fn probe_task_may_emit(
    disconnecting: bool,
    user_disconnect_requested: bool,
    captured_generation: u64,
    live_generation: u64,
    status: VpnStatus,
) -> bool {
    !disconnecting
        && !user_disconnect_requested
        && crate::lifecycle::is_current_generation(captured_generation, live_generation)
        && matches!(status, VpnStatus::Connecting | VpnStatus::Reconnecting)
}

/// AUDIT-2026-06-11 #4: pure identity gate for the reader task's Terminated arm.
///
/// The arm may act on the SHARED session state (clear the `sidecar_child` slot,
/// write a status, hand off to the reconnect supervisor) only when the slot is
/// EMPTY (this child was already taken out — intentional disconnect / respawn
/// kill, the legitimate own-child paths) or still holds THIS child's own pid.
/// When the slot holds a DIFFERENT pid, a newer session owns the state: clearing
/// the slot would DROP the new `SidecarChild` (closing its KILL_ON_JOB_CLOSE job
/// handle ⇒ the OS kills the fresh sidecar mid-handshake) and the trailing status
/// write would clobber the new session's status.
fn terminated_arm_owns_state(my_pid: u32, stored_pid: Option<u32>) -> bool {
    stored_pid.is_none() || stored_pid == Some(my_pid)
}

/// May the gate of the core `my_pid` turn the session green? The slot holds that core or, for a
/// moment after its start, nothing yet. An empty slot is also what a core leaves that has ended
/// while the gate was asking, and «Подключено» for that one is untrue.
fn gate_speaks_for_the_core(
    my_pid: u32,
    stored_pid: Option<u32>,
    is_alive: impl Fn(u32) -> bool,
) -> bool {
    stored_pid.map_or_else(|| is_alive(my_pid), |stored| stored == my_pid)
}

/// AUDIT-2026-06-11 #4: does the PID file's current contents record `my_pid`?
/// The Terminated arm deletes `.sidecar-pro.pid` only when this is true — a
/// respawn may have already saved the NEW child's pid into the same file, and an
/// old child's late Terminated must not strip the new session's crash-cleanup
/// fallback. Pure string→decision so it is unit-testable without touching disk.
fn pid_file_records_pid(contents: &str, my_pid: u32) -> bool {
    contents.trim().parse::<u32>().ok() == Some(my_pid)
}

/// True when the single owner already reports `Connected` — the double-emit guard.
fn is_already_connected(app: &tauri::AppHandle) -> bool {
    app.try_state::<AppState>()
        .and_then(|s| s.vpn_status.lock().ok().map(|g| *g == VpnStatus::Connected))
        .unwrap_or(false)
}

fn emit_connected(app: &tauri::AppHandle, spawn_time: &Instant) {
    // Guard against double-emit
    if is_already_connected(app) {
        return;
    }
    let total = spawn_time.elapsed().as_millis();
    let msg = format!("[vpn] T+{total}ms: VPN fully ready");
    eprintln!("{msg}");
    crate::logging::log_app("INFO", &msg);
    // D-08 lifecycle marker (3): handshake / connected — fixed phrase, DEV-gated.
    emit_lifecycle_marker(app, handshake_marker(), "info");
    // Route through the single mutator — normalizes to {status:"connected",error:null}.
    if let Some(state) = app.try_state::<AppState>() {
        // D-07: when this connection began, so a later drop can say how long it had lasted. The
        // stamp is taken under the session lock and released before the status write; nothing
        // awaits under it.
        // The protocol in use is read under the same lock for the unexpected-end marker below.
        let protocol = {
            let mut ctx = state
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            crate::session_override::note_session_connected(&mut ctx, Instant::now());
            ctx.facts.as_ref().and_then(|facts| {
                crate::session_override::protocol_in_use(facts, ctx.core_runs_http2_after_recovery)
            })
        };
        set_vpn_status(app, &state, VpnStatus::Connected, None);
        // K4 recovery order: Connected first, while `held` is still true, then the hold ends at
        // once. The hold-core mark goes with it, so a later reconnect is an ordinary one and its
        // copy carries no `connect_retry`.
        state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .overrides
            .hold_core = false;
        if state.held.load(std::sync::atomic::Ordering::SeqCst) {
            crate::commands::vpn::set_held(app, false);
        }
        // D-21: record the live session so a start after a crash or a power cut can say how long
        // it lived. The manifest is read after the session lock is released; a name that cannot be
        // found is no name. Nothing is written while full logs are off.
        let name = state
            .config_path
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .as_deref()
            .and_then(crate::connectivity::config_id_for_path)
            .and_then(|id| crate::drop_journal::server_name(&id));
        crate::session_marker::note_connected(name.as_deref(), protocol);
    }
}

/// 16-08 (gap 5c): the delay-green readiness gate. Returns true the moment a real
/// DNS-INDEPENDENT traffic round-trip succeeds through the tunnel, or false when
/// `max_wait` elapses first.
///
/// Historically this resolved a hostname via `tokio::net::lookup_host` — a DNS-ONLY
/// signal. But the connectivity monitor itself already rejects DNS as unreliable
/// (FIX-E, connectivity.rs): the sidecar DNS proxy (a DoH/DoT AdGuard upstream on
/// the IP/self-hosted config) warms and ANSWERS DNS while the data path is still
/// settling → «Подключено» flipped green before real traffic flowed (owner UAT:
/// «зелёная карточка ≠ рабочий интернет» on the IP variant). Now this loops
/// `connectivity::probe_gate_once` (HTTPS to pinned hosts) on the SAME 500ms cadence, so green
/// fires only after a genuine round-trip. An answer that a rule of the user sends past the VPN is
/// no proof and does not count.
///
/// The name is kept so the single caller (delay-green probe task) and the
/// `traffic_readiness_budget` cap + `probe_task_may_emit` staleness gate around it
/// stay byte-for-byte. `max_wait` (the budget) still caps total time, so the honest
/// fallback emit always precedes the 60s connect-timeout watchdog (proven by
/// `traffic_readiness_budget_stays_under_watchdog`). Each attempt is bounded by a
/// short per-attempt timeout so a black-holing path cannot overrun `max_wait`.
async fn dns_probe(max_wait: std::time::Duration) -> bool {
    // Per-attempt round-trip budget: deliberately MIRRORS the monitor's tight liveness
    // timeout `connectivity::TUNNEL_PROBE_TIMEOUT_SECS` (= 3s). The literal is kept local
    // (rather than importing the constant) only to avoid widening that constant's private
    // visibility for a single mirror; if the monitor's timeout ever changes, update this to
    // match. It is additionally clamped to what remains of `max_wait` on the final attempt,
    // so total time never exceeds the budget cap.
    const PER_ATTEMPT: std::time::Duration = std::time::Duration::from_secs(3);
    let start = Instant::now();
    while start.elapsed() < max_wait {
        let remaining = max_wait.saturating_sub(start.elapsed());
        let attempt_timeout = std::cmp::min(PER_ATTEMPT, remaining);
        if crate::connectivity::probe_gate_once(attempt_timeout).await {
            return true;
        }
        // Same 500ms inter-attempt cadence as the historical DNS loop — but only
        // sleep if the budget still has room, so we never overshoot max_wait waiting.
        if start.elapsed() + std::time::Duration::from_millis(500) >= max_wait {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    false
}

/// T-32: every NOISY_FLUSH_EVERY-th swallowed repeat emits a liveness summary so a
/// long-running burst is still visible in the panel/file without flooding either.
const NOISY_FLUSH_EVERY: u64 = 1000;

/// T-32 (2026-06-11): classify a sidecar stdout line as known flood noise.
/// Returns the burst key (a STABLE label used for counting + the summary line)
/// for lines that arrive thousands-at-a-time when the tunnel dies, None for
/// everything else. Deliberately narrow — only patterns CONFIRMED to flood are
/// collapsed, so novel diagnostics are never hidden. The id=N varies per line,
/// which is why dedup is keyed on this label, not on the raw line.
fn noisy_line_key(line: &str) -> Option<&'static str> {
    if line.contains("DNS proxy request id=") && line.contains("failed") {
        return Some("DNS_HANDLER: DNS proxy request failed");
    }
    None
}

fn parse_log_level(line: &str) -> &str {
    let lower = line.to_lowercase();
    if lower.contains("[error]") || lower.contains("error:") {
        "error"
    } else if lower.contains("[warn]") || lower.contains("warning:") {
        "warn"
    } else if lower.contains("[debug]") || lower.contains("dbg") {
        "debug"
    } else if lower.contains("[trace]") {
        "trace"
    } else {
        "info"
    }
}

// ── 37.1 D-08: fold repeated core lines ──────────────────────────────────────────────────────────
//
// Routine repeats (for example `[ROUTE] DIRECT process: <app>`, one line per connection of a
// process-routed app) must not bury the line that explains a drop. The first line of each key
// passes; its identical repeats are counted and replaced by one `[fold] ...` summary. The marker
// parsing in the reader still sees EVERY line: folding only decides what is logged and shown.

/// How many different keys are tracked at once. A burst of a few apps interleaves, so tracking only
/// the previous line (the T-32 behaviour) would never fold it. A log that interleaves more than this
/// folds less (more lines), and nothing is lost.
const FOLD_SLOTS: usize = 16;

/// A key with repeats that has not repeated for this long is summarised and starts over.
const FOLD_QUIET: std::time::Duration = std::time::Duration::from_secs(30);

/// The reader wakes at this interval even when the core is silent, so a run followed by silence
/// still gets its summary (see the reader loop).
const FOLD_TICK: std::time::Duration = std::time::Duration::from_secs(5);

/// The level tokens the core prints between its time and `[pid]`.
const CORE_LEVELS: [&str; 8] = [
    "TRACE", "DEBUG", "INFO", "WARN", "WARNING", "ERROR", "CRITICAL", "FATAL",
];

/// Splits a core line `[app time] DD.MM.YYYY HH:MM:SS.ffffff LEVEL [pid] text` into the level token
/// and the text after `[pid] `. `None` when the line has no such prefix (stderr text, app lines).
fn split_core_prefix(line: &str) -> Option<(&str, &str)> {
    let mut from = 0;
    while let Some(offset) = line[from..].find('[') {
        let open = from + offset;
        let after = &line[open + 1..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && after[digits..].starts_with("] ") {
            if let Some(level) = line[..open].split_whitespace().next_back() {
                if CORE_LEVELS
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(level))
                {
                    return Some((level, after[digits + 2..].trim()));
                }
            }
        }
        from = open + 1;
    }
    None
}

/// The key two lines share when they are the same message at another time: the text after the
/// core's `[pid] ` prefix; the T-32 label for the DNS proxy flood. `None` means the line is never
/// folded: a blank line, any warning or error, recognised by the core's own level token
/// (`... 15:33:19.000000 ERROR [62004] ...`, which `parse_log_level` does not know) as well as by
/// `parse_log_level`, and (L-18) any line without the core prefix. Continuation lines of a
/// multi-line dump have no prefix, so their text is not a key: identical continuation lines of
/// two dumps are never folded together and no dump is split.
fn fold_key(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let prefix = split_core_prefix(trimmed);
    if let Some((level, _)) = prefix {
        let loud = ["WARN", "WARNING", "ERROR", "CRITICAL", "FATAL"];
        if loud.iter().any(|l| l.eq_ignore_ascii_case(level)) {
            return None;
        }
    }
    if matches!(parse_log_level(trimmed), "error" | "warn") {
        return None;
    }
    if let Some(label) = noisy_line_key(trimmed) {
        return Some(label.to_string());
    }
    match prefix {
        Some((_, text)) if !text.is_empty() => Some(text.to_string()),
        _ => None,
    }
}

/// One tracked key of the folder.
struct FoldSlot {
    key: String,
    /// Time (HH:MM:SS) of the first line of the run, or of its first repeat after a running summary.
    first_clock: String,
    /// Time of the latest repeat.
    last_clock: String,
    /// IN-05: receipt time of the latest repeat. A lone repeat is written as itself up to
    /// FOLD_QUIET later, and the line is stamped with this time, not with the flush time, so it
    /// sorts where it happened and stays inside a drop window (L-14).
    last_at: DateTime<Local>,
    /// L-18: the full text of the suppressed line while exactly one repeat is pending. A single
    /// repeat is written as itself, so the fold never makes a line longer than the line it replaces.
    last_line: String,
    /// Suppressed repeats since the run (or the last running summary) began.
    repeats: u64,
    last_seen: Instant,
    /// Orders slots by recency when two share one `Instant`.
    seq: u64,
}

impl FoldSlot {
    /// The count comes BEFORE the key: a key that ends in a secret header value
    /// («proxy-authorization: …») is redacted to the end of the line on the way to the file, and a
    /// count after it used to be redacted away with it (owner UAT 2026-10-28).
    fn summary(&self) -> FoldSummary {
        if self.repeats == 1 {
            return FoldSummary {
                text: self.last_line.clone(),
                at: Some(self.last_at),
            };
        }
        FoldSummary {
            text: format!(
                "[fold] repeated x{} from {} to {}: {}",
                self.repeats, self.first_clock, self.last_clock, self.key
            ),
            at: None,
        }
    }
}

/// One line a fold writes in place of the lines it suppressed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FoldSummary {
    text: String,
    /// IN-05: the time to stamp the line with. `Some` for a lone repeat written as itself (its own
    /// receipt time); `None` for a counted summary, which is stamped when it is written.
    at: Option<DateTime<Local>>,
}

impl std::ops::Deref for FoldSummary {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

/// Lets a summary be compared with the plain text of the line it stands for.
impl PartialEq<String> for FoldSummary {
    fn eq(&self, other: &String) -> bool {
        self.text == *other
    }
}

/// What the reader does with one fed line.
struct FoldStep {
    /// Log and show the line. `false` for a suppressed repeat.
    pass: bool,
    /// Summary lines to write BEFORE the line (and, for a suppressed repeat, instead of it).
    summaries: Vec<FoldSummary>,
}

/// Folds repeated core lines. Pure (no I/O, time is passed in) so the rules are unit-tested; the
/// reader owns the I/O.
struct LineFolder {
    slots: Vec<FoldSlot>,
    seq: u64,
}

impl LineFolder {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            seq: 0,
        }
    }

    /// Feeds one line. `at` is the receipt time and `clock` the same time as HH:MM:SS.
    fn feed(&mut self, line: &str, now: Instant, clock: &str, at: DateTime<Local>) -> FoldStep {
        let mut summaries = self.flush_quiet(now);
        // A core connection-state line is the event the summaries explain, so they come first.
        // Every key starts over after it: the first line of each is shown again.
        if core_state_of(line).is_some() {
            summaries.extend(self.flush_all());
            return FoldStep {
                pass: true,
                summaries,
            };
        }
        let Some(key) = fold_key(line) else {
            return FoldStep {
                pass: true,
                summaries,
            };
        };
        self.seq += 1;
        let seq = self.seq;
        if let Some(slot) = self.slots.iter_mut().find(|s| s.key == key) {
            slot.repeats += 1;
            // Only a lone repeat is ever written from `last_line`, so keep a copy for the first
            // one after a (running) summary and skip the allocation for the flood behind it.
            if slot.repeats == 1 {
                slot.last_line = line.trim().to_string();
            }
            if slot.first_clock.is_empty() {
                slot.first_clock = clock.to_string();
            }
            slot.last_clock = clock.to_string();
            slot.last_at = at;
            slot.last_seen = now;
            slot.seq = seq;
            // T-32 behaviour kept: a long run shows a running summary every NOISY_FLUSH_EVERY
            // repeats. The count restarts after it, so the summaries add up to the suppressed lines.
            if slot.repeats.is_multiple_of(NOISY_FLUSH_EVERY) {
                summaries.push(slot.summary());
                slot.repeats = 0;
                slot.first_clock.clear();
            }
            return FoldStep {
                pass: false,
                summaries,
            };
        }
        if self.slots.len() >= FOLD_SLOTS {
            if let Some(oldest) = self
                .slots
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.seq)
                .map(|(i, _)| i)
            {
                let evicted = self.slots.remove(oldest);
                if evicted.repeats > 0 {
                    summaries.push(evicted.summary());
                }
            }
        }
        self.slots.push(FoldSlot {
            key,
            first_clock: clock.to_string(),
            last_clock: clock.to_string(),
            last_at: at,
            last_line: String::new(),
            repeats: 0,
            last_seen: now,
            seq,
        });
        FoldStep {
            pass: true,
            summaries,
        }
    }

    /// Summaries of the keys whose last sighting is at least FOLD_QUIET old. Those keys are
    /// forgotten, so a summary is written once and the key's next line is shown again.
    fn flush_quiet(&mut self, now: Instant) -> Vec<FoldSummary> {
        let mut out = Vec::new();
        self.slots.retain(|slot| {
            if now.saturating_duration_since(slot.last_seen) < FOLD_QUIET {
                return true;
            }
            if slot.repeats > 0 {
                out.push(slot.summary());
            }
            false
        });
        out
    }

    /// Summaries of every key with repeats, then forgets all keys (the core exited, or a core
    /// connection-state line is about to be shown).
    fn flush_all(&mut self) -> Vec<FoldSummary> {
        self.slots
            .drain(..)
            .filter(|s| s.repeats > 0)
            .map(|s| s.summary())
            .collect()
    }
}

/// Which of the four teardown shapes a core line is (DIAG-01). Anything else is `None`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TeardownShape {
    /// `TUNNEL destroy_connection: ... Destroyed (download=.., upload=..)`: one closed connection.
    Destroyed,
    /// `TUNNEL destroy_connection: ... Remaining connections: client-side=.. server-side=..`.
    Remaining,
    /// `TUNNEL upstream_handler: ... Connection closed`: the twin of a `Destroyed` line.
    UpstreamClosed,
    /// `DIRECT_UPSTREAM close_connection: ... Closing`: one closed direct connection.
    DirectClosing,
}

/// DIAG-01: classifies a core line as one of the four teardown shapes. A line without the core
/// prefix, and a WARN or ERROR line, are never a teardown line: the first cannot be told from a
/// dump continuation (L-18) and the second must stay visible.
fn teardown_shape(line: &str) -> Option<(TeardownShape, &str)> {
    let (level, text) = split_core_prefix(line.trim())?;
    let loud = ["WARN", "WARNING", "ERROR", "CRITICAL", "FATAL"];
    if loud.iter().any(|l| l.eq_ignore_ascii_case(level)) {
        return None;
    }
    let shape = if text.starts_with("TUNNEL destroy_connection:") {
        if text.contains("Destroyed (") {
            TeardownShape::Destroyed
        } else if text.contains("Remaining connections:") {
            TeardownShape::Remaining
        } else {
            return None;
        }
    } else if text.starts_with("TUNNEL upstream_handler:") && text.ends_with("Connection closed") {
        TeardownShape::UpstreamClosed
    } else if text.starts_with("DIRECT_UPSTREAM close_connection:") && text.ends_with("Closing") {
        TeardownShape::DirectClosing
    } else {
        return None;
    };
    Some((shape, text))
}

/// The `server-side=<n>` number of a `Remaining connections` line.
fn server_side_of(text: &str) -> Option<u64> {
    let digits = text.split("server-side=").nth(1)?;
    let end = digits
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse().ok()
}

/// DIAG-01: folds the teardown flood of the core that is being stopped. When a core is stopped it
/// closes every connection with four log lines each (FINDINGS: 37,769 lines in about 1.1 s rotated
/// the old core's whole history out of `sidecar.log`). While armed, those lines are counted instead
/// of written and replaced by one `[teardown] ...` line at the next other line, at an idle tick or
/// at exit. Folding happens at capture time, so `sidecar.log` and the Logs panel show the same
/// text. Pure (no I/O, time is passed in) so the rules are unit-tested; the reader owns the I/O.
#[derive(Default)]
struct TeardownFold {
    /// Closed connections: `Destroyed` lines plus direct `Closing` lines. The two other shapes
    /// ride along with them and are not counted twice.
    count: u64,
    first_server_side: Option<u64>,
    last_server_side: Option<u64>,
    /// First and latest folded line; `started` is `Some` exactly while a summary is pending.
    started: Option<Instant>,
    last: Option<Instant>,
}

impl TeardownFold {
    fn new() -> Self {
        Self::default()
    }

    /// Feeds one line. `armed` is whether this reader's core is the one being stopped. A folded line
    /// answers `pass: false`; every other line first flushes the pending summary, then passes.
    fn feed(&mut self, line: &str, armed: bool, now: Instant) -> FoldStep {
        if armed {
            if let Some((shape, text)) = teardown_shape(line) {
                match shape {
                    TeardownShape::Destroyed | TeardownShape::DirectClosing => self.count += 1,
                    TeardownShape::Remaining => {
                        if let Some(n) = server_side_of(text) {
                            self.first_server_side.get_or_insert(n);
                            self.last_server_side = Some(n);
                        }
                    }
                    TeardownShape::UpstreamClosed => {}
                }
                self.started.get_or_insert(now);
                self.last = Some(now);
                return FoldStep {
                    pass: false,
                    summaries: Vec::new(),
                };
            }
        }
        FoldStep {
            pass: true,
            summaries: self.flush().into_iter().collect(),
        }
    }

    /// The pending summary, once; `None` when no teardown line was folded since the last flush.
    fn flush(&mut self) -> Option<FoldSummary> {
        let started = self.started.take()?;
        let last = self.last.take().unwrap_or(started);
        let secs = last.saturating_duration_since(started).as_secs_f64();
        let server = match (self.first_server_side.take(), self.last_server_side.take()) {
            (Some(a), Some(b)) => format!("server-side {a} to {b}"),
            _ => "server-side not seen".to_string(),
        };
        let count = std::mem::take(&mut self.count);
        Some(FoldSummary {
            text: format!(
                "[teardown] {count} connection closures folded ({server}) in {secs:.1} s"
            ),
            at: None,
        })
    }
}

/// DIAG-01: one core line through the teardown fold, then (when it passes) the repeat folder. The
/// teardown summary, if any, comes first so it stays in front of the line that ended the flood.
fn fold_core_line(
    teardown: &mut TeardownFold,
    folder: &mut LineFolder,
    line: &str,
    armed: bool,
    now: Instant,
    clock: &str,
    at: DateTime<Local>,
) -> FoldStep {
    let mut step = teardown.feed(line, armed, now);
    if !step.pass {
        return step;
    }
    let inner = folder.feed(line, now, clock, at);
    step.summaries.extend(inner.summaries);
    FoldStep {
        pass: inner.pass,
        summaries: step.summaries,
    }
}

/// Writes fold summaries to the same three places the T-32 summary used: the console, the sidecar
/// log file and the log panel (info level). A summary repeats its core line, so it goes through
/// the same sanitising builder.
fn emit_fold_summaries(app: &tauri::AppHandle, summaries: &[FoldSummary]) {
    for summary in summaries {
        emit_core_line_at(app, "[sidecar]", &summary.text, "info", summary.at);
    }
}

/// SR-01: what one core line (or fold summary) shows on the console and in the Logs panel.
struct CoreLineOutputs {
    console: String,
    panel: serde_json::Value,
}

/// SR-01: the one builder of the console line and the `vpn-log` payload of a core text. The text is
/// passed through `logging::sanitize` here, so a verbose core (D-19) that prints
/// `proxy-authorization: Basic …` or a Bearer token puts `***` in the Logs panel and in «Копировать
/// логи», as `sidecar.log` already did. The level is read from the raw line by the caller (fixed
/// words only); marker parsing and the fold key keep using the raw line.
fn core_line_outputs(prefix: &str, raw: &str, level: &str) -> CoreLineOutputs {
    let safe = crate::logging::sanitize(raw);
    CoreLineOutputs {
        console: format!("{prefix} {safe}"),
        panel: serde_json::json!({ "message": safe, "level": level }),
    }
}

/// SR-01: write one core text to its three outputs. `sidecar.log` gets the raw text because its
/// writer sanitises every line itself (SEC-LOG-01); the console and the panel get the sanitised
/// text from `core_line_outputs`.
fn emit_core_line(app: &tauri::AppHandle, prefix: &str, raw: &str, level: &str) {
    emit_core_line_at(app, prefix, raw, level, None);
}

/// `emit_core_line` with an explicit stamp for `sidecar.log` (IN-05). `None` stamps the line now.
fn emit_core_line_at(
    app: &tauri::AppHandle,
    prefix: &str,
    raw: &str,
    level: &str,
    at: Option<DateTime<Local>>,
) {
    let out = core_line_outputs(prefix, raw, level);
    eprintln!("{}", out.console);
    match at {
        Some(at) => crate::logging::log_sidecar_at(raw, at),
        None => crate::logging::log_sidecar(raw),
    }
    app.emit("vpn-log", out.panel).ok();
}

/// A core line's receipt time as HH:MM:SS, for the first and last time of a fold summary.
fn fold_clock(at: DateTime<Local>) -> String {
    at.format("%H:%M:%S").to_string()
}

#[cfg(test)]
mod core_line_privacy_tests {
    use super::*;

    /// A receipt time on a fixed day from an HH:MM:SS clock, so a test can feed the folder one.
    fn stamp(clock: &str) -> DateTime<Local> {
        use chrono::TimeZone;
        let t = chrono::NaiveTime::parse_from_str(clock, "%H:%M:%S").unwrap();
        Local
            .from_local_datetime(
                &chrono::NaiveDate::from_ymd_opt(2026, 11, 3)
                    .unwrap()
                    .and_time(t),
            )
            .unwrap()
    }

    const BASIC: &str = "dXNlcjpzM2NyM3QtcGFzcw==";
    const BEARER: &str = "eyJhbGciOiJIUzI1NiJ9.c2VjcmV0.dG9rZW4";

    fn credential_lines() -> Vec<String> {
        vec![
            format!("[2026-10-28 10:00:00.001] [debug] proxy-authorization: Basic {BASIC}"),
            format!("Proxy-Authorization: Basic {BASIC}"),
            format!("[trace] authorization: Bearer {BEARER}"),
        ]
    }

    fn assert_clean(text: &str) {
        assert!(!text.contains(BASIC), "the Basic credential leaked: {text}");
        assert!(!text.contains(BEARER), "the Bearer token leaked: {text}");
    }

    /// SR-01 spy: a credential line of the verbose core reaches neither the console nor the
    /// `vpn-log` payload of the Logs panel, as a passed line or inside its fold summary.
    #[test]
    fn a_credential_in_a_core_line_reaches_neither_the_console_nor_the_panel() {
        for raw in credential_lines() {
            for prefix in ["[sidecar stdout]", "[sidecar stderr]"] {
                let out = core_line_outputs(prefix, &raw, parse_log_level(&raw));
                assert_clean(&out.console);
                assert_clean(&out.panel.to_string());
                assert!(out.console.starts_with(prefix));
            }
            let mut folder = LineFolder::new();
            let t0 = Instant::now();
            // L-18: only a line with the core prefix has a fold key; the same text without it is
            // written as it is, through the same sanitising emit.
            assert!(folder.feed(&raw, t0, "00:00:01", stamp("00:00:01")).pass);
            assert!(
                folder.feed(&raw, t0, "00:00:01", stamp("00:00:01")).pass,
                "no prefix, no fold"
            );
            let prefixed = format!("30.09.2026 15:33:19.100000 INFO  [62004] {raw}");
            assert!(
                folder
                    .feed(&prefixed, t0, "00:00:01", stamp("00:00:01"))
                    .pass
            );
            // Two repeats make a counted summary; a lone repeat would come back as the line itself.
            for i in 1..=2 {
                let at = t0 + std::time::Duration::from_millis(10 * i);
                assert!(
                    !folder
                        .feed(&prefixed, at, "00:00:02", stamp("00:00:02"))
                        .pass,
                    "the repeat is folded"
                );
            }
            let summaries = folder.flush_all();
            assert!(!summaries.is_empty(), "the repeats come back as a summary");
            for summary in summaries {
                let out = core_line_outputs("[sidecar]", &summary, "info");
                assert_clean(&out.console);
                assert_clean(&out.panel.to_string());
            }
        }
    }

    #[test]
    fn a_plain_core_line_reaches_the_panel_unchanged_with_its_level() {
        let raw = "[info] Successfully connected to endpoint";
        let out = core_line_outputs("[sidecar stdout]", raw, parse_log_level(raw));
        assert_eq!(out.panel["message"], raw);
        assert_eq!(out.panel["level"], "info");
        assert_eq!(out.console, format!("[sidecar stdout] {raw}"));
    }

    /// Every core line and fold summary goes through the one builder; no emit hands the raw text
    /// to the console or the panel (whitespace removed, CRLF normalised).
    #[test]
    fn every_core_text_emit_goes_through_the_builder() {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        let production = &source[..source
            .find("#[cfg(test)]\nmod core_line_privacy_tests")
            .expect("the test module")];
        let compact: String = production.split_whitespace().collect();
        for raw in [
            "\"message\":trimmed",
            "\"message\":summary",
            "eprintln!(\"[sidecarstdout]{trimmed}\")",
            "eprintln!(\"[sidecarstderr]{trimmed}\")",
            "eprintln!(\"[sidecar]{summary}\")",
        ] {
            assert!(
                !compact.contains(raw),
                "raw core text reaches an output: {raw}"
            );
        }
        assert_eq!(
            compact
                .matches("emit_core_line(&app_handle,\"[sidecarstdout]\",trimmed")
                .count(),
            1
        );
        assert_eq!(
            compact
                .matches("emit_core_line(&app_handle,\"[sidecarstderr]\",trimmed")
                .count(),
            1
        );
        assert_eq!(
            compact
                .matches("emit_core_line_at(app,\"[sidecar]\",&summary.text")
                .count(),
            1
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A receipt time on a fixed day from an HH:MM:SS clock, so a test can feed the folder one.
    fn stamp(clock: &str) -> DateTime<Local> {
        use chrono::TimeZone;
        let t = chrono::NaiveTime::parse_from_str(clock, "%H:%M:%S").unwrap();
        Local
            .from_local_datetime(
                &chrono::NaiveDate::from_ymd_opt(2026, 11, 3)
                    .unwrap()
                    .and_time(t),
            )
            .unwrap()
    }

    // ── G-03.1-7: Connected needs the endpoint AND the TUN listener ──
    // Synthetic lines shaped like the core's INFO output (prefix: `[time] date time INFO [tid]`).

    const L_ENDPOINT: &str =
        "[2026-09-30 15:33:19] 30.09.2026 15:33:19.100000 INFO  [62004] TRUSTTUNNEL_CLIENT_APP operator (): Successfully connected to endpoint";
    const L_LISTEN_DONE: &str =
        "[2026-09-30 15:33:19] 30.09.2026 15:33:19.152511 INFO  [62004] VPNCORE vpn_listen: [0] Done";
    const L_LISTEN_OPEN: &str =
        "[2026-09-30 15:33:19] 30.09.2026 15:33:19.050000 INFO  [62004] VPNCORE vpn_listen: [0] ...";

    // ── 40.1 D-10 / EC-41: the core's counter lines are plain info lines ──
    // The core logs one `[DNSSTAT]` and one `[DIRSTAT]` line of `key=number` pairs. They carry the core's
    // real prefix and must pass every parser of this module without a side effect. The samples hold only
    // keys and digits.
    const L_DNSSTAT: &str = "[2026-12-08 12:00:00] 08.12.2026 12:00:00.100000 INFO  [62004] TUNNEL print_stats: [0] [DNSSTAT] vpn_q=12 vpn_a=11 vpn_bad=1 vpn_unsent=2 vpn_lost=3 sys4_q=21 sys4_a=20 sys4_bad=1 sys4_unsent=0 sys4_lost=4 sys6_q=5 sys6_a=4 sys6_bad=1 sys6_unsent=0 sys6_lost=0 pub_q=7 pub_a=6 pub_bad=1 pub_unsent=0 pub_lost=2 pub_cf_q=0 pub_cf_a=0 pub_cf_bad=0 pub_cf_unsent=0 pub_cf_lost=0 res_q=9 res_a=8 res_bad=1 res_unsent=0 res_lost=1 dir_q=30 dir_sys4=18 dir_sys6=2 dir_pub=6 dir_vpn=3 dir_bad=1 alt_q=4 sys4n=1 sys6n=0 sysfb=0 sysrst=0 ks=1 end=0";
    const L_DIRSTAT: &str = "[2026-12-08 12:00:00] 08.12.2026 12:00:00.100000 INFO  [62004] TUNNEL print_stats: [0] [DIRSTAT] dc_ok=3 dc_bad=2 mg_ok=4 mg_bad=1 mg_bad_slow=1 dc_noreply=2 t100=1 t300=2 t1000=3 t3000=1 tmax=1 v6_rej=6 tag_direct=5 noname=7 quic_known=8 quic_rej_unknown=9 quic_rej_old=1 quic_rej_direct=2 loop_rej=3 v6_off=1 v6_dir=1 mg_rej_v6=2 probe_q=5 probe_loop=4 v6_dir_rej=7 v6_back=1 v6_set=1 end=1";

    // The one-off line the client logs per connect (another logger than the periodic pair).
    const L_SYSDNS: &str = "[2026-12-08 12:00:00] 08.12.2026 12:00:00.050000 INFO  [62004] TRUSTTUNNEL_CLIENT make_tun_listener: [DNSSTAT] sysdns=1";

    #[test]
    fn counter_lines_are_plain_info_lines() {
        for line in [L_DNSSTAT, L_DIRSTAT, L_SYSDNS] {
            assert_eq!(parse_log_level(line), "info", "{line}");
            assert!(fatal_marker_error(line).is_none(), "{line}");
            assert!(core_exit_error_reason(line).is_none(), "{line}");
            assert!(noisy_line_key(line).is_none(), "{line}");
            assert!(!line.contains(KILL_SWITCH_BLOCK_MARKER), "{line}");
            // No Connected, no DNS readiness, no state change, no adapter failure.
            assert!(!line.contains(ENDPOINT_CONNECTED_MARKER), "{line}");
            assert!(!line.contains("DNS proxy listening"), "{line}");
            assert!(!line.contains("System DNS proxy listening"), "{line}");
            assert!(!is_tun_listener_ready_line(line), "{line}");
            assert!(!is_connect_start_line(line), "{line}");
            assert!(!is_endpoint_chosen_line(line), "{line}");
            assert!(!is_disconnected_line(line), "{line}");
            assert!(!is_core_state_line(line), "{line}");
            assert!(!adapter_creation_failed(line), "{line}");

            // The panel and console show the line unchanged: the sanitiser and the report mask leave it alone.
            let out = core_line_outputs("[sidecar stdout]", line, parse_log_level(line));
            assert_eq!(out.panel["message"], line);
            assert_eq!(out.panel["level"], "info");
            assert_eq!(crate::logging::sanitize(line), line);
            assert_eq!(crate::logging::mask_ip_addresses_for_report(line), line);
        }

        // Two lines that differ only in a digit are different messages: the folder must not merge them.
        let next = L_DIRSTAT.replace("dc_ok=3", "dc_ok=4");
        assert_ne!(L_DIRSTAT, next);
        let first = fold_key(L_DIRSTAT).expect("a counter line is foldable text");
        let second = fold_key(&next).expect("a counter line is foldable text");
        assert_ne!(first, second);
        // The same line at another time is the same message, so a true repeat still folds.
        let later = L_DIRSTAT.replace("12:00:00.100000", "12:01:00.100000");
        assert_eq!(fold_key(&later), Some(first));
    }

    #[test]
    fn tun_listener_ready_line_matches_only_the_two_listener_ready_lines() {
        assert!(is_tun_listener_ready_line(L_LISTEN_DONE));
        // trailing whitespace / CR from the pipe must not matter
        assert!(is_tun_listener_ready_line(&format!("{L_LISTEN_DONE}\r")));
        assert!(!is_tun_listener_ready_line(L_LISTEN_OPEN));
        for other in [
            "30.09.2026 15:33:19.000000 INFO  [62004] VPNCORE vpn_open: [0] Done",
            "30.09.2026 15:33:19.000000 INFO  [62004] VPNCORE vpn_connect: [0] Done",
            "30.09.2026 15:33:19.000000 INFO  [62004] VPNCORE vpn_stop: [0] Done",
            "30.09.2026 15:33:19.000000 INFO  [62004] VPNCORE vpn_close: [0] Done",
            "",
        ] {
            assert!(
                !is_tun_listener_ready_line(other),
                "must not match: {other:?}"
            );
        }
    }

    const L_CONNECT_START: &str =
        "[2026-09-30 15:33:18] 30.09.2026 15:33:18.900000 INFO  [62004] VPNCORE vpn_connect: [0] ...";

    #[test]
    fn connect_start_line_matches_only_the_vpn_connect_opener() {
        assert!(is_connect_start_line(L_CONNECT_START));
        // trailing whitespace / CR from the pipe must not matter
        assert!(is_connect_start_line(&format!("{L_CONNECT_START}\r")));
        for other in [
            "30.09.2026 15:33:19.000000 INFO  [62004] VPNCORE vpn_connect: [0] Done",
            L_LISTEN_OPEN,
            L_LISTEN_DONE,
            L_ENDPOINT,
            "",
        ] {
            assert!(!is_connect_start_line(other), "must not match: {other:?}");
        }
    }

    fn temp_copy(name: &str) -> (std::path::PathBuf, crate::session_override::OverrideCopy) {
        let path = std::env::temp_dir().join(format!(
            "tt_copy_{name}_{}.toml",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(
            &path,
            b"[endpoint]
",
        )
        .unwrap();
        (
            path.clone(),
            crate::session_override::OverrideCopy::for_test(path),
        )
    }

    #[test]
    fn the_first_start_line_takes_and_deletes_the_runtime_copy() {
        // D-03 / R-03: the core parsed the profile once before it logged this line.
        let (path, copy) = temp_copy("start");
        let mut slot = Some(copy);
        assert!(take_copy_on_start(L_CONNECT_START, &mut slot));
        assert!(slot.is_none(), "the guard is taken");
        assert!(!path.exists(), "and dropping it deleted the file");
        // A second start line finds nothing to take and says so.
        assert!(!take_copy_on_start(L_CONNECT_START, &mut slot));
    }

    #[test]
    fn no_other_line_touches_the_runtime_copy() {
        let (path, copy) = temp_copy("other");
        let mut slot = Some(copy);
        for other in [
            "30.09.2026 15:33:19.000000 INFO  [62004] VPNCORE vpn_connect: [0] Done",
            L_LISTEN_OPEN,
            L_LISTEN_DONE,
            L_ENDPOINT,
            "",
        ] {
            assert!(!take_copy_on_start(other, &mut slot), "{other:?}");
        }
        assert!(slot.is_some() && path.exists());
        drop(slot);
        assert!(
            !path.exists(),
            "Drop stays the fallback when no start line arrives"
        );
    }

    #[test]
    fn the_reader_releases_the_copy_through_the_helper_without_naming_a_path() {
        let src = production_source();
        let spawn = span_between(
            &src,
            "pub async fn spawn_trusttunnel(",
            "
}
",
        );
        assert!(
            spawn.matches("release_runtime_copy(").count() >= 2,
            "both the stdout and the stderr arm release the copy"
        );
        let helper = span_between(
            &src,
            "fn release_runtime_copy(",
            "
}
",
        );
        assert!(helper.contains("take_copy_on_start("));
        assert!(
            helper.contains("child.pid() == my_pid"),
            "only the child's own slot is touched, never a newer core's"
        );
        assert!(
            !helper.contains("log_app") && !helper.contains("eprintln"),
            "D-29"
        );
    }

    const L_ENDPOINT_CHOSEN: &str =
        "[2026-09-30 15:33:19] 30.09.2026 15:33:19.020000 INFO  [62004] VPNCORE pinger_handler: [0] Using endpoint: name=vpn.example.com, address=192.0.2.10:443, relay=none, ping=95ms";

    #[test]
    fn endpoint_chosen_line_matches_only_the_pingers_endpoint_choice() {
        // CORE-H3-02: this line arms the handshake-stall watch.
        assert!(is_endpoint_chosen_line(L_ENDPOINT_CHOSEN));
        assert!(is_endpoint_chosen_line(&format!("{L_ENDPOINT_CHOSEN}\r")));
        for other in [
            "30.09.2026 15:33:19.000000 INFO  [62004] VPNCORE pinger_handler: [0] All locations failed",
            "30.09.2026 15:33:19.000000 INFO  [62004] SOMETHING Using endpoint: name=x VPNCORE pinger_handler:",
            L_CONNECT_START,
            L_LISTEN_DONE,
            L_ENDPOINT,
            "",
        ] {
            assert!(!is_endpoint_chosen_line(other), "must not match: {other:?}");
        }
        // The other contact lines keep their own meaning.
        assert!(!is_connect_start_line(L_ENDPOINT_CHOSEN));
        assert!(!L_ENDPOINT_CHOSEN.contains(ENDPOINT_CONNECTED_MARKER));
    }

    #[test]
    fn the_ping_is_read_from_the_end_of_the_endpoint_line() {
        assert_eq!(endpoint_ping_ms(L_ENDPOINT_CHOSEN), Some(95));
        assert_eq!(
            endpoint_ping_ms(&format!("{L_ENDPOINT_CHOSEN}\r\n")),
            Some(95)
        );
        // The name comes from the profile: it may hold anything.
        let odd = L_ENDPOINT_CHOSEN.replace("vpn.example.com", "a, ping=7ms");
        assert_eq!(endpoint_ping_ms(&odd), Some(95));
        let near = L_ENDPOINT_CHOSEN.replace("ping=95ms", "ping=0ms");
        assert_eq!(endpoint_ping_ms(&near), Some(1));
        for tail in ["", "ping=", "ping=95", "ping=ms", "ping=-1ms", "ping=9.5ms"] {
            let line = L_ENDPOINT_CHOSEN.replace("ping=95ms", tail);
            assert_eq!(endpoint_ping_ms(&line), None, "{tail}");
        }
    }

    #[test]
    fn connect_start_line_then_silence_expires_and_an_answer_never_does() {
        use crate::lifecycle::{first_answer_verdict, FirstAnswer, FAILOVER_FIRST_ANSWER_LIMIT};
        use std::time::Duration;

        // Start line at t=0, then nothing, polled at t=5 s: the candidate is dead.
        let started = is_connect_start_line(L_CONNECT_START).then_some(Duration::from_secs(0));
        assert!(started.is_some());
        assert_eq!(
            first_answer_verdict(
                started.map(|_| Duration::from_secs(5)),
                false,
                FAILOVER_FIRST_ANSWER_LIMIT
            ),
            FirstAnswer::Expired
        );

        // Start line, the endpoint answers at t=1 s, polled at t=30 s: still waiting for readiness.
        let answered = L_ENDPOINT.contains(ENDPOINT_CONNECTED_MARKER);
        assert!(answered);
        assert_eq!(
            first_answer_verdict(
                Some(Duration::from_secs(30)),
                answered,
                FAILOVER_FIRST_ANSWER_LIMIT
            ),
            FirstAnswer::Wait
        );
    }

    /// The core's OTHER listener-ready line: `start_listening` logs it only when `listen` returned
    /// without an error (`core/src/vpn_fsm.cpp`), right before `vpn_listen` logs its own «Done».
    const L_PREPARED: &str =
        "[2026-09-30 15:33:19] 30.09.2026 15:33:19.060000 INFO  [62004] VPNCORE start_listening: [0] Client has been successfully prepared to run";

    #[test]
    fn the_prepared_to_run_line_is_the_other_tun_listener_ready_marker() {
        // WR-03: the Connected gate must not hang on ONE exact wording. Either of the core's two
        // lines that follow a successful `listen` proves the adapter exists.
        assert!(is_tun_listener_ready_line(L_PREPARED));
        assert!(is_tun_listener_ready_line(&format!("{L_PREPARED}\r")));
        for other in [
            // the opener of the same function and the failure it logs instead
            "30.09.2026 15:33:19.000000 INFO  [62004] VPNCORE start_listening: [0] ...",
            "30.09.2026 15:33:19.000000 ERROR [62004] VPNCORE start_listening: [0] Client run failed: Failed to create listener (1)",
            // the words without the core's function tag are somebody else's line
            "some other component: Client has been successfully prepared to run",
            "VPNCORE vpn_fsm: [0] Client has been successfully prepared to run",
        ] {
            assert!(!is_tun_listener_ready_line(other), "must not match: {other:?}");
        }
    }

    #[test]
    fn a_reworded_listener_line_does_not_hold_connected_while_the_other_one_arrives() {
        // WR-03: a core update may reword or re-level one of the two lines. Whichever survives
        // opens the gate; both together still open it exactly once.
        let mut only_prepared = ConnectReadiness::default();
        assert!(!only_prepared.observe(L_ENDPOINT));
        assert!(only_prepared.observe(L_PREPARED));
        assert!(
            !only_prepared.observe(L_LISTEN_DONE),
            "the second listener line must not reopen it"
        );

        let mut prepared_first = ConnectReadiness::default();
        assert!(!prepared_first.observe(L_PREPARED));
        assert!(prepared_first.observe(L_ENDPOINT));

        let mut only_done = ConnectReadiness::default();
        assert!(!only_done.observe(L_ENDPOINT));
        assert!(only_done.observe(L_LISTEN_DONE));

        // The recorded failure transcript contains neither listener line, so it still never opens.
        let mut failed = ConnectReadiness::default();
        for line in [
            L_LISTEN_OPEN,
            L_ENDPOINT,
            "30.09.2026 15:33:19.000000 INFO  [62004] VPNCORE start_listening: [0] ...",
            "make_tun_listener: Failed to initialize tunnel: Unable to create wintun adapter",
            "30.09.2026 15:33:19.000000 ERROR [62004] VPNCORE start_listening: [0] Client run failed: Failed to create listener (1)",
        ] {
            assert!(!failed.observe(line), "gate must stay closed on: {line}");
        }
    }

    #[test]
    fn readiness_endpoint_first_then_listener_opens_once() {
        let mut r = ConnectReadiness::default();
        assert!(
            !r.observe(L_ENDPOINT),
            "endpoint alone must not open the gate"
        );
        assert!(
            r.observe(L_LISTEN_DONE),
            "the listener line completes the pair"
        );
        // every later line, including repeats of both markers, stays closed
        assert!(!r.observe(L_ENDPOINT));
        assert!(!r.observe(L_LISTEN_DONE));
        assert!(!r.observe("some unrelated line"));
    }

    #[test]
    fn readiness_listener_first_then_endpoint_opens_once() {
        let mut r = ConnectReadiness::default();
        assert!(!r.observe(L_LISTEN_OPEN));
        assert!(
            !r.observe(L_LISTEN_DONE),
            "listener alone must not open the gate"
        );
        assert!(
            r.observe(L_ENDPOINT),
            "the endpoint line completes the pair"
        );
        assert!(!r.observe(L_ENDPOINT));
        assert!(!r.observe(L_LISTEN_DONE));
    }

    /// The recorded adapter-failure transcript: the endpoint is reached, the listener never is.
    #[test]
    fn readiness_endpoint_without_listener_never_opens() {
        let mut r = ConnectReadiness::default();
        for line in [
            L_LISTEN_OPEN,
            L_ENDPOINT,
            "OS_TUNNEL_WIN create_wintun_adapter: WintunCreateAdapter: The system cannot find the file specified",
            "make_tun_listener: Failed to initialize tunnel: Unable to create wintun adapter",
            "30.09.2026 15:33:34.000000 INFO  [62004] VPNCORE vpn_stop: [0] Done",
            "30.09.2026 15:33:34.000000 INFO  [62004] VPNCORE vpn_close: [0] Done",
            "run_client: Error at ag::TrustTunnelClient::vpn_runner:295: Failed to create listener",
            L_ENDPOINT,
        ] {
            assert!(!r.observe(line), "gate must stay closed on: {line}");
        }
    }

    #[test]
    fn readiness_default_is_closed_so_a_respawn_starts_fresh() {
        let mut first = ConnectReadiness::default();
        assert!(!first.observe(L_ENDPOINT));
        assert!(first.observe(L_LISTEN_DONE));
        // a new core process gets a new value: it needs its own pair of lines
        let mut second = ConnectReadiness::default();
        assert!(!second.observe(L_ENDPOINT));
        assert!(second.observe(L_LISTEN_DONE));
    }

    #[test]
    fn readiness_full_transcripts_open_exactly_once_on_the_completing_line() {
        // In the recorded success order the core logs «prepared to run» (a listener-ready line
        // too, WR-03) BEFORE the endpoint line, so the endpoint line completes the pair.
        let success_endpoint_first = [
            L_LISTEN_OPEN,
            "30.09.2026 15:33:19.060000 INFO  [62004] VPNCORE start_listening: [0] Client has been successfully prepared to run",
            L_ENDPOINT,
            L_LISTEN_DONE,
            "30.09.2026 15:33:19.200000 INFO  [62004] VPNCORE raise_state: [0] VPN_SS_CONNECTED",
        ];
        let success_listener_first = [
            L_LISTEN_OPEN,
            L_LISTEN_DONE,
            L_ENDPOINT,
            "30.09.2026 15:33:19.200000 INFO  [62004] VPNCORE raise_state: [0] VPN_SS_CONNECTED",
        ];
        for (transcript, completing) in [
            (&success_endpoint_first[..], 2usize),
            (&success_listener_first[..], 2usize),
        ] {
            let mut r = ConnectReadiness::default();
            let opened: Vec<usize> = transcript
                .iter()
                .enumerate()
                .filter_map(|(i, l)| r.observe(l).then_some(i))
                .collect();
            assert_eq!(opened, vec![completing]);
        }
    }

    // ── G-03.1-7: the adapter-creation failure is classified from the core's own tags ──

    #[test]
    fn adapter_creation_failure_is_recognised_whatever_language_windows_speaks() {
        for line in [
            "OS_TUNNEL_WIN create_wintun_adapter: WintunCreateAdapter: The system cannot find the file specified",
            // The strerror half is localized by Windows; the classifier must not depend on it.
            "OS_TUNNEL_WIN create_wintun_adapter: WintunCreateAdapter: Не удается найти указанный файл.",
            "TRUSTTUNNEL_CLIENT make_tun_listener: Failed to initialize tunnel: Unable to create wintun adapter",
        ] {
            assert!(adapter_creation_failed(line), "must match: {line}");
        }
    }

    #[test]
    fn adapter_creation_failure_ignores_lines_that_are_not_that_failure() {
        for line in [
            // The normal path logs this at debug level before creating the adapter.
            "OS_TUNNEL_WIN open_wintun_adapter: WintunOpenAdapter: The system cannot find the file specified",
            // A missing DLL is a different failure and is not retried.
            "OS_TUNNEL_WIN init: Unable to init wintun library",
            "run_client: Error at ag::TrustTunnelClient::vpn_runner:295: Failed to create listener",
            "some unrelated info line",
            "",
        ] {
            assert!(!adapter_creation_failed(line), "must not match: {line}");
        }
    }

    #[test]
    fn adapter_retry_log_lines_carry_numbers_only() {
        // D-29 / T-3.1-44: fixed phrases, no core text, no path, no secret.
        let line = adapter_retry_log_line(1, 2);
        assert!(
            line.contains('1') && line.contains('2'),
            "attempt and maximum are named: {line}"
        );
        for forbidden in ["WintunCreateAdapter", "cannot find", "\\", "/"] {
            assert!(
                !line.contains(forbidden),
                "log line must not contain {forbidden:?}: {line}"
            );
        }
    }

    // ── G-03.1-7 wiring guards (review WR-02) ──
    //
    // The reader task needs a live AppHandle, so its wiring cannot be called from a unit test. These
    // guards read the PRODUCTION source instead, the same technique `commands::vpn`'s D-02 scans
    // use: each needle is one the wiring cannot lose without the retry silently never running.
    // The scanned text is everything before the test module with whole-line `//` comments dropped,
    // so neither this module's own literals nor the prose explaining the wiring can satisfy a guard.

    fn production_source() -> String {
        let src = include_str!("./sidecar.rs");
        let production = src.split("\n#[cfg(test)]").next().unwrap_or(src);
        production
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The text between the ONLY occurrence of `start` and the next `end` after it. A missing or
    /// duplicated `start` is a failure of the guard, never a pass.
    fn span_between(source: &str, start: &str, end: &str) -> String {
        let hits = source.matches(start).count();
        assert_eq!(
            hits, 1,
            "cannot measure: {hits} matches for `{start}`, expected exactly 1 — renamed, removed \
             or duplicated. This is a FAILURE, not a pass.",
        );
        let after = source.split(start).nth(1).unwrap_or("");
        let stop = after.find(end).unwrap_or_else(|| {
            panic!("cannot measure: no `{end}` after `{start}` — the code was restructured")
        });
        after[..stop].to_string()
    }

    // G-03.1-10: the stop request itself is proven on a real windowless console process in
    // `console_ctrl::tests`. These guards pin the wiring those tests cannot reach: every place that
    // stops the core asks it through Ctrl+C first, and every spawn lets the core receive it.

    #[test]
    fn g10_disconnect_stops_the_core_through_ctrl_c_before_any_hard_kill() {
        let src = production_source();
        let body = span_between(&src, "pub async fn kill_sidecar(", "\n}\n");
        let graceful = body
            .find("request_graceful_stop(pid)")
            .expect("kill_sidecar lost the graceful stop");
        let hard = body
            .find(".end_now()")
            .expect("kill_sidecar lost the hard-kill fallback");
        assert!(
            graceful < hard,
            "the graceful stop must come before the hard kill"
        );
        assert!(
            !body.contains("[\"/PID\""),
            "the old stop request (`taskkill /PID` without /F) never reaches the windowless core",
        );
        let request = span_between(&src, "fn request_graceful_stop(", "\n}\n");
        assert!(request.contains("console_ctrl::send_ctrl_c(pid)"));
    }

    #[test]
    fn g10_app_exit_stops_the_core_through_ctrl_c_before_any_hard_kill() {
        let src = production_source();
        let body = span_between(&src, "pub fn stop_sidecar_on_exit(", "\n}\n");
        let graceful = body
            .find("request_graceful_stop(pid)")
            .expect("exit lost the graceful stop");
        let hard = body
            .find(".end_now()")
            .expect("exit lost the hard-kill fallback");
        assert!(graceful < hard);
        assert!(
            !body.contains("*d = true"),
            "the exit stop must not latch the shared intent flag (WR-05)"
        );

        let vpn = include_str!("./commands/vpn.rs");
        let exit_body = vpn
            .split("pub fn kill_sidecar_from_state(")
            .nth(1)
            .and_then(|rest| rest.split("\n}").next())
            .expect("kill_sidecar_from_state moved");
        assert!(exit_body.contains("sidecar::stop_sidecar_on_exit(child)"));
        assert!(
            !exit_body.contains(".end_now()"),
            "the exit path must not hard-kill first"
        );
    }

    #[test]
    #[cfg(windows)]
    fn the_hard_kill_ends_a_process_and_takes_one_that_has_ended() {
        let mut process = std::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("a process to end");
        let pid = process.id();
        assert!(process_is_alive(pid));
        assert!(terminate(pid));
        assert_eq!(process.wait().expect("its end").code(), Some(1));
        // The handle in `process` is still open, as the one of the core is.
        assert!(
            terminate(pid),
            "a process that has ended needs nothing more"
        );
        assert!(!process_is_alive(pid));
    }

    /// The `kill` of the shell plugin waits for the end of the process without a limit (2.6).
    #[test]
    fn no_core_is_ended_through_the_call_that_waits_without_a_limit() {
        for (name, src) in [
            ("sidecar.rs", production_source()),
            ("vpn.rs", include_str!("./commands/vpn.rs").to_string()),
            ("tray.rs", include_str!("./tray.rs").to_string()),
            (
                "connectivity.rs",
                include_str!("./connectivity.rs").to_string(),
            ),
        ] {
            let code = src.split("mod tests").next().unwrap_or_default();
            assert!(!code.contains("child.kill()"), "{name}");
        }
    }

    #[test]
    fn g10_main_hands_over_to_the_ctrl_c_helper_before_anything_else() {
        // The release helper is trusttunnel.exe itself: main() must hand over before the data
        // root, WebView2 or Tauri start (a normal launch gets None — console_ctrl's own test).
        let main = include_str!("./main.rs");
        let helper = main
            .find("trusttunnel_lib::ctrl_c_helper_exit_code()")
            .expect("main lost the helper dispatch");
        let early = main
            .find("trusttunnel_lib::init_data_root_early()")
            .expect("init moved");
        let run = main.find("trusttunnel_lib::run()").expect("run moved");
        assert!(helper < early && helper < run);
        let request = span_between(&production_source(), "fn request_graceful_stop(", "\n}\n");
        assert!(request.contains("console_ctrl::send_ctrl_c(pid)"));
    }

    #[test]
    fn g10_no_core_starts_while_an_earlier_one_is_still_stopping() {
        // Deep review #1: the core reuses its adapter by name, so a core started during another
        // core's graceful cleanup would lose the adapter that cleanup removes.
        let src = production_source();
        let spawn = span_between(&src, "pub async fn spawn_trusttunnel(", "\n}\n");
        let wait = spawn
            .find("wait_for_core_stops_in_flight().await")
            .expect("spawn lost the wait for stops in progress");
        let create = spawn
            .find(".sidecar(\"trusttunnel_client\")")
            .expect("spawn call moved");
        assert!(wait < create);
        for stop in ["pub async fn kill_sidecar(", "pub fn stop_sidecar_on_exit("] {
            let body = span_between(&src, stop, "\n}\n");
            let begin = body
                .find("CoreStopInFlight::begin()")
                .expect("a stop is not counted");
            let graceful = body
                .find("request_graceful_stop(pid)")
                .expect("graceful stop moved");
            // Windows drops a hotspot whose tunnel goes under it, and its devices with it.
            let hotspot = body
                .find("hotspot_goes_first(pid, ")
                .expect("a stop forgets the hotspot on its tunnel");
            assert!(
                begin < hotspot && hotspot < graceful,
                "{stop} must count itself, then let the hotspot go, before it asks the core to stop"
            );
            assert!(
                body.contains("let _hotspot ="),
                "{stop} must keep the answer until the core is gone"
            );
            assert_eq!(body.matches("hotspot_goes_first(").count(), 1);
        }
        // Closing Windows leaves no time for it.
        let exit = span_between(&src, "pub fn stop_sidecar_on_exit(", "\n}\n");
        assert!(exit.contains("if windows_is_closing() {\n        std::time::Duration::ZERO"));
        let load = || CORE_STOPS_IN_FLIGHT.load(std::sync::atomic::Ordering::SeqCst);
        let before = load();
        {
            let _stop = CoreStopInFlight::begin();
            assert_eq!(load(), before + 1);
        }
        assert_eq!(
            load(),
            before,
            "every return path of a stop must release the count"
        );
    }

    // ── 37.1 D-19 / E-03: one seam decides the core's level ──

    #[test]
    fn core_level_verbose_always_means_debug() {
        assert_eq!(core_level("info", true), "debug");
        assert_eq!(
            core_level("trace", true),
            "debug",
            "debug, not trace: trace dumps per packet (A11)"
        );
        assert_eq!(core_level("error", true), "debug");
        assert_eq!(core_level("", true), "debug");
    }

    #[test]
    fn core_level_keeps_todays_mapping_when_verbose_is_off() {
        // `error` and `warn` are raised: «Successfully connected to endpoint» is an INFO line and
        // the connect detection needs it.
        assert_eq!(core_level("error", false), "info");
        assert_eq!(core_level("warn", false), "info");
        assert_eq!(core_level("debug", false), "debug");
        assert_eq!(core_level("trace", false), "trace");
        assert_eq!(core_level("info", false), "info");
    }

    #[test]
    fn core_level_never_passes_unknown_text_to_the_core() {
        // SAFETY-01: the level becomes a process argument, so only fixed words get through.
        for hostile in [
            "",
            "info; rm",
            "INFO",
            "-c evil.toml",
            "debug --flag",
            "inf\no",
        ] {
            assert_eq!(core_level(hostile, false), "info", "{hostile:?}");
        }
    }

    #[test]
    fn the_spawn_seam_asks_core_level_with_the_stored_setting() {
        let src = production_source();
        let body = span_between(&src, "pub async fn spawn_trusttunnel(", "\n}\n");
        assert!(
            body.contains("crate::app_settings::load_app_settings().client_verbose"),
            "spawn must read the stored verbose setting itself, so no door can forget it (E-03)",
        );
        let level = body
            .find("core_level(")
            .expect("spawn lost the core_level call");
        let arg = body
            .find("\"-l\", level")
            .expect("the -l argument must be the computed level");
        assert!(
            level < arg,
            "the level is computed before it is passed after -l"
        );
    }

    #[test]
    fn spawn_trusttunnel_is_the_only_place_that_decides_the_core_level() {
        // E-03: one seam for every door. The `-l` argument exists once, inside the spawn, and no
        // door file keeps the old error/warn-to-info mapping. Needles use concat! so this test
        // never spells what it forbids.
        let src = production_source();
        assert_eq!(
            src.matches("\"-l\"").count(),
            1,
            "the core is given its level in one place"
        );
        let spawn = span_between(
            &src,
            "pub async fn spawn_trusttunnel(",
            "
}
",
        );
        assert!(spawn.contains("\"-l\""));
        let old_mapping = concat!("\"error\" | ", "\"warn\" =>");
        for (label, raw) in [
            ("commands/vpn.rs", include_str!("./commands/vpn.rs")),
            ("tray.rs", include_str!("./tray.rs")),
        ] {
            let production = raw
                .split(
                    "
#[cfg(test)]",
                )
                .next()
                .unwrap_or(raw);
            let code: String = production
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join(
                    "
",
                );
            assert!(
                !code.contains(old_mapping),
                "{label} still maps the level itself (E-03)"
            );
        }
    }

    // ── 37.1 D-08: repeated core lines fold into one summary ──

    fn route_line(app: &str) -> String {
        format!(
            "30.09.2026 15:33:19.100000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] DIRECT process: {app}"
        )
    }

    fn route_key(app: &str) -> String {
        format!("TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] DIRECT process: {app}")
    }

    fn secs(n: u64) -> std::time::Duration {
        std::time::Duration::from_secs(n)
    }

    #[test]
    fn fold_summary_of_a_secret_header_keeps_its_count_after_redaction() {
        let line =
            "[fold] repeated x2 from 13:24:15 to 13:24:18: proxy-authorization: Basic dXNlcjpwYXNz";
        let redacted = crate::logging::sanitize(line);
        assert!(
            redacted.contains("repeated x2 from 13:24:15 to 13:24:18"),
            "{redacted}"
        );
        assert!(!redacted.contains("dXNlcjpwYXNz"), "{redacted}");
    }

    #[test]
    fn fold_key_is_the_text_after_the_pid_prefix_whatever_the_time_pid_and_app_prefix() {
        let plain = "30.09.2026 15:33:19.100000 INFO  [62004] [ROUTE] DIRECT process: steam.exe";
        let later = "[2026-09-30 15:40:01] 30.09.2026 15:40:01.900000 INFO  [777] [ROUTE] DIRECT process: steam.exe";
        assert_eq!(
            fold_key(plain).as_deref(),
            Some("[ROUTE] DIRECT process: steam.exe")
        );
        assert_eq!(fold_key(plain), fold_key(later));
        assert_ne!(
            fold_key(plain),
            fold_key("30.09.2026 15:33:19.100000 INFO  [62004] [ROUTE] DIRECT process: chrome.exe")
        );
        // L-18: no core prefix means a continuation line of a dump, which has no key; a blank
        // line is never folded either.
        assert_eq!(fold_key("  plain line  "), None);
        assert_eq!(fold_key("   "), None);
    }

    #[test]
    fn fold_key_is_none_for_warn_and_error_in_both_shapes() {
        for line in [
            "30.09.2026 15:33:19.000000 ERROR [62004] VPNCORE start_listening: failed",
            "30.09.2026 15:33:19.000000 WARN  [62004] VPNCORE vpn_connect: slow",
            "[2026-09-30 15:33:19] 30.09.2026 15:33:19.000000 ERROR [62004] VPNCORE start_listening: failed",
            "[warn] something odd",
            "error: could not open",
            "30.09.2026 15:33:19.000000 INFO  [62004] VPNCORE step failed with error: 5",
        ] {
            assert_eq!(fold_key(line), None, "must never fold: {line}");
        }
    }

    #[test]
    fn fold_key_keeps_the_dns_flood_label() {
        let a = "11.06.2026 20:51:58.349505 INFO  [46044] DNS_HANDLER client_handler: System DNS proxy request id=41953 failed";
        let b = "11.06.2026 20:51:58.349509 INFO  [46044] DNS_HANDLER client_handler: System DNS proxy request id=99999 failed";
        assert_eq!(
            fold_key(a),
            Some("DNS_HANDLER: DNS proxy request failed".to_string())
        );
        assert_eq!(fold_key(a), fold_key(b));
    }

    #[test]
    fn fold_first_line_passes_and_five_identical_repeats_are_suppressed() {
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        let first = folder.feed(&route_line("steam.exe"), t0, "15:33:19", stamp("15:33:19"));
        assert!(first.pass && first.summaries.is_empty());
        for i in 1..=5 {
            let step = folder.feed(
                &route_line("steam.exe"),
                t0 + secs(i),
                "15:33:20",
                stamp("15:33:20"),
            );
            assert!(!step.pass, "repeat {i} must be suppressed");
            assert!(step.summaries.is_empty());
        }
    }

    #[test]
    fn fold_another_key_passes_and_does_not_end_the_first_keys_burst() {
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        assert!(
            folder
                .feed(&route_line("steam.exe"), t0, "00:00:01", stamp("00:00:01"))
                .pass
        );
        assert!(
            !folder
                .feed(
                    &route_line("steam.exe"),
                    t0 + secs(1),
                    "00:00:02",
                    stamp("00:00:02")
                )
                .pass
        );
        assert!(
            folder
                .feed(
                    &route_line("chrome.exe"),
                    t0 + secs(2),
                    "00:00:03",
                    stamp("00:00:03")
                )
                .pass
        );
        assert!(
            !folder
                .feed(
                    &route_line("steam.exe"),
                    t0 + secs(3),
                    "00:00:04",
                    stamp("00:00:04")
                )
                .pass
        );
        assert!(
            !folder
                .feed(
                    &route_line("chrome.exe"),
                    t0 + secs(4),
                    "00:00:05",
                    stamp("00:00:05")
                )
                .pass
        );
        let summaries = folder.flush_all();
        assert_eq!(
            summaries,
            vec![
                format!(
                    "[fold] repeated x2 from 00:00:01 to 00:00:04: {}",
                    route_key("steam.exe")
                ),
                // L-18: one suppressed repeat is written as itself, never as «repeated x1».
                route_line("chrome.exe"),
            ]
        );
    }

    #[test]
    fn fold_key_is_none_for_a_continuation_line_without_the_core_prefix() {
        // L-18: a multi-line DNS dump continues without the prefix; its identical lines in two
        // dumps must never be folded together.
        assert_eq!(fold_key(";; www.example.com.\tIN\tA"), None);
        assert_eq!(fold_key(";; QUESTION SECTION:"), None);
        // The prefix keeps its key, and the T-32 label still wins for the DNS proxy flood.
        assert_eq!(
            fold_key(&route_line("steam.exe")).as_deref(),
            Some(route_key("steam.exe").as_str())
        );
        assert_eq!(
            fold_key("DNS proxy request id=7 failed").as_deref(),
            Some("DNS_HANDLER: DNS proxy request failed")
        );
    }

    #[test]
    fn fold_one_suppressed_repeat_is_written_as_itself_at_flush() {
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        let line = route_line("steam.exe");
        assert!(folder.feed(&line, t0, "00:00:01", stamp("00:00:01")).pass);
        assert!(
            !folder
                .feed(&line, t0 + secs(1), "00:00:02", stamp("00:00:02"))
                .pass
        );
        assert_eq!(folder.flush_all(), vec![line.clone()]);
        // The quiet flush shortens a single repeat the same way, exactly once.
        assert!(
            folder
                .feed(&line, t0 + secs(2), "00:00:03", stamp("00:00:03"))
                .pass
        );
        assert!(
            !folder
                .feed(&line, t0 + secs(3), "00:00:04", stamp("00:00:04"))
                .pass
        );
        assert_eq!(folder.flush_quiet(t0 + secs(3 + 30)), vec![line.clone()]);
        assert!(folder.flush_quiet(t0 + secs(3 + 31)).is_empty());
    }

    #[test]
    fn fold_a_lone_repeat_keeps_its_own_receipt_time_for_the_line_it_is_written_as() {
        // IN-05: the lone repeat is written up to FOLD_QUIET after it arrived; the line must be
        // stamped with the time it arrived, not with the time the fold flushes it.
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        let line = route_line("steam.exe");
        assert!(folder.feed(&line, t0, "00:00:01", stamp("00:00:01")).pass);
        assert!(
            !folder
                .feed(&line, t0 + secs(1), "00:00:02", stamp("00:00:02"))
                .pass
        );
        let quiet = folder.flush_quiet(t0 + secs(1 + 30));
        assert_eq!(quiet.len(), 1);
        assert_eq!(quiet[0].text, line);
        assert_eq!(
            quiet[0].at,
            Some(stamp("00:00:02")),
            "the repeat's own time"
        );

        // The same at the exit flush, and the latest repeat's time when it is the only one pending.
        assert!(
            folder
                .feed(&line, t0 + secs(40), "00:01:00", stamp("00:01:00"))
                .pass
        );
        assert!(
            !folder
                .feed(&line, t0 + secs(41), "00:01:01", stamp("00:01:01"))
                .pass
        );
        let all = folder.flush_all();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].at, Some(stamp("00:01:01")));

        // A counted summary is not a single line: it is stamped when it is written.
        assert!(
            folder
                .feed(&line, t0 + secs(50), "00:02:00", stamp("00:02:00"))
                .pass
        );
        for i in 1..=2 {
            assert!(
                !folder
                    .feed(&line, t0 + secs(50 + i), "00:02:05", stamp("00:02:05"))
                    .pass
            );
        }
        let counted = folder.flush_all();
        assert_eq!(counted.len(), 1);
        assert!(counted[0].starts_with("[fold] repeated x2"), "{counted:?}");
        assert_eq!(counted[0].at, None);
    }

    #[test]
    fn fold_three_identical_lines_still_write_a_repeated_x2_summary() {
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        let line = route_line("steam.exe");
        assert!(folder.feed(&line, t0, "00:00:01", stamp("00:00:01")).pass);
        assert!(
            !folder
                .feed(&line, t0 + secs(1), "00:00:02", stamp("00:00:02"))
                .pass
        );
        assert!(
            !folder
                .feed(&line, t0 + secs(2), "00:00:04", stamp("00:00:04"))
                .pass
        );
        assert_eq!(
            folder.flush_all(),
            vec![format!(
                "[fold] repeated x2 from 00:00:01 to 00:00:04: {}",
                route_key("steam.exe")
            )]
        );
    }

    #[test]
    fn fold_two_dns_dumps_with_identical_continuation_lines_stay_whole_and_in_order() {
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        let dump = |id: u32| {
            vec![
                format!("30.09.2026 15:33:19.100000 INFO  [62004] DNS_HANDLER dump: reply id={id}"),
                ";; QUESTION SECTION:".to_string(),
                ";; www.example.com.\tIN\tA".to_string(),
                ";; ANSWER SECTION:".to_string(),
                "www.example.com.\t60\tIN\tA\t192.0.2.1".to_string(),
            ]
        };
        let mut written = Vec::new();
        for (i, line) in dump(1).into_iter().chain(dump(2)).enumerate() {
            let step = folder.feed(&line, t0 + secs(i as u64), "00:00:00", stamp("00:00:00"));
            written.extend(step.summaries.into_iter().map(|s| s.text));
            if step.pass {
                written.push(line);
            }
        }
        written.extend(folder.flush_all().into_iter().map(|s| s.text));
        let expected: Vec<String> = dump(1).into_iter().chain(dump(2)).collect();
        assert_eq!(written, expected);
    }

    #[test]
    fn fold_slot_keeps_the_last_suppressed_line_for_the_single_repeat_case() {
        // L-18: the writer needs the full original text, not the key.
        let src = production_source();
        let slot = span_between(&src, "struct FoldSlot {", "\n}\n");
        assert!(slot.contains("last_line: String"));
        let summary = span_between(&src, "fn summary(&self) -> FoldSummary {", "\n    }\n");
        assert!(summary.contains("self.repeats == 1") && summary.contains("last_line"));
        assert!(
            summary.contains("self.last_at"),
            "the lone repeat keeps its receipt time (IN-05)"
        );
    }

    #[test]
    fn fold_warn_and_error_lines_are_never_folded() {
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        let error = "30.09.2026 15:33:19.000000 ERROR [62004] VPNCORE start_listening: failed";
        let warn = "30.09.2026 15:33:19.000000 WARN  [62004] VPNCORE vpn_connect: slow";
        for i in 0..5 {
            assert!(
                folder
                    .feed(error, t0 + secs(i), "00:00:00", stamp("00:00:00"))
                    .pass,
                "ERROR {i} folded"
            );
            assert!(
                folder
                    .feed(warn, t0 + secs(i), "00:00:00", stamp("00:00:00"))
                    .pass,
                "WARN {i} folded"
            );
        }
        assert!(folder.flush_all().is_empty());
    }

    #[test]
    fn fold_burst_followed_by_thirty_seconds_without_a_repeat_is_summarised_by_the_next_line() {
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        assert!(
            folder
                .feed(&route_line("steam.exe"), t0, "15:33:19", stamp("15:33:19"))
                .pass
        );
        for i in 1..=5 {
            let clock = format!("15:33:{:02}", 19 + i);
            assert!(
                !folder
                    .feed(
                        &route_line("steam.exe"),
                        t0 + secs(i),
                        &clock,
                        stamp(&clock)
                    )
                    .pass
            );
        }
        // The last repeat was at t0 + 5 s; the next line arrives 30 s after it.
        let step = folder.feed(
            &route_line("steam.exe"),
            t0 + secs(35),
            "15:34:00",
            stamp("15:34:00"),
        );
        assert_eq!(
            step.summaries,
            vec![format!(
                "[fold] repeated x5 from 15:33:19 to 15:33:24: {}",
                route_key("steam.exe")
            )]
        );
        assert!(step.pass, "the key restarts: its next line passes again");
        assert!(
            !folder
                .feed(
                    &route_line("steam.exe"),
                    t0 + secs(36),
                    "15:34:01",
                    stamp("15:34:01")
                )
                .pass
        );
    }

    #[test]
    fn fold_every_thousandth_repeat_emits_a_running_summary_and_the_counts_add_up() {
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        assert!(
            folder
                .feed(&route_line("steam.exe"), t0, "00:00:00", stamp("00:00:00"))
                .pass
        );
        let mut running = Vec::new();
        for _ in 0..2500 {
            let step = folder.feed(&route_line("steam.exe"), t0, "00:00:01", stamp("00:00:01"));
            assert!(!step.pass);
            running.extend(step.summaries);
        }
        assert_eq!(
            running.len(),
            2,
            "one running summary per {NOISY_FLUSH_EVERY} repeats"
        );
        assert!(
            running.iter().all(|s| s.contains("repeated x1000 ")),
            "{running:?}"
        );
        let rest = folder.flush_all();
        assert_eq!(rest.len(), 1);
        assert!(rest[0].contains("repeated x500 "), "{rest:?}");
    }

    #[test]
    fn fold_seventeenth_key_evicts_the_least_recently_seen_one_with_its_summary() {
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        assert!(
            folder
                .feed(&route_line("app0.exe"), t0, "00:00:00", stamp("00:00:00"))
                .pass
        );
        assert!(
            !folder
                .feed(
                    &route_line("app0.exe"),
                    t0 + secs(1),
                    "00:00:01",
                    stamp("00:00:01")
                )
                .pass
        );
        for i in 1..FOLD_SLOTS {
            let line = route_line(&format!("app{i}.exe"));
            assert!(
                folder
                    .feed(
                        &line,
                        t0 + secs(2 + i as u64 / 4),
                        "00:00:02",
                        stamp("00:00:02")
                    )
                    .pass
            );
        }
        let step = folder.feed(
            &route_line("app99.exe"),
            t0 + secs(8),
            "00:00:08",
            stamp("00:00:08"),
        );
        assert!(step.pass);
        assert_eq!(
            step.summaries,
            // L-18: one suppressed repeat is written as itself, never as «repeated x1».
            vec![route_line("app0.exe")]
        );
        // The evicted key starts over; a key that stayed is still folded.
        assert!(
            folder
                .feed(
                    &route_line("app0.exe"),
                    t0 + secs(9),
                    "00:00:09",
                    stamp("00:00:09")
                )
                .pass
        );
        assert!(
            !folder
                .feed(
                    &route_line("app5.exe"),
                    t0 + secs(10),
                    "00:00:10",
                    stamp("00:00:10")
                )
                .pass
        );
    }

    #[test]
    fn fold_silence_after_a_run_is_summarised_by_flush_quiet_exactly_once() {
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        assert!(
            folder
                .feed(&route_line("steam.exe"), t0, "15:33:19", stamp("15:33:19"))
                .pass
        );
        for i in 1..=5 {
            folder.feed(
                &route_line("steam.exe"),
                t0 + secs(i),
                "15:33:24",
                stamp("15:33:24"),
            );
        }
        assert!(
            folder.flush_quiet(t0 + secs(5 + 29)).is_empty(),
            "not quiet long enough yet"
        );
        let summaries = folder.flush_quiet(t0 + secs(5 + 30));
        assert_eq!(
            summaries,
            vec![format!(
                "[fold] repeated x5 from 15:33:19 to 15:33:24: {}",
                route_key("steam.exe")
            )]
        );
        assert!(
            folder.flush_quiet(t0 + secs(5 + 31)).is_empty(),
            "no double summary"
        );
        assert!(folder.flush_all().is_empty());
    }

    #[test]
    fn fold_core_state_line_after_a_run_is_preceded_by_that_runs_summary() {
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        folder.feed(&route_line("steam.exe"), t0, "15:33:19", stamp("15:33:19"));
        for i in 1..=3 {
            folder.feed(
                &route_line("steam.exe"),
                t0 + secs(i),
                "15:33:22",
                stamp("15:33:22"),
            );
        }
        let state =
            "30.09.2026 15:33:23.000000 INFO  [62004] VPNCORE raise_state: [0] VPN_SS_RECOVERING";
        assert!(
            core_state_of(state).is_some(),
            "fixture must be a state line"
        );
        let step = folder.feed(state, t0 + secs(4), "15:33:23", stamp("15:33:23"));
        assert_eq!(
            step.summaries,
            vec![format!(
                "[fold] repeated x3 from 15:33:19 to 15:33:22: {}",
                route_key("steam.exe")
            )]
        );
        assert!(step.pass, "the state line itself always passes");
        assert!(
            folder
                .feed(
                    &route_line("steam.exe"),
                    t0 + secs(5),
                    "15:33:24",
                    stamp("15:33:24")
                )
                .pass,
            "after the state line the key starts over, so its line is shown again"
        );
    }

    /// Shapes taken from the sources, not from an owner log: `[ROUTE] DIRECT|PROXY|BLOCKED
    /// process: <app>` is `infolog` of the TRUSTTUNNEL_CLIENT logger in
    /// trusttunnel/src/client.cpp:747-753 (logger declared in client.h:108, function
    /// `vpn_handler`); the VPNCORE, DNS and level-token shapes are the ones the tests above use;
    /// about half the lines carry the app's `[YYYY-MM-DD HH:MM:SS] ` prefix, as L_ENDPOINT does.
    /// steam x6, chrome x4, discord x3 and the DNS flood x5 are the folded keys.
    const FOLD_FIXTURE: &[&str] = &[
        "[2026-09-30 15:33:10] 30.09.2026 15:33:10.100000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] DIRECT process: steam.exe",
        "30.09.2026 15:33:10.120000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] PROXY process: chrome.exe",
        "30.09.2026 15:33:10.130000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] DIRECT process: steam.exe",
        "[2026-09-30 15:33:10] 30.09.2026 15:33:10.140000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] BLOCKED process: discord.exe",
        "[2026-09-30 15:33:10] 30.09.2026 15:33:10.150000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] DIRECT process: steam.exe",
        "30.09.2026 15:33:10.160000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] PROXY process: chrome.exe",
        "[2026-09-30 15:33:11] 30.09.2026 15:33:11.000000 INFO  [62004] VPNCORE vpn_listen: [0] Done",
        "30.09.2026 15:33:11.100000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] DIRECT process: steam.exe",
        "[2026-09-30 15:33:11] 30.09.2026 15:33:11.200000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] BLOCKED process: discord.exe",
        "30.09.2026 15:33:11.300000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] PROXY process: chrome.exe",
        "[2026-09-30 15:33:12] 30.09.2026 15:33:12.000000 WARN  [62004] VPNCORE vpn_connect: [0] endpoint is slow",
        "30.09.2026 15:33:12.100000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] DIRECT process: steam.exe",
        "[2026-09-30 15:33:12] 30.09.2026 15:33:12.500000 ERROR [62004] VPNCORE start_listening: failed to bind",
        "30.09.2026 15:33:12.600000 WARN  [62004] VPNCORE vpn_connect: [0] endpoint is slow",
        "[2026-09-30 15:33:13] 30.09.2026 15:33:13.000000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] DIRECT process: steam.exe",
        "30.09.2026 15:33:13.100000 INFO  [62004] DNS_HANDLER client_handler: System DNS proxy request id=1 failed",
        "[2026-09-30 15:33:13] 30.09.2026 15:33:13.100001 INFO  [62004] DNS_HANDLER client_handler: System DNS proxy request id=2 failed",
        "30.09.2026 15:33:13.100002 INFO  [62004] DNS_HANDLER client_handler: System DNS proxy request id=3 failed",
        "[2026-09-30 15:33:13] 30.09.2026 15:33:13.100003 INFO  [62004] DNS_HANDLER client_handler: System DNS proxy request id=4 failed",
        "30.09.2026 15:33:13.100004 INFO  [62004] DNS_HANDLER client_handler: System DNS proxy request id=5 failed",
        "30.09.2026 15:33:13.200000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] PROXY process: chrome.exe",
        "[2026-09-30 15:33:13] 30.09.2026 15:33:13.300000 INFO  [62004] TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] BLOCKED process: discord.exe",
    ];

    #[test]
    fn fold_fixture_keeps_every_warning_and_error_and_every_count_adds_up() {
        let t0 = Instant::now();
        let mut folder = LineFolder::new();
        let mut shown: Vec<String> = Vec::new();
        let mut summaries: Vec<String> = Vec::new();
        for (i, line) in FOLD_FIXTURE.iter().enumerate() {
            let clock = format!("00:00:{i:02}");
            let step = folder.feed(line, t0 + secs(i as u64), &clock, stamp(&clock));
            summaries.extend(step.summaries.into_iter().map(|s| s.text));
            if step.pass {
                shown.push((*line).to_string());
            }
        }
        summaries.extend(folder.flush_all().into_iter().map(|s| s.text));

        for line in FOLD_FIXTURE
            .iter()
            .filter(|l| l.contains(" ERROR ") || l.contains(" WARN "))
        {
            let wanted = FOLD_FIXTURE.iter().filter(|l| *l == line).count();
            let got = shown.iter().filter(|l| l.as_str() == *line).count();
            assert_eq!(got, wanted, "every WARN and ERROR line must stay: {line}");
        }
        assert!(
            shown
                .iter()
                .any(|l| l.contains("[ROUTE] DIRECT process: steam.exe")),
            "the first line of a key is shown"
        );
        assert!(
            shown.iter().any(|l| l.contains("VPNCORE vpn_listen")),
            "non-repeated lines stay"
        );

        // 6 + 4 + 3 + 5 lines in four folded keys: 5 + 3 + 2 + 4 repeats were suppressed.
        assert_eq!(shown.len() + 14, FOLD_FIXTURE.len());
        assert_eq!(
            summaries.len(),
            4,
            "one summary per folded key: {summaries:?}"
        );
        let counted: u64 = summaries
            .iter()
            .map(|s| {
                let after = s.split("[fold] repeated x").nth(1).expect("summary shape");
                after
                    .split(' ')
                    .next()
                    .unwrap()
                    .parse::<u64>()
                    .expect("a count")
            })
            .sum();
        assert_eq!(counted, 14, "the counts add up to the suppressed lines");
        for (key, n) in [
            (route_key("steam.exe"), 5),
            (
                "TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] PROXY process: chrome.exe".to_string(),
                3,
            ),
            (
                "TRUSTTUNNEL_CLIENT vpn_handler: [ROUTE] BLOCKED process: discord.exe".to_string(),
                2,
            ),
            ("DNS_HANDLER: DNS proxy request failed".to_string(), 4),
        ] {
            let head = format!("[fold] repeated x{n} from ");
            let tail = format!(": {key}");
            assert!(
                summaries
                    .iter()
                    .any(|s| s.starts_with(&head) && s.contains(" to ") && s.ends_with(&tail)),
                "{head}…{tail}"
            );
        }
    }

    // ── 37.2 DIAG-01: the stopping core's teardown becomes one summary line ──

    fn destroyed_line(i: u64) -> String {
        format!(
            "[2026-11-04 10:00:00] 04.11.2026 10:00:00.{i:06} DEBUG [4242] TUNNEL destroy_connection: [0] [L:{i}-R:{}] Destroyed (download=1, upload=2)",
            i + 1
        )
    }

    fn remaining_line(server_side: u64) -> String {
        format!(
            "04.11.2026 10:00:00.000001 DEBUG [4242] TUNNEL destroy_connection: [0] Remaining connections: client-side=0 server-side={server_side}"
        )
    }

    fn upstream_closed_line(i: u64) -> String {
        format!(
            "04.11.2026 10:00:00.000002 DEBUG [4242] TUNNEL upstream_handler: [0] [L:{i}-R:{}] Connection closed",
            i + 1
        )
    }

    fn direct_closing_line(i: u64) -> String {
        format!(
            "04.11.2026 10:00:00.000003 DEBUG [4242] DIRECT_UPSTREAM close_connection: [2] [R:{i}] Closing"
        )
    }

    const OTHER_LINE: &str = "04.11.2026 10:00:02.000000 INFO  [4242] VPNCORE vpn_close: [0] Done";

    fn ms(n: u64) -> std::time::Duration {
        std::time::Duration::from_millis(n)
    }

    #[test]
    fn teardown_fold_turns_a_thousand_closures_into_one_summary_before_the_next_line() {
        let t0 = Instant::now();
        let mut fold = TeardownFold::new();
        for i in 0..1000u64 {
            let at = t0 + ms(i * 1100 / 999);
            let step = fold.feed(&destroyed_line(i), true, at);
            assert!(!step.pass && step.summaries.is_empty(), "closure {i}");
            let server = if i == 999 { 0 } else { 6678 - i };
            let step = fold.feed(&remaining_line(server), true, at);
            assert!(!step.pass && step.summaries.is_empty(), "remaining {i}");
            let step = fold.feed(&upstream_closed_line(i), true, at);
            assert!(!step.pass && step.summaries.is_empty(), "upstream {i}");
        }
        let step = fold.feed(OTHER_LINE, true, t0 + ms(1500));
        assert!(step.pass, "the other line itself is written");
        assert_eq!(
            step.summaries,
            vec![
                "[teardown] 1000 connection closures folded (server-side 6678 to 0) in 1.1 s"
                    .to_string()
            ]
        );
        assert_eq!(fold.flush(), None, "the summary is written exactly once");
    }

    #[test]
    fn teardown_fold_does_nothing_while_it_is_not_armed() {
        let t0 = Instant::now();
        let mut fold = TeardownFold::new();
        for line in [
            destroyed_line(1),
            remaining_line(5),
            upstream_closed_line(1),
            direct_closing_line(7),
        ] {
            let step = fold.feed(&line, false, t0);
            assert!(step.pass && step.summaries.is_empty(), "{line}");
        }
        assert_eq!(fold.flush(), None);
    }

    #[test]
    fn teardown_fold_counts_direct_closings_and_says_when_no_remaining_line_came() {
        let t0 = Instant::now();
        let mut fold = TeardownFold::new();
        assert!(!fold.feed(&direct_closing_line(1), true, t0).pass);
        assert!(!fold.feed(&direct_closing_line(2), true, t0 + ms(400)).pass);
        assert_eq!(
            fold.flush().as_deref(),
            Some("[teardown] 2 connection closures folded (server-side not seen) in 0.4 s")
        );
    }

    #[test]
    fn teardown_fold_flushes_before_a_warn_or_error_line_and_lets_it_pass() {
        let t0 = Instant::now();
        for level in ["WARN ", "ERROR"] {
            let mut fold = TeardownFold::new();
            fold.feed(&destroyed_line(1), true, t0);
            fold.feed(&destroyed_line(2), true, t0 + ms(100));
            fold.feed(&remaining_line(9), true, t0 + ms(100));
            let loud =
                format!("04.11.2026 10:00:01.000000 {level} [4242] VPNCORE vpn_close: [0] boom");
            let step = fold.feed(&loud, true, t0 + ms(200));
            assert!(step.pass, "{level} is never folded");
            assert_eq!(
                step.summaries,
                vec![
                    "[teardown] 2 connection closures folded (server-side 9 to 9) in 0.1 s"
                        .to_string()
                ]
            );
        }
    }

    #[test]
    fn teardown_fold_flushes_when_it_is_disarmed_and_never_folds_a_line_without_the_core_prefix() {
        let t0 = Instant::now();
        let mut fold = TeardownFold::new();
        fold.feed(&destroyed_line(1), true, t0);
        let step = fold.feed(&destroyed_line(2), false, t0 + ms(50));
        assert!(step.pass, "not armed: written as it is");
        assert_eq!(step.summaries.len(), 1, "pending summary comes first");
        // No core prefix (a continuation line of a dump): never a teardown line.
        let bare = "TUNNEL destroy_connection: [0] [L:1-R:2] Destroyed (download=1, upload=2)";
        let step = fold.feed(bare, true, t0 + ms(60));
        assert!(step.pass && step.summaries.is_empty());
        assert_eq!(fold.flush(), None);
    }

    #[test]
    fn teardown_fold_goes_before_the_repeat_folder_and_hides_nothing_else() {
        let t0 = Instant::now();
        let mut teardown = TeardownFold::new();
        let mut folder = LineFolder::new();
        let mut shown = Vec::new();
        let mut summaries = Vec::new();
        for i in 0..50u64 {
            let step = fold_core_line(
                &mut teardown,
                &mut folder,
                &destroyed_line(i),
                true,
                t0 + ms(i),
                "10:00:00",
                stamp("10:00:00"),
            );
            summaries.extend(step.summaries);
            if step.pass {
                shown.push(i);
            }
        }
        assert!(shown.is_empty() && summaries.is_empty(), "all folded");
        // Another core (not armed) is written as before: first line passes, repeat is folded.
        let a = fold_core_line(
            &mut teardown,
            &mut folder,
            OTHER_LINE,
            false,
            t0 + ms(60),
            "10:00:01",
            stamp("10:00:01"),
        );
        assert!(a.pass);
        assert_eq!(a.summaries.len(), 1, "the pending teardown summary first");
        assert!(a.summaries[0].starts_with("[teardown] 50 connection closures folded"));
        let b = fold_core_line(
            &mut teardown,
            &mut folder,
            OTHER_LINE,
            false,
            t0 + ms(70),
            "10:00:01",
            stamp("10:00:01"),
        );
        assert!(!b.pass, "the repeat folder still works for a normal line");
    }

    #[test]
    fn a_stop_mark_of_a_process_that_is_already_gone_is_undone() {
        // IN-03: the mark must not outlive its process, or a reused pid inherits it.
        use std::sync::atomic::{AtomicU32, Ordering};
        let slot = AtomicU32::new(4242);
        settle_stop_mark(&slot, 4242, false);
        assert_eq!(
            slot.load(Ordering::SeqCst),
            0,
            "a gone process drops its mark"
        );

        // A live process keeps its mark: its own reader clears it at exit.
        let slot = AtomicU32::new(4242);
        settle_stop_mark(&slot, 4242, true);
        assert_eq!(slot.load(Ordering::SeqCst), 4242);

        // A newer stop of another core is never undone by the gone one.
        let slot = AtomicU32::new(7);
        settle_stop_mark(&slot, 4242, false);
        assert_eq!(slot.load(Ordering::SeqCst), 7);
    }

    #[test]
    fn the_stop_mark_is_settled_after_it_is_stored_and_reset_when_a_core_spawns() {
        let src = production_source();
        let request = span_between(&src, "fn request_graceful_stop(", "\n}\n");
        let store = request.find("STOPPING_PID.store(pid").expect("store");
        let settle = request
            .find("settle_stop_mark(&STOPPING_PID, pid, process_is_alive(pid))")
            .expect("the mark is settled against the process state");
        assert!(store < settle, "the check follows the store (no window)");
        let spawn = span_between(&src, "pub async fn spawn_trusttunnel(", "\n}\n");
        assert!(
            spawn.contains("reset_stale_stop_mark(&STOPPING_PID, process_is_alive)"),
            "a new core drops only the stop mark of a process that is gone"
        );
        assert!(
            !spawn.contains("STOPPING_PID.store(0,"),
            "an unconditional reset races the old reader's exit handling"
        );
    }

    #[test]
    fn a_spawn_keeps_the_stop_mark_of_a_live_core_and_drops_a_dead_one() {
        use std::sync::atomic::{AtomicU32, Ordering};
        // The old core is still alive: its reader has not handled the exit yet and needs the mark.
        let slot = AtomicU32::new(4242);
        reset_stale_stop_mark(&slot, |_| true);
        assert_eq!(slot.load(Ordering::SeqCst), 4242);

        // The old core is gone (the pid may be reused): the stale mark is undone.
        let slot = AtomicU32::new(4242);
        reset_stale_stop_mark(&slot, |_| false);
        assert_eq!(slot.load(Ordering::SeqCst), 0);

        // No mark: nothing to ask the OS about.
        let slot = AtomicU32::new(0);
        reset_stale_stop_mark(&slot, |_| panic!("no pid to check"));
        assert_eq!(slot.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn teardown_fold_is_armed_only_for_the_stopping_pid_and_cleared_when_it_exits() {
        let src = production_source();
        let request = span_between(&src, "fn request_graceful_stop(", "\n}\n");
        let store = request
            .find("STOPPING_PID.store(pid")
            .expect("request_graceful_stop must record the pid it stops");
        let send = request
            .find("console_ctrl::send_ctrl_c(pid)")
            .expect("send moved");
        assert!(store < send, "the pid is recorded before Ctrl+C is sent");

        let spawn = span_between(&src, "pub async fn spawn_trusttunnel(", "\n}\n");
        assert!(
            spawn.contains("STOPPING_PID.load(") && spawn.contains("== my_pid"),
            "the reader arms the fold only for its own pid"
        );
        assert!(spawn.contains("TeardownFold::new()"));
        let terminated = spawn
            .find("CommandEvent::Terminated(payload) => {")
            .expect("the Terminated arm moved");
        let arm = &spawn[terminated..];
        let flush = arm.find("teardown.flush()").expect("exit flushes the fold");
        let flat: String = arm.split_whitespace().collect();
        assert!(
            flat.contains("STOPPING_PID.compare_exchange(my_pid,0"),
            "only the reader's own pid is cleared"
        );
        let clear = arm
            .find("STOPPING_PID.compare_exchange(")
            .expect("the exit of the pid clears STOPPING_PID");
        let pid_cleanup = arm.find("sidecar_pid_path()").expect("exit handling moved");
        assert!(flush < pid_cleanup && clear < pid_cleanup);
        let idle = spawn
            .find("folder.flush_quiet(Instant::now())")
            .expect("idle tick moved");
        assert!(
            spawn[..idle]
                .rfind("teardown.flush()")
                .is_some_and(|p| idle - p < 400),
            "the idle tick flushes the teardown fold"
        );
    }

    #[test]
    fn fold_core_reader_uses_one_folder_wakes_on_an_idle_tick_and_flushes_at_exit() {
        // D-08: a run followed by silence (right before a drop) must still get its summary, so the
        // reader wakes on a tick; and the folder is flushed before the exit handling.
        let src = production_source();
        let spawn = span_between(&src, "pub async fn spawn_trusttunnel(", "\n}\n");
        assert!(
            spawn.contains("tokio::time::timeout(FOLD_TICK, rx.recv())"),
            "the reader must wrap rx.recv() in the idle tick"
        );
        assert!(
            spawn.contains("LineFolder::new()"),
            "the reader owns one LineFolder"
        );
        assert!(
            !spawn.contains(concat!("let mut noisy", "_count")),
            "the old single-key counter is gone"
        );
        let terminated = spawn
            .find("CommandEvent::Terminated(payload) => {")
            .expect("the Terminated arm moved");
        let arm = &spawn[terminated..];
        let flush = arm
            .find("flush_all()")
            .expect("the Terminated arm must flush the folder");
        let pid_cleanup = arm.find("sidecar_pid_path()").expect("exit handling moved");
        assert!(
            flush < pid_cleanup,
            "pending summaries are written before the exit handling"
        );
    }

    #[test]
    fn g10_every_spawn_lets_the_core_receive_ctrl_c() {
        let src = production_source();
        let body = span_between(&src, "pub async fn spawn_trusttunnel(", "\n}\n");
        let prepare = body
            .find("console_ctrl::prepare_spawn()")
            .expect("spawn lost prepare_spawn");
        let spawn = body
            .find(".sidecar(\"trusttunnel_client\")")
            .expect("spawn call moved");
        assert!(
            prepare < spawn,
            "the Ctrl+C flag must be cleared before the core is created"
        );
    }

    #[test]
    fn a_supervised_adapter_failure_records_its_cause_for_the_supervisor_loop() {
        // WR-01: under a live supervisor the Terminated arm defers, but it must still say WHY the
        // respawned core died — the loop reads that cause from `last_error` to bound its adapter
        // retries and to keep the diagnosis for the final Error.
        let source = production_source();
        let live_branch = span_between(
            &source,
            "if supervisor_live {",
            "} else if crate::lifecycle::should_reconnect(",
        );
        assert!(
            live_branch.contains("adapter_failure_seen"),
            "the supervisor_live branch must look at this core's adapter latch",
        );
        assert!(
            live_branch.contains("record_failure_cause("),
            "the supervisor_live branch must record the cause without claiming a status",
        );
        assert!(
            live_branch.contains("ADAPTER_CREATION_FAILED_REASON"),
            "the recorded cause is the adapter reason the frontend maps",
        );
        assert!(
            !live_branch.contains("set_vpn_status("),
            "the deferring branch must stay a NON-writer of status (D-01, CR-02)",
        );
    }

    #[test]
    fn the_adapter_latch_is_set_before_the_fatal_markers_are_read_on_both_streams() {
        // WR-02: if `note_adapter_failure` is removed from an arm, or moves below
        // `handle_fatal_markers`, the latch is still false when the trailing «Failed to create
        // listener» arrives. That line then writes `Error("Failed to start VPN tunnel")` at once,
        // `already_error` is true in the Terminated arm, and the retry silently never runs — with
        // every pure-function test still green.
        let source = production_source();
        let stdout_arm = span_between(
            &source,
            "CommandEvent::Stdout(line) => {",
            "CommandEvent::Stderr(line) => {",
        );
        let stderr_arm = span_between(
            &source,
            "CommandEvent::Stderr(line) => {",
            "CommandEvent::Terminated(payload) => {",
        );
        for (name, arm) in [("Stdout", &stdout_arm), ("Stderr", &stderr_arm)] {
            let note = arm
                .find("note_adapter_failure(")
                .unwrap_or_else(|| panic!("the {name} arm no longer latches the adapter failure"));
            let fatal = arm
                .find("handle_fatal_markers(")
                .unwrap_or_else(|| panic!("the {name} arm no longer reads the fatal markers"));
            assert!(
                note < fatal,
                "in the {name} arm the adapter latch must be set BEFORE the fatal markers are read",
            );
            assert!(
                arm[fatal..].contains("adapter_failure_seen"),
                "the {name} arm must hand the latch to `handle_fatal_markers`",
            );
        }
    }

    #[test]
    fn a_seen_adapter_failure_makes_the_fatal_marker_reader_return_before_any_write() {
        // WR-02: the early `return` needs an AppHandle for everything after it, so it is guarded by
        // reading the source: it must be the FIRST decision, ahead of the marker lookup and of every
        // status write.
        let source = production_source();
        let body = span_between(&source, "\nfn handle_fatal_markers(", "\n}\n");
        let early = body
            .find("if adapter_failure_seen {")
            .expect("handle_fatal_markers lost its adapter early return");
        let lookup = body
            .find("fatal_marker_error(trimmed)")
            .expect("marker lookup moved");
        let write = body.find("set_vpn_status(").expect("status write moved");
        assert!(
            early < lookup && early < write,
            "the early return must precede lookup and write"
        );
        assert!(
            body[early..lookup].contains("return;"),
            "the adapter branch must return, not merely log",
        );
    }

    #[test]
    fn the_terminated_arm_records_the_budget_before_scheduling_and_never_falls_through() {
        // WR-02: the ledger write before `start_adapter_retry`, the `continue` that skips the
        // generic classification, and the exhausted branch's single Error are all in a task that
        // owns a live AppHandle. Order and shape are pinned here.
        let source = production_source();
        let arm = span_between(
            &source,
            "CommandEvent::Terminated(payload) => {",
            // The reader task's closing brace (column 4): every line inside the arm is indented
            // deeper, so this is the end of the task and cannot match earlier.
            "\n    });",
        );
        let decision = arm
            .find("adapter_arm_outcome(")
            .expect("the arm no longer asks the pure adapter decision");
        let classification = arm
            .find("never_connected_exit_reason(")
            .expect("the never-connected classification moved");
        assert!(
            decision < classification,
            "the adapter decision must run BEFORE the generic never-connected classification",
        );

        let retry_branch = span_between(
            &arm,
            "AdapterFailureOutcome::Retry { attempt }",
            "AdapterFailureOutcome::Exhausted",
        );
        let ledger = retry_branch
            .find("adapter_retry_ledger")
            .expect("the retry branch no longer records the attempt");
        let schedule = retry_branch
            .find("start_adapter_retry(")
            .expect("the retry branch no longer schedules the restart");
        assert!(
            ledger < schedule,
            "the budget must be written BEFORE the retry is scheduled"
        );
        assert!(
            retry_branch[schedule..].contains("continue;"),
            "after scheduling, the arm must skip the generic Error classification",
        );
        assert!(
            retry_branch[schedule..].contains("my_config_name"),
            "the retry must be handed THIS session's config name for its own Error stamps (IN-02)",
        );
        assert!(
            !retry_branch.contains("set_vpn_status("),
            "a scheduled retry writes NO status — «Подключение...» must hold",
        );

        let exhausted_branch = span_between(
            &arm,
            "AdapterFailureOutcome::Exhausted, Some(state)",
            "_ => {}",
        );
        assert_eq!(
            exhausted_branch.matches("set_vpn_status(").count(),
            1,
            "the exhausted branch writes exactly one Error",
        );
        assert!(exhausted_branch.contains("ADAPTER_CREATION_FAILED_REASON"));
        assert!(
            exhausted_branch.contains("pending_error_config_name"),
            "the exhausted Error names the config that failed",
        );
        assert!(exhausted_branch.contains("continue;"));
    }

    // ── T-32 noisy-line collapse ──

    /// The confirmed flood shape (thousands per second on tunnel death) must be
    /// classified as noise regardless of the varying id.
    #[test]
    fn noisy_key_matches_dns_proxy_flood_lines() {
        let l1 = "11.06.2026 20:51:58.349505 INFO  [46044] DNS_HANDLER client_handler: System DNS proxy request id=41953 failed";
        let l2 = "11.06.2026 20:51:58.349509 INFO  [46044] DNS_HANDLER client_handler: System DNS proxy request id=99999 failed";
        assert_eq!(noisy_line_key(l1), noisy_line_key(l2));
        assert!(noisy_line_key(l1).is_some());
    }

    /// Narrowness guard: normal lines — including OTHER DNS_HANDLER lines and the
    /// connect markers — must never be collapsed (hiding novel info is worse than
    /// some noise).
    #[test]
    fn noisy_key_ignores_normal_lines() {
        for line in [
            "DNS_HANDLER start_system_dns_proxy: System DNS proxy listening on 127.0.0.1:56606/TCP",
            "TRUSTTUNNEL_CLIENT_APP operator (): Successfully connected to endpoint",
            "VPNCORE raise_state: [0] VPN_SS_CONNECTED",
            "DNS proxy init: Initializing proxy module...",
        ] {
            assert_eq!(
                noisy_line_key(line),
                None,
                "line must not be collapsed: {line}"
            );
        }
    }

    #[test]
    fn fatal_markers_map_to_derived_messages() {
        // Each of the 4 fatal markers the frontend currently parses must now have
        // an authoritative backend error message (RESEARCH A3).
        assert_eq!(
            fatal_marker_error("ERROR: Authorization Required"),
            Some("Authorization failed")
        );
        // G-03.1-7: the adapter failure is no longer an immediate fatal marker — the app decides on
        // a retry (see `adapter_creation_failed`) and only reports the error when it is exhausted.
        assert_eq!(
            fatal_marker_error("WintunCreateAdapter failed: cannot find device"),
            None
        );
        assert_eq!(
            fatal_marker_error(
                "OS_TUNNEL_WIN create_wintun_adapter: WintunCreateAdapter: The system cannot find the file specified"
            ),
            None
        );
        assert_eq!(
            fatal_marker_error("Failed to create listener on tun0"),
            Some("Failed to start VPN tunnel")
        );
        assert_eq!(
            fatal_marker_error("tcp connect: Connection refused"),
            Some("Server refused the connection")
        );
        assert_eq!(fatal_marker_error("some unrelated info line"), None);
    }

    #[test]
    fn core_exit_reason_maps_only_known_codes_and_never_echoes_text() {
        // D-04: the core's own `Error: <code> <text>` line (errlog, trusttunnel_client.cpp)
        // is parsed into a FIXED reason code — never the code, never the text.
        assert_eq!(
            core_exit_error_reason(
                "2026-09-25 12:00:00.000 ERROR [main] Error: 6 Location unavailable"
            ),
            Some(crate::lifecycle::CORE_SERVER_UNREACHABLE_REASON)
        );
        // D-29/D-10: the returned code carries none of the line's text — even a
        // password embedded in the core's own text must never survive the parse.
        let line_with_secret = "... Error: 10 some text with password=hunter2";
        let reason = core_exit_error_reason(line_with_secret).expect("code 10 should map");
        assert_eq!(reason, crate::lifecycle::CORE_SERVER_UNREACHABLE_REASON);
        assert!(!reason.contains("hunter2"));
        assert!(!reason.contains("password"));

        assert_eq!(
            core_exit_error_reason("Error: 5 auth failed"),
            Some(crate::lifecycle::CORE_AUTH_FAILED_REASON)
        );
        assert_eq!(
            core_exit_error_reason("Error: 7 cert verification failed"),
            Some(crate::lifecycle::CORE_CERTIFICATE_FAILED_REASON)
        );
        assert_eq!(
            core_exit_error_reason("Error: 2 invalid settings"),
            Some(crate::lifecycle::CORE_INVALID_SETTINGS_REASON)
        );
        assert_eq!(
            core_exit_error_reason("Error: 3 address in use"),
            Some(crate::lifecycle::CORE_ADDRESS_IN_USE_REASON)
        );
        assert_eq!(
            core_exit_error_reason("Error: 11 fatal connectivity"),
            Some(crate::lifecycle::CORE_FATAL_CONNECTIVITY_REASON)
        );

        // Unmapped / generic codes fall back to None (classifier then uses sidecar-exit).
        for code in [0, 1, 4] {
            assert_eq!(
                core_exit_error_reason(&format!("Error: {code} generic")),
                None,
                "code {code} must not map"
            );
        }
        // A longer digit run than any known code — must not truncate-match "10".
        assert_eq!(core_exit_error_reason("Error: 10054 winsock error"), None);
        // The recovery line uses a DIFFERENT shape (no "Error: " prefix) and must not match.
        assert_eq!(
            core_exit_error_reason("Waiting recovery: to next=5000ms error=6 x"),
            None
        );
        // Deep review of AUD-08, L-1: the marker must start a word. A Win32 diagnostic such
        // as `GetLastError: 5 (Access is denied.)` ends in the same seven bytes, and 5 there
        // is ERROR_ACCESS_DENIED, not the core's auth failure.
        assert_eq!(
            core_exit_error_reason(
                "WaitForMultipleObjects: 0x102, GetLastError: 5 (Access is denied.)"
            ),
            None
        );
        // ...while a later, genuine marker on the same line is still found.
        assert_eq!(
            core_exit_error_reason("GetLastError: 5 (x); Error: 7 cert"),
            Some(crate::lifecycle::CORE_CERTIFICATE_FAILED_REASON)
        );
        // The marker at the very start of the line is a word start.
        assert_eq!(
            core_exit_error_reason("Error: 5"),
            Some(crate::lifecycle::CORE_AUTH_FAILED_REASON)
        );
        // Non-numeric / missing marker.
        assert_eq!(core_exit_error_reason("Error: abc"), None);
        assert_eq!(
            core_exit_error_reason("no marker on this line at all"),
            None
        );
    }

    /// The app reads this line out of the core's log, so the core must go on writing it.
    #[test]
    fn the_core_writes_the_line_about_an_unanswered_hello() {
        let core = include_str!("../../../net/src/tcp_socket.cpp");
        let written = format!("\"The {{}} {HELLO_UNANSWERED_TAG}\"");
        assert_eq!(core.matches(&written).count(), 1, "{written}");
    }

    #[test]
    fn core_1111_error_codes_match_the_actual_native_header() {
        // Enum insertion changed three later numbers. Check the real header so a
        // future core update cannot silently label a connection failure as a device limit.
        let header = include_str!("../../../core/include/vpn/vpn.h");
        let declaration = header
            .split("typedef enum {")
            .nth(1)
            .unwrap()
            .split("} VpnErrorCode;")
            .next()
            .unwrap();
        let names: Vec<_> = declaration
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("VPN_EC_"))
            .map(|line| line.split(',').next().unwrap().trim())
            .collect();
        assert_eq!(names.len(), 12);
        for (code, name) in names.into_iter().enumerate() {
            let expected = match name {
                "VPN_EC_INVALID_SETTINGS" => Some(crate::lifecycle::CORE_INVALID_SETTINGS_REASON),
                "VPN_EC_ADDR_IN_USE" => Some(crate::lifecycle::CORE_ADDRESS_IN_USE_REASON),
                "VPN_EC_AUTH_REQUIRED" => Some(crate::lifecycle::CORE_AUTH_FAILED_REASON),
                "VPN_EC_LOCATION_UNAVAILABLE" | "VPN_EC_INITIAL_CONNECT_FAILED" => {
                    Some(crate::lifecycle::CORE_SERVER_UNREACHABLE_REASON)
                }
                "VPN_EC_CERTIFICATE_VERIFICATION_FAILED" => {
                    Some(crate::lifecycle::CORE_CERTIFICATE_FAILED_REASON)
                }
                "VPN_EC_CERTIFICATE_NOT_YET_VALID" => {
                    Some(crate::lifecycle::CORE_CERTIFICATE_NOT_YET_VALID_REASON)
                }
                "VPN_EC_EVENT_LOOP_FAILURE" => Some(crate::lifecycle::SIDECAR_EXIT_REASON),
                "VPN_EC_FATAL_CONNECTIVITY_ERROR" => {
                    Some(crate::lifecycle::CORE_FATAL_CONNECTIVITY_REASON)
                }
                "VPN_EC_NOERROR" | "VPN_EC_ERROR" | "VPN_EC_INVALID_STATE" => None,
                unknown => panic!("new native error {unknown} needs an explicit GUI decision"),
            };
            assert_eq!(
                core_exit_error_reason(&format!("Error: {code} private diagnostic")),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn core_1111_clock_error_is_recorded_before_exit_on_both_streams() {
        let source = production_source();
        let handler = span_between(&source, "fn handle_fatal_markers(", "\n}\n");
        assert!(handler.contains("core_exit_error_reason(trimmed)"));
        assert!(handler.contains("CORE_CERTIFICATE_NOT_YET_VALID_REASON"));
        assert!(handler.contains("set_vpn_status("));
        for (start, end) in [
            ("CommandEvent::Stdout(line)", "CommandEvent::Stderr(line)"),
            (
                "CommandEvent::Stderr(line)",
                "CommandEvent::Terminated(payload)",
            ),
        ] {
            let stream = span_between(&source, start, end);
            assert!(stream.contains("handle_fatal_markers("));
        }
    }

    #[test]
    fn core_130_version_gate_rejects_old_and_unrecognised_engines_for_all_profiles() {
        assert!(core_version_is_compatible("trusttunnel_client 1.3.0\r\n"));
        for output in [
            "trusttunnel_client 1.1.7",
            "trusttunnel_client 1.1.10",
            "trusttunnel_client 1.1.11",
            "trusttunnel_client 1.1.12",
            "trusttunnel_client 11.3.0",
            "unexpected output trusttunnel_client 1.3.0",
            "",
        ] {
            assert!(!core_version_is_compatible(output));
        }
        let source = production_source();
        let spawn = span_between(&source, "pub async fn spawn_trusttunnel(", "\n}\n");
        let version_gate = spawn
            .find("verify_core_compatibility(&binary).await?")
            .unwrap();
        let policy_gate = spawn.find("if let Some(version)").unwrap();
        let tunnel_spawn = spawn.find(".sidecar(\"trusttunnel_client\")").unwrap();
        assert!(version_gate < policy_gate && version_gate < tunnel_spawn);
        let compatibility = span_between(&source, "async fn verify_core_compatibility(", "\n}\n");
        let version = compatibility
            .find("run_core_probe(binary, \"--version\")")
            .unwrap();
        let help = compatibility
            .find("run_core_probe(binary, \"--help\")")
            .unwrap();
        let policy = compatibility
            .find("run_core_probe(binary, \"--routing-policy-version\")")
            .unwrap();
        assert!(version < help && help < policy);
        assert!(compatibility.contains("std::time::Duration::from_secs(5)"));
        let commands = include_str!("./commands/vpn.rs");
        let respawn = span_between(
            commands,
            "pub async fn respawn_sidecar(",
            "\npub fn start_adapter_retry(",
        );
        assert!(respawn.contains("CORE_VERSION_MISMATCH_REASON"));
        assert!(respawn.contains("VpnStatus::Error"));
    }

    #[test]
    fn core_1111_policy_gate_accepts_official_help_exit_one_and_checks_exact_policy_version() {
        let help =
            "Options:\n  --routing-policy-version Print the supported routing policy version\n";
        assert!(core_policy_help_is_compatible(Some(1), help));
        assert!(core_policy_help_is_compatible(Some(0), help));
        assert!(!core_policy_help_is_compatible(Some(2), help));
        assert!(!core_policy_help_is_compatible(None, help));
        assert!(!core_policy_help_is_compatible(
            Some(1),
            "Options: --version --help"
        ));
        assert!(core_policy_version_is_compatible(Some(0), "1\r\n"));
        for (exit, output) in [
            (Some(1), "1"),
            (Some(0), "2"),
            (Some(0), ""),
            (Some(0), "1.1.11"),
        ] {
            assert!(!core_policy_version_is_compatible(exit, output));
        }
    }

    #[test]
    fn core_exit_reason_rejects_zero_padded_two_digit_code() {
        // IN-01 (03-REVIEW.md): the core's own errlog never zero-pads its integer code, so
        // "Error: 07" never occurs in practice — but before this guard the digit-run parser
        // would parse `"07"` as `7` via `after[..len].parse::<u8>()` and accept it as
        // CORE_CERTIFICATE_FAILED_REASON, which is wider than the function's own doc comment
        // promises ("a FIXED set of ... exact textual codes"). A zero-padded code is not one
        // of those exact strings and must be rejected.
        assert_eq!(
            core_exit_error_reason("Error: 07 cert verification failed"),
            None
        );
        assert_eq!(core_exit_error_reason("Error: 05 auth failed"), None);
        // "0" alone (not zero-padded, not a known code) still falls through to None via the
        // match's `_` arm, unaffected by this guard.
        assert_eq!(core_exit_error_reason("Error: 0 generic"), None);
    }

    #[test]
    fn auth_marker_error_carries_no_secret() {
        // D-29 / D-10 — the error string emitted for a fatal marker must be a fixed
        // DERIVED phrase, never the raw log line. Even if the offending sidecar line
        // embedded a credential, the message we surface must not contain it.
        let sample_password = "S3cr3tP@ssw0rd";
        let raw_line = format!("ERROR: Authorization Required (password={sample_password})");
        let derived = fatal_marker_error(&raw_line).expect("auth marker should match");
        // The derived message must not leak the password, nor any unusual char from it.
        assert!(!derived.contains(sample_password));
        for ch in sample_password
            .chars()
            .filter(|c| !c.is_ascii_alphabetic() || c.is_ascii_uppercase())
        {
            assert!(
                !derived.contains(ch),
                "derived message leaked char {ch:?} from the secret"
            );
        }
        // And it must not be the raw line.
        assert_ne!(derived, raw_line.as_str());
    }

    // ─── Phase 2 Plan 05 (D-08/D-09/D-11): lifecycle marker secret-safety ───
    //
    // Every NEW lifecycle marker is a FIXED/derived phrase routed through
    // logging::sanitize() (or built only from compile-time text + a non-secret
    // PID) so a credential or raw config text can NEVER reach the vpn-log channel
    // (D-29 / CR-01 / Pitfall 6). These spy-tests construct each marker from a
    // credential-shaped / config-path input and assert the secret never appears —
    // the same precedent as auth_marker_error_carries_no_secret above.

    /// A password-shaped sample reused across the marker spy-tests.
    const SAMPLE_SECRET: &str = "S3cr3tP@ssw0rd";

    /// Assert a marker string carries none of the secret (nor its unusual chars).
    fn assert_no_secret(marker: &str, secret: &str) {
        assert!(
            !marker.contains(secret),
            "marker leaked the secret: {marker:?}"
        );
        for ch in secret
            .chars()
            .filter(|c| !c.is_ascii_alphabetic() || c.is_ascii_uppercase())
        {
            assert!(
                !marker.contains(ch),
                "marker {marker:?} leaked char {ch:?} from the secret"
            );
        }
    }

    #[test]
    fn connect_start_marker_carries_no_secret() {
        // The connect-start marker is a FIXED phrase — it must not embed the
        // config path contents or any credential, even if those were in scope.
        let marker = connect_start_marker();
        assert_no_secret(marker, SAMPLE_SECRET);
        // Sanitizing a fixed ASCII phrase is a no-op (idempotent) — proves it
        // carries nothing the sanitizer would have to redact.
        assert_eq!(crate::logging::sanitize(marker), marker);
        // NIT-5 (16-12): strengthen the trivial `!is_empty()` into a meaningful
        // assertion on the actual marker content — the [vpn] prefix + the fixed
        // phrase — so a future edit that empties or mangles the marker is caught.
        assert_eq!(marker, "[vpn] connect start");
    }

    #[test]
    fn spawn_marker_logs_pid_not_config() {
        // The spawn marker includes the numeric PID (non-secret — A2) but NEVER
        // the config path contents or a TOML field value. Build it with a PID and
        // assert a config-path-shaped secret can't appear.
        let marker = spawn_pid_marker(4242);
        assert!(marker.contains("4242"), "PID must be present (non-secret)");
        // A config path / credential never reaches the marker — it is built only
        // from the constant phrase + the PID.
        let leaky_path = format!("C:/configs/{SAMPLE_SECRET}/wg.conf");
        assert_no_secret(&marker, SAMPLE_SECRET);
        assert!(!marker.contains(&leaky_path));
        // Sanitize is a no-op on the fixed-phrase + PID marker.
        assert_eq!(crate::logging::sanitize(&marker), marker);
    }

    #[test]
    fn handshake_marker_is_fixed_phrase() {
        let marker = handshake_marker();
        assert_no_secret(marker, SAMPLE_SECRET);
        assert_eq!(crate::logging::sanitize(marker), marker);
        // NIT-5 (16-12): assert the actual phrase, not just non-empty.
        assert_eq!(marker, "[vpn] handshake complete - connection up");
    }

    #[test]
    fn drop_detected_marker_is_fixed_phrase() {
        let marker = drop_detected_marker();
        assert_no_secret(marker, SAMPLE_SECRET);
        assert_eq!(crate::logging::sanitize(marker), marker);
        // NIT-5 (16-12): assert the actual phrase, not just non-empty.
        assert_eq!(marker, "[vpn] connection drop detected");
    }

    #[test]
    fn killed_on_exit_marker_is_fixed_phrase() {
        // The killed-on-exit marker is a fixed phrase with no interpolated secret.
        let marker = killed_on_exit_marker();
        assert_no_secret(marker, SAMPLE_SECRET);
        assert_eq!(crate::logging::sanitize(marker), marker);
        // NIT-5 (16-12): assert the actual phrase, not just non-empty.
        assert_eq!(marker, "[vpn] sidecar killed on exit");
    }

    #[test]
    fn lifecycle_markers_routed_through_sanitize() {
        // D-29 / CR-01: every new lifecycle marker is either a compile-time
        // constant phrase or built from constants + a non-secret PID, so passing
        // it through logging::sanitize() changes nothing (there is nothing to
        // redact). If a future edit interpolated a credential / config path /
        // bare IP into a marker, sanitize() would alter it and this test would
        // fail — locking the "no secret can reach the channel" invariant.
        // PID 1245 shares no digit with SAMPLE_SECRET (S3cr3tP@ssw0rd → 3, 0) so
        // the char-level secret check below is a true negative, not a digit clash.
        let markers = [
            connect_start_marker().to_string(),
            spawn_pid_marker(1245),
            handshake_marker().to_string(),
            drop_detected_marker().to_string(),
            killed_on_exit_marker().to_string(),
        ];
        for m in markers {
            assert_eq!(
                crate::logging::sanitize(&m),
                m,
                "marker {m:?} contained something the sanitizer redacted — possible secret/IP leak"
            );
            assert_no_secret(&m, SAMPLE_SECRET);
        }
    }

    #[test]
    fn config_parse_error_carries_no_secret() {
        // D-29 / D-10 — the config-parse error path USED to forward a
        // sliced RAW backend message. A malformed config TOML can embed a credential
        // (the sidecar echoes the offending text), so the surfaced message must be a
        // fixed DERIVED phrase that never reproduces the raw line or its secret.
        let sample_password = "S3cr3tP@ssw0rd";
        let raw_line = format!(
            "ERROR: Failed parsing configuration: invalid value for key auth = \"{sample_password}\""
        );
        let derived = config_parse_error(&raw_line).expect("config-parse marker should match");
        // Must not leak the password, nor any unusual char from it.
        assert!(!derived.contains(sample_password));
        for ch in sample_password
            .chars()
            .filter(|c| !c.is_ascii_alphabetic() || c.is_ascii_uppercase())
        {
            assert!(
                !derived.contains(ch),
                "derived message leaked char {ch:?} from the secret"
            );
        }
        // And it must not echo the raw line.
        assert_ne!(derived, raw_line.as_str());
        // A non-matching line returns None (mutually exclusive with fatal markers).
        assert_eq!(config_parse_error("some unrelated info line"), None);
    }

    // ── T-22 B2: honest kill_sidecar — Err when BOTH hard paths fail ─────────
    #[test]
    fn kill_succeeds_when_either_hard_path_works() {
        // The process is dead if EITHER the in-process TerminateProcess OR the
        // out-of-band `taskkill /F` reported success — so kill_sidecar must report
        // success (Ok) in all three of those cases.
        assert!(
            kill_succeeded(true, true),
            "both hard kills succeeded ⇒ success"
        );
        assert!(
            kill_succeeded(true, false),
            "in-process kill succeeded ⇒ success"
        );
        assert!(
            kill_succeeded(false, true),
            "taskkill /F succeeded ⇒ success"
        );
    }

    #[test]
    fn hard_kill_confirmed_only_when_process_is_gone() {
        // 3.2 R-KILL (F13): after the bounded liveness poll, the teardown is confirmed ONLY when the
        // process is provably gone — end_now/taskkill merely INITIATE termination, so a
        // "reported success" is not proof and disconnect must not complete while the .exe lingers.
        assert!(
            hard_kill_confirmed(false),
            "process gone after poll ⇒ confirmed teardown"
        );
        assert!(
            !hard_kill_confirmed(true),
            "still alive after poll ⇒ NOT confirmed (F13 race)"
        );
    }

    // ── 3.8 F-3: traffic-readiness budget stays under the connect-timeout watchdog ──

    #[test]
    fn the_dns_notice_is_raised_only_when_the_probe_passed_and_no_name_answered() {
        assert!(
            !gate_raises_dns_notice(true, Some(true)),
            "names answered: plain green"
        );
        assert!(
            gate_raises_dns_notice(true, Some(false)),
            "probe ok, names silent: notice"
        );
        assert!(
            !gate_raises_dns_notice(false, None),
            "a cap fallback says nothing about names"
        );
        assert!(!gate_raises_dns_notice(false, Some(false)));
    }

    /// A server that took the connection was reached over the internet, whatever the look at the PC's
    /// own network said before the connect.
    #[test]
    fn a_silent_server_is_never_told_as_no_internet() {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        let production = source.split("\n#[cfg(test)]\nmod ").next().unwrap();
        let verdicts: Vec<_> = production
            .split("crate::lifecycle::never_connected_exit_reason(")
            .skip(1)
            .collect();
        assert_eq!(verdicts.len(), 1);
        let asked = verdicts[0].split(") {").next().unwrap();
        assert!(asked.contains("preflight_offline && !server_is_silent,"));
    }

    /// CONN-DNS-03: Windows is told once, when the tunnel adapter has its DNS servers, and that is
    /// before any name is asked for.
    #[test]
    fn windows_is_told_about_the_tunnel_dns_once_the_tunnel_is_ready() {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        let production = source.split("\n#[cfg(test)]\nmod ").next().unwrap();
        assert_eq!(
            production
                .matches("crate::dns_client::tell_dns_client()")
                .count(),
            1
        );
        let edge = production
            .find("if !had_listener && readiness.tun_listener_ready {")
            .expect("the tunnel-ready edge");
        let told = production
            .find("crate::dns_client::tell_dns_client()")
            .expect("the signal");
        let gate = production
            .find("let probe_ok = dns_probe(probe_budget).await;")
            .expect("the gate");
        assert!(edge < told && told < gate);
    }

    #[test]
    fn the_gate_waits_for_names_after_the_probe_and_never_acts_on_the_session_when_they_are_silent()
    {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        let gate = source
            .find("let probe_ok = dns_probe(probe_budget).await;")
            .expect("the gate");
        let names = gate
            + source[gate..]
                .find("crate::name_check::names_at_the_gate(")
                .expect("the name check");
        let emit = gate
            + source[gate..]
                .find("emit_connected(&app_clone, &t);")
                .expect("the emit");
        let notice = gate
            + source[gate..]
                .find("crate::name_check::raise_notice(")
                .expect("the notice");
        assert!(
            gate < names && names < emit,
            "names are checked before green"
        );
        assert!(
            emit < notice,
            "the notice follows the emit: Connected is never withheld"
        );
        // CONN-DNS-04: after the emit the status no longer says that this was the first connect.
        let restarted = gate
            + source[gate..]
                .find("commands::vpn::restarted_for_silent_names(")
                .expect("the question about the restart");
        assert!(names < restarted && restarted < emit);
        let call: String = source[notice..notice + 300].split_whitespace().collect();
        assert!(call.contains("names.adguard,restarted"), "{call}");
        // T-38-72: the silent-names branch only logs and raises the notice; the gate body never
        // starts a disconnect, a reconnect or a failover
        let body = &source[gate..notice + 200];
        for forbidden in [
            "vpn_disconnect(",
            "kill_sidecar(",
            "start_reconnect",
            "failover",
        ] {
            assert!(
                !body.contains(forbidden),
                "the gate must not call {forbidden}"
            );
        }
    }

    /// Without an answer through the VPN green is never plain: the walk goes on, or a notice says so.
    #[test]
    fn a_gate_without_an_answer_passes_the_server_over_or_raises_the_notice() {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        let gate = source
            .find("let probe_ok = dns_probe(probe_budget).await;")
            .expect("the gate");
        let at = |needle: &str| {
            gate + source[gate..]
                .find(needle)
                .unwrap_or_else(|| panic!("`{needle}`"))
        };
        let ours = at("if !may_emit {");
        let passed_over = at("if !probe_ok && crate::connectivity::pass_over_silent_server(");
        let emit = at("emit_connected(&app_clone, &t);");
        let notice = at("crate::name_check::raise_no_answer_notice(");
        assert!(ours < passed_over && passed_over < emit && emit < notice);
        assert!(source[emit..notice].contains("if !probe_ok {"));
        // The gate of a server that the walk has left may not speak for the next one, nor may the
        // gate of a core that has ended.
        assert!(source[gate..ours].contains("gate_speaks_for_the_core(my_pid, core, "));
        assert!(gate_speaks_for_the_core(7, Some(7), |_| false));
        assert!(!gate_speaks_for_the_core(7, Some(8), |_| true));
        assert!(gate_speaks_for_the_core(7, None, |pid| pid == 7));
        assert!(!gate_speaks_for_the_core(7, None, |_| false));
        let probe = &source[source.find("async fn dns_probe(").expect("the loop")..];
        let probe = &probe[..probe.find("\n}\n").expect("its end")];
        assert!(probe.contains("crate::connectivity::probe_gate_once(attempt_timeout)"));
    }

    #[test]
    fn traffic_readiness_budget_stays_under_watchdog() {
        use std::time::Duration;
        // Early handshake (the common case): the full cap fits under the watchdog, so the budget
        // is the cap unchanged — http3 warmup still gets its ~45s.
        assert_eq!(
            traffic_readiness_budget(Duration::ZERO),
            TRAFFIC_READINESS_CAP
        );
        assert_eq!(
            traffic_readiness_budget(Duration::from_secs(3)),
            TRAFFIC_READINESS_CAP,
            "a 3s handshake still leaves room for the full cap (60-3-5=52 > 45)"
        );
        // Late handshake: the budget SHRINKS so the fallback emit still precedes the 60s deadline.
        assert_eq!(
            traffic_readiness_budget(Duration::from_secs(20)),
            Duration::from_secs(35),
            "handshake at T+20 ⇒ 60-20-5 = 35s budget (< cap), fallback lands at T+55 < T+60"
        );
        // The core invariant (this is what F-3 fixes): for ANY handshake time, the fallback emit
        // (handshake + budget) always lands at least the margin before the watchdog deadline.
        for e_secs in [0u64, 1, 5, 10, 15, 20, 30, 45, 55, 60, 90] {
            let e = Duration::from_secs(e_secs);
            let emit_at = e + traffic_readiness_budget(e);
            assert!(
                emit_at + TRAFFIC_READINESS_WATCHDOG_MARGIN <= crate::lifecycle::CONNECT_TIMEOUT
                    || traffic_readiness_budget(e) == Duration::ZERO,
                "handshake at {e_secs}s: emit_at {emit_at:?} must precede watchdog by the margin"
            );
        }
    }

    // ── AUDIT-2026-06-11 #1: DNS-probe staleness gate ────────────────────────

    #[test]
    fn probe_emit_allowed_only_for_live_in_progress_session() {
        // Happy path: nothing changed during the ≤10s probe window — same
        // generation, no cancel, status still Connecting (first connect) or
        // Reconnecting (supervisor respawn). The probe may emit Connected.
        assert!(probe_task_may_emit(
            false,
            false,
            7,
            7,
            VpnStatus::Connecting
        ));
        assert!(probe_task_may_emit(
            false,
            false,
            7,
            7,
            VpnStatus::Reconnecting
        ));
    }

    #[test]
    fn probe_emit_suppressed_on_any_staleness_signal() {
        // Cancel IN FLIGHT (transient flag): the user pressed «Отмена» while the
        // probe was still running.
        assert!(!probe_task_may_emit(
            true,
            false,
            7,
            7,
            VpnStatus::Connecting
        ));
        // COMPLETED cancel: the transient flag was reset at the end of
        // vpn_disconnect (WR-01), but the durable T-31 intent persists until the
        // next connect — the audit #1 primary scenario (probe resolves via the
        // restored system DNS and would flip Disconnected back to Connected).
        assert!(!probe_task_may_emit(
            false,
            true,
            7,
            7,
            VpnStatus::Disconnected
        ));
        // A newer connect/disconnect advanced the generation — stale actor.
        assert!(!probe_task_may_emit(
            false,
            false,
            7,
            8,
            VpnStatus::Connecting
        ));
        // Terminal Error (connect-timeout) does NOT bump the generation — the
        // in-progress status check is what protects it (audit #1 scenario B:
        // handshake at ~T+55s, watchdog kills at T+60s, probe fires at ~T+62s).
        assert!(!probe_task_may_emit(false, false, 7, 7, VpnStatus::Error));
        // Disconnected with no flags set must still suppress — only an
        // in-progress connect state may be promoted to Connected.
        assert!(!probe_task_may_emit(
            false,
            false,
            7,
            7,
            VpnStatus::Disconnected
        ));
        // Recovering / already-Connected are owned by the monitor; not ours.
        assert!(!probe_task_may_emit(
            false,
            false,
            7,
            7,
            VpnStatus::Recovering
        ));
        assert!(!probe_task_may_emit(
            false,
            false,
            7,
            7,
            VpnStatus::Connected
        ));
    }

    // ── AUDIT-2026-06-11 #4: Terminated-arm identity gate ───────────────────

    #[test]
    fn terminated_arm_acts_on_own_or_empty_slot() {
        // Slot still holds OUR child (unexpected crash / sidecar self-exit) → the
        // arm must act: clear the slot, classify the exit, write the status.
        assert!(terminated_arm_owns_state(1111, Some(1111)));
        // Slot already EMPTY: vpn_disconnect / respawn_sidecar took the child out
        // before killing it — the legitimate intentional-disconnect and
        // error-preservation paths must keep running.
        assert!(terminated_arm_owns_state(1111, None));
    }

    #[test]
    fn terminated_arm_skips_when_a_newer_child_is_stored() {
        // A LATE Terminated from an OLD child while the slot holds the NEW
        // session's child: clearing the slot would drop the new child's
        // KILL_ON_JOB_CLOSE handle (OS kills the fresh sidecar) and the trailing
        // status write would clobber the new session — must NOT act.
        assert!(!terminated_arm_owns_state(1111, Some(2222)));
    }

    #[test]
    fn pid_file_removed_only_when_it_records_our_pid() {
        // save_sidecar_pid writes bare digits; tolerate surrounding whitespace.
        assert!(pid_file_records_pid("1111", 1111));
        assert!(pid_file_records_pid(" 1111\r\n", 1111));
        // The respawn already saved the NEW child's pid → the old child's late
        // Terminated must keep its hands off the file.
        assert!(!pid_file_records_pid("2222", 1111));
        // Unreadable / corrupt contents ⇒ identity unproven ⇒ do not delete.
        assert!(!pid_file_records_pid("", 1111));
        assert!(!pid_file_records_pid("not-a-pid", 1111));
    }

    #[test]
    fn kill_fails_only_when_both_hard_paths_fail() {
        // T-22 B2 / deferred IN-02: the ONLY failure case is BOTH hard paths failing —
        // there the sidecar may still be alive holding the fail-closed killswitch, so
        // kill_sidecar must report FAILURE (the old code swallowed this as Ok(())). The
        // graceful attempt's outcome does NOT enter this decision: it is purely about
        // whether the guaranteed hard fallback actually killed the process.
        assert!(
            !kill_succeeded(false, false),
            "both hard kill AND taskkill failed ⇒ kill_sidecar must surface an error (no silent Ok)",
        );
    }

    // -- G-36-2: the core's own recovery lines --

    fn raise_state_line(state: &str) -> String {
        format!("01.01.2030 10:00:00.100000 INFO  [4242] VPNCORE raise_state: [0] {state}")
    }

    #[test]
    fn the_recovery_states_of_the_core_are_read_from_the_last_token() {
        assert_eq!(
            core_state_of(&raise_state_line("VPN_SS_WAITING_RECOVERY")),
            Some(CoreState::Recovering)
        );
        assert_eq!(
            core_state_of(&raise_state_line("VPN_SS_RECOVERING")),
            Some(CoreState::Recovering)
        );
        assert_eq!(
            core_state_of(&raise_state_line("VPN_SS_CONNECTED")),
            Some(CoreState::Connected)
        );
        // a carriage return or trailing blanks never hide the token
        assert_eq!(
            core_state_of(&format!("{}\r\n", raise_state_line("VPN_SS_RECOVERING"))),
            Some(CoreState::Recovering)
        );
    }

    #[test]
    fn other_states_and_other_lines_are_not_a_core_state() {
        // exact token match: CONNECTING is not CONNECTED, DISCONNECTED is neither
        for state in [
            "VPN_SS_CONNECTING",
            "VPN_SS_DISCONNECTED",
            "VPN_SS_LISTENING",
            "VPN_SS_RECOVERINGX",
        ] {
            assert_eq!(core_state_of(&raise_state_line(state)), None, "{state}");
        }
        // a line that only mentions a state elsewhere
        assert_eq!(
            core_state_of("01.01.2030 10:00:00.100000 INFO  [4242] VPNCORE vpn_connect: [0] VPN_SS_RECOVERING"),
            None
        );
        assert_eq!(
            core_state_of(
                "01.01.2030 10:00:00.100000 ERROR [4242] some other module saw VPN_SS_RECOVERING"
            ),
            None
        );
        // the tag with the token in the middle of the line
        assert_eq!(
            core_state_of(&format!(
                "{} later words",
                raise_state_line("VPN_SS_RECOVERING")
            )),
            None
        );
        assert_eq!(core_state_of(""), None);
    }

    // -- CORE-H3-01: the protocol events of the core reader --

    fn http3_context() -> crate::session_override::SessionContext {
        use crate::session_override::{ProfileProtocol, ProfileValues, SessionFacts};
        let mut ctx = crate::session_override::SessionContext::default();
        crate::session_override::record_spawn(
            &mut ctx,
            Some(SessionFacts {
                profile: ProfileValues {
                    killswitch: false,
                    lan_allowed: true,
                    protocol: ProfileProtocol::Http3,
                },
                killswitch: false,
                protocol: ProfileProtocol::Http3,
                lan_allowed: true,
                ipv6_routed: false,
                has_dns_upstreams: false,
                change_system_dns: true,
                killswitch_forced: false,
            }),
        );
        ctx
    }

    /// Feed core lines the way the reader does: the state lines through `core_state_of`, the
    /// endpoint choice through `is_endpoint_chosen_line`.
    fn replay_protocol_events(ctx: &mut crate::session_override::SessionContext, lines: &[String]) {
        use crate::session_override::{note_core_protocol_event, CoreProtocolEvent};
        for line in lines {
            if let Some(state) = core_state_of(line) {
                let event = match state {
                    CoreState::Recovering => CoreProtocolEvent::RecoveryStarted,
                    CoreState::Connected => CoreProtocolEvent::Connected,
                };
                note_core_protocol_event(ctx, event);
            } else if is_endpoint_chosen_line(line) {
                note_core_protocol_event(ctx, CoreProtocolEvent::EndpointChosen);
            }
        }
    }

    // The texts are the ones `core/src/vpn_fsm.cpp` logs: `raise_state` and `pinger_handler`
    // ("Using endpoint: {}, relay={}, ping={}ms") through `log_vpn`.
    const USING_ENDPOINT_LINE: &str = "01.01.2030 10:00:00.200000 INFO  [4242] VPNCORE pinger_handler: [0] Using endpoint: name=vpn.example.com, address=192.0.2.10:443, relay=none, ping=95ms";

    #[test]
    fn a_first_connect_replayed_from_core_lines_leaves_the_session_on_http3() {
        let mut ctx = http3_context();
        replay_protocol_events(
            &mut ctx,
            &[
                USING_ENDPOINT_LINE.to_string(),
                raise_state_line("VPN_SS_CONNECTED"),
            ],
        );
        assert!(!ctx.core_runs_http2_after_recovery);
    }

    #[test]
    fn a_recovery_without_a_new_ping_replayed_from_core_lines_marks_the_session_http2() {
        let mut ctx = http3_context();
        replay_protocol_events(
            &mut ctx,
            &[
                USING_ENDPOINT_LINE.to_string(),
                raise_state_line("VPN_SS_CONNECTED"),
                raise_state_line("VPN_SS_WAITING_RECOVERY"),
                raise_state_line("VPN_SS_RECOVERING"),
                raise_state_line("VPN_SS_CONNECTED"),
            ],
        );
        assert!(ctx.core_runs_http2_after_recovery);
    }

    #[test]
    fn a_recovery_that_pings_again_replayed_from_core_lines_keeps_http3() {
        let mut ctx = http3_context();
        replay_protocol_events(
            &mut ctx,
            &[
                raise_state_line("VPN_SS_CONNECTED"),
                raise_state_line("VPN_SS_RECOVERING"),
                USING_ENDPOINT_LINE.to_string(),
                raise_state_line("VPN_SS_CONNECTED"),
            ],
        );
        assert!(!ctx.core_runs_http2_after_recovery);
    }

    #[test]
    fn the_reader_feeds_the_protocol_events_of_the_current_core_only() {
        let src = production_source();

        // The recovery start is fed before the HTTP/3-only early return, the CONNECTED event next
        // to the stamp it already clears.
        let state_fn = span_between(&src, "fn observe_core_state(", "\n}\n");
        let started = state_fn
            .find("CoreProtocolEvent::RecoveryStarted")
            .expect("observe_core_state lost the recovery-start event");
        let early_return = state_fn
            .find("let http3 =")
            .expect("observe_core_state lost the HTTP/3 check");
        assert!(
            started < early_return,
            "the recovery start must be fed before the HTTP/3 check"
        );
        let connected = state_fn
            .find("CoreProtocolEvent::Connected")
            .expect("observe_core_state lost the connected event");
        let cleared = state_fn
            .find("note_core_connected(&mut ctx)")
            .expect("observe_core_state lost the recovery-stamp clear");
        assert!(
            connected.abs_diff(cleared) < 400,
            "the connected event sits next to the stamp clear"
        );
        // Owner UAT 2026-10-28: a recovery that switches the protocol keeps the status, so the
        // window hears about it from its own event, sent after the session lock is released.
        let changed = state_fn
            .find("notify_session_overrides_changed(app)")
            .expect("observe_core_state no longer tells the window the protocol changed");
        let unlocked = state_fn[connected..]
            .find("drop(ctx);")
            .map(|at| connected + at)
            .expect("the connected arm releases the session lock");
        assert!(
            connected < unlocked && unlocked < changed,
            "the window is told after the lock is released"
        );
        // The desktop plate of the switch goes out once, when the mark turns on, outside the lock.
        let plate = state_fn
            .find("notify::fire_http2_switch_plate(app)")
            .expect("observe_core_state no longer fires the HTTP/2 switch plate");
        let marked_branch = state_fn[unlocked..]
            .find("if marked {")
            .map(|at| unlocked + at)
            .expect("the plate sits in the branch where the mark turned on");
        assert!(
            unlocked < marked_branch && marked_branch < plate,
            "the plate fires in the marked branch, after the lock is released"
        );
        assert!(
            state_fn.contains("is_current_generation(") && state_fn.contains("pid != my_pid"),
            "the state lines are gated by generation and pid"
        );

        // The endpoint choice is fed under the contact record's own gate: same pid, current
        // generation.
        let markers = span_between(&src, "async fn check_sidecar_markers(", "\n}\n");
        let chosen = markers
            .find("CoreProtocolEvent::EndpointChosen")
            .expect("check_sidecar_markers lost the endpoint-choice event");
        let before = &markers[..chosen];
        assert!(
            before.contains("is_current_generation(")
                && before.contains("contact.pid == Some(my_pid)"),
            "the endpoint-choice event must be gated by generation and pid before it is fed"
        );
    }

    // ── 37.2-10 DET-05 / DD-11: the stop timeline ──

    #[test]
    fn only_a_raise_state_line_ending_in_disconnected_counts() {
        assert!(is_disconnected_line(
            "2026-11-04 15:13:02 INFO  [62004] VPNCORE raise_state: [0] VPN_SS_DISCONNECTED"
        ));
        assert!(!is_disconnected_line(
            "2026-11-04 15:13:02 INFO  [62004] VPNCORE raise_state: [0] VPN_SS_DISCONNECTING"
        ));
        assert!(!is_disconnected_line(
            "2026-11-04 15:13:02 WARN  [62004] other: saw VPN_SS_DISCONNECTED in the text now"
        ));
        assert!(!is_disconnected_line("VPN_SS_DISCONNECTED"));
    }

    #[test]
    fn disconnected_is_recorded_by_pid_and_a_newer_pid_replaces_the_slot() {
        // Pids unlikely to collide with another test's use of the shared slot.
        let t = Instant::now();
        note_core_disconnected(4_000_001, t);
        assert_eq!(disconnected_at(4_000_001), Some(t));
        assert_eq!(disconnected_at(4_000_002), None);
        let t2 = Instant::now();
        note_core_disconnected(4_000_002, t2);
        assert_eq!(disconnected_at(4_000_002), Some(t2));
        assert_eq!(disconnected_at(4_000_001), None);
    }

    #[test]
    fn the_stop_line_names_every_stage_and_marks_a_missing_one() {
        let hard = StopTimes {
            disconnected: Some(std::time::Duration::from_millis(1200)),
            adapter_gone: None,
            exit: Some(std::time::Duration::from_millis(5000)),
            hard: true,
        };
        assert_eq!(
            stop_line(&hard),
            "[vpn] core stop: ctrl-c to disconnected 1200 ms, to adapter-gone not seen, to exit 5000 ms, hard"
        );
        let graceful = StopTimes {
            disconnected: None,
            adapter_gone: Some(std::time::Duration::from_millis(800)),
            exit: Some(std::time::Duration::from_millis(900)),
            hard: false,
        };
        assert_eq!(
            stop_line(&graceful),
            "[vpn] core stop: ctrl-c to disconnected not seen, to adapter-gone 800 ms, to exit 900 ms, graceful"
        );
        let unconfirmed = StopTimes {
            disconnected: None,
            adapter_gone: None,
            exit: None,
            hard: true,
        };
        assert!(stop_line(&unconfirmed).contains("to exit not seen, hard"));
    }

    #[test]
    fn the_reader_records_disconnected_before_the_generation_gate_and_outside_it() {
        let src = production_source();
        let reader = src
            .find("let mut teardown = TeardownFold::new();")
            .expect("the reader loop moved");
        let loop_src = &src[reader..];
        let note = loop_src
            .find("note_core_disconnected(")
            .expect("the reader no longer records VPN_SS_DISCONNECTED by pid");
        let markers = loop_src
            .find("check_sidecar_markers(")
            .expect("the reader no longer feeds the markers");
        assert!(
            note < markers,
            "the record must precede check_sidecar_markers: it returns early on a user disconnect"
        );
        let state_fn = span_between(&src, "fn observe_core_state(", "\n}\n");
        assert!(
            !state_fn.contains("note_core_disconnected")
                && !state_fn.contains("STATE_DISCONNECTED"),
            "DISCONNECTED never goes through observe_core_state (DD-11)"
        );
        assert!(
            core_state_of("VPNCORE raise_state: [0] VPN_SS_DISCONNECTED").is_none(),
            "core_state_of must keep ignoring DISCONNECTED"
        );
    }

    #[test]
    fn kill_sidecar_writes_the_stop_line_on_every_return_after_the_request() {
        let src = production_source();
        let body = span_between(&src, "pub async fn kill_sidecar(", "\n}\n");
        let writes = body.matches("log_stop_line(").count();
        assert!(
            writes >= 3,
            "graceful, hard-kill confirmed and hard-kill unconfirmed each write the line, found {writes}"
        );
        let helper = span_between(&src, "fn log_stop_line(", "\n}\n");
        assert!(helper.contains("stop_line(&"));
        assert!(helper.contains("disconnected_at(pid)"));
        assert!(src.contains("const GRACEFUL_SHUTDOWN_TIMEOUT_MS: u64 = 5000;"));
    }

    // ── 37.2-10 DET-05 / Pitfall 9: the early end of the graceful wait ──

    #[test]
    fn the_wait_ends_early_only_after_the_adapter_has_been_gone_for_the_grace() {
        let ms = std::time::Duration::from_millis;
        assert!(!early_end_due(None));
        assert!(!early_end_due(Some(ms(0))));
        assert!(!early_end_due(Some(ms(400))));
        assert!(early_end_due(Some(ms(ADAPTER_GONE_EXIT_GRACE_MS))));
        assert!(early_end_due(Some(ms(4000))));
        assert_eq!(ADAPTER_GONE_EXIT_GRACE_MS, 500);
    }

    #[test]
    fn an_empty_adapter_list_is_a_failed_read_not_a_gone_adapter() {
        assert_eq!(own_adapter_from_flags(&[]), OwnAdapter::Unknown);
        assert_eq!(own_adapter_from_flags(&[false, false]), OwnAdapter::Absent);
        assert_eq!(own_adapter_from_flags(&[false, true]), OwnAdapter::Present);
    }

    #[test]
    fn the_adapter_watch_needs_the_adapter_seen_first_and_forgets_a_failed_read() {
        let t0 = Instant::now();
        let later = |ms| t0 + std::time::Duration::from_millis(ms);
        // Never seen present: an absent adapter is nothing to wait for (status quo wait).
        let mut w = AdapterWatch::new();
        w.observe(OwnAdapter::Absent, t0);
        assert_eq!(w.gone_at(), None);
        // Seen, then gone: the first absent tick is the adapter-gone time and later ticks keep it.
        let mut w = AdapterWatch::new();
        w.observe(OwnAdapter::Present, t0);
        w.observe(OwnAdapter::Absent, later(300));
        w.observe(OwnAdapter::Absent, later(400));
        assert_eq!(w.gone_at(), Some(later(300)));
        assert_eq!(
            w.gone_for(later(800)),
            Some(std::time::Duration::from_millis(500))
        );
        // A failed read counts as «adapter present» and restarts the grace.
        w.observe(OwnAdapter::Unknown, later(500));
        assert_eq!(w.gone_at(), None);
        w.observe(OwnAdapter::Absent, later(600));
        assert_eq!(w.gone_at(), Some(later(600)));
    }

    #[test]
    fn the_stop_reason_names_who_stopped_the_core() {
        assert_eq!(stop_reason(true, false), "app-restart");
        assert_eq!(stop_reason(false, true), "user");
        assert_eq!(stop_reason(false, false), "unexpected");
        assert_eq!(
            stop_reason(true, true),
            "user",
            "a user disconnect also runs a stop; the user's intent wins"
        );
    }

    #[test]
    fn the_wait_loop_ends_early_only_on_the_adapter_signal_and_the_hard_kill_follows() {
        let src = production_source();
        let body = span_between(&src, "pub async fn kill_sidecar(", "\n}\n");
        let wait_start = body
            .find("while requested && waited_ms < GRACEFUL_SHUTDOWN_TIMEOUT_MS")
            .expect("the graceful wait loop moved");
        let hard = body
            .find(".end_now()")
            .expect("the hard-kill fallback moved");
        let wait = &body[wait_start..hard];
        assert!(wait.contains("spawn_blocking(read_own_adapter)"));
        let read = span_between(
            &src,
            "fn read_own_adapter(",
            "
}
",
        );
        assert!(read.contains("net_egress::enumerate_adapters()"));
        assert!(read.contains("is_own_tunnel()"));
        assert!(wait.contains("early_end_due("));
        assert!(
            !wait.contains("disconnected_at(") && !wait.contains("STATE_DISCONNECTED"),
            "VPN_SS_DISCONNECTED alone never shortens the wait (CONTEXT DET-05)"
        );
        let after = &body[hard..];
        assert!(after.contains("taskkill"));
        assert!(after.contains("HARD_KILL_CONFIRM_TIMEOUT_MS"));
        assert!(
            body.contains("closed its adapter but did not exit within")
                && body.contains("hard kill after cleanup (DET-05)"),
            "the early end writes its one fixed line"
        );
        assert!(src.contains("const GRACEFUL_SHUTDOWN_TIMEOUT_MS: u64 = 5000;"));
        assert!(src.contains("const HARD_KILL_CONFIRM_TIMEOUT_MS: u64 = 5000;"));
        assert!(body.contains("CoreStopInFlight::begin()"));
    }

    #[test]
    fn the_terminated_line_names_the_stop_not_the_old_intentional_flag() {
        let src = production_source();
        assert!(
            !src.contains("intentional={was_intentional}"),
            "«intentional=false» on an app-initiated stop was misleading (FINDINGS)"
        );
        let terminated = span_between(
            &src,
            "CommandEvent::Terminated(payload) => {",
            "\n                }\n",
        );
        let read = terminated
            .find("STOPPING_PID.load(")
            .expect("the stop-in-flight state is read in the Terminated arm");
        let clear = terminated
            .find("STOPPING_PID.compare_exchange(")
            .expect("the Terminated arm clears the stopping pid");
        assert!(read < clear, "read the stopping pid before it is cleared");
        assert!(terminated.contains("stop_reason("));
        assert!(terminated.contains("stop={stop}"));
    }
}

#[cfg(test)]
mod drop_summary_stamp_tests {
    #[test]
    fn the_connected_edge_stamps_the_session_start_for_the_drop_summary() {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        let head = format!("{} {}(", "fn", "emit_connected");
        let from_head = source
            .split(head.as_str())
            .nth(1)
            .expect("emit_connected exists");
        let body = &from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())];
        assert!(
            body.contains("note_session_connected("),
            "the Connected edge records when the session began (D-07)"
        );
    }
}

#[cfg(test)]
mod core_moved_line_tests {
    #[test]
    fn the_connected_arm_measures_http3_before_it_starts_the_new_phase_and_logs_its_lifetime() {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        let head = format!("{} {}(", "fn", "observe_core_state");
        let from_head = source
            .split(head.as_str())
            .nth(1)
            .expect("observe_core_state exists");
        let arm = &from_head[from_head
            .find("CoreState::Connected =>")
            .expect("the Connected arm")..];
        let arm = &arm[..arm.find("CoreState::Recovering =>").expect("the next arm")];
        let lived = arm
            .find("session_secs_at(")
            .expect("the HTTP/3 lifetime is read from the phase clock");
        let phase = arm
            .find("note_protocol_phase(")
            .expect("a new protocol phase starts at the mark");
        assert!(
            lived < phase,
            "the lifetime is read before the clock restarts"
        );
        assert!(arm.contains("log_core_moved_to_http2("), "{arm}");
        // D-21: one line per end. With a self-recovery closing on the same line, the move is told
        // in its drop summary and the separate move line is not written.
        let only_alone = arm
            .find("if recovered.is_none() {")
            .expect("the move line is written only without a recovery summary");
        assert!(
            only_alone < arm.find("log_core_moved_to_http2(").unwrap(),
            "{arm}"
        );
        let record = &arm[arm
            .find("record_drop_draft(")
            .expect("the recovery is recorded")..];
        let record = &record[..record.find(");").expect("the call ends")];
        assert!(
            record.trim_end().ends_with("marked,"),
            "the summary is told about the move: {record}"
        );
        let helper = from_head
            .split(format!("{} {}(", "fn", "log_core_moved_to_http2").as_str())
            .nth(1)
            .expect("the line helper exists");
        let helper = &helper[..helper.find("\n}\n").unwrap_or(helper.len())];
        assert!(helper.contains("core_moved_to_http2_line("), "{helper}");
        assert!(
            !arm.contains("log_core_runs_http2()"),
            "the old fixed phrase is replaced by the lifetime line"
        );
    }
}

#[cfg(test)]
mod drop_summary_core_exit_tests {
    #[test]
    fn an_unexpected_exit_handed_to_the_supervisor_opens_a_core_exited_draft() {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        let call = source
            .find("crate::connectivity::start_reconnect_supervisor(")
            .expect("the Terminated arm hands off to the supervisor");
        let before = &source[..call];
        let open = before
            .rfind("crate::connectivity::open_drop_draft(")
            .expect("the arm opens a draft before the hand-off");
        assert!(
            call - open < 600,
            "the draft opens right before the supervisor starts"
        );
        let args = &source[open..call];
        assert!(args.contains("DropCause::CoreExited"), "{args}");
    }
}

#[cfg(test)]
mod self_recovery_source_tests {
    fn state_fn() -> String {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        let head = format!("{} {}(", "fn", "observe_core_state");
        let from_head = source
            .split(head.as_str())
            .nth(1)
            .expect("observe_core_state exists");
        from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())].to_string()
    }

    #[test]
    fn the_recovery_line_opens_the_self_recovery_draft_for_every_protocol_with_the_guard_dropped() {
        let body = state_fn();
        let arm = &body[body
            .find("CoreState::Recovering => {")
            .expect("the Recovering arm")..];
        let open = arm
            .find("open_self_recovery_draft(app, my_pid)")
            .expect("the Recovering arm opens the self-recovery draft");
        let wake = arm
            .find("wake_monitor_for_core_state()")
            .expect("the Recovering arm still wakes the monitor");
        assert!(open < wake, "the draft opens before the monitor is woken");
        let early = arm.find("return;");
        assert!(
            early.is_none_or(|at| open < at),
            "no early return may skip the draft: HTTP/2 and auto spawns get the summary too"
        );
        let released = arm[..open]
            .rfind("drop(ctx);")
            .expect("the guard is dropped first");
        assert!(
            released < open,
            "the session_context guard is not held across the open"
        );
    }

    /// Owner check V1: the long-recovery clock starts on every protocol (not only HTTP/3), wakes the
    /// monitor, and only the core's own CONNECTED line stops it.
    #[test]
    fn every_recovery_starts_the_long_recovery_clock_and_connected_stops_it() {
        let body = state_fn();
        let connected = &body[body
            .find("CoreState::Connected => {")
            .expect("the Connected arm")
            ..body
                .find("CoreState::Recovering => {")
                .expect("the Recovering arm")];
        assert!(connected.contains("note_core_up(&mut ctx)"), "{connected}");
        let recovering = &body[body
            .find("CoreState::Recovering => {")
            .expect("the Recovering arm")..];
        let down = recovering
            .find("let first_down = crate::session_override::note_core_down(&mut ctx")
            .expect("every protocol stamps the clock");
        let released = recovering.find("drop(ctx);").expect("the guard is dropped");
        assert!(down < released, "stamped under the lock");
        assert!(
            !recovering[..down].contains("http3 &&")
                || recovering[recovering[..down].rfind("let first").unwrap()..down]
                    .contains("note_core_recovering"),
            "the long-recovery stamp is not gated on HTTP/3"
        );
        assert!(
            recovering.contains("} else if first_down {"),
            "the first line of an HTTP/2 episode wakes the monitor too"
        );
    }

    #[test]
    fn the_connected_line_closes_the_draft_of_its_own_core_only() {
        let body = state_fn();
        let arm_start = body
            .find("CoreState::Connected => {")
            .expect("the Connected arm");
        let arm_end = body
            .find("CoreState::Recovering => {")
            .expect("the Recovering arm");
        let arm = &body[arm_start..arm_end];
        let take = arm
            .find("take_self_recovery(&mut ctx, my_pid)")
            .expect("the Connected arm takes its own core's draft");
        let released = arm.find("drop(ctx);").expect("the guard is dropped");
        let record = arm
            .find("record_drop_draft(")
            .expect("the closed draft is recorded");
        assert!(
            take < released && released < record,
            "taken under the lock, recorded after it"
        );
        assert!(
            arm.contains("DropAction::Recovered"),
            "a self-recovery closes as recovered"
        );
        assert!(
            arm.contains("the core recovered by itself - drop summary written (D-07)"),
            "one fixed phrase per closed self-recovery"
        );
    }
}

#[cfg(test)]
mod hold_wiring_tests {
    use super::*;

    fn production() -> String {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        source
            .split("\n#[cfg(test)]")
            .next()
            .unwrap_or("")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn hold_wiring_block_marker_matches_the_core_line() {
        let core = include_str!("../../../net/src/os_tunnel_win.cpp");
        assert!(
            core.contains(&format!("infolog(logger, \"{KILL_SWITCH_BLOCK_MARKER}\")")),
            "the marker is the text the core logs when its block is installed"
        );
    }

    #[test]
    fn hold_wiring_should_raise_held() {
        for bits in 0u8..8 {
            let (a, b, c) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
            assert_eq!(should_raise_held(a, b, c), a && b && c, "{a} {b} {c}");
        }
    }

    #[test]
    fn hold_wiring_recovery_writes_connected_before_releasing_held() {
        let text = production();
        let from = text.find("fn emit_connected(").expect("emit_connected");
        let body = &text[from..];
        let body = &body[..body.find("\n}\n").expect("end of emit_connected")];
        let connected = body
            .find("set_vpn_status(app, &state, VpnStatus::Connected, None)")
            .expect("the Connected write");
        let release = body.find("set_held(app, false)").expect("the release");
        assert!(connected < release, "K4: Connected first, then held clears");
    }
}

#[cfg(test)]
mod hold_wiring_arm_tests {
    use super::*;
    use crate::kill_switch_hold::HoldDecision;
    use std::time::Duration;

    fn production() -> String {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        source
            .split("\n#[cfg(test)]")
            .next()
            .unwrap_or("")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn hold_wiring_terminated_arm_checks_the_hold_core_before_classifying() {
        let text = production();
        let gate = text
            .find("terminated_arm_may_write_status(")
            .expect("the ownership gate");
        let hold = text
            .find("GiveUpPath::SidecarTerminated")
            .expect("the hold check");
        let supervisor = text
            .find("let supervisor_live = state_opt")
            .expect("the supervisor check");
        let classify = text
            .find("never_connected_exit_reason(")
            .expect("the never-connected classification");
        assert!(gate < hold && hold < supervisor && hold < classify);
    }

    #[test]
    fn hold_wiring_hold_ends_cleanly_when_the_limiter_refuses() {
        let text = production();
        let from = text
            .find("GiveUpPath::SidecarTerminated")
            .expect("the hold check");
        let arm = &text[from..];
        let arm = &arm[..arm.find("let supervisor_live = state_opt").expect("end")];
        let refused = arm
            .find("hold_core_restart_due(")
            .expect("the restart rule is asked");
        let branch = &arm[refused..];
        let restart = branch
            .find("restart_hold_core(")
            .expect("a due restart goes through the helper");
        // The refused branch starts after the restart branch's `continue;`.
        let refused_branch = &branch[restart..];
        let refused_branch = &refused_branch[refused_branch.find("continue;").expect("continue")..];
        let clear = refused_branch
            .find("hold_core = false")
            .expect("the mark is cleared");
        let held = refused_branch
            .find("set_held(")
            .expect("the flag is released");
        let error = refused_branch
            .find("VpnStatus::Error")
            .expect("the hold ends with the error shown");
        assert!(clear < held && held < error, "mark, flag, then the Error");
        for forbidden in [
            "start_reconnect_supervisor(",
            "start_hold_core(",
            "restart_hold_core(",
        ] {
            assert!(
                !refused_branch[..error].contains(forbidden),
                "the refused branch must not reach `{forbidden}` (the 300 s limit)"
            );
        }
        // The check reads the limiter's one clock, never a loop-local one.
        let gate = text
            .find("terminated_arm_may_write_status(")
            .expect("the ownership gate");
        let whole = &text[gate..from];
        assert!(whole.contains("ctx.hold_core_started_at"));
    }

    #[test]
    fn hold_core_exit_after_marker_clears_held() {
        // EC-66: the block is installed before the adapter, so the marker can raise «held» early.
        // When that hold core exits and a new one is started, the block died with the old core and
        // «held» must not stay up for a core that is gone.
        let text = production();
        let from = text
            .find("if hold_core_restart_due(")
            .expect("the restart rule is asked");
        let branch = &text[from..];
        let restart = branch
            .find("crate::connectivity::restart_hold_core(")
            .expect("a due restart goes through the helper");
        let before_restart = &branch[..restart];
        assert!(
            before_restart.contains("crate::commands::vpn::set_held(&app_handle, false)"),
            "the restart path clears «held» before the new hold core starts"
        );
        // Clearing outside Connected is silent: no «Связь восстановлена» plate for a dead core.
        for status in [
            VpnStatus::Connecting,
            VpnStatus::Error,
            VpnStatus::Disconnected,
        ] {
            assert!(crate::notify::held_edge_plate(true, false, status).is_none());
        }
    }

    #[test]
    fn hold_wiring_the_two_ways_a_hold_core_end_is_logged_apart() {
        let released = hold_core_end_log_line(HoldDecision::Release);
        let limited = hold_core_end_log_line(HoldDecision::Hold);
        assert_ne!(released, limited);
        assert!(
            !released.contains("300 s"),
            "a release is not a rate limit: {released}"
        );
        assert!(limited.contains("300 s"));
        for line in [released, limited] {
            assert!(!line.contains('{'), "D-29: fixed text only");
        }
    }

    #[test]
    fn hold_wiring_hold_core_restart_rule() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let due = |decision, last, now| hold_core_restart_due(decision, last, now, true);
        assert!(due(HoldDecision::Hold, None, t));
        assert!(!due(HoldDecision::Hold, Some(t), at(299)));
        assert!(due(HoldDecision::Hold, Some(t), at(300)));
        for s in [0, 299, 300, 3000] {
            for way_out in [true, false] {
                for last in [None, Some(t)] {
                    assert!(
                        !hold_core_restart_due(HoldDecision::Release, last, at(s), way_out),
                        "a Release never restarts"
                    );
                }
            }
        }
        assert!(
            hold_core_restart_due(HoldDecision::Hold, Some(t), at(1), false),
            "a core that ended for want of a network is no crash"
        );
    }
}

#[cfg(test)]
mod hold_quiet_tests {
    use super::*;
    use crate::connectivity::{held_monitor_step, HeldMonitorStep};
    use crate::kill_switch_hold::HoldDecision;
    use std::time::Duration;

    #[test]
    fn core_state_line_clock_counts_silence_from_the_newest_line() {
        let t0 = Instant::now();
        let mut clock = CoreStateLineClock::default();
        assert_eq!(clock.silence(t0), None, "no line and no spawn yet: unknown");
        clock.note(t0);
        assert_eq!(
            clock.silence(t0 + Duration::from_secs(179)),
            Some(Duration::from_secs(179))
        );
        let t1 = t0 + Duration::from_secs(200);
        clock.restart(t1);
        assert_eq!(clock.silence(t1), Some(Duration::ZERO));
        // a clock read before the stamp saturates instead of panicking
        assert_eq!(clock.silence(t0), Some(Duration::ZERO));
    }

    #[test]
    fn is_core_state_line_matches_state_and_recovery_lines_only() {
        for line in [
            "2026-11-13 10:00:00 INFO VPNCORE raise_state: [0] VPN_SS_RECOVERING",
            "2026-11-13 10:00:00 INFO VPNCORE raise_state: [0] VPN_SS_WAITING_RECOVERY",
            "2026-11-13 10:00:00 INFO VPNCORE raise_state: [0] VPN_SS_CONNECTED",
            "Waiting recovery: to next=1000ms error=1 Error at ag::http::Http3Client::input:1405",
        ] {
            assert!(is_core_state_line(line), "{line}");
        }
        for line in [
            "VPNCORE raise_state: [0] VPN_SS_DISCONNECTED",
            "vpn_connect: something",
            "",
        ] {
            assert!(!is_core_state_line(line), "{line:?}");
        }
    }

    #[test]
    fn a_mixed_order_restart_inside_300_seconds_is_refused_by_the_one_limiter() {
        // A2: the stuck decider and the crash decider read the same Option<Instant>.
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let silent = Some(Duration::from_secs(181));
        // a crash restart at t0, then a stuck verdict at t0 + 60 s
        assert_eq!(
            held_monitor_step(true, silent, Some(true), Some(t0), at(60)),
            HeldMonitorStep::RateLimited
        );
        // a stuck restart at t0, then a hold-core crash at t0 + 60 s
        assert!(!hold_core_restart_due(
            HoldDecision::Hold,
            Some(t0),
            at(60),
            true
        ));
        // both allow once 300 s have passed
        assert_eq!(
            held_monitor_step(true, silent, Some(true), Some(t0), at(301)),
            HeldMonitorStep::Restart
        );
        assert!(hold_core_restart_due(
            HoldDecision::Hold,
            Some(t0),
            at(301),
            true
        ));
    }

    fn production() -> String {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        source
            .split("\n#[cfg(test)]")
            .next()
            .unwrap_or("")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_reader_stamps_state_lines_for_the_current_generation_only() {
        let src = production();
        let call = src
            .find("note_core_state_line(Instant::now())")
            .expect("the reader stamps the clock");
        let before = &src[..call];
        let window = &before[before.len().saturating_sub(700)..];
        assert!(
            window.contains("is_core_state_line(line)")
                && window.contains("is_current_generation("),
            "the stamp is gated by the line class and the current generation"
        );
    }

    #[test]
    fn the_hold_core_is_spawned_only_through_the_job_object_door() {
        // E-07 shutdown and update: spawn_trusttunnel assigns every core to the kill-on-close job.
        let src = production();
        let from = src
            .find("fn spawn_trusttunnel(")
            .expect("spawn_trusttunnel exists");
        let body = &src[from..];
        let body = &body[..body.find("\n}\n").expect("end of spawn_trusttunnel")];
        assert!(body.contains("assign_to_kill_on_close_job("));
    }
}
