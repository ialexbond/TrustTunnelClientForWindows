//! App-level settings persisted on the Rust side (D-12).
//!
//! Why a new module instead of reusing something existing: before Phase 23 every backend-known
//! setting used one of two ad-hoc mechanisms — a marker FILE in the data root (`.start_minimized`
//! in `lib.rs`, `.enable_logs` in `logging.rs`) or a runtime mirror pushed from the frontend's
//! `localStorage` (the notifications gate in `lib.rs`). Neither works for the geodata auto-update
//! toggle:
//!
//! - The marker-file mechanism means "file absent = OFF". The toggle must default to **ON**
//!   (D-13), and every existing install lacks the file — so that mechanism would ship the feature
//!   switched off for everybody. An inverted marker (`.geodata_autoupdate_off`) would work but
//!   reads as a trap and does not extend to a second setting.
//! - The localStorage mirror is unreachable from a background task: the scheduler runs with no
//!   window open, possibly before any webview has ever mounted this session.
//!
//! So: one small JSON in `user_data_dir()`, modelled on `active_groups.json`
//! (`geodata.rs`), holding a struct rather than a single boolean — the next Rust-side setting
//! extends `AppSettings` instead of adding a fourth persistence mechanism.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Settings the Rust side owns and can read with no window open.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    /// D-13 — governs the whole automatic geodata path (check + download + deferred apply).
    /// Default **ON**: a missing file, a missing key, and a corrupt file all resolve to `true`,
    /// so the feature is live on every existing install with no migration step.
    #[serde(default = "default_true")]
    pub geodata_auto_update: bool,

    /// 27 D-06 — the «Авто-режим» master toggle, as the Rust connectivity monitor sees it.
    ///
    /// Lives here rather than in `localStorage` because the failover monitor runs with no window
    /// open, possibly before any webview has mounted this session — the exact unreachability this
    /// module's header names. `localStorage` stays the UI-facing store and mirrors into this file
    /// on every write (`useAppSettings`), so the two never disagree for longer than one IPC hop.
    ///
    /// Default **OFF**, the opposite polarity from `geodata_auto_update` above — see the `Default`
    /// impl for why.
    #[serde(default)]
    pub failover_enabled: bool,

    /// 27 D-08 — config ids the user has opted OUT of the failover queue (`ConfigEntry.id`, which
    /// is stable across renames; never a path and never a display name).
    ///
    /// An exclusion set rather than an inclusion set so a newly added server participates by
    /// default: the alternative silently leaves every new config out of the queue until the user
    /// finds the switch. Ids carry no secret — they already cross the IPC boundary via the config
    /// commands (D-29).
    ///
    /// Never validated against the manifest on read (T-28-04). The set is only ever *matched
    /// against* the config list when the queue is built, so an id naming a config that no longer
    /// exists simply matches nothing. Validating here would mean deleting a config could silently
    /// re-enrol a server the user had opted out of, if that config ever came back.
    #[serde(default)]
    pub failover_excluded_ids: Vec<String>,

    /// 36 D-01 — the failover ORDER: `ConfigEntry.id`s in the sequence the user arranged in
    /// «Переключаться на другой сервер при потере связи». Stored here, apart from the manifest, so
    /// reordering that list no longer reorders «Подключение».
    ///
    /// Never validated on read (T-28-04 pattern) and never written back by a read: it is reconciled
    /// against the live manifest only where it is used (`lifecycle::effective_failover_order`), so
    /// an id naming a deleted config is inert and an empty list means manifest order. The lenient
    /// deserializer reads anything that is not a list of strings as empty, so a hand-edited value
    /// cannot reset the rest of the file (T-36-02).
    #[serde(default, deserialize_with = "lenient_id_list")]
    pub failover_order: Vec<String>,

    /// The user's autostart CHOICE — did they ask the app to start with Windows?
    ///
    /// Owner bug (2026-08-26, «Запуск вместе с системой не работает»): until this field existed,
    /// the ONLY record of the choice was the `HKCU\...\CurrentVersion\Run` registry value itself —
    /// and Tauri's NSIS uninstaller deletes exactly that value whenever it runs outside update
    /// mode (a version-upgrade install, a full uninstall→reinstall, or the «Удалить перед
    /// установкой» radio on a same-version reinstall). Registry forensics on a real Windows install
    /// showed the wipe signature precisely: the `StartupApproved\Run` companion values the plugin
    /// writes were still present and «enabled», while the `Run` values were gone. The user's
    /// choice silently evaporated with them; nothing ever re-asserted it, so the app just stopped
    /// starting with Windows and the switch read OFF again.
    ///
    /// `Option`, not `bool`: `None` means «the user never touched the switch», and the startup
    /// reconcile (`autostart::reconcile_autostart_on_startup`) must do NOTHING in that case —
    /// inventing either polarity would flip a setting the user never expressed an opinion on.
    /// Fails to `None` on absent/corrupt files for the same reason (a third failure direction
    /// next to geodata's fail-open and failover's fail-closed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autostart_enabled: Option<bool>,

    /// 36 D-17 / E-17 — config ids for which the user chose «Больше не спрашивать для этого
    /// сервера» on the DNS warning (`ConfigEntry.id`; never a path and never a name).
    ///
    /// The choice belongs to one server only: it never silences the warning for another id, and
    /// deleting the server removes its id (`prune_failover_ids_at` prunes every id-keyed set in the
    /// file). Written only for ids the manifest lists. Fails to an empty set, so a damaged value
    /// can only bring the warning back, never hide it.
    #[serde(default, deserialize_with = "lenient_id_list")]
    pub dns_warning_dismissed_ids: Vec<String>,

    /// 37.1 D-19 — the client's verbose log mode. When on, the next core start runs at the `debug`
    /// level (`sidecar::core_level` is the one place that reads it), so a drop or the D-17 DNS
    /// capture shows the core's own detail.
    ///
    /// Switched by hand only, never by the app on its own, read at spawn time only (a running core
    /// is never touched), and kept across restarts. Default **OFF** and fails to OFF on an absent
    /// key or a damaged file: a verbose log is longer and holds more of the user's traffic names,
    /// so it must never turn itself on.
    #[serde(default)]
    pub client_verbose: bool,

    /// 37.1 D-13 — the size cap, in megabytes, of app.log and sidecar.log (each, plus one backup).
    /// One of `LOG_MAX_MB_CHOICES`; an absent key reads as today's 5 MB. The writer re-reads it at
    /// every rotation check, so a change applies without a restart.
    #[serde(default = "default_log_max_mb")]
    pub log_max_mb: u32,

    /// 37.1 D-13 — how many days the client keeps log lines. One of `LOG_KEEP_DAYS_CHOICES`; an
    /// absent key reads as 30.
    #[serde(default = "default_log_keep_days")]
    pub log_keep_days: u32,

    /// 41 D-36 — the hotspot of Windows shares the VPN while the VPN runs. Default on, and on for an
    /// absent key or a damaged file: that is what a hotspot beside a VPN is expected to do.
    #[serde(default = "default_true")]
    pub hotspot_sharing: bool,

    /// The resolver of Windows asks only over the tunnel while the VPN runs (`block_outside_dns` of
    /// the core). One switch for every connection, because where names are asked is a matter of this
    /// computer and not of a server. Read at each start of a core
    /// (`session_override::prepare_spawn_config`); a running core is never touched.
    ///
    /// Default **OFF**, and off for an absent key or a damaged file: names that only the router or a
    /// company server knows are not found while it is on.
    #[serde(default)]
    pub dns_inside: bool,
}

fn default_true() -> bool {
    true
}

/// Reads an id list without ever failing the whole file: a JSON array keeps its string items,
/// anything else (a number, an object, null) is an empty list. A plain `Vec<String>` field would
/// fail the entire decode on a garbled value and `load_app_settings_from` would then fall back to
/// the defaults, silently reverting every other setting.
fn lenient_id_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::Array(items) => items
            .into_iter()
            .filter_map(|item| match item {
                serde_json::Value::String(id) => Some(id),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    })
}

// Hand-written, NOT `#[derive(Default)]`: the derived impl would give `false` for a bool field and
// silently invert the required default-ON semantics (D-13). This impl is what `load_app_settings`
// falls back to on every read error, so getting it wrong would ship the feature switched off.
//
// The two families deliberately fail in OPPOSITE directions, which is the thing to be careful about
// when extending this impl:
//   - `geodata_auto_update` fails OPEN (absent/corrupt → ON). A missed background download is
//     harmless, and defaulting OFF would have shipped the feature dead for every existing install.
//   - `failover_*` fails CLOSED (absent/corrupt → OFF, nothing excluded). The frontend default has
//     always been OFF (`APP_SETTINGS_DEFAULTS.masterOn`), and a fresh or hand-corrupted install that
//     started switching servers on its own — changing the user's exit country without being asked —
//     is a behaviour nobody asked for. A truncated file must never resolve to an accidental ON.
impl Default for AppSettings {
    fn default() -> Self {
        Self {
            geodata_auto_update: true,
            failover_enabled: false,
            failover_excluded_ids: Vec::new(),
            failover_order: Vec::new(),
            // No opinion until the user flips the switch — see the field doc for why this must
            // not be a bool (the startup reconcile keys off «never touched» vs «asked for ON»).
            autostart_enabled: None,
            // Nothing dismissed: every server earns its warning until the user says otherwise.
            dns_warning_dismissed_ids: Vec::new(),
            // Normal log level until the user switches the verbose mode on (D-19).
            client_verbose: false,
            // Today's size cap and a month of history until the user picks otherwise (D-13).
            log_max_mb: default_log_max_mb(),
            log_keep_days: default_log_keep_days(),
            // A hotspot shares the VPN until the user says otherwise (41 D-36).
            hotspot_sharing: true,
            // Windows asks where it wants until the user says otherwise.
            dns_inside: false,
        }
    }
}

/// The failover half of `AppSettings`, as it crosses the IPC boundary.
///
/// A separate struct rather than handing the whole `AppSettings` to the frontend: the geodata
/// toggle already has its own command pair, and widening this one to carry it would give the
/// Settings screen two ways to write the same field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailoverSettings {
    pub enabled: bool,
    pub excluded_ids: Vec<String>,
    /// The stored failover order (36 D-01), unreconciled: the reader reconciles it against the
    /// manifest it holds.
    pub order: Vec<String>,
}

pub(crate) fn app_settings_path() -> PathBuf {
    crate::ssh::user_data_dir().join("app_settings.json")
}

/// Path-parameterised read leg, so the tests below can exercise the real decode + fallback
/// behaviour against a temp file instead of the live data dir.
pub(crate) fn load_app_settings_from(path: &Path) -> AppSettings {
    match std::fs::read_to_string(path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => AppSettings::default(),
    }
}

/// Strict read leg for the writers (WR-01): every writer is a read-modify-write, so a lenient read
/// that turns «damaged» or «locked for a moment» into the defaults would make the write replace the
/// whole file with defaults plus one field, silently resetting every other setting. Only a file
/// that is genuinely absent starts from the defaults; anything unreadable refuses the write and
/// leaves the file as it is. Readers stay lenient (`load_app_settings_from`).
fn load_for_write(path: &Path) -> Result<AppSettings, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|_| SETTINGS_UNREADABLE.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AppSettings::default()),
        Err(_) => Err(SETTINGS_UNREADABLE.to_string()),
    }
}

/// Stable code of a refused write (see `load_for_write`). The text carries no path (D-29).
const SETTINGS_UNREADABLE: &str = "SETTINGS_UNREADABLE";

/// Read the persisted settings. **Never fails.**
///
/// This deliberately diverges from its structural analog `geodata::load_active_groups`, which
/// surfaces a parse error as `Err`. A default-ON setting must never fail closed: if the file is
/// truncated by a power loss or hand-edited into invalid JSON, the correct answer is "the feature
/// is on", not an error the scheduler would have to interpret.
pub fn load_app_settings() -> AppSettings {
    load_app_settings_from(&app_settings_path())
}

fn save_app_settings_to(path: &Path, settings: &AppSettings) -> Result<(), String> {
    let json = serde_json::to_string_pretty(settings)
        .map_err(|e| format!("Failed to serialize app settings: {e}"))?;
    // D-15: the ONE writer (temp → fsync → rename → parent-dir fsync). A truncate-then-write cut
    // short mid-flight would leave invalid JSON, which `load_app_settings` reads as the default —
    // i.e. it would silently discard the user's choice rather than keeping the previous file.
    crate::commands::manifest::write_bytes_atomic(path, json.as_bytes())
}

/// Read the geodata auto-update toggle (D-12/D-13). Bound by the Settings screen.
#[tauri::command]
pub fn get_geodata_auto_update() -> bool {
    load_app_settings().geodata_auto_update
}

/// Serializes the whole read-modify-write below.
///
/// WR-05: the load-mutate-save shape only delivers its promise ("a future second setting written by
/// another caller is not clobbered") if the read and the write are atomic WITH RESPECT TO EACH
/// OTHER. Without this lock two concurrent callers both read the old struct, each mutates its own
/// field, and the later write drops the earlier one's change — and Tauri commands run on the async
/// runtime, so they genuinely interleave. Today `AppSettings` has one field and one writer, so
/// nothing is lost yet; the doc comment was describing a guarantee the code did not provide, which
/// is exactly the kind of note that stops the next author from adding the lock.
///
/// `std::sync::Mutex` is the right kind here: the critical section is entirely synchronous (a file
/// read, a struct mutation, an atomic file write) and contains no `.await`, so no guard can ever
/// span a suspension point.
static SETTINGS_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Write the geodata auto-update toggle (D-12/D-13).
///
/// Load-mutate-save rather than write-whole-struct so a future second setting written by another
/// caller is not clobbered by this one — see `SETTINGS_WRITE` for what makes that actually hold.
#[tauri::command]
pub fn set_geodata_auto_update(enabled: bool) -> Result<(), String> {
    let switched_on = set_geodata_auto_update_at(&app_settings_path(), enabled)?;
    // IN-03: the scheduler is parked in `sleep(24h)`. Switching the toggle OFF already took effect
    // immediately (the loop re-reads it from disk each iteration), but switching it ON did nothing
    // until that sleep expired or the app restarted — a default-ON feature the user just re-enabled
    // sitting idle for a day reads as broken. Wake the loop so it checks now. Only on a genuine
    // OFF→ON transition, so re-saving the same value cannot drive it.
    if switched_on {
        crate::geodata_scheduler::auto_update_wake().notify_waiters();
    }
    Ok(())
}

/// Path-parameterised write leg, so the serialization can be exercised against a temp file.
///
/// Returns whether this write turned the setting ON from OFF. Computed INSIDE the lock, together
/// with the value it is reporting on — reading the previous value outside would be a second
/// unserialized read of the thing WR-05 just serialized.
fn set_geodata_auto_update_at(path: &Path, enabled: bool) -> Result<bool, String> {
    // A poisoned lock still hands back a usable guard: this mutex guards no invariant of its own
    // (it holds `()`), so a previous panic inside the section says nothing about the file. Failing
    // the write here instead would permanently break the toggle for the rest of the session.
    let _write_guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut settings = load_for_write(path)?;
    let was_enabled = settings.geodata_auto_update;
    settings.geodata_auto_update = enabled;
    save_app_settings_to(path, &settings)?;
    Ok(enabled && !was_enabled)
}

/// Read the failover master toggle and the per-server opt-out set (27 D-06/D-08).
///
/// Bound by the «Авто-режим» settings section, and — the reason this file is the transport — read
/// by the connectivity monitor from a background task with no window open.
#[tauri::command]
pub fn get_failover_settings() -> FailoverSettings {
    let settings = load_app_settings();
    FailoverSettings {
        enabled: settings.failover_enabled,
        excluded_ids: settings.failover_excluded_ids,
        order: settings.failover_order,
    }
}

/// Write the failover master toggle and the opt-out set (27 D-06/D-08).
///
/// Both fields move together because the frontend owns them as one unit: `useAppSettings` mirrors
/// its whole failover view on every write, so a split pair would just be two chances to half-apply
/// a change. `excluded_ids` REPLACES the stored set rather than merging into it — un-ticking the
/// last opted-out server has to actually empty it.
#[tauri::command]
pub fn set_failover_settings(enabled: bool, excluded_ids: Vec<String>) -> Result<(), String> {
    set_failover_settings_at(&app_settings_path(), enabled, excluded_ids)
}

/// Drop every failover id whose config no longer exists, given the ids that DO: the opt-out set
/// and the stored failover order (36 FAIL-06, D-03).
///
/// Both lists are keyed by config id and live in `app_settings.json`, i.e. OUTSIDE the manifest —
/// so deleting a config leaves its id behind. `failover_queue` already treats an unknown id as
/// inert, which is why this never produced a visible queue bug, but the stale entry is not
/// harmless: config ids are derived from the file path (`id_from_path`), so re-importing the same
/// config to the same path resurrects the SAME id — and it would come back silently excluded, or
/// back at its old failover position, with a «Порядок переключения» row the user never arranged.
/// This makes deletion mean deletion.
///
/// Takes the live ids rather than reading the manifest itself: the caller already holds the manifest
/// funnel lock, so a read from in here would be both redundant and a lock-ordering hazard.
///
/// Best-effort by design. Failing to prune costs a stale entry in a list that ignores it — never a
/// reason to fail a delete that already succeeded on disk.
///
/// Path-parameterised so the manifest callers (delete, folder reconcile) and their tests drive the
/// real read-modify-write against a temp file instead of the live data dir; production passes
/// `app_settings_path()`.
///
/// The whole read-modify-write runs under `SETTINGS_WRITE`. Reading outside the lock and writing
/// through `set_failover_settings_at` (which takes it) left a window in which a racing order or
/// exclusion write landed between the read and the prune and was then overwritten by it.
pub(crate) fn prune_failover_ids_at(path: &Path, live_ids: &[String]) -> Result<(), String> {
    // Poisoned-lock handling matches the other writers: the mutex guards `()`, not an invariant.
    let _write_guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut settings = load_for_write(path)?;
    let counts = |s: &AppSettings| {
        (
            s.failover_excluded_ids.len(),
            s.failover_order.len(),
            s.dns_warning_dismissed_ids.len(),
        )
    };
    let before = counts(&settings);
    settings
        .failover_excluded_ids
        .retain(|id| live_ids.contains(id));
    settings.failover_order.retain(|id| live_ids.contains(id));
    settings
        .dns_warning_dismissed_ids
        .retain(|id| live_ids.contains(id));
    // Nothing stale — and, more importantly, NO WRITE. This runs after every delete, and rewriting
    // an unchanged file would arm the PP-5 self-echo window for no reason at all.
    if before == counts(&settings) {
        return Ok(());
    }
    save_app_settings_to(path, &settings)
}

/// Path-parameterised write leg, so the serialization can be exercised against a temp file.
///
/// Load-mutate-save under `SETTINGS_WRITE`, exactly like `set_geodata_auto_update_at`. This is the
/// point at which WR-05's guarantee stops being hypothetical: `AppSettings` now genuinely has two
/// settings families with two independent writers, so a write-whole-struct writer here would drop
/// the geodata toggle on every failover change (and vice versa).
pub(crate) fn set_failover_settings_at(
    path: &Path,
    enabled: bool,
    excluded_ids: Vec<String>,
) -> Result<(), String> {
    // Poisoned-lock handling matches the geodata writer: the mutex guards `()`, not an invariant of
    // its own, so a previous panic inside the section says nothing about the file. Failing here
    // instead would permanently break the toggle for the rest of the session.
    let _write_guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut settings = load_for_write(path)?;
    settings.failover_enabled = enabled;
    settings.failover_excluded_ids = excluded_ids;
    save_app_settings_to(path, &settings)
}

/// Longest id the order writer accepts. Real ids are derived from a file name and stay far below
/// this; the cap only stops the webview from parking arbitrary text in the settings file.
const MAX_FAILOVER_ID_LEN: usize = 128;

/// Write the failover order (36 D-01).
///
/// Writes ONLY `app_settings.json`: the manifest (`configs.json`) is never touched, so reordering
/// the failover list cannot reorder «Подключение». The list REPLACES the stored one — the UI hands
/// over the full order on every drag.
///
/// Ids are matched against the manifest when the order is used, never used as lookup keys or paths
/// (T-36-01); empty and over-long ones are dropped here. Nothing is logged (D-29).
#[tauri::command]
pub fn set_failover_order(ids: Vec<String>) -> Result<(), String> {
    set_failover_order_at(&app_settings_path(), ids)
}

/// Path-parameterised write leg, so the serialization can be exercised against a temp file.
/// Load-mutate-save under `SETTINGS_WRITE`, exactly like the other writers, so it cannot clobber
/// the master switch, the exclusions or the geodata toggle (and they cannot clobber it).
pub(crate) fn set_failover_order_at(path: &Path, ids: Vec<String>) -> Result<(), String> {
    let ids: Vec<String> = ids
        .into_iter()
        .filter(|id| !id.is_empty() && id.len() <= MAX_FAILOVER_ID_LEN)
        .collect();
    // Poisoned-lock handling matches the other writers: the mutex guards `()`, not an invariant of
    // its own.
    let _write_guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut settings = load_for_write(path)?;
    settings.failover_order = ids;
    save_app_settings_to(path, &settings)
}

/// Persist the user's autostart choice (owner bug 2026-08-26 — see the field doc).
///
/// NOT a `#[tauri::command]`: the frontend never writes the choice directly. It goes through
/// `autostart::set_autostart`, which changes the registry FIRST and records the choice only after
/// the registry write succeeded — persisting a choice the OS refused would make the startup
/// reconcile re-assert a state the user never actually reached.
pub fn set_autostart_choice(enabled: bool) -> Result<(), String> {
    set_autostart_choice_at(&app_settings_path(), enabled)
}

/// Path-parameterised write leg, so the serialization can be exercised against a temp file.
/// Load-mutate-save under `SETTINGS_WRITE`, exactly like the two writers above — this is the third
/// settings family in the file, so the WR-05 lock is what keeps it from clobbering the other two.
fn set_autostart_choice_at(path: &Path, enabled: bool) -> Result<(), String> {
    // Poisoned-lock handling matches the other writers: the mutex guards `()`, not an invariant of
    // its own, so a previous panic inside the section says nothing about the file.
    let _write_guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut settings = load_for_write(path)?;
    settings.autostart_enabled = Some(enabled);
    save_app_settings_to(path, &settings)
}

/// The ids whose DNS warning the user dismissed (E-17). Never fails: a missing or damaged file
/// reads as nothing dismissed.
pub fn dns_warning_dismissed_ids() -> Vec<String> {
    load_app_settings().dns_warning_dismissed_ids
}

/// Remember «Больше не спрашивать для этого сервера» for one id (E-17). The caller has checked
/// that the manifest lists the id.
pub fn set_dns_warning_dismissed(id: &str) -> Result<(), String> {
    set_dns_warning_dismissed_at(&app_settings_path(), id)
}

/// Path-parameterised write leg, so the serialization can be exercised against a temp file.
/// Load-mutate-save under `SETTINGS_WRITE`, like the other writers; an id already stored is not
/// stored twice and does not rewrite the file.
fn set_dns_warning_dismissed_at(path: &Path, id: &str) -> Result<(), String> {
    // Poisoned-lock handling matches the other writers: the mutex guards `()`, not an invariant.
    let _write_guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut settings = load_for_write(path)?;
    if settings.dns_warning_dismissed_ids.iter().any(|d| d == id) {
        return Ok(());
    }
    settings.dns_warning_dismissed_ids.push(id.to_string());
    save_app_settings_to(path, &settings)
}

/// Read the client verbose mode (37.1 D-19). Bound by the log screen's switch.
#[tauri::command]
pub fn get_client_verbose() -> bool {
    load_app_settings().client_verbose
}

/// Switch the client verbose mode (37.1 D-19). Takes effect at the next core start only: a running
/// core keeps its level, and the reconnect that applies it is the UI's choice (37.1-09).
///
/// The log line is a fixed phrase: it names the switch and never a path or a user value (D-29).
#[tauri::command]
pub fn set_client_verbose(enabled: bool) -> Result<(), String> {
    set_client_verbose_at(&app_settings_path(), enabled)?;
    crate::logging::log_app(
        "INFO",
        if enabled {
            "[logs] client verbose mode switched on (D-19)"
        } else {
            "[logs] client verbose mode switched off (D-19)"
        },
    );
    Ok(())
}

/// Path-parameterised write leg of the verbose mode (D-19): load-mutate-save under
/// `SETTINGS_WRITE`, with the strict read leg so a damaged file is refused, not reset.
fn set_client_verbose_at(path: &Path, enabled: bool) -> Result<(), String> {
    let _write_guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut settings = load_for_write(path)?;
    settings.client_verbose = enabled;
    save_app_settings_to(path, &settings)
}

/// Does Windows look names up only through the VPN? See `AppSettings::dns_inside`.
#[tauri::command]
pub fn get_dns_inside() -> bool {
    load_app_settings().dns_inside
}

/// Store the switch against DNS leaks. Like the verbose mode it applies at the next start of a core,
/// and the line in the log is a fixed phrase (D-29).
#[tauri::command]
pub fn set_dns_inside(enabled: bool) -> Result<(), String> {
    set_dns_inside_at(&app_settings_path(), enabled)?;
    crate::logging::log_app(
        "INFO",
        if enabled {
            "[dns] protection against leaks switched on"
        } else {
            "[dns] protection against leaks switched off"
        },
    );
    Ok(())
}

fn set_dns_inside_at(path: &Path, enabled: bool) -> Result<(), String> {
    let _write_guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut settings = load_for_write(path)?;
    settings.dns_inside = enabled;
    save_app_settings_to(path, &settings)
}

/// Does the hotspot of Windows share the VPN (41 D-36)? The window asks every few seconds, so it is one
/// read of the file and no log line.
#[tauri::command]
pub fn hotspot_sharing() -> bool {
    load_app_settings().hotspot_sharing
}

/// Store the switch. The worker hears of it only once it is on disk; its own line says what it was.
#[tauri::command]
pub fn set_hotspot_sharing(enabled: bool) -> Result<(), String> {
    set_hotspot_sharing_at(&app_settings_path(), enabled)?;
    crate::hotspot::follow_the_setting(enabled);
    Ok(())
}

fn set_hotspot_sharing_at(path: &Path, enabled: bool) -> Result<(), String> {
    let _write_guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut settings = load_for_write(path)?;
    settings.hotspot_sharing = enabled;
    save_app_settings_to(path, &settings)
}

/// Today's per-file cap, in megabytes, taken from the one constant the writer used before the cap
/// became a setting.
fn default_log_max_mb() -> u32 {
    u32::try_from(crate::logging::MAX_LOG_SIZE / (1024 * 1024)).unwrap_or(5)
}

fn default_log_keep_days() -> u32 {
    30
}

/// The sizes, in megabytes, the user may pick for each log file (D-13).
pub(crate) const LOG_MAX_MB_CHOICES: [u32; 3] = [5, 20, 50];
/// The ages, in days, the user may pick (D-13).
pub(crate) const LOG_KEEP_DAYS_CHOICES: [u32; 3] = [7, 30, 90];
/// Stable code of a refused retention choice.
pub(crate) const LOG_RETENTION_INVALID: &str = "LOG_RETENTION_INVALID";

/// The log retention as it crosses the IPC boundary and as the writer reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogRetention {
    pub max_mb: u32,
    pub keep_days: u32,
}

/// The retention the writer applies. A value outside the allowed sets (a hand-edited file) reads as
/// the default: a cap of 0 would otherwise rotate the log on every check.
pub(crate) fn retention_of(settings: &AppSettings) -> LogRetention {
    LogRetention {
        max_mb: if LOG_MAX_MB_CHOICES.contains(&settings.log_max_mb) {
            settings.log_max_mb
        } else {
            default_log_max_mb()
        },
        keep_days: if LOG_KEEP_DAYS_CHOICES.contains(&settings.log_keep_days) {
            settings.log_keep_days
        } else {
            default_log_keep_days()
        },
    }
}

pub(crate) fn log_retention() -> LogRetention {
    retention_of(&load_app_settings())
}

/// Path-parameterised write leg of the retention choice (D-13). Whitelist first: nothing is read
/// or written for a pair outside the allowed sets. Then load-mutate-save under `SETTINGS_WRITE`
/// with the strict read leg, like every other writer in this file.
pub(crate) fn set_log_retention_at(path: &Path, max_mb: u32, keep_days: u32) -> Result<(), String> {
    if !LOG_MAX_MB_CHOICES.contains(&max_mb) || !LOG_KEEP_DAYS_CHOICES.contains(&keep_days) {
        return Err(LOG_RETENTION_INVALID.to_string());
    }
    let _write_guard = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut settings = load_for_write(path)?;
    settings.log_max_mb = max_mb;
    settings.log_keep_days = keep_days;
    save_app_settings_to(path, &settings)
}

/// Read how much and how long the client keeps its logs (D-13). Bound by the log screen.
#[tauri::command]
pub fn get_log_retention() -> LogRetention {
    log_retention()
}

/// Choose the per-file size cap (5, 20 or 50 MB) and the age limit (7, 30 or 90 days). The log
/// writer re-reads both at its next rotation check, so no restart is needed.
#[tauri::command]
pub fn set_log_retention(max_mb: u32, keep_days: u32) -> Result<(), String> {
    set_log_retention_at(&app_settings_path(), max_mb, keep_days)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D-19: the verbose mode is off for an install that never switched it, whether the key is
    /// missing from an older file or the whole file is absent.
    #[test]
    fn client_verbose_reads_off_when_the_key_or_the_file_is_missing() {
        let path = temp_settings_path("verbose_missing_key");
        std::fs::write(&path, br#"{ "geodata_auto_update": false }"#).unwrap();
        let from_old_file = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert!(
            !from_old_file.client_verbose,
            "an older file without the key must read as OFF"
        );
        assert!(!load_app_settings_from(&temp_settings_path("verbose_absent")).client_verbose);
    }

    /// D-19: the choice survives a write then a read (an app restart reads the same file), and
    /// switching it back off sticks too.
    #[test]
    fn client_verbose_persists_through_a_write_then_read() {
        let path = temp_settings_path("verbose_roundtrip");
        set_client_verbose_at(&path, true).expect("the write must succeed");
        let on = load_app_settings_from(&path).client_verbose;
        set_client_verbose_at(&path, false).expect("the second write must succeed");
        let off = load_app_settings_from(&path).client_verbose;
        let _ = std::fs::remove_file(&path);
        assert!(on, "ON must persist");
        assert!(!off, "OFF must persist over the previous ON");
    }

    /// D-19: writing the verbose mode must not reset a neighbour setting.
    #[test]
    fn client_verbose_write_keeps_the_other_settings() {
        let path = temp_settings_path("verbose_neighbours");
        set_geodata_auto_update_at(&path, false).unwrap();
        set_client_verbose_at(&path, true).expect("the write must succeed");
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert!(settings.client_verbose);
        assert!(
            !settings.geodata_auto_update,
            "the geodata choice must survive the verbose write"
        );
    }

    /// Names that only the router knows are lost with the switch, so nothing but a press turns it on.
    #[test]
    fn the_dns_switch_is_off_until_it_is_pressed_and_keeps_the_other_settings() {
        let path = temp_settings_path("dns_inside");
        std::fs::write(&path, br#"{ "geodata_auto_update": false }"#).unwrap();
        assert!(!load_app_settings_from(&path).dns_inside);
        for enabled in [true, false] {
            set_dns_inside_at(&path, enabled).expect("the write must succeed");
            let settings = load_app_settings_from(&path);
            assert_eq!(settings.dns_inside, enabled);
            assert!(!settings.geodata_auto_update, "the neighbour stays");
        }
        let _ = std::fs::remove_file(&path);
        assert!(!load_app_settings_from(&temp_settings_path("dns_inside_absent")).dns_inside);
    }

    #[test]
    fn the_commands_of_the_dns_switch_are_registered() {
        let lib = include_str!("lib.rs");
        for name in [
            "app_settings::get_dns_inside,",
            "app_settings::set_dns_inside,",
        ] {
            assert_eq!(lib.matches(name).count(), 1, "{name}");
        }
    }

    /// A unique temp path per test — the settings file lives in the real data dir in production,
    /// which the test suite must never touch.
    fn temp_settings_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "tt_app_settings_{tag}_{}.json",
            uuid::Uuid::new_v4().simple()
        ))
    }

    /// D-13 truth: on an install that has never written the file, auto-update reads ON.
    /// This is the whole reason the module exists instead of reusing the marker-file mechanism —
    /// that one answers "absent = OFF" and would have shipped the feature dead for every user.
    #[test]
    fn geodata_auto_update_reads_on_when_the_file_is_absent() {
        let path = temp_settings_path("absent");
        assert!(!path.exists(), "precondition: the temp file must not exist");
        assert!(
            load_app_settings_from(&path).geodata_auto_update,
            "a missing app_settings.json must read as ON (D-13)"
        );
    }

    /// D-13 truth: a corrupt file must not fail closed. A power loss mid-write or a hand-edit can
    /// leave invalid JSON; answering "off" there would silently disable the feature forever with
    /// no user-visible cause.
    #[test]
    fn geodata_auto_update_reads_on_when_the_file_is_corrupt() {
        let path = temp_settings_path("corrupt");
        std::fs::write(&path, b"{ this is not json").unwrap();
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert!(
            settings.geodata_auto_update,
            "a corrupt app_settings.json must read as ON, not as an error or OFF (D-13)"
        );
    }

    /// The user's explicit OFF must survive the round trip — otherwise the default-ON fallback
    /// would swallow the one value it must never invent.
    #[test]
    fn an_explicit_off_survives_a_write_then_read_round_trip() {
        let path = temp_settings_path("roundtrip");
        save_app_settings_to(
            &path,
            &AppSettings {
                geodata_auto_update: false,
                ..Default::default()
            },
        )
        .expect("atomic write must succeed in the temp dir");
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert!(
            !settings.geodata_auto_update,
            "a persisted OFF must read back as OFF"
        );
    }

    /// WR-05: the read-modify-write is serialized, so concurrent writers cannot interleave into a
    /// lost update.
    ///
    /// The assertion is deliberately about the FILE, not about timing: many threads hammer the same
    /// path, and afterwards it must parse cleanly and hold one of the two written values. An
    /// unserialized load-mutate-save is also an unserialized read-then-`write_bytes_atomic`, so
    /// this is the shape that goes wrong the moment `AppSettings` grows a second field with a
    /// second writer — which the doc comment already promised it would not.
    #[test]
    fn concurrent_writes_do_not_corrupt_or_lose_the_settings_file() {
        let path = temp_settings_path("concurrent");
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || set_geodata_auto_update_at(&path, i % 2 == 0))
            })
            .collect();
        for t in threads {
            t.join()
                .expect("no writer may panic")
                .expect("every write must succeed");
        }

        let raw = std::fs::read_to_string(&path).expect("the file must exist after the writes");
        let _ = std::fs::remove_file(&path);
        serde_json::from_str::<AppSettings>(&raw)
            .expect("the file must be whole and parseable, never a half-written interleave");
    }

    /// The serialized writer must still round-trip a value through the real path-parameterised leg
    /// — the lock is not allowed to turn the write into a no-op.
    #[test]
    fn the_serialized_writer_persists_the_value_it_was_given() {
        let path = temp_settings_path("serialized");
        set_geodata_auto_update_at(&path, false).expect("the write must succeed");
        assert!(
            !load_app_settings_from(&path).geodata_auto_update,
            "OFF must persist"
        );
        set_geodata_auto_update_at(&path, true).expect("the second write must succeed");
        let back_on = load_app_settings_from(&path).geodata_auto_update;
        let _ = std::fs::remove_file(&path);
        assert!(back_on, "ON must persist over the previous OFF");
    }

    /// IN-03: the writer reports an OFF→ON transition, and ONLY that.
    ///
    /// This flag is what wakes the scheduler out of its 24h sleep, so a false positive turns the
    /// loop into something a user can drive by clicking, and a false negative leaves a re-enabled
    /// default-ON feature idle for a day. The "already ON, saved again" case is the one that
    /// matters — the Settings screen writes on every flip, including redundant ones.
    #[test]
    fn only_an_off_to_on_transition_reports_a_wake() {
        let path = temp_settings_path("transition");

        // A fresh install reads ON (D-13), so writing ON again is not a transition.
        assert!(
            !set_geodata_auto_update_at(&path, true).unwrap(),
            "ON over the default ON is not a transition"
        );
        assert!(
            !set_geodata_auto_update_at(&path, false).unwrap(),
            "switching OFF must never wake the loop"
        );
        assert!(
            !set_geodata_auto_update_at(&path, false).unwrap(),
            "OFF over OFF is not a transition"
        );
        assert!(
            set_geodata_auto_update_at(&path, true).unwrap(),
            "OFF→ON is the one case that wakes the loop"
        );
        assert!(
            !set_geodata_auto_update_at(&path, true).unwrap(),
            "ON over ON must not wake it again"
        );

        let _ = std::fs::remove_file(&path);
    }

    // ─── Phase 28 (27 D-06): the failover transport ────────────────────────────────────────────
    //
    // These assert the OPPOSITE polarity from the geodata cases above, and the difference is the
    // whole point: geodata fails OPEN (absent/corrupt → ON) because a missed background download is
    // harmless, while failover fails CLOSED (absent/corrupt → OFF) because a fresh or hand-corrupted
    // install that started moving the user between servers on its own would be a behaviour nobody
    // asked for. Both defaults live in the same hand-written `Default`, so they are easy to get
    // backwards — hence one test per direction.

    /// T-28-01: an install that has never written the file must read failover OFF with nothing
    /// excluded. This is the fresh-install case AND the "upgraded from a build that predates the
    /// field" case — every install in the wild today.
    #[test]
    fn failover_reads_off_with_no_exclusions_when_the_file_is_absent() {
        let path = temp_settings_path("failover_absent");
        assert!(!path.exists(), "precondition: the temp file must not exist");
        let settings = load_app_settings_from(&path);
        assert!(
            !settings.failover_enabled,
            "a missing app_settings.json must read failover as OFF, never ON"
        );
        assert!(
            settings.failover_excluded_ids.is_empty(),
            "a missing app_settings.json must read an empty exclusion set"
        );
    }

    /// T-28-01: a truncated / hand-edited file must resolve to OFF, not to an error and never to an
    /// accidental ON. A power loss mid-write is the realistic producer of this state.
    #[test]
    fn failover_reads_off_when_the_file_is_corrupt() {
        let path = temp_settings_path("failover_corrupt");
        std::fs::write(&path, b"{\"failover_enabled\": tr").unwrap();
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert!(
            !settings.failover_enabled,
            "a corrupt app_settings.json must read failover as OFF (fail closed)"
        );
        assert!(
            settings.failover_excluded_ids.is_empty(),
            "a corrupt app_settings.json must read an empty exclusion set"
        );
    }

    /// Every install that exists today carries a file with `geodata_auto_update` and nothing else.
    /// It must still parse — `#[serde(default)]` on the new fields is what makes that true, and
    /// without it the whole file would fail to decode and silently revert the user's geodata choice.
    #[test]
    fn a_file_carrying_only_geodata_auto_update_parses_with_failover_defaults() {
        let path = temp_settings_path("failover_legacy");
        std::fs::write(&path, br#"{"geodata_auto_update": false}"#).unwrap();
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert!(
            !settings.geodata_auto_update,
            "the legacy field must still be honoured, not reset by the new ones"
        );
        assert!(
            !settings.failover_enabled,
            "the new field must take its default"
        );
        assert!(
            settings.failover_excluded_ids.is_empty(),
            "the new list must take its default"
        );
    }

    /// T-28-02 / WR-05: this is the case the load-mutate-save shape and `SETTINGS_WRITE` exist for.
    /// Two settings families now have two writers; a write-whole-struct writer would drop the other
    /// family's value on every save.
    #[test]
    fn writing_either_settings_family_leaves_the_other_intact() {
        let path = temp_settings_path("failover_no_clobber");
        set_geodata_auto_update_at(&path, false).expect("the geodata write must succeed");

        set_failover_settings_at(&path, true, vec!["id-a".to_string()])
            .expect("the failover write must succeed");
        let after_failover = load_app_settings_from(&path);
        assert!(
            !after_failover.geodata_auto_update,
            "writing failover must not clobber geodata_auto_update"
        );
        assert!(
            after_failover.failover_enabled,
            "the failover write must persist"
        );
        assert_eq!(
            after_failover.failover_excluded_ids,
            vec!["id-a".to_string()]
        );

        set_geodata_auto_update_at(&path, true).expect("the second geodata write must succeed");
        let after_geodata = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert!(
            after_geodata.geodata_auto_update,
            "the geodata write must persist"
        );
        assert!(
            after_geodata.failover_enabled,
            "writing geodata must not clobber failover_enabled"
        );
        assert_eq!(
            after_geodata.failover_excluded_ids,
            vec!["id-a".to_string()],
            "writing geodata must not clobber the exclusion set"
        );
    }

    /// Deleting a config must take its failover exclusion with it.
    ///
    /// The exclusion set lives outside the manifest, so nothing removed the id when the config went
    /// away. `failover_queue` ignores an unknown id, which is why no queue ever misbehaved — but ids
    /// are derived from the file path, so re-importing the same config to the same path brings back
    /// the SAME id, and it would return silently excluded: a row switched off that the user never
    /// switched off. That is the failure this guards.
    #[test]
    fn pruning_drops_exclusions_for_configs_that_no_longer_exist() {
        let dir = std::env::temp_dir().join(format!("tt-prune-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app_settings.json");

        set_failover_settings_at(&path, true, vec!["gone".to_string(), "kept".to_string()])
            .unwrap();

        prune_failover_ids_at(&path, &["kept".to_string(), "other".to_string()]).unwrap();

        let after = load_app_settings_from(&path);
        assert_eq!(
            after.failover_excluded_ids,
            vec!["kept".to_string()],
            "an exclusion whose config is gone must not survive the delete"
        );
        // The unrelated setting rides along untouched — pruning rewrites the file, so this proves it
        // rewrites only the field it owns.
        assert!(
            after.failover_enabled,
            "pruning must not disturb the master toggle"
        );

        // Idempotent, and a no-op run must not rewrite the file: this is called after EVERY delete,
        // and a pointless write would arm the PP-5 self-echo window for nothing.
        let before_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        prune_failover_ids_at(&path, &["kept".to_string()]).unwrap();
        let after_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(
            before_mtime, after_mtime,
            "a prune with nothing stale must not write the file at all"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    fn temp_prune_path(tag: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("tt-prune-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app_settings.json");
        (dir, path)
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// FAIL-06 / D-03: a deleted server leaves BOTH failover lists in one pass, and the settings
    /// that are not failover ids (master switch, geodata) ride along untouched.
    #[test]
    fn pruning_removes_a_deleted_id_from_the_exclusions_and_the_stored_order() {
        let (dir, path) = temp_prune_path("both");
        set_failover_settings_at(&path, true, ids(&["a", "b"])).unwrap();
        set_failover_order_at(&path, ids(&["b", "c", "a"])).unwrap();
        set_geodata_auto_update_at(&path, false).unwrap();

        prune_failover_ids_at(&path, &ids(&["a", "c"])).unwrap();

        let after = load_app_settings_from(&path);
        assert_eq!(after.failover_excluded_ids, ids(&["a"]));
        assert_eq!(
            after.failover_order,
            ids(&["c", "a"]),
            "the survivors keep their relative order"
        );
        assert!(
            after.failover_enabled,
            "the master switch is not a failover id"
        );
        assert!(
            !after.geodata_auto_update,
            "geodata is another settings family"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// FAIL-06: a stale id only in the stored order (nothing excluded) still triggers the prune.
    #[test]
    fn pruning_acts_when_only_the_stored_order_holds_a_stale_id() {
        let (dir, path) = temp_prune_path("order_only");
        set_failover_order_at(&path, ids(&["a", "gone", "b"])).unwrap();

        prune_failover_ids_at(&path, &ids(&["a", "b"])).unwrap();

        assert_eq!(
            load_app_settings_from(&path).failover_order,
            ids(&["a", "b"])
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// FAIL-06 idempotency: a second prune with the same live ids finds nothing stale and does not
    /// write the file (the PP-5 "no write" rule); a prune with nothing stale from the start does
    /// not create a file either.
    #[test]
    fn pruning_twice_with_the_same_live_ids_writes_the_file_once() {
        let (dir, path) = temp_prune_path("twice");
        set_failover_settings_at(&path, true, ids(&["a", "b"])).unwrap();
        set_failover_order_at(&path, ids(&["b", "c", "a"])).unwrap();

        prune_failover_ids_at(&path, &ids(&["a", "c"])).unwrap();
        let first = std::fs::metadata(&path).unwrap().modified().unwrap();
        let bytes_first = std::fs::read(&path).unwrap();
        prune_failover_ids_at(&path, &ids(&["a", "c"])).unwrap();
        let second = std::fs::metadata(&path).unwrap().modified().unwrap();

        assert_eq!(first, second, "the second prune must not write the file");
        assert_eq!(bytes_first, std::fs::read(&path).unwrap());

        let absent = dir.join("never_written.json");
        prune_failover_ids_at(&absent, &ids(&["a"])).unwrap();
        assert!(
            !absent.exists(),
            "nothing stale: an absent file stays absent"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// T-28-04: an id naming a config that no longer exists is INERT, not an error. The set is only
    /// ever matched against the manifest when the failover queue is built (plan 28-02), so an
    /// unmatched id simply never matches. Rejecting it on read would mean deleting a config could
    /// silently re-enrol a server the user had opted out of.
    #[test]
    fn an_excluded_id_that_matches_no_config_round_trips_instead_of_erroring() {
        let path = temp_settings_path("failover_unknown_id");
        set_failover_settings_at(&path, true, vec!["ghost-config-id".to_string()])
            .expect("an unknown id must not make the write fail");
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            settings.failover_excluded_ids,
            vec!["ghost-config-id".to_string()],
            "an id matching no config must be preserved verbatim"
        );
    }

    // ─── 36 D-17 / E-17: the per-server «Больше не спрашивать» of the DNS warning ────────────────

    /// E-17: dismissing the same id twice stores it once, and the other settings families ride
    /// along untouched.
    #[test]
    fn dismissing_a_dns_warning_twice_stores_the_id_once_and_keeps_the_other_settings() {
        let (dir, path) = temp_prune_path("dns_dismiss");
        set_failover_order_at(&path, ids(&["b", "a"])).unwrap();
        set_geodata_auto_update_at(&path, false).unwrap();

        set_dns_warning_dismissed_at(&path, "a").unwrap();
        set_dns_warning_dismissed_at(&path, "a").unwrap();

        let after = load_app_settings_from(&path);
        assert_eq!(after.dns_warning_dismissed_ids, ids(&["a"]));
        assert_eq!(after.failover_order, ids(&["b", "a"]));
        assert!(!after.geodata_auto_update);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// E-17: a second dismissal of the same id writes nothing (PP-5 no-write rule).
    #[test]
    fn dismissing_an_already_dismissed_id_does_not_rewrite_the_file() {
        let (dir, path) = temp_prune_path("dns_dismiss_nowrite");
        set_dns_warning_dismissed_at(&path, "a").unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        set_dns_warning_dismissed_at(&path, "a").unwrap();
        let after = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(before, after);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// E-17: deleting the server takes its dismissal with it; other servers keep theirs.
    #[test]
    fn pruning_removes_a_deleted_id_from_the_dismissed_dns_warnings() {
        let (dir, path) = temp_prune_path("dns_prune");
        set_dns_warning_dismissed_at(&path, "a").unwrap();
        set_dns_warning_dismissed_at(&path, "b").unwrap();

        prune_failover_ids_at(&path, &ids(&["b"])).unwrap();

        assert_eq!(
            load_app_settings_from(&path).dns_warning_dismissed_ids,
            ids(&["b"])
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A stale dismissal alone is enough to trigger the prune write.
    #[test]
    fn pruning_acts_when_only_the_dismissed_dns_warnings_hold_a_stale_id() {
        let (dir, path) = temp_prune_path("dns_prune_only");
        set_dns_warning_dismissed_at(&path, "gone").unwrap();

        prune_failover_ids_at(&path, &ids(&["a"])).unwrap();

        assert!(load_app_settings_from(&path)
            .dns_warning_dismissed_ids
            .is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A damaged value reads as nothing dismissed and never resets the rest of the file.
    #[test]
    fn a_garbled_dismissed_set_reads_empty_and_keeps_the_other_settings() {
        let path = temp_settings_path("dns_garbled");
        std::fs::write(
            &path,
            br#"{"geodata_auto_update": false, "dns_warning_dismissed_ids": 7}"#,
        )
        .unwrap();
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert!(settings.dns_warning_dismissed_ids.is_empty());
        assert!(!settings.geodata_auto_update);
    }

    // ─── Owner bug 2026-08-26: the autostart CHOICE (see the `autostart_enabled` field doc) ─────

    /// The «never touched» state must survive every read path: absent file, corrupt file, and a
    /// legacy file written before the field existed. `Some(anything)` here would make the startup
    /// reconcile act on an opinion the user never expressed.
    #[test]
    fn the_autostart_choice_reads_none_for_absent_corrupt_and_legacy_files() {
        let absent = temp_settings_path("autostart_absent");
        assert!(
            !absent.exists(),
            "precondition: the temp file must not exist"
        );
        assert_eq!(load_app_settings_from(&absent).autostart_enabled, None);

        let corrupt = temp_settings_path("autostart_corrupt");
        std::fs::write(&corrupt, b"{ nope").unwrap();
        let from_corrupt = load_app_settings_from(&corrupt).autostart_enabled;
        let _ = std::fs::remove_file(&corrupt);
        assert_eq!(from_corrupt, None);

        let legacy = temp_settings_path("autostart_legacy");
        std::fs::write(&legacy, br#"{"geodata_auto_update": false}"#).unwrap();
        let from_legacy = load_app_settings_from(&legacy).autostart_enabled;
        let _ = std::fs::remove_file(&legacy);
        assert_eq!(
            from_legacy, None,
            "a pre-field file must read as «never touched»"
        );
    }

    /// The choice round-trips BOTH polarities — an explicit OFF is as much a choice as an ON, and
    /// the reconcile treats `Some(false)` («asked to not autostart») differently from `None`.
    #[test]
    fn the_autostart_choice_round_trips_both_polarities() {
        let path = temp_settings_path("autostart_roundtrip");
        set_autostart_choice_at(&path, true).expect("the ON write must succeed");
        assert_eq!(load_app_settings_from(&path).autostart_enabled, Some(true));
        set_autostart_choice_at(&path, false).expect("the OFF write must succeed");
        let stored = load_app_settings_from(&path).autostart_enabled;
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            stored,
            Some(false),
            "an explicit OFF must persist, not collapse to None"
        );
    }

    /// WR-05 holds for the third family too: recording the autostart choice must not clobber the
    /// values the other two writers own.
    #[test]
    fn recording_the_autostart_choice_leaves_the_other_families_intact() {
        let path = temp_settings_path("autostart_no_clobber");
        set_geodata_auto_update_at(&path, false).unwrap();
        set_failover_settings_at(&path, true, vec!["id-a".to_string()]).unwrap();

        set_autostart_choice_at(&path, true).expect("the choice write must succeed");
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert!(
            !settings.geodata_auto_update,
            "geodata must survive the autostart write"
        );
        assert!(
            settings.failover_enabled,
            "failover must survive the autostart write"
        );
        assert_eq!(settings.failover_excluded_ids, vec!["id-a".to_string()]);
        assert_eq!(settings.autostart_enabled, Some(true));
    }

    /// The exclusion set is a full replacement, not an append: the UI hands over the complete list
    /// of opted-out servers on every change, so un-ticking the last one must actually empty it.
    #[test]
    fn the_failover_writer_replaces_the_exclusion_set_rather_than_accumulating() {
        let path = temp_settings_path("failover_replace");
        set_failover_settings_at(&path, true, vec!["a".to_string(), "b".to_string()]).unwrap();
        assert_eq!(load_app_settings_from(&path).failover_excluded_ids.len(), 2);

        set_failover_settings_at(&path, false, Vec::new()).unwrap();
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert!(
            !settings.failover_enabled,
            "OFF must persist over the previous ON"
        );
        assert!(
            settings.failover_excluded_ids.is_empty(),
            "an empty list must clear the set, not leave the previous ids behind"
        );
    }

    // ─── Phase 36 (D-01): the failover ORDER, stored apart from the manifest ───────────────────

    /// D-01 / FAIL-01: the order is written to app_settings.json only, and writing it leaves the
    /// other settings families as they were.
    #[test]
    fn the_failover_order_round_trips_and_leaves_the_other_fields_intact() {
        let path = temp_settings_path("order_roundtrip");
        set_geodata_auto_update_at(&path, false).unwrap();
        set_failover_settings_at(&path, true, vec!["x".to_string()]).unwrap();

        set_failover_order_at(&path, vec!["b".to_string(), "a".to_string()])
            .expect("the order write must succeed");
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            settings.failover_order,
            vec!["b".to_string(), "a".to_string()]
        );
        assert!(
            settings.failover_enabled,
            "the order write must not touch the master switch"
        );
        assert_eq!(settings.failover_excluded_ids, vec!["x".to_string()]);
        assert!(
            !settings.geodata_auto_update,
            "the order write must not touch geodata"
        );
    }

    /// T-36-02: a hand-edited `failover_order` that is not a list of strings reads as empty and
    /// must not reset the rest of the file (a plain `Vec<String>` field would fail the whole decode
    /// and `unwrap_or_default` would revert every other setting).
    #[test]
    fn a_garbled_failover_order_reads_empty_without_resetting_the_other_fields() {
        let path = temp_settings_path("order_garbled");
        std::fs::write(
            &path,
            br#"{"geodata_auto_update": false, "failover_enabled": true, "failover_excluded_ids": ["e"], "failover_order": 7}"#,
        )
        .unwrap();
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert!(
            settings.failover_order.is_empty(),
            "a number is not an id list"
        );
        assert!(
            !settings.geodata_auto_update,
            "geodata must survive a garbled order"
        );
        assert!(
            settings.failover_enabled,
            "the master switch must survive a garbled order"
        );
        assert_eq!(settings.failover_excluded_ids, vec!["e".to_string()]);
    }

    /// An install that predates the field has no `failover_order` key; it reads empty and a plain
    /// read never writes it back (the manifest order stays the fallback, E-03).
    #[test]
    fn a_legacy_file_without_the_order_key_reads_an_empty_order() {
        let path = temp_settings_path("order_legacy");
        std::fs::write(&path, br#"{"geodata_auto_update": false}"#).unwrap();
        let settings = load_app_settings_from(&path);
        let on_disk = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(settings.failover_order.is_empty());
        assert!(
            !on_disk.contains("failover_order"),
            "a read must never write the order back"
        );
    }

    /// T-36-01: the webview hands over ids only; empty and over-long ones are dropped before they
    /// reach the file.
    #[test]
    fn the_order_writer_drops_empty_and_over_long_ids() {
        let path = temp_settings_path("order_sanitize");
        set_failover_order_at(
            &path,
            vec![
                "ok".to_string(),
                String::new(),
                "x".repeat(129),
                "also-ok".to_string(),
            ],
        )
        .unwrap();
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            settings.failover_order,
            vec!["ok".to_string(), "also-ok".to_string()]
        );
    }

    /// FAIL-06 concurrency: the order writer and the failover-settings writer race on 8 threads.
    /// Both go through `SETTINGS_WRITE`, so neither may clobber the other's field or tear the file.
    #[test]
    fn racing_order_and_settings_writers_both_land() {
        let path = temp_settings_path("order_race");
        let lists: Vec<Vec<String>> = vec![
            vec!["a".to_string(), "b".to_string()],
            vec!["b".to_string(), "a".to_string()],
            vec!["c".to_string()],
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
        ];
        let mut threads = Vec::new();
        for list in lists.iter().cloned() {
            let path = path.clone();
            threads.push(std::thread::spawn(move || {
                set_failover_order_at(&path, list)
            }));
        }
        for i in 0..4 {
            let path = path.clone();
            threads.push(std::thread::spawn(move || {
                set_failover_settings_at(&path, i % 2 == 0, vec![format!("ex-{i}")])
            }));
        }
        for t in threads {
            t.join()
                .expect("no writer may panic")
                .expect("every write must succeed");
        }

        let raw = std::fs::read_to_string(&path).expect("the file must exist after the writes");
        let _ = std::fs::remove_file(&path);
        let settings: AppSettings = serde_json::from_str(&raw)
            .expect("the file must be whole and parseable, never a half-written interleave");
        assert!(
            lists.contains(&settings.failover_order),
            "the order must be one of the written lists, got {:?}",
            settings.failover_order
        );
        assert!(
            (0..4).any(|i| settings.failover_excluded_ids == vec![format!("ex-{i}")]),
            "the exclusions must be one of the written sets, got {:?}",
            settings.failover_excluded_ids
        );
    }

    /// WR-01: every writer refuses a damaged file instead of replacing it with defaults plus one
    /// field, and leaves the damaged bytes exactly as they were.
    #[test]
    fn every_writer_refuses_a_garbled_settings_file_and_leaves_it_untouched() {
        let garbled: &[u8] = br#"{ "failover_enabled": true, "failover_excluded_ids": ["a"], }"#;
        type Writer = Box<dyn Fn(&Path) -> Result<(), String>>;
        let writers: Vec<(&str, Writer)> = vec![
            ("order", Box::new(|p| set_failover_order_at(p, ids(&["a"])))),
            (
                "dismissed",
                Box::new(|p| set_dns_warning_dismissed_at(p, "a")),
            ),
            (
                "failover",
                Box::new(|p| set_failover_settings_at(p, true, Vec::new())),
            ),
            (
                "geodata",
                Box::new(|p| set_geodata_auto_update_at(p, false).map(|_| ())),
            ),
            ("autostart", Box::new(|p| set_autostart_choice_at(p, true))),
            ("verbose", Box::new(|p| set_client_verbose_at(p, true))),
            (
                "hotspot sharing",
                Box::new(|p| set_hotspot_sharing_at(p, false)),
            ),
            ("dns", Box::new(|p| set_dns_inside_at(p, true))),
            ("retention", Box::new(|p| set_log_retention_at(p, 20, 90))),
            ("prune", Box::new(|p| prune_failover_ids_at(p, &[]))),
        ];
        for (name, write) in writers {
            let path = temp_settings_path(&format!("garbled_writer_{name}"));
            std::fs::write(&path, garbled).unwrap();
            let result = write(&path);
            let after = std::fs::read(&path).unwrap();
            let _ = std::fs::remove_file(&path);
            assert_eq!(
                result,
                Err(SETTINGS_UNREADABLE.to_string()),
                "writer {name} must refuse"
            );
            assert_eq!(
                after, garbled,
                "writer {name} must not touch a damaged file"
            );
        }
    }

    /// WR-01: a read error (a sharing violation from a scanner, a locked file) is not «absent»
    /// either. A directory at the path reads as an error that is not `NotFound`.
    #[test]
    fn a_writer_refuses_when_the_settings_file_cannot_be_read() {
        let path = temp_settings_path("unreadable_writer");
        std::fs::create_dir(&path).unwrap();
        let result = set_failover_order_at(&path, ids(&["a"]));
        let still_a_dir = path.is_dir();
        let _ = std::fs::remove_dir(&path);
        assert_eq!(result, Err(SETTINGS_UNREADABLE.to_string()));
        assert!(still_a_dir, "a refused write must leave the path alone");
    }

    /// WR-01: only a genuinely absent file starts from the defaults.
    #[test]
    fn a_writer_creates_the_file_when_it_is_absent() {
        let path = temp_settings_path("absent_writer");
        assert!(!path.exists());
        set_failover_order_at(&path, ids(&["a", "b"])).expect("an absent file is not damage");
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(settings.failover_order, ids(&["a", "b"]));
    }

    // ─── 37.1 D-13: log size and age ──

    #[test]
    fn log_retention_reads_the_defaults_when_the_keys_or_the_file_are_missing() {
        let path = temp_settings_path("retention_missing_key");
        std::fs::write(&path, br#"{ "geodata_auto_update": false }"#).unwrap();
        let from_old_file = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(from_old_file.log_max_mb, 5, "today's cap is the default");
        assert_eq!(from_old_file.log_keep_days, 30);
        let absent = load_app_settings_from(&temp_settings_path("retention_absent"));
        assert_eq!((absent.log_max_mb, absent.log_keep_days), (5, 30));
    }

    #[test]
    fn a_valid_retention_is_stored_and_keeps_the_other_settings() {
        let path = temp_settings_path("retention_roundtrip");
        set_client_verbose_at(&path, true).unwrap();
        set_log_retention_at(&path, 20, 90).expect("an allowed pair must be accepted");
        let settings = load_app_settings_from(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!((settings.log_max_mb, settings.log_keep_days), (20, 90));
        assert!(settings.client_verbose, "the other settings must survive");
    }

    #[test]
    fn a_hand_edited_value_outside_the_sets_reads_as_the_default() {
        let settings = AppSettings {
            log_max_mb: 0,
            log_keep_days: 365,
            ..Default::default()
        };
        assert_eq!(
            retention_of(&settings),
            LogRetention {
                max_mb: 5,
                keep_days: 30
            }
        );
    }

    #[test]
    fn every_allowed_choice_is_accepted() {
        let path = temp_settings_path("retention_all_choices");
        for max_mb in LOG_MAX_MB_CHOICES {
            for keep_days in LOG_KEEP_DAYS_CHOICES {
                set_log_retention_at(&path, max_mb, keep_days)
                    .unwrap_or_else(|e| panic!("{max_mb}/{keep_days}: {e}"));
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_choice_outside_the_allowed_sets_is_refused_and_writes_nothing() {
        let path = temp_settings_path("retention_refused");
        for (max_mb, keep_days) in [(7, 30), (5, 365), (0, 0), (u32::MAX, 30)] {
            assert_eq!(
                set_log_retention_at(&path, max_mb, keep_days),
                Err(LOG_RETENTION_INVALID.to_string()),
                "{max_mb}/{keep_days}"
            );
            assert!(!path.exists(), "a refusal must not create the file");
        }
        std::fs::write(&path, br#"{ "log_max_mb": 20 }"#).unwrap();
        assert_eq!(
            set_log_retention_at(&path, 7, 30),
            Err(LOG_RETENTION_INVALID.to_string())
        );
        let after = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(after, br#"{ "log_max_mb": 20 }"#);
    }

    #[test]
    fn a_hotspot_shares_the_vpn_when_the_key_or_the_file_is_missing() {
        let path = temp_settings_path("hotspot_sharing_missing_key");
        for stored in [
            &br#"{ "geodata_auto_update": false }"#[..],
            &br#"{ "hotspot_sharing": false, }"#[..],
        ] {
            std::fs::write(&path, stored).unwrap();
            assert!(load_app_settings_from(&path).hotspot_sharing);
        }
        let _ = std::fs::remove_file(&path);
        assert!(
            load_app_settings_from(&temp_settings_path("hotspot_sharing_absent")).hotspot_sharing
        );
    }

    #[test]
    fn the_hotspot_switch_keeps_the_other_settings() {
        let path = temp_settings_path("hotspot_sharing_neighbours");
        let before = AppSettings {
            geodata_auto_update: false,
            failover_enabled: true,
            failover_excluded_ids: vec!["a".to_string()],
            failover_order: vec!["b".to_string()],
            autostart_enabled: Some(true),
            dns_warning_dismissed_ids: vec!["c".to_string()],
            client_verbose: true,
            log_max_mb: 20,
            log_keep_days: 90,
            hotspot_sharing: true,
            dns_inside: true,
        };
        save_app_settings_to(&path, &before).unwrap();
        for enabled in [false, true] {
            set_hotspot_sharing_at(&path, enabled).expect("the write must succeed");
            let after = load_app_settings_from(&path);
            let expected = AppSettings {
                hotspot_sharing: enabled,
                ..before.clone()
            };
            assert_eq!(
                serde_json::to_value(&after).unwrap(),
                serde_json::to_value(&expected).unwrap(),
                "{enabled}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn racing_hotspot_and_verbose_writers_both_land() {
        for round in 0..20 {
            let path = temp_settings_path(&format!("hotspot_sharing_race_{round}"));
            let (one, other) = (path.clone(), path.clone());
            let sharing = std::thread::spawn(move || set_hotspot_sharing_at(&one, false));
            let verbose = std::thread::spawn(move || set_client_verbose_at(&other, true));
            for writer in [sharing, verbose] {
                writer
                    .join()
                    .expect("no writer may panic")
                    .expect("every write must succeed");
            }
            let settings = load_app_settings_from(&path);
            let _ = std::fs::remove_file(&path);
            assert!(
                !settings.hotspot_sharing && settings.client_verbose,
                "round {round}"
            );
        }
    }

    /// The window shows a failed write as a failed switch, and the hotspot stays as it is.
    #[test]
    fn the_hotspot_follows_only_a_stored_switch() {
        let source = include_str!("app_settings.rs").replace("\r\n", "\n");
        let body = source
            .split("pub fn set_hotspot_sharing(")
            .nth(1)
            .and_then(|tail| tail.split("\n}\n").next())
            .expect("the command");
        let write = body
            .find("set_hotspot_sharing_at(&app_settings_path(), enabled)?;")
            .expect("the write, with its error returned");
        let follow = body
            .find("crate::hotspot::follow_the_setting(enabled);")
            .expect("the worker hears of it");
        assert!(write < follow);
        assert!(!body.contains("log_app"), "the worker writes the line");
    }

    #[test]
    fn the_hotspot_commands_are_registered() {
        let lib = include_str!("lib.rs");
        for name in [
            "app_settings::hotspot_sharing,",
            "app_settings::set_hotspot_sharing,",
        ] {
            assert_eq!(lib.matches(name).count(), 1, "{name}");
        }
    }
}
