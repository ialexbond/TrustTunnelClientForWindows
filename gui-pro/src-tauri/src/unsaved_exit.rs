//! Native half of the unsaved-edits quit path (Phase 37, D-16 and D-17).
//!
//! Why the window is asked: only the window knows its drafts and can run the server editors' own
//! apply, so a tray «Выход» that has something unsaved to answer for brings the window forward and
//! emits `app-quit-requested` instead of exiting. The question itself is built in the window.
//!
//! What counts as "something to answer for": with the VPN on, any unsaved edit (Routing or an open
//! editor). With the VPN off, only an open editor's edits: Routing with the VPN off saves itself
//! (D-01), so the exit path writes a Routing draft still inside its delay instead of asking.
//!
//! Why an open-editor flag exists besides the connection-editor stash: an invalid connection draft
//! is never stashed (D-14), yet it is still an unsaved edit the user must be asked about. The
//! server editors (user edit window, Fail2ban) cannot be stashed at all; Rust keeps one boolean for
//! them and never sends a server edit on an exit (a send cut off mid-way could leave the server
//! half-configured).
//!
//! A second tray «Выход» while the question is open exits at once, so a hung window can never
//! block quitting. No draft payload is ever logged or emitted (D-29): the log lines carry fixed
//! codes only.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use tauri::{Emitter, Manager};

use crate::commands::vpn::VpnStatus;
use crate::commands::AppState;
use crate::routing_rules::RoutingRules;

/// Routing edit the window handed over: the rules and the profile config the policy is resolved
/// against. Derives no `Debug`: the rule values must never reach a format path (D-29).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StashedDraft {
    pub config_path: String,
    pub rules: RoutingRules,
}

/// Connection-editor edit: the `save_client_config` payload. Derives no `Debug` and implements
/// none: it holds profile credentials, so no format path may print it (D-29).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StashedConnectionDraft {
    pub config_path: String,
    pub config: serde_json::Value,
}

/// Managed state behind the quit path. Drafts live in memory only.
pub struct UnsavedExitState {
    routing: Mutex<Option<StashedDraft>>,
    connection: Mutex<Option<StashedConnectionDraft>>,
    server_edits_pending: AtomicBool,
    open_editor_edits_pending: AtomicBool,
    prompt_pending: AtomicBool,
}

impl UnsavedExitState {
    pub fn new() -> Self {
        Self {
            routing: Mutex::new(None),
            connection: Mutex::new(None),
            server_edits_pending: AtomicBool::new(false),
            open_editor_edits_pending: AtomicBool::new(false),
            prompt_pending: AtomicBool::new(false),
        }
    }

    pub fn stash_routing(&self, draft: Option<StashedDraft>) {
        *self.routing.lock().unwrap_or_else(|e| e.into_inner()) = draft;
    }

    pub fn stash_connection(&self, draft: Option<StashedConnectionDraft>) {
        *self.connection.lock().unwrap_or_else(|e| e.into_inner()) = draft;
    }

    pub fn set_server_pending(&self, pending: bool) {
        self.server_edits_pending.store(pending, Ordering::SeqCst);
    }

    pub fn set_open_editor_pending(&self, pending: bool) {
        self.open_editor_edits_pending
            .store(pending, Ordering::SeqCst);
    }

    pub fn has_routing_draft(&self) -> bool {
        self.routing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// True when an open editor holds edits: the open-editor flag, the server flag or a stashed
    /// connection draft.
    pub fn has_open_editor_edits(&self) -> bool {
        self.open_editor_edits_pending.load(Ordering::SeqCst)
            || self.server_edits_pending.load(Ordering::SeqCst)
            || self
                .connection
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
    }

    pub fn take_routing(&self) -> Option<StashedDraft> {
        self.routing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub fn take_connection(&self) -> Option<StashedConnectionDraft> {
        self.connection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub fn set_pending(&self) {
        self.prompt_pending.store(true, Ordering::SeqCst);
    }

    pub fn cancel_pending(&self) {
        self.prompt_pending.store(false, Ordering::SeqCst);
    }

    pub fn prompt_pending(&self) -> bool {
        self.prompt_pending.load(Ordering::SeqCst)
    }

    /// The user answered the question. The editors' edits are always dropped; the Routing stash is
    /// dropped only with the VPN on, because with the VPN off Routing saves itself and the exit
    /// path writes it (D-01).
    pub fn clear_for_quit(&self, vpn_on: bool) {
        self.stash_connection(None);
        self.set_server_pending(false);
        self.set_open_editor_pending(false);
        if vpn_on {
            self.stash_routing(None);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuitDecision {
    AskWindow,
    ExitNow,
}

/// Pure quit decision. A pending question always exits (never stuck); open-editor edits always
/// ask; Routing alone asks only with the VPN on.
pub fn quit_decision(
    vpn_on: bool,
    routing_unsaved: bool,
    editor_unsaved: bool,
    prompt_pending: bool,
) -> QuitDecision {
    if prompt_pending {
        return QuitDecision::ExitNow;
    }
    if editor_unsaved || (vpn_on && routing_unsaved) {
        QuitDecision::AskWindow
    } else {
        QuitDecision::ExitNow
    }
}

/// The VPN-on statuses of Phase 37 D-02.
pub fn is_vpn_on(status: VpnStatus) -> bool {
    matches!(
        status,
        VpnStatus::Connected
            | VpnStatus::Connecting
            | VpnStatus::Reconnecting
            | VpnStatus::Recovering
    )
}

fn current_vpn_on(app: &tauri::AppHandle) -> bool {
    app.try_state::<AppState>()
        .map(|state| is_vpn_on(*state.vpn_status.lock().unwrap_or_else(|e| e.into_inner())))
        .unwrap_or(false)
}

/// The quit body the tray arms used before this module: signal shutdown, kill our sidecar, exit 0.
pub fn quit_now(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<AppState>() {
        // R4: signal shutdown (intent + generation bump) before the kill so a live reconnect
        // supervisor can't respawn a sidecar after the user quit.
        crate::commands::begin_shutdown(&state);
        // Phase 41 (D-21): the shared hotspot is asked to stop first, by a message only. The stop
        // of the core below waits until it is off, at most 10 s, and RunEvent::Exit for the rest.
        crate::hotspot::begin_exit_restore();
        // LC-05: the open drop and the session end are recorded before the core is killed.
        state.end_session_on_exit(Some(app));
        crate::commands::kill_sidecar_from_state(&state);
    }
    app.exit(0);
}

/// Tray «Выход» (native and custom menu).
pub fn request_quit(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<UnsavedExitState>() else {
        quit_now(app);
        return;
    };
    let decision = quit_decision(
        current_vpn_on(app),
        state.has_routing_draft(),
        state.has_open_editor_edits(),
        state.prompt_pending(),
    );
    match decision {
        QuitDecision::ExitNow => quit_now(app),
        QuitDecision::AskWindow => {
            state.set_pending();
            crate::tray::restore_main_window_to_front(app);
            if app.emit("app-quit-requested", ()).is_err() {
                quit_now(app);
            }
        }
    }
}

/// The window answered (saved and quit, or quit without saving).
#[tauri::command]
pub fn quit_app(app: tauri::AppHandle, state: tauri::State<'_, UnsavedExitState>) {
    state.clear_for_quit(current_vpn_on(&app));
    state.cancel_pending();
    quit_now(&app);
}

/// The window dismissed the question.
#[tauri::command]
pub fn cancel_quit_request(state: tauri::State<'_, UnsavedExitState>) {
    state.cancel_pending();
}

/// Longest an exit-time write may hold the process open.
const EXIT_WRITE_LIMIT: Duration = Duration::from_secs(3);

const STASH_PATH_REFUSED: &str = "Refusing to stash: path is outside the app data folder";

/// Fixed code for a Routing stash over the shared routing-JSON size cap (IN-03).
const STASH_TOO_LARGE: &str = "unsaved.stash_too_large";

// SAFETY-01: whitelist-first. The path is checked at stash time and again when the draft is
// written (the Routing exit writer calls `validate_app_path`; the connection writer is
// `save_client_config`, which validates itself). The Routing payload is capped at the size the
// rules file import allows, so a runaway draft cannot sit in memory until exit. The errors are
// fixed strings so a refused path or payload is never echoed back (D-29).
pub(crate) fn stash_routing_checked(
    state: &UnsavedExitState,
    draft: Option<StashedDraft>,
) -> Result<(), String> {
    if let Some(draft) = &draft {
        let size = serde_json::to_vec(&draft.rules)
            .map(|bytes| bytes.len())
            .unwrap_or(usize::MAX);
        if size > crate::routing_rules::MAX_ROUTING_JSON_BYTES {
            return Err(STASH_TOO_LARGE.to_string());
        }
        crate::commands::paths::validate_app_path(&draft.config_path)
            .map_err(|_| STASH_PATH_REFUSED.to_string())?;
    }
    state.stash_routing(draft);
    Ok(())
}

pub(crate) fn stash_connection_checked(
    state: &UnsavedExitState,
    draft: Option<StashedConnectionDraft>,
) -> Result<(), String> {
    if let Some(draft) = &draft {
        crate::commands::paths::validate_app_path(&draft.config_path)
            .map_err(|_| STASH_PATH_REFUSED.to_string())?;
    }
    state.stash_connection(draft);
    Ok(())
}

/// The window hands over (or clears) its pending Routing edit.
#[tauri::command]
pub fn stash_unsaved_routing(
    state: tauri::State<'_, UnsavedExitState>,
    draft: Option<StashedDraft>,
) -> Result<(), String> {
    stash_routing_checked(&state, draft)
}

/// The window hands over (or clears) the connection editor's pending edit.
#[tauri::command]
pub fn stash_unsaved_connection(
    state: tauri::State<'_, UnsavedExitState>,
    draft: Option<StashedConnectionDraft>,
) -> Result<(), String> {
    stash_connection_checked(&state, draft)
}

/// "Some server editor (user edit window, Fail2ban) holds edits." A boolean and nothing else: no
/// server payload ever crosses to Rust, so an exit has nothing to send.
#[tauri::command]
pub fn set_server_edits_pending(state: tauri::State<'_, UnsavedExitState>, pending: bool) {
    state.set_server_pending(pending);
}

/// "Some open editor holds edits, valid or not." Lets the tray quit ask with the VPN off too.
#[tauri::command]
pub fn set_open_editor_edits_pending(state: tauri::State<'_, UnsavedExitState>, pending: bool) {
    state.set_open_editor_pending(pending);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteResult {
    Written,
    Failed,
    TimedOut,
}

/// Runs `writer` on its own thread and waits at most `limit`: an exit must never be held longer.
/// On a timeout the thread is left to finish (or die with the process).
pub fn write_draft_bounded<F>(writer: F, limit: Duration) -> WriteResult
where
    F: FnOnce() -> Result<(), String> + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("exit-draft-writer".to_string())
        .spawn(move || {
            let _ = tx.send(writer().is_ok());
        });
    if spawned.is_err() {
        return WriteResult::Failed;
    }
    match rx.recv_timeout(limit) {
        Ok(true) => WriteResult::Written,
        Ok(false) => WriteResult::Failed,
        Err(mpsc::RecvTimeoutError::Timeout) => WriteResult::TimedOut,
        // The writer panicked before it could answer.
        Err(mpsc::RecvTimeoutError::Disconnected) => WriteResult::Failed,
    }
}

/// What an exit has to write, taken out of the state so it is written once.
pub(crate) struct ExitWrites {
    pub(crate) routing: Option<StashedDraft>,
    pub(crate) connection: Option<StashedConnectionDraft>,
    /// A server editor held edits. They are never sent on an exit; this only drives one log line.
    pub(crate) server_edits_skipped: bool,
}

pub(crate) fn take_exit_writes(state: &UnsavedExitState) -> ExitWrites {
    ExitWrites {
        routing: state.take_routing(),
        connection: state.take_connection(),
        server_edits_skipped: state.server_edits_pending.swap(false, Ordering::SeqCst),
    }
}

/// The connection draft first, then Routing, inside ONE bounded worker. The connection write is a
/// quick file replace; Routing may resolve geodata and take the profile lock, so it runs last and
/// a slow Routing step cannot starve the draft behind it of the 3 s limit. A failed connection
/// write does not skip Routing. Writers are injected so tests need no `AppHandle` and no real files.
pub(crate) fn run_exit_writes<R, C>(
    writes: ExitWrites,
    routing_writer: R,
    connection_writer: C,
    limit: Duration,
) -> WriteResult
where
    R: FnOnce(StashedDraft) -> Result<(), String> + Send + 'static,
    C: FnOnce(StashedConnectionDraft) -> Result<(), String> + Send + 'static,
{
    let ExitWrites {
        routing,
        connection,
        ..
    } = writes;
    if routing.is_none() && connection.is_none() {
        return WriteResult::Written;
    }
    write_draft_bounded(
        move || {
            let connection_result = connection.map(connection_writer).unwrap_or(Ok(()));
            let routing_result = routing.map(routing_writer).unwrap_or(Ok(()));
            connection_result.and(routing_result)
        },
        limit,
    )
}

/// Writes a stashed Routing draft: the rules file, then the policy files resolved against the
/// profile. The path is validated again here, at write time, not trusted from stash time (IN-03).
fn write_routing_draft(
    draft: StashedDraft,
    geodata: Option<Arc<crate::geodata_v2ray::GeoDataState>>,
) -> Result<(), String> {
    crate::commands::paths::validate_app_path(&draft.config_path)
        .map_err(|_| STASH_PATH_REFUSED.to_string())?;
    crate::routing_rules::save_routing_rules_tracked(&draft.rules, None)?;
    match geodata {
        Some(geodata) => crate::routing_rules::resolve_and_apply_inner(
            &draft.config_path,
            &draft.rules,
            geodata.as_ref(),
        ),
        None => Ok(()),
    }
}

/// Called from `RunEvent::Exit`. Writes the pending Routing and connection-editor drafts silently:
/// no dialog, no event, no wait for the window (D-17). Server edits are never sent.
pub fn save_stashed_draft_on_exit(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<UnsavedExitState>() else {
        return;
    };
    let writes = take_exit_writes(&state);
    if writes.server_edits_skipped {
        crate::logging::log_app("INFO", "exit.unsaved_server not_sent");
    }
    if writes.routing.is_none() && writes.connection.is_none() {
        return;
    }
    let geodata = app
        .try_state::<Arc<crate::geodata_v2ray::GeoDataState>>()
        .map(|state| Arc::clone(state.inner()));
    // The same two writers the Routing save path uses. The async lifecycle lock is not taken: the
    // shutdown signal has already bumped the generation, so no reconnect can spawn a sidecar that
    // reads the policy files while they are written.
    let routing_writer = move |draft: StashedDraft| write_routing_draft(draft, geodata);
    // The command the editor's own «Сохранить» calls: it re-validates the path, the endpoint
    // section and the name, and writes under the profile lock atomically.
    let connection_writer = |draft: StashedConnectionDraft| -> Result<(), String> {
        crate::commands::config::save_client_config(draft.config_path, draft.config)
    };
    let outcome = run_exit_writes(writes, routing_writer, connection_writer, EXIT_WRITE_LIMIT);
    let line = match outcome {
        WriteResult::Written => "exit.unsaved_drafts written",
        WriteResult::Failed => "exit.unsaved_drafts failed",
        WriteResult::TimedOut => "exit.unsaved_drafts timeout",
    };
    crate::logging::log_app("INFO", line);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::vpn::VpnStatus;
    use crate::routing_rules::RoutingRules;

    fn routing_draft() -> StashedDraft {
        StashedDraft {
            config_path: "routing".to_string(),
            rules: RoutingRules::default(),
        }
    }

    fn connection_draft() -> StashedConnectionDraft {
        StashedConnectionDraft {
            config_path: "profile".to_string(),
            config: serde_json::json!({ "endpoint": { "hostname": "example.test" } }),
        }
    }

    #[test]
    fn vpn_on_with_unsaved_routing_asks_the_window() {
        assert_eq!(
            quit_decision(true, true, false, false),
            QuitDecision::AskWindow
        );
    }

    #[test]
    fn vpn_on_with_an_open_editor_asks_the_window() {
        assert_eq!(
            quit_decision(true, false, true, false),
            QuitDecision::AskWindow
        );
    }

    #[test]
    fn vpn_off_with_an_open_editor_asks_the_window() {
        assert_eq!(
            quit_decision(false, false, true, false),
            QuitDecision::AskWindow
        );
    }

    #[test]
    fn vpn_off_with_only_routing_exits_without_a_question() {
        assert_eq!(
            quit_decision(false, true, false, false),
            QuitDecision::ExitNow
        );
    }

    #[test]
    fn nothing_unsaved_exits_with_the_vpn_on_or_off() {
        assert_eq!(
            quit_decision(true, false, false, false),
            QuitDecision::ExitNow
        );
        assert_eq!(
            quit_decision(false, false, false, false),
            QuitDecision::ExitNow
        );
    }

    #[test]
    fn a_second_quit_while_the_question_is_pending_exits_at_once() {
        assert_eq!(quit_decision(true, true, true, true), QuitDecision::ExitNow);
        assert_eq!(
            quit_decision(false, false, true, true),
            QuitDecision::ExitNow
        );
    }

    #[test]
    fn only_the_four_connected_family_statuses_count_as_vpn_on() {
        for on in [
            VpnStatus::Connected,
            VpnStatus::Connecting,
            VpnStatus::Reconnecting,
            VpnStatus::Recovering,
        ] {
            assert!(is_vpn_on(on));
        }
        for off in [
            VpnStatus::Disconnected,
            VpnStatus::Disconnecting,
            VpnStatus::Error,
        ] {
            assert!(!is_vpn_on(off));
        }
    }

    #[test]
    fn the_routing_stash_is_set_cleared_and_taken_once() {
        let state = UnsavedExitState::new();
        assert!(!state.has_routing_draft());
        state.stash_routing(Some(routing_draft()));
        assert!(state.has_routing_draft());
        assert!(!state.has_open_editor_edits());
        state.stash_routing(None);
        assert!(!state.has_routing_draft());

        state.stash_routing(Some(routing_draft()));
        assert!(state.take_routing().is_some());
        assert!(state.take_routing().is_none());
    }

    #[test]
    fn a_connection_draft_alone_counts_as_open_editor_edits() {
        let state = UnsavedExitState::new();
        state.stash_connection(Some(connection_draft()));
        assert!(state.has_open_editor_edits());
        assert!(!state.has_routing_draft());
    }

    #[test]
    fn either_flag_alone_counts_as_open_editor_edits() {
        let server = UnsavedExitState::new();
        server.set_server_pending(true);
        assert!(server.has_open_editor_edits());

        let open = UnsavedExitState::new();
        open.set_open_editor_pending(true);
        assert!(open.has_open_editor_edits());

        assert!(!UnsavedExitState::new().has_open_editor_edits());
    }

    #[test]
    fn cancel_pending_clears_only_the_pending_flag() {
        let state = UnsavedExitState::new();
        state.stash_routing(Some(routing_draft()));
        state.set_open_editor_pending(true);
        state.set_pending();
        assert!(state.prompt_pending());
        state.cancel_pending();
        assert!(!state.prompt_pending());
        assert!(state.has_routing_draft());
        assert!(state.has_open_editor_edits());
    }

    #[test]
    fn quit_answer_with_the_vpn_on_drops_every_stash_and_flag() {
        let state = UnsavedExitState::new();
        state.stash_routing(Some(routing_draft()));
        state.stash_connection(Some(connection_draft()));
        state.set_server_pending(true);
        state.set_open_editor_pending(true);
        state.clear_for_quit(true);
        assert!(!state.has_routing_draft());
        assert!(!state.has_open_editor_edits());
    }

    #[test]
    fn quit_answer_with_the_vpn_off_keeps_only_the_routing_stash() {
        let state = UnsavedExitState::new();
        state.stash_routing(Some(routing_draft()));
        state.stash_connection(Some(connection_draft()));
        state.set_server_pending(true);
        state.set_open_editor_pending(true);
        state.clear_for_quit(false);
        assert!(state.has_routing_draft());
        assert!(!state.has_open_editor_edits());
    }

    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const OUTSIDE_PATH: &str = "C:/Windows/System32/drivers/etc/hosts";

    #[test]
    fn stashing_a_routing_draft_outside_the_data_root_is_refused_and_stores_nothing() {
        let state = UnsavedExitState::new();
        let draft = StashedDraft {
            config_path: OUTSIDE_PATH.to_string(),
            rules: RoutingRules::default(),
        };
        assert!(stash_routing_checked(&state, Some(draft)).is_err());
        assert!(!state.has_routing_draft());
    }

    #[test]
    fn the_routing_exit_writer_refuses_a_path_outside_the_data_root_before_writing() {
        let draft = StashedDraft {
            config_path: OUTSIDE_PATH.to_string(),
            rules: RoutingRules::default(),
        };
        assert_eq!(
            write_routing_draft(draft, None),
            Err(STASH_PATH_REFUSED.to_string())
        );
    }

    #[test]
    fn stashing_an_oversized_routing_draft_is_refused_with_a_fixed_code_and_stores_nothing() {
        let state = UnsavedExitState::new();
        let mut rules = RoutingRules::default();
        let big = "x".repeat(crate::routing_rules::MAX_ROUTING_JSON_BYTES + 1);
        rules.processes.push(big.clone());
        let draft = StashedDraft {
            config_path: "routing".to_string(),
            rules,
        };
        let err = stash_routing_checked(&state, Some(draft)).unwrap_err();
        assert_eq!(err, STASH_TOO_LARGE);
        assert!(!err.contains(&big));
        assert!(!state.has_routing_draft());
    }

    #[test]
    fn stashing_a_connection_draft_outside_the_data_root_is_refused_and_stores_nothing() {
        let state = UnsavedExitState::new();
        let draft = StashedConnectionDraft {
            config_path: OUTSIDE_PATH.to_string(),
            config: serde_json::json!({ "endpoint": { "hostname": "example.test" } }),
        };
        assert!(stash_connection_checked(&state, Some(draft)).is_err());
        assert!(!state.has_open_editor_edits());
    }

    #[test]
    fn stashing_none_clears_an_existing_draft() {
        let state = UnsavedExitState::new();
        state.stash_routing(Some(routing_draft()));
        state.stash_connection(Some(connection_draft()));
        assert!(stash_routing_checked(&state, None).is_ok());
        assert!(stash_connection_checked(&state, None).is_ok());
        assert!(!state.has_routing_draft());
        assert!(!state.has_open_editor_edits());
    }

    #[test]
    fn a_writer_slower_than_the_limit_times_out_without_panicking() {
        let result = write_draft_bounded(
            || {
                std::thread::sleep(Duration::from_millis(400));
                Ok(())
            },
            Duration::from_millis(50),
        );
        assert_eq!(result, WriteResult::TimedOut);
    }

    #[test]
    fn a_writer_result_maps_to_written_or_failed() {
        let ok = write_draft_bounded(|| Ok(()), Duration::from_secs(2));
        let err = write_draft_bounded(|| Err("no".to_string()), Duration::from_secs(2));
        assert_eq!(ok, WriteResult::Written);
        assert_eq!(err, WriteResult::Failed);
    }

    #[test]
    fn nothing_stashed_and_no_flag_means_no_writes_and_no_writer_call() {
        let state = UnsavedExitState::new();
        let writes = take_exit_writes(&state);
        assert!(writes.routing.is_none());
        assert!(writes.connection.is_none());
        assert!(!writes.server_edits_skipped);

        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let (r, c) = (Arc::clone(&calls), Arc::clone(&calls));
        let result = run_exit_writes(
            writes,
            move |d| {
                r.lock().unwrap().push(format!("routing:{}", d.config_path));
                Ok(())
            },
            move |d| {
                c.lock()
                    .unwrap()
                    .push(format!("connection:{}", d.config_path));
                Ok(())
            },
            Duration::from_secs(2),
        );
        assert_eq!(result, WriteResult::Written);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn only_the_server_flag_is_reported_and_nothing_is_written() {
        let state = UnsavedExitState::new();
        state.set_server_pending(true);
        let writes = take_exit_writes(&state);
        assert!(writes.routing.is_none());
        assert!(writes.connection.is_none());
        assert!(writes.server_edits_skipped);
    }

    #[test]
    fn a_connection_draft_is_written_once_with_its_path_and_payload() {
        let state = UnsavedExitState::new();
        state.stash_connection(Some(connection_draft()));
        let writes = take_exit_writes(&state);

        let seen = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
        let sink = Arc::clone(&seen);
        let result = run_exit_writes(
            writes,
            |_| Ok(()),
            move |d| {
                sink.lock().unwrap().push((d.config_path, d.config));
                Ok(())
            },
            Duration::from_secs(2),
        );
        assert_eq!(result, WriteResult::Written);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "profile");
        assert_eq!(seen[0].1, connection_draft().config);

        let again = take_exit_writes(&state);
        assert!(again.routing.is_none() && again.connection.is_none());
    }

    #[test]
    fn the_connection_draft_is_written_before_routing() {
        let state = UnsavedExitState::new();
        state.stash_routing(Some(routing_draft()));
        state.stash_connection(Some(connection_draft()));
        let writes = take_exit_writes(&state);

        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let (r, c) = (Arc::clone(&order), Arc::clone(&order));
        let result = run_exit_writes(
            writes,
            move |_| {
                r.lock().unwrap().push("routing");
                Ok(())
            },
            move |_| {
                c.lock().unwrap().push("connection");
                Ok(())
            },
            Duration::from_secs(2),
        );
        assert_eq!(result, WriteResult::Written);
        assert_eq!(*order.lock().unwrap(), vec!["connection", "routing"]);
    }

    #[test]
    fn a_failed_connection_write_does_not_skip_routing() {
        let state = UnsavedExitState::new();
        state.stash_routing(Some(routing_draft()));
        state.stash_connection(Some(connection_draft()));
        let writes = take_exit_writes(&state);

        let routing_calls = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&routing_calls);
        let result = run_exit_writes(
            writes,
            move |_| {
                *counter.lock().unwrap() += 1;
                Ok(())
            },
            |_| Err("connection failed".to_string()),
            Duration::from_secs(2),
        );
        assert_eq!(result, WriteResult::Failed);
        assert_eq!(*routing_calls.lock().unwrap(), 1);
    }

    #[test]
    fn a_routing_only_stash_is_written_on_exit() {
        let state = UnsavedExitState::new();
        state.stash_routing(Some(routing_draft()));
        let writes = take_exit_writes(&state);
        assert!(writes.connection.is_none());

        let calls = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&calls);
        let result = run_exit_writes(
            writes,
            move |_| {
                *counter.lock().unwrap() += 1;
                Ok(())
            },
            |_| Ok(()),
            Duration::from_secs(2),
        );
        assert_eq!(result, WriteResult::Written);
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    #[test]
    fn quitting_without_saving_with_the_vpn_on_leaves_nothing_to_write_or_log() {
        let state = UnsavedExitState::new();
        state.stash_routing(Some(routing_draft()));
        state.stash_connection(Some(connection_draft()));
        state.set_server_pending(true);
        state.clear_for_quit(true);
        let writes = take_exit_writes(&state);
        assert!(writes.routing.is_none());
        assert!(writes.connection.is_none());
        assert!(!writes.server_edits_skipped);
    }

    #[test]
    fn quitting_with_the_vpn_off_writes_only_the_routing_edit() {
        let state = UnsavedExitState::new();
        state.stash_routing(Some(routing_draft()));
        state.stash_connection(Some(connection_draft()));
        state.set_server_pending(true);
        state.clear_for_quit(false);
        let writes = take_exit_writes(&state);
        assert!(writes.routing.is_some());
        assert!(writes.connection.is_none());
        assert!(!writes.server_edits_skipped);
    }

    /// D-21: the hotspot is asked to stop before the core is killed. The order is in the source:
    /// `quit_now` needs a running app.
    #[test]
    fn the_tray_exit_gives_the_hotspot_back_before_the_core_stops() {
        let source = include_str!("unsaved_exit.rs").replace("\r\n", "\n");
        let body = source
            .split("pub fn quit_now(app: &tauri::AppHandle) {")
            .nth(1)
            .and_then(|tail| tail.split("\n}\n").next())
            .expect("the body of quit_now");
        // A call that is only a comment is no call.
        let body = body
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} is not in quit_now"))
        };
        let shutdown = at("begin_shutdown(");
        let hotspot = at("hotspot::begin_exit_restore();");
        let session = at("end_session_on_exit(");
        let kill = at("kill_sidecar_from_state(");
        assert!(shutdown < hotspot && hotspot < session && session < kill);
    }
}
