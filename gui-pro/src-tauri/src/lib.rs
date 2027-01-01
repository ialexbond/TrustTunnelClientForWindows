// CONN-DNS-03: AdGuard for Windows next to the VPN; it only looks at the process list.
mod adguard;
mod app_settings;
mod autostart;
mod commands;
mod connect_prep;
mod connectivity;
mod console_ctrl;
// Phase 32-04 (D-07) — first-launch adoption of a legacy data root the new install does not read.
// Declared at RED, before the implementation existed, for a reason that is not bookkeeping: an
// undeclared `.rs` file is not compiled at all, so `cargo test --lib data_adoption` would have
// reported "0 tests, ok" and exit 0 — a green tick over nothing, which is the failure this phase
// keeps refusing. The startup call is the first statement in `.setup()`.
mod data_adoption;
// RESERVED for phase 32-05: `mod task_scheduler;` belongs on the next line.
//
// It is a comment and not the declaration because a `mod` whose file does not exist does not
// compile — 32-05 creates `task_scheduler.rs` and adds its own one-line declaration here. The
// reservation exists so the two plans agree in advance on WHERE that line goes and neither has to
// re-read this block to decide. 32-05 is wave 3 and this is wave 2, so they never write this file
// at the same moment; what the marker actually buys is a diff that is one line instead of a
// judgement call about module ordering.
mod diagnostics;
mod dns_client;
mod dns_guard;
// Phase 37.1 (D-24): the always-on drop journal, written whether or not the full logs are on.
mod domain_scope;
mod drop_journal;
mod geodata;
mod geodata_scheduler;
mod geodata_v2ray;
// Phase 41: sharing the VPN over the Mobile Hotspot; its worker starts in every build and waits until
// a hotspot is on beside the VPN.
mod hotspot;
mod incident_report;
mod install_helper;
mod job_object;
mod kill_switch_hold;
// Phase 32-FIX-11 (UAT gaps G-32-2 / G-32-2b) — the startup look at what the previous install
// could not remove. Declared here for the same reason `data_adoption` above records: an undeclared
// `.rs` file is not compiled at all, so its whole test suite would report «0 tests, ok» and exit 0.
mod legacy_sweep;
mod lifecycle;
mod link_watch;
mod log_archive;
mod logging;
mod name_check;
mod net_egress;
mod net_identity;
pub mod notify;
mod own_pages;
mod own_process;
mod probe_pause;
mod probe_routes;
mod processes;
mod profile_store;
// Phase 38 (D-10): the one SYSTEM + Administrators only folder tree (updates, runtime, staging,
// secrets). Declared with its first consumer so the whole test suite is compiled.
mod protected_dir;
mod routing_policy;
mod routing_rules;
mod secret_store;
mod session_marker;
mod session_override;
mod sidecar;
pub mod ssh;
// The logon Scheduled Task behind «Запуск вместе с Windows». Windows-only by its own inner
// `#![cfg(windows)]`, so no cfg is needed here.
mod task_scheduler;
mod tls_provider;
mod tray;
mod tunnel_dns;
mod unsaved_exit;
#[cfg(windows)]
mod web_autofill;
mod window_drag;
mod window_fit;
mod window_order;

use std::sync::{Arc, Mutex};
use tauri::image::Image;
use tauri::tray::{TrayIconBuilder, TrayIconEvent};
use tauri::Emitter;
use tauri::Manager;
use tauri::RunEvent;

use commands::{begin_shutdown, kill_sidecar_from_state, AppState};

/// Basename of the "start the app minimised to tray" marker file.
///
/// Named once so the writer and the two readers below cannot drift; before D-03 C each of the
/// three re-derived the path from `current_exe()` independently.
const START_MINIMIZED_MARKER: &str = ".start_minimized";

/// Called from `main()`, before everything that reads the environment (`own_process.rs`).
pub fn settle_own_process() {
    own_process::settle();
}

/// One-time startup work that MUST happen before Tauri and WebView2 initialize.
///
/// Called from `main()`. One step: point the WebView2 profile at the app's data root.
///
/// It sits in `main()` rather than in the Tauri `.setup()` hook because WebView2 reads the
/// variable ONCE, at startup, and immediately opens and locks the directory it is given.
///
/// The profile is the app's whole browser-side storage — feature toggles, failover exclusions,
/// language, theme, tab memory. It is resolved through the shared helper rather than re-derived
/// here so it can never disagree with where the rest of the data lives; its failure mode is not
/// an error dialog but AMNESIA, the app quietly forgetting every setting the user chose.
///
/// NO MIGRATION RUNS *HERE*, AND THE PROHIBITION THIS COMMENT USED TO CARRY HAS BEEN NARROWED.
///
/// It used to say, flatly, that there was no data migration in this application and that an
/// adoption pass must not be reintroduced. That was correct while the data root WAS the install
/// directory: the data was already where the application looked for it, so there was nothing to
/// adopt from. Phase 32 moved the root to `%LOCALAPPDATA%\TrustTunnel Client Pro` (D-05) — the
/// condition the prohibition was written against — and reintroduced the adoption it serves (D-07).
/// It runs from `.setup()`, about twenty lines below in this file, not from here.
///
/// WHAT IS STILL FORBIDDEN, AND IT IS THE HALF THAT ACTUALLY BIT. A migration that copies
/// `configs.json` as a blob, without rewriting the absolute paths inside it, is what broke every
/// connect on a real Windows install. `data_adoption` does not do that: it rewrites the manifest onto
/// the new root entry by entry. Read that module's own comment before changing anything about the
/// adoption — it carries the conditions under which one is legitimate, and this comment is not a
/// second copy of them.
///
/// WHAT BELONGS HERE IS STILL ONLY THE ONE STEP. This function points WebView2 at the data root
/// and does nothing else, because WebView2 reads the variable once and immediately opens and locks
/// the directory it is given. Copying anything from here would race the profile it is about to
/// open.
pub fn init_data_root_early() {
    let webview_data = ssh::user_data_dir().join("webview_data");
    std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", &webview_data);
}

/// G-03.1-10: `Some(exit code)` when `main()` was started as the one-shot Ctrl+C helper
/// (`console_ctrl::HELPER_ARG`); `None` for every normal launch. Arguments are read lossily so a
/// launch with a non-UTF-8 argument can never panic here.
pub fn ctrl_c_helper_exit_code() -> Option<i32> {
    console_ctrl::helper_exit_code_from_args(
        std::env::args_os().map(|a| a.to_string_lossy().into_owned()),
    )
}

/// D-09: `Some(exit code)` when `main()` was started as one of the installer's one-shot helpers
/// (`install_helper::STOP_ARG`, `ERASE_ARG` or `RESTORE_SHARING_ARG`); `None` for every normal
/// launch. Arguments are read lossily so a non-UTF-8 argument can never panic here.
pub fn install_helper_exit_code() -> Option<i32> {
    install_helper::helper_exit_code_from_args(
        std::env::args_os().map(|a| a.to_string_lossy().into_owned()),
    )
}

#[tauri::command]
fn set_start_minimized(enabled: bool) -> Result<(), String> {
    // Resolved through the SHARED helper, not from `current_exe()` here. The writer, the Tauri
    // reader and the window-reveal decision in `.setup()` must be three uses of one answer: this
    // command reports success through a `Result` the front end shows, so a third independent
    // lookup would let the switch claim a state the next launch does not honour.
    let flag_path = ssh::user_data_dir().join(START_MINIMIZED_MARKER);
    if enabled {
        std::fs::write(&flag_path, "1").map_err(|e| e.to_string())?;
    } else {
        let _ = std::fs::remove_file(&flag_path);
    }
    Ok(())
}

#[tauri::command]
fn get_start_minimized() -> bool {
    start_minimized_requested()
}

/// Shared reader for the start-minimised marker — used by the Tauri command above and by the
/// window-reveal decision in `.setup()`. Two independent copies of this lookup are how the two
/// answers drift.
fn start_minimized_requested() -> bool {
    ssh::user_data_dir().join(START_MINIMIZED_MARKER).exists()
}

/// Marker for the one-time "the app keeps running in the tray" hint.
///
/// Sits in `ssh::user_data_dir()`, the app's data root — the same place the configs, logs and
/// dns snapshot live. Resolved through that helper rather than spelled out here, so this marker
/// follows the root wherever it goes (phase 32 moved it with the install relocation).
///
/// Scope of the guarantee: the hint is shown once and never again for as long as this directory
/// survives. An installer that wipes the data root would let it appear one more time —
/// acceptable, since the point is to stop nagging on every LAUNCH, which is what actually happened.
fn tray_hint_marker() -> std::path::PathBuf {
    ssh::user_data_dir().join("tray_hint_shown")
}

/// Has the tray hint already been shown to this user, ever?
fn tray_hint_already_shown() -> bool {
    tray_hint_marker().exists()
}

/// Record that the tray hint was shown, so it never appears again on a later launch.
fn mark_tray_hint_shown() {
    let path = tray_hint_marker();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, "1");
}

/// Phase 13 (D-04) — restore the main window from the tray and hide the notification plate.
///
/// Invoked by the plate's BODY click: show + focus the main window (reusing the EXACT tray "show"
/// path used elsewhere in this file — `get_webview_window("main").show()+set_focus()`), then hide
/// the plate so the two windows stay in step. The × close path does NOT call this (it only hides
/// the plate), so a dismiss never brings the window forward.
///
/// Phase 13 (13-09, Fix 2) — after showing the window, ALSO steer the FE to the Connection tab.
/// The plate is a CONNECTION notification, so a body-click should land the user on the Connection
/// section — not on whatever tab they were last on. We emit `navigate-to-tab` with the tab id the
/// FE App uses (`"connection"`); App listens via `useNavigateToTab` and switches the active tab.
/// The payload carries ONLY a bare tab-id string — no config content, no credentials (D-29). Emit
/// AFTER show/focus so the window is already up when the tab switch lands. The × path does NOT call
/// this, so a dismiss neither restores the window nor navigates.
#[tauri::command]
fn restore_main_window(app: tauri::AppHandle) {
    // Shared restore path (tray::restore_main_window_to_front): show + unminimize + focus. The old
    // show()+set_focus() pair left a MINIMIZED window minimized — on Windows such a window still
    // reports is_visible() == true, so nothing here noticed — and the plate click appeared to do
    // nothing but blink the taskbar button.
    tray::restore_main_window_to_front(&app);
    if let Some(p) = app.get_webview_window("notification") {
        p.hide().ok();
    }
    // Steer the FE to the Connection tab (the notification is about the connection). A bare tab-id
    // string only — no secret crosses (D-29). Emitted after the window is shown so the switch lands
    // on an already-visible window.
    app.emit("navigate-to-tab", "connection").ok();
}

/// The macro puts the whole window code into the program, so it stands in one place.
fn context() -> tauri::Context {
    tauri::generate_context!()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Install the global panic hook FIRST — before Tauri builder runs.
    // Any panic from this point on (including during Tauri init / setup)
    // is routed through log_app + the default handler. See logging.rs
    // §install_panic_hook for rationale and audit reference (M-627-01).
    logging::install_panic_hook();
    tls_provider::provider();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // Second instance launched — bring the existing window to the user. Shared restore
            // path: show + unminimize + focus. Launching the app again while it sat minimized must
            // produce a window on screen, not a second no-op (a minimized Windows window reports
            // is_visible() == true, so a bare show() is a no-op for it).
            tray::restore_main_window_to_front(app);
            // Check if second instance was launched with a deep-link URL
            if let Some(url) = args.iter().find(|a| a.starts_with("trusttunnel://") || a.starts_with("tt://")) {
                app.emit("deep-link-url", serde_json::json!({ "url": url })).ok();
            }
        }))
        .plugin(own_pages::guard())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_window_state::Builder::new()
            .with_state_flags(
                tauri_plugin_window_state::StateFlags::SIZE
                | tauri_plugin_window_state::StateFlags::POSITION
                | tauri_plugin_window_state::StateFlags::MAXIMIZED
                | tauri_plugin_window_state::StateFlags::FULLSCREEN
            )
            // tray-menu — auto-sized popup, сохранять его size/position
            // нельзя: persisted state переопределяет tauri.conf.json
            // при следующем запуске (объясняет «работает только после
            // полного uninstall» — window-state.json хранит stale
            // размеры от предыдущей установки).
            //
            // notification — Phase 13 desktop-notification plate. Built at runtime in
            // .setup() (NOT from tauri.conf.json) and repositioned bottom-right of the
            // work area on every fire, so persisting its size/position would restore stale
            // geometry that fights the runtime placement — deny it for the same reason.
            .with_denylist(&["tray-menu", "notification"])
            .build())
        .plugin(tauri_plugin_notification::init())
        .manage(AppState {
            sidecar_child: Arc::new(Mutex::new(None)),
            disconnecting: Arc::new(Mutex::new(false)),
            // Phase 1 — single source of truth for VPN status (D-01). Starts Disconnected.
            vpn_status: Arc::new(Mutex::new(commands::vpn::VpnStatus::Disconnected)),
            // Phase 1 — last error detail persisted alongside vpn_status
            // so a late-mounting window can restore the reason, not just the status.
            last_error: Arc::new(Mutex::new(None)),
            tray_notified: Arc::new(Mutex::new(false)),
            config_path: Arc::new(Mutex::new(None)),
            pending_error_config_name: Arc::new(Mutex::new(None)),
            log_level: Arc::new(Mutex::new("info".to_string())),
            locale: Arc::new(Mutex::new("ru".to_string())),
            // Phase 17: benchmark cancel channel (None = no benchmark running)
            benchmark_cancel_tx: Arc::new(tokio::sync::Mutex::new(None)),
            // 3.3 R-SERIAL — the lifecycle-command serializer mutex (starts unlocked). Held for the
            // whole body of vpn_connect / vpn_disconnect + the tray twins so a connect cannot
            // interleave with an in-flight teardown (F13/F14).
            lifecycle_flow: Arc::new(tokio::sync::Mutex::new(())),
            // Phase 17 UAT 2026-05-20: MTProto install cancel flag (false = no install running / not cancelled)
            mtproto_install_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            camouflage_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            relay_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            // Phase 2 — connection generation (stale-actor guard). Starts at 0;
            // each connect/disconnect bumps it so a stale connect-timeout watchdog aborts.
            connection_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            // Phase 2 — single-supervisor guard (CR-02). Starts false; the reconnect
            // supervisor sets it while live so the Terminated arm cannot spawn a second.
            reconnect_in_progress: Arc::default(),
            // Phase 2 Plan 09 (UAT Gap #2) — per-attempt pre-flight connectivity result.
            // Starts false; vpn_connect sets it on every attempt before spawning so the
            // sidecar Terminated arm can classify a never-connected exit (no-internet vs
            // sidecar-exit). The pre-flight is warning-only and never blocks connecting.
            last_preflight_offline: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            // T-31 — durable user-disconnect intent. Starts false; set true by
            // vpn_disconnect and cleared by the next vpn_connect, so a user disconnect
            // wins over an in-flight auto-reconnect (no flip back to Connected).
            user_disconnect_requested: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            // Phase 40 (D-09, K4) — the Kill Switch block is held after a give-up. Starts false;
            // `commands::vpn::set_held` is the only writer.
            held: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            // G-03.1-7 — generation-keyed count of core restarts after a WinTUN adapter failure.
            // `(0, 0)`: nothing used; the sidecar reader task's Terminated arm is the only writer.
            adapter_retry_ledger: Arc::new(Mutex::new((0, 0))),
            // Phase 13 (D-06) — master notifications gate mirror. Starts `true` (the D-06
            // locked default) so the Rust firing gate is correct BEFORE the FE's startup
            // mirror push lands — a safe pre-seed that silences nothing the user did not
            // silence. The FE overwrites it via set_notifications_enabled on toggle AND
            // once at startup; notify::maybe_fire reads THIS mirror (never localStorage,
            // which is not shared across webview windows — Pitfall 5) so the gate holds
            // with the main window closed to tray.
            notifications_enabled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            // Phase 13 (Pitfall 2) — pending connect origin the next Connected consumes.
            // Starts Manual; the FE sets it to AutoSwitch / AutoConnectLaunch right before
            // an auto action, and notify::maybe_fire resets it back to Manual after the
            // connected so it marks only the one intended auto action.
            pending_connect_origin: Arc::new(Mutex::new(notify::ConnectOrigin::Manual)),
            // Phase 13 (BL-01/WR-01) — a compound switch/reconnect teardown is in flight.
            // Starts false; the FE raises it before switchTo/handleReconnect's teardown-
            // disconnect so notify::maybe_fire suppresses the intermediate «Отключено», and
            // both the FE and maybe_fire clear it on the destination terminal outcome.
            switch_or_reconnect_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            // F17 (14-UAT round 2) — the FE mirrors its whole-switch-window isSwitching here so
            // maybe_fire (and, via the FE ref, the disconnect snackbars) stay silent across a
            // seamless switch+revert. Starts false; the FE owns its lifecycle (never cleared Rust-side).
            seamless_switch_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            // Part B (cancel notification) — the FE-raised user-cancel intent the next terminal
            // Disconnected consumes to fire «Подключение отменено» instead of «Отключено». Starts
            // false; the FE raises it via set_pending_cancel(true) when handleUserCancel aborts an
            // in-flight connect, and notify::maybe_fire reads + consumes it on the Disconnected edge.
            pending_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            // FAB-R4 (review of Phase 14) — the connection_generation stamped when a
            // config switch is authorized (the isSwitch:true edge of
            // set_switch_or_reconnect_pending). u64::MAX = "no switch authorized"; lets
            // vpn_connect tell the switch's OWN teardown advance from a genuine tray disconnect
            // in the teardown→connect gap so an explicit «Отключить» is not erased. Starts at the
            // no-switch sentinel.
            switch_authorized_generation: Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
            // Phase 13 (13-05) — staged pending plate for the pull-model redelivery. None until
            // the first fire; maybe_fire stages the latest {kind, config_name} before its emit and
            // the plate pull-and-clears it once its listener attaches, so a fire that beat the
            // plate's mount is redelivered instead of leaving an empty black window (UAT test-1).
            pending_plate: Arc::new(Mutex::new(None)),
            // Phase 13 (13-06) — the plate's effective theme mirror. Starts "dark" (the :root token
            // fallback) so the plate looks correct BEFORE the FE's startup mirror push lands. useTheme
            // pushes the effective "dark"/"light" via set_plate_theme on change AND once at startup;
            // notify::maybe_fire includes it in the emitted payload so the plate applies the right
            // data-theme (its own webview has an empty localStorage — Pitfall 5).
            plate_theme: Arc::new(Mutex::new("dark".to_string())),
            // Phase 13 (13-07) — the plate's UI language mirror. Starts "ru" (the app's primary
            // language, matching the previously-hardcoded copy) so the plate is correct BEFORE the
            // FE's startup mirror push lands. useLanguage pushes "ru"/"en" via set_plate_language on
            // change AND once at startup; notify::maybe_fire includes it in the payload so the plate
            // picks the right-language copy (its own webview has an empty localStorage — Pitfall 5).
            plate_language: Arc::new(Mutex::new("ru".to_string())),
            // E-11 / E-12: overrides and facts of the live session; no override until a walk or a
            // save-and-reconnect asks for one.
            session_context: Arc::new(Mutex::new(session_override::SessionContext::default())),
            reconnect_same_server_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
        .manage(Arc::new(geodata_v2ray::GeoDataState::new()))
        .manage(unsaved_exit::UnsavedExitState::new())
        .manage(ssh::SshPool::new())
        .setup(|app| {
            // FIRST, before everything else in this closure. Phase 32-04 (D-07): adopt a legacy
            // data root that this install no longer reads.
            //
            // The bug it fixes (research finding F2): the installer's directory page is present, so
            // `$INSTDIR` is user-editable. Anyone who chose a custom directory has their servers,
            // credentials and known hosts in that folder, and after 32-01 named the data root
            // `%LOCALAPPDATA%\TrustTunnel Client Pro` the application looks there — empty — and
            // their data is silently orphaned. Nothing reports it; the app simply looks new.
            //
            // INLINE AND AWAITED, deliberately, and the opposite choice from the detached
            // registration spawn further down this file. The project's standing rule is that data
            // must be correct UNDER the loader and must never pop in afterwards; a detached
            // adoption would let the window render a server list that the adoption then rewrites,
            // which is the same class of defect as the one being repaired. It is also why this call
            // sits ahead of every sweep below rather than beside them: `reconcile_autostart_on_startup`
            // reads `app_settings.json`, `dns_guard` reads `dns_snapshot.json` and the window-reveal
            // decision reads the `.start_minimized` marker — all three are files adoption may be
            // about to bring over, and a reader that runs first reads the empty folder.
            //
            // Ahead of `init_logging()` too, for the same reason: the `.enable_logs` flag is one of
            // the adopted files, so a user who had file logging on keeps it on from this launch
            // rather than the next. The cost is that this one run's adoption summary does not reach
            // `app.log` — which is exactly why the adoption marker file carries the summary as its
            // own content (30.1-REGRESSION.md Repair 7: the previous summary line was unreachable
            // for precisely this reason, so «it logged nothing» proved nothing).
            //
            // ORDERING NOTE, and it is why the module carries its own lock: `single_instance` ends an
            // ordinary second launch before this closure runs, but not every one. Its lock belongs to
            // one Windows session, so a process launched in another one goes on, and so does one
            // launched while the previous copy finishes its exit. That is OPEN-5. The marker gate
            // alone cannot serialise it (both processes can read the marker absent in the same
            // instant), so `data_adoption` takes an exclusive create-new lock file around the whole
            // operation. Do not "simplify" that away on the grounds that single-instance exists.
            //
            // ONE EXCEPTION, added by plan 32-08 under the `no-fork` decision: when there
            // is genuinely something to migrate, the user has not been asked yet — and with no
            // forked installer page, the only surface that can ask is this window (D-09, drawn by
            // `MigrationOfferGate.tsx`). So the probe below withholds the adoption for exactly that
            // case and the window resolves it through `resolve_migration_offer`, which calls this
            // same entry point. Every other case — already adopted, same folder, nothing found,
            // nothing to take, a refusal already on file — has no question to ask, so it still
            // runs right here, ahead of every reader listed above, unchanged.
            //
            // Withholding is the safe half of the trade: a launch where the window never opens
            // adopts nothing and asks again next time, whereas adopting first and asking after
            // would be asking permission for something already done.
            //
            // The answer is READ ONCE, into this binding, because two statements now depend on it:
            // the adoption itself and the leftover report below. Asking the question twice would
            // be two lookups of one fact that can disagree — which is what the comments a few lines
            // up say about `.start_minimized`, and this pair is worse, because the second lookup
            // happens after the window may already have resolved the offer.
            let adoption_withheld = data_adoption::first_launch_offer_pending();
            if adoption_withheld {
                logging::log_app(
                    "info",
                    "[adoption] a legacy install was found elsewhere - waiting for the user's answer",
                );
                eprintln!("[adoption] a legacy install was found elsewhere - waiting for the user's answer");
            } else {
                data_adoption::run_first_launch_adoption();
            }

            // D-24 / E-11: full logs are on by default, but only on a NEW install. Turned off and
            // never turned on look the same on disk (no `.enable_logs`), so an update must not
            // guess: only a data root with no trace of earlier use counts as new, and every launch
            // that decides records it, so a user who later turns logs off is never switched on
            // again. It runs after the adoption block (the migration offer may bring the user's
            // own `.enable_logs`, hence `adoption_withheld`) and before `init_logging`, which reads
            // the flag, and before the always-on writers below create `logs/`, which would make
            // every root look used.
            logging::apply_log_default(&ssh::user_data_dir(), adoption_withheld);

            // Initialize file logging (if enabled via flag file)
            logging::init_logging();
            // D-21: report a session that was live when the last run died. Right after the log is
            // open and before the sweeps below, so the line describes the previous run and not this one.
            session_marker::report_previous_session();
            // Initialize activity log (always active, fire-and-forget from UI)
            commands::activity_log::init_activity_log();
            // D-24: the drop journal is always on, unlike `init_logging` above. A drop on a default
            // install (full logs off) must still leave a short, redacted record behind.
            drop_journal::init();

            // Phase 32-FIX-11 (UAT gaps G-32-2 / G-32-2b) — say what the last install could not
            // remove, and what of it is still sitting in the data folder.
            //
            // WHY HERE AND NOT WITH THE ADOPTION ABOVE. Two constraints meet at this line and only
            // this position satisfies both. It must come AFTER the adoption, because the adoption
            // reads and copies out of the legacy folder and a report that ran first would describe
            // a folder somebody is still reasoning about. And it must come after `init_logging()`,
            // because the whole point of this pass is to reach `app.log` — the adoption's own
            // summary is unreachable there for exactly the reason stated twenty lines above, which
            // is why that one carries its summary in a marker file instead. A pass whose only
            // output went nowhere would be the failure it exists to repair, one level up.
            //
            // GATED ON THE SAME ANSWER, READ FROM THE SAME BINDING. When the migration offer is
            // outstanding the adoption is withheld pending the user's reply, and the report is
            // withheld with it: until he answers, what is in the legacy folder is a question and
            // not a leftover, and telling him those files are safe to delete while asking whether
            // to copy them out is two pieces of advice that contradict each other.
            //
            // IT CANNOT DELAY THE WINDOW AND IT CANNOT FAIL THE START. Six `metadata()` calls, at
            // most six file removals, one `exists()` and at most one small file read, so it is
            // inline like the sweeps below it rather than detached. Nothing it does was asked for
            // by anybody, so nothing it fails at may interrupt anybody: every failure inside it is
            // a line in `app.log`, never a dialog and never an abort — a busy file is retried at
            // the next launch. That is deliberately the opposite of the migration failure screen,
            // and the difference is what is at stake — a failed migration is the user's data not
            // arriving, while a failed removal is 25 MB of dead bytes staying put.
            //
            // IT REMOVES ONLY THE SIX LISTED NAMES. Owner decision 2026-09-23 (WIN-25, D-21)
            // replaced the earlier `report-only` one: the closed list of the previous version's
            // binaries is deleted from the data folder, never the running program or its core,
            // and nothing at all when the program's own folder is unknown. The module's header
            // carries the reasoning and a test reads its source to keep it true.
            if !adoption_withheld {
                legacy_sweep::run_startup_report();
            }

            // Phase 32-FIX-15 (UAT gap G-32-3, owner decision D32-16 `route-record`) — write down,
            // beside our own binaries, WHICH folder this installation keeps the user's data in.
            //
            // WHY THE APPLICATION IS THE ONE THAT KNOWS. The data folder is under the profile of
            // whichever account approved THIS program's elevation prompt. The uninstaller asks for
            // the same rights and gets its own answer to «my profile», which under
            // over-the-shoulder UAC need not be the same account — and Windows will not tell an
            // elevated process which account owns another elevated process's data. So the side
            // that knows records the fact and the side that needs it reads the note back, and the
            // reader refuses on any mismatch with its OWN profile. No identity is recovered
            // anywhere, which is what keeps D-08 intact.
            //
            // WHY HERE. After `init_logging()` for the reason the leftover report above states —
            // a failure has to be visible in `app.log` — and beside that report because both are
            // startup facts about the same two folders. It must also come after the adoption:
            // until the user has answered the migration offer, which folder holds his data is a
            // question and not a fact, and recording an answer to it would be recording a guess.
            // It is NOT gated on `adoption_withheld` though, and that difference is deliberate:
            // the leftover report gives ADVICE about the legacy folder, while this only writes
            // down where `ssh::user_data_dir()` already points, which is true either way.
            //
            // IT CANNOT FAIL THE START. One `fs::write` of one line; every failure is a line in
            // `app.log`. Losing the note costs a later refusal in the uninstaller, which is the
            // safe direction (T-32-60).
            lifecycle::record_data_root_on_startup();

            // FIX-A (RC-2): crash-sweep. If the previous session hard-died without
            // restoring system DNS, the machine is still pointing at the dead tunnel
            // resolver (long-lived HTTPS clients get 403 until restart). Restore the snapshot now.
            dns_guard::sweep_stale_dns_on_startup();

            // Phase 41: the sharing of the VPN over the Windows hotspot, in every build. Right after
            // the DNS sweep and before the window exists; its own startup sweep (the restore record)
            // must not run after a connect. Until a hotspot is on beside the VPN it only waits.
            hotspot::start(app.handle().clone());

            // A crash in the middle of a credentials rewrite leaves its temp file, which can hold
            // a pending legacy SSH password in plain text. Swept here, after the adoption and
            // before the window exists, so no rewrite of this process can be in flight.
            commands::ssh_commands::sweep_stale_credentials_temps();

            // SEC-07 (E-01, E-05): move the plain-text VPN password of every saved profile into the
            // protected store before anything can connect, i.e. before the sweeps below and before
            // the window, the tray and the configs watcher exist. A folder that cannot be made safe
            // skips the move: the profiles keep their password in the file and keep connecting, and
            // the D-05 warning tells the user.
            match protected_dir::ensure(protected_dir::Area::Secrets) {
                Ok(_) => {
                    // WR-02: a saved connection kept under another file name gets a profile name
                    // first, so the absorb below moves its password. Runs before the window, the
                    // tray and the watcher exist, so no other manifest writer is active. One fixed
                    // line on failure: no path and no name (D-29).
                    if commands::manifest::move_tracked_profiles_into_root() != 0 {
                        eprintln!("[secrets] saved connection move incomplete");
                    }
                    // SEC-BIND-01: this also binds the passwords an earlier build stored to the
                    // endpoint each profile names now, before anything can ask for one.
                    profile_store::absorb_all_profiles();
                    // E-03 / E-19: secrets of profiles removed outside the app. Runs after the
                    // absorb so every live profile already owns its entry; it does nothing while
                    // the first-launch adoption offer is pending. One fixed line on failure:
                    // no path and no detail (D-29).
                    if profile_store::sweep_orphan_vpn_secrets().is_err() {
                        eprintln!("[secrets] orphan password sweep skipped");
                    }
                    // SEC-07 (D-02): the saved SSH passwords and SSH keys leave Credential
                    // Manager for the same store. Runs after the VPN move and before anything can
                    // connect; a failed entry stays where it is and sets the same D-05 warning.
                    commands::ssh_commands::migrate_legacy_ssh_secrets();
                    // SEC-BIND-01: the pinned keys those SSH passwords rely on.
                    ssh::take_over_pins();
                }
                Err(_) => secret_store::note_migration_failure(
                    secret_store::MigrationKind::Vpn,
                    "PROTECTED_DIR_UNSAFE",
                ),
            }

            // Egress guard: drop leftover throwaway connect-override copies from previous sessions.
            // Their only reader (that session's sidecar) is long gone, and they carry the endpoint
            // password, so nothing should outlive the session that wrote it.
            net_egress::sweep_stale_overrides();

            // D-11: update runs are staged in the protected folder now; this only clears the
            // `tt_update_*` folders 3.2.0 left in the OS temp folder (detached, see its doc).
            commands::updater::sweep_legacy_temp_update_dirs();

            // T-44: the same argument, one directory over. Builds shipped BEFORE the phase-25
            // cleanup left their «Скачать конфиг» exports — password-bearing — in the OS temp dir,
            // and those never self-heal under a login the user does not download again. Detached
            // thread, unlike the sweeps above, because this one enumerates %TEMP% (see
            // `spawn_stale_staged_config_sweep`); it must not sit in front of the window.
            commands::config::spawn_stale_staged_config_sweep();

            // Phase 32: clear the state the abandoned Run-value autostart left behind — the dead
            // Run values AND the startup-approval entries, for both of Pro's historical names.
            // Unconditional on purpose: a cheap «does it exist?» gate is exactly why legacy
            // installs never received earlier fixes. Runs before the reconcile below so the log
            // reads in the order things happened: clear the dead state, then reconcile the live one.
            autostart::clear_dead_autostart_registry();

            // …and the one machine-wide logon task the builds before the per-user split wrote.
            // It sits in the scheduler's ROOT, outside the per-user folder, so the Settings
            // switch can no longer see it: a user who turns autostart OFF would still be started
            // at every logon, with highest privileges, by a registration no surface mentions.
            // Same unconditional shape and the same reason as the line above.
            autostart::clear_legacy_global_logon_task();

            // Owner bug 2026-08-26: an installer run (upgrade / uninstall-first reinstall) deletes
            // the OS-level autostart registration, silently undoing the user's «Запуск вместе с
            // системой» choice. The choice persists in app_settings.json; put the registration back
            // when it was wiped while that choice says ON. Since phase 32 the registration is a
            // logon Scheduled Task rather than an HKCU Run value — the Run value could never start
            // an app whose manifest demands elevation (see autostart.rs). One file read plus one
            // scheduler lookup, so it still runs inline like the sweeps above.
            autostart::reconcile_autostart_on_startup();

            // Show window unless the start-minimised marker exists in the per-user data root.
            if let Some(window) = app.get_webview_window("main") {
                // Force decorations off (window-state plugin may restore old value)
                window.set_decorations(false).ok();
                #[cfg(windows)]
                web_autofill::turn_off(&window);

                // D-03 C: reads through the SHARED helper rather than re-deriving the path from
                // `current_exe()`. The third copy of this lookup is how the Settings switch and
                // the actual reveal decision would come to disagree.
                let start_minimized = start_minimized_requested();
                if !start_minimized {
                    // Same shared restore path as every other reveal route, so a launch can never
                    // produce a window that is "shown" but minimized (the window-state plugin does
                    // not persist MINIMIZED today, but nothing here should depend on that).
                    tray::restore_main_window_to_front(app.handle());
                }
            }

            // Open devtools in release builds
            #[cfg(feature = "devtools")]
            if let Some(window) = app.get_webview_window("main") {
                window.open_devtools();
            }

            // Build native tray context menu (OS-standard popup).
            let tray_menu = tray::build_tray_menu(app.handle(), "disconnected")?;

            // Load disconnected tray icon (red) as initial state
            let initial_icon = tray::load_tray_icon("disconnected", tray::detect_windows_system_theme());

            // Create tray icon with ID so we can update it later.
            //
            // Native Windows context menu через `.menu(&tray_menu)` —
            // рендерится OS, выглядит как standard system popup. Left
            // click оставляем для toggle main window (custom); right
            // click показывает native menu автоматически.
            TrayIconBuilder::with_id("main-tray")
                .icon(initial_icon)
                .tooltip("TrustTunnel Pro — Отключен")
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| {
                    match event.id().as_ref() {
                        // Shared restore path — show + unminimize + focus (see
                        // tray::restore_main_window_to_front): «Показать» must always land a
                        // window the user can actually see, never a still-minimized one.
                        "show" => tray::restore_main_window_to_front(app),
                        "connect" => {
                            tray::tray_vpn_connect(app.clone());
                        }
                        "disconnect" => {
                            tray::tray_vpn_disconnect(app.clone());
                        }
                        // Asks the window first when an edit needs an answer (D-16).
                        "quit" => unsaved_exit::request_quit(app),
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    // Left click Up → toggle the main window (Telegram-style): the
                    // window the user was in last → hide to the tray; hidden,
                    // minimized or left behind other windows → bring to the front.
                    // The focus cannot tell, because the click itself takes it off
                    // the window. See tray::decide_tray_click.
                    //
                    // Right click — native menu показывается OS автоматом
                    // (потому что `.menu(&tray_menu)` задано выше).
                    // Никакого custom handler не нужен.
                    if let TrayIconEvent::Click {
                        button: tauri::tray::MouseButton::Left,
                        button_state: tauri::tray::MouseButtonState::Up,
                        ..
                    } = event
                    {
                        if let Some(w) = tray.app_handle().get_webview_window("main") {
                            // A MINIMIZED Windows window still reports is_visible() == true, so
                            // visibility alone cannot tell "on screen" from "minimized" — the
                            // decision needs both flags, and the stacking order besides.
                            // tray::decide_tray_click owns it.
                            //
                            // unwrap_or fallbacks: if a flag cannot be read, treat the window as
                            // hidden and not minimized → restore. Showing a window the user asked
                            // for is the safe failure; hiding one they wanted to see is not.
                            let visible = w.is_visible().unwrap_or(false);
                            let minimized = w.is_minimized().unwrap_or(false);
                            let used_last = window_order::main_window_was_used_last(&w);
                            match tray::decide_tray_click(visible, minimized, used_last) {
                                tray::TrayClick::HideToTray => {
                                    let _ = w.hide();
                                }
                                tray::TrayClick::RestoreToFront => {
                                    tray::restore_main_window_to_front(tray.app_handle())
                                }
                            }
                        }
                    }
                })
                .build(app)?;

            // Set window icon (taskbar)
            if let Some(w) = app.get_webview_window("main") {
                let icon = Image::from_bytes(include_bytes!("../icons/icon.png"))
                    .expect("Failed to load window icon");
                w.set_icon(icon).ok();
            }

            // Phase 13 — build the desktop connection-notification plate window ONCE, hidden.
            // It is shown/hidden (never rebuilt) per VPN status change by notify::maybe_fire,
            // which repositions it bottom-right of the work area first. Flags (Research Pattern 1):
            //   - decorations(false)   — frameless plate (no titlebar/border)
            //   - transparent(false)   — OPAQUE: transparent Win11 windows render black in dark
            //                            theme (#13859, the bug that killed the custom tray-menu)
            //   - always_on_top(true)  — floats over other windows like an OS toast
            //   - skip_taskbar(true)   — never in the taskbar / Alt+Tab
            //   - focused(false), focusable(false) — do NOT steal focus on show. The first holds for the
            //     creation only; every later show() looks at the second (tao from 0.38.1 on). A click on
            //     the plate works all the same.
            //   - resizable(false), shadow(false), visible(false) — fixed, built hidden
            //   - inner_size(360, 68)  — sized to the Storybook design's content height (360×67 for a
            //     2-line title+body; +1 so the 1px border is not clipped) so the plate FILLS the window
            //     with no «подложка». The plate content top-aligns (items-start); a rare 3-line wrap
            //     (a very long config name) is the only case that would clip — acceptable vs a taller
            //     window that would show empty space under short 2-line plates.
            // Build failures must not abort startup (the plate is non-critical), so log-and-continue.
            match tauri::WebviewWindowBuilder::new(
                app,
                "notification",
                tauri::WebviewUrl::App("notification.html".into()),
            )
            .decorations(false)
            .transparent(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .focused(false)
            .focusable(false)
            .resizable(false)
            .shadow(false)
            .visible(false)
            .inner_size(360.0, 68.0)
            .build()
            {
                Ok(notification_win) => {
                    // 13-06 (UAT round-2 defect 2 — the "black square"): the plate is OPAQUE
                    // (transparent(false) — a transparent Win11 dark window renders black, #13859, an
                    // OS won't-fix), so ConnectionToast's CSS rounding/border/shadow are invisible
                    // against the same-coloured opaque window body and the plate reads as a hard
                    // rectangle. Give the WINDOW itself native Win11 rounded corners via DWM
                    // (DwmSetWindowAttribute / DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND) instead of
                    // enabling transparency — this rounds the opaque window without hitting #13859.
                    // Reuses the existing `tray::apply_win11_rounded_corners` helper (the same
                    // #13859-era DWM rounding shim, previously dead-code), which is best-effort
                    // (log-and-continue: a failed DWM call leaves square corners but never aborts
                    // startup — rounded corners are purely cosmetic). Windows-only (the app is
                    // Windows-only); the non-Windows stub is a no-op.
                    tray::apply_win11_rounded_corners(&notification_win);
                }
                Err(e) => {
                    eprintln!("[notify] failed to build notification plate window: {e}");
                }
            }

            // Phase 13 (D-06 / §C) — master notifications gate SEED ORDER.
            //
            // The gate mirror (`AppState.notifications_enabled`) is already pre-seeded to `true`
            // (the D-06 locked default) at `.manage(AppState{…})` above — a SAFE default: it
            // silences nothing the user did not silence, so a fire before the FE mirror lands is
            // correct-by-default. The LIVE value comes from the FE: `useAppSettings` reads
            // `tt_notifications_enabled` and pushes it once on mount via `set_notifications_enabled`
            // (Task 2). We deliberately do NOT read localStorage here in Rust — it lives only in the
            // main webview and is not reachable from the backend (Pitfall 5); the FE mirror push is
            // the single source that reconciles the pre-seed to the persisted value. Seed order is
            // therefore: (1) AppState default `true` (compile-time), (2) FE startup mirror push
            // (runtime, right after the main webview mounts) — so the only window where the gate
            // could differ from the persisted value is the sub-second before the FE mounts, during
            // which no VPN transition has fired yet.

            // Start connectivity monitor — reads the single vpn_status owner (D-01)
            let vpn_status_for_monitor = Arc::clone(&app.state::<AppState>().vpn_status);
            connectivity::start_monitor(app.handle().clone(), vpn_status_for_monitor);

            // Start geodata file watcher
            let geodata_state = app.state::<Arc<geodata_v2ray::GeoDataState>>().inner().clone();
            geodata_v2ray::start_geodata_watcher(app.handle().clone(), geodata_state);

            // Phase 23 (D-10/D-11) — start the window-independent geodata update loop. It replaces
            // the 30-minute `setInterval` that lived inside a React component and therefore only
            // ran while the Routing tab was mounted. A SECOND clone of the managed Arc is taken
            // here because the first one was moved into the watcher above.
            let geodata_state_for_scheduler =
                app.state::<Arc<geodata_v2ray::GeoDataState>>().inner().clone();
            let vpn_status_for_geodata = Arc::clone(&app.state::<AppState>().vpn_status);
            let config_path_for_geodata = Arc::clone(&app.state::<AppState>().config_path);
            // CR-01: the scheduler's re-resolve writes the SAME five resolved rule files the C++
            // core opens at spawn, so it must hold the same serializer the three lifecycle callers
            // (vpn_connect, the supervised respawn, the tray connect) already hold. Passing the
            // shared `lifecycle_flow` Arc is what makes the D-01 gate enforceable rather than
            // merely checked — see `geodata_scheduler::apply_if_safe`.
            let lifecycle_flow_for_geodata = Arc::clone(&app.state::<AppState>().lifecycle_flow);
            geodata_scheduler::start_geodata_scheduler(
                app.handle().clone(),
                geodata_state_for_scheduler,
                vpn_status_for_geodata,
                config_path_for_geodata,
                lifecycle_flow_for_geodata,
            );

            // Busy-flag relay. The scheduler holds no `AppHandle` on purpose (D-04 — with no handle
            // in scope it cannot grow a progress bar nobody asked for), so it cannot tell the UI
            // that a write is in flight. It only flips a process-wide flag; THIS task owns the
            // handle and turns each flip into one `geodata-busy` event.
            //
            // What it buys: the card's download button is disabled while any geodata write runs,
            // including a background one. Previously the button stayed enabled through the whole
            // background download and answered a click with GEODATA_ALREADY_UPDATING — an
            // explanation after the fact instead of a control that cannot be pressed.
            //
            // Not a D-04 breach: no notification, snackbar, badge or progress is produced. The one
            // event carries a bool and only ever disables an existing control.
            let busy_relay_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    // FAB-01: register the waiter BEFORE reading the flag. `notify_waiters()` stores
                    // no permit, so a flip that lands between the read and the next park vanishes —
                    // and if the lost flip is the `false` one, the card's button stays disabled with
                    // nothing the user can click to fix it, until the next flip up to a day later.
                    // The offline case makes this easy to hit: the cycle can fail in single-digit
                    // milliseconds, so `true` and `false` arrive almost together.
                    //
                    // Same idiom as the scheduler's wake future (`geodata_scheduler.rs`), for the
                    // same reason. Pinned + enabled so the registration happens now, not at the
                    // first poll of the await below.
                    let mut flipped = std::pin::pin!(geodata_v2ray::update_busy_notified());
                    flipped.as_mut().enable();
                    busy_relay_handle
                        .emit("geodata-busy", geodata_v2ray::is_update_in_flight())
                        .ok();
                    flipped.await;
                }
            });

            // SOCKS5 client mode was removed — the app is TUN-only. Convert any legacy on-disk
            // config that still declares `[listener.socks]` to a full-tunnel `[listener.tun]`
            // now, at startup: BEFORE the fs-watcher below (so the list loads normalized) and
            // while no VPN session is live (so it never races the connectivity monitor / FAB-05
            // switch logic). Idempotent — TUN-only configs are not rewritten.
            commands::config::normalize_all_configs_to_tun();

            // IN-31: watch the config data dir so the «Подключение» list refreshes the instant a
            // config .toml is added/removed on disk (e.g. deleted in the file manager).
            commands::manifest::start_configs_watcher(app.handle().clone());

            // Deep-link URL protocol wiring (C-22 / D-14). A clicked tt:// /
            // trusttunnel:// link must reach the app no matter HOW it arrives.
            // Three arrival channels all funnel into ONE `deep-link-url` event so
            // the frontend needs only a single listener:
            //   (a) single-instance arg — a second launch with a tt:// arg already
            //       emits `deep-link-url` (see plugin handler ~L64-67 above);
            //   (b) protocol-handler launcher — writes `.pending_deeplink` next to
            //       the exe (protocol.rs:40-48), drained by `poll_pending_deeplink`
            //       on the frontend and at startup here;
            //   (c) cold start launched BY the link — the file is written before
            //       the window mounts, so we drain it here at startup too.
            //
            // (1) Register the HKCU-only scheme DIRECTLY on the app exe (no admin / no UAC).
            //     A clicked tt:// link then prompts «Открыть TrustTunnel Client Pro?», NOT
            //     «Открыть Windows PowerShell?» (06-uat — the old powershell handler read as
            //     malware). Always overwrites so legacy installs migrate off the powershell
            //     command. Fire-and-forget + best-effort: a registration failure must NEVER
            //     block startup.
            std::thread::spawn(|| {
                let _ = commands::protocol::register_url_protocols();
            });
            // (2) Cold start launched BY the link: the URL is in OUR argv (the direct-exe
            //     handler passed "%1"). Stage it in .pending_deeplink so the frontend's
            //     startup poll (useDeepLinkImport channel 2) drains it once its listener is
            //     attached — avoiding the emit-before-listener race. Warm start (an already-
            //     running instance) is handled by the single-instance handler (~L64), which
            //     emits `deep-link-url` directly. The URL is untrusted external input — it is
            //     only carried to the frontend; it is NOT decoded/validated until the user
            //     clicks «Импортировать» (decode_deeplink, the trusted boundary). Never
            //     logged (D-29).
            let _ = commands::protocol::capture_cold_start_deeplink();

            // Listen for vpn-status events to update tray icon color
            use tauri::Listener;
            let app_handle = app.handle().clone();
            app.listen_any("vpn-status", move |event| {
                if let Ok(payload) = serde_json::from_str::<serde_json::Value>(event.payload()) {
                    if let Some(status) = payload.get("status").and_then(|s| s.as_str()) {
                        tray::update_tray_icon(&app_handle, status);
                    }
                }
            });

            // Listen for language changes from frontend to rebuild tray menu
            let app_handle2 = app.handle().clone();
            app.listen_any("update-tray-language", move |event| {
                if let Ok(payload) = serde_json::from_str::<serde_json::Value>(event.payload()) {
                    if let Some(lang) = payload.get("language").and_then(|l| l.as_str()) {
                        if let Some(state) = app_handle2.try_state::<AppState>() {
                            if let Ok(mut locale) = state.locale.lock() {
                                *locale = lang.to_string();
                            }
                        }
                        // Rebuild tray menu with new language, current status.
                        // Reads the single vpn_status owner (D-01).
                        use commands::vpn::VpnStatus;
                        let status = app_handle2.try_state::<AppState>()
                            .map(|s| {
                                let status = s.vpn_status.lock().map(|g| *g).unwrap_or(VpnStatus::Disconnected);
                                match status {
                                    VpnStatus::Connected => "connected",
                                    VpnStatus::Connecting => "connecting",
                                    // 3.4 R-DCT: teardown-in-progress is now a real wire status.
                                    VpnStatus::Disconnecting => "disconnecting",
                                    VpnStatus::Error => "error",
                                    // 02-20 status-UX split: a language change mid-recovery
                                    // or mid-reconnect must keep the TRUE state's icon/menu,
                                    // not collapse to "disconnected" nor merge the two. Each
                                    // maps to its OWN canonical string tray.rs
                                    // (status_bucket/build_tray_menu/update_tray_icon)
                                    // understands. Stage 3 (02-20) gives "reconnecting" its
                                    // yellow bucket and "recovering" its red bucket.
                                    VpnStatus::Recovering => "recovering",
                                    VpnStatus::Reconnecting => "reconnecting",
                                    VpnStatus::Disconnected => "disconnected",
                                }
                            })
                            .unwrap_or("disconnected");
                        tray::update_tray_icon(&app_handle2, status);
                    }
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            // Auto-hide кастомного tray-menu окна при потере фокуса —
            // эмулируем обычное поведение OS context menu (клик вне →
            // закрыть). JS-side listener tauri://blur не всегда
            // срабатывает на Windows, поэтому ловим здесь.
            if window.label() == "tray-menu" {
                if let tauri::WindowEvent::Focused(false) = event {
                    let _ = window.hide();
                }
                // tray-menu не должен проходить через блоки ниже
                // (dblclick, CloseRequested-to-tray) — они для main window.
                return;
            }

            // Окно не разворачивается на весь экран. maximizable:false в
            // config блокирует только системную кнопку; всё остальное
            // ловим здесь: событие Resized → если окно стало
            // maximized/fullscreen — немедленно откатываем.
            if let tauri::WindowEvent::Resized(_) = event {
                if let Ok(true) = window.is_maximized() {
                    let _ = window.unmaximize();
                }
                if let Ok(true) = window.is_fullscreen() {
                    let _ = window.set_fullscreen(false);
                }
            }
            // Minimize to tray on close instead of quitting
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                window.hide().ok();
                api.prevent_close();

                // One-time hint that closing the window does NOT quit the app.
                //
                // It used to be gated on `tray_notified` alone — an in-memory flag that resets on
                // every launch, so the toast reappeared after each restart. A user who has seen it
                // once already knows; repeating it forever is nagging. The memory flag is kept as a
                // cheap short-circuit (no filesystem hit on subsequent closes in the same run), and
                // a marker file makes the "already told them" fact survive restarts.
                if let Some(state) = window.app_handle().try_state::<AppState>() {
                    let mut notified = state.tray_notified.lock().unwrap_or_else(|e| e.into_inner());
                    if !*notified {
                        *notified = true;
                        if !tray_hint_already_shown() {
                            mark_tray_hint_shown();
                            // Localized, not hardcoded Russian: an English user was shown Russian
                            // here. Same bilingual pattern the tray menu uses (tray::get_locale).
                            let app = window.app_handle();
                            let is_ru = tray::get_locale(app) == "ru";
                            use tauri_plugin_notification::NotificationExt;
                            app.notification()
                                .builder()
                                .title("TrustTunnel Pro")
                                .body(if is_ru {
                                    "Приложение свёрнуто в трей. Нажмите на иконку, чтобы открыть."
                                } else {
                                    "The app is minimized to the tray. Click the icon to reopen."
                                })
                                .show()
                                .ok();
                        }
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            window_drag::drag_window,
            // Phase 41 (D-36): what the settings show beside the switch of the sharing.
            hotspot::hotspot_share_state,
            // Phase 38 (D-05): the one warning per app start when a secret could not be moved.
            secret_store::take_secret_migration_warning,
            commands::ssh_commands::retry_ssh_secret_migration,
            // Phase 37.1 (D-24, E-01): the drop journal as the window reads it, and the mark of a
            // restart the app causes on purpose.
            drop_journal::get_recent_drops,
            drop_journal::note_planned_restart,
            drop_journal::withdraw_planned_restart,
            // Phase 37.1 (D-09, D-21, D-22): «Отчёт о сбое», built and redacted in Rust.
            incident_report::build_incident_report,
            incident_report::report_journal_targets,
            // Phase 37.1 (D-13): how much and how long the client keeps its logs.
            app_settings::get_log_retention,
            app_settings::set_log_retention,
            // Custom tray context menu (otdel'noe tray-menu window)
            tray::tray_menu_action,
            // Phase 37 (D-16, D-17): the window hands over its unsaved drafts and answers the tray
            // quit question. Drafts and flags carry no logging; server edits are a boolean only.
            unsaved_exit::stash_unsaved_routing,
            unsaved_exit::stash_unsaved_connection,
            unsaved_exit::set_server_edits_pending,
            unsaved_exit::set_open_editor_edits_pending,
            unsaved_exit::quit_app,
            unsaved_exit::cancel_quit_request,
            tray::tray_menu_current_status,
            tray::tray_menu_current_locale,
            tray::tray_menu_has_config,
            tray::tray_menu_reposition,
            set_start_minimized,
            get_start_minimized,
            // Phase 13 — desktop connection-notification plate: body-click → restore main + hide plate (D-04)
            restore_main_window,
            // Phase 13 — master notifications gate mirror (D-06) + auto-vs-manual origin (Pitfall 2).
            // The FE pushes the toggle + the pending origin so notify::maybe_fire gates/labels the
            // plate window-closed. Both carry only a bool / a small enum — no config content (D-29).
            commands::vpn::set_notifications_enabled,
            commands::vpn::set_pending_connect_origin,
            commands::vpn::session_ping,
            commands::vpn::set_switch_or_reconnect_pending,
            commands::vpn::set_seamless_switch_active,
            // Part B (cancel notification) — the FE mirrors its user-cancel intent so maybe_fire fires
            // «Подключение отменено» instead of «Отключено» on a cancelled in-flight connect (D-29: bool only).
            commands::vpn::set_pending_cancel,
            commands::vpn::set_plate_theme,
            // Phase 13 (13-07) — mirror the app UI language ("ru"/"en") so the plate copy follows it.
            commands::vpn::set_plate_language,
            // Phase 13 (13-05) — the plate pull-and-clears a fire that beat its listener (read-and-
            // clear, mirroring poll_pending_deeplink) so no empty black plate persists at launch.
            notify::pull_pending_plate,
            // F15 (14-UAT round 2) — the FE measures the plate's content height and asks Rust to
            // resize the notification window to fit (dynamic plate sizing; custom command, no per-
            // command capability needed — mirrors pull_pending_plate).
            notify::resize_notification_plate,
            logging::set_logging_enabled,
            logging::get_logging_enabled,
            logging::open_logs_folder,
            logging::clear_log_files,
            log_archive::save_log_archive,
            commands::config_folder::open_config_folder,
            commands::vpn::vpn_connect,
            commands::vpn::vpn_disconnect,
            // Phase 36 (D-15): what the last failover walk tried and why each server failed (ids and
            // fixed codes only, E-16).
            connectivity::get_failover_walk_report,
            // Phase 36 (D-15, E-10): «Повторить» — a new walk session from the lost server.
            connectivity::retry_failover_walk,
            // Phase 36 (D-17, E-17): the DNS warning of a server and its per-server «Больше не
            // спрашивать» (ids and codes only).
            session_override::get_dns_warning,
            session_override::dismiss_dns_warning,
            session_override::get_session_overrides,
            commands::vpn::check_vpn_status_full,
            commands::vpn::clear_vpn_error,
            commands::vpn::test_sidecar,
            commands::ssh_commands::deploy_server,
            commands::ssh_commands::cancel_deploy,
            commands::ssh_commands::diagnose_server,
            commands::ssh_commands::forget_ssh_host_key,
            commands::ssh_commands::ssh_disconnect_server,
            commands::ssh_commands::ssh_drop_connection,
            ssh::confirm_host_key,
            commands::ssh_commands::save_ssh_credentials,
            commands::ssh_commands::load_ssh_credentials,
            commands::ssh_commands::load_ssh_credentials_for,
            commands::ssh_commands::clear_ssh_credentials,
            commands::ssh_commands::clear_ssh_credentials_for,
            commands::ssh_commands::check_process_conflict,
            commands::ssh_commands::kill_existing_process,
            commands::config::copy_file,
            // CR-01: the credential-cleanup half of the Users-tab download — removes the
            // password-carrying config that fetch_server_config staged in %TEMP%.
            commands::config::delete_staged_temp_file,
            commands::config::write_string_to_path,
            commands::config::copy_config_to_app_dir,
            commands::config::auto_detect_config,
            commands::config::import_dropped_content,
            commands::config::config_file_exists,
            commands::config::watch_config_file,
            commands::config::unwatch_config_file,
            commands::config::read_client_config,
            commands::config::reveal_endpoint_password,
            commands::config::endpoint_password_problem,
            commands::config::save_client_config,
            // Phase 32 (32-08, `no-fork`) — the migration OFFER. The installer does not ask;
            // this window does, at first launch, before the adoption runs. Two commands and no
            // shared state: the probe re-reads the filesystem, and the answer performs or refuses.
            data_adoption::migration_offer_pending,
            data_adoption::resolve_migration_offer,
            // Phase 11 — multi-config manifest (configs.json) mutation funnel + safe
            // startup migration. Registered here in the foundation plan (11-02) so no
            // later Wave-2/3 plan needs to edit lib.rs for manifest ops.
            commands::manifest::migrate_configs,
            commands::manifest::list_configs,
            commands::manifest::summarize_config,
            commands::manifest::add_config,
            commands::manifest::moved_profile_path,
            commands::manifest::delete_config,
            commands::manifest::duplicate_config,
            commands::manifest::rename_config,
            commands::manifest::set_last_used,
            // Phase 11 (Plan 11-03) — per-config endpoint-reachability ping. Reads
            // host:port Rust-side from the config's own .toml (path-validated, host
            // whitelist-validated); a bounded TCP connect, independent of the VPN core.
            // Named ping_config_endpoint to avoid colliding with the existing
            // network::ping_endpoint(host, port) used by the Control Panel.
            commands::ping::ping_config_endpoint,
            // F11 (17-review): `probe_tunnel_latency` (F23) was DELETED — PA-2 retired the
            // through-tunnel probe from the auto-switch decision, leaving 0 frontend callers, so
            // its registration is removed here (any lingering webview invoke would otherwise still
            // fire outbound TCP probes). Mirrors the earlier check_vpn_status removal.
            commands::ssh_commands::check_server_installation,
            commands::ssh_commands::uninstall_server,
            // Phase 18 (UN-2, plan 18-05): pooled read of the pre-install snapshot evidence
            // (D-06/D-07) so the uninstall dialog can gate the package-purge checkboxes.
            commands::ssh_commands::read_server_snapshot,
            // Phase 18 (18-10): pooled read of the install/enable ownership markers so the
            // uninstall dialog can offer ufw/fail2ban-package + BBR removal on a LEGACY server.
            commands::ssh_commands::read_server_ownership_markers,
            commands::ssh_commands::fetch_server_config,
            commands::ssh_commands::add_server_user,
            commands::ssh_commands::server_restart_service,
            commands::ssh_commands::server_stop_service,
            commands::ssh_commands::server_start_service,
            commands::ssh_commands::server_reboot,
            commands::ssh_commands::server_get_logs,
            commands::ssh_commands::server_remove_user,
            commands::ssh_commands::server_get_config,
            commands::ssh_commands::server_get_cert_info,
            commands::ssh_commands::server_renew_cert,
            commands::ssh_commands::server_update_config_feature,
            // Phase 15 (Configuration tab) — vpn.toml + hosts.toml mutations
            commands::ssh_commands::server_get_config_bundle,
            commands::ssh_commands::server_get_journal_window,
            commands::ssh_commands::server_get_journal_status,
            commands::ssh_commands::server_set_endpoint_loglevel,
            commands::ssh_commands::server_session_is_live_on,
            commands::ssh_commands::server_live_chain_entry_of,
            commands::ssh_commands::server_write_vpn_toml_raw,
            commands::ssh_commands::server_save_config_file,
            commands::ssh_commands::server_update_hosts_allowed_sni,
            commands::ssh_commands::server_export_config_deeplink,
            commands::ssh_commands::server_get_stats,
            commands::ssh_commands::server_get_uptime,
            commands::ssh_commands::security_get_status,
            commands::ssh_commands::security_install_fail2ban,
            commands::ssh_commands::security_uninstall_fail2ban,
            commands::ssh_commands::security_start_fail2ban,
            commands::ssh_commands::security_stop_fail2ban,
            commands::ssh_commands::security_start_firewall,
            commands::ssh_commands::security_stop_firewall,
            commands::ssh_commands::security_fail2ban_unban,
            commands::ssh_commands::security_fail2ban_ban,
            commands::ssh_commands::security_fail2ban_set_jail,
            commands::ssh_commands::security_fail2ban_tail_log,
            commands::ssh_commands::security_install_firewall,
            commands::ssh_commands::security_firewall_add_rule,
            commands::ssh_commands::security_firewall_delete_rule,
            commands::ssh_commands::security_firewall_tail_log,
            commands::ssh_commands::server_get_certbot_timer_status,
            commands::ssh_commands::server_enable_certbot_timer,
            commands::ssh_commands::server_verify_certbot_renewal,
            commands::ssh_commands::mtproto_install,
            commands::ssh_commands::mtproto_cancel_install,
            commands::ssh_commands::mtproto_get_status,
            commands::ssh_commands::mtproto_uninstall,
            commands::ssh_commands::mtproto_start,
            commands::ssh_commands::mtproto_stop,
            commands::ssh_commands::mtproto_set_fix,
            commands::ssh_commands::mtproto_upgrade,
            commands::ssh_commands::mtproto_reinstall_clean,
            commands::ssh_commands::mtproto_probe_foreign,
            commands::ssh_commands::mtproto_replace_foreign,
            commands::ssh_commands::mtproto_check_domain,
            // Phase 47 — MTProto, WEB or both (TG-01, TG-02)
            commands::ssh_commands::telegram_proxy_set,
            // Phase 39 — site camouflage (CAM-02)
            commands::ssh_commands::camouflage_enable,
            commands::ssh_commands::camouflage_disable,
            commands::ssh_commands::camouflage_replace_manual,
            commands::ssh_commands::camouflage_get_status,
            commands::ssh_commands::camouflage_inspect_site,
            commands::ssh_commands::camouflage_publish_custom,
            commands::ssh_commands::camouflage_restore_builtin,
            commands::ssh_commands::camouflage_retry_restore,
            commands::ssh_commands::camouflage_cancel,
            // Phase 42 — the relay in front of the server (RELAY-02, RELAY-03)
            commands::relay::relay_get_status,
            commands::relay::relay_enable,
            commands::relay::relay_disable,
            commands::relay::relay_cancel,
            commands::relay::relay_saved_access,
            commands::relay::relay_link,
            commands::relay::relay_config_file,
            commands::relay::relay_add_connection,
            // Phase 18 — sidecar atomic-swap update flow (Plan 18-05, REQ-18-UPDATE-FLOW-03..07)
            commands::ssh_commands::update_sidecar,
            commands::ssh_commands::detect_bbr_status,
            commands::ssh_commands::enable_bbr,
            commands::ssh_commands::disable_bbr,
            commands::ssh_commands::server_detect_ipv6,
            commands::ssh_commands::server_enable_ipv6,
            // Phase 17 — Server Benchmark IP.Check.Place (streaming)
            commands::ssh_commands::server_run_benchmark,
            commands::ssh_commands::server_cancel_benchmark,
            geodata::load_exclusion_json,
            geodata::save_exclusion_json,
            geodata::fetch_whitelist_domains,
            geodata::get_iplist_groups,
            geodata::fetch_iplist_group_domains,
            geodata::get_text_list_issues,
            geodata::load_active_groups,
            geodata::save_active_groups,
            geodata::load_group_cache,
            geodata_v2ray::download_geodata,
            geodata_v2ray::get_geodata_status,
            geodata_v2ray::check_geodata_updates,
            geodata_v2ray::geodata_update_in_flight,
            geodata_v2ray::load_geodata_categories,
            // Phase 23 (D-12) — the persisted, Rust-side geodata auto-update toggle. It lives in
            // the backend rather than localStorage because the scheduler must read it with no
            // window open.
            app_settings::get_geodata_auto_update,
            app_settings::set_geodata_auto_update,
            // 37.1 D-19 — the client verbose log mode, Rust-owned so every core start reads it.
            app_settings::get_client_verbose,
            app_settings::set_client_verbose,
            // One switch against DNS leaks for every connection, read by every core start too.
            app_settings::get_dns_inside,
            app_settings::set_dns_inside,
            // 41 D-36 — whether the hotspot of Windows shares the VPN.
            app_settings::hotspot_sharing,
            app_settings::set_hotspot_sharing,
            app_settings::get_failover_settings,
            app_settings::set_failover_settings,
            app_settings::set_failover_order,
            // Owner bug 2026-08-26 — autostart moved behind plain commands (see autostart.rs):
            // the registry write and the persisted choice now travel together, and the row became
            // mockable through `invoke` like every other settings row (the 28-06 harness trap is
            // structurally gone for it).
            autostart::get_autostart,
            autostart::set_autostart,
            routing_rules::load_routing_rules,
            routing_rules::save_routing_rules,
            routing_rules::export_routing_rules,
            routing_rules::import_routing_rules,
            routing_rules::resolve_and_apply,
            routing_rules::update_vpn_mode,
            processes::list_running_processes,
            // Phase 24 (D-01) — real Windows application icons for the process filter. Separate
            // from list_running_processes on purpose: the picker must open instantly, so icons are
            // fetched afterwards. Takes process NAMES only and derives paths from its own
            // snapshot — a path-accepting signature would hand the webview an arbitrary-file
            // icon-read primitive.
            processes::get_process_icons,
            // Phase 24 (D-01 + D-04) — the ONE command in the app that resolves an icon from a
            // caller-supplied path. It exists because a program the user picked off the disk in
            // the file dialog is usually not running, so the name-based command above can never
            // resolve it. The dialog is only where the path comes from — nothing on this side can
            // verify a string ever passed through it — so what actually narrows the surface is the
            // command's own guard: a plain local-drive path to an .exe, checked before any
            // filesystem access, plus a drive-type check that refuses a network mapping. The
            // command above stays strictly name-only. Two surfaces, so the dangerous one is
            // separately auditable.
            processes::get_process_icon_for_path,
            commands::network::ping_endpoint,
            commands::network::health_check,
            // T-22 B3 (boot guard): network-readiness probe for auto-connect-on-launch
            commands::network::network_ready,
            // AUTOCONNECT-NO-NET-01: a PC without any way out is waited for without a bound
            commands::network::network_way_out,
            // CONN-DNS-03: the automatic connect waits for a starting AdGuard
            adguard::adguard_settled,
            commands::history::record_session_start,
            commands::history::record_session_end,
            commands::history::get_connection_history,
            commands::history::clear_connection_history,
            commands::network::speedtest_run,
            commands::ssh_commands::get_server_geoip,
            commands::updater::self_update,
            // 38-16 — the last in-app update's installer exited with an error (read once)
            commands::updater::take_update_install_failure,
            // Phase 18 — dual update detection (REQ-18-UPDATE-DETECTION-01..02)
            commands::updater::check_app_update_info,
            // Phase 19 — sidecar version listing for dropdown (REQ-19-LIST-VERSIONS-CMD)
            commands::updater::list_sidecar_versions,
            commands::deeplink::decode_deeplink,
            commands::deeplink::import_config_from_string,
            commands::deeplink::read_config_file_for_import,
            // Phase 15 — local (non-SSH) QR deeplink export from a stored config (D-01/D-03)
            commands::deeplink_local::export_config_deeplink_local,
            commands::protocol::register_url_protocols,
            commands::protocol::check_url_protocols,
            commands::protocol::poll_pending_deeplink,
            commands::activity_log::write_activity_log,
            commands::activity_log::export_activity_log,
            // Phase 14.1 — advanced user config
            commands::ssh_commands::server_add_user_advanced,
            commands::ssh_commands::server_update_user_config,
            commands::ssh_commands::server_rotate_user_password,
            commands::ssh_commands::server_fetch_endpoint_cert,
            commands::ssh_commands::server_export_config_deeplink_advanced,
            commands::ssh_commands::server_get_user_config,
            // M-01 — Custom SNI autocomplete
            commands::ssh_commands::server_get_allowed_sni_list,
            // FIX-NN — server-side TLV persistence
            commands::ssh_commands::server_get_user_advanced,
            commands::ssh_commands::server_list_user_advanced,
            commands::ssh_commands::server_reconcile_users_advanced,
            commands::ssh_commands::server_set_user_advanced,
        ])
        .build(context())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let RunEvent::Exit = event {
                // The rest of the exit can take seconds (drafts, the SSH connection, the hotspot), and
                // the user may start the app again meanwhile. The plugin keeps its lock to the very end
                // (2.5.5; 2.4 let it go here), and the new copy would hand itself over to this one, wait
                // and end: no window at all.
                tauri_plugin_single_instance::destroy(app);
                // R4 (quit hang): signal shutdown FIRST so a live reconnect supervisor /
                // monitor can't respawn a sidecar during teardown (idempotent if the
                // quit menu handler already did it; other exit paths reach here directly).
                if let Some(state) = app.try_state::<AppState>() {
                    begin_shutdown(&state);
                    // Phase 41 (D-21): the shared hotspot goes down on its own thread while the
                    // drafts are handled below. The stop of the core waits until it is off, at most
                    // 10 s; for the rest of the restore the wait is after the DNS restore. Does
                    // nothing without a sharing.
                    hotspot::begin_exit_restore();
                    // LC-05: an open drop and a connected session are recorded before the core
                    // goes (Windows shutdown and sign-out reach only this arm). Bounded; a no-op
                    // when quit_now did it already.
                    state.end_session_on_exit(Some(app));
                }
                // Phase 37 (D-17): write the pending Routing and connection-editor drafts, silently
                // and bounded to 3 s. They are the user's only unsaved data on this path, so they
                // go right after the shutdown signal and before the slower teardown below (the SSH
                // disconnect can take 2 s): a Windows shutdown ends the process shortly after
                // WM_ENDSESSION. One call covers every exit the user did not answer: the updater's
                // app.exit, Windows shutdown and sign-out (tao turns WM_ENDSESSION into the loop
                // exit), a tray quit with the VPN off and only a Routing edit still inside its
                // auto-save delay (no question is asked for it), a second tray click while the
                // question is open, and the Routing stash quit_app keeps with the VPN off. With the
                // VPN on, quit_app cleared every stash before exiting, so «Выйти без сохранения»
                // writes nothing. Server edits are never sent on an exit: a send cut off mid-way
                // could leave the server half-configured. A forced process kill (the uninstaller's
                // taskkill /F) runs no code at all, so nothing can be written on that one path.
                unsaved_exit::save_stashed_draft_on_exit(app);
                // Disconnect pooled SSH connection — BOUNDED. On a half-dead socket
                // (plausible in an error state) an unbounded `block_on` once froze the main
                // thread and the app would not close (UAT 65692c test 7). Quit is teardown,
                // so a missed graceful disconnect is harmless — cap it at 2s.
                if let Some(pool) = app.try_state::<ssh::SshPool>() {
                    tauri::async_runtime::block_on(async {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            pool.invalidate(),
                        )
                        .await;
                    });
                }
                // Final cleanup: kill only our own sidecar (not other app's processes)
                if let Some(state) = app.try_state::<AppState>() {
                    kill_sidecar_from_state(&state);
                }
                // AUDIT-2026-06-11 #10: the hard-killed sidecar never runs its own DNS
                // teardown (see dns_guard.rs header), so quit-while-connected used to leave
                // the whole machine pointing at the dead tunnel resolver until the NEXT
                // launch's sweep_stale_dns_on_startup. Restore here, AFTER the kill so the
                // sidecar can't re-set DNS behind us. No-op when no snapshot exists — safe
                // on every exit. Tray «Выйти» (tray.rs "quit") ends in app.exit(0), which
                // also dispatches RunEvent::Exit, so this single call covers that path too.
                dns_guard::restore_system_dns();
                // Phase 41 (D-21): wait for the hotspot to be given back, at most until 12 s after
                // the exit began (two more than a stop may take) and no longer than the worker
                // needs. Before the log closes, so its lines are written; whatever is left is
                // finished by the next start.
                hotspot::finish_exit_restore();
                // Flush pending log entries before exit
                logging::shutdown_logging();
            }
        });
}

// Last on purpose: the guards that read this source take it up to its first `#[cfg(test)]`.
#[cfg(test)]
mod update_from_3_2_0;
