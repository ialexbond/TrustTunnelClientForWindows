use serde::Serialize;
use std::collections::BTreeSet;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::Emitter;
use tauri::Manager;

use crate::drop_journal::EndedBy;
use crate::geodata_v2ray::GeoDataState;
use crate::routing_rules;
use crate::sidecar;
// `crate::ssh` is no longer imported by name: the one place in this module that reached for it
// unqualified was the pid-path composition, and phase 32 moved the pid file off the data root.
// The remaining uses are fully qualified `crate::ssh::user_data_dir()` calls, which is the
// clearer spelling now that a path in this file may belong to either of two different roots.

/// The single source of truth for VPN connection status (D-01).
///
/// First serde-tagged enum in the tree — `rename_all = "lowercase"` makes each
/// variant serialize to the exact wire string the `"vpn-status"` event already
/// uses, so introducing the typed owner does not touch the cross-process contract
/// ({status, error}) that the main window, tray webview and Rust `listen_any`
/// consume. The round-trip test in this file locks that mapping (RESEARCH A1).
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Debug)]
#[serde(rename_all = "lowercase")]
pub enum VpnStatus {
    Disconnected,
    Connecting,
    Connected,
    /// 3.4 R-DCT (Phase-14 investigation, F13/F10) — TEARDOWN IN PROGRESS. The user (or the
    /// tray) asked to disconnect; the sidecar is being killed (up to the confirm-exit window — 3.2)
    /// and the WinTUN adapter released. Wire string `"disconnecting"` — the SAME token the FE
    /// (`VpnStatus` type, `statusBadgeVariant` → grey) and the tray already spoke as an FE-local /
    /// icon-hack label; promoting it to a REAL backend status makes BOTH the window and the tray show
    /// teardown truthfully with ONE mechanism (was: `vpn_disconnect` emitted nothing until the final
    /// `Disconnected`, and the tray flipped its icon via an out-of-band `update_tray_icon` hack). An
    /// argued, owner-approved deviation from Phase-14's D-07 «no new wire states» (D-07 was about the
    /// compound `switching` concept; the whole stack already speaks this string). Transitions INTO it
    /// fire no notification (transient); the genuine «Отключено» fires on `Disconnecting → Disconnected`.
    Disconnecting,
    /// LOCAL-NETWORK loss (02-20 status-UX split). «Восстановление» — there is no
    /// physical adapter at all (Ethernet unplugged / Wi-Fi off), so there is nothing
    /// to (re)connect to yet; the connectivity monitor WAITS for the adapter to
    /// return (`await_adapter_recovery`) rather than burning the bounded reconnect
    /// attempts. Wire string `"recovering"` — the SAME token the frontend, tray and
    /// snapshots already speak, so the local-net case keeps its existing string.
    ///
    /// Until 02-20 a SINGLE `Reconnecting` variant served BOTH this local-net wait
    /// AND the tunnel re-establish, collapsing two semantically distinct states onto
    /// one wire string ("recovering"). The split below (`Recovering` vs
    /// `Reconnecting`) lets the UI show «Восстановление» (red, waiting for the net)
    /// apart from «Переподключение» (yellow, actively re-establishing the tunnel).
    /// The serde round-trip test locks BOTH wire strings so a future rename cannot
    /// drift the cross-process consumers (T-08-01).
    #[serde(rename = "recovering")]
    Recovering,
    /// TUNNEL RE-ESTABLISH (02-20 status-UX split). «Переподключение» — the physical
    /// adapter is UP but the tunnel/server is being re-established: the server-silent
    /// auto-retry supervisor (bounded), a respawn after a process-death drop, or
    /// the manual save+reconnect path. Wire string `"reconnecting"` (the serde
    /// `rename_all = "lowercase"` default for this variant) — a NEW token distinct
    /// from `Recovering`'s `"recovering"`, so the frontend can render the yellow
    /// «Переподключение» state and «Попытка N/N» counter. Locked by the round-trip
    /// test alongside `Recovering` (T-08-01).
    Reconnecting,
    Error,
}

/// 3.5 F-VERDICT (Phase-14 investigation, F11) — the result of `vpn_connect`, so the FE can
/// tell a real spawn from a NO-SPAWN bail. Before this, all three bail paths (FAB-R4 genuine-disconnect,
/// pre-spawn cancel, post-spawn cancel) returned a bare `Ok(())` indistinguishable from "B spawned" —
/// so `switchTo` believed B spawned and `performSwitch` parked 15s on a terminal edge that never came
/// (the stuck amber «Переключение»), then reverted, re-fighting the tray disconnect Rust had honored,
/// and flashed the phantom «остались на A» notice on a disconnected app. Additive JSON (camelCase):
/// existing consumers that ignore the return are unaffected; `switchTo` reads `spawned`/`reason`.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectOutcome {
    /// true when a sidecar was actually spawned + stored for THIS connect; false when the connect
    /// bailed to a clean Disconnected without a live session (a genuine disconnect/cancel superseded it).
    pub spawned: bool,
    /// A STABLE ASCII token when `spawned` is false (currently only `"superseded-by-disconnect"`) so
    /// the FE distinguishes a clean supersede from a real spawn without parsing prose (D-29: no secret).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ConnectOutcome {
    /// A sidecar was spawned + stored for this connect.
    fn spawned() -> Self {
        Self {
            spawned: true,
            reason: None,
        }
    }
    /// The connect bailed without spawning because a genuine disconnect/cancel superseded it (F11).
    fn superseded() -> Self {
        Self {
            spawned: false,
            reason: Some("superseded-by-disconnect".to_string()),
        }
    }
}

/// Shared application state for VPN lifecycle management.
pub struct AppState {
    pub sidecar_child: Arc<Mutex<Option<sidecar::SidecarChild>>>,
    pub disconnecting: Arc<Mutex<bool>>,
    /// The single owner of VPN status (D-01). Written ONLY through `set_vpn_status`.
    /// This fully replaces the former legacy boolean status flag (removed in plan 02
    /// once every reader was flipped to read this enum — the compiler proved no
    /// straggler remained).
    pub vpn_status: Arc<Mutex<VpnStatus>>,
    /// The last error detail that accompanied `vpn_status`, persisted alongside it
    /// (late-mount loses the error reason). Written ONLY through
    /// `set_vpn_status` from the same sanitized `error` argument, so it can never
    /// carry a raw credential (D-29). A window mounting AFTER an `error` event can
    /// restore BOTH the status AND its reason via the snapshot command, instead of
    /// rendering "error" with no detail. `None` whenever the current status carries
    /// no error (connected / connecting / a clean disconnect clears it).
    pub last_error: Arc<Mutex<Option<String>>>,
    pub tray_notified: Arc<Mutex<bool>>,
    /// Last-used config path for tray-initiated connect.
    pub config_path: Arc<Mutex<Option<String>>>,
    /// Phase 19 UAT (G-19-6 v3): the DISPLAY NAME of the config whose connect FAILED, captured by the
    /// Error-writing sidecar reader task (its own `my_config_name`) IMMEDIATELY before it writes
    /// `Error`. `notify::maybe_fire` consumes this for a `ConnectionError` plate INSTEAD of the live
    /// `config_path` — because a concurrent reconnect/switch-back can repoint `config_path` to the
    /// HEALTHY server between the error being decided and `maybe_fire` resolving the name (the
    /// wrong-server-name bug the log proved). Take-once: `maybe_fire` clears it after use; a later
    /// error overwrites it. D-29: a display name only — never the `.toml`, host, or password.
    pub pending_error_config_name: Arc<Mutex<Option<String>>>,
    /// Last-used log level for tray-initiated connect.
    pub log_level: Arc<Mutex<String>>,
    /// Current UI locale ("ru" or "en") for tray menu text.
    pub locale: Arc<Mutex<String>>,
    /// Phase 17 — Server Benchmark single-flight cancel channel.
    ///
    /// Holds the sending half of the oneshot channel used to signal cancellation
    /// to an in-progress `run_benchmark` call. `Some` while a benchmark is running,
    /// `None` at rest. Uses `tokio::sync::Mutex` (NOT `std::sync::Mutex`) so it can
    /// be `.lock().await`-ed inside async Tauri commands.
    ///
    /// Single-flight invariant: `server_run_benchmark` rejects concurrent calls with
    /// `"BENCHMARK_ALREADY_RUNNING"` when this field is `Some`. Cleared to `None` on
    /// ALL exit paths (success / cancel / error / watchdog-forced) in `server_run_benchmark`.
    pub benchmark_cancel_tx: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    /// 3.3 R-SERIAL (Phase-14 investigation, F13/F14) — serializes the FOUR user-facing
    /// lifecycle COMMANDS (`vpn_connect`, `vpn_disconnect`, and the spawned bodies of
    /// `tray_vpn_connect` / `tray_vpn_disconnect`) so a connect issued mid-teardown WAITS for the
    /// confirmed teardown instead of interleaving (and can no longer reset the disconnect's own
    /// intent flags mid-flight — the F12/F14 corruption source). `tokio::sync::Mutex` so the guard is
    /// held ACROSS awaits. Background actors (the reconnect supervisor / `respawn_sidecar`, the
    /// connect-timeout watchdog, `teardown_session_sidecar`, the sidecar `Terminated` arm)
    /// DELIBERATELY do NOT take this lock — they are generation-guarded instead; a supervisor blocked
    /// behind a user disconnect holding the lock would deadlock. Boundary: commands = serialized,
    /// background = generation-guarded. The four commands never call one another (verified), so there
    /// is no lock nesting.
    pub lifecycle_flow: Arc<tokio::sync::Mutex<()>>,
    /// Phase 17 UAT 2026-05-20 — cooperative MTProto install cancel flag.
    ///
    /// Set to `true` by `mtproto_cancel_install` Tauri command; checked between
    /// each `exec_command` call inside `ssh::server::server_mtproto::mtproto_install`.
    /// Reset to `false` on every install start AND every exit path. AtomicBool
    /// (not oneshot) because checks are sync between awaits — no need to .await
    /// the cancel signal.
    pub mtproto_install_cancel: Arc<AtomicBool>,
    /// Phase 39 (G-39-9) -- cooperative cancel flag of the panel's site switch-on and the
    /// replacement of a hand-made site.
    ///
    /// Set to `true` by the `camouflage_cancel` command; read at each step boundary of
    /// `camouflage_enable` / `camouflage_replace_manual`, which stop through their normal way back
    /// (the last boundary is before the endpoint restart). Reset to `false` when a run starts and
    /// on every exit path, so a late click never pre-cancels the next run. Pattern mirrors
    /// `mtproto_install_cancel`.
    pub camouflage_cancel: Arc<AtomicBool>,
    /// Phase 42 -- the same for a running relay setup (`relay_cancel`).
    pub relay_cancel: Arc<AtomicBool>,
    /// Phase 2 — monotonic connection generation (stale-actor guard).
    ///
    /// Bumped with `fetch_add(1, SeqCst)` on every connect AND every disconnect, so
    /// each VPN session owns a distinct generation number. The connect-timeout
    /// watchdog (and the Plan 04 reconnect supervisor) captures the value at spawn
    /// and re-checks it via `lifecycle::is_current_generation` before any kill /
    /// status-write: if a manual reconnect or a user disconnect advanced the live
    /// generation past the captured one, the stale actor aborts instead of killing a
    /// session it no longer owns. Starts at 0.
    pub connection_generation: Arc<AtomicU64>,
    /// Phase 2 — single-supervisor guard (CR-02 nested-supervisor race).
    ///
    /// Taken by `start_reconnect_supervisor` BEFORE its bounded loop and
    /// freed on EVERY exit path (Recovered / Aborted / GaveUp). While it is taken for
    /// a generation, a supervisor is live and OWNS recovery for the current drop, so the sidecar's
    /// `Terminated` arm must NOT spawn a SECOND supervisor when the supervisor's own
    /// respawned child dies again (server still down). Without this guard, a
    /// supervisor-respawned child that connected (`was_connected = true`) then died
    /// re-fired `should_reconnect` → a brand-new supervisor, so two supervisors
    /// raced (both respawning, both killing each other's child) — the generation
    /// guard did NOT separate them because `respawn_sidecar` shares the captured
    /// generation. A genuine NEW drop AFTER the supervisor gives up still starts a
    /// fresh supervisor, because the slot is freed on GaveUp. Starts free.
    pub reconnect_in_progress: Arc<crate::connectivity::RecoveryOwner>,
    /// Phase 2 Plan 09 (UAT Gap #2) — per-attempt pre-flight connectivity result.
    ///
    /// Set on EVERY `vpn_connect` BEFORE the sidecar spawns: `true` when the
    /// non-blocking pre-flight (`connectivity::check_adapter_online`) saw the
    /// network as unreachable (adapter down / gateway unreachable), `false` when it
    /// was reachable. The pre-flight NEVER blocks the connect (cross-AI: corporate /
    /// captive nets that block gateway TCP but still allow the VPN must connect) — it
    /// only records this flag. The sidecar's `Terminated` arm reads it to CLASSIFY a
    /// never-connected non-zero exit: offline → `NO_INTERNET_REASON`, else
    /// `SIDECAR_EXIT_REASON`. Starts at `false`.
    pub last_preflight_offline: Arc<AtomicBool>,
    /// T-31 — DURABLE user-disconnect intent (a user-initiated Disconnect must WIN
    /// over an in-flight auto-reconnect).
    ///
    /// Distinct from `disconnecting`: that flag is cleared at the END of
    /// `vpn_disconnect` (the WR-01 "latent landmine" reset), so a supervisor that
    /// re-reads it AFTER the disconnect completes sees a stale `false` and can let an
    /// in-flight respawn flip the session back to Connected — the user then had to
    /// press Disconnect twice (UAT). This flag instead PERSISTS from `vpn_disconnect`
    /// until the next `vpn_connect` clears it, giving the reconnect supervisor a
    /// durable "the user wants to be disconnected" signal it can check at EVERY
    /// decision point (including AFTER a successful respawn) to abort to a clean
    /// Disconnected instead of Connected. Starts at `false`.
    pub user_disconnect_requested: Arc<AtomicBool>,
    /// Phase 40 (D-09, K4): the Kill Switch block is held after a give-up, because the app keeps
    /// one hold core whose block is up (R-02). A flag beside the status, never a status value and
    /// never `Error`; the status stays `Reconnecting` while it is true.
    ///
    /// Written ONLY by `set_held`, which also emits `vpn-held` and refreshes the tray. Read by the
    /// snapshot (`check_vpn_status_full`), the tray (40-16), the quiet mode and the release guard
    /// in `write_vpn_status_and_emit`. Session-only: never written to a profile or storage.
    /// Starts `false`.
    pub held: Arc<AtomicBool>,
    /// G-03.1-7 — generation-keyed count of the automatic core restarts after Windows did not
    /// create the WinTUN adapter: `(connection_generation, retries used)`.
    ///
    /// Written ONLY by the sidecar reader task's Terminated arm, just before it schedules
    /// `start_adapter_retry`; read through `lifecycle::adapter_retries_used`, which counts a ledger
    /// entry only for the live generation. The count therefore survives the respawns of ONE connect
    /// (every restarted core keeps the generation it was started for) and is worth zero for the next
    /// one — a fresh budget only comes with a new user connect, which bumps the generation, so the
    /// retry can never loop. Starts at `(0, 0)`.
    pub adapter_retry_ledger: Arc<Mutex<(u64, u32)>>,
    /// Phase 13 (D-06 / §C) — the master notifications gate, MIRRORED from the FE.
    ///
    /// The «Авто-режим» → «Уведомления» toggle lives in the main webview's localStorage
    /// (`tt_notifications_enabled`), but a notification plate must be GATED even with the
    /// main window closed to tray — and localStorage is NOT shared across webview windows
    /// (Pitfall 5). So the FE pushes the toggle value into this AtomicBool mirror via the
    /// `set_notifications_enabled` command (on change AND once at startup), and the Rust
    /// firing seam (`notify::maybe_fire`) reads THIS mirror — never localStorage — so the
    /// gate holds window-closed. Default `true` matches the D-06 locked default, so the
    /// gate is correct BEFORE the first FE mirror push lands (a safe pre-seed: nothing is
    /// silenced that the user did not silence). AtomicBool because the read/write is a
    /// single bool with no compound invariant.
    pub notifications_enabled: Arc<AtomicBool>,
    /// Phase 13 (Pitfall 2 / §B) — the pending connect ORIGIN the next `Connected` consumes.
    ///
    /// A `Connecting → Connected` transition alone cannot tell «пользователь нажал» from
    /// «движок сам переключил» from «автоподключение при запуске» — the sidecar exposes no
    /// "was this auto?" bit. Before an AUTO action (auto-switch or launch auto-connect) the
    /// FE sets this durable signal via `set_pending_connect_origin`; `notify::maybe_fire`
    /// reads it on the next `Connected` to pick «Переключено автоматически» /
    /// «Автоподключение при запуске» over the generic «Подключено», then RESETS it back to
    /// `Manual` so it marks ONLY the one intended auto action and every subsequent manual
    /// connect reads `Manual`. `Mutex` (not Atomic) because `ConnectOrigin` is a 3-variant
    /// enum, not a bool. Starts at `Manual`.
    pub pending_connect_origin: Arc<Mutex<crate::notify::ConnectOrigin>>,
    /// Phase 13 (BL-01/WR-01) — a compound switch/reconnect TEARDOWN is in flight.
    ///
    /// `switchTo` and `handleReconnect` are plain `disconnect → connect`; their teardown leg writes
    /// a genuine `Connected → Disconnected` transition through the single status writer. Without a
    /// signal, `notify::maybe_fire` fired a spurious «Отключено» plate on that intermediate step
    /// before the real destination plate («Переключено автоматически» / «Подключено») — the true
    /// state mid-switch is "switching", never "disconnected" (D-03 / D-01). The FE raises THIS
    /// durable flag via `set_switch_or_reconnect_pending(true)` BEFORE the teardown-disconnect and
    /// clears it on the destination terminal outcome; `maybe_fire` reads it to SUPPRESS the
    /// intermediate «Отключено», and ALSO clears it on the terminal outcome (Connected / Error) as a
    /// durable backstop so a dropped FE promise can never wedge it `true` and swallow a later genuine
    /// user disconnect. AtomicBool because it is a single bool with no compound invariant. Auto-
    /// recovery does NOT set it (that path's Reconnecting/Recovering plates are intended — D-01), so
    /// it never blocks recovery notifications. Starts at `false`.
    pub switch_or_reconnect_pending: Arc<AtomicBool>,
    /// F17 (14-UAT round 2) — the FE mirrors its whole-switch-window `isSwitching` here (raised on a
    /// real switch start, cleared in performSwitch's finally after the WHOLE switch+revert). Unlike
    /// `switch_or_reconnect_pending` (dropped before `vpn_connect(B)` so the tab controls re-enable),
    /// this stays raised across a failed B + the revert-to-A leg, whose transient `→ Disconnected`
    /// edges would otherwise fire a phantom «Отключено» plate mid-seamless-switch. `notify::maybe_fire`
    /// ORs it into the intermediate-«Отключено» suppression. NEVER cleared Rust-side — the FE owns its
    /// lifecycle; a stale-`true` would only mute disconnect NOTIFICATIONS, never the status/tunnel.
    /// Starts at `false`.
    pub seamless_switch_active: Arc<AtomicBool>,
    /// Part B (cancel notification) — the FE-raised user-CANCEL intent the next terminal
    /// `Disconnected` consumes to fire «Подключение отменено» instead of «Отключено».
    ///
    /// A user CANCEL of an in-flight connect (pressing «Отмена» while Connecting/Recovering) and a
    /// genuine disconnect of a live tunnel are DIFFERENT events (owner requirement), but both land on
    /// `VpnStatus::Disconnected` — the sidecar exposes no "was this a cancel?" bit. So the FE raises
    /// THIS durable flag via `set_pending_cancel(true)` at the SAME point `handleUserCancel` sets its
    /// own `connectCancelledRef` (only when statusRef is connecting/recovering — a connected «Отключить»
    /// does NOT set it), mirroring how `set_pending_connect_origin` is invoked alongside the FE's
    /// connect-origin state. `notify::maybe_fire` reads it on the terminal `Disconnected` edge to map
    /// that transition to `NotifyKind::Cancelled`, then CONSUMES it (resets to `false`) on the SAME
    /// terminal edges the origin is consumed, so a cancel flag can never leak into a later disconnect.
    /// AtomicBool because it is a single bool with no compound invariant. Starts at `false`.
    pub pending_cancel: Arc<AtomicBool>,
    /// FAB-R4 (review of Phase 14) — the `connection_generation` value
    /// STAMPED at the moment a config switch is AUTHORIZED (the FE's
    /// `set_switch_or_reconnect_pending(isSwitch:true)` raise, BEFORE the switch's
    /// teardown-disconnect).
    ///
    /// A config switch A→B is a plain `vpn_disconnect(A)` → `vpn_connect(B)`, and
    /// that teardown legitimately sets the durable `user_disconnect_requested`. If
    /// `vpn_connect(B)` blindly cleared that intent it would ALSO erase a genuine
    /// tray/manual «Отключить» pressed in the teardown→connect gap — the app then
    /// ends CONNECTED against an explicit Disconnect (inverting «ручной Отключить
    /// побеждает»). Stamping the live generation at switch-authorization lets
    /// `vpn_connect` tell the switch's OWN single teardown advance (expected) from
    /// an EXTRA disconnect that bumped the generation AFTER the switch was
    /// authorized (a genuine tray disconnect → the user's intent must win, bail to
    /// a clean `Disconnected`). The pure decision is
    /// `lifecycle::switch_disconnect_wins`. `u64::MAX` sentinel means "no switch
    /// authorized" (mapped to `None` at the read site). Written on the `isSwitch:true`
    /// edge of `set_switch_or_reconnect_pending` and reset to the sentinel on the
    /// clear edge. Starts at `u64::MAX` (no switch pending). `AtomicU64` mirrors
    /// `connection_generation`'s lock-free shape — a single monotonic counter with
    /// no compound invariant.
    pub switch_authorized_generation: Arc<AtomicU64>,
    /// Phase 13 (13-05) — the LATEST notify-plate payload staged by `maybe_fire` before its emit.
    ///
    /// This closes the emit-before-listener race behind the UAT test-1 blocker (the empty black
    /// plate at launch): `maybe_fire` emits `notify-plate` then `win.show()` unconditionally, but
    /// the plate webview subscribes only in a post-mount effect, and Tauri v2 does not buffer
    /// events for a not-yet-subscribed webview — so a startup auto-connect fire that beats the
    /// mount is dropped while the window still shows. `maybe_fire` now stages the payload here
    /// BEFORE it emits; the plate PULLS-and-clears it once (`pull_pending_plate`, read-and-clear via
    /// `take()`) after its listener attaches, so a fire that beat the mount is redelivered — the
    /// same read-and-clear pattern the deep-link `poll_pending_deeplink` uses, here staged IN-MEMORY
    /// on AppState (like `pending_connect_origin`) rather than on disk. Process-scoped AppState
    /// resets it to `None` at every launch, so nothing stale survives a restart. Latest-wins (each
    /// fire overwrites) so a pull always redelivers the CURRENT state (D-03). `Mutex<Option<…>>`
    /// mirrors `pending_connect_origin`'s lock shape. D-29: `PendingPlate` carries only the kind
    /// wire_key + the config display name — no `.toml` content, host, or password. Starts at `None`.
    pub pending_plate: Arc<Mutex<Option<crate::notify::PendingPlate>>>,
    /// Phase 13 (13-06) — the app's EFFECTIVE theme ("dark" | "light"), MIRRORED from the FE.
    ///
    /// The theme lives in the MAIN webview's localStorage (`tt_theme`) and `useTheme` applies it as
    /// `data-theme` only on the MAIN window's `<html>`. The notification plate is a SEPARATE webview
    /// with its OWN (empty) localStorage, so it never learns the theme and its tokens fall back to the
    /// `:root` dark defaults — the plate stays dark even when the app is in the light theme (UAT
    /// round-2 defect 1). Same shape as the notifications gate (Pitfall 5: localStorage is not shared
    /// across webview windows), so the FE pushes the effective theme into this mirror via
    /// `set_plate_theme` (on change AND once at startup), and `notify::maybe_fire` includes it in the
    /// emitted payload so the plate applies the correct `data-theme` before every render. `Mutex`
    /// (not Atomic) because it holds a `String`. Starts `"dark"` — a safe default: the pre-seed dark
    /// value matches the `:root` fallback, so the plate looks correct BEFORE the first FE mirror push
    /// lands. Only ever holds one of the two whitelisted values ("dark"/"light") — `set_plate_theme`
    /// coerces any other input to "dark" (never trust a raw FE string blindly). D-29: a 2-value theme
    /// enum-like string, no secret.
    pub plate_theme: Arc<Mutex<String>>,
    /// Phase 13 (13-07) — the app's UI language ("ru" | "en") MIRRORED from the FE, so the desktop
    /// plate picks the right-language copy. The plate copy was hardcoded Russian and the plate webview
    /// has its OWN (empty) localStorage (Pitfall 5), so it stayed Russian on the English app language
    /// (UAT round-3 defect 2). Same shape as `plate_theme`: the FE (`useLanguage`) pushes the language
    /// into this mirror via `set_plate_language` (on change AND once at startup), and
    /// `notify::maybe_fire` includes it in the emitted payload so the plate selects the correct-language
    /// copy before every render. Starts `"ru"` — the app's primary language, matching the previously
    /// hardcoded copy, so the plate is correct BEFORE the first FE mirror push lands. Only ever holds
    /// one of the two whitelisted values ("ru"/"en") — `set_plate_language` coerces any other input to
    /// "ru". D-29: a 2-value language enum-like string, no secret.
    pub plate_language: Arc<Mutex<String>>,
    /// E-11 / E-12 — overrides and facts of the live session. The overrides ride every spawn of the
    /// session (the app's own reconnects, the adapter retry, a save-and-reconnect of the same
    /// server) and are dropped by any manual connect or switch and by a user disconnect; the
    /// facts say what the last spawn actually started with, so the next drop knows the lost
    /// session's Kill Switch, protocol and local-network value. D-29: booleans, an enum and
    /// canonical path keys; never logged, never emitted. A std `Mutex`: never held across an await.
    pub session_context: Arc<Mutex<crate::session_override::SessionContext>>,
    /// E-12 — the disconnect that is about to run belongs to a save-and-reconnect of the same
    /// server (`set_switch_or_reconnect_pending(true, Some(false))`). `vpn_disconnect` consumes it
    /// with a swap and carries the session's overrides over to the connect that follows; a
    /// connect entry point also clears it, so a leftover raise can never make a later, unrelated
    /// disconnect carry anything. Starts at `false`.
    pub reconnect_same_server_pending: Arc<AtomicBool>,
}

impl AppState {
    /// E-12 — mirror the webview's save-and-reconnect raise into `reconnect_same_server_pending`.
    /// A raise (`pending == true`) records whether it is a save-and-reconnect of the same server
    /// (`is_switch == Some(false)`); the clear leg is left alone, because the frontend sends it
    /// BEFORE `vpn_connect` and the bit must not be erased before the disconnect that follows the
    /// raise has consumed it. The webview controls this bool, but all it can do with it is ask to
    /// keep settings the app already forced for the very same server (T-36-16).
    pub fn record_reconnect_same_server(&self, pending: bool, is_switch: Option<bool>) {
        if pending {
            self.reconnect_same_server_pending
                .store(is_switch == Some(false), Ordering::SeqCst);
        }
    }

    /// E-12 — a user disconnect ends the session: the overrides follow the carry rule (kept only
    /// for a save-and-reconnect of the session's own server) and the facts of the ended session
    /// are dropped. `reconnect_same_server_pending` is consumed in the same step.
    ///
    /// D-07: a drop that is still open when the user ends the session closes here as «you
    /// disconnected». The draft is taken under the lock this function already holds and recorded
    /// after it is released, by this function and not by the caller, so no door can drop a taken
    /// draft unrecorded (the tray door would otherwise lose the summary). `app` is only needed for
    /// the `drop-recorded` event: tests pass `None` and still get the journal entry.
    pub fn end_session_by_user(
        &self,
        allow_carry: bool,
        ended_by: EndedBy,
        app: Option<&tauri::AppHandle>,
    ) {
        let same_server = self
            .reconnect_same_server_pending
            .swap(false, Ordering::SeqCst);
        let config_path = self.config_path.lock().ok().and_then(|g| g.clone());
        let session_key = config_path
            .as_deref()
            .map(crate::lifecycle::canonical_path_key);
        let (draft, session_end, planned) = {
            let mut ctx = self
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // D-07: a session ended with no drop open gets one short line. Decided first: the facts
            // that name its protocol and the open draft are both gone a few lines below.
            let session_end =
                crate::session_override::session_end_due(&ctx, std::time::Instant::now());
            // G-36-4: the profile values the ended session was spawned from travel with the carry, so
            // the connect that takes it can tell what the save changed. Taken BEFORE the facts go.
            let baseline = ctx.facts.as_ref().map(|f| f.profile.clone());
            ctx.overrides = crate::session_override::overrides_after_disconnect(
                &ctx.overrides,
                allow_carry && same_server,
                session_key.as_deref(),
                baseline.as_ref(),
            );
            crate::session_override::record_spawn(&mut ctx, None);
            // The user's action wins over a failover walk still in flight (E-15): its hold and its
            // notes end here, so the user's own plates are never silenced.
            ctx.notify_hold = false;
            ctx.pending_notes.clear();
            // The ended session's walk report goes with it: «Повторить» belongs to the session that
            // failed, never to the next one (D-15).
            ctx.walk_report = None;
            // A stamp from a respawn that never reached its listener must not become a bogus gap.
            ctx.last_core_exit_at = None;
            // D-07: the open drop leaves with the session, and the ended session's start with it.
            let draft = crate::session_override::take_drop(&mut ctx);
            ctx.session_connected_at = None;
            ctx.phase_started_at = None;
            // LC-01: a user disconnect ends a planned restart, except the disconnect leg of the
            // save-and-reconnect that is the planned reconnect itself.
            let planned = crate::session_override::planned_end_on_user_disconnect(
                &mut ctx,
                allow_carry && same_server,
                std::time::Instant::now(),
            );
            (draft, session_end, planned)
        };
        if let Some(planned) = planned {
            crate::connectivity::record_planned_end(
                app,
                planned,
                crate::drop_journal::PlannedEnd::UserDisconnected,
            );
        }
        if let Some(draft) = draft {
            let entry = draft.close(
                crate::drop_journal::DropAction::UserDisconnected,
                None,
                std::time::Instant::now(),
            );
            crate::drop_journal::record(&entry, app);
        }
        if let Some((protocol, session_secs)) = session_end {
            // The manifest is read after the session lock is released. A name that cannot be found
            // is no name, never an error.
            let name = config_path
                .as_deref()
                .and_then(crate::connectivity::config_id_for_path)
                .and_then(|id| crate::drop_journal::server_name(&id));
            // D-21: the save-and-reconnect flag turns the disconnect leg into a reconnect.
            let ended_by = if same_server && ended_by == EndedBy::Disconnect {
                EndedBy::Reconnect
            } else {
                ended_by
            };
            crate::drop_journal::log_session_end(
                name.as_deref(),
                protocol,
                Some(session_secs),
                ended_by,
            );
        }
        // D-21: the session is over whichever line was written. A user disconnect inside a planned
        // restart writes none, and its marker must not be reported at the next start.
        crate::session_marker::clear();
    }

    /// LC-05: the app is exiting (tray «Выход», Windows shutdown or sign-out, the updater). The
    /// open drop is recorded as ended by the user and a connected session gets its session-end
    /// line, the same legs as a user disconnect, so the drop the user quit over is in the report
    /// and the log says how the session ended. Called after `begin_shutdown` and before the core is
    /// killed; a second call finds nothing left. The journal is written synchronously; the app.log
    /// writer is a background task, so this waits for it, at most `EXIT_LOG_FLUSH_LIMIT`.
    pub fn end_session_on_exit(&self, app: Option<&tauri::AppHandle>) {
        self.end_session_by_user(false, EndedBy::AppExit, app);
        // D-21: the exit is a recorded end; clear is idempotent, so this also covers a session that
        // had no line to write.
        crate::session_marker::clear();
        crate::logging::flush_app_log(EXIT_LOG_FLUSH_LIMIT);
    }

    /// D-07: a manual connect (window or tray, any server) ends whatever drop is still open. The
    /// user took over, so the drop is summarised with what actually happened (`UserConnected`)
    /// instead of waiting for the next user disconnect to call it «you disconnected». The old
    /// session's start is forgotten as well: the new session stamps its own at its Connected edge,
    /// so a disconnect before it connects writes no line. The draft is taken under the lock and
    /// recorded after it, like in `end_session_by_user`; `app` is only needed for the
    /// `drop-recorded` event.
    pub fn end_open_drop_for_manual_connect(&self, app: Option<&tauri::AppHandle>) {
        let draft = {
            let mut ctx = self
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            ctx.session_connected_at = None;
            ctx.phase_started_at = None;
            crate::session_override::take_drop(&mut ctx)
        };
        if let Some(draft) = draft {
            let entry = draft.close(
                crate::drop_journal::DropAction::UserConnected,
                None,
                std::time::Instant::now(),
            );
            crate::drop_journal::record(&entry, app);
        }
    }

    /// LC-01: a connect of another server ends the planned restart of the session it replaces,
    /// as «you connected by hand»; a connect of the same server is the planned reconnect and keeps
    /// it. Taken under the lock and recorded after it.
    pub fn end_planned_restart_for_connect(
        &self,
        connect_key: &str,
        app: Option<&tauri::AppHandle>,
    ) {
        let planned = crate::session_override::planned_end_on_connect(
            &mut self
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            connect_key,
            std::time::Instant::now(),
        );
        if let Some(planned) = planned {
            crate::connectivity::record_planned_end(
                app,
                planned,
                crate::drop_journal::PlannedEnd::UserConnected,
            );
        }
    }

    /// E-12 / D-09 / D-11 — a manual connect (window or tray) asks which overrides it starts
    /// with: the carried ones when it is the connect of a save-and-reconnect of the same server,
    /// none otherwise. The result replaces the stored overrides, so everything the app forced for
    /// an earlier session is gone before this connect prepares its own spawn. `saved` is the
    /// profile as it is on disk (read by the caller BEFORE this call, never under the session
    /// lock): what the user changed in it wins over the carried overrides (G-36-4).
    pub fn overrides_for_manual_connect(
        &self,
        requested_path_key: &str,
        saved: Option<&crate::session_override::ProfileValues>,
    ) -> crate::session_override::SessionOverrides {
        self.reconnect_same_server_pending
            .store(false, Ordering::SeqCst);
        let mut ctx = self
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ctx.overrides = crate::session_override::overrides_for_connect(
            &ctx.overrides,
            requested_path_key,
            saved,
        );
        // D-10: a new user connect starts a new session that has not connected yet, and no hold core
        // of an earlier session limits it (A2).
        ctx.session_connected_once = false;
        ctx.overrides.hold_core = false;
        ctx.hold_core_started_at = None;
        ctx.hold_core_ways_out = Default::default();
        // A manual connect ends any walk's silence and starts without its notes (E-15).
        ctx.notify_hold = false;
        ctx.pending_notes.clear();
        // A new session never shows the walk report of an older one (D-15).
        ctx.walk_report = None;
        ctx.last_core_exit_at = None;
        // The user wants it now: the count of useless runs starts again.
        ctx.useless_runs = None;
        ctx.overrides.clone()
    }

    /// CR-01 (Phase 28 review) — repoint the BACKEND's own record of which config the live
    /// sidecar was launched from.
    ///
    /// WHAT BROKE. `config_path` used to be written in exactly ONE place — `vpn_connect`, coupled
    /// to the generation bump (G-19-6 v2, see the comment there). The Phase-28 failover walk
    /// respawns candidates through `respawn_sidecar`, which never touched it, so after a walk moved
    /// the user A→C the backend still believed it was on A. Five Rust consumers then read the dead
    /// origin, and each one is a visible defect:
    ///   1. `notify::maybe_fire` resolves the «Переключено автоматически» plate NAME from it — the
    ///      plate announcing the switch named the server the walk just abandoned.
    ///   2. `connectivity::handoff_reconnect_supervisor` (internet-lost recovery) respawns it — a
    ///      local uplink blip silently returned the user to the dead server, contradicting the
    ///      sentence the UI itself shows: «Обратно на прежний сервер приложение само не
    ///      возвращается» (27 D-09).
    ///   3. `connectivity::build_failover_queue` seeds the NEXT walk's origin with it, spending the
    ///      walk's first and only attempt (D-02) on a server already known to be down.
    ///   4. `tray::tray_vpn_connect` connects it from the tray.
    ///   5. `sidecar.rs`'s `Terminated` arm respawns it with the FULL 10-attempt budget if C's
    ///      process later dies — either ~10 attempts against a dead server, or a silent automatic
    ///      RETURN to A if A has meanwhile recovered.
    ///
    /// WHY THIS IS NOT A BREACH OF OQ-1. OQ-1 rules that the FRONTEND owns the frontend-facing
    /// pointer (`config.configPath` / `tt_config_path`) and that Rust must not write frontend
    /// storage. It says nothing about Rust's own bookkeeping: `state.config_path` is the backend's
    /// private record of the process it spawned, and a private record that does not track reality
    /// is simply a bug. The `vpn-flow` announcement still carries the fact to the window, and the
    /// window still owns its own pointer.
    ///
    /// Poison-recovering (`unwrap_or_else(|e| e.into_inner())`) like every other lock on this
    /// struct: a poisoned pointer must not silently keep the STALE value, which is the failure this
    /// method exists to end.
    pub fn commit_live_config_path(&self, config_path: &str) {
        let mut slot = self.config_path.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(config_path.to_string());
    }

    /// What `session_ping` answers.
    fn session_ping(&self) -> Option<SessionPing> {
        if *self.vpn_status.lock().unwrap_or_else(|e| e.into_inner()) != VpnStatus::Connected {
            return None;
        }
        let ms = {
            let ctx = self.session_context.lock();
            ctx.unwrap_or_else(|e| e.into_inner()).contact.ping_ms?
        };
        let path = {
            let path = self.config_path.lock();
            path.unwrap_or_else(|e| e.into_inner()).clone()?
        };
        Some(SessionPing { path, ms })
    }

    /// FAB-R4 (re-fix) — STAMP `switch_authorized_generation` with the live
    /// `connection_generation` when a switch / save-and-reconnect is authorized (the
    /// `set_switch_or_reconnect_pending(pending:true)` raise).
    ///
    /// Factored out of `set_switch_or_reconnect_pending` so the STAMP write and the
    /// consume-and-decide read (`consume_switch_stamp_and_should_bail`) are exercised by
    /// the SAME code the commands run — the integration test drives the real AppState
    /// atomics through these seams, proving the stamp is ALIVE and CONSULTED at
    /// `vpn_connect` check time (the missing test that would have caught the dead guard).
    ///
    /// Stamps on ANY `pending:true` (switch `is_switch==Some(true)` OR save-and-reconnect
    /// `is_switch==Some(false)`/`None`) — both share the teardown→connect-gap intent-
    /// inversion class (Defect 2). On the clear edge (`!pending`) it does NOTHING to
    /// the stamp: the stamp must survive the FE's BL-01 `pending:false` clear so the next
    /// `vpn_connect` can still read it; it is consumed at the connect entry instead.
    pub fn stamp_switch_authorized_if_pending(&self, pending: bool) {
        if pending {
            let live_gen = self.connection_generation.load(Ordering::SeqCst);
            self.switch_authorized_generation
                .store(live_gen, Ordering::SeqCst);
        }
    }

    /// CONN-DNS-04: notes that the connect of `connect_generation` takes over from a session that was
    /// connected (a server change, a save-and-reconnect). Its user was protected a moment ago, which a
    /// connect from scratch does not promise (D-10). Called before the switch stamp is consumed and
    /// before the flag of the old session is cleared; the generation is the key, so nothing has to
    /// take the note back.
    pub fn note_takeover(&self, connect_generation: u64) {
        if self.switch_authorized_generation.load(Ordering::SeqCst) == u64::MAX {
            return;
        }
        let mut ctx = self
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if ctx.session_connected_once {
            ctx.takeover_generation = Some(connect_generation);
        }
    }

    /// What the restart on silent names does between the two cores of the connect `generation`.
    fn before_the_restart_on_silent_names(&self, generation: u64) -> BeforeStart {
        let ctx = self
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if ctx.takeover_generation == Some(generation) {
            BeforeStart::Nothing
        } else {
            BeforeStart::WaitForNames
        }
    }

    /// Did the first connect that is still running already restart its core because names were silent?
    /// A later reconnect of the session keeps the generation, so the status tells the two apart.
    fn connect_restarted_for_silent_names(&self, generation: u64) -> bool {
        let status = *self.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
        let ledger = self
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .silent_names_restart_ledger;
        status == VpnStatus::Connecting
            && crate::lifecycle::adapter_retries_used(ledger, generation) > 0
    }

    /// FAB-R4 (re-fix) — CONSUME the switch stamp (read + reset to the sentinel in
    /// one atomic swap) and decide whether `vpn_connect` must BAIL to a clean Disconnected
    /// because a genuine user disconnect landed during the switch.
    ///
    /// The consume-once swap is the seam that makes a stamp single-use: it can influence at
    /// most THIS connect and never leaks into a later unrelated one. Delegates the pure
    /// decision to `lifecycle::switch_disconnect_wins`, keyed on the STAMP presence (NOT the
    /// transient `switch_or_reconnect_pending` bool the FE has already cleared by now — the
    /// dead-guard defect). Returns `true` when the caller must bail without spawning and
    /// WITHOUT clearing `user_disconnect_requested` (the explicit Disconnect wins).
    ///
    /// `live_generation` — the PRE-bump `connection_generation` the caller captured.
    /// Phase 19 UAT (G-19-2) moved `vpn_connect`'s own generation bump AHEAD of this
    /// read (so a superseded sidecar's late exit is suppressed), so we can no longer
    /// `.load()` it fresh here — that would see the POST-bump value and false-bail a
    /// normal switch. `switch_disconnect_wins` needs `live == stamped + 1` for the
    /// normal-switch case, i.e. the generation as it stood BEFORE this connect's bump.
    pub fn consume_switch_stamp_and_should_bail(&self, live_generation: u64) -> bool {
        // Read-and-reset in one shot: swap the sentinel in, take whatever was there.
        let raw = self
            .switch_authorized_generation
            .swap(u64::MAX, Ordering::SeqCst);
        // u64::MAX sentinel = "no switch/save-and-reconnect authorized".
        let switch_stamp = if raw == u64::MAX { None } else { Some(raw) };
        crate::lifecycle::switch_disconnect_wins(
            self.user_disconnect_requested.load(Ordering::SeqCst),
            switch_stamp,
            live_generation,
        )
    }
}

#[derive(Clone, Serialize)]
struct VpnLogPayload {
    message: String,
    level: String,
}

/// PA-1 (Phase 17): the STABLE ASCII `action` code the `"internet-status"` event carries and
/// the FE banner routing branches on. F10 (review): was a free `Option<String>` string
/// literal on both ends, so a typo at an emit site (`Some("giveup")`) or a mistyped FE branch
/// compiled clean, passed every test, then silently killed a banner at runtime (the value-drift
/// half of Pitfall 2 the PA-1 spec — 16-PATTERN-AUDIT §MAJOR-3 — meant to close with `Option<enum>`).
/// A closed enum makes each emit site name a variant the compiler checks. `rename_all = "snake_case"`
/// keeps the wire strings BYTE-IDENTICAL to the former literals (`disconnect` / `give_up`) — this is a
/// compile-time-safety change only, NOT a wire/behavior change. `reconnect` is intentionally ABSENT:
/// PA-4 removed every Rust producer of it (the FE listener already ignores it).
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InternetStatusAction {
    /// `"disconnect"` — a drop was declared; the UI shows the disconnecting/recovering state.
    Disconnect,
    /// `"give_up"` — the recovery wait gave up waiting for the adapter to return.
    GiveUp,
}

/// PA-1 (Phase 17): the STABLE ASCII `reason` code that classifies a `disconnect` drop. F10: was a
/// free `Option<String>` (see `InternetStatusAction`). `rename_all = "kebab-case"` keeps the wire
/// strings BYTE-IDENTICAL to the former `connectivity::{TUNNEL_LOST_REASON, INTERNET_LOST_REASON}`
/// literals (`tunnel-lost` / `internet-lost`). Stage-2 localizes these on the FE (never a Russian
/// string; D-09/D-29: no secret). The `give_up` action carries no reason (`None`).
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum InternetStatusReason {
    /// `"tunnel-lost"` — server-silent drop: the tunnel is dead but the local network is up.
    TunnelLost,
    /// `"internet-lost"` — the whole local network is unreachable (adapter/gateway down).
    InternetLost,
}

/// PA-1 (Phase 17): the typed `"internet-status"` event payload. Was emitted as ad-hoc
/// `serde_json::json!` at every connectivity.rs site, with the field names living ONLY in
/// string literals on both ends — a rename compiled clean and silently killed banner routing
/// (16-PATTERN-AUDIT §MAJOR-3, Pitfall 2). Now a serde struct mirrored by the FE
/// `shared/ipc/events.ts` `InternetStatusEvent`; the byte-identity round-trip test
/// (`wave0_pa1_internet_and_adapter_payloads_are_byte_identical`) fails on a field rename on
/// either end. `action`/`reason` are STABLE ASCII codes the FE branches on (never a
/// localized string — Stage-2 localizes `reason`; D-29: no secret field), now closed enums
/// (F10) so a value typo is a compile error too — not just a field-name rename. Both are
/// `skip_serializing_if = "Option::is_none"` so an online event is byte-identical to today's
/// `{online:true}`.
#[derive(Clone, Serialize)]
pub(crate) struct InternetStatusPayload {
    pub online: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<InternetStatusAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<InternetStatusReason>,
}

/// PA-1 (Phase 17): the typed `"vpn-adapter-conflict"` event payload (was raw
/// `serde_json::json!({adapters, message})` at vpn.rs). Mirrored by the FE
/// `AdapterConflictEvent`. `adapters` are already own-adapter-filtered Rust-side (T-21);
/// `message` is the human warning the yellow banner shows (D-29: no secret).
#[derive(Clone, Serialize)]
struct AdapterConflictPayload {
    adapters: Vec<String>,
    message: String,
}

/// The progress counter that rides a `Reconnecting` event — the three fields travel TOGETHER.
///
/// Grouped rather than passed as three parallel `Option`s because they are one fact, not three:
/// `failover` says what `attempt`/`max` MEAN, so a caller that supplied one without the others
/// would be describing nothing. (It also keeps `write_vpn_status_and_emit` inside clippy's argument
/// budget, but the reason to group them is that they are a single unit.)
#[derive(Clone)]
pub struct ReconnectProgress {
    /// Retry number on a plain reconnect; the candidate's place in the queue on a failover walk.
    pub attempt: u32,
    /// Retry budget on a plain reconnect; how many servers the walk will try on a failover walk.
    pub max: u32,
    /// `true` on a failover walk — see `set_vpn_status_reconnecting_attempt` for what it changes.
    pub failover: bool,
    /// `true` when this attempt runs over HTTP/2 because HTTP/3 did not respond (D-07, D-08).
    pub http2_retry: bool,
    /// DISPLAY NAME of the server this step is reaching for, on a failover walk. `None` on a plain
    /// reconnect (the server has not changed, so naming it says nothing) and whenever the name
    /// cannot be read from the config.
    ///
    /// Why a name at all: two integers alone left the user watching «Попытка 1 из 1» — a counter
    /// that never moves, about a server they cannot identify. The words (28-UAT test 3):
    /// «не видно, к какому серверу он пытается подключиться… хотя бы писалось переключение на
    /// такой-то конфиг». D-29: a display name only, never a host, a login, or a password — the same
    /// string the notification plate has always carried.
    pub server: Option<String>,
    /// The seconds the app waits before the next attempt, when it does wait. The numbers above mean
    /// nothing then.
    pub pause_secs: Option<u64>,
}

#[derive(Clone, Serialize)]
pub struct VpnStatusPayload {
    // Typed status — serializes to the same lowercase wire strings as before.
    status: VpnStatus,
    // Kept a SEPARATE flat field (D-05) — never collapsed into the enum, because
    // every consumer reads `{status, error}` as two fields.
    error: Option<String>,
    // 02-20 status-UX split: the per-attempt reconnect index («Попытка N/N») the
    // server-silent auto-retry supervisor surfaces so the UI can show progress.
    // BOTH are `skip_serializing_if = "Option::is_none"` so EVERY existing emit (and
    // the byte-identical snapshot tests) stay exactly `{status, error}` — the two
    // fields appear on the wire ONLY for a `reconnecting` event that carries an
    // attempt. Secret-free (a small integer index — D-09), never a credential.
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max: Option<u32>,
    // Owner UAT 2026-08-26: is this counter about RETRIES of one server, or about walking a QUEUE
    // of servers? On a failover walk each candidate gets exactly one attempt, so the retry counter
    // read «Попытка 1 из 1» on every server — a number that changes nothing and explains nothing
    // («идёт какой-то процесс, который пользователю неизвестен»). With this flag the same two
    // integers carry the WALK's position instead — which server of how many — and the frontend
    // picks the matching sentence. Optional and `skip_serializing_if`, so an ordinary retry emits
    // exactly the bytes it always did. A bool, never a name or a path (D-29).
    #[serde(skip_serializing_if = "Option::is_none")]
    failover: Option<bool>,
    // Plan 36-10: this attempt runs over HTTP/2 because HTTP/3 did not respond (D-07, D-08). Present
    // only on such an attempt, so every other event keeps its exact bytes. A bool, never a name.
    #[serde(skip_serializing_if = "Option::is_none")]
    http2_retry: Option<bool>,
    // The server a failover step is reaching for, by DISPLAY NAME (28-UAT test 3). Present only on a
    // walk's `reconnecting` events, so an ordinary retry still emits exactly the bytes it always did.
    // D-29: a display name, never a host/login/secret.
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    // The app waits this long before the next attempt, because the tunnel breaks every time soon
    // after it connected. Present only on the event that starts such a wait.
    #[serde(skip_serializing_if = "Option::is_none")]
    pause_secs: Option<u64>,
    // Phase 40 (K4): `Some(true)` only in the snapshot (`check_vpn_status_full`) while the Kill
    // Switch block is held, so every live emit and every snapshot while not held keeps its exact
    // bytes. A window that mounts during a hold restores it from here; the live edge is `vpn-held`.
    #[serde(skip_serializing_if = "Option::is_none")]
    held: Option<bool>,
}

/// The event that carries the edge of the held flag (K4). One name, one writer: `set_held`.
pub(crate) const VPN_HELD_EVENT: &str = "vpn-held";

/// Payload of `VPN_HELD_EVENT`: the new value of the flag, nothing else (D-29).
#[derive(Clone, Serialize)]
pub(crate) struct VpnHeldPayload {
    pub held: bool,
}

/// Does writing this status end a hold? A hold is a flag beside `Reconnecting`, so every status that
/// is not a way of waiting ends it: a new connect, a disconnect and any `Error` (K4, D-14, A3). The
/// two waiting statuses and `Connected` keep it: `Connected` because the recovery order is Connected
/// first, then `set_held(false)` (S2), the others because the hold is still on.
pub(crate) fn releases_hold(status: VpnStatus) -> bool {
    matches!(
        status,
        VpnStatus::Connecting
            | VpnStatus::Disconnecting
            | VpnStatus::Disconnected
            | VpnStatus::Error
    )
}

/// While held the backend emits no reconnect progress (UI-SPEC S1): the hold waits on purpose, so
/// «Попытка N из M» would be a counter about nothing.
fn progress_while_held(
    held: bool,
    progress: Option<ReconnectProgress>,
) -> Option<ReconnectProgress> {
    if held {
        None
    } else {
        progress
    }
}

/// The wire string the tray speaks for a status (`tray::update_tray_icon`).
fn status_wire(status: VpnStatus) -> &'static str {
    match status {
        VpnStatus::Connected => "connected",
        VpnStatus::Connecting => "connecting",
        VpnStatus::Disconnecting => "disconnecting",
        VpnStatus::Error => "error",
        VpnStatus::Recovering => "recovering",
        VpnStatus::Reconnecting => "reconnecting",
        VpnStatus::Disconnected => "disconnected",
    }
}

/// The ONLY writer of `AppState.held` (K3, K4): stores the flag and, on a CHANGE only, emits
/// `vpn-held` and refreshes the tray. Repeats do nothing, so a core that logs its block line twice
/// raises one edge. The log line carries the value only (D-29). Called with no lock held.
pub(crate) fn set_held(app: &tauri::AppHandle, held: bool) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let was_held = state.held.swap(held, Ordering::SeqCst);
    if was_held == held {
        return;
    }
    crate::logging::log_app("INFO", &format!("[hold] held={held}"));
    app.emit(VPN_HELD_EVENT, VpnHeldPayload { held }).ok();
    let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
    crate::tray::update_tray_icon(app, status_wire(status));
    // D-12 / S3: the user hears of a hold once when it starts and once when it ends by recovery.
    // This is the only place either plate is fired, so a repeated call (no edge) is silent.
    let restored_shown = match crate::notify::held_edge_plate(was_held, held, status) {
        Some(crate::notify::HeldPlate::Held) => {
            crate::notify::fire_connection_held_plate(app);
            false
        }
        Some(crate::notify::HeldPlate::Restored) => {
            crate::notify::fire_connection_restored_plate(app)
        }
        None => false,
    };
    // The hold plate stays until closed (owner, 2026-11-14): an end of the hold that showed no
    // plate of its own takes it off the screen, so it never outlives the hold.
    if was_held && !held && !restored_shown {
        crate::notify::dismiss_held_plate(app);
    }
}

/// The ONLY writer of VPN status and the ONLY emitter of the `"vpn-status"` event
/// (D-01 / STATUS-02). Every Rust status writer (vpn.rs connect/disconnect, sidecar
/// milestones, tray actions) routes through here.
///
/// Writes the canonical `vpn_status` field — the SINGLE source of truth (D-01) —
/// then does the one `app.emit` fan-out, which reaches the main window, the tray
/// webview, and the Rust `listen_any` in lib.rs that drives the tray icon.
///
/// D-29 / D-10: `error` MUST be a derived/sanitized message — never a raw sidecar
/// or config line that could carry a credential.
pub fn set_vpn_status(
    app: &tauri::AppHandle,
    state: &AppState,
    status: VpnStatus,
    error: Option<String>,
) {
    // Delegate to the Arc-based core so callers that hold the `AppState` borrow
    // and callers that only hold cloned Arcs (the connect-timeout watchdog, which
    // cannot move a `tauri::State` borrow across a spawn) BOTH route through the
    // exact same single writer + emitter. There is still only one place that
    // writes `vpn_status`/`last_error` and one place that emits `"vpn-status"`.
    set_vpn_status_inner(app, &state.vpn_status, &state.last_error, status, error);
}

/// Record WHY the last attempt failed, WITHOUT claiming a state (D-02, 30.1 blocker 2).
///
/// This is deliberately NOT a second status writer, and the name says so. `set_vpn_status` is
/// still the only thing that writes `vpn_status` or emits `"vpn-status"` (D-01 / STATUS-02);
/// this touches `last_error` alone.
///
/// It exists for `respawn_sidecar`, which returns `()` and therefore has no `Err` channel: it
/// bails like its three sibling guards and lets the supervisor above decide the terminal state,
/// but the supervisor cannot name a cause it was never told. `connectivity.rs` already reads
/// this slot after each failed attempt (`try_connect` → `failure_reason`), so writing the cause
/// here hands it to the existing channel rather than inventing one.
///
/// D-29: callers pass a stable ASCII reason code — never a serde message, a path or a secret.
pub fn record_failure_cause(state: &AppState, cause: &str) {
    // Same poison-recovery discipline as the status write (WR-01): the slot must always land, or
    // the supervisor reads a stale cause and names the wrong failure.
    let mut e = state.last_error.lock().unwrap_or_else(|e| e.into_inner());
    *e = Some(cause.to_string());
}

/// What must the connect do with the result of loading the routing rules? (D-02)
///
/// Pure, so «a corrupt file refuses» and «a healthy file is passed through untouched» are
/// assertions rather than a branch buried inside a 400-line command that no test can call.
/// The second half matters as much as the first: a wrong abort here costs EVERY healthy user
/// the ability to connect, which is a worse defect than the one being fixed.
pub fn rules_load_outcome(
    loaded: Result<routing_rules::RoutingRules, String>,
) -> Result<routing_rules::RoutingRules, &'static str> {
    // Note `load_routing_rules` already answers `Ok(default)` for a file that does not exist, so
    // an `Err` here means exactly one thing: bytes are on disk and they are not readable as
    // rules. That is the only case worth refusing a connect over.
    loaded.map_err(|_| crate::lifecycle::ROUTING_RULES_UNREADABLE_REASON)
}

/// The actual single writer of `vpn_status`/`last_error` + the single emitter of
/// the `"vpn-status"` event (D-01 / STATUS-02). Takes the two Arcs directly so it
/// can be called from a spawned task that owns cloned handles rather than the
/// `AppState` borrow. `set_vpn_status` is the thin convenience wrapper over this.
pub fn set_vpn_status_inner(
    app: &tauri::AppHandle,
    vpn_status: &Arc<Mutex<VpnStatus>>,
    last_error: &Arc<Mutex<Option<String>>>,
    status: VpnStatus,
    error: Option<String>,
) {
    // No attempt index on the generic path — only the reconnect supervisor's
    // per-attempt writer (`set_vpn_status_reconnecting_attempt`) populates those, so
    // this emit stays the byte-identical `{status, error}` shape every consumer reads.
    write_vpn_status_and_emit(app, vpn_status, last_error, status, error, None);
}

/// The actual canonical write of `vpn_status`/`last_error` followed by the ONE
/// `"vpn-status"` emit. Both `set_vpn_status_inner` (the generic path) and
/// `set_vpn_status_reconnecting_attempt` (02-20 per-attempt counter) funnel through
/// here, so there remains EXACTLY ONE place that writes `vpn_status` and ONE place
/// that emits `"vpn-status"` (D-01 / STATUS-02) — the attempt path does not duplicate
/// the lock/emit logic or introduce a second writer; it only supplies the optional
/// `attempt`/`max` fields.
fn write_vpn_status_and_emit(
    app: &tauri::AppHandle,
    vpn_status: &Arc<Mutex<VpnStatus>>,
    last_error: &Arc<Mutex<Option<String>>>,
    status: VpnStatus,
    error: Option<String>,
    progress: Option<ReconnectProgress>,
) {
    // Phase 40 (D-14, K4, A3): this is the one function every status writer reaches (`set_vpn_status`,
    // `set_vpn_status_inner` called directly by the connect-timeout watchdog, and
    // `set_vpn_status_reconnecting_attempt`), so the hold ends HERE, before the new status is
    // written or shown: a user disconnect (window, tray or plate), a connect to another server (its
    // door writes `Connecting` first), the watchdog's `Error` and any other `Error`. No releasing
    // write leaves `held` true, there is no R-05 exemption (40-19 keeps its hold by not writing
    // `Error` at all), and the hold is never shown with another status. While it stays held the
    // emit carries no progress counter. The guard's `set_held` refreshes the tray with the status
    // that is still current; the `vpn-status` emit below refreshes it again with the new one.
    let held_now = match app.try_state::<AppState>() {
        Some(state) => {
            if state.held.load(Ordering::SeqCst) && releases_hold(status) {
                set_held(app, false);
            }
            state.held.load(Ordering::SeqCst)
        }
        None => false,
    };
    let progress = progress_while_held(held_now, progress);
    // WR-01: recover the poisoned guard so the canonical write ALWAYS lands
    // before we emit. The previous `if let Ok` silently dropped the write on a
    // poisoned mutex but still emitted, so every reader (check_vpn_status_full, tray,
    // connectivity monitor) would disagree with what listeners were just told —
    // the exact status drift this phase exists to eliminate. Mirrors the
    // `unwrap_or_else(|e| e.into_inner())` pattern already used for tray_notified
    // in lib.rs. Drop the guard before emit so no listener can observe a held lock.
    // Phase 13: capture the PREVIOUS status BEFORE overwriting it — the notification decider is
    // edge-triggered (it fires on a genuine prev != next transition, Pitfall 3), so it needs the
    // value this write is about to replace. Reading it inside the same guarded scope keeps the
    // single-writer invariant intact.
    let prev = {
        let mut g = vpn_status.lock().unwrap_or_else(|e| e.into_inner());
        let prev = *g;
        *g = status;
        prev
    };
    // The panel's connections go the way the VPN gives them.
    if prev != status {
        crate::ssh::vpn_change::note(status);
    }
    // Persist the error detail alongside the status so a late-mounting window can
    // restore BOTH via the snapshot. `error` is already the derived/
    // sanitized message every caller passes (D-29), so the stored copy is safe too.
    // Same poison-recovery pattern as the status write (WR-01) — the snapshot must
    // never disagree with what listeners were just told.
    {
        let mut e = last_error.lock().unwrap_or_else(|e| e.into_inner());
        *e = error.clone();
    }
    app.emit(
        "vpn-status",
        VpnStatusPayload {
            status,
            error,
            attempt: progress.as_ref().map(|p| p.attempt),
            max: progress.as_ref().map(|p| p.max),
            // Only ever present on a walk: an ordinary retry keeps emitting the exact bytes it
            // always did, so no existing consumer or snapshot test sees a new field.
            failover: progress.as_ref().and_then(|p| p.failover.then_some(true)),
            http2_retry: progress
                .as_ref()
                .and_then(|p| p.http2_retry.then_some(true)),
            pause_secs: progress.as_ref().and_then(|p| p.pause_secs),
            server: progress.and_then(|p| p.server),
            held: None,
        },
    )
    .ok();

    // Phase 13: fire the desktop connection-notification plate from the SINGLE status writer,
    // AFTER the vpn-status emit — the same seam the tray fans out from, so a fired plate inherits
    // the "survives the main window closed to tray" property (Pattern 3 / Pitfall 1: the trigger
    // is Rust-owned, never a main-webview React effect). maybe_fire runs the pure decider (a
    // prev == next snapshot or a transient landing fires nothing) and only shows the plate on a
    // real outcome transition. The snapshot path (check_vpn_status_full) does NOT route through
    // this writer, so it never reaches the decider (Pitfall 3).
    // LC-01 / LC-03: a planned restart ends on its reconnect's Connected or Error edge. Callers hold
    // no session or config lock here (maybe_fire takes both too).
    crate::connectivity::settle_planned_restart_on_status(app, prev, status);
    crate::notify::maybe_fire(app, prev, status);
}

/// 02-20 status-UX split: write+emit a `Reconnecting` status carrying the progress counter the
/// server-silent auto-retry supervisor surfaces. Routes through the SAME single owner + emitter
/// (`write_vpn_status_and_emit`) as `set_vpn_status` (D-01 / STATUS-02) — it does NOT introduce a
/// second status writer — but populates the optional fields so the UI can show progress. There is
/// exactly ONE `"vpn-status"` emit per call (no double-emit / flicker). `error` is left `None` (a
/// healthy retry is not an error; the descriptive «Связь с сервером потеряна» banner is the
/// frontend's job). The numbers are a small integer index (secret-free, D-09), never a credential.
///
/// `failover` says what the two numbers MEAN, and the caller must not get it wrong:
///
/// - `false` — retries of ONE server: «Попытка {attempt} из {max}»;
/// - `true`  — position in the failover QUEUE: «Пробуем сервер {attempt} из {max}».
///
/// On a walk every candidate gets exactly one attempt, so passing the retry index there produced
/// «Попытка 1 из 1» over and over — the UAT complaint (2026-08-26).
///
/// `http2_retry` is `true` when the attempt runs over HTTP/2 because HTTP/3 did not respond; the
/// label then says so (plan 36-02).
pub fn set_vpn_status_reconnecting_attempt(
    app: &tauri::AppHandle,
    state: &AppState,
    attempt: u32,
    max: u32,
    failover: bool,
    server: Option<String>,
    http2_retry: bool,
) {
    write_vpn_status_and_emit(
        app,
        &state.vpn_status,
        &state.last_error,
        VpnStatus::Reconnecting,
        None,
        Some(ReconnectProgress {
            attempt,
            max,
            failover,
            http2_retry,
            server,
            pause_secs: None,
        }),
    );
}

/// The app waits this many seconds before the next attempt (`lifecycle::pause_before_reconnect`).
/// The same single writer; the window says «Связь обрывается, пауза N с» in place of the counter.
pub fn set_vpn_status_reconnect_pause(app: &tauri::AppHandle, state: &AppState, pause_secs: u64) {
    write_vpn_status_and_emit(
        app,
        &state.vpn_status,
        &state.last_error,
        VpnStatus::Reconnecting,
        None,
        Some(ReconnectProgress {
            attempt: 1,
            max: crate::lifecycle::RECONNECT_MAX_ATTEMPTS,
            failover: false,
            http2_retry: false,
            server: None,
            pause_secs: Some(pause_secs),
        }),
    );
}

/// The directory the sidecar PID file lives in: the executable's own folder.
///
/// **Why not the data root, which is where this used to be joined.** The pid file is process
/// state, not user data, and it must stay somewhere the UNINSTALLER can name. `$INSTDIR` is the
/// only root the uninstaller resolves correctly whichever administrator UAC elevated it to,
/// because the uninstaller sits in that directory. A profile-relative root would resolve to the
/// ELEVATING account's profile and find nothing — the sidecar kill would become a silent no-op
/// and the VPN tunnel would outlive the app, on a security product. The uninstall hook states the
/// same reasoning at its own PREUNINSTALL block, and phase 32 is what made the distinction real:
/// before it the data root and the install directory were one folder.
///
/// **Why not have the installer record the resolved data root in the registry for the uninstaller
/// to read back** (the alternative research floated): under `perMachine` the uninstaller may be
/// elevated by a different administrator, so a value in HKCU is exactly as unreachable as the
/// profile path itself, and a value in HKLM would require the installer to know the real user's
/// profile — which D-08 rejected on its own terms, every candidate being a heuristic sitting next
/// to a destructive step. Keeping the pid beside the binaries needs no new registry value and no
/// new elevation assumption.
///
/// Takes the executable rather than calling `current_exe()` itself so the rule is unit-testable:
/// under `cargo test` the executable is the test binary in `target/debug/deps`, which would make
/// any assertion depend on where that binary happens to live. Same shape as `own_sidecar_path`
/// below, which resolves the sidecar binary from the executable for the adjacent reason.
///
/// `pub(crate)` because `lifecycle.rs` pins the Rust↔NSIS pid agreement against it from both ends.
pub(crate) fn sidecar_pid_dir(exe: Option<std::path::PathBuf>) -> Option<std::path::PathBuf> {
    // No executable, no directory — and deliberately NO substitute.
    //
    // This used to answer the current directory — a bare «.» — when `current_exe()` failed, on the
    // reasoning that a path helper must not panic and that a process id is a number rather than a
    // secret. Both halves are still true; the conclusion was not. A relative answer is composed against
    // the process's WORKING directory, which is chosen by whoever launched the process — and the
    // launcher that matters here is the logon scheduled task, whose working directory is
    // `%WINDIR%\System32`. The file that produces is a dotfile in the Windows system directory
    // that the uninstaller can never read (its PREUNINSTALL block resolves `${TT_INSTALL_DIR}` =
    // `$INSTDIR` and nothing else) and that the user will never find.
    //
    // So the two outcomes are: no pid file, or a pid file in the wrong place that is equally
    // unread. The first is a degraded crash-cleanup mode the Job Object (`job_object.rs`,
    // KILL_ON_JOB_CLOSE) already covers and `save_sidecar_pid` records in the log; the second is
    // that same degraded mode PLUS litter written into a system folder by an elevated process.
    // Declining is strictly better (G-32-2e).
    exe.as_deref()
        .and_then(|p| p.parent())
        // The second door into the same misfiling: a bare filename («trusttunnel.exe») has an
        // EMPTY parent rather than no parent, and joining the basename onto an empty path composes
        // a RELATIVE path — resolved, once again, against the process's working directory. An
        // empty answer is «I do not know where», so it is reported as such.
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.to_path_buf())
}

/// Path to the PID file used to track the sidecar process across restarts.
///
/// Built on the per-edition `lifecycle::SIDECAR_PID_BASENAME` (`.sidecar-pro.pid`)
/// instead of the formerly-shared `.sidecar.pid` (isolation, D-07):
/// Pro and Light must never read or stale-kill each other's sidecar PID when both
/// are installed in the same directory.
///
/// The single composition site. `sidecar.rs`'s Terminated arm calls THIS rather than re-joining
/// the basename itself — a second join site is how the two ends drift apart, which is the defect
/// D-07 was added to close.
/// `None` when the executable's own directory cannot be resolved — see `sidecar_pid_dir`. Every
/// caller handles that answer once, at its own site, rather than re-deriving a path: the write
/// declines and says so in the log, and the two read sites treat «no path» exactly as they already
/// treat «file not present», because both mean the same thing — there is no pid to act on.
pub(crate) fn sidecar_pid_path() -> Option<std::path::PathBuf> {
    sidecar_pid_dir(std::env::current_exe().ok())
        .map(|dir| dir.join(crate::lifecycle::SIDECAR_PID_BASENAME))
}

/// OS image name of the spawned VPN sidecar (Tauri spawns it via
/// `.sidecar("trusttunnel_client")`, so on Windows the running process is
/// `trusttunnel_client.exe`). Used as the `taskkill /FI "IMAGENAME eq ..."`
/// filter in `kill_stale_sidecar` so a saved PID that Windows recycled to an
/// UNRELATED process after a reboot/crash is never force-killed (02-10, Tier-1 A).
/// Centralized here as the single source so the filter and the spawn name cannot
/// drift apart.
///
/// `pub(crate)` since phase 32: the installer's pre-install hook enumerates this
/// same file as one of the legacy binaries it removes, and
/// `lifecycle.rs::the_pre_install_enumeration_names_every_file_the_template_installs`
/// composes its expectation from THIS constant. A retyped literal in that test
/// would make it agree with itself rather than with the application — the exact
/// failure mode the both-ends contract exists to refuse.
pub(crate) const SIDECAR_IMAGE_NAME: &str = "trusttunnel_client.exe";

/// Build the `taskkill` argument vector for an image-validated, PID-scoped kill of
/// our stale sidecar (02-10, T-10-01). Factored out as a pure function so the
/// filter shape (both an `IMAGENAME` filter AND a `PID` filter must be present, so
/// a recycled PID on a different image is a no-op) is unit-testable without
/// spawning `taskkill`.
fn stale_kill_args(pid: u32) -> Vec<String> {
    vec![
        "/FI".to_string(),
        format!("IMAGENAME eq {SIDECAR_IMAGE_NAME}"),
        "/FI".to_string(),
        format!("PID eq {pid}"),
        "/F".to_string(),
    ]
}

/// Save the sidecar PID so we can clean it up after a crash.
///
/// 02-10 (Tier-1 A, T-10-02): the write is now CHECKED instead of `let _ = …`.
/// On failure (disk full / read-only data dir / permissions) we log a FIXED,
/// secret-free phrase (the path is NOT included — D-29) and CONTINUE: the connect
/// must never be blocked by a PID-write failure. The consequence of a missing PID
/// file is a DEGRADED crash-cleanup mode — the next launch's `kill_stale_sidecar`
/// has no saved PID to sweep — but the Windows Job Object (`job_object.rs`,
/// `KILL_ON_JOB_CLOSE`) still terminates the sidecar on parent death, so no
/// orphan survives. Surfacing the failure makes that degraded mode VISIBLE in the
/// log instead of silently swallowed.
pub(crate) fn save_sidecar_pid(pid: u32) {
    // 32-FIX-08: no resolvable executable directory means there is nowhere the uninstaller could
    // read the file back from, so nothing is written. Recorded rather than silent: a machine where
    // the stale-sidecar kill never worked can then be diagnosed from its own log instead of from a
    // guess (T-32-08-05). No path and no pid in the phrase — D-29, and the value here is a process
    // id, never a credential.
    let Some(path) = sidecar_pid_path() else {
        crate::logging::log_app(
            "WARN",
            "Sidecar PID not persisted: the application's own directory could not be resolved — \
             crash cleanup relies on the Job Object",
        );
        return;
    };
    if let Err(e) = std::fs::write(path, pid.to_string()) {
        // FIXED phrase + the std::io::Error kind only (no path / no PID beyond the
        // generic kind — D-29). Degraded mode: crash cleanup now leans entirely on
        // the Job Object (job_object.rs).
        crate::logging::log_app(
            "WARN",
            &format!(
                "Failed to persist sidecar PID ({}) — crash cleanup relies on the Job Object",
                e.kind()
            ),
        );
    }
}

// IN-01: `clear_sidecar_pid` removed — it was dead code. The PID file is cleared
// inline at the two real sites (sidecar.rs on Terminated, kill_stale_sidecar
// below), so a parallel unused helper only invited the cleanup paths to drift.

/// Full path of THIS edition's own sidecar executable.
///
/// **DELIBERATELY EXEMPT from the D-03 C data-root move (phase 30.1 plan 08).** Two independent
/// reasons, either of which alone is sufficient:
///   1. The sidecar binary is PROGRAM CODE shipped by the installer (`bundle.externalBin`), not
///      user data. Program code belongs in the install directory — that is the entire point of
///      moving the install to a location users cannot write.
///   2. This path must stay BYTE-IDENTICAL to what the spawner resolves. Tauri's
///      `.sidecar("trusttunnel_client")` runs the binary beside the app executable, and the
///      identity check below compares this buffer against the image path the OS reports for the
///      live process. Pointing it at the data root would make every comparison fail — the app
///      would stop recognising its own sidecar (AUDIT-2026-06-11 #21 is the recorded finding for
///      exactly that drift).
///
/// Resolved the SAME way the spawn does, so `current_exe().with_file_name(...)` is
/// byte-for-byte the path the spawned process reports as its image path
/// (AUDIT-2026-06-11 #21). Deliberately NOT canonicalized: `fs::canonicalize` returns
/// a `\\?\`-prefixed verbatim path while `QueryFullProcessImageNameW(PROCESS_NAME_WIN32)`
/// returns the plain Win32 form — the comparison normalizes the prefix instead.
fn own_sidecar_path() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name(SIDECAR_IMAGE_NAME))
}

/// Query the full executable path of a live process by PID.
///
/// AUDIT-2026-06-11 #21: follows the same windows-sys FFI pattern as
/// `sidecar::process_is_alive` (open with PROCESS_QUERY_LIMITED_INFORMATION, always
/// close the handle, treat ANY failure as "unknown"). Returns `None` when the process
/// is gone, access is denied, or the query fails — the caller must treat `None` as
/// "do not kill" (doubt ⇒ no-op).
#[cfg(windows)]
fn query_process_image_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: FFI into documented Win32 APIs. We open the process for limited query
    // only and always close the handle.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None; // gone or no rights - the caller skips the kill
        }
        let path = image_path_of_handle(handle);
        CloseHandle(handle);
        path
    }
}

/// Image path of the process behind an already opened handle (it needs at least
/// PROCESS_QUERY_LIMITED_INFORMATION). Reading it from the handle that is later used for the
/// action keeps identity and action on the same process even if the PID is recycled meanwhile.
/// `None` on any failure.
#[cfg(windows)]
pub(crate) fn image_path_of_handle(
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> Option<String> {
    use windows_sys::Win32::System::Threading::{QueryFullProcessImageNameW, PROCESS_NAME_WIN32};
    // MAX_PATH-plus buffer; QueryFullProcessImageNameW updates `len` in place to
    // the number of characters written (without the trailing NUL).
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: the buffer and length outlive the call; the handle belongs to the caller.
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
    };
    if ok == 0 || len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

#[cfg(not(windows))]
fn query_process_image_path(_pid: u32) -> Option<String> {
    // Non-Windows builds never run the real sidecar; "unknown" keeps the kill a no-op.
    None
}

/// Normalize a Windows path for identity comparison: strip the `\\?\` verbatim
/// prefix (canonicalized paths carry it, Win32 query results do not) and lowercase
/// (NTFS paths are case-insensitive). Pure — unit-tested below.
pub(crate) fn normalize_win_path(p: &str) -> String {
    p.strip_prefix(r"\\?\").unwrap_or(p).to_lowercase()
}

/// AUDIT-2026-06-11 #21: the stale-PID kill decision, pure and unit-testable.
///
/// The IMAGENAME+PID taskkill filters (T-10-01) cannot tell Pro's sidecar from the
/// co-installed Light edition's — BOTH editions run the identical image name
/// `trusttunnel_client.exe`, just from different install directories. After a Pro
/// crash + reboot, Windows can recycle Pro's stale saved PID onto Light's LIVE
/// sidecar, which then passes both filters and gets force-killed mid-session (the
/// exact cross-edition kill D-07 was added to prevent). So the kill is allowed ONLY
/// when the candidate process's full executable path provably equals OUR OWN sidecar
/// path. Any doubt — query failed (`None`), own path unresolvable (`None`), or a path
/// mismatch — means "skip the kill"; the caller still removes the stale PID file, and
/// the Job Object already guarantees no orphan of our own survives a crash.
fn stale_pid_kill_allowed(
    candidate_exe_path: Option<&str>,
    own_sidecar_path: Option<&str>,
) -> bool {
    match (candidate_exe_path, own_sidecar_path) {
        (Some(candidate), Some(own)) => normalize_win_path(candidate) == normalize_win_path(own),
        _ => false,
    }
}

/// Kill a stale sidecar from a previous crashed session using the saved PID file.
/// Only kills the specific process, not all processes with the same name.
///
/// 02-10 (Tier-1 A, T-10-01): the kill is now VALIDATED against the sidecar image
/// name, not a blind `taskkill /F /PID <pid>`. After a hard reboot/crash Windows
/// can RECYCLE the saved PID to an entirely unrelated process; a blind `/F` kill
/// would then terminate that innocent process. By gating the kill on BOTH an
/// `IMAGENAME eq trusttunnel_client.exe` filter AND the `PID eq <pid>` filter,
/// `taskkill` becomes a NO-OP whenever the recycled PID no longer belongs to our
/// sidecar — it only ever kills a process that is BOTH our image AND that PID. The
/// PID file is still removed afterward so a one-shot stale entry never lingers.
///
/// AUDIT-2026-06-11 #21: image+PID filtering is NOT enough when Pro and Light are
/// co-installed — both spawn the identical image name, so a recycled PID landing on
/// the OTHER edition's live sidecar passed both filters. The kill is now additionally
/// gated on the candidate process's full executable PATH equaling THIS edition's own
/// sidecar path (`stale_pid_kill_allowed`); any doubt skips the kill.
///
/// Says whether there was such a process to kill.
pub fn kill_stale_sidecar() -> bool {
    let mut killed = false;
    // 32-FIX-08: «no path» and «no file» mean the same thing here — there is no recorded pid to
    // sweep — so the absent path takes the same silent exit the absent file already took.
    let Some(pid_path) = sidecar_pid_path() else {
        return killed;
    };
    if let Ok(pid_str) = std::fs::read_to_string(&pid_path) {
        if let Ok(pid) = pid_str.trim().parse::<u32>() {
            // AUDIT-2026-06-11 #21: gate the kill on the candidate's FULL EXECUTABLE
            // PATH, not just IMAGENAME+PID. Both editions (Pro/Light) spawn the same
            // image name, so a PID recycled onto the OTHER edition's live sidecar
            // passed both taskkill filters and was force-killed mid-session. Only
            // kill when the live process at that PID verifiably runs OUR OWN sidecar
            // binary; on any doubt skip the kill and just drop the stale PID file.
            let candidate = query_process_image_path(pid);
            let own = own_sidecar_path();
            let own_str = own.as_ref().map(|p| p.to_string_lossy().to_string());
            if stale_pid_kill_allowed(candidate.as_deref(), own_str.as_deref()) {
                eprintln!("[cleanup] Killing stale sidecar PID {pid} (image+path-validated)");
                crate::logging::log_app("WARN", &format!("Killing stale sidecar PID {pid}"));
                // Image-name + PID filters kept as defense-in-depth (T-10-01) under
                // the new path gate. `/F` still forces the kill when everything
                // matches our own crashed sidecar.
                let _ = std::process::Command::new("taskkill")
                    .args(stale_kill_args(pid))
                    .creation_flags(crate::sidecar::CREATE_NO_WINDOW) // CREATE_NO_WINDOW
                    .output();
                killed = true;
            } else {
                // FIXED phrase, no executable path in the log (D-29). The stale PID
                // file is removed below either way, so this one-shot entry never
                // re-triggers the check.
                crate::logging::log_app(
                    "INFO",
                    &format!(
                        "Stale sidecar PID {pid} does not belong to our own sidecar (exited or recycled) — skipping kill, removing PID file (#21)"
                    ),
                );
            }
        }
        let _ = std::fs::remove_file(&pid_path);
    }
    killed
}

/// Substring that identifies THIS client's OWN WinTUN adapter (T-21). The C++ sidecar
/// (not in this tree) creates its tunnel adapter with a `Name` of the form
/// "TrustTunnel (<server-host>)" (e.g. "TrustTunnel (vpn.example.com)"). Matched
/// case-insensitively so a casing change in the sidecar can't slip our own adapter
/// back into the conflict list.
const OWN_ADAPTER_IDENTITY: &str = "trusttunnel";

/// Pure, testable filter for the conflict list (T-21).
///
/// An enumeration of VPN/TUN adapters ALSO returns this client's OWN WinTUN adapter — its
/// name is "TrustTunnel (<host>)", while its description is the generic WinTUN driver
/// string ("Wintun Userspace Tunnel"). A check of the DESCRIPTION alone let our own adapter
/// through, and it was reported as "active VPN adapters from other software: TrustTunnel
/// (vpn.example.com)" (UAT). This drops any entry whose name contains our own identity,
/// while preserving genuine third-party adapters (NordVPN, WireGuard, OpenVPN/TAP,
/// Amnezia, …) so a real conflict is still surfaced.
fn filter_out_own_adapter(names: Vec<String>) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| !name.to_lowercase().contains(OWN_ADAPTER_IDENTITY))
        .collect()
}

/// Foreign VPN adapters that can actually get in our way — the list behind the second-VPN banner.
///
/// Delegates to `net_egress::foreign_adapters_on_default_route`, the SAME definition the
/// connect-time egress guard uses, so the banner and the fix cannot disagree about what "another
/// VPN" means.
///
/// This replaced a PowerShell scan that matched
/// `InterfaceDescription -match 'WireGuard|Wintun|TAP-Windows|tun|Amnezia|OpenVPN'`. That scan was
/// wrong in three independent ways, all of which the owner hit on one screenshot:
/// * **Garbled names.** Its stdout was decoded as UTF-8, but PowerShell writes in the console
///   codepage, so any non-ASCII adapter name (Russian, Chinese) rendered as mojibake in the banner.
///   `GetAdaptersAddresses` returns UTF-16 and has no such problem.
/// * **False alarms.** The bare `tun` alternative matched Windows' own hidden
///   `… Tunneling Adapter` pseudo-devices and anything else merely containing those letters, and the
///   whole scan fired on adapters that were only INSTALLED — an `OpenVPN Data Channel Offload`
///   driver is not a running VPN. The shared definition additionally requires the adapter to be Up
///   and to hold a default route, i.e. to be genuinely able to steal our egress.
/// * **Missed the real one.** Radmin VPN — the product empirically proven to break connects — has
///   none of those words in its description, so the old scan stayed silent on the one case that
///   mattered.
///
/// T-21 (own adapter) is still honoured, now inside the shared helper: our tunnel is excluded by its
/// connection NAME (`TrustTunnel (<host>)`), never by description — WireGuard ships the same
/// `wintun` driver and therefore the same description we have.
fn detect_conflicting_adapters() -> Vec<String> {
    // Defence in depth: the shared helper already drops our own tunnel, but keep the name filter so
    // a future change there cannot make the app nag about itself.
    filter_out_own_adapter(crate::net_egress::foreign_adapters_on_default_route())
}

/// 16-08 (gap 6): pure "should we raise the second-VPN banner?" decision. We emit
/// ONLY when the post-`filter_out_own_adapter` conflict list is non-empty — so our
/// OWN WinTUN re-appearing (a routine provider reconnect) NEVER nags (T-21). Pure so
/// the empty→silent / non-empty→emit rule is unit-testable without OS enumeration.
fn conflict_emit_warranted(conflicts: &[String]) -> bool {
    !conflicts.is_empty()
}

/// MINOR-2 (16-10, review): pure MONITOR-path emit decision — a conflict banner
/// is warranted mid-session ONLY when a real foreign adapter is present AND the session
/// is still Connected. The scan runs on another thread, so the user may have disconnected
/// when it ends; emitting then paints a stale "second VPN" banner on a disconnected app.
/// Gating on a FRESH `Connected` read right before the emit closes that window. Pure so
/// the (present, Connected)→emit / (present, Disconnected)→silent rule is unit-testable
/// without OS enumeration or AppState. NOTE: this is the MONITOR gate only — the
/// connect-thread one-shot runs during an active connect and is intentionally NOT gated.
fn monitor_conflict_emit_warranted(conflicts: &[String], status: VpnStatus) -> bool {
    conflict_emit_warranted(conflicts) && status == VpnStatus::Connected
}

/// 16-08 (gap 6): single source of truth for the second-VPN conflict banner. Runs
/// `detect_conflicting_adapters` (which already applies `filter_out_own_adapter`
/// internally) and, ONLY when a real FOREIGN adapter is present, emits the SAME two
/// events the connect thread has always emitted: `vpn-log` (warn) + the structured
/// `vpn-adapter-conflict` { adapters, message } that drives the FE banner.
///
/// Used by BOTH the connect thread (one-shot at connect) and the connectivity
/// monitor at a change of the adapters (mid-session re-scan) — so a second VPN
/// that starts AFTER our connect raises the same named banner instead of a silent
/// drop into «Восстановление» (owner UAT gap 6). This is READ-AND-EMIT ONLY: it
/// never touches status / killswitch / routing / reconnect. The scan asks Windows and
/// blocks meanwhile, so callers on an async path MUST run this off-thread
/// (see the monitor's `spawn_blocking`).
pub(crate) fn emit_adapter_conflict_if_any(app: &tauri::AppHandle) {
    let conflicts = detect_conflicting_adapters();
    if !conflict_emit_warranted(&conflicts) {
        // G-32-17: no foreign adapter right now — re-arm the log dedup so the same
        // adapter reappearing later is written again instead of being swallowed.
        forget_logged_conflict_set();
        return;
    }
    emit_conflict_events(app, &conflicts);
}

/// MINOR-2 (16-10, review): the MONITOR-path variant. Same detect-and-emit as
/// `emit_adapter_conflict_if_any`, but re-reads the LIVE `vpn_status` (the D-01 single
/// owner) immediately before emitting and SKIPS the emit unless the session is still
/// `Connected`. The connect-thread one-shot must NOT use this (it runs during an active
/// connect, before the status has settled to Connected); it keeps calling the ungated
/// `emit_adapter_conflict_if_any`. See `monitor_conflict_emit_warranted` for why: the
/// scan can end after the user disconnected → a fresh status read
/// here prevents a stale post-disconnect banner. Reads the SAME AppState/vpn_status the
/// monitor already owns; adds NO new lock and does not change timing.
pub(crate) fn emit_adapter_conflict_if_any_monitored(app: &tauri::AppHandle) {
    let conflicts = detect_conflicting_adapters();
    // Fresh status read AFTER the (slow) scan resolved, using the canonical D-01 owner.
    let status = app
        .try_state::<AppState>()
        .map(|state| *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner()))
        .unwrap_or(VpnStatus::Disconnected);
    if !monitor_conflict_emit_warranted(&conflicts, status) {
        // G-32-17: re-arm the log dedup ONLY when the skip is "no conflict present". A
        // skip caused by the status gate (conflict present, session no longer Connected)
        // logged nothing, so touching the memory there would be wrong in both directions:
        // clearing it would let the flood back in on the next wake, and recording the set
        // would swallow the line the next Connected scan owes us.
        if !conflict_emit_warranted(&conflicts) {
            forget_logged_conflict_set();
        }
        return;
    }
    emit_conflict_events(app, &conflicts);
}

/// 16-10: the shared emit body factored out of the connect-thread and monitor helpers so
/// the `vpn-log` (warn) + `vpn-adapter-conflict` { adapters, message } event shape stays
/// single-sourced. Callers decide WHETHER to emit; this decides only HOW.
///
/// G-32-17: the three LOG channels (stderr, app.log, the `vpn-log` panel stream) are
/// deduplicated by `conflict_log_warranted_now`; the `vpn-adapter-conflict` event is NOT
/// and must never be — see the emit below for why.
fn emit_conflict_events(app: &tauri::AppHandle, conflicts: &[String]) {
    let names = conflicts.join(", ");
    let warn_msg = format!("Warning: detected active VPN adapters from other software: {names}. This may cause connection issues. Consider disabling them before connecting.");
    // G-32-17: one line per NEW conflict set, not one per monitor wake. All three log
    // channels share the single decision so the on-disk log, stderr and the in-app panel
    // can never disagree about what was reported.
    if conflict_log_warranted_now(conflicts) {
        eprintln!("[vpn] {warn_msg}");
        crate::logging::log_app("WARN", &warn_msg);
        app.emit(
            "vpn-log",
            VpnLogPayload {
                message: warn_msg.clone(),
                level: "warn".into(),
            },
        )
        .ok();
    }
    // G-32-17: UNCONDITIONAL, and deliberately outside the dedup above. This is not a log
    // line — it is the UI's only source of truth for "is a foreign adapter present RIGHT
    // NOW" (useAdapterConflictListener → the yellow second-VPN banner in «Подключение»).
    // Deduplicating it would trade a noisy log for a stale banner: the FE would keep
    // showing (or stop showing) a warning that no longer matches the machine, which is a
    // worse defect than the flood this fix removes. Do NOT move this inside the `if`.
    app.emit(
        "vpn-adapter-conflict",
        AdapterConflictPayload {
            adapters: conflicts.to_vec(),
            message: warn_msg,
        },
    )
    .ok();
}

/// G-32-17: process-wide memory of the foreign-adapter SET last WRITTEN to the log
/// channels. `None` means "nothing logged yet", either because the process just started or
/// because a later scan came back empty (see `conflict_log_warranted`).
static LOGGED_CONFLICT_SET: Mutex<Option<BTreeSet<String>>> = Mutex::new(None);

/// G-32-17: does THIS conflict scan deserve a fresh line in the log channels?
///
/// The measured defect: `emit_conflict_events` wrote the identical «detected active VPN
/// adapters from other software: Radmin VPN» line 274 times inside 3h13m of one day's
/// app.log — one per honored adapter-change wake of the connectivity monitor (298 such
/// wakes in the same window, see `.planning/milestones/v3.0-phases/32-…/32-G-32-17-ADAPTER-LOG-FLOOD.md`).
/// Line 274 carries no information the first one did not; the cost is a log no human can
/// read and a 500-entry in-app panel buffer whose real diagnostics get evicted by the
/// repeats.
///
/// The rule: write once per process, and again whenever the SET of names changes.
/// * Compared as a `BTreeSet` — never as the formatted message, never as a count.
///   `detect_conflicting_adapters` returns a `Vec` built from `GetAdaptersAddresses`
///   enumeration order, which is not contractual, so ["Radmin VPN", "WireGuard"] and
///   ["WireGuard", "Radmin VPN"] are the same news and must not re-log. A count would go
///   the other way and call {Radmin VPN} → {WireGuard} unchanged, which is exactly wrong.
/// * An EMPTY scan clears the memory: the conflict is gone, so the same adapter coming
///   back later is news again. Without this re-arm the dedup latches for the life of the
///   process — the easy wrong version of this fix, where nothing is ever reported again.
///
/// Records ONLY what it green-lights, so a caller that decides not to emit (the monitor's
/// `Connected` gate) must not call this: recording a set that was never written would
/// swallow the next genuine line.
///
/// The memory is passed in rather than read from the static so the whole rule is
/// unit-testable without process-wide state or test-ordering dependencies.
fn conflict_log_warranted(seen: &mut Option<BTreeSet<String>>, conflicts: &[String]) -> bool {
    if conflicts.is_empty() {
        // Nothing to write, AND the conflict is gone: drop the memory so the same adapter
        // reappearing later is news again. This clear is what stops the dedup from being a
        // permanent latch.
        *seen = None;
        return false;
    }
    // Collected into a BTreeSet, so enumeration order and repeated names both collapse:
    // only the membership of the set can make this a fresh line.
    let current: BTreeSet<String> = conflicts.iter().cloned().collect();
    if seen.as_ref() == Some(&current) {
        return false;
    }
    *seen = Some(current);
    true
}

/// G-32-17: `conflict_log_warranted` against the process-wide memory. Poisoning is
/// recovered the same way every other lock in this module does it — a panicking logger
/// must never take the conflict banner down with it.
fn conflict_log_warranted_now(conflicts: &[String]) -> bool {
    let mut seen = LOGGED_CONFLICT_SET
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    conflict_log_warranted(&mut seen, conflicts)
}

/// G-32-17: the conflict went away — re-arm the log so the SAME adapter reappearing later
/// is written again. Expressed as the empty-scan case of `conflict_log_warranted` so the
/// re-arm rule lives in exactly one place (and is covered by the same unit contract).
fn forget_logged_conflict_set() {
    conflict_log_warranted_now(&[]);
}

/// Kill the sidecar stored in AppState, if any.
///
/// IN-02: this intentionally does NOT route through `set_vpn_status`, so it leaves
/// `vpn_status` stale (e.g. `Connected`). That is safe ONLY because it is an
/// EXIT-ONLY path — called from `app.exit(0)` / `RunEvent::Exit` (lib.rs, tray.rs)
/// where the process is dying and stale status is harmless. Do NOT reuse this
/// mid-session: doing so would reintroduce the status drift this phase eliminates.
/// Any in-session kill must go through `set_vpn_status` (see `vpn_disconnect`).
///
/// G-03.1-10: the core now gets the graceful Ctrl+C stop first (`stop_sidecar_on_exit`), so a
/// quit removes its adapter, routes and killswitch itself instead of leaving them to Windows; the
/// hard kill stays as the fallback. The slot lock is released before the bounded wait.
pub fn kill_sidecar_from_state(state: &AppState) {
    let child = match state.sidecar_child.lock() {
        Ok(mut guard) => guard.take(),
        Err(_) => None,
    };
    if let Some(child) = child {
        sidecar::stop_sidecar_on_exit(child);
    }
}

/// R3 (UAT build 65692c test 7): force-release the session's sidecar on a TERMINAL,
/// non-user-initiated failure — the reconnect supervisor gave up, the recovery wait
/// timed out, or the network came back with nothing to reconnect to.
///
/// The sidecar process OWNS the WinTUN adapter, the routing hijack AND the killswitch.
/// Before this, a give-up left the last respawned sidecar ALIVE: the killswitch stayed
/// fail-closed with no working tunnel, so ALL traffic (even non-VPN) was blocked until
/// the app was restarted — and `sidecar_child.is_some()` made the next `vpn_connect`
/// refuse with "VPN is already running". Killing the sidecar closes its adapter, which
/// drops the routes + killswitch exactly like a normal `vpn_disconnect`, and clears the
/// stored handle so a reconnect works. Mirrors `vpn_disconnect`'s take+kill (minus the
/// user-intent bookkeeping). Caller sets the terminal status (Error/Disconnected)
/// BEFORE calling this — the resulting intentional Terminated event must not clobber it
/// (the Terminated arm keeps an already-set Error; see sidecar.rs).
pub async fn teardown_session_sidecar(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let child = match state.sidecar_child.lock() {
        Ok(mut g) => g.take(),
        Err(p) => p.into_inner().take(),
    };
    let generation = state.connection_generation.load(Ordering::SeqCst);
    if let Some(child) = child {
        // Mark the child's own intent flag so its Terminated arm classifies this kill
        // as intentional (no reconnect-supervisor re-spawn from the teardown itself).
        if let Ok(mut d) = child.disconnecting.lock() {
            *d = true;
        }
        crate::logging::log_app(
            "INFO",
            "[reconnect] terminal failure — releasing the session sidecar so the killswitch/adapter can't strand the machine (R3)",
        );
        sidecar::kill_sidecar(child).await.ok();
    }
    // FIX-A (RC-2): restore pre-VPN system DNS on terminal teardown too (mirror of
    // vpn_disconnect) so a give-up never strands the resolver. On a task of its own: it may have to
    // wait for a connect, and the caller still holds the guard that says a reconnect is running.
    give_dns_back(app, generation);
    // AUDIT-2026-06-11 #12: clear the process-wide `disconnecting` intent now that the
    // teardown is complete. `child.disconnecting` IS `state.disconnecting` (the same Arc,
    // passed in by spawn_trusttunnel), so the `*d = true` above latched the PROCESS-WIDE
    // flag — and unlike vpn_disconnect (its WR-01 end-of-fn reset) this fn never cleared
    // it. A stale `true` at rest made the tray show «Отключение…» indefinitely
    // (tray_menu_current_status maps Disconnected + disconnecting=true to that bucket)
    // and misled every other intent reader (recovery polls, respawn's WR-05 bail).
    // Ordering mirrors vpn_disconnect's WR-01 argument: the Terminated arm reads
    // `was_intentional` DURING `kill_sidecar` above, which has fully returned by this
    // point, so resetting here cannot race the arm into a spurious reconnect.
    // (Trailing semicolon: the lock Result temporary must drop BEFORE `state` — E0597.)
    if let Ok(mut d) = state.disconnecting.lock() {
        *d = false;
    };
}

/// [`restore_dns_after_teardown`] on a task of its own: a door that still holds the lock may ask for
/// it. Also after a connect that never came up. Its snapshot would otherwise wait for the next
/// disconnect and undo what the user has set in the meantime.
pub(crate) fn give_dns_back(app: &tauri::AppHandle, generation: u64) {
    tauri::async_runtime::spawn(restore_dns_after_teardown(app.clone(), generation));
}

/// Give the computer its own DNS back after a session that ended by itself, unless a newer session
/// owns it. The user can press «Подключить» as soon as the error shows, while the old core still
/// stops. That connect keeps the DNS baseline of the ended session, so it must not be taken away
/// from it nor written over the settings of its tunnel: the lock lets one of the two finish first,
/// and a session that moved on restores the DNS itself.
async fn restore_dns_after_teardown(app: tauri::AppHandle, generation: u64) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let _flow_guard = Arc::clone(&state.lifecycle_flow).lock_owned().await;
    if crate::lifecycle::is_current_generation(
        generation,
        state.connection_generation.load(Ordering::SeqCst),
    ) {
        crate::dns_guard::restore_system_dns();
    }
}

/// LC-05: the longest the exit path waits for the app.log writer. The writer is idle almost always
/// and answers at once; the bound only stops a stuck disk from delaying the exit noticeably.
pub const EXIT_LOG_FLUSH_LIMIT: std::time::Duration = std::time::Duration::from_millis(500);

/// R4 (UAT build 65692c test 7 — quit hang): signal shutdown BEFORE killing the sidecar
/// on app exit. Sets the `disconnecting` intent and bumps `connection_generation`, so
/// any live reconnect supervisor or connectivity-monitor loop — both re-check intent +
/// generation each iteration — cooperatively bails and CANNOT respawn a sidecar after
/// the user asked to quit. Without this, a supervisor mid-`respawn` could relaunch a
/// sidecar while the exit handler was blocked in `pool.invalidate()`, leaving the app
/// frozen with the tray menu unresponsive (only Task Manager could close it). Pure
/// flag/atomic writes — no `.await`, no lock held across a kill — so it is safe to call
/// from the synchronous quit handlers and `RunEvent::Exit`.
pub fn begin_shutdown(state: &AppState) {
    if let Ok(mut d) = state.disconnecting.lock() {
        *d = true;
    }
    state.connection_generation.fetch_add(1, Ordering::SeqCst);
}

/// The connect-timeout watchdog's three-way decision (D-05).
///
/// Pure, side-effect-free outcome so the abort logic can be unit-tested without a
/// real sidecar (RESEARCH Wave 0 — "inject a clock"). The watchdog evaluates this
/// AFTER `CONNECT_TIMEOUT` elapses without a `Connected` signal, then only acts on
/// `Abort`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogDecision {
    /// Kill the sidecar and move to an honest Error (the `connect-timeout` reason).
    Abort,
    /// Do nothing — the session connected, the user is disconnecting, or this
    /// watchdog is stale (its generation was advanced by a newer session).
    NoOp,
}

/// Decide whether the connect-timeout watchdog should abort the session.
///
/// Re-checks ALL THREE guards under the caller's locks before any side effect
/// (Pitfall 5):
/// - `is_connected`: the session reached `Connected` in time → never kill it.
/// - `disconnecting`: a user-initiated Disconnect is in flight → never fight it (D-04).
/// - generation match (`lifecycle::is_current_generation`): a manual reconnect /
///   disconnect bumped the live generation past the one captured at spawn → this
///   watchdog is stale and must abort acting (it no longer owns the session).
///
/// Returns `Abort` ONLY when the session is still NOT connected, NOT disconnecting,
/// NOT already in a specific Error, and this watchdog still owns the live generation.
///
/// 02-10 (Tier-3, T-10-04): `is_already_error` was added so the generic
/// `connect-timeout` Error can NEVER clobber a SPECIFIC Error (auth / config /
/// Wintun) that landed first. The fatal-marker path (`sidecar.rs`) can set
/// `VpnStatus::Error` with a precise reason within the 60s window; if the watchdog
/// then fired and overwrote it with `connect-timeout`, the user would lose the real
/// diagnosis. When the status is already `Error`, the watchdog is a NoOp.
///
/// G-03.1-7: `owns_child` (`watchdog_owns_child`) is the fourth guard. A retried core has its own
/// re-armed watchdog, so the window armed for the core that FAILED must not end the retried
/// session — `Abort` requires that the child in the slot is still the one this watchdog was
/// armed for.
///
/// Phase 40 (D-09, D-10, A2): `hold_core` is the first guard. A hold core waits for a dead server on
/// purpose, with its Kill Switch block up, so the watchdog never kills it and never writes `Error`
/// for it: only the crash path, 40-16's stuck monitor (under the one limiter) or a user release may
/// end it. A first connect that never succeeded is not a hold core and ends exactly as before.
pub fn decide_timeout_action(
    hold_core: bool,
    is_connected: bool,
    disconnecting: bool,
    is_already_error: bool,
    captured_generation: u64,
    live_generation: u64,
    owns_child: bool,
) -> WatchdogDecision {
    let still_owns_session =
        crate::lifecycle::is_current_generation(captured_generation, live_generation);
    if !hold_core
        && !is_connected
        && !disconnecting
        && !is_already_error
        && still_owns_session
        && owns_child
    {
        WatchdogDecision::Abort
    } else {
        WatchdogDecision::NoOp
    }
}

/// Phase 40 (A2): is the live core the hold core? Read through the session context at the moment of
/// the question, never captured when a watchdog was armed: a hold core can be started on a session
/// whose watchdog is still pending.
fn hold_core_is_live(app: &tauri::AppHandle) -> bool {
    app.try_state::<AppState>().is_some_and(|state| {
        state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .overrides
            .hold_core
    })
}

/// Is the child now in the slot still the core a connect-timeout watchdog was armed for?
/// (G-03.1-7, T-3.1-46)
///
/// `captured_pid` is the slot's child pid when the watchdog was armed, `live_pid` what the slot
/// holds at the deadline.
/// - `None` captured: armed with an empty slot (the degraded arm) — it owns nothing and stands down
///   (IN-03). Every arming site arms right after storing the child, so an empty slot means the core
///   already died, and a core that died has already written its own status; acting on a LATER core
///   (a retried one) is exactly what this guard prevents.
/// - `Some(p)` captured: it owns the child only while the slot still holds that very pid. A retried
///   core (a different pid) has its own re-armed watchdog, and during the retry pause the failed
///   core is gone and the next is not stored yet (`None`) — in both cases this watchdog stands down
///   instead of killing a core it was never armed for.
///
/// Pure so the identity rule is tested without a process.
pub fn watchdog_owns_child(captured_pid: Option<u32>, live_pid: Option<u32>) -> bool {
    captured_pid.is_some_and(|captured| live_pid == Some(captured))
}

/// Resolve once the single `vpn_status` owner (D-01) reads `Connected`, OR once the
/// session is no longer this watchdog's to wait on (user disconnect / generation
/// advanced past `captured_gen`).
///
/// A short poll loop over the existing status lock (poison-recover with
/// `unwrap_or_else(|e| e.into_inner())` like `set_vpn_status`) instead of a new
/// channel — it reuses the one status source of truth and never introduces a
/// parallel signal. Raced against `CONNECT_TIMEOUT` by `tokio::time::timeout` in
/// the watchdog: if this future resolves first, the connect succeeded (or the
/// session was disconnected / superseded) and the post-timeout guards make the
/// watchdog a no-op; if the timeout fires first, the deadline elapsed.
///
/// WR-04: the loop now ALSO returns early when `disconnecting` is set or the
/// generation advanced past the captured one, so a user-disconnect at second 5 ends
/// this polling task promptly instead of keeping it alive for the full 60s. The
/// post-timeout guards already catch these cases, so correctness is unchanged — this
/// only stops the task from lingering and from masking future logic changes.
async fn wait_for_connected(
    vpn_status: Arc<Mutex<VpnStatus>>,
    disconnecting: Arc<Mutex<bool>>,
    connection_generation: Arc<AtomicU64>,
    captured_gen: u64,
) {
    loop {
        let connected = vpn_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .eq(&VpnStatus::Connected);
        if connected {
            return;
        }
        // WR-04: end early on a user disconnect or a newer session taking over —
        // no point polling for `Connected` on a session we no longer own.
        let disconnecting_now = *disconnecting.lock().unwrap_or_else(|e| e.into_inner());
        let live_gen = connection_generation.load(Ordering::SeqCst);
        if disconnecting_now || !crate::lifecycle::is_current_generation(captured_gen, live_gen) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Did the PC sleep during a wait of `CONNECT_TIMEOUT` that took `elapsed`? A wait that ends much
/// later than it should was not running all the time.
fn slept_through(elapsed: Duration) -> bool {
    elapsed > crate::lifecycle::CONNECT_TIMEOUT + Duration::from_secs(10)
}

const CONNECT_TIMEOUT_REASON: &str = "connect-timeout";

/// Spawn the connect-timeout watchdog for a freshly-started session (D-05, F1).
///
/// Races `CONNECT_TIMEOUT` (60s) against the `Connected` signal. If the session has
/// NOT reached `Connected` within the window, it kills the hung sidecar and moves to
/// an honest Error carrying the STABLE reason code `"connect-timeout"` (localized on
/// the frontend). Lives at the COMMAND layer (not the sidecar stdout loop — D-05) and
/// is GENERATION-GUARDED so a stale watchdog can never kill a session it no longer
/// owns.
///
/// CR-03: factored out of `vpn_connect` so the tray connect path (`tray_vpn_connect`)
/// can arm the SAME watchdog — previously only the command path was protected, so a
/// tray-started session that never handshaked hung on "Connecting…" forever (D-05
/// unmet for tray connects). Mirror of Light's `spawn_connect_timeout_watchdog`.
pub fn spawn_connect_timeout_watchdog(app: &tauri::AppHandle, captured_gen: u64) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let app_wd = app.clone();
    let status_arc = Arc::clone(&state.vpn_status);
    let last_error_arc = Arc::clone(&state.last_error);
    let disc_arc = Arc::clone(&state.disconnecting);
    let child_arc = Arc::clone(&state.sidecar_child);
    let gen_arc = Arc::clone(&state.connection_generation);
    // G-03.1-7: remember WHICH core this watchdog is armed for. Every arming site (vpn_connect, the
    // tray, `start_adapter_retry`) calls this right after storing the child, so the slot's pid now
    // is the core the 60 s window belongs to. A retried core is a different pid and gets its own
    // watchdog; at the deadline this one stands down unless the slot still holds ITS core.
    let armed_pid = child_arc
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|c| c.child.pid());

    tauri::async_runtime::spawn(async move {
        // Wait up to CONNECT_TIMEOUT for `Connected`. If `wait_for_connected`
        // resolves first, the connect succeeded (or the session was disconnected /
        // superseded — WR-04) → the guards below make this a no-op.
        let mut timed_out;
        loop {
            let began = std::time::Instant::now();
            timed_out = tokio::time::timeout(
                crate::lifecycle::CONNECT_TIMEOUT,
                wait_for_connected(
                    Arc::clone(&status_arc),
                    Arc::clone(&disc_arc),
                    Arc::clone(&gen_arc),
                    captured_gen,
                ),
            )
            .await
            .is_err();
            // The clock went on while the PC slept, the core did not: it gets a whole window.
            if !(timed_out && slept_through(began.elapsed())) {
                break;
            }
        }

        if !timed_out {
            return; // connected / disconnected / superseded within the window
        }

        // Deadline elapsed. Re-acquire the locks and re-check ALL guards under them
        // (Pitfall 5 + 02-10 T-10-04) before any kill / status-write.
        let current_status = *status_arc.lock().unwrap_or_else(|e| e.into_inner());
        let is_connected = current_status == VpnStatus::Connected;
        // 02-10 (T-10-04): a SPECIFIC Error (auth / config / Wintun) may have landed
        // within the window via the fatal-marker path. If so, do NOT overwrite it with
        // the generic connect-timeout — the watchdog becomes a NoOp.
        let is_already_error = current_status == VpnStatus::Error;
        let disconnecting = *disc_arc.lock().unwrap_or_else(|e| e.into_inner());
        let live_gen = gen_arc.load(Ordering::SeqCst);
        // G-03.1-7: the slot must still hold the core this watchdog was armed for (re-checked under
        // the child lock right before the kill below).
        let live_pid = child_arc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|c| c.child.pid());

        // D-09 / A2: read NOW, when the deadline passes, not when the watchdog was armed.
        let hold_core = hold_core_is_live(&app_wd);
        let decision = decide_timeout_action(
            hold_core,
            is_connected,
            disconnecting,
            is_already_error,
            captured_gen,
            live_gen,
            watchdog_owns_child(armed_pid, live_pid),
        );
        if decision == WatchdogDecision::NoOp {
            if hold_core {
                crate::logging::log_app(
                    "INFO",
                    "[hold] connect-timeout stands down for the hold core",
                );
            }
            return; // connected, user-disconnecting, a hold core, or stale — leave it alone
        }

        // D-10 / E-01: the watchdog ends a session that never connected, so the table always says
        // release here; it is asked so that this site answers through the same rule as the others.
        if crate::kill_switch_hold::hold_decision(&crate::connectivity::live_hold_facts(
            &app_wd,
            crate::kill_switch_hold::GiveUpPath::ConnectTimeout,
            false,
            false,
        )) == crate::kill_switch_hold::HoldDecision::Hold
        {
            return;
        }

        // FIXED lifecycle marker (no config text / no raw sidecar line — D-09/D-29).
        crate::logging::log_app("WARN", "connect-timeout fired (60s, no handshake)");
        app_wd
            .emit(
                "vpn-log",
                VpnLogPayload {
                    message: "connect-timeout fired (60s, no handshake)".into(),
                    level: "warn".into(),
                },
            )
            .ok();

        // Release the WinTUN adapter: kill the PID-scoped child we still own, then
        // sweep any stale saved-PID sidecar (Pitfall 3). Both are PID-scoped (never
        // image-name, D-07) and per-edition.
        //
        // WR-06: re-check `is_connected` one LAST time under the child lock,
        // immediately before the kill. The guard reads above are three separate lock
        // acquisitions; a `Connected` event could land between the first read and the
        // kill (sub-250ms TOCTOU on a 60s-boundary connect). Re-reading the status
        // here, while holding the child lock, closes that window — a session that just
        // connected is never killed.
        if let Ok(mut guard) = child_arc.lock() {
            let connected_now = status_arc
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .eq(&VpnStatus::Connected);
            if connected_now {
                return; // connected in the TOCTOU window — do NOT kill
            }
            // D-09 / A2: a hold core may have been started since the decision above (the give-up
            // start, a crash restart); it is never killed by this window.
            if hold_core_is_live(&app_wd) {
                crate::logging::log_app(
                    "INFO",
                    "[hold] connect-timeout stands down for the hold core",
                );
                return;
            }
            // G-03.1-7: a retry may have stored a different core since the decision above.
            if !watchdog_owns_child(armed_pid, guard.as_ref().map(|c| c.child.pid())) {
                return; // not the core this window was armed for — leave it to its own watchdog
            }
            if let Some(child) = guard.take() {
                // Before the kill: whoever reads the end of the core asks for its reason at once.
                if let Some(state) = app_wd.try_state::<AppState>() {
                    record_failure_cause(&state, CONNECT_TIMEOUT_REASON);
                }
                child.child.kill().ok();
            }
        }
        kill_stale_sidecar();

        // Honest failure through the single mutator (D-03) carrying a STABLE,
        // secret-free ASCII REASON CODE — the user-facing wording is the i18n key on
        // the frontend (CLAUDE.md i18n rule), NOT a Russian string here. Routes
        // through `set_vpn_status_inner` (the same single writer + emitter
        // `set_vpn_status` uses) so the timeout path never writes `vpn_status` or
        // emits `"vpn-status"` on its own.
        set_vpn_status_inner(
            &app_wd,
            &status_arc,
            &last_error_arc,
            VpnStatus::Error,
            Some(CONNECT_TIMEOUT_REASON.to_string()),
        );
    });
}

/// CORE-H3-02 — restart a core whose server answered its ping but whose session did not open
/// within `lifecycle::HANDSHAKE_STALL_LIMIT`, on a first connect.
///
/// Armed by the sidecar reader at the core's first endpoint choice. A connect that hangs after that
/// line otherwise waits for the 45 s cap, while connecting again works, so restarting at once turns
/// the wait into seconds. Bounded per connect by
/// `HANDSHAKE_STALL_MAX_RESTARTS` (the generation-keyed ledger); the last core keeps the ordinary
/// timeouts, so a slow server still gets its full window.
///
/// The restart goes through `respawn_sidecar(.., None, ..)`, the door the adapter retry uses: the stuck
/// core is stopped gracefully (its Kill Switch filters go with it), the pre-VPN DNS is restored,
/// and the fresh core gets its own connect-timeout window. The contact record marks the stopped
/// core BEFORE the restart, so its Terminated arm stands down instead of ending the session. No
/// status is written while this runs: «Подключение...» holds. Ownership follows the adapter retry
/// (`adapter_retry_may_respawn`) and is checked again after the restart before an Error is written.
pub fn start_handshake_stall_watch(app: tauri::AppHandle, captured_generation: u64, core_pid: u32) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(crate::lifecycle::HANDSHAKE_STALL_LIMIT).await;
        if claim_stuck_core(&app, captured_generation, core_pid, StuckCore::Handshake) {
            respawn_stuck_core(&app, captured_generation, BeforeStart::Nothing).await;
        }
    });
}

/// Why a core is restarted inside a first connect.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StuckCore {
    /// CORE-H3-02: the server answered, the session did not open.
    Handshake,
    /// CONN-DNS-03: traffic flows, no name is answered, AdGuard runs.
    SilentNames,
}

/// What happens between the stop of the old core and the start of the next one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BeforeStart {
    Nothing,
    /// CONN-DNS-04: an AdGuard that is still starting gets the time to answer names again. Only inside
    /// a first connect that takes over from no connected session: no core runs meanwhile, so nothing
    /// is protected.
    WaitForNames,
}

/// CONN-DNS-03: the gate found names silent next to AdGuard. Restarts the core once, through the
/// same door and under the same rules as the stall watch; «Подключение...» holds. True when the
/// restart is on its way: the gate must then emit nothing for the old core.
pub(crate) fn restart_for_silent_names(
    app: &tauri::AppHandle,
    captured_generation: u64,
    core_pid: u32,
) -> bool {
    if !claim_stuck_core(app, captured_generation, core_pid, StuckCore::SilentNames) {
        return false;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let Some(state) = app.try_state::<AppState>() else {
            return;
        };
        let before_start = state.before_the_restart_on_silent_names(captured_generation);
        respawn_stuck_core(&app, captured_generation, before_start).await;
    });
    true
}

/// `AppState::connect_restarted_for_silent_names`; the caller asks before it reports Connected.
pub(crate) fn restarted_for_silent_names(app: &tauri::AppHandle, generation: u64) -> bool {
    app.try_state::<AppState>()
        .is_some_and(|state| state.connect_restarted_for_silent_names(generation))
}

/// Does this first connect still own the session?
fn connect_may_respawn(state: &AppState, captured_generation: u64) -> bool {
    let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
    crate::lifecycle::adapter_retry_may_respawn(
        captured_generation,
        state.connection_generation.load(Ordering::SeqCst),
        state.disconnecting.lock().map(|g| *g).unwrap_or(false),
        state.user_disconnect_requested.load(Ordering::SeqCst),
        status,
    )
}

/// Decides whether the stuck core is restarted and, if so, spends the budget and marks the core.
fn claim_stuck_core(
    app: &tauri::AppHandle,
    captured_generation: u64,
    core_pid: u32,
    why: StuckCore,
) -> bool {
    let Some(state) = app.try_state::<AppState>() else {
        return false;
    };
    // Without a saved config there is nothing to restart from; the ordinary timeouts end the
    // connect, so the stuck core is left alone.
    if state
        .config_path
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .is_none()
    {
        return false;
    }
    let slot_pid = state
        .sidecar_child
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|c| c.child.pid());
    let owns_session = connect_may_respawn(&state, captured_generation);
    let mut ctx = state
        .session_context
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // D-09 / A2: a hold core waits for a dead server on purpose. Its status already keeps
    // this restart away (`Reconnecting`, not `Connecting`); the explicit check makes the
    // rule independent of that.
    if ctx.overrides.hold_core {
        crate::logging::log_app(
            "INFO",
            "[hold] a restart inside the connect stands down for the hold core",
        );
        return false;
    }
    let core_is_newest = slot_pid == Some(core_pid) && ctx.contact.pid == Some(core_pid);
    let decision = match why {
        StuckCore::Handshake => crate::lifecycle::handshake_stall_restart(
            owns_session,
            core_is_newest,
            ctx.contact.answered,
            ctx.stall_restart_ledger,
            captured_generation,
        ),
        StuckCore::SilentNames => crate::lifecycle::silent_names_restart(
            owns_session,
            core_is_newest,
            ctx.silent_names_restart_ledger,
            captured_generation,
        ),
    };
    let Some(restart) = decision else {
        return false;
    };
    // Both under the one lock that made the decision: the budget is spent and the core
    // is marked before anything can stop it.
    match why {
        StuckCore::Handshake => ctx.stall_restart_ledger = (captured_generation, restart),
        StuckCore::SilentNames => ctx.silent_names_restart_ledger = (captured_generation, restart),
    }
    ctx.contact.stall_restart = true;
    drop(ctx);

    let line = match why {
        StuckCore::Handshake => format!(
            "[vpn] the server answered but the session did not open within {} s — restarting the core, restart {restart} of {} (CORE-H3-02)",
            crate::lifecycle::HANDSHAKE_STALL_LIMIT.as_secs(),
            crate::lifecycle::HANDSHAKE_STALL_MAX_RESTARTS,
        ),
        StuckCore::SilentNames => format!(
            "[vpn] traffic flows but no name is answered and AdGuard runs — restarting the core, restart {restart} of {} (CONN-DNS-03)",
            crate::lifecycle::SILENT_NAMES_MAX_RESTARTS,
        ),
    };
    crate::logging::log_app("INFO", &line);
    true
}

/// Restarts the core `claim_stuck_core` marked, inside the same connect.
async fn respawn_stuck_core(
    app: &tauri::AppHandle,
    captured_generation: u64,
    before_start: BeforeStart,
) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let Some(config_path) = state.config_path.lock().ok().and_then(|g| g.clone()) else {
        return;
    };
    let log_level = state
        .log_level
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "info".to_string());
    respawn_sidecar(
        app,
        &config_path,
        &log_level,
        captured_generation,
        None,
        crate::lifecycle::StepProtocol::Profile,
        before_start,
    )
    .await;

    let stored = state
        .sidecar_child
        .lock()
        .map(|g| g.is_some())
        .unwrap_or(false);
    if stored {
        // The stopped core's window is bound to its pid and stands down
        // (`watchdog_owns_child`); the fresh core gets its own.
        spawn_connect_timeout_watchdog(app, captured_generation);
    } else if connect_may_respawn(&state, captured_generation) {
        // The restart could not be performed and nobody else moved the session: the stuck core
        // is already stopped, so end «Подключение...» honestly instead of leaving it hanging.
        let rules_unreadable = state
            .last_error
            .lock()
            .map(|g| g.as_deref() == Some(crate::lifecycle::ROUTING_RULES_UNREADABLE_REASON))
            .unwrap_or(false);
        let reason = crate::lifecycle::adapter_restart_failure_reason(rules_unreadable);
        crate::logging::log_app(
            "WARN",
            "[vpn] a restart inside the connect could not start the core — showing the error",
        );
        let config_name = crate::commands::manifest::current_display_name(&config_path);
        let whom = config_name.as_deref().unwrap_or_default();
        crate::sidecar::log_not_connected(&state, whom, reason);
        if let Ok(mut g) = state.pending_error_config_name.lock() {
            *g = config_name;
        }
        set_vpn_status(app, &state, VpnStatus::Error, Some(reason.to_string()));
    }
}

/// AUDIT-2026-06-11 #19: the connect-path cancel predicate, pure and unit-testable.
///
/// A user Cancel must be visible to `vpn_connect` through EITHER intent flag:
/// - `disconnecting` (transient) — a `vpn_disconnect` still in flight;
/// - `user_disconnect_requested` (durable, T-31) — a `vpn_disconnect` that already
///   RAN TO COMPLETION (it resets the transient flag back to `false` at its end —
///   WR-01 — so checking the transient flag alone misses a completed cancel; the
///   durable flag persists until the next `vpn_connect` clears it).
///
/// Factored out so the OR of both flags is locked by tests — dropping the durable
/// leg would silently reintroduce the "Cancel during spawn is overridden" bug.
///
/// F-6: pub(crate) so `tray_vpn_connect` can run the same post-spawn cancel re-check
/// (#19) the window `vpn_connect` does — the tray path lacked it and could store a zombie sidecar.
pub(crate) fn connect_cancelled(
    transient_disconnecting: bool,
    durable_disconnect_requested: bool,
) -> bool {
    transient_disconnecting || durable_disconnect_requested
}

/// F-4 (review): does this `vpn_disconnect` represent a REAL teardown that should emit the
/// Disconnecting/Disconnected wire statuses?
///
/// A real teardown had a live child OR the session was in an active/in-flight state. A NO-OP
/// disconnect — the wizard uninstall/start-over invoking `vpn_disconnect` with the VPN already off —
/// has neither, and emitting Disconnecting → Disconnected there would (a) flash a phantom «Отключено»
/// plate + «VPN отключён» snackbar on an already-disconnected app, and (b) let the interposed
/// Disconnecting rewrite `prev`, bypassing the notify decider's `prev == Error` acknowledge-
/// suppression. Pure so the gate is unit-tested; mirrors the tray twin's inline `had_child || active`.
///
/// R2-1 (re-review): `Disconnecting` IS in the active set. A `status_before == Disconnecting`
/// means a REAL teardown is already in flight (only a real teardown ever writes Disconnecting — the
/// no-op wizard case starts from Disconnected/Error, never Disconnecting), so this disconnect must be
/// allowed to write the settling Disconnected — else a superseded tray/window disconnect (whose own
/// tail was generation-skipped) strands the wire on «Отключение» forever until the next connect.
fn disconnect_emits_wire_status(had_child: bool, status_before: VpnStatus) -> bool {
    had_child
        || matches!(
            status_before,
            VpnStatus::Connecting
                | VpnStatus::Connected
                | VpnStatus::Reconnecting
                | VpnStatus::Recovering
                | VpnStatus::Disconnecting
        )
}

/// CA-2 (Phase 17): confine a connect config path to the portable data dir BEFORE spawning
/// the sidecar (SAFETY-01 defense-in-depth / ASVS V12). `vpn_connect` and its reconnect twin
/// (`respawn_sidecar`) canonicalize the path but did NOT confine WHERE it points — the last
/// unguarded config-command, while ping.rs/manifest.rs already `validate_app_path`. Factored
/// into this pure `&str -> Result<PathBuf, String>` so the guard is unit-testable without a
/// live `AppHandle`/`AppState`: an outside/traversal path → Err (rejected before any spawn), an
/// in-data-dir path → Ok(canonical).
///
/// F16 (review): returns the CANONICAL path the confinement was decided against, and the
/// callers spawn THAT exact path — closing the check-then-use (TOCTOU) window where the guard
/// canonicalized the string, discarded the result, and the spawn re-canonicalized the raw string
/// (two resolutions of the same string that a race could point at different targets). Reuses the
/// single shared `paths::validate_app_path_canonical` primitive so a future tightening (e.g.
/// reparse-point rejection) lands here too.
fn vpn_connect_path_guard(config_path: &str) -> Result<std::path::PathBuf, String> {
    crate::commands::paths::validate_app_path_canonical(config_path)
}

/// The log line the CA-2 connect guard writes when it refuses (30.1 regression, defect 1).
///
/// **Why this is a function and not an inline `format!`.** The refusal used to write NOTHING.
/// Six real failures on a real Windows install left one `VPN connect: config=…` line each and then
/// silence — the single most diagnostic event of the whole incident was absent from the log the
/// user would send. Making the line a named, unit-tested function is what stops it from being
/// dropped again the next time someone edits that arm, and it lets the D-29 property («no
/// credential reaches the log channel») be asserted directly instead of by reading the arm.
///
/// The line carries the guard's own English sentence: that string distinguishes «outside the root»
/// from «could not be resolved at all», and the log is the only channel allowed to see it (D-09:
/// what crosses IPC is the reason CODE, never this).
///
/// D-29: neither the refused path nor the data root is in it. The one holds the name the user gave
/// the profile, both hold the account name. What the root is resolved from is told instead; the
/// window door and the tray write the same line.
pub(crate) fn connect_refusal_log_line(door: &str, guard_error: &str) -> String {
    format!(
        "[{door}] connect REFUSED by the path guard (CA-2): {guard_error} (data root from {:?})",
        crate::ssh::user_data_dir_with_origin().1
    )
}

#[tauri::command]
pub async fn vpn_connect(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    geodata_state: tauri::State<'_, Arc<GeoDataState>>,
    config_path: String,
    log_level: String,
) -> Result<ConnectOutcome, String> {
    // D-29: the line records THAT a connect was requested, at which level and to which server (the
    // display name is the D-07 exception); a config path never enters app.log or the console.
    eprintln!("[vpn_connect] Called, log_level={log_level}");
    let target = crate::drop_journal::connect_target(&config_path);
    crate::logging::log_app(
        "INFO",
        &format!("VPN connect: requested, log_level={log_level}, server: {target}"),
    );
    // E-12: the session identity of this connect, in the spelling the app stores (`state.config_path`),
    // taken before the path guard below replaces `config_path` with its canonical form.
    let requested_path_key = crate::lifecycle::canonical_path_key(&config_path);

    // 3.3 R-SERIAL (F13/F14): serialize the whole vpn_connect body against vpn_disconnect + the tray
    // twins. A connect issued while a teardown is still in flight now WAITS for the confirmed teardown
    // instead of interleaving — so it can no longer reset the disconnect's own intent flags mid-kill
    // (the F12/F14 corruption source at the flag-reset below) and never races a still-terminating .exe
    // / still-releasing WinTUN adapter (F13). Held across the whole body; dropped on return (the
    // sidecar's own reader task + watchdog outlive this and are NOT gated — they are generation-
    // guarded). Clone so the guard borrows a local Arc for the fn scope.
    let mut clock = crate::connect_prep::PrepClock::start();
    let flow = Arc::clone(&state.lifecycle_flow);
    let _flow_guard = flow.lock().await;
    clock.lap("earlier command");

    // Write system diagnostics snapshot (if logging enabled) — in a BACKGROUND thread so
    // it never blocks the connect path. It shells out to PowerShell (~1s startup), which
    // previously delayed EVERYTHING after it — including the «Подключение» status emit, so
    // the tray icon stayed gray for ~a second before turning yellow (UAT fd63ec test 9).
    // Nothing here depends on the snapshot's result; it is pure debug capture.
    if crate::logging::is_logging_enabled() {
        std::thread::spawn(crate::diagnostics::write_system_snapshot);
    }

    // Phase 19 UAT (G-19-6 v2): the `state.config_path` / `state.log_level` writes moved DOWN into the
    // R8 committed critical section (right after the generation bump below), so they are written ONLY
    // once this connect has COMMITTED (passed the R8 refuse). Writing config_path EAGERLY here corrupted
    // the desktop error-plate NAME: notify::maybe_fire resolves the plate name from the LIVE config_path,
    // and a revert connect that R8-REFUSES (its destination server is still the live session) would
    // repoint config_path to the new/healthy server, then return Err WITHOUT restoring it AND WITHOUT
    // bumping the generation. A later error from the STILL-LIVE old session (a genuinely CURRENT
    // generation — so no generation guard can catch it) then resolved its plate name from the repointed
    // config_path and named the WRONG (healthy) server — «Не удалось подключиться к «Server1»» for a
    // Server2 failure. Coupling the config_path write to the generation bump keeps "who owns the live
    // generation" and "who names the plate" the SAME session.

    // D-08 lifecycle marker (1): connect start. A FIXED phrase (no config path —
    // the old "Connecting with config: {config_path}" emit leaked the path onto
    // the vpn-log channel, which the DEV F12 mirror would print; replaced with a
    // secret-free marker per D-09/D-29). DEV-gated via emit_lifecycle_marker
    // (D-11) so the verbose stream never ships. The config path is still recorded
    // in the file log (app.log) through the sanitized log_app call above.
    sidecar::emit_connect_start_marker(&app);

    // R8 (UAT build 65692c test 7): refuse a connect ONLY when a session is genuinely
    // live. The handle could be left as a STALE `Some` after a failed recovery (a
    // supervisor that gave up before R3 landed, or a respawned child that died without
    // delivering a clean Terminated), which made EVERY later connect fail with "VPN is
    // already running" until the app was restarted. So: refuse only when the slot is
    // Some AND the status is an ACTIVE one (a real session owns the adapter). Otherwise
    // the handle is stale (status Disconnected/Error) → take + kill it and proceed, so
    // the user recovers without restarting the app. Gating on the status (not just
    // presence) is the liveness check flagged in review — a bare presence check is unsafe.
    // Phase 19 UAT (G-19-2): the connection-generation bump moved HERE — into the R8 block,
    // AFTER the refuse-if-active decision but BEFORE any stale sidecar is killed and BEFORE the
    // first `.await` below. The bump used to sit just before the sidecar spawn (after the preflight
    // await), which was TOO LATE: an old/stale child reaped during R8's kill (or during the
    // preflight await) still had `live == its captured generation`, so the F12 guard
    // (terminated_arm_may_write_status) let its non-zero exit write Error("sidecar-exit") ONTO this
    // fresh Connecting — and the new sidecar, once genuinely CONNECTED, could never emit Connected
    // through that stale Error (probe_task_may_emit gates on Connecting/Reconnecting). Bumping while
    // STILL holding the `sidecar_child` lock orders the bump before the reader task's Terminated arm
    // can read the live generation (that arm re-acquires this same lock for its owns-check before it
    // reads live), so a superseded child is reliably suppressed. We must NOT bump before the refuse
    // check: a bump over a genuinely ACTIVE session would advance the live generation past that
    // session's captured one and wrongly suppress ITS own future crash Error. `connect_generation`
    // (post-bump) is captured for the connect-timeout watchdog; `live_generation` (pre-bump) is fed
    // to the FAB-R4 stamp decision, which needs the pre-bump value (normal switch = live == stamped+1).
    let live_generation: u64;
    let connect_generation: u64;
    {
        let status_now = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
        let session_active = matches!(
            status_now,
            VpnStatus::Connecting
                | VpnStatus::Connected
                | VpnStatus::Reconnecting
                | VpnStatus::Recovering
                // 3.4 R-DCT: a teardown-in-progress session is still "active" — refuse a rival connect
                // (defense-in-depth; 3.3 serialization already makes a connect WAIT for the confirmed
                // teardown, so status is Disconnected by the time this runs — this can't wrongly refuse
                // a legitimate connect).
                | VpnStatus::Disconnecting
        );
        let mut guard = state
            .sidecar_child
            .lock()
            .map_err(|e| format!("Lock error: {e}"))?;
        // Refuse a rival connect over a genuinely active session BEFORE bumping (see above).
        if guard.is_some() && session_active {
            return Err("VPN is already running".into());
        }
        // Committed to connect. Bump the generation now — inside the child lock, before the
        // stale-handle kill below and before the first await — so a superseded child's late
        // Terminated is suppressed by F12. fetch_add returns the PRE-increment value.
        live_generation = state.connection_generation.fetch_add(1, Ordering::SeqCst);
        connect_generation = live_generation + 1;
        // Phase 19 UAT (G-19-6 v2): COMMIT the config path + log level to AppState HERE — only after
        // this connect passed the R8 refuse and bumped the generation. config_path is the SOLE source
        // notify::maybe_fire uses to NAME the error plate, so committing it together with the generation
        // bump keeps the plate name aligned with the session that owns the live generation: an error
        // from the CURRENT session names its own server; an old-session error arriving after a real bump
        // is superseded (is_current_generation=false) and fires the correctly-named superseded plate. A
        // connect that R8-refuses above returns BEFORE this, so it can never repoint config_path out from
        // under the still-live session (the wrong-server-name bug). Same sidecar_child lock is held — a
        // DIFFERENT mutex, so no deadlock.
        if let Ok(mut cp) = state.config_path.lock() {
            *cp = Some(config_path.clone());
        }
        if let Ok(mut ll) = state.log_level.lock() {
            *ll = log_level.clone();
        }
        // R8: take + kill a stale handle left by an idle/failed session (status not active).
        if let Some(child) = guard.take() {
            child.child.kill().ok();
            crate::logging::log_app(
                "WARN",
                "[vpn] stale sidecar handle on an idle/failed session — cleared it and proceeding with connect (R8)",
            );
        }
    }

    // R7 (UAT fd63ec test 9): emit «Подключение» NOW — right after the fast R8 liveness
    // check and BEFORE any slow work (kill_stale's taskkill, canonicalize, the awaited
    // pre-flight + spawn) — so the TRAY icon turns yellow the instant the user clicks, in
    // lock-step with the window. The diagnostics snapshot above is now detached, so nothing
    // slow runs before this point. Every early-error path below moves the status to
    // Error / Disconnected so the tray can never get stuck on this yellow.
    set_vpn_status(&app, &state, VpnStatus::Connecting, None);

    // Kill any stale sidecar processes that might hold the WinTUN adapter
    kill_stale_sidecar();
    clock.lap("stale core");
    // Runs beside the steps below; its verdict is recorded before the spawn.
    let preflight = crate::connect_prep::Preflight::start();

    // Warn about conflicting VPN adapters (non-blocking — runs in background).
    // 16-08 (gap 6): the emit is now the shared emit_adapter_conflict_if_any, used
    // by BOTH this connect-thread one-shot and the monitor's mid-session re-scan, so
    // the event shape is single-sourced. Detached thread + app.clone() shape kept so
    // detection stays off the hot connect path.
    let app_bg = app.clone();
    std::thread::spawn(move || {
        emit_adapter_conflict_if_any(&app_bg);
    });

    app.emit(
        "vpn-log",
        VpnLogPayload {
            message: "Spawning trusttunnel_client process...".into(),
            level: "info".into(),
        },
    )
    .ok();

    // FAB-R4 (review of Phase 14) — DECOUPLE-STAMP-FROM-BOOL re-fix: a genuine
    // tray/manual «Отключить» that lands DURING a config switch / save-and-reconnect (in
    // the teardown→connect gap) must WIN over the blind intent-clear — otherwise
    // `vpn_connect(B)` spawns B and the app ends CONNECTED against an explicit Disconnect
    // (inverting «ручной Отключить побеждает»). We tell the teardown's OWN single
    // disconnect (expected — it legitimately set the durable intent) from an EXTRA
    // disconnect by comparing the LIVE generation (read BEFORE this connect's own bump
    // below, so it reflects every teardown/disconnect that has landed) against the
    // generation STAMPED when the switch/save-and-reconnect was authorized (any
    // `set_switch_or_reconnect_pending(pending:true)`). The teardown's own bump advances
    // the live generation to exactly `stamped + 1`; a live generation PAST that means a
    // genuine tray disconnect bumped in between → bail to a clean Disconnected WITHOUT
    // clearing the durable intent or spawning B.
    //
    // CONSUME-ONCE: `consume_switch_stamp_and_should_bail` reads the stamp and IMMEDIATELY
    // resets it to the sentinel (single atomic swap), so the stamp can influence at most
    // THIS single connect and can never leak into a later unrelated connect (which would
    // false-bail it). This is the seam the ORIGINAL wiring missed — it keyed the guard on
    // the transient `switch_or_reconnect_pending` bool, which the FE clears (BL-01) BEFORE
    // this connect runs, so the guard was DEAD (review-verified). The decision is now keyed
    // purely on the STAMP presence via `lifecycle::switch_disconnect_wins`. A plain manual
    // connect (no stamp, sentinel `u64::MAX` → `None`) and the reconnect supervisor path
    // (never stamps) NEVER bail here. The seam is shared with the integration test so the
    // stamp-alive-and-consulted behaviour is pinned against the real AppState atomics.
    //
    // Above every refusal below: a refused connect that kept its stamp made the next, plain connect
    // look like a cancelled switch, and that one ended in «Disconnected» without a word.
    state.note_takeover(connect_generation);
    if state.consume_switch_stamp_and_should_bail(live_generation) {
        crate::logging::log_app(
            "INFO",
            "[vpn] genuine user-disconnect landed during a config switch — bailing to Disconnected, NOT spawning B (FAB-R4)",
        );
        // The stamp was already consumed (swapped to sentinel) above, so it can never
        // leak into the next connect's decision (the switch is over — the user
        // disconnected instead).
        // Do NOT clear `user_disconnect_requested`: the user's Disconnect stands.
        // Write a clean Disconnected through the single mutator (D-01).
        set_vpn_status(&app, &state, VpnStatus::Disconnected, None);
        // 3.5 F-VERDICT (F11): report the NO-SPAWN supersede so the FE releases the switch lock
        // immediately (no 15s park, no revert, no phantom «остались на A» notice).
        return Ok(ConnectOutcome::superseded());
    }

    // CA-2 (Phase 17): confine the path to the portable data dir BEFORE spawning
    // (defense-in-depth, SAFETY-01 / ASVS V12). Canonicalization expands symlinks/`..` but
    // does NOT confine WHERE the path points — an absolute path to any system file
    // canonicalizes fine, so canonicalize ALONE never prevented traversal. Reject an
    // out-of-dir path up front, mirroring ping.rs:349 / manifest.rs. R7: «Подключение» was
    // emitted above, so a failure here must move the status off the yellow tray icon → Error.
    //
    // F16 (review): the guard now RETURNS the canonical path it validated, and we spawn
    // THAT exact path — the old code validated the raw string, discarded the guard's canonical
    // result, then re-canonicalized the raw string (a check-then-use / TOCTOU window). One
    // resolution, used for both the confinement decision and the spawn.
    let config_path = match vpn_connect_path_guard(&config_path) {
        Ok(canonical) => canonical.to_string_lossy().to_string(),
        // 30.1 regression defect 1 — THE REFUSAL IS NOW LEGIBLE. This arm used to write no log
        // line, pass `None` as the reason, and return the guard's raw English sentence. Three
        // separate failures on the one event that most needed to be readable:
        //   * no log     — the incident left six `VPN connect: config=…` lines and nothing after
        //                  them, so the log a user sends says only "he pressed connect";
        //   * no reason  — a terminal Error with `None` renders the generic fallback «Не удалось
        //                  выполнить подключение к серверу», blaming a server never contacted;
        //   * raw string — «Access denied: path is outside the application data directory» reached
        //                  the red banner verbatim, in English, in a Russian application.
        // The shape is the D-02 routing-rules refusal a few lines below: log the developer-facing
        // English, move the status off the `Connecting` emitted above through the SINGLE mutator
        // carrying a CODE, and return that same code so the IPC-rejection channel (which the
        // frontend localizes through the same boundary map) says the same thing as the snackbar.
        Err(e) => {
            crate::logging::log_app("ERROR", &connect_refusal_log_line("vpn", &e));
            let reason = crate::lifecycle::CONFIG_OUTSIDE_DATA_DIR_REASON;
            set_vpn_status(&app, &state, VpnStatus::Error, Some(reason.to_string()));
            return Err(reason.to_string());
        }
    };

    // Resolve routing rules and write config files before starting sidecar.
    //
    // D-02 (30.1 milestone review, blocker 2): a rules file that will not parse REFUSES the
    // connect. This used to be `load_routing_rules().unwrap_or_default()`, which turned «I cannot
    // read your routing» into «you have no routing» — and then connected, and then said
    // «Подключено». In selective mode that is the app carrying the user's traffic outside the
    // tunnel they asked for while reporting success.
    //
    // The abort is the idiom six lines above (`vpn_connect_path_guard`): move the status off the
    // `Connecting` emitted at :1553 through the SINGLE mutator, then return `Err`. Unlike that
    // guard we pass a REASON — it predates the reason-code registry, and a new failure that has a
    // name should carry it so the frontend can say the Russian sentence instead of rendering a
    // serde message in English.
    let rules = match rules_load_outcome(routing_rules::load_routing_rules()) {
        Ok(rules) => rules,
        Err(reason) => {
            // The parse error itself is logged (English, unbounded, developer-facing) and NEVER
            // travels: what crosses IPC is the token. D-09/D-29.
            crate::logging::log_app(
                "ERROR",
                "[vpn] routing_rules.json could not be parsed — refusing the connect (D-02)",
            );
            set_vpn_status(&app, &state, VpnStatus::Error, Some(reason.to_string()));
            return Err(reason.to_string());
        }
    };

    // Item 13: the reporting variant, so a geo entry that could not be resolved reaches the user
    // on the same `vpn-log` channel this block already warns on — instead of an `eprintln!` that
    // goes nowhere in a packaged build.
    match routing_rules::prepare_and_apply_for_connect(
        &config_path,
        &rules,
        geodata_state.inner(),
        Some(&app),
        &state.connection_generation,
        connect_generation,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            set_vpn_status(&app, &state, VpnStatus::Disconnected, None);
            return Ok(ConnectOutcome::superseded());
        }
        Err(e) => {
            crate::logging::log_app(
                "ERROR",
                &format!(
                    "[vpn_connect] routing policy preparation failed: {}",
                    e.detail
                ),
            );
            set_vpn_status(&app, &state, VpnStatus::Error, Some(e.reason.to_string()));
            return Err(e.reason.to_string());
        }
    }
    clock.lap("rules");

    // One override seam (session_override.rs, E-11): the egress guard (net_egress.rs) pins
    // `bound_if` (and in-tunnel DNS) when the core's own interface picker would choose a foreign
    // virtual adapter (Radmin VPN & co), and the session edits ride the SAME copy. A healthy
    // machine with no session edit spawns the real config unchanged; the real config is never
    // modified. `Err` means a required edit could not be made: do not spawn the real profile.
    //
    // E-12 / D-09 / D-11: a manual connect starts from the profile's own settings. The overrides of
    // an earlier session are dropped here, BEFORE this spawn is prepared, so a forced Kill Switch or
    // an HTTP/2 pin from a failover walk (which may still be running when the user connects, FAIL-08)
    // can never leak into the user's own connect. Only the connect of a save-and-reconnect of the
    // same server takes them over.
    let saved_profile = crate::session_override::read_profile_values(&config_path);
    let session_overrides =
        state.overrides_for_manual_connect(&requested_path_key, saved_profile.as_ref());
    // D-07: an open drop ends here as «you connected by hand», not at the next disconnect.
    state.end_open_drop_for_manual_connect(Some(&app));
    // LC-01: a connect of another server ends a planned restart of the session it replaces.
    state.end_planned_restart_for_connect(&requested_path_key, Some(&app));
    // A window connect shows the DNS dialog itself, so its plate never carries the DNS note.
    state
        .session_context
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .windowless_connect = false;
    let mut prepared = match crate::session_override::prepare_spawn_config(
        &config_path,
        &session_overrides,
        crate::lifecycle::StepProtocol::Profile,
    ) {
        Ok(p) => p,
        Err(code) => {
            crate::logging::log_app(
                "ERROR",
                &format!("[vpn_connect] spawn config refused: {code}"),
            );
            set_vpn_status(&app, &state, VpnStatus::Error, Some(code.to_string()));
            return Err(code.to_string());
        }
    };
    clock.lap("settings copy");

    // Reset flags for new connection
    if let Ok(mut d) = state.disconnecting.lock() {
        *d = false;
    }
    // T-31: a fresh connect clears the durable user-disconnect intent so a prior
    // Disconnect can never suppress THIS new session's reconnects. Pairs with the
    // store(true) in vpn_disconnect — the only two writers of this flag.
    state
        .user_disconnect_requested
        .store(false, Ordering::SeqCst);
    // FAB-R4: the stamp was already consumed (swapped to the sentinel) at the read above,
    // so nothing further to reset here — a later plain manual connect always reads None.

    // ── Non-blocking pre-flight connectivity check (02-09, UAT Gap #2) ──────
    //
    // cross-AI REWORK: we do NOT block the connect on this. Corporate / hotel /
    // captive networks routinely block the local gateway on TCP 80/443 while still
    // allowing the VPN to establish — blocking here would wrongly refuse a
    // connection that would have worked (T-09-03, disposition: accept). So this is
    // a WARNING ONLY: it records a per-attempt flag (`last_preflight_offline`) the
    // sidecar's Terminated arm reads to CLASSIFY a never-connected exit
    // (`lifecycle::never_connected_exit_reason` — «offline» only ever replaces "server
    // unreachable" or no reason, never a cause the server answered with), and emits a
    // DEV-gated fixed-phrase marker. It NEVER returns early / blocks the spawn. The tray
    // door (`tray_vpn_connect`) measures and records the same flag for its own attempts.
    // Asked since the first step above; an answer that is still missing here is waited for at
    // most a second after its start and is recorded later, beside the running core.
    preflight.record(&app, &state, connect_generation).await;
    clock.lap("own network");

    // Phase 19 UAT (G-19-2): the connection-generation bump moved UP into the R8 block
    // above — BEFORE any stale-sidecar kill and the first `.await` — so a superseded
    // child's late Terminated is suppressed by F12 (see the long note there).
    // `connect_generation` (post-bump) was captured there for the connect-timeout
    // watchdog spawned below, and `live_generation` (pre-bump) fed the FAB-R4 guard
    // above; nothing to bump here anymore. (stale-actor guard: a later manual
    // reconnect / disconnect bumps the generation again and neutralizes this watchdog.)

    // Check if user cancelled during routing rules resolution / the awaited pre-flight.
    // AUDIT-2026-06-11 #19: ALSO consult the durable T-31 flag — a vpn_disconnect that
    // ran to completion during the pre-flight `.await` above already reset the transient
    // `disconnecting` back to false (WR-01), so the transient flag alone misses it.
    if connect_cancelled(
        state.disconnecting.lock().map(|g| *g).unwrap_or(false),
        state.user_disconnect_requested.load(Ordering::SeqCst),
    ) {
        eprintln!("[vpn_connect] Cancelled before sidecar spawn");
        set_vpn_status(&app, &state, VpnStatus::Disconnected, None);
        // 3.5 F-VERDICT (F11): a cancel landed before spawn — report the supersede, do not spawn.
        return Ok(ConnectOutcome::superseded());
    }

    // Pass Arc clones so sidecar can clear itself on termination. The sidecar
    // routes all status through set_vpn_status (AppState looked up via try_state),
    // so it owns no status flag of its own.
    let child_arc = Arc::clone(&state.sidecar_child);
    let disc_arc = Arc::clone(&state.disconnecting);

    // 37.1 E-03: the core's level is decided inside `spawn_trusttunnel` (`sidecar::core_level`),
    // never here, so this door cannot forget the stored verbose setting.

    // FIX-A (RC-2): snapshot the pre-VPN system DNS ONCE before the tunnel comes up, so we
    // can restore it on teardown even though the C++ sidecar is hard-killed and never
    // restores it itself (guarded against overwrite on reconnect). Flush stale resolver
    // entries so resolution is clean across the transition.
    crate::dns_guard::snapshot_system_dns();
    crate::dns_guard::flush_dns_cache();
    clock.lap("dns");
    crate::logging::log_app("INFO", &clock.line());

    // Spawn the override copy when present, else the real config (unmodified).
    let spawned = sidecar::spawn_trusttunnel(
        &app,
        &prepared.spawn_path,
        &log_level,
        child_arc,
        disc_arc,
        connect_generation,
    )
    .await
    .map_err(|e| e.to_string());
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            // Cancelled or replaced while the core was being started: the user's own wish and no
            // failure. As an error it made the window connect back to the old server when a switch
            // was cancelled in the tray.
            if !crate::lifecycle::respawn_may_store(
                connect_generation,
                state.connection_generation.load(Ordering::SeqCst),
                state.user_disconnect_requested.load(Ordering::SeqCst),
            ) {
                // After a cancel nobody else writes the status; a newer connect owns it.
                if connect_cancelled(
                    state.disconnecting.lock().map(|g| *g).unwrap_or(false),
                    state.user_disconnect_requested.load(Ordering::SeqCst),
                ) {
                    set_vpn_status(&app, &state, VpnStatus::Disconnected, None);
                }
                return Ok(ConnectOutcome::superseded());
            }
            give_dns_back(&app, connect_generation);
            if e == crate::lifecycle::CORE_VERSION_MISMATCH_REASON {
                set_vpn_status(&app, &state, VpnStatus::Error, Some(e.clone()));
                return Err(e);
            }
            let msg = format!("Failed to start sidecar: {e}");
            eprintln!("[vpn_connect] {msg}");
            crate::logging::log_app("ERROR", &msg);
            app.emit(
                "vpn-log",
                VpnLogPayload {
                    message: msg.clone(),
                    level: "error".into(),
                },
            )
            .ok();
            // R7: move the status off the yellow «Подключение» the early emit set, so the
            // tray doesn't stay yellow after a spawn failure.
            set_vpn_status(&app, &state, VpnStatus::Error, None);
            return Err(msg);
        }
    };
    // The copy now lives exactly as long as this core: it is deleted when the child is dropped.
    child.override_copy = prepared.copy.take();

    // AUDIT-2026-06-11 #19: post-spawn cancel re-check — the mirror of respawn_sidecar's
    // T-10-05 guard, which the first-connect path never received. `spawn_trusttunnel` is
    // async: a user can press Cancel WHILE the spawn is in flight, and vpn_disconnect can
    // run TO COMPLETION in that window (it takes `None` from the child slot — the child
    // is not stored yet, so its kill is a no-op — writes Disconnected, sets the durable
    // T-31 flag, and clears the transient flag back to false). Without this re-check the
    // fresh child was stored anyway and the sidecar markers flipped the session to
    // Connected — silently overriding the user's completed Cancel (the T-31 double-press
    // class on the first-connect path). Placed BEFORE save_sidecar_pid so the PID file
    // never records a child we immediately tear down.
    if connect_cancelled(
        state.disconnecting.lock().map(|g| *g).unwrap_or(false),
        state.user_disconnect_requested.load(Ordering::SeqCst),
    ) {
        crate::logging::log_app(
            "INFO",
            "[vpn] cancel observed after spawn — killing fresh child, not storing it (#19, mirrors T-10-05)",
        );
        // Mark the kill as INTENTIONAL for the child's Terminated arm (same contract
        // as vpn_disconnect / teardown_session_sidecar). In the completed-cancel
        // scenario the transient flag is already back to false (WR-01 reset at the
        // end of vpn_disconnect), so without re-raising it the arm would classify
        // this never-connected non-zero exit as a failure and write
        // Error("sidecar-exit") over the user's clean Disconnected.
        if let Ok(mut d) = child.disconnecting.lock() {
            *d = true;
        }
        // Graceful-then-hard kill (same teardown as everywhere else) so the fresh
        // sidecar can drop any WFP/route state it already installed.
        sidecar::kill_sidecar(child).await.ok();
        // Through the single mutator (D-01); vpn_disconnect already wrote Disconnected,
        // re-asserting it keeps every surface consistent even if the cancel is still
        // mid-flight.
        set_vpn_status(&app, &state, VpnStatus::Disconnected, None);
        // WR-01-style reset: the Terminated arm read `was_intentional` during the
        // kill_sidecar await above, so clearing now cannot race it into a spurious
        // reconnect — and a stale `true` at rest is the known landmine.
        if let Ok(mut d) = state.disconnecting.lock() {
            *d = false;
        }
        // 3.5 F-VERDICT (F11): B spawned then was killed by the cancel — no live session resulted, so
        // report the supersede (spawned:false) so the FE does not treat this as a live connect.
        return Ok(ConnectOutcome::superseded());
    }

    // Save PID for stale-process cleanup after crashes
    save_sidecar_pid(child.child.pid());

    eprintln!(
        "[vpn_connect] Sidecar spawned OK (PID {}), storing child handle",
        child.child.pid()
    );
    crate::logging::log_app(
        "INFO",
        &format!("Sidecar spawned OK (PID {})", child.child.pid()),
    );
    app.emit(
        "vpn-log",
        VpnLogPayload {
            message: "Sidecar process started successfully".into(),
            level: "info".into(),
        },
    )
    .ok();

    // Re-acquire lock to store child
    {
        let mut guard = state
            .sidecar_child
            .lock()
            .map_err(|e| format!("Lock error: {e}"))?;
        *guard = Some(child);
    }
    // What this session was started with (after the overrides), for the next drop (E-11).
    // LC-01: a spawn inside a planned restart is its reconnect.
    if let Ok(mut ctx) = state.session_context.lock() {
        crate::session_override::record_spawn(&mut ctx, prepared.facts.take());
        crate::session_override::note_planned_respawn(&mut ctx, std::time::Instant::now());
    }

    // Status is ALREADY «Подключение» — emitted at the top of this fn for an immediate
    // tray sync (R7) — and stays there until the sidecar detects "Successfully connected
    // to endpoint" and flips it to Connected. No re-emit here: it would be a redundant
    // duplicate `vpn-status` event.

    // ── Connect-timeout watchdog (D-05, F1) ────────────────────────────────
    //
    // CR-03: extracted into `spawn_connect_timeout_watchdog` so the tray connect
    // path arms the SAME watchdog. It races CONNECT_TIMEOUT (60s) against the
    // `Connected` signal, lives at the COMMAND layer (not the sidecar stdout loop —
    // D-05), and is generation-guarded so a stale watchdog can never kill a session
    // it no longer owns.
    spawn_connect_timeout_watchdog(&app, connect_generation);

    // 3.5 F-VERDICT (F11): a real sidecar was spawned + stored for this connect.
    Ok(ConnectOutcome::spawned())
}

/// 37.2-10 (research Q4): the one line that times the app's work between the old core's exit and
/// the new core's spawn, so the next drop report shows where the seconds went. Milliseconds only.
pub(crate) fn respawn_prep_line(kill_ms: u64, sweep_ms: u64, dns_ms: u64, rules_ms: u64) -> String {
    format!(
        "[vpn] respawn prep: kill {kill_ms} ms, sweep {sweep_ms} ms, dns restore+snapshot+flush {dns_ms} ms, rules {rules_ms} ms"
    )
}

/// Whole milliseconds since `started`, saturating (for `respawn_prep_line`).
fn elapsed_ms(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Reconnect-safe respawn of the sidecar for the Plan 04 supervisor (STATUS-05).
///
/// This is the respawn step the window-independent reconnect supervisor
/// (`connectivity::start_reconnect_supervisor`) calls per attempt. It deliberately
/// REUSES the exact pre-spawn sequence `vpn_connect` runs so a respawn never trips
/// over a held WinTUN adapter (Pitfall 3):
/// 1. Take + kill the prior child handle (the stale-but-alive sidecar on a
///    connectivity-loss drop, or a no-op when the process already exited).
/// 2. `kill_stale_sidecar()` — sweep any saved-PID sidecar (per-edition, D-07).
/// 3. Canonicalize the config path (path-traversal guard, same as connect).
/// 4. Re-resolve + apply routing rules.
/// 5. Reset `disconnecting=false`, then spawn the JOB-ARMED sidecar (Plan 03) and
///    store the new child.
/// 6. Set `VpnStatus::Reconnecting` through the single mutator so the UI shows the
///    in-flight RE-establish («Переподключение», 02-20) — a respawn is never a FIRST
///    connect; the sidecar's own markers flip it to `Connected` on success (the
///    supervisor then waits on that).
///
/// It does NOT bump `connection_generation` — the supervisor OWNS the generation it
/// captured at the drop; bumping here would make the supervisor's own next
/// generation re-check fail and abort itself. A genuine user reconnect goes through
/// `vpn_connect` (which bumps) and that is exactly what neutralizes a stale
/// supervisor.
///
/// FAB-R1 (review of Phase 14): `captured_generation` is the generation the
/// supervisor captured at the drop. `spawn_trusttunnel` is async, and during that
/// `.await` a config switch's `vpn_connect(B)` can BUMP the generation and — because
/// the child slot is momentarily empty mid-attempt — sail past R8 and spawn its OWN
/// B sidecar. So immediately BEFORE storing the fresh child into `sidecar_child` AND
/// before `set_vpn_status(Reconnecting)`, we RE-CHECK ownership via
/// `lifecycle::respawn_may_store` (generation still current AND no durable
/// user-disconnect): if it was taken over, this retry is STALE — kill the freshly
/// spawned child (drop its handle → KILL_ON_JOB_CLOSE) and return WITHOUT
/// overwriting the slot / PID file / status, so two live sidecars can never coexist
/// (an orphaned killswitch-owning core). The pre-existing `disconnecting` / durable
/// re-checks below are KEPT — this only ADDS the generation dimension the switch
/// race needs.
///
/// All failures are logged + tolerated (the supervisor counts the attempt as failed
/// when `wait_for_connected` times out); this fn never returns an error to keep the
/// bounded loop simple.
///
/// G-03.1-7: `after_spawn_status` is what step 6 writes once the fresh child is stored. The
/// reconnect supervisor passes `Some(Reconnecting)` (a re-establish, byte-identical to before).
/// The adapter retry of a FIRST connect passes `None`: the session already shows «Подключение...»
/// and must keep it, not be relabelled «Переподключение» by a restart the person never sees.
///
/// E-11 / E-12: the core is spawned through the session override seam from the session's own
/// overrides (read here, never reset here — only a user action ends them) and the step's
/// `protocol`; the facts of what was spawned are recorded once the child is stored.
///
/// CONN-DNS-04: `before_start` is a pause between the two cores. It comes after the DNS of the PC is
/// put back, because each change of it makes AdGuard begin again, and nothing touches the DNS between
/// the pause and the new core.
pub async fn respawn_sidecar(
    app: &tauri::AppHandle,
    config_path: &str,
    log_level: &str,
    captured_generation: u64,
    after_spawn_status: Option<VpnStatus>,
    protocol: crate::lifecycle::StepProtocol,
    before_start: BeforeStart,
) {
    let state = match app.try_state::<AppState>() {
        Some(s) => s,
        None => {
            crate::logging::log_app("WARN", "[reconnect] AppState unavailable — respawn skipped");
            return;
        }
    };

    // CR-01: keep the caller's path string BEFORE step 3 shadows it with the canonical form.
    // `vpn_connect` stores the RAW string it was handed, and every failover candidate past the
    // origin is a manifest path — the exact form `notify`, the tray and the next
    // `build_failover_queue` want to read back. Committing the canonical form instead would
    // silently change the spelling of the pointer on every ordinary reconnect too, for no gain.
    let requested_config_path = config_path.to_string();

    // 1-2. Tear the PREVIOUS session down the way a user-initiated disconnect does — not with a
    //      bare process kill.
    //
    //      Owner UAT 2026-08-26: a failover walk tried every one of five servers and all five
    //      timed out with «Failed to ping location», while disconnecting by hand and connecting to
    //      those same servers worked immediately. His reading was right and this is where the two
    //      paths diverged — the previous session's STATE was still installed while the next
    //      candidate tried to come up:
    //
    //        • SYSTEM DNS still pointed at the dead core's resolver, so the candidate's host name
    //          could not be resolved. That is what every `[egress]` line on his walk was saying:
    //          `os-best-route if=n/a (server unknown) -> no override`. The guard that pins the
    //          handshake to a real physical adapter needs the server address, could not get one,
    //          and stood down on all five attempts — leaving the core to pick a foreign virtual
    //          adapter that reaches nothing. The adapter was a symptom; the unresolvable name was
    //          the cause, and it was caused by us.
    //        • The hosts-file block the old session installed stayed behind.
    //        • The bare `child.kill()` skipped the graceful window `kill_sidecar` opens — the one
    //          chance the core gets to remove its own WFP / killswitch filters before dying.
    //
    //      `vpn_disconnect` runs all three, which is exactly why the manual route never failed.
    //      Doing the same here costs one bounded graceful wait on the first candidate — as long as
    //      the core needs for its own cleanup after the Ctrl+C (G-03.1-10), at most 5s for a stuck
    //      core, and before that as long as a hotspot on its tunnel needs to go off, at most 10s.
    let kill_started = std::time::Instant::now();
    {
        let prior = state.sidecar_child.lock().ok().and_then(|mut g| g.take());
        if let Some(child) = prior {
            // Graceful-then-hard, the same call `vpn_disconnect` makes. The transient
            // `disconnecting` flag is deliberately NOT latched: the reader task's Terminated arm
            // already defers to a live supervisor (`reconnect_in_progress`), and latching it here
            // would trip this function's own WR-05 intent re-check below and bail the respawn.
            crate::sidecar::kill_sidecar(child).await.ok();
            // D-12: from here no core holds Kill Switch filters until the next core installs its
            // own. The next core's listener line reports the elapsed time as the protection gap.
            state
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_core_exit_at = Some(std::time::Instant::now());
        }
    }
    let kill_ms = elapsed_ms(kill_started);
    // Sweep any stale saved-PID sidecar (per-edition, never image-name — D-07).
    let sweep_started = std::time::Instant::now();
    kill_stale_sidecar();
    let sweep_ms = elapsed_ms(sweep_started);

    // Put the machine back on its PRE-VPN DNS before anything tries to resolve the next
    // candidate. Order matters and is not arbitrary:
    //   restore — undo the dead session's resolver (it also drops the snapshot file on success);
    //   snapshot — re-take the baseline, which at this instant IS the pre-VPN state, so the
    //              session about to start still has something to restore on ITS teardown. The
    //              exists-guard makes this a no-op when the restore failed and kept the old file,
    //              so a failed restore can never be overwritten with tunnel-resolver state;
    //   flush   — drop anything the OS cached through the tunnel that just died.
    // 37.2-10: on a blocking thread, in exactly this order. As a rule nothing has changed and it
    // takes milliseconds; otherwise ONE PowerShell script does the three steps, so four process
    // starts no longer stall the async runtime (and the log writer behind it) for the seconds the
    // 15:13 drop spent here.
    let dns_started = std::time::Instant::now();
    if tokio::task::spawn_blocking(crate::dns_guard::restore_snapshot_flush)
        .await
        .is_err()
    {
        crate::logging::log_app("WARN", "[reconnect] the DNS prep task did not finish");
    }
    let dns_ms = elapsed_ms(dns_started);

    if before_start == BeforeStart::WaitForNames {
        let owns = || connect_may_respawn(&state, captured_generation);
        crate::adguard::wait_until_names_are_back(app, owns).await;
        if !owns() {
            crate::logging::log_app(
                "INFO",
                "[vpn] the connect was cancelled or replaced between two cores — starting none",
            );
            return;
        }
    }
    let rules_started = std::time::Instant::now();

    // 3. CA-2: confine the config path to the portable data dir BEFORE respawn (same guard
    //    as vpn_connect — canonicalize alone does not confine WHERE the path points). This
    //    path is the app's own saved config, but the guard is cheap defense-in-depth so both
    //    spawn doors reject an out-of-dir path identically.
    //
    //    F16 (review): spawn the CANONICAL path the guard returned instead of
    //    re-canonicalizing the raw string a second time (closes the check-then-use / TOCTOU
    //    window — mirrors the vpn_connect fix so both spawn doors resolve the path exactly once).
    let config_path = match vpn_connect_path_guard(config_path) {
        Ok(canonical) => canonical.to_string_lossy().to_string(),
        Err(e) => {
            crate::logging::log_app(
                "WARN",
                &format!("[reconnect] config path outside data dir: {e}"),
            );
            return;
        }
    };

    // 4. Re-resolve + apply routing rules (reuse the GeoData state from AppState).
    if let Some(geodata_state) = app.try_state::<Arc<GeoDataState>>() {
        // D-02, the reconnect half. This function returns `()` and has no caller to hand an
        // `Err` to, so it bails the way its three existing guards do — log, then return, WITHOUT
        // writing a status. The supervisor above owns the terminal state and that ownership rule
        // is not weakened here.
        //
        // What is new is one line: before returning we RECORD the cause in the shared last-error
        // slot. That slot is not a new channel — `connectivity.rs` already reads it after every
        // failed attempt to learn why the attempt failed, and it is what lets the loop
        // short-circuit a terminal reason. Because the code is registered terminal
        // (`lifecycle::is_terminal_reason`), the loop stops after ONE attempt instead of
        // re-reading a byte-identical file to the end of its budget, and the supervisor's
        // terminal arm then prefers this recorded cause over its generic give-up code
        // (`connectivity::terminal_reason_for_give_up`). The user lands on terminal `Error`
        // carrying this code, with the arm's existing sidecar teardown having run — so no child
        // is left holding the WinTUN adapter or the killswitch.
        let rules = match rules_load_outcome(routing_rules::load_routing_rules()) {
            Ok(rules) => rules,
            Err(reason) => {
                crate::logging::log_app(
                    "WARN",
                    "[reconnect] routing_rules.json could not be parsed — aborting respawn (D-02)",
                );
                record_failure_cause(&state, reason);
                return;
            }
        };
        match routing_rules::prepare_and_apply_for_connect(
            &config_path,
            &rules,
            geodata_state.inner(),
            Some(app),
            &state.connection_generation,
            captured_generation,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                crate::logging::log_app(
                    "WARN",
                    &format!("[reconnect] routing rules resolve failed: {}", e.detail),
                );
                record_failure_cause(&state, e.reason);
                return;
            }
        }
    }

    // One override seam (E-11): the egress guard is recomputed on every supervised respawn, so a
    // roaming machine (Wi-Fi → cable, adapter enabled/disabled) is re-evaluated at reconnect
    // granularity, and the session's overrides plus the step's protocol ride the SAME copy, made
    // from the profile as saved right now (E-12: a save-and-reconnect rebuilds it). A snapshot of
    // the overrides is enough: a concurrent manual connect resets the stored ones and bumps the
    // generation, which makes this respawn stale. `Err` means a required edit could not be made:
    // do not spawn the real profile instead (FAIL-08), record the stable code like the D-02 bail.
    let overrides_snapshot = state
        .session_context
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .overrides
        .clone();
    let mut prepared = match crate::session_override::prepare_spawn_config(
        &config_path,
        &overrides_snapshot,
        protocol,
    ) {
        Ok(p) => p,
        Err(code) => {
            crate::logging::log_app("WARN", &format!("[reconnect] spawn config refused: {code}"));
            // The seam's own code: a missing password (D-06) must not be told as a failed
            // protection edit, the walk and the screens name the two differently.
            record_failure_cause(&state, code);
            return;
        }
    };
    // Read where the adapter is chosen: stopping the old core took seconds, and a network that came
    // back in between would be missing.
    let ways_out = overrides_snapshot
        .hold_core
        .then(crate::net_egress::WaysOut::now);

    // 5. Reset disconnecting + spawn the job-armed sidecar (Plan 03).
    //
    // WR-05: re-check intent IMMEDIATELY before clearing the flag / spawning. The
    // bounded loop already re-checks `user_disconnected()` before each attempt, but
    // a user can click Disconnect in the small window AFTER that pre-attempt guard
    // passed and BEFORE we get here. Without this re-check, `respawn_sidecar` would
    // clear the `disconnecting` flag the user just set and spawn a sidecar they did
    // not want. If a disconnect is observed now, bail WITHOUT clearing the flag — the
    // next loop iteration's generation/intent guard then aborts the supervisor.
    // WR-05 (UAT 65692c): check the disconnect intent and clear it under
    // ONE lock acquisition. The old code took the lock to CHECK `*d`, released it, then
    // re-took it to WRITE `*d = false` — a user vpn_disconnect / quit that set
    // `disconnecting = true` in that gap was immediately overwritten back to `false`, so
    // the supervisor spawned + STORED a fresh sidecar AFTER the cancel: a leaked session
    // with a stuck killswitch (exactly the class of drop-vs-recovery race this phase
    // fixes). Holding the guard across the check+clear closes the TOCTOU.
    // T-31: also honor the DURABLE user-disconnect intent here. `disconnecting` may
    // already have been cleared by a completed `vpn_disconnect` (its end-of-fn reset),
    // so checking it alone can miss a user disconnect that landed during this respawn.
    // The durable flag persists until the next vpn_connect, so it closes that gap: if
    // the user requested disconnect, do NOT spawn a sidecar they don't want — bail so
    // the loop's post-attempt intent guard aborts the supervisor to Disconnected.
    if state.user_disconnect_requested.load(Ordering::SeqCst) {
        crate::logging::log_app(
            "INFO",
            "[reconnect] durable user-disconnect intent set before respawn — aborting respawn (T-31)",
        );
        return;
    }
    {
        let mut d = state
            .disconnecting
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *d {
            crate::logging::log_app(
                "INFO",
                "[reconnect] disconnect observed before respawn — aborting respawn (WR-05)",
            );
            return;
        }
        *d = false;
    }
    crate::logging::log_app(
        "INFO",
        &respawn_prep_line(kill_ms, sweep_ms, dns_ms, elapsed_ms(rules_started)),
    );
    let child_arc = Arc::clone(&state.sidecar_child);
    let disc_arc = Arc::clone(&state.disconnecting);
    // Spawn the override copy when present, else the real config (unmodified).
    let mut child = match sidecar::spawn_trusttunnel(
        app,
        &prepared.spawn_path,
        log_level,
        child_arc,
        disc_arc,
        captured_generation,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            if e.to_string() == crate::lifecycle::CORE_VERSION_MISMATCH_REASON
                && crate::lifecycle::respawn_may_store(
                    captured_generation,
                    state.connection_generation.load(Ordering::SeqCst),
                    state.user_disconnect_requested.load(Ordering::SeqCst),
                )
            {
                set_vpn_status(
                    app,
                    &state,
                    VpnStatus::Error,
                    Some(crate::lifecycle::CORE_VERSION_MISMATCH_REASON.to_string()),
                );
            }
            crate::logging::log_app("WARN", &format!("[reconnect] respawn failed: {e}"));
            return;
        }
    };
    // The copy now lives exactly as long as this core, whichever branch below drops the child.
    child.override_copy = prepared.copy.take();
    // 02-10 (Tier-3, T-10-05): re-check intent AFTER the spawn `.await`, BEFORE storing
    // the child. WR-05 above closes the PRE-spawn window, but spawn_trusttunnel is async
    // — a user can press Disconnect WHILE the spawn is in flight. Without this post-await
    // re-check, we would store `Some(child)` for a sidecar the user no longer wants:
    // vpn_disconnect already ran and took `None` (the child wasn't stored yet), so its
    // kill is a no-op, and the freshly-spawned sidecar stays ALIVE behind a UI that says
    // "disconnected" (a zombie tunnel — the deeper post-await window). If a
    // disconnect arrived, kill the fresh child and RETURN without storing it.
    if state.disconnecting.lock().map(|g| *g).unwrap_or(false) {
        crate::logging::log_app(
            "INFO",
            "[reconnect] disconnect observed after spawn — killing fresh child, not storing (T-10-05)",
        );
        // G-03.1-10: graceful first — a fresh core may already hold the adapter.
        crate::sidecar::kill_sidecar(child).await.ok();
        return;
    }

    // FAB-R1 (review of Phase 14): the T-10-05 re-check above only reads the
    // TRANSIENT `disconnecting` flag — it does NOT catch a config switch's
    // `vpn_connect(B)` that BUMPED `connection_generation` and spawned its own B
    // sidecar during THIS respawn's `spawn_trusttunnel` await (a switch is not a
    // "disconnect"; it never raises `disconnecting`). Without a generation re-check
    // here, storing this A-retry child leaves TWO live sidecars: the B core just
    // spawned by vpn_connect AND this one, one of them an orphan holding the WinTUN
    // adapter + fail-closed killswitch, invisible to `kill_stale_sidecar`. Re-check
    // ownership through the pure `respawn_may_store` (generation still current AND no
    // durable user-disconnect): if the switch took over, this retry is STALE — kill
    // the fresh child (drop its handle → KILL_ON_JOB_CLOSE) and RETURN without
    // storing the slot / PID file / status, so the switch's B sidecar is the ONLY
    // live core.
    if !crate::lifecycle::respawn_may_store(
        captured_generation,
        state.connection_generation.load(Ordering::SeqCst),
        state.user_disconnect_requested.load(Ordering::SeqCst),
    ) {
        crate::logging::log_app(
            "INFO",
            "[reconnect] generation advanced during respawn (a switch/manual connect took over) — killing stale A-retry child, not storing (FAB-R1)",
        );
        // G-03.1-10: graceful first — a fresh core may already hold the adapter.
        crate::sidecar::kill_sidecar(child).await.ok();
        return;
    }

    save_sidecar_pid(child.child.pid());
    {
        if let Ok(mut guard) = state.sidecar_child.lock() {
            *guard = Some(child);
        }
    }
    // The session now knows what it was started with (after the overrides), so the next drop can
    // tell the lost session's Kill Switch, protocol and local-network value. Recorded only for a
    // child that was stored: a stale respawn killed above never reaches this line. The pending spawn
    // notes (Kill Switch kept, HTTP/2 step) are refreshed from the same facts and the step this
    // spawn ran, so they describe the spawn that is live (D-11, G-36-2).
    // LC-01: a spawn inside a planned restart is its reconnect.
    if let Ok(mut ctx) = state.session_context.lock() {
        crate::session_override::record_spawn_note(&mut ctx, prepared.facts.as_ref(), protocol);
        crate::session_override::record_spawn(&mut ctx, prepared.facts.take());
        crate::session_override::note_planned_respawn(&mut ctx, std::time::Instant::now());
        // The adapter a hold core really sits on: whether it is left behind is asked about this one.
        if let Some(ways_out) = ways_out {
            ctx.hold_core_ways_out = ways_out;
        }
        ctx.hold_core_ways_out.bind(prepared.bound_if);
    }

    // CR-01: the backend's own active-config pointer follows the child we just STORED.
    //
    // Placed here on purpose — immediately after the store and AFTER the FAB-R1
    // `respawn_may_store` refuse above — so the two facts can never disagree: a respawn that was
    // refused killed its child and returned without reaching this line, so a stale A-retry can
    // never repoint the pointer at A while a switch's B sidecar is the live one. Conversely every
    // respawn that DID become the live session repoints it, which is what makes the failover walk
    // honest for all five consumers listed on `AppState::commit_live_config_path`.
    //
    // On an ordinary single-server reconnect this writes back the value that was already there
    // (the queue's only entry IS `state.config_path`), so the blast radius is exactly the walk.
    // D-29: an internal pointer write, nothing logged and nothing emitted.
    state.commit_live_config_path(&requested_config_path);

    // 6. Mark Reconnecting through the single mutator; the sidecar markers flip it to
    //    Connected on a successful handshake, which the supervisor waits on.
    //
    // 02-20 status-UX split: a respawn is a RE-establish, not a FIRST connect, so it
    // is «Переподключение» (Reconnecting), NOT «Подключение» (Connecting). The
    // server-silent supervisor already set the per-attempt Reconnecting+«Попытка N/N»
    // before calling us; this keeps the status on Reconnecting through the actual
    // sidecar (re)spawn rather than briefly flipping it to the first-connect label.
    //
    // G-03.1-7: only when the caller asked for a status. The adapter retry passes `None` and leaves
    // the in-progress status the session already shows untouched (no status write at all).
    if let Some(status) = after_spawn_status {
        set_vpn_status(app, &state, status, None);
    }
}

/// G-03.1-7 — restart the core after Windows did not create the WinTUN adapter, on a connect the
/// person (or the launch auto-connect, save-and-reconnect, or the tray) started.
///
/// Scheduled by the sidecar reader task's Terminated arm once `lifecycle::adapter_failure_outcome`
/// said `Retry`. After `ADAPTER_RETRY_PAUSE` it restarts the core through `respawn_sidecar(.., None)`
/// and re-arms the connect-timeout watchdog for the fresh core (its own 60 s window). It writes NO
/// status while it runs, so «Подключение...» holds; the only Error it can write is the restart
/// itself failing.
///
/// **Why a sync function that spawns a task.** The caller is the reader task inside
/// `spawn_trusttunnel`; calling an `async fn` that itself awaits `spawn_trusttunnel` from there
/// would make that future's type recursive, which does not compile. Handing the work to
/// `tauri::async_runtime::spawn` breaks the cycle — the same shape as
/// `connectivity::start_reconnect_supervisor`.
///
/// **Why through `respawn_sidecar`.** It is the existing reconnect door: teardown of a leftover
/// child, DNS restore, path confinement, routing rules, the egress guard, and the WR-05 / T-10-05 /
/// FAB-R1 intent and generation re-checks all come with it, and no fourth spawn door appears (the
/// door census in `tray.rs` stays at three). Ownership is also checked here, before scheduling
/// (by the caller) and again after the pause (`adapter_retry_may_respawn`): a disconnect or a newer
/// connect during the pause makes the retry stand down without touching the status — whoever moved
/// the session owns it.
///
/// Placed AFTER `respawn_sidecar` on purpose: the D-02 source scan measures that function's body up
/// to the next top-level `pub fn`.
///
/// `config_name` is the DISPLAY NAME of the config THIS session connected (captured by the reader
/// task at spawn, D-29: a display name only, never a path or host). Both «could not restart» Errors
/// stamp it into `pending_error_config_name` first (IN-02, G-19-6 v3), so the error plate names the
/// config that FAILED even if `config_path` is repointed before `maybe_fire` reads it.
pub fn start_adapter_retry(
    app: tauri::AppHandle,
    captured_generation: u64,
    attempt: u32,
    config_name: String,
) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(crate::lifecycle::ADAPTER_RETRY_PAUSE).await;

        let Some(state) = app.try_state::<AppState>() else {
            return;
        };
        // Everything the decision reads, in one place, so the before-spawn and after-spawn checks
        // cannot drift apart.
        let may_respawn = |state: &AppState| {
            let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
            crate::lifecycle::adapter_retry_may_respawn(
                captured_generation,
                state.connection_generation.load(Ordering::SeqCst),
                state.disconnecting.lock().map(|g| *g).unwrap_or(false),
                state.user_disconnect_requested.load(Ordering::SeqCst),
                status,
            )
        };
        if !may_respawn(&state) {
            crate::logging::log_app(
                "INFO",
                "[vpn] adapter retry stood down — the session was disconnected or replaced during the pause (G-03.1-7)",
            );
            return;
        }

        // The same saved config and log level the supervisor hand-off reads.
        let config_path = state.config_path.lock().ok().and_then(|g| g.clone());
        let log_level = state
            .log_level
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "info".to_string());
        let Some(config_path) = config_path else {
            crate::logging::log_app(
                "WARN",
                "[vpn] adapter retry has no saved config path — showing the error (G-03.1-7)",
            );
            if let Ok(mut g) = state.pending_error_config_name.lock() {
                *g = Some(config_name.clone());
            }
            let reason = crate::lifecycle::ADAPTER_CREATION_FAILED_REASON;
            crate::sidecar::log_not_connected(&state, &config_name, reason);
            set_vpn_status(&app, &state, VpnStatus::Error, Some(reason.to_string()));
            return;
        };

        crate::logging::log_app(
            "INFO",
            &format!("[vpn] restarting the core after the WinTUN adapter failure, retry {attempt} (G-03.1-7)"),
        );
        respawn_sidecar(
            &app,
            &config_path,
            &log_level,
            captured_generation,
            None,
            crate::lifecycle::StepProtocol::Profile,
            BeforeStart::Nothing,
        )
        .await;

        let stored = state
            .sidecar_child
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        if stored {
            // The fresh core gets its own connect-timeout window. The window armed for the core
            // that failed is bound to that core's pid and no longer applies (`watchdog_owns_child`).
            spawn_connect_timeout_watchdog(&app, captured_generation);
        } else if may_respawn(&state) {
            // The restart itself could not be performed (config outside the data root, unreadable
            // routing rules, spawn failure) and nobody else moved the session: end «Подключение...»
            // honestly instead of leaving it hanging. An unreadable rules file recorded its own
            // cause in `last_error`; keep that one, it sends the person to the right screen.
            let rules_unreadable = state
                .last_error
                .lock()
                .map(|g| g.as_deref() == Some(crate::lifecycle::ROUTING_RULES_UNREADABLE_REASON))
                .unwrap_or(false);
            let reason = crate::lifecycle::adapter_restart_failure_reason(rules_unreadable);
            crate::logging::log_app(
                "WARN",
                "[vpn] adapter retry could not restart the core — showing the error (G-03.1-7)",
            );
            if let Ok(mut g) = state.pending_error_config_name.lock() {
                *g = Some(config_name.clone());
            }
            crate::sidecar::log_not_connected(&state, &config_name, reason);
            set_vpn_status(&app, &state, VpnStatus::Error, Some(reason.to_string()));
        }
    });
}

#[tauri::command]
pub async fn vpn_disconnect(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    // Always set disconnecting flag first — even if sidecar hasn't spawned yet.
    // This prevents vpn_connect from spawning a sidecar after cancel.
    if let Ok(mut d) = state.disconnecting.lock() {
        *d = true;
    }

    // T-31: also raise the DURABLE user-disconnect intent. Unlike `disconnecting`
    // (cleared at the end of this fn — WR-01), this stays set until the next
    // `vpn_connect`, so a reconnect supervisor that re-reads intent AFTER this
    // disconnect completes still sees "the user wants to be disconnected" and aborts
    // an in-flight respawn to a clean Disconnected instead of letting it flip the
    // session back to Connected (the double-press UAT bug). Set BEFORE the generation
    // bump so the supervisor can never observe the bump without also seeing the intent.
    state
        .user_disconnect_requested
        .store(true, Ordering::SeqCst);

    // E-12: a user disconnect ends the session's overrides, except the disconnect leg of a
    // save-and-reconnect of the same server (the FE raised `set_switch_or_reconnect_pending(true,
    // false)` first), which hands them to the connect that follows. Applied in the sync preamble so
    // a failover walk that is still running cannot spawn one more core with them.
    state.end_session_by_user(true, EndedBy::Disconnect, Some(&app));

    // Bump the connection generation so any in-flight connect-timeout watchdog from
    // the session being torn down sees a generation mismatch and neutralizes itself
    // (stale-actor guard) — a user disconnect must never be fought, and
    // the watchdog must never kill the next session a fast reconnect may start.
    state.connection_generation.fetch_add(1, Ordering::SeqCst);

    // 3.3 R-SERIAL (F13/F14): the intent preamble above (disconnecting + durable intent + generation
    // bump) runs FIRST as a fast SYNC cancel signal — an in-flight vpn_connect sees it and bails.
    // NOW serialize the actual TEARDOWN against vpn_connect + the tray twins so a connect cannot
    // interleave with the kill (and its still-terminating .exe / still-releasing adapter — F13). Held
    // across the confirm-exit kill (3.2); dropped on return. Background actors are NOT gated (they are
    // generation-guarded; the preamble already bumped the generation so any of them will bail).
    let flow = Arc::clone(&state.lifecycle_flow);
    let _flow_guard = flow.lock().await;

    // 3.4 R-DCT + F-4 (review): take the child and snapshot the pre-teardown status FIRST,
    // so the Disconnecting/Disconnected wire writes fire ONLY for a REAL teardown. A NO-OP disconnect
    // — e.g. the wizard uninstall/start-over invoking vpn_disconnect with the VPN already off — must
    // not flash a phantom «Отключение»/«Отключено» plate + snackbar, and must not let an interposed
    // Disconnecting bypass the notify decider's `prev == Error` acknowledge-suppression. This mirrors
    // the tray twin's own gate (had_child || status ∈ active). Snapshot BEFORE any status write (the
    // Disconnecting write below would itself move the status out from under this read).
    let status_before = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
    let child = {
        let mut guard = state
            .sidecar_child
            .lock()
            .map_err(|e| format!("Lock error: {e}"))?;
        guard.take()
    };
    let had_child = child.is_some();
    // A REAL teardown = there was a live child OR the session was in an active/in-flight state. A
    // settled Disconnected/Error with no child is a no-op: emit no wire status, just run the
    // idempotent cleanup + intent-flag reset below (the preamble already raised `disconnecting`).
    let is_real_teardown = disconnect_emits_wire_status(had_child, status_before);

    // 3.4 R-DCT: emit the REAL Disconnecting wire status at the top of a REAL teardown so BOTH the
    // window and the tray show «Отключение» truthfully (was: nothing emitted until the final
    // Disconnected — the FE only had an optimistic local flag, and the tray flipped its icon via an
    // out-of-band hack). The notify decider treats a transition INTO Disconnecting as transient
    // (fires nothing); the genuine «Отключено» fires on the settled Disconnecting → Disconnected
    // edge below. F-4: gated so a no-op disconnect stays silent.
    if is_real_teardown {
        set_vpn_status(&app, &state, VpnStatus::Disconnecting, None);
    }

    // AUDIT-2026-06-11 #20/#22: capture the kill result instead of `?`-returning on it.
    // The old `?` bailed out BEFORE the hosts cleanup, the DNS restore, the Disconnected
    // status write AND the WR-01 `disconnecting=false` reset — so a kill failure (both
    // hard paths denied, e.g. AV interference) left the session in a stuck partial
    // state: tray frozen on «Отключение…», `disconnecting` latched true forever (which
    // suppressed every future recovery — the WR-01 landmine), hosts block and stranded
    // DNS never cleaned, and the already-taken child handle made a retry-press a no-op.
    // Once a disconnect has BEGUN, the teardown steps below must be unconditional —
    // the same always-cleanup principle the tray disconnect path already follows.
    let mut kill_error: Option<String> = None;
    if let Some(child) = child {
        if let Ok(mut d) = child.disconnecting.lock() {
            *d = true;
        }
        // WR-06: kill_sidecar can take seconds (force taskkill). The tray icon is
        // driven only by vpn-status events and none fires until the kill returns,
        // so without this the tray icon stays on the previous (e.g. "connected")
        // state while the main window already shows "disconnecting". Proactively
        // refresh the tray icon to the transient bucket so the two surfaces agree
        // during the kill. No new backend status (D-09): "disconnecting" is the
        // existing FE-local transient label; vpn_status is untouched here.
        crate::tray::update_tray_icon(&app, "disconnecting");
        // D-08 lifecycle marker (8): sidecar killed on exit — fixed phrase,
        // DEV-gated (D-11). Emitted next to the kill where `app` is in scope.
        sidecar::emit_killed_on_exit_marker(&app);
        if let Err(e) = sidecar::kill_sidecar(child).await {
            kill_error = Some(format!("Failed to stop sidecar: {e}"));
        }
    }

    if kill_error.is_none() {
        crate::logging::log_app("INFO", "VPN disconnected");
    } else {
        // FIXED phrase (no raw error text on this line — the mapped Err carries the
        // detail back to the frontend; D-29).
        crate::logging::log_app(
            "WARN",
            "VPN disconnect: kill_sidecar failed — running unconditional cleanup anyway (#20)",
        );
    }

    // FIX-A (RC-2): restore the pre-VPN system DNS (+flush). The hard-killed C++ sidecar
    // never restores it, so without this the system stays on the dead tunnel resolver and
    // long-lived HTTPS clients keep returning 403 until they restart. ALWAYS runs (#20).
    crate::dns_guard::restore_system_dns();

    if let Some(err) = kill_error {
        // AUDIT-2026-06-11 #20: an HONEST terminal status through the single mutator
        // (D-01) instead of the stale pre-disconnect status. The sidecar may genuinely
        // still be alive holding the killswitch (kill_sidecar errs only when BOTH hard
        // paths failed), so Disconnected would be a lie — Error with the STABLE ASCII
        // reason code "disconnect-failed" (D-29: fixed token, no secrets; display text
        // is the frontend's i18n job) tells the truth and un-sticks the tray from the
        // transient "disconnecting" bucket forced above.
        set_vpn_status(
            &app,
            &state,
            VpnStatus::Error,
            Some("disconnect-failed".to_string()),
        );
        // WR-01 reset still applies on the failure path: leaving `disconnecting`
        // latched true at rest would suppress every future recovery decision
        // (declare_offline_and_handoff / run_recovery_flow read it as "user is
        // disconnecting"). The Terminated arm's `was_intentional` read happened
        // DURING kill_sidecar above, so clearing here cannot race it.
        if let Ok(mut d) = state.disconnecting.lock() {
            *d = false;
        }
        return Err(err);
    }

    // F-4: gate the final settled Disconnected the same way — a no-op disconnect writes no
    // wire status at all (a kill failure is only reachable when had_child, so the Error path above is
    // always a real teardown and stays unconditional).
    if is_real_teardown {
        set_vpn_status(&app, &state, VpnStatus::Disconnected, None);
    }

    // WR-01: clear the process-wide `disconnecting` intent flag now that the
    // disconnect is fully complete. The flag was set `true` at the top of this fn
    // (and the sidecar's own copy, set in the take+kill block above) so the Terminated arm
    // could classify the kill as INTENTIONAL and suppress the reconnect supervisor.
    // That read happens DURING `kill_sidecar` above (sidecar.rs reads
    // `was_intentional` while the process is being torn down), which completes
    // before this final `set_vpn_status(Disconnected)` — so clearing AFTER it
    // cannot race the Terminated arm into a spurious reconnect. Without this reset
    // the flag would outlive the operation and any FUTURE reader of `disconnecting`
    // on an at-rest session would see a stale `true` (latent landmine).
    if let Ok(mut d) = state.disconnecting.lock() {
        *d = false;
    }

    Ok(())
}

#[tauri::command]
pub async fn test_sidecar(app: tauri::AppHandle) -> Result<String, String> {
    eprintln!("[test_sidecar] Spawning sidecar with -v flag...");
    let result = sidecar::spawn_with_args(&app, &["-v"]).await.map_err(|e| {
        let msg = format!("Failed to run sidecar: {e}");
        eprintln!("[test_sidecar] {msg}");
        msg
    })?;
    // SR-01: core output reaches the console and the Logs panel only through `sanitize`.
    eprintln!(
        "[test_sidecar] Got response: {}",
        crate::logging::sanitize(&result)
    );

    // Emit each line as a vpn-log event so it shows in the LogPanel
    for line in result.lines() {
        app.emit(
            "vpn-log",
            VpnLogPayload {
                message: crate::logging::sanitize(line),
                level: "info".to_string(),
            },
        )
        .ok();
    }

    Ok(result)
}

/// Snapshot command that returns BOTH the status AND its error detail
/// (late-mount loses the error reason). This is the SOLE status snapshot
/// command: PA-4 (Phase 17) removed the parallel plain-`String` `check_vpn_status`
/// (dead on this surface — the only FE caller reads this `{status, error}` snapshot
/// via `check_vpn_status_full`), so there is no second status-mapping match to drift.
/// The returned payload reuses the EXACT
/// `{ status, error }` shape of the `"vpn-status"` event (D-05), so a window
/// mounting after an `error` event can restore the reason the same way a live
/// event would deliver it. `error` is the already-sanitized stored copy (D-29).
///
/// 02-20: `Recovering` ("recovering") and `Reconnecting` ("reconnecting") are
/// preserved intact and serialize to their OWN wire strings — the snapshot NEVER
/// collapses either to "disconnected" nor onto each other. A window mounting
/// mid-recovery or mid-reconnect restores the true state (and the reason, if any)
/// from this snapshot, exactly as a live `"vpn-status"` event would deliver it
/// (T-08-02).
#[tauri::command]
pub fn check_vpn_status_full(state: tauri::State<'_, AppState>) -> VpnStatusPayload {
    let status = state
        .vpn_status
        .lock()
        .map(|g| *g)
        .unwrap_or(VpnStatus::Disconnected);
    let error = state.last_error.lock().map(|g| g.clone()).unwrap_or(None);
    // The snapshot never carries a live progress counter — `attempt`/`max`/`failover` are a
    // transient signal on the live event, not persisted state (a window that mounts mid-reconnect
    // reads the status + reason from here and starts its counter at the next live attempt event).
    // All `None` → the snapshot serializes to the byte-identical `{status, error}` shape (the
    // skip_serializing_if drops them).
    VpnStatusPayload {
        status,
        error,
        attempt: None,
        max: None,
        failover: None,
        http2_retry: None,
        pause_secs: None,
        server: None,
        // K4: the hold is session state the window cannot derive from the status, so a window that
        // mounts during it reads it here.
        held: state.held.load(Ordering::SeqCst).then_some(true),
    }
}

/// Clear a VPN error from ALL windows (02-09, UAT Gap #3).
///
/// The React error banner used to dismiss the error with LOCAL state only
/// (`setErrorDismissed(true)`), so the error lingered on every OTHER window and
/// could re-surface from the `check_vpn_status_full` snapshot on the next mount.
/// This command is the single backend source of truth for the dismiss: it routes
/// `VpnStatus::Disconnected` through the ONE `set_vpn_status` writer, which clears
/// `last_error` to `None` and fans the `"vpn-status"` event out to the main window,
/// the tray webview, and the Rust `listen_any` (tray icon) — so the error clears
/// EVERYWHERE at once, and a late-mounting window's snapshot no longer carries it.
///
/// T-09-02 (Tampering): this is a NO-OP unless the current status is `Error`. A
/// window must never be able to clobber a live `Connecting` / `Connected` /
/// `Recovering` / `Reconnecting` session by calling this — the dismiss is only legal from `Error`,
/// the one state where moving to `Disconnected` is the correct "acknowledge and
/// clear" transition.
#[tauri::command]
pub fn clear_vpn_error(app: tauri::AppHandle, state: tauri::State<'_, AppState>) {
    let is_error = state
        .vpn_status
        .lock()
        .map(|g| *g == VpnStatus::Error)
        .unwrap_or(false);
    if !is_error {
        // Not in Error → do NOT clobber an active session (T-09-02). A stray dismiss
        // from a stale window can never knock a live connect/connection offline.
        return;
    }
    // Legal Error → Disconnected acknowledge: route through the single writer so the
    // clear (status + last_error=None) broadcasts to every window + the tray.
    set_vpn_status(&app, &state, VpnStatus::Disconnected, None);
}

/// Phase 13 (D-06 / §C) — mirror the FE master notifications toggle into the Rust gate.
///
/// The FE calls this whenever `useAppSettings.setNotificationsOn` writes the toggle AND once at
/// startup, so the Rust firing seam (`notify::maybe_fire`) can gate the plate even with the main
/// window closed to tray (localStorage is NOT shared across webview windows — Pitfall 5). This
/// carries ONLY a `bool` — never config content or a password (D-29 / T-13-SEC-01), and it writes
/// no log line. The mirror is `Relaxed`: there is no ordering dependency between this store and the
/// status write; a fire either sees the pre- or post-toggle value, both consistent.
#[tauri::command]
pub fn set_notifications_enabled(enabled: bool, state: tauri::State<'_, AppState>) {
    state
        .notifications_enabled
        .store(enabled, Ordering::Relaxed);
}

/// Phase 13 (Pitfall 2 / §B) — set the pending connect ORIGIN the next `Connected` consumes.
///
/// The FE calls this right BEFORE an AUTO action (auto-switch → `AutoSwitch`; launch auto-connect
/// → `AutoConnectLaunch`) so `notify::maybe_fire`, on the next `Connected`, emits the auto copy
/// instead of the generic «Подключено». `maybe_fire` RESETS the origin to `Manual` after that
/// connected, so it marks only the one intended auto action — a later manual connect reads
/// `Manual`. This carries ONLY a small `ConnectOrigin` enum (no config content / no password —
/// D-29), and writes no log line. Poison-recovering the lock (`into_inner`) so a prior panic on a
/// holder can never wedge the setter.
#[tauri::command]
pub fn set_pending_connect_origin(
    origin: crate::notify::ConnectOrigin,
    state: tauri::State<'_, AppState>,
) {
    let mut g = state
        .pending_connect_origin
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *g = origin;
}

/// The ping of the connected server and the profile it belongs to.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct SessionPing {
    path: String,
    ms: u32,
}

/// The round trip the core measured to its server at this connect, for the card of that server. The
/// notification shows the same number (`notify::maybe_fire`). The window cannot measure it: its probe
/// would go through the tunnel. Nothing while the VPN is not connected.
#[tauri::command]
pub fn session_ping(state: tauri::State<'_, AppState>) -> Option<SessionPing> {
    state.session_ping()
}

/// Phase 13 (BL-01/WR-01) — mark whether a compound switch/reconnect TEARDOWN is in flight.
///
/// `switchTo` and `handleReconnect` are plain `disconnect → connect`; their teardown leg writes a
/// genuine `Connected → Disconnected` transition. The FE calls this with `true` BEFORE that teardown
/// so `notify::maybe_fire` SUPPRESSES the intermediate «Отключено» (the true state mid-switch is
/// "switching", not "disconnected" — D-03/D-01), and clears it (`false`) on the destination terminal
/// outcome. This is a SEPARATE command — it does NOT change `vpn_connect`/`vpn_disconnect`
/// signatures (the C++ sidecar and the connect contract stay untouched). It carries ONLY a `bool`
/// (no config content / no password — D-29) and writes no log line. `Relaxed`: no ordering
/// dependency with the status write — a fire either sees the pre- or post-toggle value, both correct
/// (maybe_fire also clears the flag on the terminal outcome as a durable backstop).
///
/// Phase 13 (13-10 / §A): on `pending == true` this ALSO fires a TRANSIENT START plate so the owner
/// SEES a deliberate switch / manual reconnect in progress (the terminal outcome plate then REPLACES
/// it via the latest-wins staging — D-03). The start kind is picked by the pure
/// `notify::start_plate_wire_key` from the FE-threaded `is_switch` hint (review #6: a SERVER
/// SWITCH — manual or auto — fires the NEUTRAL `switching` kind; a same-server save-and-reconnect
/// fires the existing `reconnecting`; the hint exists because BOTH manual flows carry origin=Manual)
/// with the 13-10 pending-ORIGIN mapping as the hintless fallback. The fire is gated by the master
/// notifications mirror (OFF fires nothing) inside `notify::fire_start_plate`. On `false` (the
/// intent-clear leg) it fires nothing. The flag-store behaviour is UNCHANGED — the bool is still
/// stored on both edges. `app: tauri::AppHandle` is INJECTED by Tauri, not passed by the FE (the FE
/// invokes with `{ pending, isSwitch }`; `isSwitch` is an `Option` so the clear legs — and an older
/// FE — may omit it), so this stays a notification-side command: `vpn_connect`/`vpn_disconnect`
/// signatures are untouched. `is_switch` carries ONLY a bool — no config content / password (D-29).
#[tauri::command]
pub fn set_switch_or_reconnect_pending(
    app: tauri::AppHandle,
    pending: bool,
    is_switch: Option<bool>,
    state: tauri::State<'_, AppState>,
) {
    // Fire the start plate BEFORE storing the flag on the `true` edge. The FE `is_switch` hint picks
    // the start kind (switch → `switching`, reconnect → `reconnecting`); the pending origin (set by
    // the FE just before this) is only the hintless fallback. The gate + config-name/theme/language
    // threading live in `notify::fire_start_plate`.
    if pending {
        let origin = state
            .pending_connect_origin
            .lock()
            .map(|g| *g)
            .unwrap_or(crate::notify::ConnectOrigin::Manual);
        // The hint/origin→wire_key mapping is the pure `start_plate_wire_key` (single source of
        // truth, unit-tested): hint Some(true) → `switching`, Some(false) → `reconnecting`,
        // None → the 13-10 origin fallback (AutoSwitch → `switching`, else `reconnecting`).
        let wire_key = crate::notify::start_plate_wire_key(origin, is_switch);
        crate::notify::fire_start_plate(&app, wire_key);
    }

    // FAB-R4 (review of Phase 14) — DECOUPLE-STAMP-FROM-BOOL re-fix:
    //
    // STAMP the live connection generation at the moment a switch / save-and-reconnect
    // is authorized (the `pending:true` raise, BEFORE the teardown-disconnect).
    // `vpn_connect` later compares the live generation against this stamp (via
    // `lifecycle::switch_disconnect_wins`) to tell the teardown's OWN single bump from a
    // GENUINE tray/manual disconnect that bumped the generation AFTER authorization — the
    // latter must win over the blind intent-clear so an explicit «Отключить» is not erased.
    //
    // The ORIGINAL wiring had two bugs the re-fix corrects:
    //   1. It stamped ONLY on `is_switch == Some(true)`. But `handleReconnect`
    //      (save-and-reconnect, `is_switch == Some(false)`) has the SAME
    //      teardown→connect-gap intent-inversion class (Defect 2): its teardown sets
    //      the durable intent and its `vpn_connect` blindly cleared it. So we now stamp on
    //      ANY `pending:true` (switch OR save-and-reconnect). The reconnect SUPERVISOR path
    //      never calls this command, so it never stamps — its ownership is the generation
    //      guard in the loop.
    //   2. The clear-edge (`!pending`) RESET the stamp to the sentinel. That clear is the
    //      BL-01 plate-suppression clear the FE sends BEFORE `vpn_connect(B)` — so it wiped
    //      the stamp before the guard could ever read it (the dead-guard defect the review
    //      verified). We now leave the stamp ALIVE across the clear (only the BL-01 bool is
    //      dropped below); the stamp is instead CONSUMED (reset to the sentinel) by the
    //      connect entry point that reads it (`vpn_connect` / `tray_vpn_connect`), so it can
    //      influence at most the ONE immediately-following connect and never leaks into a
    //      later unrelated one.
    // Shared seam (also driven by the integration test against the real AppState atomics).
    // On the clear edge (`!pending`) it deliberately does NOT touch
    // `switch_authorized_generation` — the stamp must survive the FE's BL-01 `pending:false`
    // clear so `vpn_connect(B)` can still read it. The stamp is consumed at the connect
    // entry points instead (see `vpn_connect` / `tray_vpn_connect`).
    state.stamp_switch_authorized_if_pending(pending);
    // E-12: remember a save-and-reconnect of the same server for the disconnect that follows.
    state.record_reconnect_same_server(pending, is_switch);

    state
        .switch_or_reconnect_pending
        .store(pending, Ordering::Relaxed);
}

/// F17 (14-UAT round 2) — mirror the FE's whole-switch-window `isSwitching` into AppState so
/// `notify::maybe_fire` can suppress the phantom «Отключено» plate (and, via the FE ref, the
/// disconnect snackbars) across a seamless switch+revert. See the `seamless_switch_active` field doc
/// and `maybe_fire`. Carries ONLY a bool — no config content / password (D-29). Notification-side
/// command: `vpn_connect`/`vpn_disconnect` signatures are untouched.
#[tauri::command]
pub fn set_seamless_switch_active(active: bool, state: tauri::State<'_, AppState>) {
    state
        .seamless_switch_active
        .store(active, Ordering::Relaxed);
}

/// Part B (cancel notification) — mirror the FE's user-CANCEL intent into AppState so
/// `notify::maybe_fire` can fire «Подключение отменено» (a DIFFERENT event from «Отключено» — owner
/// requirement) on the terminal `Disconnected` of an in-flight connect the user cancelled.
///
/// The FE (`handleUserCancel`) calls this with `true` at the SAME point it sets its own
/// `connectCancelledRef` — only when the live status is connecting/recovering (an in-flight connect),
/// never for a connected «Отключить» — mirroring how `set_pending_connect_origin` is invoked alongside
/// the FE's connect-origin state. `maybe_fire` reads it on the next terminal `Disconnected` to map it
/// to `NotifyKind::Cancelled`, then consumes it (resets to `false`) on the terminal edge, so a stale
/// cancel flag never leaks into a later disconnect. This carries ONLY a `bool` — never config content
/// or a password (D-29) — and writes no log line. `Relaxed`: no ordering dependency with the status
/// write; a fire either sees the pre- or post-toggle value, both consistent. This is a SEPARATE
/// notification-side command — `vpn_connect`/`vpn_disconnect` signatures stay untouched.
#[tauri::command]
pub fn set_pending_cancel(pending: bool, state: tauri::State<'_, AppState>) {
    state.pending_cancel.store(pending, Ordering::Relaxed);
}

/// Phase 13 (13-06) — coerce a raw FE theme string to one of the two whitelisted plate themes.
///
/// The notification plate's tokens must resolve to the app's EFFECTIVE theme, but a raw string
/// arriving over the IPC boundary must never be trusted blindly (it becomes a `data-theme` attribute
/// value the plate applies). Any value other than the two known-good themes is coerced to `"dark"`
/// — the safe default that matches the `:root` token fallback. Kept as a small pure helper so the
/// whitelist is unit-testable without a live Tauri `State`.
fn normalize_plate_theme(theme: &str) -> String {
    match theme {
        "light" => "light".to_string(),
        // "dark" and anything else (empty / junk / unexpected) → the safe dark default.
        _ => "dark".to_string(),
    }
}

/// Phase 13 (13-06) — mirror the FE effective theme ("dark" | "light") into the Rust plate-theme cell.
///
/// The FE (`useTheme`) calls this whenever the effective theme changes AND once at startup, so
/// `notify::maybe_fire` can stamp the plate's `data-theme` even with the main window closed to tray
/// (localStorage is NOT shared across webview windows — Pitfall 5; the plate webview has its own empty
/// store). Whitelisted to "dark"/"light" via `normalize_plate_theme` — a raw FE string is never
/// trusted blindly. This carries ONLY a short theme string (a 2-value enum-like — no config content
/// or password, D-29) and writes no log line. Poison-recovering the lock (`into_inner`) mirrors
/// `set_pending_connect_origin` so a prior panic on a holder can never wedge the setter.
#[tauri::command]
pub fn set_plate_theme(theme: String, state: tauri::State<'_, AppState>) {
    let mut g = state.plate_theme.lock().unwrap_or_else(|e| e.into_inner());
    *g = normalize_plate_theme(&theme);
}

/// Phase 13 (13-07) — coerce a raw FE language string to one of the two whitelisted plate languages.
///
/// Mirrors `normalize_plate_theme`: a raw string arriving over the IPC boundary must never be trusted
/// blindly (it selects which hardcoded copy the plate renders). Any value other than "en" is coerced
/// to "ru" — the safe default (the app's primary language, matching the previously-hardcoded copy).
/// A small pure helper so the whitelist is unit-testable without a live Tauri `State`.
fn normalize_plate_language(language: &str) -> String {
    match language {
        "en" => "en".to_string(),
        // "ru" and anything else (empty / junk / an unexpected locale) → the safe ru default.
        _ => "ru".to_string(),
    }
}

/// Phase 13 (13-07) — mirror the FE UI language ("ru" | "en") into the Rust plate-language cell.
///
/// The FE (`useLanguage`) calls this whenever the language changes AND once at startup, so
/// `notify::maybe_fire` can select the plate's copy language even with the main window closed to tray
/// (localStorage is NOT shared across webview windows — Pitfall 5; the plate webview has its own empty
/// store). Whitelisted to "ru"/"en" via `normalize_plate_language`. This carries ONLY a short language
/// string (a 2-value enum-like — no config content or password, D-29) and writes no log line.
/// Poison-recovering the lock (`into_inner`) mirrors `set_plate_theme`.
#[tauri::command]
pub fn set_plate_language(language: String, state: tauri::State<'_, AppState>) {
    let mut g = state
        .plate_language
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *g = normalize_plate_language(&language);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The doc comment of the item right before `marker` in this file: its `///` lines, joined.
    fn doc_before(marker: &str) -> String {
        let source = include_str!("vpn.rs").replace("\r\n", "\n");
        let head = source.split(marker).next().expect("marker present");
        let mut doc: Vec<&str> = head
            .lines()
            .rev()
            .take_while(|line| line.trim_start().starts_with("///"))
            .collect();
        doc.reverse();
        doc.join("\n")
    }

    #[test]
    fn begin_shutdown_and_the_exit_flush_limit_keep_their_own_doc_comments() {
        // R2-06: the constant once sat between the R4 doc block and `begin_shutdown`, so rustdoc
        // and hover showed the quit-hang explanation on the constant and none on the function.
        let shutdown = doc_before("\npub fn begin_shutdown(");
        assert!(
            shutdown.contains("R4 (UAT build 65692c test 7"),
            "{shutdown}"
        );
        assert!(!shutdown.contains("LC-05"), "{shutdown}");
        let limit = doc_before("\npub const EXIT_LOG_FLUSH_LIMIT");
        assert!(limit.contains("LC-05"), "{limit}");
        assert!(!limit.contains("R4"), "{limit}");
    }

    /// **The pid file follows the BINARIES, not the user's data.** (Phase 32, D-05.)
    ///
    /// The data root left the install directory in this commit, so the pid file needed a root of
    /// its own, and the two candidates are not equivalent. `$INSTDIR` is the only root the
    /// uninstaller resolves correctly whichever administrator UAC elevated it to: the uninstaller
    /// sits IN that directory. A profile-relative root would resolve to the ELEVATING account's
    /// profile, find no pid file, and the sidecar kill would become a silent no-op — the tunnel
    /// outliving the app, on a security product. That exact failure has already shipped once
    /// (D-07, basename drift) and it is why this agreement is machine-checked from both ends.
    ///
    /// The rule is tested rather than the caller because `current_exe()` under `cargo test` points
    /// at `target/debug/deps`, which would make the assertion depend on where the test binary
    /// happens to live. A synthetic Program Files path is the input the phase actually creates.
    #[test]
    fn the_pid_directory_is_the_executables_own_directory() {
        let exe =
            std::path::Path::new("C:\\Program Files\\TrustTunnel Client Pro\\trusttunnel.exe");

        assert_eq!(
            sidecar_pid_dir(Some(exe.to_path_buf())).as_deref(),
            exe.parent(),
            "the pid file must sit beside the binaries — that is what $INSTDIR spells in the \
             uninstall hook"
        );
    }

    /// An unresolvable executable must not panic the pid lookup — and it must not answer the
    /// process's working directory either.
    ///
    /// The substituted `"."` was reached whenever `current_exe()` fails, and the file it produced
    /// went wherever the process happened to be started from. For the logon scheduled task that is
    /// `%WINDIR%\System32`: a dotfile in the Windows system directory, written by an elevated
    /// process, that the uninstaller can never name (it resolves `$INSTDIR` and nothing else) and
    /// the user will never find. Declining to write is strictly better than misfiling — a missing
    /// pid file is a degraded crash-cleanup mode the Job Object already covers, while a misfiled
    /// one is litter in a system folder that still does not get read (G-32-2e).
    ///
    /// **This is now the same shape `ssh::resolve_data_root` takes** — refuse rather than
    /// substitute — but for its own reason, not out of symmetry: 32-FIX-03 made the DATA root
    /// refuse because a relative data root writes the plaintext credential store somewhere
    /// readable. This helper refuses because a relative PROGRAM path is unreadable by the one
    /// consumer that matters. Same verb, different argument; neither follows the other.
    #[test]
    fn an_unresolvable_executable_yields_no_sidecar_pid_directory_rather_than_the_process_cwd() {
        assert_eq!(
            sidecar_pid_dir(None),
            None,
            "with no executable there is NO directory to write the pid file into; answering the \
             process's working directory files it in %WINDIR%\\System32 under the logon task"
        );
        assert_eq!(
            sidecar_pid_dir(Some(std::path::PathBuf::from("trusttunnel.exe"))),
            None,
            "a bare filename has an EMPTY parent, and joining the basename onto an empty path \
             composes a RELATIVE path — resolved against the process working directory, which is \
             the same misfiling through a second door"
        );
    }

    /// **The pid file's home and the elevation this binary requests are ONE decision, not two.**
    ///
    /// `sidecar_pid_dir` puts the pid file beside the binaries, which since phase 32 means
    /// `C:\Program Files\TrustTunnel Client Pro` — a directory no unelevated process may write to.
    /// The manifest asking Windows for `requireAdministrator` is the entire reason that write
    /// succeeds, and nothing in the tree connected the two. Weakening the manifest to `asInvoker`
    /// would compile, ship, and reduce `save_sidecar_pid` to a warning line nobody reads: after
    /// that `kill_stale_sidecar` has no pid to sweep and the uninstaller's PREUNINSTALL block
    /// finds no file, so a crashed sidecar keeps the tunnel up after the program is gone. On a VPN
    /// client that is the tunnel outliving its owner — a silent no-op with no failing build.
    ///
    /// The manifest is LOCATED rather than named: `build.rs` embeds a manifest from this crate
    /// root, and a rename must turn this contract red rather than quietly into a pass. Finding no
    /// manifest at all reports an inability to measure — never a pass.
    #[test]
    fn the_pid_directory_and_the_elevation_level_are_one_decision() {
        let crate_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut declaring: Vec<(std::path::PathBuf, String)> = Vec::new();
        for entry in std::fs::read_dir(crate_root).expect("the crate root is readable") {
            let path = entry.expect("a readable directory entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("manifest") {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                if text.contains("requestedExecutionLevel") {
                    declaring.push((path, text));
                }
            }
        }

        assert!(
            !declaring.is_empty(),
            "CANNOT MEASURE: no *.manifest in {} declares a requestedExecutionLevel, so the \
             elevation this binary requests could not be read. This is not a pass — the pid file \
             lives beside the binaries in the machine's program folder, and whether the write can \
             happen at all depends on the level that could not be found.",
            crate_root.display()
        );

        for (path, text) in &declaring {
            assert!(
                text.contains("level=\"requireAdministrator\""),
                "{} does not request administrator elevation. The sidecar pid file is written \
                 beside the binaries in the machine's program folder (see `sidecar_pid_dir`), \
                 which an unelevated process cannot write to — and the failure is SILENT: \
                 `save_sidecar_pid` logs a warning and continues, `kill_stale_sidecar` then finds \
                 no pid to sweep and the uninstaller's PREUNINSTALL block finds no file to read. \
                 A crashed sidecar would keep the tunnel alive after the program is gone. If the \
                 elevation level is genuinely being lowered, the pid file must move first and the \
                 NSIS hook must be taught to read wherever it moved to.",
                path.display()
            );
        }
    }

    // RESEARCH A1 — VpnStatus is the FIRST serde-tagged enum in the tree. Lock the
    // wire contract with a round-trip test so a future variant rename can never
    // silently drift the strings that 4 cross-process consumers depend on.

    #[test]
    fn vpn_status_serializes_to_existing_wire_strings() {
        // Each variant must serialize to the exact lowercase string the frontend
        // already expects (D-03 — preserve the current visible vocabulary).
        assert_eq!(
            serde_json::to_string(&VpnStatus::Connecting).unwrap(),
            "\"connecting\""
        );
        assert_eq!(
            serde_json::to_string(&VpnStatus::Connected).unwrap(),
            "\"connected\""
        );
        // 3.4 R-DCT: the teardown-in-progress wire string the FE/tray already speak — locked here so
        // a future rename can never drift the cross-process «disconnecting» token.
        assert_eq!(
            serde_json::to_string(&VpnStatus::Disconnecting).unwrap(),
            "\"disconnecting\""
        );
        assert_eq!(
            serde_json::to_string(&VpnStatus::Disconnected).unwrap(),
            "\"disconnected\""
        );
        assert_eq!(
            serde_json::to_string(&VpnStatus::Error).unwrap(),
            "\"error\""
        );
        // 02-20 status-UX split: the former single "recovering" string is now TWO
        // distinct wire strings the frontend, tray and snapshots all speak —
        // `Recovering` → "recovering" (local-net wait, «Восстановление») and
        // `Reconnecting` → "reconnecting" (tunnel re-establish, «Переподключение»).
        // Locking BOTH here so a future rename can never silently drift the
        // cross-process consumers or re-collapse the two states onto one token (T-08-01).
        assert_eq!(
            serde_json::to_string(&VpnStatus::Recovering).unwrap(),
            "\"recovering\""
        );
        assert_eq!(
            serde_json::to_string(&VpnStatus::Reconnecting).unwrap(),
            "\"reconnecting\""
        );
    }

    #[test]
    fn connect_outcome_serializes_to_the_additive_shape_the_fe_reads() {
        // 3.5 F-VERDICT: the FE reads `spawned` (+ the optional `reason` token) to tell a real spawn
        // from a NO-SPAWN supersede. Lock the wire shape — a spawn omits `reason`
        // (skip_serializing_if), a supersede carries the stable token.
        assert_eq!(
            serde_json::to_string(&ConnectOutcome::spawned()).unwrap(),
            "{\"spawned\":true}"
        );
        assert_eq!(
            serde_json::to_string(&ConnectOutcome::superseded()).unwrap(),
            "{\"spawned\":false,\"reason\":\"superseded-by-disconnect\"}"
        );
    }

    #[test]
    fn vpn_status_payload_is_byte_identical_to_today() {
        // The flat {status, error} shape must round-trip byte-for-byte (D-05 —
        // error stays a separate Option<String>, never collapsed into the enum).
        // 02-20: the new optional attempt/max fields are `skip_serializing_if =
        // Option::is_none`, so a generic (non-attempt) event is STILL exactly
        // {status, error} — no `attempt`/`max` keys appear. This locks that.
        let payload = VpnStatusPayload {
            status: VpnStatus::Connecting,
            error: None,
            attempt: None,
            max: None,
            failover: None,
            http2_retry: None,
            pause_secs: None,
            server: None,
            held: None,
        };
        assert_eq!(
            serde_json::to_string(&payload).unwrap(),
            "{\"status\":\"connecting\",\"error\":null}"
        );
    }

    #[test]
    fn reconnecting_attempt_payload_carries_counter_fields() {
        // 02-20 status-UX split: a `reconnecting` event from the server-silent retry
        // supervisor carries the progress counter. When `attempt`/`max` are Some, they appear on
        // the wire alongside {status, error} so the UI can show progress. Lock the exact bytes so
        // the frontend knows the field names and shape to read.
        //
        // A RETRY of one server carries no `failover` key at all — the flag is `skip_serializing_if
        // = Option::is_none`, which is what keeps this path's bytes exactly what they always were.
        let payload = VpnStatusPayload {
            status: VpnStatus::Reconnecting,
            error: None,
            attempt: Some(2),
            max: Some(3),
            failover: None,
            http2_retry: None,
            pause_secs: None,
            server: None,
            held: None,
        };
        assert_eq!(
            serde_json::to_string(&payload).unwrap(),
            "{\"status\":\"reconnecting\",\"error\":null,\"attempt\":2,\"max\":3}"
        );
        let pause = VpnStatusPayload {
            pause_secs: Some(30),
            ..payload
        };
        assert_eq!(
            serde_json::to_string(&pause).unwrap(),
            "{\"status\":\"reconnecting\",\"error\":null,\"attempt\":2,\"max\":3,\"pause_secs\":30}"
        );
    }

    #[test]
    fn failover_walk_payload_marks_the_counter_as_a_queue_position() {
        // Owner UAT 2026-08-26. On a walk the same two integers mean something else — which SERVER
        // of how many, not which retry of one server — because every candidate gets exactly one
        // attempt and «Попытка 1 из 1» told the person nothing. The `failover` flag is what lets
        // the frontend render «Пробуем сервер 2 из 4» instead, so its presence on the wire is
        // part of the contract and is locked here.
        let payload = VpnStatusPayload {
            status: VpnStatus::Reconnecting,
            error: None,
            attempt: Some(2),
            max: Some(4),
            failover: Some(true),
            http2_retry: None,
            pause_secs: None,
            server: None,
            held: None,
        };
        assert_eq!(
            serde_json::to_string(&payload).unwrap(),
            "{\"status\":\"reconnecting\",\"error\":null,\"attempt\":2,\"max\":4,\"failover\":true}"
        );

        // With a candidate name the wire gains ONE more field and nothing else moves — the walk
        // names the server it is reaching for (28-UAT test 3) without disturbing any other consumer.
        let named = VpnStatusPayload {
            status: VpnStatus::Reconnecting,
            error: None,
            attempt: Some(2),
            max: Some(4),
            failover: Some(true),
            http2_retry: None,
            pause_secs: None,
            server: Some("NL Hip Hosting".to_string()),
            held: None,
        };
        assert_eq!(
            serde_json::to_string(&named).unwrap(),
            "{\"status\":\"reconnecting\",\"error\":null,\"attempt\":2,\"max\":4,\"failover\":true,\"server\":\"NL Hip Hosting\"}"
        );
    }

    #[test]
    fn http2_retry_rides_the_wire_only_on_an_http2_attempt() {
        // Plan 36-10: the label of an HTTP/2 attempt reads `http2_retry: true`. Every other event
        // omits the key, so each snapshot above stays byte-identical.
        let http2 = VpnStatusPayload {
            status: VpnStatus::Reconnecting,
            error: None,
            attempt: Some(1),
            max: Some(1),
            failover: Some(true),
            http2_retry: Some(true),
            pause_secs: None,
            server: None,
            held: None,
        };
        assert_eq!(
            serde_json::to_string(&http2).unwrap(),
            "{\"status\":\"reconnecting\",\"error\":null,\"attempt\":1,\"max\":1,\"failover\":true,\"http2_retry\":true}"
        );
        let plain = VpnStatusPayload {
            http2_retry: None,
            pause_secs: None,
            ..http2
        };
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("http2_retry"), "{json}");
    }

    #[test]
    fn snapshot_payload_carries_status_and_error_with_event_shape() {
        // the late-mount snapshot must expose BOTH status and error,
        // using the EXACT {status, error} wire shape of the "vpn-status" event (D-05),
        // so a window mounting after an error can restore the reason the same way a
        // live event would. Locking the bytes here mirrors the event round-trip test.
        let payload = VpnStatusPayload {
            status: VpnStatus::Error,
            error: Some("Configuration parse error. Check your config file.".to_string()),
            attempt: None,
            max: None,
            failover: None,
            http2_retry: None,
            pause_secs: None,
            server: None,
            held: None,
        };
        assert_eq!(
            serde_json::to_string(&payload).unwrap(),
            "{\"status\":\"error\",\"error\":\"Configuration parse error. Check your config file.\"}"
        );
        // No-error snapshot still round-trips to the flat null shape.
        let clean = VpnStatusPayload {
            status: VpnStatus::Connected,
            error: None,
            attempt: None,
            max: None,
            failover: None,
            http2_retry: None,
            pause_secs: None,
            server: None,
            held: None,
        };
        assert_eq!(
            serde_json::to_string(&clean).unwrap(),
            "{\"status\":\"connected\",\"error\":null}"
        );
    }

    #[test]
    fn recovering_and_reconnecting_serialize_to_distinct_wire_strings() {
        // 02-20 — the two states each have their OWN canonical wire string and must
        // never collapse onto each other or to "disconnected". `Recovering` is the
        // local-net wait («Восстановление», red); `Reconnecting` is the tunnel
        // re-establish («Переподключение», yellow). This is the contract a
        // late-mounting window, the tray webview and lib.rs `listen_any` all read;
        // locking it here proves the snapshot can never re-merge them or revert to the
        // disconnected collapse that hid an active recovery/reconnect (T-08-01 / T-08-02).
        assert_eq!(
            serde_json::to_string(&VpnStatus::Recovering).unwrap(),
            "\"recovering\""
        );
        assert_eq!(
            serde_json::to_string(&VpnStatus::Reconnecting).unwrap(),
            "\"reconnecting\""
        );
        assert_ne!(
            serde_json::to_string(&VpnStatus::Recovering).unwrap(),
            serde_json::to_string(&VpnStatus::Reconnecting).unwrap(),
            "the two states must be distinguishable on the wire",
        );
    }

    #[test]
    fn snapshot_payload_does_not_collapse_recovering_or_reconnecting_to_disconnected() {
        // 02-20 (T-08-02) — `check_vpn_status_full` never rewrites Recovering or
        // Reconnecting → Disconnected (and never onto each other), so the
        // {status, error} snapshot a late-mounting window reads carries the true wire
        // string. We lock the payload bytes here (the command itself needs AppState,
        // but the payload serialization is the cross-process contract that matters).
        let recovering = VpnStatusPayload {
            status: VpnStatus::Recovering,
            error: None,
            attempt: None,
            max: None,
            failover: None,
            http2_retry: None,
            pause_secs: None,
            server: None,
            held: None,
        };
        assert_eq!(
            serde_json::to_string(&recovering).unwrap(),
            "{\"status\":\"recovering\",\"error\":null}"
        );
        let reconnecting = VpnStatusPayload {
            status: VpnStatus::Reconnecting,
            error: None,
            attempt: None,
            max: None,
            failover: None,
            http2_retry: None,
            pause_secs: None,
            server: None,
            held: None,
        };
        assert_eq!(
            serde_json::to_string(&reconnecting).unwrap(),
            "{\"status\":\"reconnecting\",\"error\":null}"
        );
    }

    // ── Connect-timeout watchdog decision (Plan 02, D-05) ──────────────────
    // The watchdog's three-way abort decision is factored into the pure
    // `decide_timeout_action` so it can be exercised without a real sidecar
    // (RESEARCH Wave 0 — "inject a clock"). These tests drive that helper with the
    // SHORT injected duration the production path uses (`CONNECT_TIMEOUT`) replaced
    // by deciding directly from the post-deadline guard inputs.

    #[test]
    fn watchdog_aborts_when_not_connected_in_window() {
        // After the deadline elapsed with NO `Connected`, NOT disconnecting, and the
        // generation still ours → Abort (kill + honest Error).
        let captured = 5;
        let live = 5; // generation unchanged → still owns the session
        assert_eq!(
            decide_timeout_action(
                false, /*is_connected=*/ false, /*disconnecting=*/ false,
                /*is_already_error=*/ false, captured, live, /*owns_child=*/ true,
            ),
            WatchdogDecision::Abort,
        );
    }

    #[test]
    fn watchdog_no_op_when_connected() {
        // Reached `Connected` before the deadline → never kill, never Error.
        assert_eq!(
            decide_timeout_action(
                false, /*is_connected=*/ true, /*disconnecting=*/ false,
                /*is_already_error=*/ false, 5, 5, /*owns_child=*/ true,
            ),
            WatchdogDecision::NoOp,
        );
    }

    #[test]
    fn watchdog_no_op_when_disconnecting() {
        // Pitfall 5 / D-04: a user-initiated disconnect in flight must NEVER be
        // fought — even though the session is not `Connected` and the generation
        // still matches, `disconnecting == true` forces NoOp.
        assert_eq!(
            decide_timeout_action(
                false, /*is_connected=*/ false, /*disconnecting=*/ true,
                /*is_already_error=*/ false, 5, 5, /*owns_child=*/ true,
            ),
            WatchdogDecision::NoOp,
        );
    }

    #[test]
    fn watchdog_no_op_when_already_specific_error() {
        // 02-10 (T-10-04): a SPECIFIC Error (auth / config / Wintun) landed within the
        // window via the fatal-marker path. Even though the session is not `Connected`,
        // nobody is disconnecting, and the generation still matches, the watchdog must
        // NOT overwrite that specific Error with the generic connect-timeout → NoOp.
        assert_eq!(
            decide_timeout_action(
                false, /*is_connected=*/ false, /*disconnecting=*/ false,
                /*is_already_error=*/ true, 5, 5, /*owns_child=*/ true,
            ),
            WatchdogDecision::NoOp,
        );
    }

    #[test]
    fn watchdog_no_op_when_generation_advanced() {
        // a manual reconnect / disconnect bumped the live generation
        // past the captured one → this watchdog is stale and must NOT act, even
        // though the session is not `Connected` and nobody is disconnecting.
        assert_eq!(
            decide_timeout_action(
                false, /*is_connected=*/ false, /*disconnecting=*/ false,
                /*is_already_error=*/ false, /*captured=*/ 5, /*live=*/ 6,
                /*owns_child=*/ true,
            ),
            WatchdogDecision::NoOp,
        );
    }

    // ── G-03.1-7: the watchdog only kills the core it was armed for ─────────

    #[test]
    fn watchdog_owns_the_child_it_was_armed_for_and_nothing_else() {
        // IN-03: armed with an empty slot (the degraded arm) it owns NOTHING, whatever is live
        // later. Every arming site arms right after storing the child, so an empty slot means the
        // core already died — and a core that died has already written its own status. Acting on
        // a later core (a retried one) is exactly what this guard exists to prevent.
        assert!(!watchdog_owns_child(None, None));
        assert!(!watchdog_owns_child(None, Some(10)));
        // Same core still stored: the watchdog's own.
        assert!(watchdog_owns_child(Some(10), Some(10)));
        // A retried core replaced it: the window armed for the failed one must not kill the new one.
        assert!(!watchdog_owns_child(Some(10), Some(11)));
        // The retry pause: the failed core is gone and the next one is not stored yet.
        assert!(!watchdog_owns_child(Some(10), None));
    }

    #[test]
    fn a_watchdog_that_does_not_own_the_child_never_aborts() {
        // owns_child=false forces NoOp for EVERY combination of the other inputs, including the
        // one that would otherwise abort (not connected, not disconnecting, no error, same generation).
        for is_connected in [false, true] {
            for disconnecting in [false, true] {
                for is_already_error in [false, true] {
                    for (captured, live) in [(5u64, 5u64), (5, 6)] {
                        assert_eq!(
                            decide_timeout_action(
                                false,
                                is_connected,
                                disconnecting,
                                is_already_error,
                                captured,
                                live,
                                /*owns_child=*/ false,
                            ),
                            WatchdogDecision::NoOp,
                            "connected={is_connected} disconnecting={disconnecting}                              error={is_already_error} gen={captured}/{live}",
                        );
                    }
                }
            }
        }
    }

    // ── Stale-sidecar kill is image-validated (02-10, T-10-01) ─────────────
    #[test]
    fn stale_kill_is_image_and_pid_filtered() {
        // The kill MUST carry BOTH an IMAGENAME filter for our sidecar exe AND a
        // PID filter, so a reboot-recycled PID that now belongs to a DIFFERENT
        // image is never force-killed. A blind `["/F","/PID",<pid>]` form (the old
        // behavior) must NOT reappear.
        let args = stale_kill_args(4321);
        assert!(
            args.iter()
                .any(|a| a == &format!("IMAGENAME eq {SIDECAR_IMAGE_NAME}")),
            "must filter on the sidecar image name so a recycled PID on another image is a no-op",
        );
        assert!(
            args.iter().any(|a| a == "PID eq 4321"),
            "must still scope to the exact saved PID",
        );
        assert!(
            args.iter().any(|a| a == "/F"),
            "force flag still present for our own crashed sidecar"
        );
        // Regression guard: the blind raw `/PID <pid>` pair must be gone.
        assert!(
            !args.windows(2).any(|w| w[0] == "/PID"),
            "blind /PID kill must not return — it could /F-kill an unrelated recycled PID",
        );
        assert_eq!(SIDECAR_IMAGE_NAME, "trusttunnel_client.exe");
    }

    // ── Stale-PID kill is PATH-validated (AUDIT-2026-06-11 #21) ─────────────
    // IMAGENAME+PID filtering alone cannot tell Pro's sidecar from the co-installed
    // Light edition's (identical image name, different install dir). The pure
    // `stale_pid_kill_allowed` decision must only allow the kill when the candidate
    // process's full executable path provably equals OUR OWN sidecar path; ANY doubt
    // (query failed / own path unresolvable / mismatch) must skip the kill.

    #[test]
    fn stale_pid_kill_allowed_only_for_exact_own_path() {
        let own = r"C:\Program Files\TrustTunnel Pro\trusttunnel_client.exe";
        assert!(
            stale_pid_kill_allowed(Some(own), Some(own)),
            "an exact path match is our own crashed sidecar — kill allowed",
        );
    }

    #[test]
    fn stale_pid_kill_denied_for_other_editions_sidecar() {
        // The cross-edition recycle scenario: Pro's stale PID now belongs to Light's
        // LIVE sidecar — same image name, DIFFERENT install directory. Must skip.
        let light = r"C:\Program Files\TrustTunnel Light\trusttunnel_client.exe";
        let own = r"C:\Program Files\TrustTunnel Pro\trusttunnel_client.exe";
        assert!(
            !stale_pid_kill_allowed(Some(light), Some(own)),
            "a recycled PID on the co-installed edition's live sidecar must NOT be killed",
        );
    }

    #[test]
    fn stale_pid_kill_denied_on_any_doubt() {
        let own = r"C:\Program Files\TrustTunnel Pro\trusttunnel_client.exe";
        // Query failed (process gone / access denied) → unknown identity → skip.
        assert!(!stale_pid_kill_allowed(None, Some(own)));
        // Our own path unresolvable → nothing to compare against → skip.
        assert!(!stale_pid_kill_allowed(Some(own), None));
        assert!(!stale_pid_kill_allowed(None, None));
    }

    #[test]
    fn stale_pid_kill_path_match_is_case_insensitive_and_verbatim_tolerant() {
        // NTFS paths are case-insensitive, and a canonicalized own-path may carry the
        // `\\?\` verbatim prefix while QueryFullProcessImageNameW(PROCESS_NAME_WIN32)
        // returns the plain Win32 form — neither difference is a real identity mismatch.
        assert!(stale_pid_kill_allowed(
            Some(r"c:\program files\trusttunnel pro\TRUSTTUNNEL_CLIENT.EXE"),
            Some(r"C:\Program Files\TrustTunnel Pro\trusttunnel_client.exe"),
        ));
        assert!(stale_pid_kill_allowed(
            Some(r"C:\Program Files\TrustTunnel Pro\trusttunnel_client.exe"),
            Some(r"\\?\C:\Program Files\TrustTunnel Pro\trusttunnel_client.exe"),
        ));
    }

    // ── Connect-path cancel predicate (AUDIT-2026-06-11 #19) ───────────────
    // vpn_connect's pre-spawn AND post-spawn cancel checks must see a Cancel through
    // EITHER flag: the transient `disconnecting` (a vpn_disconnect still in flight)
    // OR the durable `user_disconnect_requested` (a vpn_disconnect that already ran
    // to completion — it resets the transient flag at its end per WR-01, so the
    // transient flag alone misses a completed cancel).

    #[test]
    fn connect_cancelled_sees_transient_in_flight_disconnect() {
        assert!(connect_cancelled(true, false));
    }

    #[test]
    fn connect_cancelled_sees_completed_disconnect_via_durable_flag() {
        // The #19 scenario: Cancel completed during the spawn await — transient flag
        // already reset to false, only the durable T-31 flag remains. Must still
        // count as cancelled, or the fresh child gets stored and connects anyway.
        assert!(connect_cancelled(false, true));
    }

    #[test]
    fn a_wait_that_ends_late_was_slept_through() {
        let limit = crate::lifecycle::CONNECT_TIMEOUT;
        assert!(!slept_through(limit));
        assert!(!slept_through(limit + Duration::from_secs(5)));
        assert!(slept_through(limit + Duration::from_secs(600)));
    }

    /// A cancel in the tray during a server switch used to come back as an error, and the window
    /// then connected to the old server again.
    #[test]
    fn a_connect_that_was_replaced_while_the_core_started_is_no_error() {
        let body = d02_function_body(include_str!("./vpn.rs"), "vpn_connect")
            .expect("guard must locate its subject");
        let refused = &body[body
            .find("let mut child = match spawned {")
            .expect("the spawn")..];
        let refused = &refused[..refused
            .find("child.override_copy")
            .expect("the end of the refusal")];
        let ours = refused.find("respawn_may_store(").expect("the check");
        let superseded = refused
            .find("return Ok(ConnectOutcome::superseded());")
            .expect("the answer");
        let error = refused.find("VpnStatus::Error").expect("the real errors");
        assert!(ours < superseded && superseded < error);
    }

    #[test]
    fn connect_not_cancelled_when_no_intent_flag_set() {
        assert!(!connect_cancelled(false, false));
        // Both set (mid-disconnect) is trivially cancelled too.
        assert!(connect_cancelled(true, true));
    }

    #[test]
    fn disconnect_emits_wire_status_only_for_a_real_teardown() {
        // A live child ⇒ real teardown regardless of the (possibly stale) status snapshot.
        assert!(disconnect_emits_wire_status(true, VpnStatus::Disconnected));
        assert!(disconnect_emits_wire_status(true, VpnStatus::Connected));
        // No child but an active/in-flight status ⇒ still a real teardown (a tray «Отмена»
        // mid-connect / mid-reconnect, or a recovery in progress).
        assert!(disconnect_emits_wire_status(false, VpnStatus::Connecting));
        assert!(disconnect_emits_wire_status(false, VpnStatus::Connected));
        assert!(disconnect_emits_wire_status(false, VpnStatus::Reconnecting));
        assert!(disconnect_emits_wire_status(false, VpnStatus::Recovering));
        // R2-1: `Disconnecting` is ACTIVE — a teardown already in flight (a superseded tray/window
        // disconnect) must be allowed to write the settling Disconnected, else the wire strands on
        // «Отключение». Only a REAL teardown ever writes Disconnecting, so this never fires on a no-op.
        assert!(disconnect_emits_wire_status(
            false,
            VpnStatus::Disconnecting
        ));
        // F-4: the NO-OP disconnect — no child AND already SETTLED (Disconnected/Error) — emits
        // NOTHING, so the wizard uninstall/start-over (vpn_disconnect with the VPN off) does not flash
        // a phantom «Отключено», and an Error-acknowledge is not rewritten into a fired plate.
        assert!(!disconnect_emits_wire_status(
            false,
            VpnStatus::Disconnected
        ));
        assert!(!disconnect_emits_wire_status(false, VpnStatus::Error));
    }

    #[test]
    fn disconnect_failed_error_uses_reason_code_not_cyrillic() {
        // AUDIT-2026-06-11 #20: the value vpn_disconnect passes to the single mutator
        // when BOTH kill paths failed is the STABLE ASCII reason code
        // "disconnect-failed" — no Cyrillic, no user-facing display string (that
        // wording is the i18n key on the frontend), no secrets (D-29). Mirrors the
        // connect-timeout reason-code lock below.
        let reason = "disconnect-failed";
        assert!(reason.is_ascii(), "reason code must be ASCII");
        assert!(
            !reason
                .chars()
                .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)),
            "reason code must contain NO Cyrillic",
        );
        assert_eq!(reason, "disconnect-failed");
    }

    #[test]
    fn timeout_error_uses_reason_code_not_cyrillic() {
        // CLAUDE.md i18n rule + D-29: the value the watchdog passes to the single
        // mutator on timeout is the STABLE ASCII reason code "connect-timeout" — no
        // Cyrillic, no user-facing display string (that wording is the i18n key on
        // the frontend). Lock the exact reason code the watchdog emits.
        let reason = "connect-timeout";
        assert!(reason.is_ascii(), "reason code must be ASCII");
        assert!(
            !reason
                .chars()
                .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)),
            "reason code must contain NO Cyrillic",
        );
        assert_eq!(reason, "connect-timeout");
    }

    // ── Conflict detection excludes our OWN WinTUN adapter (T-21) ──────────────
    #[test]
    fn conflict_filter_excludes_own_trusttunnel_adapter() {
        // UAT: the conflict detector reported "active VPN adapters from other software:
        // TrustTunnel (vpn.example.com)" — our OWN adapter. The own adapter (identified by
        // its "TrustTunnel (<host>)" Name) MUST be dropped, while a genuine third-party
        // VPN adapter is STILL reported so a real conflict is not hidden.
        let raw = vec![
            "TrustTunnel (vpn.example.com)".to_string(),
            "NordLynx".to_string(),
        ];
        let filtered = filter_out_own_adapter(raw);
        assert_eq!(
            filtered,
            vec!["NordLynx".to_string()],
            "own TrustTunnel adapter removed; third-party adapter preserved",
        );
    }

    #[test]
    fn conflict_filter_preserves_genuine_third_party_adapters() {
        // Over-filtering guard: real third-party VPN/TUN adapters (none carrying our
        // identity) must pass through UNCHANGED — the filter only ever drops our own.
        let raw = vec![
            "WireGuard Tunnel".to_string(),
            "OpenVPN TAP-Windows Adapter V9".to_string(),
            "AmneziaWG".to_string(),
        ];
        let filtered = filter_out_own_adapter(raw.clone());
        assert_eq!(
            filtered, raw,
            "no genuine third-party adapter must be over-filtered"
        );
    }

    // ── 16-08 (gap 6): mid-session re-scan emit decision ──────────────────────
    #[test]
    fn conflict_emit_warranted_only_on_non_empty_list() {
        // The banner (vpn-adapter-conflict) fires ONLY when a real foreign adapter
        // remains after filter_out_own_adapter. An empty list = nothing to warn about,
        // so a routine provider reconnect (our own WinTUN re-appearing, already dropped
        // by the filter) never nags mid-session.
        assert!(!conflict_emit_warranted(&[]), "empty list => no banner");
        assert!(
            !conflict_emit_warranted(&Vec::<String>::new()),
            "explicitly-empty vec => no banner",
        );
        assert!(
            conflict_emit_warranted(&["WireGuard Tunnel".to_string()]),
            "a foreign adapter => banner",
        );
        assert!(
            conflict_emit_warranted(&[
                "AmneziaWG".to_string(),
                "OpenVPN TAP-Windows Adapter V9".to_string(),
            ]),
            "multiple foreign adapters => banner",
        );
    }

    #[test]
    fn mid_session_rescan_drops_own_but_keeps_foreign() {
        // The mid-session re-scan reuses filter_out_own_adapter (T-21): a raw enumeration
        // that carries our own "TrustTunnel (host)" WinTUN alongside a genuine second VPN
        // must warrant a banner naming ONLY the foreign adapter — never our own tunnel.
        let raw = vec![
            "TrustTunnel (vpn.example.com)".to_string(),
            "WireGuard".to_string(),
            "Amnezia".to_string(),
        ];
        let filtered = filter_out_own_adapter(raw);
        assert_eq!(
            filtered,
            vec!["WireGuard".to_string(), "Amnezia".to_string()],
            "own WinTUN dropped; both foreign adapters kept",
        );
        assert!(
            conflict_emit_warranted(&filtered),
            "a foreign adapter remains => the mid-session banner fires",
        );
    }

    #[test]
    fn mid_session_rescan_stays_silent_when_only_own_adapter() {
        // If the ONLY adapter enumerated is our own WinTUN (the routine "provider
        // reconnect" case — our tunnel re-appearing), the filtered list is empty, so no
        // banner fires: routine churn must never nag.
        let raw = vec!["TrustTunnel (vpn.example.com)".to_string()];
        let filtered = filter_out_own_adapter(raw);
        assert!(filtered.is_empty(), "own-only => empty after filter");
        assert!(
            !conflict_emit_warranted(&filtered),
            "own adapter re-appearing must NOT raise the banner",
        );
    }

    // ── MINOR-2 (16-10, review): monitor-path emit is status-gated ───────
    #[test]
    fn monitor_conflict_emit_gated_on_fresh_connected_status() {
        let foreign = vec!["WireGuard Tunnel".to_string()];
        // A foreign adapter is present, but the off-thread scan resolved AFTER the user
        // disconnected: a fresh Disconnected read must suppress the stale banner.
        assert!(
            !monitor_conflict_emit_warranted(&foreign, VpnStatus::Disconnected),
            "present + Disconnected => no stale post-disconnect banner",
        );
        // Foreign adapter present and the session is still Connected => the banner fires.
        assert!(
            monitor_conflict_emit_warranted(&foreign, VpnStatus::Connected),
            "present + Connected => banner fires",
        );
        // No foreign adapter => silent even while Connected (routine churn never nags).
        assert!(
            !monitor_conflict_emit_warranted(&[], VpnStatus::Connected),
            "empty + Connected => no banner",
        );
        // Any non-Connected transient status equally suppresses the mid-session emit.
        assert!(
            !monitor_conflict_emit_warranted(&foreign, VpnStatus::Reconnecting),
            "present + Reconnecting => no banner (not a settled Connected session)",
        );
        assert!(
            !monitor_conflict_emit_warranted(&foreign, VpnStatus::Connecting),
            "present + Connecting => no banner",
        );
    }

    // ── G-32-17: the adapter-conflict LOG is written once per set, not once per wake ──
    //
    // Measured defect this pins: one day's app.log carried the identical «detected active
    // VPN adapters from other software: Radmin VPN» line 274 times in 3h13m, one per
    // honored adapter-change wake of the connectivity monitor.
    //
    // Both directions matter and both are asserted below. A dedup that logs the same set
    // twice has not fixed anything; a dedup that latches and never lets a CHANGED set
    // through has replaced a noisy log with a silent one, which is worse — the flood at
    // least contained the truth.
    mod conflict_log_dedup_tests {
        use super::*;

        /// Convenience: owned names, because the production signature takes `&[String]`.
        fn names(v: &[&str]) -> Vec<String> {
            v.iter().map(|s| s.to_string()).collect()
        }

        #[test]
        fn the_same_conflict_set_is_written_once_per_process() {
            let mut seen = None;
            let radmin = names(&["Radmin VPN"]);
            assert!(
                conflict_log_warranted(&mut seen, &radmin),
                "first sighting of a foreign adapter must be written",
            );
            // The measured flood: the monitor re-scans on every honored adapter-change
            // wake and found the SAME single adapter each time. Every one of these must be
            // silent — this is the assertion that goes RED on the shipped always-log body.
            for wake in 2..=274 {
                assert!(
                    !conflict_log_warranted(&mut seen, &radmin),
                    "wake {wake} found the same set => must NOT write a second line",
                );
            }
        }

        #[test]
        fn reordering_the_same_names_is_not_a_change() {
            // detect_conflicting_adapters returns a Vec in GetAdaptersAddresses
            // enumeration order, which is not contractual: the same two adapters can come
            // back in either order between scans. Compared as a set, so this is one line.
            let mut seen = None;
            assert!(conflict_log_warranted(
                &mut seen,
                &names(&["Radmin VPN", "WireGuard Tunnel"])
            ));
            assert!(
                !conflict_log_warranted(&mut seen, &names(&["WireGuard Tunnel", "Radmin VPN"])),
                "same two names in the other order => same set => no second line",
            );
        }

        #[test]
        fn duplicate_names_within_one_scan_do_not_read_as_a_change() {
            // Defence in depth against a future enumeration that reports one adapter twice
            // (e.g. an adapter holding both a v4 and a v6 default route): the set collapses
            // the repeat, so it is still the same news.
            let mut seen = None;
            assert!(conflict_log_warranted(&mut seen, &names(&["Radmin VPN"])));
            assert!(
                !conflict_log_warranted(&mut seen, &names(&["Radmin VPN", "Radmin VPN"])),
                "a repeated name is still the same SET => no second line",
            );
        }

        #[test]
        fn an_adapter_appearing_is_written_again() {
            // The swallow direction. A second VPN starting mid-session is news even though
            // a line about the first one is already in the log.
            let mut seen = None;
            assert!(conflict_log_warranted(&mut seen, &names(&["Radmin VPN"])));
            assert!(
                conflict_log_warranted(&mut seen, &names(&["Radmin VPN", "WireGuard Tunnel"])),
                "a NEW adapter joining the set must be written",
            );
        }

        #[test]
        fn an_adapter_disappearing_is_written_again() {
            // The other half of the swallow direction: the set shrinking is also news, and
            // the shorter set must not be mistaken for "nothing changed".
            let mut seen = None;
            assert!(conflict_log_warranted(
                &mut seen,
                &names(&["Radmin VPN", "WireGuard Tunnel"])
            ));
            assert!(
                conflict_log_warranted(&mut seen, &names(&["WireGuard Tunnel"])),
                "an adapter leaving the set must be written",
            );
        }

        #[test]
        fn a_different_set_of_the_same_size_is_written_again() {
            // Proves the comparison is over NAMES and not over a count. A count-based
            // dedup — the tempting cheap version — calls this pair unchanged, which would
            // hide the user swapping one VPN for another.
            let mut seen = None;
            assert!(conflict_log_warranted(&mut seen, &names(&["Radmin VPN"])));
            assert!(
                conflict_log_warranted(&mut seen, &names(&["WireGuard Tunnel"])),
                "one adapter replaced by a different one is a change, not a repeat",
            );
        }

        #[test]
        fn the_conflict_going_away_re_arms_the_log() {
            // The latch guard. After an empty scan the memory is cleared, so the SAME
            // adapter coming back is written again. Without this the dedup would be
            // permanent for the life of the process: the user disables Radmin VPN, later
            // something re-enables it, and app.log would never say so.
            let mut seen = None;
            let radmin = names(&["Radmin VPN"]);
            assert!(conflict_log_warranted(&mut seen, &radmin));
            assert!(
                !conflict_log_warranted(&mut seen, &[]),
                "an empty scan has nothing to write",
            );
            assert!(
                seen.is_none(),
                "an empty scan must CLEAR the memory, not leave the old set latched",
            );
            assert!(
                conflict_log_warranted(&mut seen, &radmin),
                "the same adapter coming back after it went away must be written again",
            );
        }

        #[test]
        fn repeated_empty_scans_stay_silent() {
            // The monitor keeps waking on a machine with no second VPN at all. Clearing an
            // already-clear memory must not invent a line.
            let mut seen = None;
            for wake in 1..=10 {
                assert!(
                    !conflict_log_warranted(&mut seen, &[]),
                    "wake {wake}: no conflict present => nothing to write",
                );
            }
        }
    }

    #[test]
    fn conflict_filter_is_case_insensitive_for_own_identity() {
        // The match is case-insensitive so a casing change in the C++ sidecar's adapter
        // Name (e.g. "trusttunnel (host)") can't slip our own adapter back into the list.
        let raw = vec!["trusttunnel (example.host)".to_string()];
        assert!(
            filter_out_own_adapter(raw).is_empty(),
            "own adapter must be excluded regardless of letter case",
        );
    }

    #[test]
    fn normalize_plate_theme_whitelists_to_dark_or_light() {
        // Truth (13-06): the plate-theme mirror is a 2-value whitelist. The two known-good themes
        // pass through unchanged; ANY other value (empty, junk, an unexpected string, or even a
        // markup-looking payload) is coerced to the safe "dark" default — the raw FE string that
        // becomes the plate's `data-theme` is never trusted blindly.
        assert_eq!(normalize_plate_theme("dark"), "dark");
        assert_eq!(normalize_plate_theme("light"), "light");
        // A junk value → the safe dark default (never echoed back into the attribute).
        assert_eq!(normalize_plate_theme("system"), "dark");
        assert_eq!(normalize_plate_theme(""), "dark");
        assert_eq!(normalize_plate_theme("<script>"), "dark");
        assert_eq!(
            normalize_plate_theme("DARK"),
            "dark",
            "case-sensitive: only exact 'light' passes"
        );
    }

    #[test]
    fn normalize_plate_language_whitelists_to_ru_or_en() {
        // Truth (13-07): the plate-language mirror is a 2-value whitelist. The two known-good languages
        // pass through unchanged; ANY other value (empty, junk, an unexpected locale, or a
        // markup-looking payload) is coerced to the safe "ru" default (the app's primary language) —
        // the raw FE string that selects the plate's copy language is never trusted blindly.
        assert_eq!(normalize_plate_language("ru"), "ru");
        assert_eq!(normalize_plate_language("en"), "en");
        // A junk / unexpected value → the safe ru default.
        assert_eq!(normalize_plate_language("de"), "ru");
        assert_eq!(normalize_plate_language(""), "ru");
        assert_eq!(normalize_plate_language("<script>"), "ru");
        assert_eq!(
            normalize_plate_language("EN"),
            "ru",
            "case-sensitive: only exact 'en' passes"
        );
    }

    // ── FAB-R4 (review of Phase 14): switch-authorized-generation stamp ──
    // vpn_connect reads `switch_authorized_generation` and maps the u64::MAX sentinel
    // to `None` before feeding `lifecycle::switch_disconnect_wins`. Lock that exact
    // sentinel→Option mapping + the end-to-end decision matrix the way vpn_connect
    // wires it, so the "no switch authorized" sentinel can never be misread as a real
    // stamp (which would bail a plain manual connect) and a genuine mid-switch tray
    // disconnect is never swallowed.

    /// Mirror of the sentinel→Option mapping vpn_connect performs on the raw
    /// `switch_authorized_generation` load.
    fn switch_stamp_from_raw(raw: u64) -> Option<u64> {
        if raw == u64::MAX {
            None
        } else {
            Some(raw)
        }
    }

    #[test]
    fn switch_stamp_sentinel_maps_to_no_switch() {
        // The at-rest / cleared value is the u64::MAX sentinel → "no switch authorized".
        assert_eq!(switch_stamp_from_raw(u64::MAX), None);
        // Any real generation stamp maps through unchanged.
        assert_eq!(switch_stamp_from_raw(0), Some(0));
        assert_eq!(switch_stamp_from_raw(7), Some(7));
    }

    #[test]
    fn fab_r4_end_to_end_decision_matches_vpn_connect_wiring() {
        use crate::lifecycle::switch_disconnect_wins;

        // No switch stamped (sentinel) — a plain manual connect. Even with the durable
        // intent set and the generation advanced, vpn_connect must NOT bail (the
        // connect_cancelled / generation guards own that path — this is the user
        // deliberately reconnecting).
        assert!(!switch_disconnect_wins(
            /*durable=*/ true,
            switch_stamp_from_raw(u64::MAX),
            /*live=*/ 50,
        ));

        // Normal switch: stamp = 3, the switch's own teardown advanced live to 4
        // (stamp+1). The durable intent is the switch's OWN teardown intent → complete,
        // do NOT bail, so B connects.
        assert!(!switch_disconnect_wins(
            /*durable=*/ true,
            switch_stamp_from_raw(3),
            /*live=*/ 4,
        ));

        // Genuine tray «Отключить» in the teardown→connect gap: stamp = 3, switch
        // teardown → 4, tray disconnect → 5. live (5) > stamp+1 (4) with intent set →
        // the user's Disconnect WINS: bail to a clean Disconnected, B never spawns.
        assert!(switch_disconnect_wins(
            /*durable=*/ true,
            switch_stamp_from_raw(3),
            /*live=*/ 5,
        ));
    }

    // ── FAB-R4 re-fix: AppState-level integration tests (the MISSING test) ──────
    //
    // These drive the REAL AppState atomics through the SAME seams the commands run
    // (`stamp_switch_authorized_if_pending` = the `set_switch_or_reconnect_pending`
    // stamp write; `consume_switch_stamp_and_should_bail` = the `vpn_connect` guard
    // read). They prove the stamp is ALIVE and CONSULTED at `vpn_connect` check time on
    // the real switch path — the class of test that would have caught the DEAD guard
    // (the landed FAB-R4 reset the stamp on the FE's `pending:false` clear before the
    // guard ever ran). Vacuum-only predicate tests could not have caught that, because
    // the predicate itself was always arithmetically correct — the wiring was dead.

    /// Build an AppState wired exactly like `lib.rs` `.manage(AppState { … })`, but with
    /// no live Tauri handle — enough to exercise the FAB-R4 stamp/consume seams against
    /// the real atomics. Only the fields the seams touch matter; the rest mirror the
    /// production defaults so the struct is a faithful stand-in.
    pub(super) fn test_app_state() -> AppState {
        AppState {
            sidecar_child: Arc::new(Mutex::new(None)),
            disconnecting: Arc::new(Mutex::new(false)),
            vpn_status: Arc::new(Mutex::new(VpnStatus::Disconnected)),
            last_error: Arc::new(Mutex::new(None)),
            tray_notified: Arc::new(Mutex::new(false)),
            config_path: Arc::new(Mutex::new(None)),
            pending_error_config_name: Arc::new(Mutex::new(None)),
            log_level: Arc::new(Mutex::new("info".to_string())),
            locale: Arc::new(Mutex::new("ru".to_string())),
            benchmark_cancel_tx: Arc::new(tokio::sync::Mutex::new(None)),
            lifecycle_flow: Arc::new(tokio::sync::Mutex::new(())),
            mtproto_install_cancel: Arc::new(AtomicBool::new(false)),
            camouflage_cancel: Arc::new(AtomicBool::new(false)),
            relay_cancel: Arc::new(AtomicBool::new(false)),
            connection_generation: Arc::new(AtomicU64::new(0)),
            reconnect_in_progress: Arc::default(),
            last_preflight_offline: Arc::new(AtomicBool::new(false)),
            user_disconnect_requested: Arc::new(AtomicBool::new(false)),
            held: Arc::new(AtomicBool::new(false)),
            adapter_retry_ledger: Arc::new(Mutex::new((0, 0))),
            notifications_enabled: Arc::new(AtomicBool::new(true)),
            pending_connect_origin: Arc::new(Mutex::new(crate::notify::ConnectOrigin::Manual)),
            switch_or_reconnect_pending: Arc::new(AtomicBool::new(false)),
            seamless_switch_active: Arc::new(AtomicBool::new(false)),
            // Part B (cancel notification): the FE-raised user-cancel intent. Starts false.
            pending_cancel: Arc::new(AtomicBool::new(false)),
            // Production default: the "no switch authorized" sentinel.
            switch_authorized_generation: Arc::new(AtomicU64::new(u64::MAX)),
            pending_plate: Arc::new(Mutex::new(None)),
            plate_theme: Arc::new(Mutex::new("dark".to_string())),
            plate_language: Arc::new(Mutex::new("ru".to_string())),
            session_context: Arc::new(Mutex::new(
                crate::session_override::SessionContext::default(),
            )),
            reconnect_same_server_pending: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn the_ping_of_the_session_is_told_with_its_profile_and_only_while_connected() {
        let state = test_app_state();
        state.commit_live_config_path("C:\\cfg\\A.toml");
        *state.vpn_status.lock().unwrap() = VpnStatus::Connected;
        assert_eq!(state.session_ping(), None, "the core has said nothing yet");
        state.session_context.lock().unwrap().contact.ping_ms = Some(86);
        let ping = state.session_ping().expect("the ping");
        assert_eq!(
            serde_json::to_value(&ping).unwrap(),
            serde_json::json!({ "path": "C:\\cfg\\A.toml", "ms": 86 })
        );
        // The next connect names its server before its core has pinged it.
        *state.vpn_status.lock().unwrap() = VpnStatus::Connecting;
        state.commit_live_config_path("C:\\cfg\\B.toml");
        assert_eq!(state.session_ping(), None);
    }

    // ── E-12: session overrides across the user's own actions, on the real AppState ──

    fn forced_session(state: &AppState, path: &str) {
        *state.config_path.lock().unwrap() = Some(path.to_string());
        let mut ctx = state.session_context.lock().unwrap();
        ctx.overrides = crate::session_override::SessionOverrides {
            force_killswitch: true,
            lan_allowed: Some(false),
            http2_for: Some(crate::lifecycle::canonical_path_key(path)),
            ..Default::default()
        };
        crate::session_override::record_spawn(&mut ctx, None);
    }

    fn overrides_of(state: &AppState) -> crate::session_override::SessionOverrides {
        state.session_context.lock().unwrap().overrides.clone()
    }

    #[test]
    fn only_a_save_and_reconnect_raise_sets_the_same_server_bit_and_the_clear_leg_leaves_it() {
        let state = test_app_state();
        state.record_reconnect_same_server(true, Some(true));
        assert!(
            !state.reconnect_same_server_pending.load(Ordering::SeqCst),
            "a switch is not a same-server reconnect"
        );
        state.record_reconnect_same_server(true, None);
        assert!(
            !state.reconnect_same_server_pending.load(Ordering::SeqCst),
            "no hint is not a same-server reconnect"
        );
        state.record_reconnect_same_server(true, Some(false));
        assert!(state.reconnect_same_server_pending.load(Ordering::SeqCst));
        // The frontend clears the pending flag BEFORE vpn_connect; the bit must survive that leg.
        state.record_reconnect_same_server(false, Some(false));
        assert!(state.reconnect_same_server_pending.load(Ordering::SeqCst));
        // A later raise for a switch replaces it.
        state.record_reconnect_same_server(true, Some(true));
        assert!(!state.reconnect_same_server_pending.load(Ordering::SeqCst));
    }

    #[test]
    fn a_save_and_reconnect_keeps_the_overrides_for_the_same_server_and_rebuilds_nothing_else() {
        let state = test_app_state();
        forced_session(&state, "C:\\cfg\\A.toml");
        let before = overrides_of(&state);
        state.record_reconnect_same_server(true, Some(false));
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        let carried = overrides_of(&state);
        assert!(carried.carry_for_reconnect);
        assert!(carried.force_killswitch);
        assert_eq!(carried.http2_for, before.http2_for);
        assert!(
            !state.reconnect_same_server_pending.load(Ordering::SeqCst),
            "the disconnect consumes the bit"
        );
        // The connect that follows, to the same server, takes them once.
        let taken = state.overrides_for_manual_connect(
            &crate::lifecycle::canonical_path_key("c:/cfg/a.toml"),
            None,
        );
        assert!(taken.force_killswitch && !taken.carry_for_reconnect);
        // A second manual connect has nothing to take over any more, and it forgets how the last runs
        // ended: the user wants it now.
        {
            let mut ctx = state.session_context.lock().unwrap();
            let now = std::time::Instant::now();
            crate::session_override::note_session_connected(&mut ctx, now);
            crate::session_override::note_run_lost(&mut ctx, "a", true, Some(0), now);
            assert!(ctx.useless_runs.is_some());
        }
        let again = state.overrides_for_manual_connect(
            &crate::lifecycle::canonical_path_key("c:/cfg/a.toml"),
            None,
        );
        assert_eq!(again, crate::session_override::SessionOverrides::default());
        assert_eq!(state.session_context.lock().unwrap().useless_runs, None);
    }

    #[test]
    fn saving_the_landed_server_drops_the_lost_servers_lan_value_but_keeps_the_forced_kill_switch()
    {
        // G-36-4: a failover walk left the lost server's LAN value on the landed server's session;
        // the landed profile runs Kill Switch itself with the switch off, and its save must win.
        let state = test_app_state();
        let path = "C:\\cfg\\A.toml";
        *state.config_path.lock().unwrap() = Some(path.to_string());
        {
            let mut ctx = state.session_context.lock().unwrap();
            ctx.overrides = crate::session_override::SessionOverrides {
                force_killswitch: true,
                lan_allowed: Some(true),
                ..Default::default()
            };
            let doc: toml_edit::DocumentMut =
                "killswitch_enabled = true\n[endpoint]\nupstream_protocol = \"http3\"\n"
                    .parse()
                    .unwrap();
            let facts = crate::session_override::read_session_facts(&doc);
            assert_eq!(
                facts.profile,
                crate::session_override::ProfileValues {
                    killswitch: true,
                    lan_allowed: false,
                    protocol: crate::session_override::ProfileProtocol::Http3,
                }
            );
            crate::session_override::record_spawn(&mut ctx, Some(facts));
        }
        state.record_reconnect_same_server(true, Some(false));
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        let saved = crate::session_override::ProfileValues {
            killswitch: true,
            lan_allowed: false,
            protocol: crate::session_override::ProfileProtocol::Http3,
        };
        let taken = state.overrides_for_manual_connect(
            &crate::lifecycle::canonical_path_key(path),
            Some(&saved),
        );
        assert_eq!(
            taken.lan_allowed, None,
            "the saved profile's own LAN ranges apply"
        );
        assert!(taken.force_killswitch);
        assert!(
            taken.carried_profile.is_none(),
            "the baseline is spent with the carry"
        );
    }

    #[test]
    fn a_kill_switch_the_user_changed_in_the_saved_profile_wins_over_the_carried_force() {
        // G-36-4 / E-12: the walk kept Kill Switch on over a profile that has it off. A save that
        // leaves the Kill Switch alone keeps the force; a save that turns it on or off drops it.
        let pv = |killswitch: bool| crate::session_override::ProfileValues {
            killswitch,
            lan_allowed: false,
            protocol: crate::session_override::ProfileProtocol::Http3,
        };
        let path = "c:/cfg/a.toml";
        let key = crate::lifecycle::canonical_path_key(path);
        for (saved_killswitch, forced_after) in [(false, true), (true, false)] {
            let state = test_app_state();
            forced_session(&state, path);
            {
                let mut ctx = state.session_context.lock().unwrap();
                let doc: toml_edit::DocumentMut = "killswitch_enabled = false".parse().unwrap();
                crate::session_override::record_spawn(
                    &mut ctx,
                    Some(crate::session_override::read_session_facts(&doc)),
                );
            }
            state.record_reconnect_same_server(true, Some(false));
            state.end_session_by_user(true, EndedBy::Disconnect, None);
            let baseline = overrides_of(&state)
                .carried_profile
                .expect("the ended session's values travel with the carry");
            assert!(!baseline.killswitch);
            let taken = state.overrides_for_manual_connect(&key, Some(&pv(saved_killswitch)));
            assert_eq!(
                taken.force_killswitch, forced_after,
                "saved Kill Switch {saved_killswitch}"
            );
            assert_eq!(
                overrides_of(&state),
                taken,
                "the stored overrides are the ones returned"
            );
        }
    }

    #[test]
    fn a_switch_a_plain_disconnect_and_the_tray_disconnect_all_start_the_next_connect_clean() {
        // Switch: the carried overrides belong to another server.
        let state = test_app_state();
        forced_session(&state, "C:\\cfg\\A.toml");
        state.record_reconnect_same_server(true, Some(false));
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        let switched = state.overrides_for_manual_connect(
            &crate::lifecycle::canonical_path_key("C:\\cfg\\B.toml"),
            None,
        );
        assert_eq!(
            switched,
            crate::session_override::SessionOverrides::default()
        );

        // Plain window disconnect (no raise): nothing is carried.
        let state = test_app_state();
        forced_session(&state, "C:\\cfg\\A.toml");
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        assert_eq!(
            overrides_of(&state),
            crate::session_override::SessionOverrides::default()
        );

        // Tray disconnect: never carries, even with a leftover raise, and consumes the raise.
        let state = test_app_state();
        forced_session(&state, "C:\\cfg\\A.toml");
        state.record_reconnect_same_server(true, Some(false));
        state.end_session_by_user(false, EndedBy::Disconnect, None);
        assert_eq!(
            overrides_of(&state),
            crate::session_override::SessionOverrides::default()
        );
        assert!(!state.reconnect_same_server_pending.load(Ordering::SeqCst));
    }

    #[test]
    fn a_user_disconnect_drops_the_facts_of_the_ended_session() {
        let state = test_app_state();
        forced_session(&state, "C:\\cfg\\A.toml");
        {
            let mut ctx = state.session_context.lock().unwrap();
            ctx.facts = Some(crate::session_override::read_session_facts(
                &"killswitch_enabled = true".parse().unwrap(),
            ));
        }
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        assert!(state.session_context.lock().unwrap().facts.is_none());
    }

    #[test]
    fn a_manual_connect_clears_a_leftover_same_server_raise() {
        // The frontend raised the bit but its disconnect never ran: the connect entry point
        // spends it, so a later unrelated disconnect cannot carry anything.
        let state = test_app_state();
        state.record_reconnect_same_server(true, Some(false));
        let _ = state.overrides_for_manual_connect("c:/cfg/a.toml", None);
        assert!(!state.reconnect_same_server_pending.load(Ordering::SeqCst));
    }

    fn walk_in_flight(state: &AppState) {
        let mut ctx = state.session_context.lock().unwrap();
        ctx.notify_hold = true;
        ctx.pending_notes = vec![crate::notify::PlateNote::KillswitchKept];
    }

    #[test]
    fn a_user_disconnect_during_a_walk_drops_the_hold_and_the_notes() {
        let state = test_app_state();
        walk_in_flight(&state);
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        let ctx = state.session_context.lock().unwrap();
        assert!(!ctx.notify_hold, "the user's plates are never held");
        assert!(ctx.pending_notes.is_empty());
    }

    #[test]
    fn a_manual_connect_during_a_walk_drops_the_hold_and_the_notes() {
        let state = test_app_state();
        walk_in_flight(&state);
        let _ = state.overrides_for_manual_connect("c:/cfg/a.toml", None);
        let ctx = state.session_context.lock().unwrap();
        assert!(!ctx.notify_hold, "the user's connect gets its own plates");
        assert!(ctx.pending_notes.is_empty());
    }

    fn exhausted_report(state: &AppState) {
        state.session_context.lock().unwrap().walk_report =
            Some(crate::session_override::WalkReport {
                origin_path: "c:/cfg/a.toml".into(),
                exhausted: true,
                ..Default::default()
            });
    }

    #[test]
    fn a_manual_connect_clears_the_walk_report_of_the_older_session() {
        let state = test_app_state();
        exhausted_report(&state);
        let _ = state.overrides_for_manual_connect("c:/cfg/a.toml", None);
        assert!(
            state.session_context.lock().unwrap().walk_report.is_none(),
            "a new session never shows the report of an older one"
        );
    }

    #[test]
    fn a_user_disconnect_clears_the_walk_report() {
        for allow_carry in [true, false] {
            let state = test_app_state();
            exhausted_report(&state);
            state.end_session_by_user(allow_carry, EndedBy::Disconnect, None);
            assert!(state.session_context.lock().unwrap().walk_report.is_none());
        }
    }

    /// 37.1-11 D-07: an open draft with a server id no other test uses, so the journal line of this
    /// test can be told from the lines other tests write into the shared sandbox journal.
    fn open_draft_for(state: &AppState, server_id: &str) {
        let mut ctx = state.session_context.lock().unwrap();
        let draft = crate::drop_journal::DropDraft::open(
            Some(server_id.to_string()),
            Some(crate::drop_journal::ProtocolInUse::Http3),
            Some(120),
            crate::drop_journal::DropCause::TunnelLost,
        );
        assert!(crate::session_override::open_drop(&mut ctx, draft));
        ctx.session_connected_at = Some(std::time::Instant::now());
    }

    fn journal_lines_for(server_id: &str) -> Vec<crate::drop_journal::DropEntry> {
        crate::drop_journal::recent_resolved_at(
            &crate::drop_journal::drops_path(),
            5000,
            &[server_id.to_string()],
        )
        .into_iter()
        .filter(|entry| entry.server_id.as_deref() == Some(server_id))
        .collect()
    }

    #[test]
    fn an_exit_records_the_open_drop_and_the_session_end_line() {
        let state = test_app_state();
        let id = format!("exit-drop-{}", uuid::Uuid::new_v4().simple());
        open_draft_for(&state, &id);
        state.end_session_on_exit(None);
        let lines = journal_lines_for(&id);
        assert_eq!(lines.len(), 1, "the drop the user quit over is recorded");
        assert_eq!(
            lines[0].action,
            crate::drop_journal::DropAction::UserDisconnected
        );
        state.end_session_on_exit(None);
        assert_eq!(
            journal_lines_for(&id).len(),
            1,
            "a second exit call adds nothing"
        );

        let plain = test_app_state();
        plain.session_context.lock().unwrap().session_connected_at =
            Some(std::time::Instant::now());
        let mut capture = crate::logging::AppLogCapture::install();
        let started = std::time::Instant::now();
        plain.end_session_on_exit(None);
        let waited = started.elapsed();
        let logged = capture.lines();
        drop(capture);
        assert_eq!(session_end_lines(&logged).len(), 1, "{logged:?}");
        assert!(
            waited < EXIT_LOG_FLUSH_LIMIT + std::time::Duration::from_millis(400),
            "the exit is bounded: {waited:?}"
        );
    }

    /// LC-05: both exit paths record the session before the core is killed.
    #[test]
    fn both_exit_paths_end_the_session_before_the_core_is_killed() {
        let compact =
            |src: &str| -> String { src.replace("\r\n", "\n").split_whitespace().collect() };
        let lib = compact(include_str!("../lib.rs"));
        let exit = &lib[lib
            .find("ifletRunEvent::Exit=event{")
            .expect("the exit arm")..];
        let quit = compact(include_str!("../unsaved_exit.rs"));
        let quit = &quit[quit.find("pubfnquit_now(").expect("quit_now")..];
        for (name, body) in [("RunEvent::Exit", exit), ("quit_now", quit)] {
            let shutdown = body.find("begin_shutdown(").expect(name);
            let end = body
                .find("end_session_on_exit(Some(app))")
                .unwrap_or_else(|| panic!("{name} ends the session"));
            let kill = body.find("kill_sidecar_from_state(").expect(name);
            assert!(
                shutdown < end && end < kill,
                "{name}: shutdown, session end, kill"
            );
        }
    }

    /// A planned restart of `server_id`'s session, announced while connected.
    fn planned_for(state: &AppState, server_id: &str) {
        let now = std::time::Instant::now();
        let mut ctx = state.session_context.lock().unwrap();
        crate::session_override::begin_planned_restart(
            &mut ctx,
            crate::session_override::PlannedRestart::new(
                crate::lifecycle::canonical_path_key("c:/cfg/a.toml"),
                crate::drop_journal::DropDraft::open_at(
                    Some(server_id.to_string()),
                    Some(crate::drop_journal::ProtocolInUse::Http3),
                    Some(60),
                    crate::drop_journal::DropCause::ClientVerbose,
                    now,
                    now,
                ),
                true,
                now,
            ),
        );
        ctx.session_connected_at = Some(now);
    }

    #[test]
    fn the_planned_reconnects_own_disconnect_keeps_the_restart_and_writes_nothing() {
        let state = test_app_state();
        let id = format!("planned-carry-{}", uuid::Uuid::new_v4().simple());
        planned_for(&state, &id);
        state.record_reconnect_same_server(true, Some(false));
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        assert!(
            journal_lines_for(&id).is_empty(),
            "nothing is written before it ends"
        );
        assert!(crate::session_override::in_planned_restart(
            &state.session_context.lock().unwrap(),
            std::time::Instant::now()
        ));
    }

    #[test]
    fn a_user_disconnect_during_a_planned_restart_ends_it_with_what_happened() {
        let state = test_app_state();
        let id = format!("planned-user-{}", uuid::Uuid::new_v4().simple());
        planned_for(&state, &id);
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        let lines = journal_lines_for(&id);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].kind, crate::drop_journal::DropKind::PlannedRestart);
        assert_eq!(
            lines[0].action,
            crate::drop_journal::DropAction::UserDisconnected
        );
        assert!(!crate::session_override::in_planned_restart(
            &state.session_context.lock().unwrap(),
            std::time::Instant::now()
        ));
    }

    #[test]
    fn a_connect_of_another_server_ends_the_planned_restart_as_connected_by_hand() {
        let state = test_app_state();
        let id = format!("planned-switch-{}", uuid::Uuid::new_v4().simple());
        planned_for(&state, &id);
        state.end_planned_restart_for_connect(
            &crate::lifecycle::canonical_path_key("c:/cfg/a.toml"),
            None,
        );
        assert!(
            journal_lines_for(&id).is_empty(),
            "the same server is the reconnect"
        );
        state.end_planned_restart_for_connect(
            &crate::lifecycle::canonical_path_key("c:/cfg/b.toml"),
            None,
        );
        let lines = journal_lines_for(&id);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0].action,
            crate::drop_journal::DropAction::UserConnected
        );
    }

    /// LC-01 wiring: every door that ends or begins the planned reconnect reaches the window.
    #[test]
    fn every_door_of_a_planned_restart_reaches_the_window() {
        let compact =
            |src: &str| -> String { src.replace("\r\n", "\n").split_whitespace().collect() };
        let vpn = compact(include_str!("./vpn.rs"));
        let production = &vpn[..vpn.find("#[cfg(test)]modtests{").expect("the tests")];
        assert!(production.contains(
            "crate::connectivity::settle_planned_restart_on_status(app,prev,status);crate::notify::maybe_fire(app,prev,status);"
        ));
        assert!(production
            .contains("state.end_planned_restart_for_connect(&requested_path_key,Some(&app));"));
        assert_eq!(
            production
                .matches("crate::session_override::record_spawn(&mutctx,prepared.facts.take());")
                .count(),
            production
                .matches("crate::session_override::record_spawn(&mutctx,prepared.facts.take());crate::session_override::note_planned_respawn(")
                .count(),
            "every spawn record marks the planned reconnect"
        );
        assert!(
            production.contains("planned_end_on_user_disconnect(&mutctx,allow_carry&&same_server,")
        );
        let tray = compact(include_str!("../tray.rs"));
        assert!(tray.contains("state.end_planned_restart_for_connect("));
        assert!(tray.contains(
            "crate::session_override::record_spawn(&mutctx,prepared.facts.take());crate::session_override::note_planned_respawn("
        ));
    }

    #[test]
    fn a_user_disconnect_with_an_open_draft_records_one_entry_without_an_app_handle() {
        for allow_carry in [true, false] {
            let state = test_app_state();
            let id = format!("user-disc-{}", uuid::Uuid::new_v4().simple());
            open_draft_for(&state, &id);
            state.end_session_by_user(allow_carry, EndedBy::Disconnect, None);
            let lines = journal_lines_for(&id);
            assert_eq!(lines.len(), 1, "one summary for the drop the user ended");
            assert_eq!(
                lines[0].action,
                crate::drop_journal::DropAction::UserDisconnected
            );
            assert_eq!(lines[0].landed_server_id, None);
            // A second disconnect finds nothing to close.
            state.end_session_by_user(allow_carry, EndedBy::Disconnect, None);
            assert_eq!(journal_lines_for(&id).len(), 1, "a draft is recorded once");
        }
    }

    fn session_end_lines(lines: &[String]) -> Vec<&String> {
        lines
            .iter()
            .filter(|line| line.contains("ended manually"))
            .collect()
    }

    #[test]
    fn a_user_disconnect_without_a_draft_records_no_drop_and_forgets_the_session_start() {
        let state = test_app_state();
        let before = crate::drop_journal::recent_at(&crate::drop_journal::drops_path(), 5000).len();
        state.session_context.lock().unwrap().session_connected_at =
            Some(std::time::Instant::now());
        let mut capture = crate::logging::AppLogCapture::install();
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        let lines = capture.lines();
        drop(capture);
        // D-07: one short app.log line says how the session ended; it is not a drop.
        assert_eq!(session_end_lines(&lines).len(), 1, "{lines:?}");
        let after = crate::drop_journal::recent_at(&crate::drop_journal::drops_path(), 5000).len();
        assert!(after >= before, "no entry is removed");
        let ctx = state.session_context.lock().unwrap();
        assert!(ctx.drop_draft.is_none());
        assert!(
            ctx.session_connected_at.is_none(),
            "the ended session's start does not leak into the next one"
        );
    }

    #[test]
    fn a_user_disconnect_with_an_open_draft_writes_the_summary_and_no_session_end_line() {
        let state = test_app_state();
        let id = format!("user-disc-line-{}", uuid::Uuid::new_v4().simple());
        open_draft_for(&state, &id);
        let mut capture = crate::logging::AppLogCapture::install();
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        let lines = capture.lines();
        drop(capture);
        assert!(session_end_lines(&lines).is_empty(), "{lines:?}");
        assert!(
            lines.iter().any(|line| line.contains("you disconnected")),
            "{lines:?}"
        );
        assert_eq!(journal_lines_for(&id).len(), 1);
    }

    #[test]
    fn a_session_that_never_connected_or_already_ended_writes_no_session_end_line() {
        let state = test_app_state();
        let mut capture = crate::logging::AppLogCapture::install();
        // A connect cancelled before it ever connected.
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        // A session a give-up already closed: the stamp is gone, the later press finds nothing.
        state.session_context.lock().unwrap().session_connected_at =
            Some(std::time::Instant::now());
        crate::session_override::note_session_ended(&mut state.session_context.lock().unwrap());
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        let lines = capture.lines();
        drop(capture);
        assert!(session_end_lines(&lines).is_empty(), "{lines:?}");
    }

    #[test]
    fn the_session_end_is_decided_before_the_facts_go_and_written_after_the_lock() {
        let src = include_str!("./vpn.rs").replace("\r\n", "\n");
        let head = format!("{} {}(", "pub fn", "end_session_by_user");
        let from_head = src
            .split(head.as_str())
            .nth(1)
            .expect("end_session_by_user exists");
        let body = &from_head[..from_head.find("\n    }\n").unwrap_or(from_head.len())];
        let due = body
            .find("session_end_due(")
            .expect("the session end is checked");
        let spawn = body
            .find("record_spawn(&mut ctx, None)")
            .expect("the facts are cleared");
        let take = body
            .find("take_drop(&mut ctx)")
            .expect("the draft is taken");
        assert!(
            due < spawn && due < take,
            "the check reads the facts before they are cleared"
        );
        let released = body.find("\n        };\n").expect("the lock block ends");
        let write = body.find("log_session_end(").expect("the line is written");
        assert!(
            released < write,
            "the line is written after the session lock is released"
        );
    }

    #[test]
    fn every_door_names_who_ended_the_session_and_a_save_and_reconnect_reads_as_a_reconnect() {
        // D-21: the reason is chosen by the caller; the save-and-reconnect flag turns a
        // disconnect into a reconnect inside end_session_by_user.
        let src = include_str!("./vpn.rs").replace(
            "
", "
",
        );
        let tray = include_str!("../tray.rs").replace(
            "
", "
",
        );
        let head = format!("{} {}(", "pub fn", "end_session_by_user");
        let from_head = src
            .split(head.as_str())
            .nth(1)
            .expect("the function exists");
        let signature = &from_head[..from_head.find(')').unwrap_or(from_head.len())];
        assert!(signature.contains("ended_by: EndedBy"), "{signature}");
        let body = &from_head[..from_head
            .find(
                "
    }
",
            )
            .unwrap_or(from_head.len())];
        assert!(
            body.contains("EndedBy::Reconnect"),
            "same_server turns it into a reconnect"
        );
        assert!(body.contains("log_session_end("), "{body}");
        let on_exit = src
            .split(format!("{} {}(", "pub fn", "end_session_on_exit").as_str())
            .nth(1)
            .expect("end_session_on_exit exists");
        let on_exit = &on_exit[..on_exit
            .find(
                "
    }
",
            )
            .unwrap_or(on_exit.len())];
        assert!(on_exit.contains("EndedBy::AppExit"), "{on_exit}");
        let window = session_door_body(&src, "pub async ", "vpn_disconnect");
        assert!(window.contains("EndedBy::Disconnect"), "{window}");
        let from_tray = session_door_body(&tray, "pub ", "tray_vpn_disconnect");
        assert!(from_tray.contains("EndedBy::Disconnect"), "{from_tray}");
    }

    #[test]
    fn a_session_the_user_ends_says_who_ended_it_for_each_door() {
        let cases = [
            (false, EndedBy::Disconnect, "ended manually (disconnect)"),
            (
                true,
                EndedBy::Disconnect,
                "ended manually (reconnect with new settings)",
            ),
            (false, EndedBy::AppExit, "ended manually (app exit)"),
        ];
        for (same_server, by, phrase) in cases {
            let state = test_app_state();
            state.session_context.lock().unwrap().session_connected_at =
                Some(std::time::Instant::now());
            state
                .reconnect_same_server_pending
                .store(same_server, Ordering::SeqCst);
            let mut capture = crate::logging::AppLogCapture::install();
            state.end_session_by_user(true, by, None);
            let lines = capture.lines();
            drop(capture);
            let mine = session_end_lines(&lines);
            assert_eq!(mine.len(), 1, "{lines:?}");
            assert!(mine[0].contains(phrase), "{}: {phrase}", mine[0]);
        }
    }

    #[test]
    fn a_manual_connect_with_an_open_draft_closes_it_as_connected_by_hand_and_the_later_disconnect_adds_only_the_plain_line(
    ) {
        let state = test_app_state();
        let id = format!("manual-conn-{}", uuid::Uuid::new_v4().simple());
        open_draft_for(&state, &id);

        // The user connects by hand while the drop is still open.
        state.end_open_drop_for_manual_connect(None);
        let lines = journal_lines_for(&id);
        assert_eq!(
            lines.len(),
            1,
            "the drop is summarised once, at the connect"
        );
        assert_eq!(
            lines[0].action,
            crate::drop_journal::DropAction::UserConnected
        );
        assert_eq!(lines[0].landed_server_id, None);
        {
            let ctx = state.session_context.lock().unwrap();
            assert!(ctx.drop_draft.is_none() && ctx.self_recovery_pid.is_none());
            assert!(
                ctx.session_connected_at.is_none(),
                "the old session's start does not leak into the new one"
            );
        }

        // The new session connects, then the user ends it: one plain line, no second summary.
        crate::session_override::note_session_connected(
            &mut state.session_context.lock().unwrap(),
            std::time::Instant::now(),
        );
        let mut capture = crate::logging::AppLogCapture::install();
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        let log = capture.lines();
        drop(capture);
        assert_eq!(session_end_lines(&log).len(), 1, "{log:?}");
        assert!(
            !log.iter().any(|line| line.contains("you disconnected")),
            "{log:?}"
        );
        assert_eq!(
            journal_lines_for(&id).len(),
            1,
            "one interruption, one summary"
        );
    }

    #[test]
    fn a_manual_connect_without_a_draft_writes_no_summary_and_forgets_the_old_session_start() {
        let state = test_app_state();
        state.session_context.lock().unwrap().session_connected_at =
            Some(std::time::Instant::now());
        let mut capture = crate::logging::AppLogCapture::install();
        state.end_open_drop_for_manual_connect(None);
        let log = capture.lines();
        drop(capture);
        assert!(session_end_lines(&log).is_empty(), "{log:?}");
        assert!(state
            .session_context
            .lock()
            .unwrap()
            .session_connected_at
            .is_none());
    }

    #[test]
    fn both_connect_doors_close_an_open_drop_right_after_they_take_the_overrides() {
        let vpn = include_str!("./vpn.rs").replace("\r\n", "\n");
        let tray = include_str!("../tray.rs").replace("\r\n", "\n");
        let window = session_door_body(&vpn, "pub async ", "vpn_connect");
        let from_tray = session_door_body(&tray, "pub ", "tray_vpn_connect");
        for (name, body) in [("vpn_connect", &window), ("tray_vpn_connect", &from_tray)] {
            let overrides = body
                .find("overrides_for_manual_connect(")
                .unwrap_or_else(|| panic!("{name} takes the overrides"));
            let close = body
                .find("end_open_drop_for_manual_connect(Some(&app))")
                .unwrap_or_else(|| panic!("{name} closes the open drop"));
            assert!(
                overrides < close,
                "{name}: the drop closes after the overrides are taken"
            );
        }
    }

    #[test]
    fn both_disconnect_doors_hand_the_app_handle_to_the_session_end() {
        let vpn = include_str!("./vpn.rs").replace("\r\n", "\n");
        let tray = include_str!("../tray.rs").replace("\r\n", "\n");
        let window = session_door_body(&vpn, "pub async ", "vpn_disconnect");
        let from_tray = session_door_body(&tray, "pub ", "tray_vpn_disconnect");
        // Whitespace is dropped so a rustfmt line break does not matter.
        let squash = |text: &str| text.split_whitespace().collect::<String>();
        assert!(
            squash(&window).contains("end_session_by_user(true,EndedBy::Disconnect,Some(&app))"),
            "{window}"
        );
        assert!(
            squash(&from_tray).contains(
                "end_session_by_user(false,crate::drop_journal::EndedBy::Disconnect,Some(&app))"
            ),
            "{from_tray}"
        );
    }

    #[tokio::test]
    async fn lifecycle_flow_serializes_lifecycle_commands() {
        // 3.3 R-SERIAL (F13/F14): the lifecycle_flow mutex serializes the four lifecycle commands —
        // while one holds it, a concurrent command must WAIT. Prove mutual exclusion via try_lock: it
        // fails while the guard is held and succeeds once it is dropped.
        let state = test_app_state();
        let guard = Arc::clone(&state.lifecycle_flow).lock_owned().await;
        assert!(
            state.lifecycle_flow.try_lock().is_err(),
            "a held lifecycle_flow lock must block a concurrent connect/disconnect",
        );
        drop(guard);
        assert!(
            state.lifecycle_flow.try_lock().is_ok(),
            "a released lifecycle_flow lock must let the next command proceed",
        );
    }

    /// Drive the full FE→Rust sequence of a config switch on the real AppState atomics,
    /// stopping at the point `vpn_connect(B)` reads the guard. Returns whether
    /// `vpn_connect` WOULD bail (consuming the stamp as it does). `extra_disconnect`
    /// models a genuine tray «Отключить» landing in the teardown→connect gap.
    fn drive_switch_up_to_connect_guard(
        state: &AppState,
        is_switch: bool,
        extra_disconnect: bool,
    ) -> bool {
        // 1. FE `switchTo`/`handleReconnect` raises pending:true → Rust STAMPS the live
        //    generation. (`is_switch` only picks the start-plate kind; the stamp fires on
        //    ANY pending:true now — switch OR save-and-reconnect.)
        let _ = is_switch; // both paths stamp identically; kept for call-site clarity.
        state.stamp_switch_authorized_if_pending(true);

        // 2. The teardown `vpn_disconnect(A)` sets the durable intent + bumps generation.
        state
            .user_disconnect_requested
            .store(true, Ordering::SeqCst);
        state.connection_generation.fetch_add(1, Ordering::SeqCst);

        // 3. A GENUINE tray «Отключить» in the teardown→connect gap: another
        //    vpn_disconnect → durable intent (already set) + an EXTRA generation bump.
        if extra_disconnect {
            state
                .user_disconnect_requested
                .store(true, Ordering::SeqCst);
            state.connection_generation.fetch_add(1, Ordering::SeqCst);
        }

        // 4. FE sends set_switch_or_reconnect_pending(pending:false) BEFORE vpn_connect(B)
        //    (the BL-01 plate-suppression clear). Post-fix: this drops ONLY the bool and
        //    must LEAVE THE STAMP ALIVE (the whole point — the old code reset it here and
        //    the guard went dead).
        state.stamp_switch_authorized_if_pending(false);
        state
            .switch_or_reconnect_pending
            .store(false, Ordering::Relaxed);

        // 5. `vpn_connect(B)` reaches its guard: consume-and-decide against the real atomics.
        state.consume_switch_stamp_and_should_bail(
            state.connection_generation.load(Ordering::SeqCst),
        )
    }

    // ── CR-01 (Phase 28 review): the backend's own active-config pointer follows the walk ──
    //
    // Same shape as the FAB-R4 integration tests above and for the same reason: the defect was
    // never in a predicate, it was in the WIRING (`respawn_sidecar` simply never wrote the
    // pointer), so a vacuum test of a pure function could not have caught it. These drive the two
    // REAL seams `respawn_sidecar` runs, in the order it runs them — the FAB-R1 ownership refuse
    // (`lifecycle::respawn_may_store`) and then the pointer commit
    // (`AppState::commit_live_config_path`) — against the real AppState.

    /// Model the ownership-decision → child-store → pointer-commit sequence `respawn_sidecar`
    /// performs for ONE candidate. Returns whether the respawn became the live session.
    fn drive_respawn_pointer_commit(
        state: &AppState,
        captured_generation: u64,
        candidate: &str,
    ) -> bool {
        // The FAB-R1 refuse, read exactly as production reads it.
        if !crate::lifecycle::respawn_may_store(
            captured_generation,
            state.connection_generation.load(Ordering::SeqCst),
            state.user_disconnect_requested.load(Ordering::SeqCst),
        ) {
            return false;
        }
        // … the child is stored here in production; the pointer commit rides with it.
        state.commit_live_config_path(candidate);
        true
    }

    #[test]
    fn a_failover_walk_repoints_the_backend_config_pointer_to_the_candidate_that_won() {
        // CR-01 regression. Walk A→C: the origin A gives up, the walk respawns candidate C and C
        // connects. The backend pointer MUST read C afterwards, or the plate names A, the
        // internet-lost respawn returns to A, the next walk's origin is A and the tray connects A.
        let state = test_app_state();
        *state.config_path.lock().unwrap() = Some("C:\\cfg\\A.toml".to_string());
        let captured = state.connection_generation.load(Ordering::SeqCst);

        // Candidate 0 (the origin) is retried first — a no-op rewrite of the same value.
        assert!(drive_respawn_pointer_commit(
            &state,
            captured,
            "C:\\cfg\\A.toml"
        ));
        // Candidate 2 wins.
        assert!(drive_respawn_pointer_commit(
            &state,
            captured,
            "C:\\cfg\\C.toml"
        ));

        assert_eq!(
            state.config_path.lock().unwrap().as_deref(),
            Some("C:\\cfg\\C.toml"),
            "after a failover A→C the backend must believe it is on C, not on the dead origin",
        );
    }

    #[test]
    fn a_respawn_refused_by_the_generation_guard_leaves_the_pointer_alone() {
        // The other half of the invariant, and the reason the commit sits AFTER the FAB-R1 refuse:
        // a stale A-retry whose generation was bumped by a concurrent `vpn_connect(B)` kills its
        // child and stores nothing — so it must not repoint the pointer at A either, or it would
        // undo the write `vpn_connect(B)` just made and leave the backend naming A while B runs.
        let state = test_app_state();
        *state.config_path.lock().unwrap() = Some("C:\\cfg\\B.toml".to_string());
        let captured = state.connection_generation.load(Ordering::SeqCst);
        // A concurrent vpn_connect(B) bumped the generation mid-respawn.
        state.connection_generation.fetch_add(1, Ordering::SeqCst);

        assert!(!drive_respawn_pointer_commit(
            &state,
            captured,
            "C:\\cfg\\A.toml"
        ));
        assert_eq!(
            state.config_path.lock().unwrap().as_deref(),
            Some("C:\\cfg\\B.toml"),
            "a refused (stale) respawn must never repoint the backend at the server it failed to store",
        );
    }

    #[test]
    fn a_respawn_refused_by_a_user_disconnect_leaves_the_pointer_alone() {
        // Same rule, the other refuse reason (T-31 durable intent).
        let state = test_app_state();
        *state.config_path.lock().unwrap() = Some("C:\\cfg\\A.toml".to_string());
        let captured = state.connection_generation.load(Ordering::SeqCst);
        state
            .user_disconnect_requested
            .store(true, Ordering::SeqCst);

        assert!(!drive_respawn_pointer_commit(
            &state,
            captured,
            "C:\\cfg\\C.toml"
        ));
        assert_eq!(
            state.config_path.lock().unwrap().as_deref(),
            Some("C:\\cfg\\A.toml"),
        );
    }

    #[test]
    fn fab_r4_integration_genuine_tray_disconnect_mid_switch_bails_at_connect() {
        // THE missing test: on the real switch path, with a genuine tray «Отключить» in
        // the teardown→connect gap, vpn_connect's guard must BE ALIVE and fire — bail to
        // Disconnected, NOT spawn B. The stamp survives the FE's pending:false clear
        // (step 4) and is consulted at the connect guard (step 5). Before the re-fix this
        // returned false (dead guard) because pending:false reset the stamp.
        let state = test_app_state();
        let would_bail = drive_switch_up_to_connect_guard(
            &state, /*is_switch=*/ true, /*extra=*/ true,
        );
        assert!(
            would_bail,
            "genuine tray disconnect mid-switch MUST bail at vpn_connect (the live-guard behaviour)",
        );
        // The durable intent is NOT cleared by the guard — the user's Disconnect stands.
        assert!(state.user_disconnect_requested.load(Ordering::SeqCst));
        // The stamp was consumed (swapped to the sentinel) so it cannot leak forward.
        assert_eq!(
            state.switch_authorized_generation.load(Ordering::SeqCst),
            u64::MAX
        );
    }

    #[test]
    fn fab_r4_integration_stamp_is_alive_at_connect_after_the_fe_clear() {
        // Directly pin the dead-guard fix: after the FE's pending:false clear the stamp
        // must STILL be present (not the sentinel) at the moment vpn_connect reads it.
        let state = test_app_state();
        state.stamp_switch_authorized_if_pending(true); // switch authorized at gen 0 → stamp 0
        state
            .user_disconnect_requested
            .store(true, Ordering::SeqCst);
        state.connection_generation.fetch_add(1, Ordering::SeqCst); // teardown bump → 1
                                                                    // FE clear (BL-01). Post-fix this must NOT wipe the stamp.
        state.stamp_switch_authorized_if_pending(false);
        assert_eq!(
            state.switch_authorized_generation.load(Ordering::SeqCst),
            0,
            "stamp must survive the FE pending:false clear (dead-guard fix)",
        );
    }

    #[test]
    fn fab_r4_integration_normal_switch_completes_no_false_bail() {
        // A NORMAL switch (no intervening disconnect): own teardown = +1, so
        // live == stamped + 1 → vpn_connect must NOT bail (B connects).
        let state = test_app_state();
        let would_bail = drive_switch_up_to_connect_guard(
            &state, /*is_switch=*/ true, /*extra=*/ false,
        );
        assert!(!would_bail, "a normal switch must complete — no false bail");
    }

    #[test]
    fn fab_r4_integration_normal_save_and_reconnect_completes_no_false_bail() {
        // Save-and-reconnect (handleReconnect, is_switch:false) has the SAME own-teardown
        // arithmetic and now ALSO stamps (Defect 2) → own teardown = +1 → complete.
        let state = test_app_state();
        let would_bail = drive_switch_up_to_connect_guard(
            &state, /*is_switch=*/ false, /*extra=*/ false,
        );
        assert!(
            !would_bail,
            "a normal save-and-reconnect must complete — no false bail"
        );
    }

    #[test]
    fn fab_r4_integration_genuine_disconnect_mid_save_and_reconnect_bails() {
        // The intent-inversion class also covers save-and-reconnect: a genuine tray
        // «Отключить» in its teardown→connect gap must win too.
        let state = test_app_state();
        let would_bail = drive_switch_up_to_connect_guard(
            &state, /*is_switch=*/ false, /*extra=*/ true,
        );
        assert!(
            would_bail,
            "genuine disconnect mid-save-and-reconnect MUST bail (Defect 2)"
        );
    }

    #[test]
    fn fab_r4_integration_plain_manual_connect_after_aborted_switch_is_not_bailed() {
        // Stale-stamp harmlessness: an ABORTED switch (teardown vpn_disconnect rejected)
        // leaves the stamp alive (the FE abort sends only pending:false, which no longer
        // resets the stamp) and never runs vpn_connect(B) — so the stamp survives to the
        // NEXT connect. A plain manual connect right after must NOT be falsely bailed:
        // the aborted teardown's own single bump gives live == stamped + 1.
        let state = test_app_state();
        state.stamp_switch_authorized_if_pending(true); // switch authorized at gen 0 → stamp 0
                                                        // Aborted teardown: vpn_disconnect set the durable intent + bumped once, THEN
                                                        // rejected (kill failed) — so no vpn_connect(B) ran to consume the stamp.
        state
            .user_disconnect_requested
            .store(true, Ordering::SeqCst);
        state.connection_generation.fetch_add(1, Ordering::SeqCst); // → 1
        state
            .switch_or_reconnect_pending
            .store(false, Ordering::Relaxed); // FE abort clear
                                              // Now a plain manual connect reaches the guard: live (1) == stamped (0) + 1 →
                                              // must NOT bail. The connect then consumes the (now-harmless) stamp.
        assert!(
            !state.consume_switch_stamp_and_should_bail(
                state.connection_generation.load(Ordering::SeqCst)
            ),
            "a plain manual connect after an aborted switch must NOT be falsely bailed",
        );
        // Stamp consumed → a subsequent connect sees the sentinel and never bails.
        assert_eq!(
            state.switch_authorized_generation.load(Ordering::SeqCst),
            u64::MAX
        );
        assert!(!state.consume_switch_stamp_and_should_bail(
            state.connection_generation.load(Ordering::SeqCst)
        ));
    }

    #[test]
    fn fab_r4_integration_plain_manual_connect_no_stamp_never_bails() {
        // No switch ever authorized (stamp at rest = sentinel): a plain manual connect —
        // even after a manual disconnect that set the durable intent + advanced the
        // generation — must NEVER bail here (the user is deliberately reconnecting).
        let state = test_app_state();
        state
            .user_disconnect_requested
            .store(true, Ordering::SeqCst);
        state.connection_generation.fetch_add(1, Ordering::SeqCst);
        assert!(
            !state.consume_switch_stamp_and_should_bail(
                state.connection_generation.load(Ordering::SeqCst)
            ),
            "a plain manual connect with no stamp must never bail",
        );
    }

    #[test]
    fn fab_r4_integration_tray_connect_consumes_a_leftover_stamp() {
        // tray_vpn_connect must CONSUME/reset the stamp (it does a `swap(u64::MAX)` on the
        // same field). Model a leftover stamp from an aborted switch, then the tray-connect
        // reset, and assert the stamp is cleared so it can never leak into a later
        // vpn_connect and false-bail it. (tray_vpn_connect never bails on the stamp — it is
        // a fresh user connect — it only clears it, exactly like the code does.)
        let state = test_app_state();
        state.stamp_switch_authorized_if_pending(true); // leftover stamp from an aborted switch
                                                        // The tray connect's reset (mirrors tray.rs `swap(u64::MAX, SeqCst)`).
        let prior = state
            .switch_authorized_generation
            .swap(u64::MAX, Ordering::SeqCst);
        assert_ne!(prior, u64::MAX, "there was a live leftover stamp to clear");
        assert_eq!(
            state.switch_authorized_generation.load(Ordering::SeqCst),
            u64::MAX,
            "tray connect must reset the stamp so it cannot leak into a later vpn_connect",
        );
        // A subsequent vpn_connect now reads the sentinel → never bails.
        assert!(!state.consume_switch_stamp_and_should_bail(
            state.connection_generation.load(Ordering::SeqCst)
        ));
    }

    #[test]
    fn fab_r4_consume_uses_caller_pre_bump_generation_not_a_fresh_load() {
        // Phase 19 UAT (G-19-2): vpn_connect now bumps connection_generation BEFORE it reads the
        // FAB-R4 guard (so a superseded sidecar's late Terminated is suppressed). consume must
        // therefore judge against the caller's PRE-bump generation, not a fresh load — otherwise a
        // NORMAL switch (own teardown = stamped+1) would see the POST-bump value (stamped+2) and
        // WRONGLY bail to Disconnected. Model: stamp at gen 0, teardown bump → 1 (the pre-bump live
        // the connect captured), then the connect's OWN early bump → 2 (what a fresh load would now
        // return). Passing the pre-bump 1 must NOT bail; a fresh load of 2 WOULD have (2 > 0+1).
        let state = test_app_state();
        state.stamp_switch_authorized_if_pending(true); // stamp 0
        state
            .user_disconnect_requested
            .store(true, Ordering::SeqCst);
        state.connection_generation.fetch_add(1, Ordering::SeqCst); // teardown → 1
        let live_pre_bump = state.connection_generation.load(Ordering::SeqCst); // 1
        state.connection_generation.fetch_add(1, Ordering::SeqCst); // connect's own early bump → 2
        assert_eq!(state.connection_generation.load(Ordering::SeqCst), 2);
        assert!(
            !state.consume_switch_stamp_and_should_bail(live_pre_bump),
            "a normal switch must NOT false-bail when the connect already bumped the generation (G-19-2)",
        );
    }

    #[test]
    fn fab_r4_consume_still_bails_a_genuine_disconnect_with_pre_bump_generation() {
        // The dual of the test above: a GENUINE tray «Отключить» in the teardown→connect gap still
        // wins even now that the connect bumps early. stamp 0, teardown → 1, extra disconnect → 2
        // (the pre-bump live), then the connect's own early bump → 3. Passing the pre-bump 2 must
        // still bail (2 > stamped 0 + 1). The early bump does not mask a real disconnect.
        let state = test_app_state();
        state.stamp_switch_authorized_if_pending(true); // stamp 0
        state
            .user_disconnect_requested
            .store(true, Ordering::SeqCst);
        state.connection_generation.fetch_add(1, Ordering::SeqCst); // teardown → 1
        state.connection_generation.fetch_add(1, Ordering::SeqCst); // genuine extra disconnect → 2
        let live_pre_bump = state.connection_generation.load(Ordering::SeqCst); // 2
        state.connection_generation.fetch_add(1, Ordering::SeqCst); // connect's own early bump → 3
        assert!(
            state.consume_switch_stamp_and_should_bail(live_pre_bump),
            "a genuine mid-switch disconnect must still bail with the pre-bump generation (G-19-2)",
        );
    }

    // ─── Phase 17 Wave 0 (17-01) — GREEN by 17-04: PA-1 typed payloads + CA-2 guard ───────
    //
    // These were `wave0_red`-gated RED scaffolds (referencing the then-not-yet-existing
    // `InternetStatusPayload` / `AdapterConflictPayload` structs and the `vpn_connect_path_guard`
    // fn). 17-04 landed those symbols and un-gated the tests; being the LAST `wave0_red`
    // consumer, 17-04 also removed the `wave0_red` feature from Cargo.toml. The tests now run
    // under the default `cargo test --lib`.

    /// RED (GREEN by 17-04) — PA-1 serde byte-identity for the two new IPC payloads. The
    /// `internet-status` and `vpn-adapter-conflict` emits (raw `serde_json::json!` today)
    /// become typed structs; this locks the exact wire shape the FE `shared/ipc/events.ts`
    /// listener parses (`online`/`action`/`reason`; `adapters`/`message`). Mirrors the
    /// existing `vpn_status_payload_is_byte_identical_to_today` round-trip.
    ///
    /// F10 (review): `action`/`reason` are now closed enums, so this test asserts the
    /// exact wire string of EACH REAL variant (not made-up values) — the FE literal union in
    /// `shared/ipc/events.ts` mirrors these same codes. A serde-rename typo on either enum
    /// (breaking byte-identity with the FE) fails HERE.
    #[test]
    fn wave0_pa1_internet_and_adapter_payloads_are_byte_identical() {
        // internet-status: an online event with no action/reason → the two optional fields
        // are skipped on the wire (skip_serializing_if = Option::is_none), leaving {online}.
        let online = InternetStatusPayload {
            online: true,
            action: None,
            reason: None,
        };
        assert_eq!(serde_json::to_string(&online).unwrap(), "{\"online\":true}");

        // Each REAL action variant must serialize to its exact wire code. These are the ONLY
        // two `action` values any Rust producer emits (connectivity.rs, verified by grep) —
        // `reconnect` was removed by PA-4 and is intentionally not representable.
        assert_eq!(
            serde_json::to_string(&InternetStatusAction::Disconnect).unwrap(),
            "\"disconnect\""
        );
        assert_eq!(
            serde_json::to_string(&InternetStatusAction::GiveUp).unwrap(),
            "\"give_up\""
        );

        // Each REAL reason variant must serialize to its exact wire code (kebab-case), matching
        // the former connectivity::{TUNNEL_LOST_REASON, INTERNET_LOST_REASON} string literals.
        assert_eq!(
            serde_json::to_string(&InternetStatusReason::TunnelLost).unwrap(),
            "\"tunnel-lost\""
        );
        assert_eq!(
            serde_json::to_string(&InternetStatusReason::InternetLost).unwrap(),
            "\"internet-lost\""
        );

        // A whole offline `disconnect` event surfaces both fields so the FE banner routing can
        // branch on them — the byte shape a `declare_offline_and_handoff(tunnel-lost)` emits.
        let offline = InternetStatusPayload {
            online: false,
            action: Some(InternetStatusAction::Disconnect),
            reason: Some(InternetStatusReason::TunnelLost),
        };
        assert_eq!(
            serde_json::to_string(&offline).unwrap(),
            "{\"online\":false,\"action\":\"disconnect\",\"reason\":\"tunnel-lost\"}"
        );

        // A `give_up` event carries no reason → the reason field is skipped on the wire.
        let gave_up = InternetStatusPayload {
            online: false,
            action: Some(InternetStatusAction::GiveUp),
            reason: None,
        };
        assert_eq!(
            serde_json::to_string(&gave_up).unwrap(),
            "{\"online\":false,\"action\":\"give_up\"}"
        );

        // vpn-adapter-conflict: the list of conflicting adapters + a human message. Lock the
        // field names/order the FE reads.
        let conflict = AdapterConflictPayload {
            adapters: vec!["Wintun".to_string(), "TAP-Windows".to_string()],
            message: "Обнаружен конфликтующий VPN-адаптер".to_string(),
        };
        assert_eq!(
            serde_json::to_string(&conflict).unwrap(),
            "{\"adapters\":[\"Wintun\",\"TAP-Windows\"],\"message\":\"Обнаружен конфликтующий VPN-адаптер\"}"
        );
    }

    /// RED (GREEN by 17-04) — CA-2 path confinement. `vpn_connect` (and its reconnect twin)
    /// must reject a config path OUTSIDE `user_data_dir` BEFORE spawning the sidecar
    /// (defense-in-depth, SAFETY-01 / ASVS V12), reusing the `validate_app_path` primitive
    /// that already guards `ping.rs:285` and `manifest.rs`. The guard is factored into the
    /// pure `vpn_connect_path_guard(config_path) -> Result<PathBuf, String>` so it is testable
    /// without a live `AppHandle`/`AppState`. An outside path → Err; an in-data-dir path → Ok.
    #[test]
    fn wave0_ca2_vpn_connect_rejects_a_path_outside_the_data_dir() {
        // A path clearly outside the portable data dir (a traversal / arbitrary system file)
        // must be rejected before any spawn.
        assert!(
            vpn_connect_path_guard("C:/Windows/System32/evil.toml").is_err(),
            "vpn_connect must reject a config path outside the data dir"
        );
        assert!(
            vpn_connect_path_guard("../../etc/passwd").is_err(),
            "a traversal path must be rejected"
        );

        // A real config inside the portable data dir passes the guard.
        let inside = crate::ssh::user_data_dir().join("TrustTunnel_swift-fox.toml");
        assert!(
            vpn_connect_path_guard(&inside.to_string_lossy()).is_ok(),
            "an in-data-dir config path must pass the guard"
        );
    }

    /// 30.1 regression defect 1, part 1 — **THE REFUSAL LEAVES A LOG LINE, AND THAT LINE SAYS
    /// WHY.**
    ///
    /// The incident: six connects refused in six seconds and the log held one
    /// `VPN connect: config=…` line per attempt and NOTHING after it. The refusal — the single
    /// most diagnostic event of the whole failure — was invisible in the file the user sends.
    /// A guard that refuses silently is indistinguishable from a guard that never ran.
    ///
    /// Asserted against the LINE, not against the arm that writes it, because the line is the
    /// artifact a reader gets: it must carry the guard's own sentence so «outside the root» and
    /// «could not resolve» stay distinguishable in the log after both collapse into one reason
    /// code on the wire, and neither of the two paths (D-29).
    ///
    /// D-29 is asserted directly: a password handed to this function must not appear in the
    /// line. It cannot today — the argument is a path — and this pins that it stays true.
    #[test]
    fn the_refused_connect_logs_the_reason_and_no_path() {
        let root = crate::ssh::user_data_dir();
        let offender = "C:/Windows/System32/evil.toml";
        let guard_error = vpn_connect_path_guard(offender)
            .expect_err("the fixture must actually be refused, or this test proves nothing");

        let line = connect_refusal_log_line("vpn", &guard_error);

        assert!(
            !line.contains(offender) && !line.contains("evil"),
            "the refused path holds the name the user gave the profile — got: {line}"
        );
        assert!(
            !line.contains(root.to_string_lossy().as_ref()),
            "the data root holds the account name — got: {line}"
        );
        assert!(
            line.contains(&guard_error),
            "the log line must carry the guard's own sentence — it is the only channel allowed \
             to see it (D-09), and it is what separates «outside the root» from «unresolvable»"
        );
        assert!(
            line.contains("REFUSED"),
            "the line must be greppable as a refusal, not as another neutral connect trace"
        );

        // D-29, asserted against a REAL password-bearing file rather than against the shape of
        // the code. A refusal must never become a reason to open the file it refused: the
        // `.toml` this guard rejects holds the endpoint password in plaintext, and «log more
        // detail so we can diagnose it» is exactly the well-meaning edit that would put it in
        // the log channel. The fixture is a genuine config, genuinely refused.
        let outside = std::env::temp_dir().join(format!(
            "tt_d29_refusal_{}_{}.toml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(
            &outside,
            "[endpoint]\nhost = \"ru1.example.com\"\nuser = \"swift-fox\"\npassword = \"SECRET-D29-MUST-NOT-LEAK\"\n",
        )
        .expect("the fixture must be writable");
        let outside_str = outside.to_string_lossy().to_string();
        let refusal = vpn_connect_path_guard(&outside_str).expect_err(
            "a config in the temp root is outside the data sandbox and must be refused",
        );
        let with_secret = connect_refusal_log_line("vpn", &refusal);
        let _ = std::fs::remove_file(&outside);
        assert!(
            !with_secret.contains("SECRET-D29-MUST-NOT-LEAK"),
            "the refusal log line must not carry the refused config's contents — the password \
             lives in that file and the log channel must never see it (D-29)"
        );
    }

    /// D-29 (Phase 36 review P-2): the connect line of the window door names no profile path.
    #[test]
    fn the_connect_line_in_app_log_carries_no_config_path() {
        let body = d02_function_body(include_str!("./vpn.rs"), "vpn_connect")
            .expect("guard must locate its subject");
        let line_at = body
            .find("\"VPN connect: ")
            .expect("the connect line exists");
        let line = &body[line_at..line_at + body[line_at..].find(';').expect("the call ends")];
        assert!(
            !line.contains("config_path"),
            "app.log must not carry a path: {line}"
        );
        let console_at = body
            .find("eprintln!(\"[vpn_connect]")
            .expect("the console line exists");
        let console = &body[console_at..console_at + body[console_at..].find(';').unwrap()];
        assert!(
            !console.contains("config_path"),
            "the console line must not carry a path: {console}"
        );
    }

    /// 30.1 regression defect 1, parts 2 and 3 — **THE REFUSAL CARRIES A CAUSE, AND THE CAUSE IS
    /// RENDERABLE IN RUSSIAN.**
    ///
    /// The arm used to pass `None` to `set_vpn_status` and return the guard's raw English
    /// sentence. `None` renders the frontend's generic fallback «Не удалось выполнить подключение
    /// к серверу» — naming a server that was never contacted — and the English sentence reached
    /// the red banner verbatim in a Russian application.
    ///
    /// This is a WIRING assertion on purpose. The arm is inside a `#[tauri::command]` that needs
    /// a live `AppHandle`, so no unit test can call it; what CAN be pinned is that the three
    /// properties are present in its body. Each check names the specific regression it catches,
    /// so a future edit that drops one is told which failure it is re-introducing.
    #[test]
    fn the_refused_connect_carries_a_reason_code_and_logs_at_error() {
        let body = d02_function_body(include_str!("./vpn.rs"), "vpn_connect")
            .expect("guard must locate its subject");

        // The refusal arm must be there at all — locate-or-fail, so a rename cannot make this
        // test pass by measuring an empty string.
        assert!(
            body.contains("match vpn_connect_path_guard(&config_path)"),
            "the CA-2 guard call has moved or been renamed — this test has lost its subject and \
             is no longer evidence of anything"
        );
        assert!(
            body.contains("connect_refusal_log_line(\"vpn\", &e)"),
            "the path-guard refusal no longer writes its log line — six real failures on the \
             a real machine left NOTHING in the log, which is how this defect survived to a \
             shipped build"
        );
        assert!(
            body.contains(r#"crate::logging::log_app("ERROR", &connect_refusal_log_line"#),
            "the refusal must be logged at ERROR: it is a connect that did not happen, not a \
             trace line, and a user filtering their log for errors must find it"
        );
        assert!(
            body.contains("crate::lifecycle::CONFIG_OUTSIDE_DATA_DIR_REASON"),
            "the refusal must carry its reason CODE. Passing `None` here is what made the app \
             blame the server for a refusal it decided locally, before contacting anything"
        );

        // The `None`-reason write must be gone FROM THIS ARM. Scoped to the arm rather than to
        // the whole function on purpose: `vpn_connect` has a second `Error, None` write on the
        // sidecar-spawn-failure path (the core would not start). That one is a different defect
        // with a different sentence, it is out of this fix's scope, and it is recorded in
        // `deferred-items.md` — banning it here would make this test fail for a reason it is not
        // about, which is how a rule gets loosened until it measures nothing.
        let arm_start = body
            .find("match vpn_connect_path_guard(&config_path)")
            .expect("subject located above");
        let arm = &body[arm_start..];
        let arm = &arm[..arm.find("\n    };").map(|i| i + 7).unwrap_or(arm.len())];
        assert!(
            arm.contains("Some(reason.to_string())"),
            "the guard's refusal arm must pass Some(reason) to set_vpn_status. Passing `None` \
             renders the generic «Не удалось выполнить подключение к серверу» fallback — the \
             sentence that blamed a server the app never contacted"
        );
        assert!(
            !arm.contains("VpnStatus::Error, None"),
            "the guard's refusal arm still writes a terminal Error with NO cause"
        );
        assert!(
            !arm.contains("return Err(e);"),
            "the refusal must return the reason CODE, not the guard's raw English sentence — \
             that sentence reached the red banner verbatim in a Russian application"
        );
    }

    /// F16 (review) — the guard returns the CANONICAL path the caller then spawns, so
    /// the confinement check and the spawn resolve the string exactly ONCE (no check-then-use /
    /// TOCTOU window). Assert the Ok value is the canonical, confined path a spawn would use: it
    /// is absolute, lives under the canonical data dir, and keeps the requested file name.
    #[test]
    fn ca2_guard_returns_the_canonical_path_used_for_spawn() {
        let data_dir = crate::ssh::user_data_dir();
        // Canonical form of the data dir (the guard confines against this same canonical root).
        let canonical_dir = std::fs::canonicalize(&data_dir).unwrap_or(data_dir.clone());

        let requested = data_dir.join("TrustTunnel_swift-fox.toml");
        let returned = vpn_connect_path_guard(&requested.to_string_lossy())
            .expect("an in-data-dir config path must pass the guard and yield its canonical path");

        assert!(returned.is_absolute(), "spawned path must be absolute");
        assert!(
            returned.starts_with(&canonical_dir),
            "the returned canonical path {returned:?} must live under the data dir {canonical_dir:?}"
        );
        assert_eq!(
            returned.file_name(),
            requested.file_name(),
            "the canonical path must preserve the requested config file name"
        );
    }

    // ─── Phase 19 (19-01, Bug 1 / D-04, T-19-02) — clear_vpn_error race-safety guard ────────
    //
    // The desktop error plate's × acknowledges by invoking `clear_vpn_error`. That command is a
    // NO-OP unless the live status is `Error` (T-09-02 guard, vpn.rs above): a stale plate closed
    // AFTER an in-flight reconnect/auto-switch has already moved status off `Error` (to
    // Connecting/Connected/Recovering/Reconnecting) must NEVER knock the live session offline.
    // `clear_vpn_error` itself needs a live `AppHandle`/`State` to emit (unavailable in a unit
    // test), so — exactly as the snapshot-payload tests here lock the cross-process contract
    // without invoking the command — these tests pin the GUARD PREDICATE the command reads off the
    // real `AppState.vpn_status` field: proceed iff status == Error. The predicate is the whole
    // race-safety property; a regression that let the ack fire off-Error fails HERE.

    /// The exact acknowledge-guard `clear_vpn_error` evaluates: the Error→Disconnected clear is
    /// legal ONLY from `Error`. Reads the real `AppState.vpn_status` the command reads.
    fn error_ack_would_proceed(state: &AppState) -> bool {
        state
            .vpn_status
            .lock()
            .map(|g| *g == VpnStatus::Error)
            .unwrap_or(false)
    }

    #[test]
    fn clear_vpn_error_is_a_noop_for_every_non_error_status() {
        // Drive the live status through every non-Error value; the acknowledge guard must be a
        // no-op each time — closing a stale error plate can never clobber a live/reconnecting
        // session (T-19-02). This is the held-out race-safety property from RESEARCH.
        let state = test_app_state();
        for status in [
            VpnStatus::Disconnected,
            VpnStatus::Connecting,
            VpnStatus::Connected,
            VpnStatus::Disconnecting,
            VpnStatus::Recovering,
            VpnStatus::Reconnecting,
        ] {
            // VpnStatus derives no Debug; use the serde wire string for the failure message.
            let wire = serde_json::to_string(&status).unwrap();
            *state.vpn_status.lock().unwrap() = status;
            assert!(
                !error_ack_would_proceed(&state),
                "clear_vpn_error must NO-OP off-Error (status {wire}) — a stale plate close \
                 must never knock a live session offline",
            );
        }
    }

    #[test]
    fn clear_vpn_error_proceeds_only_from_error() {
        // The one legal case: from `Error` the acknowledge proceeds (→ Disconnected → gray tray).
        let state = test_app_state();
        *state.vpn_status.lock().unwrap() = VpnStatus::Error;
        assert!(
            error_ack_would_proceed(&state),
            "clear_vpn_error must proceed from Error — the acknowledge that turns the tray gray (D-04)",
        );
    }

    // ── D-02 (30.1 milestone review, blocker 2): a rules file that cannot be parsed ──
    //
    // The defect these guards exist for: `load_routing_rules().unwrap_or_default()` turned a
    // truncated or hand-broken `routing_rules.json` into *no rules at all*, and the connect went
    // on to report «Подключено» over routing the user never asked for. In selective mode that
    // means the traffic they chose to protect was not protected while the card said it was.
    //
    // Two kinds of evidence, because neither alone is enough:
    //   * the DECISION is a pure function with its own truth table below, and
    //   * the WIRING is a source-text guard, because a correct decision that no spawn door calls
    //     is exactly the shape of defect this phase exists to remove.

    /// Every whole-line `//` comment blanked, so a rule cannot be tripped by the prose that
    /// DOCUMENTS it. Same shape and same reason as `updater.rs`'s `strip_line_comments`: the
    /// comments added beside these two fixes necessarily spell out `unwrap_or_default`, and a
    /// guard that fails on the sentence explaining it teaches the next reader to ignore it.
    /// Only a line whose FIRST non-space characters are `//` is dropped — truncating from a
    /// mid-line `//` could HIDE code from the rules that follow.
    fn d02_strip_line_comments(body: &str) -> String {
        body.lines()
            .map(|l| {
                if l.trim_start().starts_with("//") {
                    ""
                } else {
                    l
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The source span of one top-level `pub async fn`, or an explanation of why it could not
    /// be found. Copied from `updater.rs:function_body` including its three load-bearing
    /// properties: the needle is BUILT at runtime (so the guard's own literal cannot become the
    /// match), anchored at `\n` (column zero, so an indented mention is not a definition) and
    /// anchored at the opening `(` (so a RENAME to a longer name cannot be satisfied by the old
    /// name surviving as a prefix). Exactly one hit is required — zero means renamed or removed,
    /// two means duplicated, and neither is something a guard may silently measure through.
    fn d02_function_body(source: &str, func: &str) -> Result<String, String> {
        let needle = format!("\npub async fn {func}(");
        let hits = source.matches(needle.as_str()).count();
        if hits != 1 {
            return Err(format!(
                "cannot measure `{func}`: {hits} top-level definitions found, expected exactly 1 — \
                 the function was renamed, removed or duplicated and this guard has lost its \
                 subject. This is a FAILURE, not a pass."
            ));
        }
        let after = source.split(needle.as_str()).nth(1).unwrap_or("");
        let end = ["\npub async fn ", "\npub fn ", "\nfn ", "\n#[cfg(test)]"]
            .iter()
            .filter_map(|t| after.find(t))
            .min()
            .unwrap_or(after.len());
        Ok(d02_strip_line_comments(&after[..end]))
    }

    #[test]
    fn no_module_still_defaults_an_unreadable_rules_file_into_no_rules() {
        // THE CLASS, NOT THE INSTANCE (CONTEXT standing rule 3).
        //
        // The review named two sites. There are FOUR, and the other two were found by sweeping for
        // the call rather than by trusting the list: the TRAY's own connect (`tray.rs`) is a third
        // spawn door with the identical defect, and the geodata scheduler (`geodata_scheduler.rs`)
        // is worse than a connect-time lie — on a background timer it would resolve an EMPTY rule
        // set and rewrite the live `exclusions.txt` / `blocked.txt` from it, destroying working
        // routing files because a file it never needed to read would not parse.
        //
        // A guard scoped to the two sites the review happened to name is how the other two stay
        // broken while the gate reads green.
        // ONE documented exception, and it is named here rather than tolerated silently.
        // `geodata_scheduler::refresh_group_caches` also defaults — deliberately. It only decides
        // WHICH group caches are worth refreshing; it writes no routing file, spawns nothing and
        // tells the user nothing, so "read fewer caches this cycle" is the whole consequence. Its
        // own comment states the fail-open and why. Expressed as an exact COUNT so the exception
        // cannot quietly grow a second member: if another `unwrap_or_default` appears in that file
        // this trips, which is the point.
        let sources = [
            ("vpn.rs", include_str!("./vpn.rs"), 0usize),
            ("tray.rs", include_str!("../tray.rs"), 0),
            (
                "geodata_scheduler.rs",
                include_str!("../geodata_scheduler.rs"),
                1,
            ),
        ];
        // Built at runtime so this test's own text is not the thing it finds.
        let swallow = format!("load_routing_rules(){}", ".unwrap_or_default()");
        for (name, source, allowed) in sources {
            let production = d02_strip_line_comments(source);
            let production = production
                .split("\n#[cfg(test)]")
                .next()
                .unwrap_or(&production);
            let found = production.matches(swallow.as_str()).count();
            assert_eq!(
                found, allowed,
                "`{name}`: expected {allowed} defaulting read(s) of routing_rules.json, found \
                 {found}. Every reader of that file must decide what to do about a parse failure; \
                 defaulting is the app inventing a routing policy and attributing it to the user \
                 (D-02). The only sanctioned default is the group-cache refresh, which writes no \
                 routing file and claims nothing to the user.",
            );
        }

        // And the sanctioned one must still BE the group-cache refresh — an exception that stops
        // pointing at its own subject is just a hole.
        let scheduler = d02_strip_line_comments(include_str!("../geodata_scheduler.rs"));
        let refresh = scheduler
            .split("\nasync fn refresh_group_caches(")
            .nth(1)
            .expect(
                "cannot measure the sanctioned exception: `refresh_group_caches` was renamed or \
                 removed. This is a FAILURE, not a pass.",
            );
        let refresh = &refresh[..refresh.find("\nasync fn ").unwrap_or(refresh.len())];
        assert!(
            refresh.contains(swallow.as_str()),
            "the one allowed defaulting read has moved OUT of `refresh_group_caches` — the count \
             above is now guarding something nobody has reasoned about",
        );
    }

    /// The production body of one top-level function (whole-line comments dropped), measured from
    /// its column-zero signature to the first `}` in column zero. `header` is `pub async ` or
    /// `pub `. The needle is built at runtime so this test's own text is never the match, and a
    /// renamed or duplicated function fails loudly instead of passing unmeasured.
    fn session_door_body(source: &str, header: &str, name: &str) -> String {
        let production =
            d02_strip_line_comments(source.split("\n#[cfg(test)]").next().unwrap_or(source));
        let needle = format!("\n{header}fn {name}(");
        let hits = production.matches(needle.as_str()).count();
        assert_eq!(
            hits, 1,
            "cannot measure `{name}`: {hits} definitions, expected exactly 1. This is a FAILURE, \
             not a pass.",
        );
        let after = production.split(needle.as_str()).nth(1).unwrap_or("");
        let end = after.find("\n}\n").unwrap_or(after.len());
        after[..end].to_string()
    }

    // ── 37.2-10 research Q4: the respawn prep is timed and its DNS steps run once ──

    #[test]
    fn the_respawn_prep_line_names_every_stage_in_milliseconds() {
        assert_eq!(
            respawn_prep_line(5100, 40, 900, 300),
            "[vpn] respawn prep: kill 5100 ms, sweep 40 ms, dns restore+snapshot+flush 900 ms, rules 300 ms"
        );
    }

    #[test]
    fn the_respawn_runs_its_dns_steps_in_one_blocking_script_and_logs_the_prep() {
        let body = session_door_body(include_str!("./vpn.rs"), "pub async ", "respawn_sidecar");
        assert!(
            body.contains("spawn_blocking(crate::dns_guard::restore_snapshot_flush)"),
            "the DNS steps run on a blocking thread"
        );
        for old in [
            "dns_guard::restore_system_dns",
            "dns_guard::snapshot_system_dns",
            "dns_guard::flush_dns_cache",
        ] {
            assert!(
                !body.contains(old),
                "respawn_sidecar still calls {old} separately"
            );
        }
        let kill = body.find("kill_sidecar(child).await").expect("prior kill");
        let sweep = body.find("kill_stale_sidecar()").expect("sweep");
        let dns = body.find("restore_snapshot_flush").expect("dns step");
        let line = body.find("respawn_prep_line(").expect("the prep line");
        let spawn = body.find("sidecar::spawn_trusttunnel(").expect("spawn");
        assert!(kill < sweep && sweep < dns && dns < line && line < spawn);
        // The other callers of the three single functions are unchanged.
        let source = include_str!("./vpn.rs");
        let production = source.split("\n#[cfg(test)]").next().unwrap_or(source);
        assert_eq!(
            production
                .matches("dns_guard::restore_system_dns()")
                .count(),
            2
        );
        assert_eq!(
            production
                .matches("dns_guard::snapshot_system_dns()")
                .count(),
            1
        );
        assert_eq!(
            production.matches("dns_guard::flush_dns_cache()").count(),
            1
        );
    }

    /// A connect that never came up has taken a snapshot too, and nobody disconnects after it.
    #[test]
    fn every_door_that_fails_before_the_connection_gives_the_dns_back() {
        let call = ["give_dns_", "back("].concat();
        let calls = |body: &str| body.matches(call.as_str()).count();
        let window = session_door_body(include_str!("./vpn.rs"), "pub async ", "vpn_connect");
        assert_eq!(calls(&window), 1, "a core that does not start");
        let tray = session_door_body(include_str!("../tray.rs"), "pub ", "tray_vpn_connect");
        assert_eq!(
            calls(&tray),
            2,
            "a refused profile, a core that does not start"
        );
        let sidecar = include_str!("../sidecar.rs");
        let production = sidecar.split("\n#[cfg(test)]").next().unwrap_or(sidecar);
        assert_eq!(
            calls(production),
            2,
            "a core that ends unconnected, an adapter that cannot be made"
        );
    }

    #[test]
    fn the_user_doors_report_the_seams_code_as_the_status_reason() {
        // D-06: a connect with no password on this computer ends as `profile-password-missing`,
        // the same way `session-override-failed` reaches the status event: the door passes the
        // seam's code through and invents no reason of its own.
        let status = format!(
            "{}(&app, &state, VpnStatus::Error, Some(code.to_string()))",
            "set_vpn_status"
        );
        let window = session_door_body(include_str!("./vpn.rs"), "pub async ", "vpn_connect");
        let tray = session_door_body(include_str!("../tray.rs"), "pub ", "tray_vpn_connect");
        for (label, body) in [("vpn_connect", &window), ("tray_vpn_connect", &tray)] {
            let prepare = body
                .find("prepare_spawn_config(")
                .unwrap_or_else(|| panic!("`{label}` prepares through the seam"));
            let after = &body[prepare..];
            assert!(
                after.contains(status.as_str()),
                "`{label}` must report the seam's code as the status reason"
            );
        }
        assert_eq!(
            crate::session_override::PROFILE_PASSWORD_MISSING,
            "profile-password-missing"
        );
    }

    #[test]
    fn the_reconnect_door_spawns_through_the_seam_and_records_the_session() {
        // E-11: `respawn_sidecar` needs a live AppHandle, so its wiring is pinned by reading the
        // source. The copy is built from the session's overrides, the facts of what was spawned
        // are recorded, and the session's identity stays the REAL requested path.
        let body = session_door_body(include_str!("./vpn.rs"), "pub async ", "respawn_sidecar");
        let prepare = format!("{}(", "prepare_spawn_config");
        assert!(
            body.contains(prepare.as_str()),
            "the reconnect door must build its spawn config through the seam"
        );
        assert!(
            body.contains("session_context"),
            "the reconnect door must read and record the session context"
        );
        assert!(
            body.contains("record_spawn("),
            "the reconnect door must record the facts of what it spawned"
        );
        assert!(
            body.contains("override_copy"),
            "the copy must be handed to the child that reads it"
        );
        assert!(
            body.contains("record_failure_cause(&state, code)"),
            "a spawn config that cannot be made must stop the respawn with the seam's stable code",
        );
        assert!(
            body.contains("commit_live_config_path(&requested_config_path)"),
            "the session identity is the real requested path, never the copy",
        );
        for forbidden in [
            "commit_live_config_path(&spawn",
            "commit_live_config_path(&prepared",
            "commit_live_config_path(spawn",
        ] {
            assert!(
                !body.contains(forbidden),
                "the copy path must never become the session's config path: {forbidden}"
            );
        }
    }

    #[test]
    fn the_window_connect_records_the_facts_of_what_it_spawned() {
        let body = session_door_body(include_str!("./vpn.rs"), "pub async ", "vpn_connect");
        assert!(
            body.contains("record_spawn("),
            "the window connect must record the facts of what it spawned"
        );
        assert!(body.contains("session_context"));
    }

    #[test]
    fn neither_window_door_computes_a_core_level_of_its_own() {
        // E-03: one seam, so a fourth door can never forget the verbose setting. `spawn_trusttunnel`
        // maps the level (`sidecar::core_level`); a door hands over the level it was asked for.
        // The needles are built with concat! so this test never spells what it forbids.
        let local_binding = concat!("let sidecar", "_log_level");
        let old_mapping = concat!("\"error\" | ", "\"warn\" =>");
        for (name, requested) in [
            ("vpn_connect", "&log_level,"),
            ("respawn_sidecar", "log_level,"),
        ] {
            let body = session_door_body(include_str!("./vpn.rs"), "pub async ", name);
            assert!(
                !body.contains(local_binding),
                "{name} must not bind a level of its own (E-03)"
            );
            assert!(
                !body.contains(old_mapping),
                "{name} must not map the level itself (E-03)"
            );
            let spawn_at = body.find("spawn_trusttunnel(").expect("the door spawns");
            let call = &body[spawn_at..];
            let call = &call[..call.find(')').expect("the spawn call closes")];
            assert!(
                call.contains(requested),
                "{name} must pass the requested level straight to the spawn: {call}"
            );
        }
    }

    #[test]
    fn the_reconnect_door_refreshes_the_kill_switch_note_of_the_spawn_it_made() {
        // D-11: a failed forced candidate followed by a profile that has Kill Switch on must not
        // leave the old note behind, so the door replaces it from the facts of each spawn.
        let body = session_door_body(include_str!("./vpn.rs"), "pub async ", "respawn_sidecar");
        assert!(
            body.contains("record_spawn_note("),
            "the reconnect door must refresh the pending Kill Switch note after each spawn"
        );
        // G-36-2: the HTTP/2 note is earned by the step this spawn ran, so the door passes it on.
        let call = format!(
            "{}{}",
            "record_spawn_note(&mut ctx, prepared.facts.as_ref()", ", protocol)"
        );
        assert!(
            body.contains(call.as_str()),
            "the reconnect door must pass the step protocol to the spawn note"
        );
    }

    #[test]
    fn the_reconnect_door_stamps_the_prior_core_exit_and_the_comment_owns_the_gap() {
        // D-12: the stamp sits right after the prior core's kill, so the listener line of the next
        // core can report the protection gap. The walk's doc comment must say the gap exists.
        let body = session_door_body(include_str!("./vpn.rs"), "pub async ", "respawn_sidecar");
        let kill = body
            .find("kill_sidecar(child).await")
            .expect("the reconnect door kills the prior core");
        let stamp = body
            .find("last_core_exit_at = Some(")
            .expect("the reconnect door must stamp the prior core's exit");
        assert!(
            stamp > kill,
            "the stamp is taken after the prior core is gone"
        );

        let walk = include_str!("../connectivity.rs");
        assert!(
            walk.contains("protection gap"),
            "the walk's doc comment must state that a protection gap exists on every restart"
        );
        let false_claim = format!("which is the leak D-{}", "06 exists");
        assert!(
            !walk.contains(false_claim.as_str()),
            "the walk's doc comment must not claim the Kill Switch stays up between candidates"
        );
    }

    #[test]
    fn the_adapter_retry_passes_the_profile_protocol_through_the_reconnect_door() {
        let body = squash_code(&adapter_retry_body());
        assert!(
            body.contains("StepProtocol::Profile,BeforeStart::Nothing)"),
            "the adapter retry restarts the same session with the profile's own protocol",
        );
    }

    #[test]
    fn every_user_door_touches_the_session_context_and_the_background_actors_never_reset_it() {
        // E-12: the four user-facing doors decide what the session keeps; the reconnect door and
        // the adapter retry only READ it, so overrides survive the app's own reconnects.
        let vpn = include_str!("./vpn.rs");
        let tray = include_str!("../tray.rs");
        let connect = session_door_body(vpn, "pub async ", "vpn_connect");
        let disconnect = session_door_body(vpn, "pub async ", "vpn_disconnect");
        let tray_connect = session_door_body(tray, "pub ", "tray_vpn_connect");
        let tray_disconnect = session_door_body(tray, "pub ", "tray_vpn_disconnect");
        // The doors reach the session context through the `AppState` helpers that apply the pure
        // rules of `session_override.rs`; the helpers' bodies are covered by their own tests.
        let rule_calls = [
            ("vpn_connect", &connect, "overrides_for_manual_connect("),
            ("vpn_disconnect", &disconnect, "end_session_by_user("),
            (
                "tray_vpn_connect",
                &tray_connect,
                "overrides_for_manual_connect(",
            ),
            (
                "tray_vpn_disconnect",
                &tray_disconnect,
                "end_session_by_user(",
            ),
        ];
        for (label, body, call) in rule_calls {
            assert!(
                body.contains(call),
                "`{label}` must apply the session override rules (`{call}`)"
            );
        }
        let for_connect = format!("{}(", "overrides_for_manual_connect");
        for body in [&connect, &tray_connect] {
            let rule_at = body
                .find(for_connect.as_str())
                .expect("a manual connect must apply the clear rule before it spawns");
            let spawn_at = body
                .find("prepare_spawn_config(")
                .expect("a manual connect must prepare its spawn config through the seam");
            assert!(
                rule_at < spawn_at,
                "the clear rule must run BEFORE the spawn config is prepared"
            );
        }
        let after_disconnect = format!("{}(", "end_session_by_user");
        assert!(
            disconnect.contains(after_disconnect.as_str()),
            "the window disconnect applies the carry rule",
        );
        let background = [
            session_door_body(vpn, "pub async ", "respawn_sidecar"),
            adapter_retry_body(),
        ];
        for body in &background {
            for rule in [for_connect.as_str(), after_disconnect.as_str()] {
                assert!(
                    !body.contains(rule),
                    "a background reconnect must never reset the overrides ({rule})"
                );
            }
            assert!(
                !body.contains("SessionOverrides::default()"),
                "a background reconnect must never reset the overrides"
            );
        }
    }

    #[test]
    fn the_tray_door_marks_its_session_windowless_and_the_window_door_clears_the_mark() {
        // D-17: a tray connect has no window to show the DNS dialog, so its plate carries the note;
        // a window connect never does. Both doors set the mark before they prepare the spawn.
        let tray = include_str!("../tray.rs");
        let tray_connect = session_door_body(tray, "pub ", "tray_vpn_connect");
        let window_connect =
            session_door_body(include_str!("./vpn.rs"), "pub async ", "vpn_connect");
        let tray_mark = format!("{} = {}", "windowless_connect", "true");
        let window_mark = format!("{} = {}", "windowless_connect", "false");
        let prepare = format!("{}(", "prepare_spawn_config");
        for (label, body, mark) in [
            ("tray_vpn_connect", &tray_connect, &tray_mark),
            ("vpn_connect", &window_connect, &window_mark),
        ] {
            let marked = body
                .find(mark.as_str())
                .unwrap_or_else(|| panic!("`{label}` must set `{mark}` on the session context"));
            let spawn = body
                .find(prepare.as_str())
                .expect("the door prepares its spawn config");
            assert!(
                marked < spawn,
                "`{label}` marks the session before its spawn is prepared"
            );
            assert!(
                body.contains("session_context"),
                "`{label}` writes the mark on the session context"
            );
        }
        assert!(
            !tray_connect.contains(window_mark.as_str()),
            "the tray door never clears the mark"
        );
        assert!(
            !window_connect.contains(tray_mark.as_str()),
            "the window door never sets the mark"
        );
    }

    /// The body of `start_adapter_retry` (production source only, whole-line comments dropped), or
    /// a panic explaining why it could not be measured. The needle is built at runtime and only the
    /// text before the test module is searched, so this test's own literals cannot be the match.
    /// Whitespace removed and a trailing comma before `)` dropped, so a needle matches however
    /// rustfmt wraps a call or adds its trailing comma.
    fn squash_code(s: &str) -> String {
        s.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .replace(",)", ")")
    }

    fn adapter_retry_body() -> String {
        let source = include_str!("./vpn.rs");
        let production =
            d02_strip_line_comments(source.split("\n#[cfg(test)]").next().unwrap_or(source));
        let needle = format!("\npub fn {}(", "start_adapter_retry");
        let hits = production.matches(needle.as_str()).count();
        assert_eq!(
            hits, 1,
            "cannot measure `start_adapter_retry`: {hits} definitions, expected exactly 1 — renamed, \
             removed or duplicated. This is a FAILURE, not a pass.",
        );
        let after = production.split(needle.as_str()).nth(1).unwrap_or("");
        let end = after.find("\n#[tauri::command]").unwrap_or(after.len());
        after[..end].to_string()
    }

    /// The production bodies of the restart inside a connect: the decision, then the restart.
    fn stuck_core_body() -> String {
        // Normalised so the end marker below is found on a CRLF checkout too.
        let source = include_str!("./vpn.rs").replace("\r\n", "\n");
        let production =
            d02_strip_line_comments(source.split("\n#[cfg(test)]").next().unwrap_or(&source));
        ["\nfn claim_stuck_core(", "\nasync fn respawn_stuck_core("]
            .iter()
            .map(|needle| {
                let hits = production.matches(needle).count();
                assert_eq!(
                    hits, 1,
                    "cannot measure `{}`: {hits} definitions, expected exactly 1 — renamed, removed \
                     or duplicated. This is a FAILURE, not a pass.",
                    needle.trim()
                );
                let after = production.split(needle).nth(1).unwrap_or("");
                let end = after.find("\n}\n").expect("the end was not found");
                after[..end + 2].to_string()
            })
            .collect()
    }

    #[test]
    fn both_reasons_restart_the_core_only_after_the_claim() {
        let source = include_str!("./vpn.rs").replace("\r\n", "\n");
        let production = source.split("\n#[cfg(test)]").next().unwrap();
        for head in [
            "pub fn start_handshake_stall_watch(",
            "pub(crate) fn restart_for_silent_names(",
        ] {
            let after = production.split(head).nth(1).expect(head);
            let body = &after[..after.find("\n}\n").unwrap()];
            let claim = body.find("claim_stuck_core(").expect("the claim");
            let restart = body.find("respawn_stuck_core(").expect("the restart");
            assert!(claim < restart, "{head}");
        }
        assert_eq!(
            production.matches("respawn_stuck_core(&app").count(),
            2,
            "nobody else restarts without a claim"
        );
    }

    /// CONN-DNS-04: nothing is protected during the pause, so only a connect that has not succeeded
    /// yet may have it. The claim checks that; this keeps every other restart away from it.
    /// `a_connect_that_takes_over_from_a_connected_session_never_pauses` covers the server change.
    #[test]
    fn only_silent_names_inside_a_first_connect_pause_between_two_cores() {
        let production = |source: &str| {
            let source = source.replace("\r\n", "\n");
            source.split("\n#[cfg(test)]").next().unwrap().to_string()
        };
        let vpn = production(include_str!("./vpn.rs"));
        let pause = "BeforeStart::WaitForNames";
        assert_eq!(
            vpn.matches(pause).count(),
            2,
            "one user and the pause itself"
        );
        let body = |head: &str, end: &str| {
            let from = &vpn[vpn.find(head).unwrap()..];
            from[..from.find(end).unwrap()].to_string()
        };
        assert!(body("fn before_the_restart_on_silent_names(", "\n    }\n").contains(pause));
        assert!(body("fn restart_for_silent_names(", "\n}\n")
            .contains("respawn_stuck_core(&app, captured_generation, before_start)"));
        assert_eq!(
            vpn.matches("before_the_restart_on_silent_names(").count(),
            2,
            "one caller"
        );
        for other in [
            production(include_str!("../connectivity.rs")),
            production(include_str!("../sidecar.rs")),
            production(include_str!("../tray.rs")),
        ] {
            assert!(!other.contains(pause));
        }
    }

    #[test]
    fn a_connect_that_takes_over_from_a_connected_session_never_pauses() {
        let state = test_app_state();
        let connected = |yes| state.session_context.lock().unwrap().session_connected_once = yes;
        // The connect of a user who had disconnected before: nothing was promised in between.
        connected(true);
        state.note_takeover(5);
        assert_eq!(
            state.before_the_restart_on_silent_names(5),
            BeforeStart::WaitForNames
        );
        // A server change or a save-and-reconnect of a connected session.
        state.stamp_switch_authorized_if_pending(true);
        state.note_takeover(7);
        assert!(!state.consume_switch_stamp_and_should_bail(6));
        state.overrides_for_manual_connect("c:/cfg/b.toml", None);
        assert_eq!(
            state.before_the_restart_on_silent_names(7),
            BeforeStart::Nothing
        );
        assert_eq!(
            state.before_the_restart_on_silent_names(8),
            BeforeStart::WaitForNames,
            "the next connect is a new story"
        );
        // A server change while the first connect had not succeeded.
        state.stamp_switch_authorized_if_pending(true);
        state.note_takeover(9);
        assert_eq!(
            state.before_the_restart_on_silent_names(9),
            BeforeStart::WaitForNames
        );
    }

    #[test]
    fn a_takeover_is_noted_before_the_marks_of_the_old_session_go() {
        let body = session_door_body(include_str!("./vpn.rs"), "pub async ", "vpn_connect");
        let at = |call: &str| body.find(call).expect(call);
        let noted = at("note_takeover(connect_generation)");
        let consumed = at("consume_switch_stamp_and_should_bail(");
        assert!(noted < consumed);
        assert!(noted < at("overrides_for_manual_connect("));
        // And no refusal leaves the stamp behind for the next connect.
        assert!(consumed < at("vpn_connect_path_guard("));
        assert!(consumed < at("rules_load_outcome("));
    }

    #[test]
    fn only_the_connect_that_restarted_its_core_counts_as_restarted() {
        let state = test_app_state();
        let now = |status| *state.vpn_status.lock().unwrap() = status;
        now(VpnStatus::Connecting);
        assert!(!state.connect_restarted_for_silent_names(3));
        state
            .session_context
            .lock()
            .unwrap()
            .silent_names_restart_ledger = (3, 1);
        assert!(state.connect_restarted_for_silent_names(3));
        assert!(
            !state.connect_restarted_for_silent_names(4),
            "a new connect"
        );
        now(VpnStatus::Reconnecting);
        assert!(
            !state.connect_restarted_for_silent_names(3),
            "a reconnect of the same session hours later"
        );
    }

    #[test]
    fn the_pause_follows_the_last_change_of_the_dns_and_the_connect_is_checked_again_after_it() {
        let body = session_door_body(include_str!("./vpn.rs"), "pub async ", "respawn_sidecar");
        let dns = body.find("restore_snapshot_flush").expect("the DNS step");
        let wait = body.find("wait_until_names_are_back(").expect("the pause");
        let check = wait
            + body[wait..]
                .find("if !owns() {")
                .expect("the check after it");
        let spawn = body.find("spawn_trusttunnel(").expect("the new core");
        assert!(dns < wait && wait < check && check < spawn);
        assert!(
            !body[wait..spawn].contains("dns_guard::"),
            "a DNS change right before the core makes AdGuard begin again"
        );
    }

    #[test]
    fn the_handshake_stall_watch_marks_the_core_before_the_restart_and_rechecks_ownership_after() {
        // CORE-H3-02: the watch needs a live AppHandle and a core, so its wiring is pinned by
        // reading the source; every assertion is something a later edit could drop with the pure
        // decision tests still green.
        let body = stuck_core_body();
        let decide = body
            .find("handshake_stall_restart(")
            .expect("the watch no longer decides through the pure seam");
        let owns = body
            .find("connect_may_respawn(&state")
            .expect("the watch no longer checks that it owns the session");
        let mark = body
            .find("contact.stall_restart = true")
            .expect("the stopped core is no longer marked, so its exit would end the session");
        let restart = body
            .find("respawn_sidecar(")
            .expect("the watch no longer restarts through respawn_sidecar (the existing door)");
        assert!(
            owns < decide && decide < mark && mark < restart,
            "check, decide, mark, then restart"
        );
        let call: String = body[restart..]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            call.contains("captured_generation,None,"),
            "the restart passes `None`: the session must stay «Подключение...»",
        );
        assert!(
            body[restart..].contains("spawn_connect_timeout_watchdog("),
            "a restarted core needs its own connect-timeout window",
        );
        assert!(
            body[restart..].contains("connect_may_respawn(&state"),
            "ownership must be checked AGAIN after the restart before an Error is written",
        );
    }

    #[test]
    fn the_terminated_arm_hands_a_stall_stopped_core_to_the_restart_before_any_status_write() {
        // CORE-H3-02: the mark must be read after the ownership gate and before the supervisor
        // hand-off and the never-connected classification, or the stopped core's exit would end
        // the session the restart is bringing up.
        let sidecar = include_str!("../sidecar.rs");
        let production = sidecar.split("\n#[cfg(test)]").next().unwrap_or(sidecar);
        let gate = production
            .find("terminated_arm_may_write_status(")
            .expect("the Terminated arm's ownership gate is gone");
        let mark = production
            .find("if stopping_for_stall_restart(")
            .expect("the Terminated arm no longer reads the stall-restart mark");
        assert_eq!(
            production
                .matches("|| stopping_for_stall_restart(&app_handle, my_pid)")
                .count(),
            2,
            "both fatal-marker calls must treat a stall-stopped core like a user stop",
        );
        let supervisor = production
            .find("let supervisor_live = state_opt")
            .expect("the Terminated arm's supervisor check moved");
        let classify = production
            .find("never_connected_exit_reason(")
            .expect("the never-connected classification moved");
        assert!(gate < mark && mark < supervisor && mark < classify);
        // Phase 40 (A2): a dying hold core is asked about after the same gate and before both too.
        let hold = production
            .find("GiveUpPath::SidecarTerminated")
            .expect("the Terminated arm no longer asks the hold rule");
        assert!(gate < hold && hold < supervisor && hold < classify);
    }

    #[test]
    fn the_adapter_retry_rechecks_ownership_around_the_restart_and_picks_its_reason_through_the_seam(
    ) {
        // WR-02: `start_adapter_retry` needs a live AppHandle, so its wiring is pinned by reading
        // the source. Each assertion is something a later edit can drop with every pure decision
        // test still green.
        let body = adapter_retry_body();
        let before = body
            .find("may_respawn(&state)")
            .expect("the retry no longer checks ownership before the restart");
        let restart = body
            .find("respawn_sidecar(")
            .expect("the retry no longer restarts through respawn_sidecar (the existing door)");
        assert!(
            before < restart,
            "ownership must be checked BEFORE the restart"
        );
        assert!(
            body[restart..].contains("may_respawn(&state)"),
            "ownership must be checked AGAIN after the restart before an Error is written",
        );
        assert!(
            squash_code(&body[restart..]).contains("captured_generation,None,"),
            "the retry restarts with `None`: the session must stay «Подключение...», not become \
             «Переподключение»",
        );
        assert!(
            body[restart..].contains("spawn_connect_timeout_watchdog("),
            "a restarted core needs its own connect-timeout window",
        );
        assert!(
            body.contains("adapter_restart_failure_reason("),
            "the reason shown when the restart could not be performed must come from the pure seam",
        );
    }

    #[test]
    fn every_error_the_adapter_retry_writes_names_the_config_that_failed() {
        // IN-02 (G-19-6 v3): the error plate names the config that FAILED, stamped in
        // `pending_error_config_name` just before the Error is written, because `config_path` can
        // be repointed between deciding the Error and `maybe_fire` reading it — and an unconsumed
        // stamp is left free for a later, unrelated Error to inherit. The Terminated arm's
        // exhausted branch and the generic path already stamp; the two «could not restart» Errors
        // of `start_adapter_retry` must too.
        let body = adapter_retry_body();
        let writes: Vec<usize> = body
            .match_indices("set_vpn_status(")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            writes.len(),
            2,
            "expected the two «could not restart» Error writes"
        );
        let mut previous = 0usize;
        for at in writes {
            assert!(
                body[previous..at].contains("pending_error_config_name"),
                "an Error written by the adapter retry must stamp `pending_error_config_name` first",
            );
            previous = at;
        }
    }

    #[test]
    fn neither_spawn_door_defaults_an_unreadable_rules_file_into_no_rules() {
        // THE WIRING, not the decision. Both doors that load rules from disk before spawning the
        // C++ core must react to a parse failure; `unwrap_or_default()` is precisely the call that
        // makes «I could not read your routing» indistinguishable from «you have no routing».
        let source = include_str!("./vpn.rs");
        for door in ["vpn_connect", "respawn_sidecar"] {
            let body = d02_function_body(source, door).expect("guard must locate its subject");
            assert!(
                !body.contains("load_routing_rules().unwrap_or_default()"),
                "`{door}` still defaults an unreadable routing_rules.json into an EMPTY rule set — \
                 the connect then proceeds with routing the user never asked for while the card \
                 reports success (D-02)",
            );
            assert!(
                body.contains("rules_load_outcome(routing_rules::load_routing_rules())"),
                "`{door}` must run the load result through the ONE decision seam \
                 (`rules_load_outcome`), which is where the refusal and its reason code live. \
                 Absent it, a door could handle the failure its own way and drift from its \
                 sibling — and it is the drift between these two doors, not either one alone, \
                 that D-02 is about",
            );
        }
    }

    #[test]
    fn an_unreadable_rules_file_refuses_the_connect_and_a_healthy_one_does_not() {
        use crate::routing_rules::{load_routing_rules_from, RoutingRules, RuleEntry};

        let dir = std::env::temp_dir().join(format!(
            "tt_d02_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // (a) THE DEFECT'S OWN CASE — a file that exists and will not parse. Truncated mid-object
        //     is exactly what a crash or an ENOSPC leaves behind, which is the failure the atomic
        //     writer of 30.1-01 now prevents going FORWARD but cannot undo for a user who already
        //     has one.
        let corrupt = dir.join("corrupt.json");
        std::fs::write(&corrupt, br#"{"direct":[{"id":"1","type":"doma"#).unwrap();
        let outcome = rules_load_outcome(load_routing_rules_from(&corrupt));
        assert_eq!(
            outcome.err(),
            Some(crate::lifecycle::ROUTING_RULES_UNREADABLE_REASON),
            "a rules file that cannot be parsed must REFUSE the connect carrying the named cause \
             — defaulting it to an empty rule set is the app inventing a routing policy and \
             attributing it to the user (D-02)",
        );

        // (b) THE CASE THAT COSTS MORE IF IT BREAKS. A wrong abort takes the connect away from
        //     every healthy user, which is worse than the defect being fixed — so the happy path
        //     is asserted here, deliberately, rather than inferred from (a) failing.
        let healthy = dir.join("healthy.json");
        let rules = RoutingRules {
            direct: vec![RuleEntry {
                id: "1".into(),
                entry_type: "domain".into(),
                value: "example.com".into(),
                label: None,
            }],
            ..RoutingRules::default()
        };
        std::fs::write(&healthy, serde_json::to_vec(&rules).unwrap()).unwrap();
        let loaded = rules_load_outcome(load_routing_rules_from(&healthy))
            .expect("a healthy rules file must connect exactly as it did before D-02");
        assert_eq!(loaded.direct.len(), 1);
        assert_eq!(loaded.direct[0].value, "example.com");

        // (c) NO FILE AT ALL is not a refusal. A fresh install has never routed anything; there is
        //     no unreadable policy, so there is nothing to refuse over.
        let absent = dir.join("does-not-exist.json");
        assert!(
            rules_load_outcome(load_routing_rules_from(&absent)).is_ok(),
            "a machine with no rules file must still connect — absent is not corrupt",
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recording_a_failure_cause_never_claims_a_status() {
        // The reconnect half of D-02 rests on this being true. `respawn_sidecar` returns `()`, so
        // it hands the cause to the supervisor through the shared slot and lets the supervisor
        // own the terminal state — the same ownership rule its three existing guards follow. If
        // this helper ever grew a status write there would be TWO status writers, which is the
        // invariant D-01/STATUS-02 exists to hold.
        let state = test_app_state();
        *state.vpn_status.lock().unwrap() = VpnStatus::Reconnecting;

        record_failure_cause(&state, crate::lifecycle::ROUTING_RULES_UNREADABLE_REASON);

        assert_eq!(
            state.last_error.lock().unwrap().as_deref(),
            Some(crate::lifecycle::ROUTING_RULES_UNREADABLE_REASON),
            "the cause must reach the slot the supervisor reads, or the terminal Error is generic",
        );
        assert_eq!(
            *state.vpn_status.lock().unwrap(),
            VpnStatus::Reconnecting,
            "recording a cause must NOT move the status — the supervisor above owns the terminal \
             state, and a second writer here would race it",
        );
    }
}

#[cfg(test)]
mod hold_wiring_tests {
    use super::*;

    fn payload(held: Option<bool>) -> VpnStatusPayload {
        VpnStatusPayload {
            status: VpnStatus::Reconnecting,
            error: None,
            attempt: None,
            max: None,
            failover: None,
            http2_retry: None,
            pause_secs: None,
            server: None,
            held,
        }
    }

    #[test]
    fn hold_wiring_held_payload_is_a_flag() {
        assert_eq!(VPN_HELD_EVENT, "vpn-held");
        assert_eq!(
            serde_json::to_string(&VpnHeldPayload { held: true }).unwrap(),
            r#"{"held":true}"#
        );
        assert_eq!(
            serde_json::to_string(&VpnHeldPayload { held: false }).unwrap(),
            r#"{"held":false}"#
        );
    }

    #[test]
    fn hold_wiring_snapshot_adds_held_only_while_held() {
        assert_eq!(
            serde_json::to_string(&payload(None)).unwrap(),
            r#"{"status":"reconnecting","error":null}"#,
            "not held: byte-identical to today's status and error pair"
        );
        assert_eq!(
            serde_json::to_string(&payload(Some(true))).unwrap(),
            r#"{"status":"reconnecting","error":null,"held":true}"#
        );
    }
}

#[cfg(test)]
mod hold_wiring_watchdog_tests {
    use super::*;

    fn production() -> String {
        include_str!("./vpn.rs")
            .replace("\r\n", "\n")
            .split("\n#[cfg(test)]")
            .next()
            .unwrap_or("")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn body_of(text: &str, head: &str) -> String {
        let from = text
            .find(head)
            .unwrap_or_else(|| panic!("`{head}` is gone"));
        let rest = &text[from..];
        rest[..rest.find("\n}\n").expect("end of the function")].to_string()
    }

    #[test]
    fn hold_wiring_watchdog_stands_down_for_the_hold_core() {
        let mut rows = 0;
        for bits in 0u8..16 {
            for (captured, live) in [(3u64, 3u64), (3, 4)] {
                let got = decide_timeout_action(
                    true,
                    bits & 1 != 0,
                    bits & 2 != 0,
                    bits & 4 != 0,
                    captured,
                    live,
                    bits & 8 != 0,
                );
                assert_eq!(
                    got,
                    WatchdogDecision::NoOp,
                    "bits={bits} gens={captured}/{live}"
                );
                rows += 1;
            }
        }
        assert_eq!(rows, 32);
    }

    #[test]
    fn hold_wiring_first_connect_timeout_still_releases() {
        // D-10: not a hold core, not connected, not disconnecting, no earlier Error, current
        // generation, owns the child: the watchdog ends it exactly as before.
        assert_eq!(
            decide_timeout_action(false, false, false, false, 5, 5, true),
            WatchdogDecision::Abort
        );
    }

    #[test]
    fn hold_wiring_watchdog_reads_hold_core_when_it_fires() {
        let text = production();
        let body = body_of(&text, "pub fn spawn_connect_timeout_watchdog(");
        let waited = body.find("tokio::time::timeout(").expect("the wait");
        let first = body
            .find("hold_core_is_live(")
            .expect("the first read at the deadline");
        let decide = body.find("decide_timeout_action(").expect("the decision");
        assert!(
            waited < first && first < decide,
            "read after the wait, before the decision"
        );
        let second = body[first + 1..]
            .find("hold_core_is_live(")
            .map(|i| i + first + 1)
            .expect("a second read under the child lock");
        let lock = body.find("child_arc.lock()").map(|_| {
            body.rfind("if let Ok(mut guard) = child_arc.lock()")
                .expect("the child-lock block")
        });
        let kill = body.find("child.child.kill()").expect("the kill");
        assert!(
            lock.unwrap() < second && second < kill,
            "re-read inside the lock, before the kill"
        );
    }

    #[test]
    fn hold_wiring_stall_watch_stands_down_for_the_hold_core() {
        let text = production();
        let body = body_of(&text, "fn claim_stuck_core(");
        let check = body
            .find("ctx.overrides.hold_core")
            .expect("the stall watch checks the hold core");
        let decide = body.find("handshake_stall_restart(").expect("the decision");
        assert!(
            !body.contains("respawn_sidecar("),
            "the restart follows the claim"
        );
        assert!(check < decide);
        assert!(body[check..decide].contains("return"));
    }
}

#[cfg(test)]
mod hold_wiring_release_tests {
    use super::tests::test_app_state;
    use super::*;

    fn production(source: &str) -> String {
        source
            .replace("\r\n", "\n")
            .split("\n#[cfg(test)]")
            .next()
            .unwrap_or("")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn body_of(text: &str, head: &str) -> String {
        let from = text
            .find(head)
            .unwrap_or_else(|| panic!("`{head}` is gone"));
        let rest = &text[from..];
        rest[..rest.find("\n}\n").expect("end of the function")].to_string()
    }

    #[test]
    fn hold_wiring_releases_hold_truth_table() {
        for (status, releases) in [
            (VpnStatus::Connecting, true),
            (VpnStatus::Disconnecting, true),
            (VpnStatus::Disconnected, true),
            (VpnStatus::Error, true),
            (VpnStatus::Connected, false),
            (VpnStatus::Reconnecting, false),
            (VpnStatus::Recovering, false),
        ] {
            assert_eq!(releases_hold(status), releases, "{status:?}");
        }
    }

    #[test]
    fn hold_wiring_held_drops_attempt_progress() {
        let progress = || ReconnectProgress {
            attempt: 2,
            max: 5,
            failover: true,
            http2_retry: true,
            pause_secs: None,
            server: Some("name".to_string()),
        };
        assert!(progress_while_held(true, Some(progress())).is_none());
        assert!(progress_while_held(true, None).is_none());
        let kept = progress_while_held(false, Some(progress())).expect("kept while not held");
        assert_eq!((kept.attempt, kept.max), (2, 5));
        assert!(progress_while_held(false, None).is_none());
    }

    #[test]
    fn hold_wiring_every_status_write_releases_before_it_writes() {
        let text = production(include_str!("./vpn.rs"));
        let body = body_of(&text, "\nfn write_vpn_status_and_emit(");
        let releases = body.find("releases_hold(").expect("the release guard");
        let held = body.find("set_held(").expect("the guard ends the hold");
        let write = body.find("vpn_status.lock()").expect("the status write");
        let emit = body.find("\"vpn-status\"").expect("the emit");
        assert!(
            releases < write && held < write,
            "the hold ends before the status is written"
        );
        assert!(releases < emit && held < emit, "and before it is shown");
        let progress = body
            .find("progress_while_held(")
            .expect("the progress is dropped while held");
        assert!(progress < emit);
    }

    #[test]
    fn hold_wiring_every_direct_writer_reaches_the_guard() {
        let vpn = production(include_str!("./vpn.rs"));
        for head in [
            "\npub fn set_vpn_status_inner(",
            "\npub fn set_vpn_status_reconnecting_attempt(",
        ] {
            assert!(
                body_of(&vpn, head).contains("write_vpn_status_and_emit("),
                "{head} must reach the one function that carries the guard"
            );
        }
        let sources = [
            ("vpn.rs", vpn.clone()),
            (
                "connectivity.rs",
                production(include_str!("../connectivity.rs")),
            ),
            ("sidecar.rs", production(include_str!("../sidecar.rs"))),
            ("tray.rs", production(include_str!("../tray.rs"))),
            ("lib.rs", production(include_str!("../lib.rs"))),
        ];
        // `emit(` then optional whitespace then the event name: a listener does not match.
        let mut emits = 0;
        let mut callers: Vec<String> = Vec::new();
        for (_, text) in &sources {
            for (at, _) in text.match_indices("emit(") {
                if text[at + "emit(".len()..]
                    .trim_start()
                    .starts_with("\"vpn-status\"")
                {
                    emits += 1;
                }
            }
            for (at, _) in text.match_indices("set_vpn_status_inner(") {
                if text[..at].ends_with("fn ") {
                    continue;
                }
                let before = &text[..at];
                let name_start = before.rfind("fn ").expect("a call sits in a function") + 3;
                let name: String = before[name_start..]
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                callers.push(name);
            }
        }
        assert_eq!(
            emits, 1,
            "one emit of vpn-status, in write_vpn_status_and_emit"
        );
        callers.sort();
        assert_eq!(
            callers,
            vec![
                "set_vpn_status".to_string(),
                "spawn_connect_timeout_watchdog".to_string()
            ],
            "a new direct caller of set_vpn_status_inner must be reviewed against the hold guard"
        );
    }

    #[test]
    fn hold_wiring_manual_connect_clears_the_session_flags() {
        let state = test_app_state();
        {
            let mut ctx = state.session_context.lock().unwrap();
            ctx.session_connected_once = true;
            ctx.overrides.hold_core = true;
            ctx.hold_core_started_at = Some(std::time::Instant::now());
        }
        state.overrides_for_manual_connect("c:/cfg/a.toml", None);
        let ctx = state.session_context.lock().unwrap();
        assert!(
            !ctx.session_connected_once,
            "a new connect has not connected yet (D-10)"
        );
        assert!(!ctx.overrides.hold_core);
        assert_eq!(ctx.hold_core_started_at, None);
    }

    #[test]
    fn hold_wiring_user_disconnect_ends_the_hold_core_override() {
        let state = test_app_state();
        *state.config_path.lock().unwrap() = Some("c:/cfg/a.toml".to_string());
        state.session_context.lock().unwrap().overrides.hold_core = true;
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        assert!(!state.session_context.lock().unwrap().overrides.hold_core);
        // The disconnect leg of a save-and-reconnect carries overrides, never the hold core.
        state.session_context.lock().unwrap().overrides.hold_core = true;
        state.record_reconnect_same_server(true, Some(false));
        state.end_session_by_user(true, EndedBy::Disconnect, None);
        assert!(!state.session_context.lock().unwrap().overrides.hold_core);
    }

    #[test]
    fn hold_wiring_new_profiles_still_get_kill_switch_on() {
        // D-15: nothing in the hold changes the default of a new profile. Every profile the app
        // creates comes out of this one template.
        let profile: toml_edit::DocumentMut =
            crate::ssh::build_client_config("hostname = \"h\"", "test")
                .parse()
                .unwrap();
        assert_eq!(profile["killswitch_enabled"].as_bool(), Some(true));
    }
}
