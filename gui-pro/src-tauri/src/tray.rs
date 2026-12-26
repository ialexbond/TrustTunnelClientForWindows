use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use tauri::image::Image;
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::Emitter;
use tauri::Manager;

use crate::commands::vpn::{set_vpn_status, spawn_connect_timeout_watchdog, VpnStatus};
use crate::commands::{kill_stale_sidecar, AppState};
use crate::{geodata_v2ray, routing_rules, sidecar};

/// Tray icon theme — hardcoded `"dark"` (контрастный шилд).
///
/// Ранее читали Windows registry SystemUsesLightTheme для auto-swap,
/// но пользователь решил что dark-variant читается одинаково хорошо
/// на любой системной теме, а живая смена (requires WM_SETTINGCHANGE
/// watcher) — overkill для маленького tray glyph. Сохраняем функцию
/// как константу, чтобы `load_tray_icon(..., "dark")` не менять
/// везде, где зовётся.
pub fn detect_windows_system_theme() -> &'static str {
    "dark"
}

/// Normalize a VPN status to the 4 tray-icon buckets (02-22 redesign — solid
/// color-coded shield glyphs, see new_icon_design):
/// - `connected`  → 🟢 zelyonyy — tunnel up
/// - `reconnect`  → 🟡 zhyoltyy — ВСЕ активные состояния: `connecting` (первый
///   коннект), `reconnecting` («Переподключение», re-establish после обрыва) и
///   `recovering` («Восстановление», ждём возврата локальной сети). Жёлтый =
///   «что-то происходит, работаем».
/// - `error`      → 🔴 krasnyy — терминальная ошибка (собственный красный glyph)
/// - `off`        → ⚪ seryy — `disconnected` / `disconnecting` / unknown
///
/// ОТЛИЧИЕ от Stage 3 (02-20): раньше `recovering` сидел в отдельном красном
/// bucket'е вместе с `error`. По новому дизайну пользователя у `error` свой
/// красный shield, а `recovering` объединён с остальными «активными» статусами
/// в жёлтый `reconnect`. Иконки теперь СТАТИЧНЫЕ (без пульса) — это просто
/// цветовой код состояния, см. `update_tray_icon`.
fn status_bucket(status: &str) -> &'static str {
    match status {
        "connected" => "connected",
        "connecting" | "reconnecting" | "recovering" => "reconnect",
        "error" => "error",
        // disconnected | disconnecting | unknown
        _ => "off",
    }
}

/// Load a tray icon PNG embedded at compile time. Picks the right asset
/// based on VPN-status bucket × Windows system theme (не app theme).
///
/// Tauri `Image::from_bytes` ожидает PNG (не .ico контейнер). Берём
/// 32×32 версии из `logo/tray/png/` — standard size для Windows taskbar
/// при 100% DPI. Файлы встраиваются в бинарь через include_bytes!.
pub fn load_tray_icon(status: &str, theme: &str) -> Image<'static> {
    let bytes: &[u8] = match (status_bucket(status), theme) {
        ("connected", "light") => include_bytes!("../icons/tray/tray-light-connected-32.png"),
        ("connected", _) => include_bytes!("../icons/tray/tray-dark-connected-32.png"),
        ("reconnect", "light") => include_bytes!("../icons/tray/tray-light-reconnect-32.png"),
        ("reconnect", _) => include_bytes!("../icons/tray/tray-dark-reconnect-32.png"),
        // 🔴 RED bucket — терминальная ошибка. Собственный красный shield glyph
        // (02-22 redesign): пользователь сгенерировал tray-{dark,light}-error-32.png
        // из своего .ico. Раньше (Stage 3) красного PNG не было — был placeholder на
        // жёлтый reconnect-asset; теперь это настоящие красные иконки.
        ("error", "light") => include_bytes!("../icons/tray/tray-light-error-32.png"),
        ("error", _) => include_bytes!("../icons/tray/tray-dark-error-32.png"),
        (_, "light") => include_bytes!("../icons/tray/tray-light-off-32.png"),
        (_, _) => include_bytes!("../icons/tray/tray-dark-off-32.png"),
    };
    Image::from_bytes(bytes).expect("Failed to load tray icon PNG")
}

/// Get current locale from AppState, defaulting to "ru".
pub fn get_locale(app: &tauri::AppHandle) -> String {
    app.try_state::<AppState>()
        .and_then(|s| s.locale.lock().ok().map(|g| g.clone()))
        .unwrap_or_else(|| "ru".to_string())
}

/// The hold shows only on a status that is already a way of waiting (`connecting`, `reconnecting`,
/// `recovering`): the hold is a flag beside `Reconnecting` (K4), and any other status ends it.
fn held_view(status: &str, held: bool) -> bool {
    held && matches!(status, "connecting" | "reconnecting" | "recovering")
}

/// Whether the Kill Switch hold is up (`AppState.held`); false when the state is not there yet.
fn tray_held(app: &tauri::AppHandle) -> bool {
    app.try_state::<AppState>()
        .is_some_and(|state| state.held.load(Ordering::SeqCst))
}

/// The menu's status line and toggle for a status (pure, so the held view is testable). While the
/// Kill Switch hold keeps the internet closed (D-12, S4) an active status reads «Нет связи» with an
/// enabled «Отключить» that gives the internet back in one click; the hold is never shown with
/// `connected`, `error`, `disconnected` or `disconnecting`.
fn tray_menu_texts(
    status: &str,
    held: bool,
    is_ru: bool,
) -> (&'static str, &'static str, &'static str, bool) {
    if held_view(status, held) {
        return (
            if is_ru {
                "Нет связи"
            } else {
                "No connection"
            },
            "disconnect",
            if is_ru {
                "Отключить"
            } else {
                "Disconnect"
            },
            true,
        );
    }
    match status {
        "connected" => (
            if is_ru {
                "Подключен"
            } else {
                "Connected"
            },
            "disconnect",
            // F22 (14-UAT round 2): the tray toggle must match the Connection-tab buttons
            // (buttons.disconnect = «Отключить»), not the reflexive «Отключиться».
            if is_ru {
                "Отключить"
            } else {
                "Disconnect"
            },
            true,
        ),
        "connecting" => (
            if is_ru {
                "Подключение..."
            } else {
                "Connecting..."
            },
            "disconnect",
            if is_ru { "Отменить" } else { "Cancel" },
            true,
        ),
        // 02-20 status-UX split: «Переподключение» (re-establish туннеля) и
        // «Восстановление» (ждём локальную сеть) — теперь РАЗНЫЕ статусы. Раньше
        // единый recovering показывал «Переподключение…»; теперь у каждого свой
        // ярлык. Toggle во время обоих — «Отмена» (можно прервать ожидание/ретрай,
        // см. 02-STATUS-SPEC.md §4). Без отдельной ветки `reconnecting` падал бы в
        // `_` → «Отключен»/«Подключить» (неверный текст и действие).
        "reconnecting" => (
            if is_ru {
                "Переподключение..."
            } else {
                "Reconnecting..."
            },
            "disconnect",
            if is_ru { "Отмена" } else { "Cancel" },
            true,
        ),
        "recovering" => (
            if is_ru {
                "Восстановление..."
            } else {
                "Recovering..."
            },
            "disconnect",
            if is_ru { "Отмена" } else { "Cancel" },
            true,
        ),
        "disconnecting" => (
            if is_ru {
                "Отключение..."
            } else {
                "Disconnecting..."
            },
            "noop",
            if is_ru {
                "Отключение..."
            } else {
                "Disconnecting..."
            },
            false,
        ),
        "error" => (
            if is_ru { "Ошибка" } else { "Error" },
            "connect",
            if is_ru {
                "Подключить"
            } else {
                "Connect"
            },
            true,
        ),
        _ => (
            if is_ru {
                "Отключен"
            } else {
                "Disconnected"
            },
            "connect",
            if is_ru {
                "Подключить"
            } else {
                "Connect"
            },
            true,
        ),
    }
}

/// The tray tooltip for a status (pure). The hold says the internet is closed on purpose (D-12).
fn tray_tooltip(status: &str, held: bool, is_ru: bool) -> &'static str {
    if held_view(status, held) {
        return if is_ru {
            "TrustTunnel Pro — Нет связи, интернет закрыт"
        } else {
            "TrustTunnel Pro — No connection, internet closed"
        };
    }
    match status {
        "connected" => {
            if is_ru {
                "TrustTunnel Pro — Подключен"
            } else {
                "TrustTunnel Pro — Connected"
            }
        }
        "connecting" => {
            if is_ru {
                "TrustTunnel Pro — Подключение..."
            } else {
                "TrustTunnel Pro — Connecting..."
            }
        }
        "reconnecting" => {
            if is_ru {
                "TrustTunnel Pro — Переподключение..."
            } else {
                "TrustTunnel Pro — Reconnecting..."
            }
        }
        "recovering" => {
            if is_ru {
                "TrustTunnel Pro — Восстановление..."
            } else {
                "TrustTunnel Pro — Recovering..."
            }
        }
        "disconnecting" => {
            if is_ru {
                "TrustTunnel Pro — Отключение..."
            } else {
                "TrustTunnel Pro — Disconnecting..."
            }
        }
        "error" => {
            if is_ru {
                "TrustTunnel Pro — Ошибка"
            } else {
                "TrustTunnel Pro — Error"
            }
        }
        _ => {
            if is_ru {
                "TrustTunnel Pro — Отключен"
            } else {
                "TrustTunnel Pro — Disconnected"
            }
        }
    }
}

/// Build the tray context menu based on current VPN status and locale.
pub fn build_tray_menu(
    app: &tauri::AppHandle,
    status: &str,
) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    let locale = get_locale(app);
    let is_ru = locale == "ru";

    let (status_text, toggle_id, toggle_text, toggle_enabled) =
        tray_menu_texts(status, tray_held(app), is_ru);

    let status_item = MenuItemBuilder::with_id("status", status_text)
        .enabled(false)
        .build(app)?;
    let toggle_item = MenuItemBuilder::with_id(toggle_id, toggle_text)
        .enabled(toggle_enabled)
        .build(app)?;
    let show_item = MenuItemBuilder::with_id(
        "show",
        if is_ru {
            "Показать окно"
        } else {
            "Show Window"
        },
    )
    .build(app)?;
    let quit_item =
        MenuItemBuilder::with_id("quit", if is_ru { "Выход" } else { "Quit" }).build(app)?;

    MenuBuilder::new(app)
        .item(&status_item)
        .separator()
        .item(&toggle_item)
        .separator()
        .item(&show_item)
        .separator()
        .item(&quit_item)
        .build()
}

/// Update tray icon, tooltip, and menu based on VPN status.
///
/// System theme (Windows Personalize) detects at each update —
/// user может переключить тему Windows, и в следующий update мы
/// подхватим. Live theme-change event (WM_SETTINGCHANGE) потребует
/// хука на Rust-side, отложен — обычный VPN-status update тоже
/// прилетает часто (коннект/реконнект/disconnect), так что иконка
/// refresh'ится в течение нескольких секунд после смены темы.
///
/// Иконка СТАТИЧНАЯ — это просто цветовой код состояния (02-22 redesign):
/// 🟢 connected, 🟡 reconnect (все активные: connecting/reconnecting/recovering),
/// 🔴 error, ⚪ off. Пульсация (мерцание 550ms из Stage 3) убрана — пользователь
/// заменил indicator-стиль на solid color-coded shield glyphs, для которых
/// мерцание не нужно: цвет shield'а сам по себе сообщает состояние.
pub fn update_tray_icon(app: &tauri::AppHandle, status: &str) {
    if let Some(tray) = app.tray_by_id("main-tray") {
        let system_theme = detect_windows_system_theme().to_string();

        // Всегда статичная иконка — bucket резолвится из status в load_tray_icon.
        // `disconnecting` (WR-06, FE-local transient, D-09) попадает в off bucket.
        tray.set_icon(Some(load_tray_icon(status, &system_theme)))
            .ok();

        let locale = get_locale(app);
        let is_ru = locale == "ru";
        // 02-20 status-UX split: `recovering` и `reconnecting` теперь РАЗНЫЕ статусы.
        // Раньше единый «recovering» показывал «Переподключение…» — теперь:
        //   recovering   → «Восстановление…» (ждём возврата локальной сети),
        //   reconnecting → «Переподключение…» (re-establish туннеля).
        // Без отдельной ветки `reconnecting` падал в `_` → «Отключен» (неверно).
        let tooltip = tray_tooltip(status, tray_held(app), is_ru);
        tray.set_tooltip(Some(tooltip)).ok();

        // Rebuild native menu to reflect new status (Connect ↔ Disconnect).
        if let Ok(menu) = build_tray_menu(app, status) {
            tray.set_menu(Some(menu)).ok();
        }
    }
}

/// What a left-click on the tray icon should do to the main window.
///
/// Split out of the event handler as a plain enum + pure function so the DECISION can be unit
/// tested: the live handler only ever runs inside a real `TrayIconEvent`, which no test can build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayClick {
    /// The user was in the window — tuck it away to the tray.
    HideToTray,
    /// The window is hidden, shown-but-minimized or behind other windows — bring it to the front.
    RestoreToFront,
}

/// Decide what a tray left-click means, from two window flags Windows reports and the stacking order.
///
/// WHY `is_visible` ALONE IS NOT ENOUGH. On Windows a MINIMIZED window still reports
/// `is_visible() == true` — the taskbar button IS its visible form. The old predicate tested
/// visibility only, so starting from a minimized window the first tray click took the hide branch
/// (the window vanished as if closed) and the second took a bare `show()`, which made it visible
/// again WITHOUT clearing the minimized flag — it came back still minimized. Testing minimized too
/// makes the click behave the way a Windows tray app is expected to: hidden or minimized → restore
/// to the front; genuinely on screen → hide to the tray.
///
/// WHY `was_used_last`. A window can be on screen and still be behind other windows. Hiding it there
/// looks like a click that did nothing, and it took two more clicks to see the window. So the first
/// click brings it to the front, and only a window the user was in is hidden.
///
/// DELIBERATELY NOT IN THE PREDICATE: focus. An earlier version also required the window to be
/// focused, which broke the toggle outright — clicking the tray icon itself takes focus off the
/// main window, so the focused test was always false and the click always showed, never hid. Do
/// not reintroduce it: `window_order` answers the same question from the stacking order, which the
/// click does not change.
pub fn decide_tray_click(is_visible: bool, is_minimized: bool, was_used_last: bool) -> TrayClick {
    if is_visible && !is_minimized && was_used_last {
        TrayClick::HideToTray
    } else {
        TrayClick::RestoreToFront
    }
}

/// Bring the main window to the user: visible, un-minimized and focused.
///
/// THE single restore path — every route that reveals the main window (tray left-click, the native
/// tray menu's «Показать», the custom tray-menu window's `show` action, the notification plate's
/// body click, a second app instance, the deep-link that rides with it) calls this, so no route can
/// hand the user a window that is "shown" but still minimized. `unminimize()` is exactly the step
/// that was missing everywhere: `show()` only flips visibility and leaves a minimized window
/// minimized. Order matters — show first (a hidden window must be on screen before restoring it
/// means anything), then unminimize, then focus last so it lands in front of whatever else is open.
/// Every call is best-effort (`.ok()`): a window-manager refusal must never abort the caller.
pub fn restore_main_window_to_front(app: &tauri::AppHandle) {
    let Some(w) = app.get_webview_window("main") else {
        return;
    };
    // A short screen, or a size restored from a larger monitor, must not leave the window taller
    // than the work area: shrink and move it before it appears.
    crate::window_fit::fit_main_window(&w);
    w.show().ok();
    w.unminimize().ok();
    w.set_focus().ok();
}

/// The `vpn-flow` payload a tray connect announces to the window: the action, the origin and the
/// config PATH the window's cards already hold (the requested spelling, not the canonical form).
/// Origin + path only — no secret, no config contents (D-29).
fn tray_connect_flow_payload(requested: &str) -> serde_json::Value {
    serde_json::json!({ "action": "connect", "origin": "tray", "configPath": requested })
}

/// The config a tray connect uses, and the config the tray menu's «Подключить» promises: the
/// pointer a window connect stored, else the manifest's last-used config, else the first
/// detected `.toml`.
///
/// The window lists the manifest last-used config first and `markLastUsed` keeps it current, so
/// it is the Rust-visible answer to "which config does the window show". The folder scan takes
/// whichever `.toml` the directory listing returns first, which can be a different server; it
/// stays only as the last resort for a manifest that names nothing. The two fallbacks are
/// closures so a live stored pointer never reads the manifest or scans the folder (the pointer
/// itself is checked for existence by `stored_config_path` before it gets here). One function
/// serves both callers, so an enabled menu item always connects what it promises.
fn resolve_tray_connect_target(
    stored: Option<String>,
    last_used: impl FnOnce() -> Option<String>,
    auto_detect: impl FnOnce() -> Option<String>,
) -> Option<String> {
    stored.or_else(last_used).or_else(auto_detect)
}

/// The config pointer a window or tray connect stored, kept only while it still names something.
/// Nothing clears `AppState.config_path` when a card is deleted, so a pointer to a removed file
/// would otherwise beat the manifest's last-used entry in `resolve_tray_connect_target`. One
/// filter for both callers (`tray_vpn_connect`, `tray_menu_has_config`).
fn keep_existing_config(stored: Option<String>) -> Option<String> {
    stored.filter(|p| std::path::Path::new(p).is_file())
}

/// `AppState.config_path` after the existence filter — the `stored` input of the resolver.
fn stored_config_path(state: &AppState) -> Option<String> {
    keep_existing_config(state.config_path.lock().ok().and_then(|g| g.clone()))
}

/// Connect VPN from tray menu (no frontend involvement).
pub fn tray_vpn_connect(app: tauri::AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };

    // R8 / WR-02: refuse a connect ONLY when a session is genuinely live. A bare
    // `guard.is_some()` was the same unsafe presence-only check R8 removed from the command
    // path: a STALE `Some` (a supervisor that gave up before R3, or a respawned child that
    // died without a clean Terminated) made the tray «Подключиться» silently no-op until
    // the app was restarted. Refuse only when the status is active; otherwise the handle is
    // stale → take + kill it and proceed (mirrors vpn_connect's R8 guard).
    {
        let status_now = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
        let session_active = matches!(
            status_now,
            VpnStatus::Connecting
                | VpnStatus::Connected
                | VpnStatus::Reconnecting
                | VpnStatus::Recovering
                // 3.4 R-DCT: teardown-in-progress counts as active (defense-in-depth; 3.3 serialization
                // makes a tray connect wait for the teardown, so status is Disconnected here).
                | VpnStatus::Disconnecting
        );
        if let Ok(mut guard) = state.sidecar_child.lock() {
            if guard.is_some() {
                if session_active {
                    return;
                }
                if let Some(child) = guard.take() {
                    child.child.kill().ok();
                }
                crate::logging::log_app(
                    "WARN",
                    "[tray] stale sidecar handle on an idle/failed session — cleared it and proceeding with connect (R8/WR-02)",
                );
            }
        }
    }

    // Get config path: stored from last connect, else the manifest last-used config, else the
    // first detected .toml (see `resolve_tray_connect_target`).
    let config_path = resolve_tray_connect_target(
        stored_config_path(&state),
        crate::commands::manifest::last_used_config_path,
        crate::commands::config::auto_detect_config,
    );

    let Some(config_path) = config_path else {
        // No config found — show the window so user can configure.
        //
        // C-26 (round-2 audit fix): раньше мы только показывали окно — и
        // пользователь без конфига попадал на пустую/последнюю вкладку без
        // подсказки куда идти, чтобы установить сервер. Теперь СНАЧАЛА
        // отправляем navigation-событие `tray-navigate`, которое фронтенд
        // (useTrayNavigate) ловит и переводит на «Панель управления» — вход в
        // установку. Payload несёт ТОЛЬКО строку-цель навигации — никаких
        // учётных данных, никакого пути к конфигу (граница threat-model).
        // Зеркалит форму emit'а `deep-link-url` из lib.rs:66.
        app.emit("tray-navigate", serde_json::json!({ "target": "install" }))
            .ok();
        // Shared restore path: show + unminimize + focus. A bare show() would leave a minimized
        // window minimized (on Windows it still reports itself visible), so the user would get the
        // navigation event on a window they still cannot see.
        restore_main_window_to_front(&app);
        return;
    };

    // The path exactly as the app stored it (or auto-detect found it) — the spelling the window's
    // cards hold. Bound BEFORE the canonical shadowing below: this is the string the `vpn-flow`
    // announcement carries. The canonical form (`\\?\C:\…` on Windows) never matched a card, so
    // announcing it left the window with no active card (gap G-03.1-5). Display only — spawn,
    // ping, routing and egress keep using the canonical path.
    let requested_config_path = config_path.clone();

    // Read here (it used to be read after the path guard) so the connect line below can report it.
    let log_level = state
        .log_level
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "info".to_string());

    // Same line, same prefix as the window door's `vpn_connect`, so one search of app.log finds
    // both doors; `origin=tray` tells them apart. A tray-started session used to leave no connect
    // record at all. Written before the path guard so a refused connect is on record too. app.log
    // is the debug stream (D-29): a level, the door and the server's display name, never a config
    // path, contents or credentials.
    let target = crate::drop_journal::connect_target(&config_path);
    crate::logging::log_app(
        "INFO",
        &format!("VPN connect: requested, log_level={log_level}, origin=tray, server: {target}"),
    );

    // CA-2, THE THIRD SPAWN DOOR (30.1 regression defect 2). The window door
    // (`vpn_connect`), the reconnect door (`respawn_sidecar`) and eight path-taking IPC
    // commands all confine a config path to the data root before touching it. This door did
    // not — it read `state.config_path` and spawned it raw. Two doors to the SAME action
    // disagreed: the window refused a config the tray would happily hand to the C++ core.
    //
    // The aggravating detail that makes this more than an inconsistency: `vpn_connect` commits
    // the UNVALIDATED path into `state.config_path` ~50 lines before its own guard runs, so a
    // window connect that FAILS the guard first loads the refused path into the tray's only
    // input. Window says «доступ запрещён», tray connects. The confinement control the codebase
    // believes it has was missing on one of its three spawn paths — the class, not the instance.
    //
    // Guarded HERE, in the synchronous half, before anything is announced to the window: a
    // refused path must not be broadcast as the config the tray just connected, and the
    // refusal costs nothing to decide early. The CANONICAL path the guard returns replaces the
    // raw string from this point on, mirroring the window door's F16 fix so validate and spawn
    // resolve the string exactly once (no check-then-use window).
    //
    // The status write is the same shape the D-02 routing refusal uses further down: this door
    // has no `Err` channel to a caller, so the ONLY way to tell the user is the terminal status
    // carrying the reason code, which the window localizes into the Russian sentence.
    let config_path = match crate::commands::paths::validate_app_path_canonical(&config_path) {
        Ok(canonical) => canonical.to_string_lossy().to_string(),
        Err(e) => {
            crate::logging::log_app(
                "ERROR",
                &crate::commands::vpn::connect_refusal_log_line("tray", &e),
            );
            set_vpn_status(
                &app,
                &state,
                VpnStatus::Error,
                Some(crate::lifecycle::CONFIG_OUTSIDE_DATA_DIR_REASON.to_string()),
            );
            return;
        }
    };

    let geodata_state = app
        .state::<Arc<geodata_v2ray::GeoDataState>>()
        .inner()
        .clone();

    tauri::async_runtime::spawn(async move {
        let Some(state) = app.try_state::<AppState>() else {
            return;
        };

        // 3.3 R-SERIAL (F13/F14): serialize this tray connect body against vpn_connect / vpn_disconnect
        // and the tray disconnect twin (the shared lifecycle_flow mutex) so it cannot interleave with
        // an in-flight teardown. Held across the whole spawned body; dropped when the task ends.
        let mut clock = crate::connect_prep::PrepClock::start();
        let flow = Arc::clone(&state.lifecycle_flow);
        let _flow_guard = flow.lock().await;
        clock.lap("earlier command");

        // R3 (MAJOR-A belt): re-check liveness INSIDE the lock, mirroring `vpn_connect`'s R8 guard
        // which sits AFTER its `_flow_guard` (vpn.rs:1191). The ENTRY guard (top of this fn) reads status
        // OUTSIDE `lifecycle_flow`, so between it passing and this body acquiring the lock a RIVAL connect
        // (a second tray click, or a window `vpn_connect`) can have gone live and released the lock.
        // Proceeding would then run a FULL second connect whose `kill_stale_sidecar` reads the PID file the
        // rival just wrote and force-kills the rival's LIVE child mid-handshake. If a session is already
        // active here, bail — the rival owns the adapter.
        {
            let status_now = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
            let session_active = matches!(
                status_now,
                VpnStatus::Connecting
                    | VpnStatus::Connected
                    | VpnStatus::Reconnecting
                    | VpnStatus::Recovering
                    | VpnStatus::Disconnecting
            );
            if session_active {
                crate::logging::log_app(
                    "INFO",
                    "[tray] a session went live while awaiting lifecycle_flow — aborting this duplicate tray connect (MAJOR-A belt)",
                );
                return;
            }
        }

        // Phase 19 UAT (G-19-2, all-entry-points): bump the connection generation HERE — right
        // after the in-lock liveness re-check (which already bailed on an active session, so there
        // is no bump-after-refuse) and BEFORE emit Connecting and
        // kill_stale_sidecar + its 500ms sleep. The bump used to sit at the pre-spawn point (AFTER
        // kill_stale + the sleep), which was TOO LATE: a stale sidecar from a prior idle/failed
        // session, killed by kill_stale_sidecar, delivered its Terminated during the 500ms sleep
        // with `live == its captured generation`, so the F12 guard (terminated_arm_may_write_status)
        // let its non-zero exit write Error("sidecar-exit") onto this fresh Connecting — and the new
        // tray sidecar could never emit Connected through that stale Error (probe_task_may_emit gates
        // on Connecting/Reconnecting). Same root cause the window `vpn_connect` R8-block fix closes;
        // this is the tray entry point (owner rule: fix ALL paths to the same behaviour). Bumping
        // while holding the `sidecar_child` lock orders it before the reader task's Terminated
        // owns-check, which re-acquires that lock before it reads the live generation. `connect_
        // generation` (post-bump) is used for the connect-timeout watchdog / supervisor below.
        // (The FAB-R4 stamp is separately reset below; a tray connect never bails on it.)
        let connect_generation;
        {
            let _slot = state
                .sidecar_child
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            connect_generation = state.connection_generation.fetch_add(1, Ordering::SeqCst) + 1;
            // G-03.1-5 parity with `vpn_connect` (G-19-6 v2): record the config this connect
            // uses in AppState.config_path, at the same moment and under the same lock as the
            // generation bump — only after the refuse checks above, so a refused or duplicate
            // tray connect never repoints a live session. It is the sole source the
            // notification uses to NAME the server, and the next tray connect reuses it. The
            // requested spelling, not the canonical form: every reader of this pointer compares
            // it with manifest-form paths (same reason `respawn_sidecar` keeps the requested
            // string). `config_path` is a different mutex, so no deadlock with the slot lock.
            state.commit_live_config_path(&requested_config_path);
        }

        // 3.6 F-TRAY (F10): mirror the tray connect to the window so its active-config pointer + hero
        // follow the config the tray actually connected, instead of a stale/reverted FE pointer (the
        // "tray icon green while the tab shows all «Подключить» / no active card" split).
        //
        // Sent HERE — after the in-lock liveness re-check and the generation bump — so a tray
        // connect that was aborted as a duplicate never moves the window's active-config pointer
        // to a config that is not the live one. The payload names the path the window's cards
        // hold (the requested spelling), not the canonical `\\?\` form, which matched no card
        // (gap G-03.1-5). Carries origin + the config PATH only — paths already cross this
        // boundary via the config commands; no secret (D-29).
        app.emit(
            "vpn-flow",
            tray_connect_flow_payload(&requested_config_path),
        )
        .ok();

        // R3 (MAJOR-A): emit `Connecting` FIRST, before anything slow. While the status is still
        // `Disconnected` the user sees nothing happen, and an impatient second «Подключить» click passes
        // the entry R8 guard (which reads status OUTSIDE `lifecycle_flow`) and queues a full second
        // connect.
        set_vpn_status(&app, &state, VpnStatus::Connecting, None);

        // Adapters of other VPN programs are looked for here as in `vpn_connect`: a connect from
        // the tray said nothing about them. Beside the connect, because PowerShell is slow.
        let app_bg = app.clone();
        std::thread::spawn(move || {
            crate::commands::vpn::emit_adapter_conflict_if_any(&app_bg);
        });

        // Kill stale sidecar processes; the pause gives the adapter of a killed core time to go.
        if kill_stale_sidecar() {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        clock.lap("stale core");
        // Runs beside the steps below; its verdict is recorded before the spawn.
        let preflight = crate::connect_prep::Preflight::start();

        // Resolve routing rules.
        //
        // D-02 (30.1 milestone review, blocker 2) — THE CLASS, NOT THE INSTANCE. The review named
        // `vpn_connect` and `respawn_sidecar`. This is a THIRD spawn door with the identical
        // defect: it used to default an unreadable `routing_rules.json` into an empty rule set and
        // connect anyway, so the tray reported a working tunnel over routing the user never asked
        // for. A fix that closed the two named doors and left this one open would mean the very
        // same lie, reachable by clicking the tray instead of the window.
        //
        // `Connecting` was emitted at :410, so the refusal must move the status off it — the same
        // rule the window path follows, through the same single mutator.
        let rules =
            match crate::commands::vpn::rules_load_outcome(routing_rules::load_routing_rules()) {
                Ok(rules) => rules,
                Err(reason) => {
                    crate::logging::log_app(
                    "ERROR",
                    "[tray] routing_rules.json could not be parsed — refusing the connect (D-02)",
                );
                    set_vpn_status(&app, &state, VpnStatus::Error, Some(reason.to_string()));
                    return;
                }
            };
        // FAB-R4 (review of Phase 14) — CONSUME the switch-authorized stamp on
        // this connect entry point too. A tray «Подключиться» is a fresh user-initiated
        // connect, NOT a switch destination, so it must NEVER bail on the stamp — but a
        // stamp left alive by an aborted switch (whose `vpn_connect(B)` never ran, so it
        // never consumed the stamp) must not survive PAST this connect into a later
        // `vpn_connect` and false-bail it. Resetting the stamp to the sentinel here makes
        // that leftover harmless (mirrors the consume-once reset `vpn_connect` performs at
        // its guard read). `swap` to keep it a single atomic op.
        state
            .switch_authorized_generation
            .swap(u64::MAX, Ordering::SeqCst);

        // Item 13: the tray connect reports skipped entries too — the tray is a spawn door like
        // any other, and a user who connects from it sees the same log panel.
        match routing_rules::prepare_and_apply_for_connect(
            &config_path,
            &rules,
            &geodata_state,
            Some(&app),
            &state.connection_generation,
            connect_generation,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                set_vpn_status(&app, &state, VpnStatus::Disconnected, None);
                return;
            }
            Err(e) => {
                crate::logging::log_app(
                    "ERROR",
                    &format!("[tray] routing policy preparation failed: {}", e.detail),
                );
                set_vpn_status(&app, &state, VpnStatus::Error, Some(e.reason.to_string()));
                return;
            }
        }
        clock.lap("rules");

        // Reset flags
        if let Ok(mut d) = state.disconnecting.lock() {
            *d = false;
        }
        // AUDIT-2026-06-11 #3: also clear the DURABLE user-disconnect intent, exactly
        // like `vpn_connect` does (T-31 contract: set by a disconnect, cleared by the
        // NEXT connect — on EVERY connect entry point). Without this a tray-started
        // session ran with a stale `true` from an earlier window disconnect, and the
        // reconnect supervisor's very first intent check aborted to a forced
        // Disconnected on the first drop — i.e. tray sessions silently lost ALL
        // auto-reconnect.
        state
            .user_disconnect_requested
            .store(false, Ordering::SeqCst);
        // Deep review of AUD-08, M-1: the per-attempt pre-flight verdict, measured HERE
        // exactly like `vpn_connect` measures it. The never-connected classifier
        // (`lifecycle::never_connected_exit_reason`) reads `last_preflight_offline` on every
        // failed start, and this door used to leave it untouched — a tray attempt then
        // inherited whatever the last WINDOW attempt measured, so an «offline» verdict from
        // an earlier attempt could name «Нет подключения к интернету» on a machine that is
        // online. Warning only, never a block (same reasoning as the window door: captive
        // and corporate networks fail this probe while the VPN still connects).
        preflight.record(&app, &state, connect_generation).await;
        clock.lap("own network");
        // CR-03: the connection-generation bump moved UP (Phase 19 UAT G-19-2) — to right after
        // the in-lock liveness re-check, BEFORE kill_stale_sidecar + the 500ms sleep — so a
        // superseded child's late Terminated is suppressed by F12 (see the long note above). It
        // still neutralizes a stale reconnect supervisor from a previous session (the
        // stale-actor guard), just earlier; `connect_generation` was captured there. Mirror of the
        // window `vpn_connect` R8-block fix and of Light's tray path.

        let child_arc = Arc::clone(&state.sidecar_child);
        let disc_arc = Arc::clone(&state.disconnecting);

        // 37.1 E-03: the core's level is decided inside `spawn_trusttunnel`
        // (`sidecar::core_level`), so this door passes the level it was asked for and cannot
        // forget the stored verbose setting.

        // AUDIT-2026-06-11 #5 / FIX-A (RC-2): snapshot the pre-VPN system DNS before the
        // tunnel comes up, mirroring `vpn_connect` (same direct sync calls in an async
        // body). The C++ sidecar flips system DNS on connect and is always hard-killed,
        // so without a baseline taken HERE a tray-started session has nothing to restore
        // on teardown — the machine stays pointed at the dead tunnel resolver. The
        // snapshot is self-guarded against overwriting an existing baseline, so a
        // reconnect can never capture the tunnel resolver as "pre-VPN".
        crate::dns_guard::snapshot_system_dns();
        crate::dns_guard::flush_dns_cache();
        clock.lap("dns");

        // One override seam (E-11) — MUST mirror vpn_connect (a tray-started session is a full
        // connect, so without the egress guard a tray user on a machine with a foreign virtual
        // adapter would still fail). A tray connect is a manual connect: it starts from the
        // profile's own settings (E-12, D-09, D-11), dropping whatever an earlier session or a
        // failover walk forced, BEFORE its own spawn config is prepared.
        let saved_profile = crate::session_override::read_profile_values(&config_path);
        let session_overrides = state.overrides_for_manual_connect(
            &crate::lifecycle::canonical_path_key(&requested_config_path),
            saved_profile.as_ref(),
        );
        // D-07: an open drop ends here as «you connected by hand», not at the next disconnect.
        state.end_open_drop_for_manual_connect(Some(&app));
        // LC-01: a connect of another server ends a planned restart of the session it replaces.
        state.end_planned_restart_for_connect(
            &crate::lifecycle::canonical_path_key(&requested_config_path),
            Some(&app),
        );
        // No window is showing the DNS dialog for this connect, so its plate carries the note.
        state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .windowless_connect = true;
        let mut prepared = match crate::session_override::prepare_spawn_config(
            &config_path,
            &session_overrides,
            crate::lifecycle::StepProtocol::Profile,
        ) {
            Ok(p) => p,
            Err(code) => {
                crate::logging::log_app(
                    "ERROR",
                    &format!("[tray_vpn_connect] spawn config refused: {code}"),
                );
                set_vpn_status(&app, &state, VpnStatus::Error, Some(code.to_string()));
                crate::commands::vpn::give_dns_back(&app, connect_generation);
                return;
            }
        };

        clock.lap("settings copy");
        crate::logging::log_app("INFO", &clock.line());

        // F-6: map the non-Send `Box<dyn StdError>` spawn error to a Send `String` BEFORE the match.
        // The Ok arm's new cancel-re-check kill (`kill_sidecar(child).await`) is an await point, and a
        // `match` keeps the scrutinee temporary (the whole Result, incl. its non-Send Err) alive
        // across the arm body — so without this the spawned task's future is no longer `Send`.
        let spawn_result = sidecar::spawn_trusttunnel(
            &app,
            &prepared.spawn_path,
            &log_level,
            child_arc,
            disc_arc,
            connect_generation,
        )
        .await
        .map_err(|e| e.to_string());
        match spawn_result {
            Ok(child) => {
                // The copy now lives exactly as long as this core, whichever branch drops the child.
                let mut child = child;
                child.override_copy = prepared.copy.take();
                eprintln!(
                    "[tray_vpn_connect] Sidecar spawned OK (PID {})",
                    child.child.pid()
                );
                // Same app.log line as the window door (vpn_connect): a tray session used to leave
                // no spawn record. A process id only (D-29).
                crate::logging::log_app(
                    "INFO",
                    &format!("Sidecar spawned OK (PID {})", child.child.pid()),
                );
                // 3.3 F-6: mirror vpn_connect's #19 post-spawn cancel re-check on the tray
                // path. `spawn_trusttunnel` is async; a tray/window disconnect can land (and complete)
                // WHILE the spawn is in flight — and even under the 3.3 lock the tray-DISCONNECT twin's
                // intent preamble + child-take run OUTSIDE the lock, so it can set the durable intent +
                // take None while THIS connect still holds the lock. Without this re-check the fresh
                // child is stored anyway → a live sidecar behind a Disconnected status (a zombie the
                // probe/watchdog then suppress, killed only by the next connect's stale-sweep). On
                // cancel: mark the kill intentional, kill the fresh child, write Disconnected, don't
                // store. Placed BEFORE save_sidecar_pid so the PID file never records a child we tear
                // down immediately.
                if crate::commands::vpn::connect_cancelled(
                    state.disconnecting.lock().map(|g| *g).unwrap_or(false),
                    state.user_disconnect_requested.load(Ordering::SeqCst),
                ) {
                    crate::logging::log_app(
                        "INFO",
                        "[tray] cancel observed after spawn — killing fresh child, not storing it (F-6, mirrors #19)",
                    );
                    if let Ok(mut d) = child.disconnecting.lock() {
                        *d = true;
                    }
                    sidecar::kill_sidecar(child).await.ok();
                    set_vpn_status(&app, &state, VpnStatus::Disconnected, None);
                    if let Ok(mut d) = state.disconnecting.lock() {
                        *d = false;
                    }
                    return;
                }
                // 3.6 F-TRAY: save the PID file for crash-cleanup fallback, exactly like vpn_connect
                // does — this was the drift the review found: a tray-started session had NO PID-file sweep,
                // so a crash between spawn and app-death could leave an orphan the next launch missed.
                crate::commands::vpn::save_sidecar_pid(child.child.pid());
                if let Ok(mut guard) = state.sidecar_child.lock() {
                    *guard = Some(child);
                }
                // What this session was started with (after the overrides), for the next drop (E-11).
                // LC-01: a spawn inside a planned restart is its reconnect.
                if let Ok(mut ctx) = state.session_context.lock() {
                    crate::session_override::record_spawn(&mut ctx, prepared.facts.take());
                    crate::session_override::note_planned_respawn(
                        &mut ctx,
                        std::time::Instant::now(),
                    );
                }
                set_vpn_status(&app, &state, VpnStatus::Connecting, None);

                // CR-03: arm the same 60s connect-timeout watchdog `vpn_connect` uses,
                // so a tray-started session that never completes the handshake escapes
                // "Connecting…" to an honest Error instead of hanging forever (D-05).
                // Generation-guarded with the value captured above.
                spawn_connect_timeout_watchdog(&app, connect_generation);
            }
            Err(e) => {
                if !crate::lifecycle::respawn_may_store(
                    connect_generation,
                    state.connection_generation.load(Ordering::SeqCst),
                    state.user_disconnect_requested.load(Ordering::SeqCst),
                ) {
                    return;
                }
                crate::commands::vpn::give_dns_back(&app, connect_generation);
                let msg = format!("Failed to start sidecar: {e}");
                eprintln!("[tray_vpn_connect] {msg}");
                crate::logging::log_app("ERROR", &msg);
                // Only a stable code goes to the window: it shows the English text of the system
                // as it is, and has its own words for a start that failed.
                let reason = (e == crate::lifecycle::CORE_VERSION_MISMATCH_REASON).then_some(e);
                set_vpn_status(&app, &state, VpnStatus::Error, reason);
            }
        }
    });
}

/// Cached tray icon rect — saved при right click, читается из
/// `tray_menu_reposition` когда frontend домерял content и просит
/// пересчитать позицию под новый size.
static TRAY_ICON_RECT: Mutex<Option<(f64, f64, f64, f64)>> = Mutex::new(None);

/// Compute anchored position для меню размера (mw×mh physical px) с
/// учётом icon rect (ix, iy, iw, ih — physical).
///
/// Anchor:
///   - horizontal: меню **справа от иконки** (left edge menu = right edge icon + gap),
///     fallback — слева от иконки если не помещается справа
///   - vertical: над иконкой (taskbar обычно снизу), fallback снизу
fn compute_menu_position(
    win: &tauri::WebviewWindow,
    ix: f64,
    iy: f64,
    iw: f64,
    ih: f64,
    mw: i32,
    mh: i32,
) -> (i32, i32) {
    let gap = 2_i32;
    let icon_left = ix as i32;
    let icon_right = (ix + iw) as i32;
    let icon_top = iy as i32;
    let icon_bottom = (iy + ih) as i32;

    let mut x = icon_right + gap;
    let mut y = icon_top - mh - gap;

    if let Ok(Some(monitor)) = win.primary_monitor() {
        let ms = monitor.size();
        let sw = ms.width as i32;
        let sh = ms.height as i32;

        if x + mw > sw - 4 {
            x = icon_left - mw - gap;
        }
        if x < 4 {
            x = 4;
        }
        if y < 4 {
            y = icon_bottom + gap;
        }
        if y + mh > sh - 4 {
            y = sh - mh - 4;
        }
    }
    (x, y)
}

/// Show custom tray context menu. Caches icon rect для последующего
/// `tray_menu_reposition` после auto-size измерения на фронте.
///
/// Dead reference per CLAUDE.md «Tray menu = native only» — Tauri issue
/// #13859 блокирует custom webview tray-menu в dark theme Win11. Оставлено
/// для возможного восстановления если upstream issue будет закрыт.
#[allow(dead_code)]
pub fn show_custom_tray_menu(
    app: &tauri::AppHandle,
    icon_x: f64,
    icon_y: f64,
    icon_w: f64,
    icon_h: f64,
) {
    let Some(win) = app.get_webview_window("tray-menu") else {
        return;
    };

    if let Ok(mut guard) = TRAY_ICON_RECT.lock() {
        *guard = Some((icon_x, icon_y, icon_w, icon_h));
    }

    // Fallback size до того как frontend измерит content и позовёт
    // tray_menu_reposition. Matches tauri.conf.json initial values.
    let scale = win.scale_factor().unwrap_or(1.0);
    let mw = (180.0 * scale) as i32;
    let mh = (130.0 * scale) as i32;

    let (x, y) = compute_menu_position(&win, icon_x, icon_y, icon_w, icon_h, mw, mh);
    let _ = win.set_position(tauri::PhysicalPosition::<i32> { x, y });
    let _ = win.show();
    let _ = win.set_focus();
}

/// Repositioner: frontend после useLayoutEffect замеряет content и
/// вызывает этот command с logical width/height. Пересчитываем position
/// под новый размер + applies setSize + setPosition.
#[tauri::command]
pub fn tray_menu_reposition(app: tauri::AppHandle, width: u32, height: u32) {
    let Some(win) = app.get_webview_window("tray-menu") else {
        return;
    };
    let rect = {
        let Ok(guard) = TRAY_ICON_RECT.lock() else {
            return;
        };
        *guard
    };
    let Some((ix, iy, iw, ih)) = rect else {
        return;
    };

    let scale = win.scale_factor().unwrap_or(1.0);
    let mw_phys = (width as f64 * scale).ceil() as i32;
    let mh_phys = (height as f64 * scale).ceil() as i32;

    let _ = win.set_size(tauri::LogicalSize::<u32> { width, height });
    let (x, y) = compute_menu_position(&win, ix, iy, iw, ih, mw_phys, mh_phys);
    let _ = win.set_position(tauri::PhysicalPosition::<i32> { x, y });
}

/// Apply native Windows 11 rounded corners через DwmSetWindowAttribute.
///
/// Работает без transparent (который сломан в dark theme Win11 — see
/// Tauri issue #13859). DWM рендерит rounded corners на самом окне,
/// независимо от CSS content внутри WebView. На Win10 и ниже — no-op
/// (атрибут unsupported, вызов просто вернёт HRESULT error).
///
/// Raw FFI (вместо `windows` crate) — чтобы HWND type не конфликтовал
/// с версией, которую использует Tauri 2 internally: Tauri пригвождён
/// к конкретной windows-crate версии, а cross-version HWND types в
/// Rust считаются разными нарошно даже если ABI identical.
///
/// 13-06: теперь ЖИВОЙ вызов — применяется к OPAQUE notification-plate окну в
/// `lib.rs .setup()`, чтобы round-corners без transparency обошли #13859 (transparent
/// Win11 dark window рендерится чёрным). Изначально был шаблоном для custom-webview
/// tray (native-only per CLAUDE.md); тот сценарий остаётся заблокированным #13859, но
/// сам DWM-шим здесь и переиспользуется плитой уведомления.
#[cfg(target_os = "windows")]
pub fn apply_win11_rounded_corners(win: &tauri::WebviewWindow) {
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attribute: u32,
            pv_attribute: *const core::ffi::c_void,
            cb_attribute: u32,
        ) -> i32;
    }
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_ROUND: u32 = 2;

    if let Ok(hwnd) = win.hwnd() {
        // hwnd — это `windows::Win32::Foundation::HWND` от Tauri-bundled
        // crate. Унифицируем через raw isize — FFI signature выше
        // принимает именно isize, совместимо с любой HWND newtype
        // обёрткой (tuple struct HWND(isize)).
        let raw: isize = hwnd.0 as isize;
        unsafe {
            let pref: u32 = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                raw,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &pref as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            );
        }
    }
}

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
pub fn apply_win11_rounded_corners(_win: &tauri::WebviewWindow) {}

/// Tauri command: menu item clicked — dispatches the action and hides
/// the menu window. Called from src/tray-menu.tsx React code.
#[tauri::command]
pub fn tray_menu_action(app: tauri::AppHandle, action: String) {
    match action.as_str() {
        "connect" => tray_vpn_connect(app.clone()),
        "disconnect" => tray_vpn_disconnect(app.clone()),
        // Shared restore path — show + unminimize + focus, so «Показать» from the custom tray
        // menu can never hand back a window that is visible but still minimized.
        "show" => restore_main_window_to_front(&app),
        // Asks the window first when an edit needs an answer (D-16); see unsaved_exit.rs.
        "quit" => crate::unsaved_exit::request_quit(&app),
        _ => {}
    }
}

/// Current VPN status for tray-menu initial render (before listener
/// catches any vpn-status event). Reads the single `vpn_status` owner (D-01)
/// instead of the legacy bool — enough to pick Connect vs Disconnect button label.
///
/// The `disconnecting` fallback is kept: "disconnecting" is a FE-local transient
/// label that the Rust enum never carries (D-09), so when `vpn_status` is still
/// `Disconnected` but the user just hit disconnect, the tray shows the transitional
/// label. Command NAME + `String` return are unchanged (frontend caller untouched).
#[tauri::command]
pub fn tray_menu_current_status(app: tauri::AppHandle) -> String {
    if let Some(state) = app.try_state::<AppState>() {
        let status = state
            .vpn_status
            .lock()
            .map(|g| *g)
            .unwrap_or(VpnStatus::Disconnected);
        match status {
            VpnStatus::Connected => return "connected".into(),
            VpnStatus::Connecting => return "connecting".into(),
            // 3.4 R-DCT: teardown-in-progress is now a real wire status — surface it directly
            // (supersedes the `disconnecting` bool fallback below, kept as a legacy backstop).
            VpnStatus::Disconnecting => return "disconnecting".into(),
            VpnStatus::Error => return "error".into(),
            // 02-20 status-UX split: surface the TRUE state from the tray-webview
            // snapshot so a tray menu opened mid-recovery/mid-reconnect shows the right
            // label, not the disconnected fallback and not a merged one. Each maps to
            // its OWN canonical wire string. The tray bucket/label refinement (yellow
            // for "reconnecting", red for "recovering") is Stage 3 of 02-20; this
            // backend mapping only keeps the strings honest + the build green here.
            VpnStatus::Recovering => return "recovering".into(),
            VpnStatus::Reconnecting => return "reconnecting".into(),
            VpnStatus::Disconnected => {}
        }
        if let Ok(d) = state.disconnecting.lock() {
            if *d {
                return "disconnecting".into();
            }
        }
    }
    "disconnected".into()
}

/// Current UI locale for tray-menu text.
#[tauri::command]
pub fn tray_menu_current_locale(app: tauri::AppHandle) -> String {
    get_locale(&app)
}

/// Can the user trigger VPN connect from tray? True если сохранён
/// config path (из AppState.config_path) или auto-detect найдёт файл.
/// False — «Подключиться» должен быть disabled: нечего подключать.
#[tauri::command]
pub fn tray_menu_has_config(app: tauri::AppHandle) -> bool {
    // The SAME resolver as tray_vpn_connect — если здесь true,
    // значит clicked "Подключиться" реально подключит VPN.
    let stored = app
        .try_state::<AppState>()
        .and_then(|s| stored_config_path(&s));
    resolve_tray_connect_target(
        stored,
        crate::commands::manifest::last_used_config_path,
        crate::commands::config::auto_detect_config,
    )
    .is_some()
}

/// Disconnect VPN from tray menu.
pub fn tray_vpn_disconnect(app: tauri::AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };

    // 3.6 F-TRAY (F10/F11): mirror the tray disconnect to the window at the START of the teardown so a
    // config switch in flight ABORTS its FE settle-park WITHOUT a revert (the user's disconnect wins —
    // no stuck amber, no phantom «остались на A» notice) and the window shows the teardown truthfully.
    // Origin only — no path, no secret (D-29).
    app.emit(
        "vpn-flow",
        serde_json::json!({ "action": "disconnect", "origin": "tray" }),
    )
    .ok();

    // AUDIT-2026-06-11 #2: mirror `vpn_disconnect`'s intent preamble UNCONDITIONALLY,
    // BEFORE the child slot is even inspected. Previously ALL bookkeeping (including
    // `disconnecting=true`) lived inside `if let Some(child)`, so a tray cancel during
    // a supervisor respawn gap was either a silent no-op or left no durable trace —
    // and the supervisor's next pre-attempt intent check happily reconnected against
    // the user's explicit cancel (the exact T-31 double-press bug, on the tray path).
    if let Ok(mut d) = state.disconnecting.lock() {
        *d = true;
    }
    // T-31: raise the DURABLE user-disconnect intent. Unlike the transient
    // `disconnecting` (cleared at the end of the task below — WR-01), this stays set
    // until the next connect, so a supervisor that re-reads intent AFTER this
    // disconnect completes still aborts instead of flipping the session back on.
    state
        .user_disconnect_requested
        .store(true, Ordering::SeqCst);
    // E-12: a tray disconnect is never a save-and-reconnect, so the session's overrides always end
    // with it (and a leftover save-and-reconnect raise is consumed, the tray disconnect wins).
    state.end_session_by_user(false, crate::drop_journal::EndedBy::Disconnect, Some(&app));
    // stale-actor guard: bump the generation so any in-flight
    // connect-timeout watchdog / supervisor attempt from the session being torn down
    // sees a mismatch and neutralizes itself (mirrors `vpn_disconnect`). 3.3 F-5: CAPTURE
    // the post-bump generation so the spawned task's DNS/hosts/status tail can re-check it — the
    // preamble + child-take run OUTSIDE the lock, so a vpn_connect(B) that WINS the lock race can
    // store a live B before this tail runs; the guard stops us from tearing B's state down.
    let teardown_generation = state.connection_generation.fetch_add(1, Ordering::SeqCst) + 1;

    let child = {
        // Poison-recovery instead of the old `else { return; }`: bailing here AFTER
        // the preamble above would leave `disconnecting` latched true forever.
        let mut guard = state
            .sidecar_child
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    // Captured before `child` moves into the task: the empty-slot path gates its
    // status write on the live status (see below), the kill path keeps the
    // unconditional Disconnected write it always had.
    let had_child = child.is_some();

    if let Some(ref child) = child {
        if let Ok(mut d) = child.disconnecting.lock() {
            *d = true;
        }

        // WR-06 / 3.4 R-DCT: kill_sidecar can take seconds (graceful wait + confirm-exit poll). The
        // tray icon AND the window are driven by vpn-status events, and previously no event fired
        // until the kill completed — so the UI kept showing the previous (e.g. green "connected")
        // state during the whole teardown while the menu text already said "Отключение...". Emit the
        // REAL `Disconnecting` wire status now (was an out-of-band `update_tray_icon` hack that only
        // moved the icon, leaving the window stale — F10 mechanism #1): the single mutator drives BOTH
        // the icon (via the status→icon handler) and the window truthfully. Kill path only; the
        // empty-slot path below writes Disconnected promptly, so a settled Error is never masked.
        set_vpn_status(&app, &state, VpnStatus::Disconnecting, None);
    }

    let app_clone = app.clone();
    tauri::async_runtime::spawn(async move {
        // 3.3 R-SERIAL (F13/F14): serialize this tray teardown against vpn_connect / vpn_disconnect and
        // the tray connect twin (shared lifecycle_flow) so the kill cannot interleave with a connect.
        // The preamble above already ran (fast sync cancel + generation bump); this gates the actual
        // kill. OwnedMutexGuard so it is held for the whole 'static task; if AppState is gone, proceed
        // ungated (best-effort teardown — a stuck lock must never strand a disconnect).
        let _flow_guard = match app_clone.try_state::<AppState>() {
            Some(state) => Some(Arc::clone(&state.lifecycle_flow).lock_owned().await),
            None => None,
        };
        let mut stop_failed = false;
        if let Some(child) = child {
            // D-08 lifecycle marker (8): sidecar killed on exit (tray quit path) —
            // fixed phrase, DEV-gated (D-11). Our own child C_A — killing it is idempotent (a
            // newer session's stale-sweep may have already reaped it), so it is safe to run
            // regardless of the generation guard below.
            sidecar::emit_killed_on_exit_marker(&app_clone);
            stop_failed = sidecar::kill_sidecar(child).await.is_err();
        }
        // Re-look up state inside the 'static task and route through the mutator.
        if let Some(state) = app_clone.try_state::<AppState>() {
            // 3.3 F-5: the preamble + child-take ran OUTSIDE the lock, so a vpn_connect(B)
            // that was already in flight can WIN this lock race — sweep C_A, reset the intent flags,
            // and store a live B — before this tail runs. If a NEWER session now owns the shared
            // state, restoring DNS / clearing hosts / writing Disconnected here would tear down B's
            // LIVE tunnel behind a "disconnected" UI (DNS restore under B's killswitch = no-DNS).
            // Re-check the generation bumped in the preamble: on mismatch SKIP the state-owning
            // teardown entirely — B's own connect owns the DNS/hosts/status now, and B's own later
            // teardown will restore them. (B's connect also already reset `disconnecting=false`.)
            let live_gen = state.connection_generation.load(Ordering::SeqCst);
            if !crate::lifecycle::is_current_generation(teardown_generation, live_gen) {
                // R2-4 (re-review): normally the newer session owns the DNS/hosts (its own
                // connect applied them; its later teardown restores them), so we skip. BUT if that
                // newer connect's SPAWN FAILED it left NO live child AND never restored the pre-VPN
                // DNS — the machine would stay on the dead tunnel resolver until the next user action.
                // So when the newer session has no live child, restore DNS here (safe: no tunnel to
                // break). Still skip the status write — the newer session owns vpn_status.
                let newer_has_live_child = state
                    .sidecar_child
                    .lock()
                    .map(|g| g.is_some())
                    .unwrap_or(false);
                if !newer_has_live_child {
                    crate::dns_guard::restore_system_dns();
                }
                crate::logging::log_app(
                    "INFO",
                    "[tray] disconnect superseded by a newer session — skipping status teardown (F-5/R2-4)",
                );
                return;
            }
            // A respawn that was under way at the click stores its core only after the slot was
            // emptied above. The lock and the generation say that it belongs to this session.
            let late = {
                let slot = state.sidecar_child.lock();
                slot.unwrap_or_else(|e| e.into_inner()).take()
            };
            let had_child = had_child || late.is_some();
            if let Some(late) = late {
                if let Ok(mut d) = late.disconnecting.lock() {
                    *d = true;
                }
                stop_failed |= sidecar::kill_sidecar(late).await.is_err();
            }
            // AUDIT-2026-06-11 #7: cleanup runs even when the child slot was empty — a tray cancel
            // mid-respawn / mid-recovery must still tear the session down (the supervisor's T-31
            // Aborted branch handles any in-flight respawn). Moved INSIDE the state block so the
            // generation guard above covers it (F-5): the resolver belongs to whichever session
            // is live. (DEFENDER-2026-09-03 removed a hosts-file cleanup that stood beside this
            // one; it cleaned a block no shipped build ever wrote — see routing_rules.rs for the
            // evidence.)
            // AUDIT-2026-06-11 #5 / FIX-A (RC-2): restore the pre-VPN system DNS, exactly like
            // `vpn_disconnect`. The hard-killed sidecar never restores it itself.
            crate::dns_guard::restore_system_dns();
            if stop_failed {
                set_vpn_status(
                    &app_clone,
                    &state,
                    VpnStatus::Error,
                    Some("disconnect-failed".to_owned()),
                );
                if let Ok(mut flag) = state.disconnecting.lock() {
                    *flag = false;
                }
                return;
            }
            // AUDIT-2026-06-11 #7: on the empty-slot path only write Disconnected
            // when the session is genuinely active (the supervisor/recovery states a
            // tray «Отмена» is cancelling). A settled Disconnected/Error stays put —
            // overwriting a terminal Error here would erase its reason for nothing.
            // R2-1 (re-review): `Disconnecting` is ACTIVE here too — when a rapid twin tray
            // disconnect already wrote «Отключение» and THIS surviving actor's slot is empty, the
            // settling Disconnected must still be written, else the wire strands on «Отключение».
            let write_disconnected = had_child || {
                let status_now = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
                matches!(
                    status_now,
                    VpnStatus::Connecting
                        | VpnStatus::Connected
                        | VpnStatus::Reconnecting
                        | VpnStatus::Recovering
                        | VpnStatus::Disconnecting
                )
            };
            if write_disconnected {
                set_vpn_status(&app_clone, &state, VpnStatus::Disconnected, None);
                // Same app.log line as the window door's vpn_disconnect: a tray session used to
                // leave no disconnect record. Fixed phrase (D-29).
                crate::logging::log_app("INFO", "VPN disconnected (origin=tray)");
            }
            // WR-01: clear the process-wide `disconnecting` intent flag after the
            // disconnect completes (mirrors `vpn_disconnect`). The sidecar's
            // Terminated arm already read `was_intentional == true` DURING the
            // `kill_sidecar` above, so resetting after the final Disconnected
            // status write cannot trigger a spurious reconnect. This prevents a
            // stale `true` from outliving the tray-initiated disconnect — and per
            // AUDIT-2026-06-11 #2/#7 it now runs on the empty-slot path too, so the
            // unconditional preamble can never strand the flag.
            if let Ok(mut d) = state.disconnecting.lock() {
                *d = false;
            }
        } else {
            // AppState gone (app shutting down): best-effort cleanup, nothing to gate or write.
            crate::dns_guard::restore_system_dns();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // ─── 30.1 regression defect 2: EVERY spawn door is path-confined, and there are three ───
    //
    // `tray_vpn_connect` applied neither `vpn_connect_path_guard` nor `validate_app_path` while
    // the window door and nine other IPC commands did. Two doors to the same action disagreed:
    // the window refused a config the tray would hand straight to the C++ core. Worse, the
    // window commits the UNVALIDATED path into `state.config_path` before its own guard runs,
    // so a refused window connect loads that path into the tray's only input.
    //
    // The test below is a CENSUS, not a spot check, and that is the whole point. Guarding the
    // one door the review named is how this defect was created: CA-2 (phase 17) closed
    // `vpn_connect` and `respawn_sidecar` — the two doors ITS review named — and the tray was
    // the door nobody counted. Plan 06 hit the identical shape on the corrupt-rules class and
    // answered it by pinning the site count. A fourth spawn door moves the number and this test
    // refuses to measure until somebody classifies it.

    /// Strip `//` line comments so a door discussed in prose is never counted as a door.
    /// Deliberately prefix-only (a `//` inside a string literal is not a comment) — the same
    /// simplification `vpn.rs`'s D-02 census makes, and safe here because no string literal in
    /// these three files contains `spawn_trusttunnel(`.
    fn strip_line_comments(src: &str) -> String {
        src.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The production half of a file: everything before its `#[cfg(test)]` module. A door named
    /// inside a test is not a door.
    fn production_half(src: &str) -> String {
        let src = strip_line_comments(src);
        match src.find("\n#[cfg(test)]") {
            Some(i) => src[..i].to_string(),
            None => src,
        }
    }

    /// Every `.rs` file under `src/`, walked at test time. A census that reads a hard-coded
    /// list of files can only ever find doors in the files somebody already thought of — which
    /// is the same blind spot, one level up, as guarding the doors a review happened to name.
    fn all_rust_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                all_rust_sources(&p, out);
            } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(p);
            }
        }
    }

    #[test]
    fn every_sidecar_spawn_door_is_path_confined_and_there_are_exactly_three() {
        let src_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        all_rust_sources(&src_root, &mut files);
        files.sort();
        assert!(
            files.len() > 10,
            "the source walk found only {} files — it did not reach the crate and this test is \
             measuring nothing (CANNOT MEASURE, not a pass)",
            files.len()
        );

        // Which file holds how many doors, and which confinement call each door file must carry.
        // `sidecar.rs` DEFINES the spawn and its signature is excluded from the count below, so
        // it is expected to hold zero calls and needs no guard of its own.
        let expected: &[(&str, usize, &str)] = &[
            ("commands/vpn.rs", 2, "vpn_connect_path_guard("),
            (
                "tray.rs",
                1,
                "crate::commands::paths::validate_app_path_canonical(",
            ),
        ];

        let mut found: Vec<(String, usize, String)> = Vec::new();
        let mut total = 0usize;
        for path in &files {
            let Ok(raw) = std::fs::read_to_string(path) else {
                continue;
            };
            let body = production_half(&raw);
            let n = body
                .matches("spawn_trusttunnel(")
                .count()
                .saturating_sub(body.matches("fn spawn_trusttunnel(").count());
            if n == 0 {
                continue;
            }
            total += n;
            let label = path
                .strip_prefix(&src_root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            found.push((label, n, body));
        }

        // THE COUNT. Three doors: the window connect, its reconnect twin, and the tray.
        assert_eq!(
            total,
            3,
            "the sidecar spawn-door census expected 3 doors and found {total}: {:?}. A NEW door \
             must be classified — does it confine its config path before spawning? — before this \
             test can speak again. Guarding only the doors a review happens to name is exactly \
             how the tray door stayed unguarded through the phase that closed the other two",
            found.iter().map(|(l, n, _)| (l, n)).collect::<Vec<_>>()
        );

        // EACH DOOR CARRIES A GUARD. The count alone is worthless: plan 02 proved that on the
        // fail2ban class, where an aggregate count stayed green while one of two doors was
        // reverted. Every door file is matched to its expected confinement call, and an
        // unexpected door FILE fails rather than passing unexamined.
        for (label, n, body) in &found {
            let Some((_, want_n, guard)) = expected.iter().find(|(l, _, _)| l == label) else {
                panic!(
                    "{label} holds {n} sidecar spawn door(s) and is not in the classified set. \
                     Add it with the confinement call it uses — an unclassified door is how CA-2 \
                     came to be missing on one of three paths"
                );
            };
            assert_eq!(
                n, want_n,
                "{label} must hold exactly {want_n} spawn door(s)"
            );
            assert!(
                body.contains(guard),
                "{label} has a sidecar spawn door but no path confinement (`{guard}`). An \
                 unguarded door hands the C++ core a config path from anywhere on disk, and the \
                 CA-2 control the rest of the codebase relies on is only as strong as its \
                 weakest door"
            );
            // The guard must run BEFORE the spawn — a confinement check after the fact is not a
            // confinement check. Positional, because there is no other way to say "before".
            let guard_at = body.find(guard).expect("asserted present above");
            let spawn_at = body
                .find("spawn_trusttunnel(")
                .expect("the door is why we are here");
            assert!(
                guard_at < spawn_at,
                "{label}: the path guard must run BEFORE the spawn, not after it"
            );
        }
        assert_eq!(
            found.len(),
            expected.len(),
            "every classified door file must actually hold its doors — found {:?}, expected {:?}",
            found.iter().map(|(l, n, _)| (l, n)).collect::<Vec<_>>(),
            expected.iter().map(|(l, n, _)| (l, n)).collect::<Vec<_>>()
        );
    }

    // Deep review of AUD-08, M-1: `last_preflight_offline` is read by the never-connected
    // classifier (`lifecycle::never_connected_exit_reason`) on EVERY failed start, but only the
    // window's `vpn_connect` used to write it. A tray connect therefore inherited whatever the
    // last window attempt measured — an «offline» verdict from an hour ago could turn a tray
    // attempt's server-unreachable failure into «Нет подключения к интернету» on a machine
    // that is online. Both fresh-connect doors must measure and record their OWN verdict, and
    // they must do it before the spawn that the verdict is about.
    #[test]
    fn both_fresh_connect_doors_record_their_own_preflight_verdict() {
        let look = "connect_prep::Preflight::start()";
        let store = "preflight.record(&app,&state,connect_generation)";
        for (label, raw) in [
            ("commands/vpn.rs", include_str!("commands/vpn.rs")),
            ("tray.rs", include_str!("tray.rs")),
        ] {
            // Squashed, so the needle matches however rustfmt wraps the method chain.
            let body = squashed(&production_half(raw));
            let store_at = body.find(store).unwrap_or_else(|| {
                panic!(
                    "{label} starts a fresh connect but never records its own pre-flight verdict \
                     (`{store}`) — the classifier would read a stale value left by an earlier \
                     attempt"
                )
            });
            // Begun before the routing data is prepared, so the connect does not wait for it.
            let look_at = body.find(look).expect("the look at the own network");
            let rules_at = body
                .find("prepare_and_apply_for_connect(&config_path")
                .expect("the rules step");
            assert!(look_at < rules_at, "{label}: the look begins too late");
            let spawn_at = body
                .find("spawn_trusttunnel(")
                .expect("the fresh-connect door is why this file is listed");
            assert!(
                store_at < spawn_at,
                "{label}: the pre-flight verdict must be recorded BEFORE the spawn it describes"
            );
        }
    }

    #[test]
    fn the_tray_door_spawns_through_the_seam_and_the_old_egress_wrapper_is_gone() {
        // E-11: the tray is the third spawn door; it shares the seam with the window connect and
        // the reconnect door. No production file may still call the old egress-only wrapper.
        let seam = format!("{}::{}", "session_override", "prepare_spawn_config");
        let body = tray_connect_body();
        assert!(
            body.contains(seam.as_str()),
            "tray_vpn_connect must spawn through the session override seam"
        );
        assert!(
            body.contains("override_copy"),
            "the copy must be handed to the child that reads it"
        );
        assert!(
            body.contains("record_spawn("),
            "the tray door must record the facts of what it spawned"
        );

        let old_call = format!("{}{}", "override_for_connect", "(");
        let src_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        all_rust_sources(&src_root, &mut files);
        assert!(
            files.len() > 10,
            "the source walk reached only {} files: CANNOT MEASURE",
            files.len()
        );
        for path in &files {
            let Ok(raw) = std::fs::read_to_string(path) else {
                continue;
            };
            assert!(
                !production_half(&raw).contains(old_call.as_str()),
                "{} still calls the removed egress-only wrapper; every door goes through the seam",
                path.display()
            );
        }
    }

    // ─── G-03.1-5: the tray tells the window the path IT knows, and only once the connect is real ───
    //
    // The tray door replaces its config path with the canonical form (`\\?\C:\…` on Windows) so
    // that validate and spawn resolve the string once. It used to broadcast that canonical form
    // in the `vpn-flow` connect event, and the window — whose cards hold the plain spelling —
    // found no card for it. The event must carry the string the window already knows (the
    // requested path, bound before canonicalisation), and it must be sent from inside the spawned
    // task AFTER the in-lock liveness re-check, so a connect aborted as a duplicate never moves
    // the window's active-config pointer.
    //
    // Positional over the production half, the style the spawn-door census above uses: the door
    // cannot be driven without a running app, so the ORDER of its statements is what is pinned.

    /// The body of `tray_vpn_connect` in the production half of this file.
    fn tray_connect_body() -> String {
        let prod = production_half(include_str!("tray.rs"));
        let start = prod
            .find("pub fn tray_vpn_connect(")
            .expect("tray_vpn_connect must exist in the production half");
        let rest = &prod[start..];
        // The function is top-level: its closing brace is the first `}` in column 0.
        let end = rest
            .find("\n}\n")
            .expect("tray_vpn_connect must end at column 0");
        rest[..end].to_string()
    }

    #[test]
    fn the_tray_door_logs_a_failed_start_and_hands_the_window_a_code_only() {
        let body = tray_connect_body();
        let failed = body
            .find("Failed to start sidecar: {e}")
            .expect("the message of a failed start");
        let arm = &body[failed..];
        assert!(arm.contains("log_app(\"ERROR\", &msg)"));
        assert!(arm.contains("CORE_VERSION_MISMATCH_REASON).then_some(e)"));
        assert!(!arm.contains("Some(e.to_string())"));
        // The refused path itself is not in the log.
        assert!(body.contains("connect_refusal_log_line(\"tray\", &e)"));
        assert!(!body.contains("config={config_path}"));
    }

    #[test]
    fn the_tray_door_computes_no_core_level_of_its_own() {
        // E-03: the level is decided inside `spawn_trusttunnel` (`sidecar::core_level`), so every
        // door, this one included, inherits the verbose setting. Needles use concat! so this test
        // never spells what it forbids.
        let local_binding = concat!("let sidecar", "_log_level");
        let old_mapping = concat!("\"error\" | ", "\"warn\" =>");
        let body = tray_connect_body();
        assert!(
            !body.contains(local_binding),
            "the tray door must not bind a level of its own"
        );
        assert!(
            !body.contains(old_mapping),
            "the tray door must not map the level itself"
        );
        let spawn_at = body.find("spawn_trusttunnel(").expect("the door spawns");
        let call = &body[spawn_at..];
        let call = &call[..call.find(')').expect("the spawn call closes")];
        assert!(
            call.contains("&log_level,"),
            "the tray door must pass the requested level straight to the spawn: {call}"
        );
    }

    #[test]
    fn the_tray_announces_the_requested_path_not_the_canonical_one() {
        let body = tray_connect_body();
        let requested_at = body.find("let requested_config_path").expect(
            "the tray door must bind `requested_config_path` — the spelling the window knows — \
             before the path is canonicalised",
        );
        let canonical_at = body
            .find("validate_app_path_canonical(")
            .expect("the door must keep its path confinement (CA-2)");
        assert!(
            requested_at < canonical_at,
            "`requested_config_path` must be bound BEFORE the canonical shadowing, or it would \
             capture the `\\\\?\\` form the window cannot match"
        );

        let emit_at = body
            .find("\"vpn-flow\"")
            .expect("the door must announce the connect");
        let window: String = body[emit_at..].chars().take(240).collect();
        assert!(
            window.contains("requested_config_path"),
            "the `vpn-flow` connect payload must carry `requested_config_path`, got: {window}"
        );
        assert!(
            !body.contains("\"configPath\": config_path"),
            "the canonical `config_path` must never be the announced spelling"
        );
    }

    #[test]
    fn the_tray_connect_payload_carries_the_requested_spelling_unchanged() {
        let payload = tray_connect_flow_payload("C:\\cfg\\b.toml");
        assert_eq!(payload["action"], "connect");
        assert_eq!(payload["origin"], "tray");
        assert_eq!(payload["configPath"], "C:\\cfg\\b.toml");
        // Origin + path only (D-29): no other key rides along.
        assert_eq!(payload.as_object().map(|o| o.len()), Some(3));
    }

    #[test]
    fn the_tray_announces_the_connect_only_after_the_in_lock_liveness_recheck() {
        let body = tray_connect_body();
        // The entry guard and the in-lock re-check both read `session_active`; the second
        // occurrence of the bail is the in-lock one (inside the spawned task).
        let first = body.find("if session_active {").expect("entry guard");
        let recheck_at = body[first + 1..]
            .find("if session_active {")
            .map(|i| first + 1 + i)
            .expect("the in-lock liveness re-check must exist inside the spawned task");
        let emit_at = body
            .find("\"vpn-flow\"")
            .expect("the door must announce the connect");
        assert!(
            emit_at > recheck_at,
            "the `vpn-flow` connect announcement must follow the in-lock re-check, so an aborted \
             duplicate tray connect cannot move the window's active-config pointer"
        );
        assert_eq!(
            body.matches("\"vpn-flow\"").count(),
            1,
            "the tray connect door announces exactly once"
        );
    }

    // ─── G-03.1-5 (03.1-05): which config the tray connects, and that it records it ───
    //
    // Two doors to «connect» must not disagree about the config. The window's `vpn_connect`
    // commits the config it connects into `AppState.config_path`; the tray never did, so with
    // the pointer empty the connect/error notification had no server name and the next tray
    // connect could not reuse the config. And with nothing stored the tray took the FIRST
    // `.toml` the folder scan found — a different server from the one the window lists on top.

    /// The body of a top-level function (by its `fn <name>(` header) in the production half.
    fn fn_body(name: &str) -> String {
        let prod = production_half(include_str!("tray.rs"));
        let start = prod
            .find(&format!("fn {name}("))
            .unwrap_or_else(|| panic!("{name} must exist in the production half"));
        let rest = &prod[start..];
        let end = rest
            .find("\n}\n")
            .unwrap_or_else(|| panic!("{name} must end at column 0"));
        rest[..end].to_string()
    }

    #[test]
    fn a_stored_config_wins_and_neither_fallback_is_consulted() {
        let got = resolve_tray_connect_target(
            Some("C:\\cfg\\stored.toml".into()),
            || panic!("last_used must not be consulted when a config is stored"),
            || panic!("auto_detect must not be consulted when a config is stored"),
        );
        assert_eq!(got, Some("C:\\cfg\\stored.toml".to_string()));
    }

    #[test]
    fn with_nothing_stored_the_manifest_last_used_config_is_connected() {
        let got = resolve_tray_connect_target(
            None,
            || Some("C:\\cfg\\last.toml".into()),
            || panic!("auto_detect must not be consulted when the manifest names a config"),
        );
        assert_eq!(got, Some("C:\\cfg\\last.toml".to_string()));
    }

    #[test]
    fn with_nothing_stored_and_no_marker_the_first_detected_config_is_the_last_resort() {
        let got = resolve_tray_connect_target(None, || None, || Some("C:\\cfg\\first.toml".into()));
        assert_eq!(got, Some("C:\\cfg\\first.toml".to_string()));
    }

    #[test]
    fn with_no_config_anywhere_there_is_no_target() {
        assert_eq!(resolve_tray_connect_target(None, || None, || None), None);
    }

    // WR-01: the stored pointer is filtered by existence BEFORE it enters the resolver, so a
    // deleted config falls through to the manifest's last-used entry.

    /// A path in the temp dir that is unique to this test run and does not exist.
    fn missing_config_path(tag: &str) -> String {
        std::env::temp_dir()
            .join(format!("tt-wr01-{}-{tag}.toml", std::process::id()))
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn a_stored_pointer_to_a_deleted_file_is_dropped() {
        let gone = missing_config_path("gone");
        assert!(
            !std::path::Path::new(&gone).exists(),
            "fixture must not exist"
        );
        assert_eq!(keep_existing_config(Some(gone)), None);
    }

    #[test]
    fn a_stored_pointer_to_an_existing_file_is_kept() {
        let present =
            std::env::temp_dir().join(format!("tt-wr01-{}-present.toml", std::process::id()));
        std::fs::write(&present, "x").expect("write fixture");
        let path = present.to_string_lossy().into_owned();
        let got = keep_existing_config(Some(path.clone()));
        std::fs::remove_file(&present).ok();
        assert_eq!(got, Some(path));
    }

    #[test]
    fn nothing_stored_stays_nothing() {
        assert_eq!(keep_existing_config(None), None);
    }

    #[test]
    fn a_deleted_stored_config_falls_through_to_the_manifest_last_used_entry() {
        let got = resolve_tray_connect_target(
            keep_existing_config(Some(missing_config_path("fallthrough"))),
            || Some("C:\\cfg\\last.toml".into()),
            || panic!("auto_detect must not be consulted when the manifest names a config"),
        );
        assert_eq!(got, Some("C:\\cfg\\last.toml".to_string()));
    }

    #[test]
    fn the_connect_door_and_the_menu_state_filter_the_stored_pointer_through_one_helper() {
        for name in ["tray_vpn_connect", "tray_menu_has_config"] {
            let body = fn_body(name);
            assert!(
                body.contains("stored_config_path("),
                "{name} must read the stored pointer through stored_config_path, so a deleted \
                 config is dropped the same way at both doors"
            );
            assert!(
                !body.contains("config_path.lock()"),
                "{name} must not read AppState.config_path by hand, bypassing the existence filter"
            );
        }
    }

    #[test]
    fn the_connect_door_and_the_menu_state_share_one_resolver() {
        for name in ["tray_vpn_connect", "tray_menu_has_config"] {
            let body = fn_body(name);
            assert!(
                body.contains("resolve_tray_connect_target("),
                "{name} must resolve the target through resolve_tray_connect_target, so an enabled \
                 «Подключить» always connects what it promises"
            );
            assert!(
                !body.contains("auto_detect_config()")
                    && !body.contains("or_else(crate::commands::config::auto_detect_config)"),
                "{name} must not repeat the stored → folder-scan resolution by hand"
            );
        }
    }

    #[test]
    fn the_tray_records_the_connected_config_together_with_the_generation_bump() {
        let body = tray_connect_body();
        let first = body.find("if session_active {").expect("entry guard");
        let recheck_at = body[first + 1..]
            .find("if session_active {")
            .map(|i| first + 1 + i)
            .expect("the in-lock liveness re-check must exist inside the spawned task");
        let bump_at = body
            .find("connection_generation.fetch_add(")
            .expect("the connect bump must exist");
        let commit_at = body
            .find("commit_live_config_path(&requested_config_path)")
            .expect(
                "the tray must record the config it connects in AppState.config_path, like \
                 vpn_connect does — the notification names its server from it",
            );
        let spawn_at = body.find("spawn_trusttunnel(").expect("the door spawns");
        assert!(
            commit_at > recheck_at,
            "the pointer is committed only after the in-lock re-check, so a refused or duplicate \
             tray connect cannot repoint a live session"
        );
        assert!(
            commit_at > bump_at && commit_at - bump_at < 300,
            "the pointer is committed in the same locked block as the generation bump"
        );
        assert!(
            commit_at < spawn_at,
            "the pointer is committed before the spawn"
        );
    }

    // ─── G-03.1-5 (03.1-05): the tray trail in app.log matches the window's ───
    //
    // A tray session left no `VPN connect: config=…`, no `Sidecar spawned OK` and no `VPN
    // disconnected` line in app.log (the window door writes all three), so a tray-started
    // session could only be reconstructed from indirect evidence. The lines go to app.log via
    // `log_app` — the debug stream — and carry a level and a PID only, never a config path, config
    // contents, never a password, and never the activity-log / `vpn-log` channel (D-29).

    /// Whitespace removed, so a needle matches however rustfmt wraps the call.
    fn squashed(s: &str) -> String {
        s.chars().filter(|c| !c.is_whitespace()).collect()
    }

    #[test]
    fn the_tray_connect_logs_the_config_it_connects_before_the_path_guard() {
        let body = squashed(&tray_connect_body());
        let line = squashed("log_app(\"INFO\", &format!(\"VPN connect: requested");
        let line_at = body.find(&line).expect(
            "the tray connect must write `VPN connect: requested…` to app.log, the prefix the window door writes",
        );
        let line_end = line_at + body[line_at..].find(';').expect("the call ends");
        assert!(
            !body[line_at..line_end].contains("requested_config_path"),
            "D-29: the connect line names no config path"
        );
        assert!(
            body.contains(&squashed("log_level={log_level}, origin=tray")),
            "the line names the log level and is tagged origin=tray"
        );
        let guard_at = body
            .find("validate_app_path_canonical(")
            .expect("the door keeps its path confinement");
        assert!(
            line_at < guard_at,
            "the connect line is written before the path guard, so a refused connect is on record too"
        );
        let level_at = body.find("letlog_level").expect("log_level is read");
        assert!(
            level_at < line_at,
            "log_level is read before the connect line that reports it"
        );
    }

    #[test]
    fn the_tray_connect_logs_the_spawned_pid_in_the_ok_arm() {
        let body = squashed(&tray_connect_body());
        let ok_at = body.find("Ok(child)=>").expect("the spawn Ok arm");
        let line = squashed("log_app(\"INFO\", &format!(\"Sidecar spawned OK (PID");
        let line_at = body.find(&line).expect(
            "the Ok arm must write `Sidecar spawned OK (PID n)` to app.log like the window door",
        );
        assert!(line_at > ok_at, "the PID line belongs to the spawn Ok arm");
    }

    #[test]
    fn the_tray_disconnect_logs_where_it_writes_disconnected() {
        let body = squashed(&fn_body("tray_vpn_disconnect"));
        let block_at = body
            .find("ifwrite_disconnected{")
            .expect("the branch that writes Disconnected");
        let block_end = block_at + body[block_at..].find('}').expect("the branch closes");
        let block = &body[block_at..block_end];
        let write_at = block
            .find("set_vpn_status(&app_clone,&state,VpnStatus::Disconnected")
            .expect("the branch writes Disconnected");
        let line_at = block
            .find(&squashed("log_app(\"INFO\", \"VPN disconnected"))
            .expect(
                "the tray disconnect must write `VPN disconnected` to app.log inside the branch \
                 that writes Disconnected — the window door writes it after its teardown",
            );
        assert!(
            line_at > write_at,
            "the line follows the Disconnected write"
        );
    }

    #[test]
    fn no_tray_log_line_carries_a_config_path_into_the_activity_log() {
        // D-29: the activity log / `vpn-log` channel never receives a path or user text. The tray
        // has no such call today; this pins that a config path never joins one.
        let prod = squashed(&production_half(include_str!("tray.rs")));
        for channel in ["emit_log(", "write_activity_log", "\"vpn-log\""] {
            for (at, _) in prod.match_indices(channel) {
                let window: String = prod[at..].chars().take(400).collect();
                assert!(
                    !window.contains("config_path"),
                    "a `{channel}` call in tray.rs mentions a config path — paths go to app.log \
                     (log_app) only, never the activity log (D-29): {window}"
                );
            }
        }
    }

    // Tray left-click decision — the fix for "a second tray click brings the window back still
    // minimized". The live handler lives inside a `TrayIconEvent` that no test can build, so the
    // decision was extracted into `decide_tray_click` and the flag combinations are pinned here. The
    // handler is now a thin caller of this function.

    #[test]
    fn a_tray_click_hides_the_window_the_user_was_in() {
        // The only state that should hide: really on screen (visible, not minimized) and used last.
        assert_eq!(decide_tray_click(true, false, true), TrayClick::HideToTray);
    }

    #[test]
    fn a_tray_click_brings_an_open_window_from_behind_others_to_the_front() {
        // Hiding it here looked like a click that did nothing.
        assert_eq!(
            decide_tray_click(true, false, false),
            TrayClick::RestoreToFront
        );
    }

    #[test]
    fn a_tray_click_restores_a_hidden_window() {
        // Hidden in the tray → the click brings it back.
        assert_eq!(
            decide_tray_click(false, false, false),
            TrayClick::RestoreToFront
        );
    }

    #[test]
    fn a_tray_click_restores_a_minimized_window_instead_of_hiding_it() {
        // THE reported bug. On Windows a minimized window still reports is_visible() == true, so
        // the old visibility-only predicate hid it here — the window vanished as if closed and the
        // user needed a SECOND click to get it back (still minimized). Minimized must restore.
        assert_eq!(
            decide_tray_click(true, true, false),
            TrayClick::RestoreToFront
        );
    }

    #[test]
    fn a_tray_click_restores_a_window_that_is_both_hidden_and_minimized() {
        // Hidden while minimized (hide() from the minimized state) — the state the second click
        // used to land in. It must restore, and the restore path unminimizes as well as shows.
        assert_eq!(
            decide_tray_click(false, true, false),
            TrayClick::RestoreToFront
        );
    }

    #[test]
    fn only_a_window_on_screen_is_ever_hidden_by_a_tray_click() {
        // Whole truth table in one guard: hide is reachable from exactly one input combination.
        for flags in 0..8 {
            let (visible, minimized, used_last) = (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
            let expected = if visible && !minimized && used_last {
                TrayClick::HideToTray
            } else {
                TrayClick::RestoreToFront
            };
            assert_eq!(
                decide_tray_click(visible, minimized, used_last),
                expected,
                "visible={visible} minimized={minimized} used_last={used_last}"
            );
        }
    }

    // Phase 19 (19-01, Bug 1 / D-04) — lock the status→tray-icon bucket mapping that the
    // gray-on-acknowledge chain depends on. When the desktop error plate's × acknowledges
    // (`clear_vpn_error` → `Error → Disconnected` → `vpn-status` emit → lib.rs listener →
    // `update_tray_icon("disconnected")`), the icon MUST land in the gray `"off"` bucket, never
    // stay in the red `"error"` bucket. `status_bucket` is the pure function that decides this;
    // pinning its mapping here is the automated proof of the D-04 "gray, not stuck red" contract
    // (the live-tray render is the Manual-Only item — the bucket math is what makes it correct).

    #[test]
    fn status_bucket_maps_error_to_the_red_bucket() {
        // A live connection error → the dedicated red shield glyph (02-22 redesign).
        assert_eq!(status_bucket("error"), "error");
    }

    #[test]
    fn status_bucket_maps_disconnected_to_the_gray_off_bucket() {
        // D-04: the post-acknowledge status is `disconnected`; it must resolve to the gray
        // `"off"` bucket so the tray icon turns gray the moment the error is acknowledged —
        // never left red. This is the exact bucket the acknowledge chain drives the icon into.
        assert_eq!(status_bucket("disconnected"), "off");
    }

    #[test]
    fn status_bucket_never_leaves_a_non_error_status_in_the_red_bucket() {
        // Guard the D-04 invariant across every non-error status: only a genuine `error` may
        // land in the red bucket. A stuck-red tray after a non-error transition is exactly the
        // bug this phase fixes — so no non-error status may ever map to `"error"`.
        for status in [
            "connected",
            "connecting",
            "reconnecting",
            "recovering",
            "disconnected",
            "disconnecting",
            "unknown-future-status",
        ] {
            assert_ne!(
                status_bucket(status),
                "error",
                "non-error status {status:?} must never resolve to the red bucket",
            );
        }
    }
}

#[cfg(test)]
mod held_tray_tests {
    use super::*;

    const HELD_RU: &str = "TrustTunnel Pro — Нет связи, интернет закрыт";
    const HELD_EN: &str = "TrustTunnel Pro — No connection, internet closed";

    #[test]
    fn a_held_active_status_shows_no_connection_and_a_working_disconnect() {
        for status in ["reconnecting", "recovering", "connecting"] {
            assert_eq!(
                tray_menu_texts(status, true, true),
                ("Нет связи", "disconnect", "Отключить", true),
                "{status}"
            );
            assert_eq!(
                tray_menu_texts(status, true, false),
                ("No connection", "disconnect", "Disconnect", true),
                "{status}"
            );
        }
    }

    #[test]
    fn a_status_without_a_hold_keeps_its_old_texts() {
        assert_eq!(
            tray_menu_texts("reconnecting", false, true),
            ("Переподключение...", "disconnect", "Отмена", true)
        );
        assert_eq!(
            tray_menu_texts("reconnecting", false, false),
            ("Reconnecting...", "disconnect", "Cancel", true)
        );
        assert_eq!(
            tray_menu_texts("connected", true, true),
            ("Подключен", "disconnect", "Отключить", true)
        );
        assert_eq!(
            tray_menu_texts("disconnected", true, true),
            ("Отключен", "connect", "Подключить", true)
        );
        assert_eq!(
            tray_menu_texts("error", true, false),
            ("Error", "connect", "Connect", true)
        );
    }

    #[test]
    fn the_held_tooltip_says_the_internet_is_closed() {
        assert_eq!(tray_tooltip("reconnecting", true, true), HELD_RU);
        assert_eq!(tray_tooltip("reconnecting", true, false), HELD_EN);
        assert_eq!(tray_tooltip("recovering", true, true), HELD_RU);
        assert_eq!(
            tray_tooltip("reconnecting", false, true),
            "TrustTunnel Pro — Переподключение..."
        );
        assert_eq!(
            tray_tooltip("connected", true, false),
            "TrustTunnel Pro — Connected"
        );
        assert_eq!(
            tray_tooltip("disconnected", false, true),
            "TrustTunnel Pro — Отключен"
        );
        assert_eq!(
            tray_tooltip("error", true, true),
            "TrustTunnel Pro — Ошибка"
        );
    }

    #[test]
    fn the_hold_keeps_the_existing_yellow_icon_bucket() {
        assert_eq!(status_bucket("reconnecting"), "reconnect");
    }

    #[test]
    fn held_quit_needs_no_confirmation() {
        // D-14: «Выход» during a hold just exits; the hold ends with the app.
        assert_eq!(
            crate::unsaved_exit::quit_decision(true, false, false, false),
            crate::unsaved_exit::QuitDecision::ExitNow
        );
    }

    /// Production code only: no comment lines, nothing from the test modules.
    fn production_half(src: &str) -> String {
        let src = src.replace("\r\n", "\n");
        let production = src.split("\n#[cfg(test)]").next().unwrap_or("");
        production
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn body_of(src: &str, head: &str) -> String {
        let from = src.find(head).unwrap_or_else(|| panic!("`{head}` is gone"));
        // The production half has no trailing newline, so the last function needs one to end on.
        let rest = format!("{}\n", &src[from..]);
        rest[..rest.find("\n}\n").expect("end of the function")].to_string()
    }

    #[test]
    fn the_tray_disconnect_ends_the_hold_before_its_first_status_write() {
        let tray = production_half(include_str!("./tray.rs"));
        let vpn = production_half(include_str!("./commands/vpn.rs"));
        let disconnect = body_of(&tray, "pub fn tray_vpn_disconnect(");
        // (a) the first status write is a set_vpn_status call, with no direct lock before it
        let first_write = disconnect
            .find("set_vpn_status(")
            .expect("the tray's first status write");
        assert!(
            !disconnect[..first_write].contains("vpn_status.lock()"),
            "no status assignment precedes the first set_vpn_status"
        );
        // (b) that call reaches the one writer
        assert!(body_of(&vpn, "pub fn set_vpn_status(").contains("set_vpn_status_inner("));
        assert!(
            body_of(&vpn, "pub fn set_vpn_status_inner(").contains("write_vpn_status_and_emit(")
        );
        // (c) the writer's guard ends the hold before its first status lock, or the tray does
        let writer = body_of(&vpn, "\nfn write_vpn_status_and_emit(");
        let guarded = match (
            writer.find("releases_hold("),
            writer.find("set_held("),
            writer.find("vpn_status.lock()"),
        ) {
            (Some(check), Some(release), Some(lock)) => check < release && release < lock,
            _ => false,
        };
        let fallback = disconnect
            .find("set_held(")
            .is_some_and(|release| release < first_write);
        assert!(
            guarded || fallback,
            "neither the writer's guard nor the tray ends the hold before the first status write"
        );
    }

    #[test]
    fn the_tray_first_write_releases_the_hold() {
        assert!(crate::commands::vpn::releases_hold(
            VpnStatus::Disconnecting
        ));
    }

    #[test]
    fn the_quit_arm_stays_a_plain_request_quit() {
        let tray = production_half(include_str!("./tray.rs"));
        let arm = body_of(&tray, "pub fn tray_menu_action(");
        assert!(arm.contains("\"quit\" => crate::unsaved_exit::request_quit(&app),"));
    }
}
