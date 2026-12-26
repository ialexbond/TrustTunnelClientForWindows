//! The always-on drop journal (37.1 D-24, D-07, E-08, E-12).
//!
//! A drop on a default install used to leave nothing behind: the full logs sit behind the
//! `.enable_logs` flag. This journal is the small exception that is always written. One JSON object
//! per line in `logs/drops.log`, fixed codes and numbers only, so the file is safe to hand to
//! somebody else: no path, host, address, server name, network identifier or typed text (D-29).
//! The server NAME appears only in the plain-words summary (`summary_en`, `describe`), which the
//! owner allowed in D-07 and which is never stored here.
//!
//! LC-06: a server is not stored by its manifest id either. Ids are a slug of the profile's file
//! name, which comes from the wizard user name, the endpoint name or the imported file name (a
//! host). The journal stores `server_ref`, a salted hash of the id under a per-install salt kept in
//! `drops.salt` next to the journal, and the readers resolve it back by hashing the ids the
//! manifest knows (`recent_resolved_at`). An id the manifest no longer has resolves to no server.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use chrono::{DateTime, Duration as ChronoDuration, FixedOffset, Local, SecondsFormat};
use serde::{Deserialize, Serialize};
use tauri::Emitter;

/// Journal cap before it rotates into `drops.log.1` (E-12). Two files at most, so the folder never
/// holds more than about half a megabyte of it.
pub(crate) const DROP_JOURNAL_MAX_BYTES: u64 = 262_144;
/// How many entries the window and the report ask for.
const RECENT_DROPS_LIMIT: usize = 20;
/// D-17 / DD-10 / L-09: how many near-drops the list adds on top of `RECENT_DROPS_LIMIT`.
const NEAR_DROPS_RECENT_LIMIT: usize = 10;
/// WR-04: how many near-drops the journal takes per hour. A flapping line writes many of them, and
/// the file rotates by bytes only (one backup), so without a bound they would push older real drops
/// out of both files. It is a rate, not a total: a near-drop is journaled only while fewer than this
/// many in the live file started within the last `NEAR_DROPS_WINDOW_MINUTES`, so the list keeps the
/// newest near-drops instead of freezing on the oldest. At most 288 a day, about 90 KB of lines, so
/// real drops survive days of constant flapping across the live file and its backup. Past the rate a
/// near-drop is not journaled (its app.log summary line is still written).
const NEAR_DROPS_PER_HOUR: usize = 12;
/// The length of the WR-04 rate window.
const NEAR_DROPS_WINDOW_MINUTES: i64 = 60;
/// A server name in a plain-words line is cut here (T-37.1-19).
const NAME_MAX_CHARS: usize = 64;
/// Longest server id the journal takes, the longest id the manifest can make: the slug of a file
/// stem at the NTFS name limit (255 characters minus `.toml`), then `-<8 hex>` from `id_from_path`
/// and `-<up to 12 hex><4 hex>` from `creation_id` (`commands/manifest.rs`). It is stored only as a
/// reference.
const MAX_ID_CHARS: usize = 250 + 9 + 17;
/// Domain tag of the server reference hash.
const TAG_SERVER: &[u8] = b"drop-server";
/// Hex digits of the salted hash kept in a reference (128 bits).
const REF_HEX: usize = 32;
/// Stable code of a refused planned-restart kind (T-37.1-17).
pub(crate) const ERR_DROP_KIND_UNKNOWN: &str = "DROP_KIND_UNKNOWN";
/// Stable code of a planned-restart server host outside the SSH host whitelist (SAFETY-01).
pub(crate) const ERR_DROP_HOST_INVALID: &str = "DROP_HOST_INVALID";
/// The one line of an announced restart that touches no live session of the app (LC-02). Fixed
/// text: no server name, no host.
const PLANNED_NOT_LIVE: &str =
    "[drop_journal] planned restart of a server the live session does not use - nothing held back (E-01)";

/// The one line of a near-drop the journal did not take because the last hour already holds the
/// most it takes (WR-04). Fixed text.
const NEAR_DROP_NOT_JOURNALED: &str =
    "[drop_journal] near-drop not journaled - the journal already holds the most near-drops it keeps (WR-04)";

/// The one line of an announced restart whose reconnect did not start (R2-02). Fixed text.
const PLANNED_WITHDRAWN: &str =
    "[drop_journal] planned restart withdrawn - its reconnect did not start (E-01)";

/// What the entry records: a lost connection, a restart the app caused on purpose (E-01), or a
/// near-drop (D-06).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum DropKind {
    Drop,
    PlannedRestart,
    /// D-06 / DD-09: a run of failed probes the app did not act on. It never raises the drop
    /// notice and has its own wording; its cause stays `TunnelLost` and its `at` is the first
    /// failed probe, so the period and server-viewer windows treat it like any other entry.
    NearDrop,
}

/// Why the connection ended. A closed list: the journal never stores free text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum DropCause {
    TunnelLost,
    InternetLost,
    CoreRecovery,
    /// The panel had the server restart its endpoint a moment before the core lost it.
    ServerRestarted,
    CoreExited,
    /// CONN-DNS-03: no site opened by name, so the app reconnected the same server once.
    NamesLost,
    ClientVerbose,
    ServerVerbose,
}

/// What the app did about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum DropAction {
    Recovered,
    Http2Switch,
    Failover,
    GaveUp,
    UserDisconnected,
    /// The user started a connect by hand while this drop was still open (window or tray).
    UserConnected,
    PlannedReconnect,
    /// D-06: the failed-probe run of a near-drop ended and the session was kept as it was.
    KeptSession,
}

/// The protocol the session ran on. The one protocol-in-use type of the phase: the session view
/// (37.1-08), the draft (37.1-11) and the report (37.1-12) share it as is, so no string mapping
/// exists anywhere. An unknown protocol is `None` of `Option<ProtocolInUse>`, never a variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ProtocolInUse {
    Http2,
    Http3,
    Auto,
}

/// One journal line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DropEntry {
    pub id: String,
    /// RFC 3339 local time with the UTC offset.
    pub at: String,
    pub kind: DropKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ProtocolInUse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_secs: Option<u64>,
    pub cause: DropCause,
    pub action: DropAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed_server_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gone_ms: Option<u64>,
}

/// A drop that has been declared but not yet settled. Opens at the declaration, closes when the
/// walk lands, gives up or the user disconnects.
#[derive(Debug, Clone)]
pub(crate) struct DropDraft {
    pub opened_at: String,
    pub opened_instant: Instant,
    pub server_id: Option<String>,
    pub protocol: Option<ProtocolInUse>,
    pub session_secs: Option<u64>,
    pub cause: DropCause,
}

impl DropDraft {
    /// Opens a draft at the moment a drop is declared, timed from that moment. Ids that are not
    /// plain slugs are dropped so a draft can never carry a path or an address into the journal.
    /// The app opens every draft through `open_at`; this form is the tests' shorthand.
    #[cfg(test)]
    pub(crate) fn open(
        server_id: Option<String>,
        protocol: Option<ProtocolInUse>,
        session_secs: Option<u64>,
        cause: DropCause,
    ) -> Self {
        let now = Instant::now();
        Self::open_at(server_id, protocol, session_secs, cause, now, now)
    }

    /// LC-04: opens a draft declared at `now` whose outage began at `first_symptom` (the first
    /// failed probe of the episode, the first sample of a lost uplink, the start of a core
    /// recovery). The draft is timed from the symptom, so the «internet was gone» time and its
    /// local time say when the user lost the internet, not when the app was sure of it. A symptom
    /// later than `now` is read as `now`.
    pub(crate) fn open_at(
        server_id: Option<String>,
        protocol: Option<ProtocolInUse>,
        session_secs: Option<u64>,
        cause: DropCause,
        first_symptom: Instant,
        now: Instant,
    ) -> Self {
        let first_symptom = first_symptom.min(now);
        let before = chrono::Duration::from_std(now.saturating_duration_since(first_symptom))
            .unwrap_or_else(|_| chrono::Duration::zero());
        Self {
            // Local time with the UTC offset, millisecond precision.
            opened_at: (Local::now() - before).to_rfc3339_opts(SecondsFormat::Millis, false),
            opened_instant: first_symptom,
            server_id: safe_id(server_id),
            protocol,
            session_secs,
            cause,
        }
    }

    /// DET-03 / DD-08: moves the start back to `first_symptom` when that is earlier, so the gone
    /// time runs from the first failed probe of the run. It never moves a draft forward. A
    /// `opened_at` that does not parse stays as it is; the instant still moves.
    pub(crate) fn start_no_later_than(&mut self, first_symptom: Instant) {
        if first_symptom >= self.opened_instant {
            return;
        }
        let back = self.opened_instant.saturating_duration_since(first_symptom);
        if let (Ok(opened), Ok(back)) = (
            chrono::DateTime::parse_from_rfc3339(&self.opened_at),
            chrono::Duration::from_std(back),
        ) {
            self.opened_at = (opened - back).to_rfc3339_opts(SecondsFormat::Millis, false);
        }
        self.opened_instant = first_symptom;
    }

    /// Settles the draft. `gone_ms` is the time from the first symptom to `now`.
    pub(crate) fn close(
        self,
        action: DropAction,
        landed_server_id: Option<String>,
        now: Instant,
    ) -> DropEntry {
        self.close_as(DropKind::Drop, action, landed_server_id, now)
    }

    /// Settles the draft as an entry of `kind`: a drop, or a restart the app caused (LC-03).
    pub(crate) fn close_as(
        self,
        kind: DropKind,
        action: DropAction,
        landed_server_id: Option<String>,
        now: Instant,
    ) -> DropEntry {
        let gone = now
            .saturating_duration_since(self.opened_instant)
            .as_millis();
        DropEntry {
            id: uuid::Uuid::new_v4().simple().to_string(),
            at: self.opened_at,
            kind,
            server_id: self.server_id,
            protocol: self.protocol,
            session_secs: self.session_secs,
            cause: self.cause,
            action,
            landed_server_id: safe_id(landed_server_id),
            gone_ms: Some(u64::try_from(gone).unwrap_or(u64::MAX)),
        }
    }
}

/// D-06 / DD-09: the entry of a near-drop, a run of failed probes from `run_start` to `run_end`
/// that the app did not act on. The cause stays `TunnelLost` and `at` is the first failed probe,
/// so `resolve_period` and the server viewer's window work unchanged; `gone_ms` is the run length.
pub(crate) fn near_drop_entry(
    server_id: Option<String>,
    protocol: Option<ProtocolInUse>,
    session_secs: Option<u64>,
    run_start: Instant,
    run_end: Instant,
    now: Instant,
) -> DropEntry {
    DropDraft::open_at(
        server_id,
        protocol,
        session_secs,
        DropCause::TunnelLost,
        run_start,
        now,
    )
    .close_as(DropKind::NearDrop, DropAction::KeptSession, None, run_end)
}

/// LC-03: how a restart the app caused ended, which decides what its entry says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlannedEnd {
    /// Its reconnect connected again.
    Landed,
    /// Its reconnect failed or its walk gave up: the user is left without a connection.
    Failed,
    /// The user disconnected while it was in progress.
    UserDisconnected,
    /// The user connected another server while it was in progress.
    UserConnected,
}

/// LC-03: the entry of a restart the app caused, written when it ends and saying what happened. A
/// landing is the «плановый перезапуск … переподключилось намеренно» line; a failure is a drop of
/// its own (it raises the drop notice), so the log never claims a reconnect that did not happen.
/// The gone time runs from the announcement.
pub(crate) fn planned_entry(draft: DropDraft, end: PlannedEnd, now: Instant) -> DropEntry {
    let (kind, action) = match end {
        PlannedEnd::Landed => (DropKind::PlannedRestart, DropAction::PlannedReconnect),
        PlannedEnd::Failed => (DropKind::Drop, DropAction::GaveUp),
        PlannedEnd::UserDisconnected => (DropKind::PlannedRestart, DropAction::UserDisconnected),
        PlannedEnd::UserConnected => (DropKind::PlannedRestart, DropAction::UserConnected),
    };
    draft.close_as(kind, action, None, now)
}

/// A drop period reaches this far before the drop and after its end (LS-10).
pub(crate) const DROP_MARGIN_MINUTES: i64 = 15;
/// The longest gone time a drop period counts (24 hours).
pub(crate) const GONE_MAX_MS: u64 = 24 * 3600 * 1000;

/// The period of a drop: from 15 minutes before its first symptom (`at`) to 15 minutes after the
/// tunnel was back (L-19, LS-10). The one source of it: the incident report and the server panel
/// both read it from here, so they cannot disagree about the window. `None` when `at` is not a
/// time. A gone time above 24 hours is held to 24 hours, so a damaged line cannot overflow a sum.
pub(crate) fn drop_period(
    at: &str,
    gone_ms: Option<u64>,
) -> Option<(DateTime<FixedOffset>, DateTime<FixedOffset>)> {
    let start = DateTime::parse_from_rfc3339(at).ok()?;
    let gone = gone_ms
        .map(|ms| ms.min(GONE_MAX_MS))
        .and_then(|ms| i64::try_from(ms).ok())
        .map_or(ChronoDuration::zero(), ChronoDuration::milliseconds);
    let margin = ChronoDuration::minutes(DROP_MARGIN_MINUTES);
    // LS-10: the window ends 15 minutes after the drop ended (its start plus the time the tunnel
    // was gone), so a long failover walk keeps its own 15 minutes after it.
    Some((start - margin, start + gone + margin))
}

/// A journal entry as the window gets it, with server names resolved at read time.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DropView {
    pub id: String,
    pub at: String,
    pub kind: DropKind,
    pub server_name: Option<String>,
    pub landed_server_name: Option<String>,
    pub cause: DropCause,
    pub action: DropAction,
    pub protocol: Option<ProtocolInUse>,
    pub session_secs: Option<u64>,
    pub gone_ms: Option<u64>,
    /// L-19: the drop's period from `drop_period`, RFC 3339, for every kind (near-drops included,
    /// DET-02). The server panel reads its window here instead of keeping its own margins. `None`
    /// when `at` is not a time.
    pub window_start: Option<String>,
    pub window_end: Option<String>,
}

/// Payload of the `drop-recorded` event: the id only (the window reads the rest through
/// `get_recent_drops`).
#[derive(Clone, Serialize)]
struct DropRecordedPayload {
    id: String,
}

static DROP_JOURNAL: Mutex<Option<File>> = Mutex::new(None);

/// `logs/drops.log` in the data root.
pub(crate) fn drops_path() -> PathBuf {
    crate::ssh::user_data_dir().join("logs").join("drops.log")
}

/// `<journal>.1`, the one backup.
fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// A server id the journal may store: letters, digits, `-` and `_` only. Real ids are a slug of the
/// config file name plus eight hex digits, so anything else (a path separator, a dot, a colon) is
/// not an id and is left out rather than written (SAFETY-01, T-37.1-16).
fn safe_id(id: Option<String>) -> Option<String> {
    id.filter(|value| {
        !value.is_empty()
            && value.chars().count() <= MAX_ID_CHARS
            && value
                .chars()
                .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    })
}

/// LC-06: the per-install salt of the journal at `journal`, in `drops.salt` next to it.
fn salt_path(journal: &Path) -> PathBuf {
    journal.with_file_name("drops.salt")
}

/// The salt as stored: 64 hex digits. Anything else (no file, a hand edit) is no salt.
fn read_salt(journal: &Path) -> Option<String> {
    fs::read_to_string(salt_path(journal))
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|salt| salt.len() == 64 && salt.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The salt for a write, created with the first entry that names a server. `None` when it can be
/// neither read nor written: the entry is then stored without servers rather than with raw ids.
fn salt_for_write(journal: &Path) -> Option<String> {
    if let Some(salt) = read_salt(journal) {
        return Some(salt);
    }
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let salt: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    if let Some(dir) = journal.parent() {
        let _ = fs::create_dir_all(dir);
    }
    crate::commands::manifest::write_bytes_atomic(&salt_path(journal), salt.as_bytes()).ok()?;
    Some(salt)
}

/// LC-06: the stored reference of a manifest id: `s` and 32 hex digits of a salted hash.
fn server_ref(salt: &str, id: &str) -> String {
    let hash = crate::net_identity::salted_hash(salt.as_bytes(), TAG_SERVER, id.as_bytes());
    format!("s{}", &hash[..REF_HEX])
}

/// LC-06: what the journal at `journal` stores for a manifest id. Without a salt the server is left
/// out rather than named.
fn reference_at(journal: &Path, id: Option<String>) -> Option<String> {
    let id = safe_id(id)?;
    Some(server_ref(&salt_for_write(journal)?, &id))
}

/// The reference of the server whose profile lives at `profile`, for a line of another log: the
/// same words an entry of the journal carries, so the two can be put side by side, and nothing that
/// names the server. `None` when the manifest does not list the profile.
pub(crate) fn reference_of_profile(profile: &str) -> Option<String> {
    reference_at(
        &drops_path(),
        crate::connectivity::config_id_for_path(profile),
    )
}

/// LC-06: entries as the readers need them, with each stored reference turned back into the
/// manifest id it was made from. `ids` are the ids the manifest knows now; a reference none of them
/// makes (a deleted server, a line from before LC-06, another install's salt) resolves to `None`.
pub(crate) fn resolve_server_refs(
    entries: Vec<DropEntry>,
    journal: &Path,
    ids: &[String],
) -> Vec<DropEntry> {
    let known: Vec<(String, &String)> = read_salt(journal)
        .map(|salt| ids.iter().map(|id| (server_ref(&salt, id), id)).collect())
        .unwrap_or_default();
    let resolve = |stored: Option<String>| {
        stored.and_then(|reference| {
            known
                .iter()
                .find(|(candidate, _)| *candidate == reference)
                .map(|(_, id)| (*id).clone())
        })
    };
    entries
        .into_iter()
        .map(|mut entry| {
            entry.server_id = resolve(entry.server_id.take());
            entry.landed_server_id = resolve(entry.landed_server_id.take());
            entry
        })
        .collect()
}

/// `recent_at` with the server references resolved against `ids`.
pub(crate) fn recent_resolved_at(path: &Path, limit: usize, ids: &[String]) -> Vec<DropEntry> {
    resolve_server_refs(recent_at(path, limit), path, ids)
}

/// WR-04: every entry still on disk (both files), newest first, servers resolved against `ids`. The
/// journal is bounded by rotation, so reading all of it is cheap, and no window can hide an older
/// drop from the list or the report.
pub(crate) fn all_resolved_at(path: &Path, ids: &[String]) -> Vec<DropEntry> {
    recent_resolved_at(path, usize::MAX, ids)
}

/// The ids of the servers the manifest knows now.
fn manifest_ids() -> Vec<String> {
    crate::commands::manifest::read_manifest(&crate::ssh::user_data_dir())
        .map(|manifest| {
            manifest
                .configs
                .into_iter()
                .map(|config| config.id)
                .collect()
        })
        .unwrap_or_default()
}

/// The live journal's whole content, newest first, with its servers resolved against the manifest.
pub(crate) fn all_resolved() -> Vec<DropEntry> {
    all_resolved_at(&drops_path(), &manifest_ids())
}

/// Opens the journal for appending at startup. Unlike the full logs this does not look at
/// `.enable_logs`: a drop on a default install must leave a trace (D-24).
pub fn init() {
    let mut guard = DROP_JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    crate::logging::ensure_log_file_open(&drops_path(), &mut guard);
}

/// Append one entry to the journal at `path`, rotating past the cap and recreating a deleted file.
///
/// The error texts carry no path (D-29). The file is rotated by renaming it to `.1` (the previous
/// backup is replaced) after the held handle was dropped, then opened again.
pub(crate) fn append_at(
    path: &Path,
    slot: &mut Option<File>,
    entry: &DropEntry,
) -> Result<(), String> {
    let mut entry = entry.clone();
    // LC-06: the ids go in as salted references only; without a salt they are left out.
    entry.server_id = reference_at(path, entry.server_id.take());
    entry.landed_server_id = reference_at(path, entry.landed_server_id.take());
    let line = serde_json::to_string(&entry).map_err(|_| "DROP_JOURNAL_ENCODE".to_string())?;

    // E-12: a journal the user deleted by hand is created again by this very entry.
    crate::logging::ensure_log_file_open(path, slot);
    let over_cap = fs::metadata(path)
        .map(|meta| meta.len() > DROP_JOURNAL_MAX_BYTES)
        .unwrap_or(false);
    if over_cap {
        *slot = None;
        if fs::rename(path, backup_path(path)).is_err() {
            // The cap matters more than the old lines: never let a stuck rename grow the file.
            let _ = fs::remove_file(path);
        }
        crate::logging::ensure_log_file_open(path, slot);
    }

    let file = slot
        .as_mut()
        .ok_or_else(|| "DROP_JOURNAL_UNAVAILABLE".to_string())?;
    file.write_all(format!("{line}\n").as_bytes())
        .and_then(|_| file.flush())
        .map_err(|_| "DROP_JOURNAL_WRITE".to_string())
}

/// Up to `limit` entries from `path` and its `.1` backup, newest first. Lines that do not parse
/// (a half-written last line, a hand edit) are skipped.
pub(crate) fn recent_at(path: &Path, limit: usize) -> Vec<DropEntry> {
    let mut entries = Vec::new();
    for file in [backup_path(path), path.to_path_buf()] {
        let Ok(bytes) = fs::read(&file) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        entries.extend(
            text.lines()
                .filter_map(|line| serde_json::from_str::<DropEntry>(line.trim()).ok()),
        );
    }
    entries.reverse();
    entries.truncate(limit);
    entries
}

/// WR-04: how many near-drops the live file at `path` holds that started within the hour up to
/// `at`. The backup does not count: it is discarded whole at the next rotation, so only the live
/// file decides what a new near-drop can take. A line whose time does not parse is not counted.
fn near_drops_in_window(path: &Path, at: DateTime<FixedOffset>) -> usize {
    let Ok(bytes) = fs::read(path) else { return 0 };
    let from = at - ChronoDuration::minutes(NEAR_DROPS_WINDOW_MINUTES);
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| serde_json::from_str::<DropEntry>(line.trim()).ok())
        .filter(|entry| entry.kind == DropKind::NearDrop)
        .filter_map(|entry| DateTime::parse_from_rfc3339(&entry.at).ok())
        .filter(|started| *started > from)
        .count()
}

/// WR-04: is a near-drop over the hourly rate? The window is taken from the entry's own start, so
/// a long flap never freezes the list: a newer near-drop is judged by the hour before it. A start
/// that does not parse is judged by the local clock.
fn near_drop_over_rate(path: &Path, entry: &DropEntry) -> bool {
    let at =
        DateTime::parse_from_rfc3339(&entry.at).unwrap_or_else(|_| Local::now().fixed_offset());
    near_drops_in_window(path, at) >= NEAR_DROPS_PER_HOUR
}

/// Writes the journal line and, for app.log, the plain-words summary. The summary is logged even
/// when the journal write failed, and the journal is written even when the full logs are off.
///
/// WR-04: a near-drop is not journaled while the live file already holds `NEAR_DROPS_PER_HOUR` of
/// them from the hour before it, so a flapping line cannot rotate real drops out of the journal.
/// One fixed app.log line says so. `Ok(true)` when the entry was written, `Ok(false)` when a
/// near-drop was skipped (the caller then keeps no core excerpt for it). `core_moved_to_http2`
/// tells the core's own move to HTTP/2 in the summary (see `record_noting_http2`).
pub(crate) fn record_at_noting_http2(
    path: &Path,
    slot: &mut Option<File>,
    entry: &DropEntry,
    names: &dyn Fn(&str) -> Option<String>,
    core_moved_to_http2: bool,
) -> Result<bool, String> {
    let written = if entry.kind == DropKind::NearDrop && near_drop_over_rate(path, entry) {
        crate::logging::log_app("info", NEAR_DROP_NOT_JOURNALED);
        Ok(false)
    } else {
        append_at(path, slot, entry).map(|()| true)
    };
    let server = entry.server_id.as_deref().and_then(names);
    let landed = entry.landed_server_id.as_deref().and_then(names);
    crate::logging::log_app(
        "info",
        &render(
            entry,
            server.as_deref(),
            landed.as_deref(),
            false,
            core_moved_to_http2,
        ),
    );
    written
}

/// `record_at_noting_http2` without the move, the form the journal tests write with.
#[cfg(test)]
pub(crate) fn record_at(
    path: &Path,
    slot: &mut Option<File>,
    entry: &DropEntry,
    names: &dyn Fn(&str) -> Option<String>,
) -> Result<bool, String> {
    record_at_noting_http2(path, slot, entry, names, false)
}

/// D-21: does this action end the session? The marker is deleted on these. A recovery, a switch,
/// a failover, a planned restart or a kept session leaves a live session behind.
pub(crate) fn ends_session(action: DropAction) -> bool {
    matches!(
        action,
        DropAction::GaveUp | DropAction::UserDisconnected | DropAction::UserConnected
    )
}

/// D-06: only a real drop raises the `drop-recorded` event (the notice, the desktop plate, the
/// card change). A planned restart and a near-drop are journalled quietly.
pub(crate) fn raises_drop_notice(entry: &DropEntry) -> bool {
    entry.kind == DropKind::Drop
}

/// Writes one entry to the live journal and, for a drop, tells the window (`drop-recorded`, id
/// only). A failure is reported with a fixed phrase and never reaches the caller: a journal that
/// cannot be written must not break the reconnect it describes. Returns whether the entry went into
/// the journal (false for a skipped near-drop or a failed write).
pub(crate) fn record(entry: &DropEntry, app: Option<&tauri::AppHandle>) -> bool {
    record_noting_http2(entry, app, false)
}

/// `record`, where `core_moved_to_http2` says inside the summary that the core also moved the
/// session to HTTP/2 when it recovered. D-21: that end is then one app.log line, not a separate
/// move line next to the drop summary with a second length for the same moment.
pub(crate) fn record_noting_http2(
    entry: &DropEntry,
    app: Option<&tauri::AppHandle>,
    core_moved_to_http2: bool,
) -> bool {
    let names = manifest_names();
    let written = {
        let mut guard = DROP_JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
        record_at_noting_http2(
            &drops_path(),
            &mut guard,
            entry,
            &names,
            core_moved_to_http2,
        )
    };
    if written.is_err() {
        eprintln!("[drop_journal] an entry could not be written");
    }
    let journaled = matches!(written, Ok(true));
    // D-21: a drop that ends the session is a recorded end; a planned restart or a near-drop
    // leaves the session live.
    if entry.kind == DropKind::Drop && ends_session(entry.action) {
        crate::session_marker::clear();
    }
    if raises_drop_notice(entry) {
        if let Some(app) = app {
            let _ = app.emit(
                "drop-recorded",
                DropRecordedPayload {
                    id: entry.id.clone(),
                },
            );
        }
    }
    journaled
}

/// Server names by manifest id, read once. A missing or unreadable manifest answers `None`.
fn manifest_names() -> impl Fn(&str) -> Option<String> {
    let configs = crate::commands::manifest::read_manifest(&crate::ssh::user_data_dir())
        .map(|manifest| manifest.configs)
        .unwrap_or_default();
    move |id: &str| {
        configs
            .iter()
            .find(|config| config.id == id)
            .map(|config| config.name.clone())
    }
}

/// A server display name as it may appear in a plain-words line: control characters (newlines
/// included) turned into spaces, passed through `sanitize` like every other log text, and cut to
/// 64 characters (T-37.1-19). This is the one place a typed name enters the summary.
pub(crate) fn clean_name(name: &str) -> String {
    let flat: String = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    crate::logging::sanitize(&flat)
        .trim()
        .chars()
        .take(NAME_MAX_CHARS)
        .collect()
}

pub(crate) fn protocol_text(protocol: ProtocolInUse, ru: bool) -> &'static str {
    match (protocol, ru) {
        (ProtocolInUse::Http2, _) => "HTTP/2",
        (ProtocolInUse::Http3, _) => "HTTP/3",
        (ProtocolInUse::Auto, true) => "автоматический выбор",
        (ProtocolInUse::Auto, false) => "automatic choice",
    }
}

fn cause_text(cause: DropCause, ru: bool) -> &'static str {
    match (cause, ru) {
        (DropCause::TunnelLost, true) => "туннель перестал пропускать трафик",
        (DropCause::TunnelLost, false) => "the tunnel stopped passing traffic",
        (DropCause::InternetLost, true) => "пропал интернет",
        (DropCause::InternetLost, false) => "the internet connection was lost",
        // Whether it came back is the business of the next sentence.
        (DropCause::CoreRecovery, true) => "соединение с сервером оборвалось",
        (DropCause::CoreRecovery, false) => "the connection to the server broke",
        (DropCause::ServerRestarted, true) => "сервер перезапущен из приложения",
        (DropCause::ServerRestarted, false) => "the server was restarted from the app",
        (DropCause::CoreExited, true) => "процесс ядра завершился",
        (DropCause::CoreExited, false) => "the core process exited",
        (DropCause::NamesLost, true) => "сайты не открывались по именам",
        (DropCause::NamesLost, false) => "site names were not resolved",
        (DropCause::ClientVerbose, true) => "переключён подробный журнал клиента",
        (DropCause::ClientVerbose, false) => "the client verbose log mode was switched",
        (DropCause::ServerVerbose, true) => "переключён подробный журнал сервера",
        (DropCause::ServerVerbose, false) => "the server verbose log mode was switched",
    }
}

fn action_text(action: DropAction, landed: Option<&str>, ru: bool) -> String {
    match (action, ru) {
        (DropAction::Recovered, true) => "переподключилось к тому же серверу".to_string(),
        (DropAction::Recovered, false) => "reconnected to the same server".to_string(),
        (DropAction::Http2Switch, true) => "перевело эту сессию на HTTP/2".to_string(),
        (DropAction::Http2Switch, false) => "switched this session to HTTP/2".to_string(),
        (DropAction::Failover, true) => match landed {
            Some(name) => format!("переключилось на другой сервер {name}"),
            None => "переключилось на другой сервер".to_string(),
        },
        (DropAction::Failover, false) => match landed {
            Some(name) => format!("switched to another server {name}"),
            None => "switched to another server".to_string(),
        },
        (DropAction::GaveUp, true) => "не нашло рабочий сервер и остановилось".to_string(),
        (DropAction::GaveUp, false) => "found no working server and stopped".to_string(),
        (DropAction::UserDisconnected, true) => "вы отключились сами".to_string(),
        (DropAction::UserDisconnected, false) => "you disconnected".to_string(),
        (DropAction::UserConnected, true) => "вы подключились сами".to_string(),
        (DropAction::UserConnected, false) => "you connected by hand".to_string(),
        (DropAction::PlannedReconnect, true) => "переподключилось намеренно".to_string(),
        (DropAction::PlannedReconnect, false) => "reconnected on purpose".to_string(),
        (DropAction::KeptSession, true) => "соединение сохранилось".to_string(),
        (DropAction::KeptSession, false) => "the connection was kept".to_string(),
    }
}

/// `2 h 5 min`, `3 min 20 s`, `45 s` (Russian: `ч`, `мин`, `с`).
pub(crate) fn duration_text(secs: u64, ru: bool) -> String {
    let (hours, minutes, seconds) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    let (h, m, s) = if ru {
        ("ч", "мин", "с")
    } else {
        ("h", "min", "s")
    };
    if hours > 0 {
        if minutes > 0 {
            format!("{hours} {h} {minutes} {m}")
        } else {
            format!("{hours} {h}")
        }
    } else if minutes > 0 {
        if seconds > 0 {
            format!("{minutes} {m} {seconds} {s}")
        } else {
            format!("{minutes} {m}")
        }
    } else {
        format!("{seconds} {s}")
    }
}

/// How long the internet was gone: milliseconds under a second, then tenths of a second, then
/// the minutes form for a long outage.
fn gone_text(ms: u64, ru: bool) -> String {
    if ms < 1000 {
        return format!("{ms} {}", if ru { "мс" } else { "ms" });
    }
    if ms >= 60_000 {
        return duration_text(ms / 1000, ru);
    }
    let tenths = format!("{}.{}", ms / 1000, (ms % 1000) / 100);
    if ru {
        format!("{} с", tenths.replace('.', ","))
    } else {
        format!("{tenths} s")
    }
}

/// The length of a near-drop's failed-probe run, or «unknown» when the entry has none.
fn near_drop_span(gone_ms: Option<u64>, ru: bool) -> String {
    match gone_ms {
        Some(ms) => gone_text(ms, ru),
        None if ru => "неизвестно".to_string(),
        None => "unknown".to_string(),
    }
}

/// D-21: who ended the connection, as the closing clause of a drop or planned-restart summary.
/// The app's own actions end a drop automatically; a planned restart that reconnected as planned
/// says so; a hand-made end is «manually». A near-drop ended nothing (the connection lived on), so
/// it gets no clause, and neither does a combination no writer produces.
fn ended_clause(kind: DropKind, action: DropAction, ru: bool) -> Option<&'static str> {
    let manual = matches!(
        action,
        DropAction::UserDisconnected | DropAction::UserConnected
    );
    let text = match (kind, action, manual) {
        (DropKind::NearDrop, _, _) => return None,
        (_, _, true) => (" Завершено вручную.", " Ended manually."),
        (DropKind::PlannedRestart, DropAction::PlannedReconnect, _) => (
            " Завершено автоматически (плановый перезапуск).",
            " Ended automatically (planned restart).",
        ),
        (
            DropKind::Drop,
            DropAction::Http2Switch
            | DropAction::Failover
            | DropAction::Recovered
            | DropAction::GaveUp,
            _,
        ) => (" Завершено автоматически.", " Ended automatically."),
        _ => return None,
    };
    Some(if ru { text.0 } else { text.1 })
}

/// The one builder of the plain-words text. Names arrive already resolved; they pass through
/// `clean_name` here and nowhere else.
fn render(
    entry: &DropEntry,
    server_name: Option<&str>,
    landed_name: Option<&str>,
    ru: bool,
    core_moved_to_http2: bool,
) -> String {
    let quoted = |name: &str| format!("«{}»", clean_name(name));
    let server = match (server_name, ru) {
        (Some(name), _) => quoted(name),
        (None, true) => "неизвестен".to_string(),
        (None, false) => "unknown".to_string(),
    };
    let landed = landed_name.map(quoted);

    let mut text = match (ru, entry.kind) {
        (true, DropKind::Drop) => format!("Сервер: {server}, обрыв связи."),
        (true, DropKind::PlannedRestart) => format!("Сервер: {server}, плановый перезапуск."),
        (false, DropKind::Drop) => format!("Server: {server}, connection dropped."),
        (false, DropKind::PlannedRestart) => format!("Server: {server}, planned restart."),
        (true, DropKind::NearDrop) => {
            let span = near_drop_span(entry.gone_ms, true);
            format!("Сервер: {server}, почти обрыв: проверки не проходили {span}, соединение сохранилось.")
        }
        (false, DropKind::NearDrop) => {
            let span = near_drop_span(entry.gone_ms, false);
            format!(
                "Server: {server}, near-drop: probes failed for {span}, the connection was kept."
            )
        }
    };
    if let Some(protocol) = entry.protocol {
        let word = protocol_text(protocol, ru);
        text.push_str(&if ru {
            format!(" Протокол: {word}.")
        } else {
            format!(" Protocol: {word}.")
        });
    }
    if let Some(secs) = entry.session_secs {
        let span = duration_text(secs, ru);
        text.push_str(&if ru {
            format!(" Сессия длилась {span}.")
        } else {
            format!(" The session lasted {span}.")
        });
    }
    if entry.kind == DropKind::NearDrop {
        // DD-09: a near-drop prints no cause, action or «internet was gone» part.
        return text;
    }
    let cause = cause_text(entry.cause, ru);
    let action = action_text(entry.action, landed.as_deref(), ru);
    text.push_str(&if ru {
        format!(" Причина: {cause}. Что сделало приложение: {action}.")
    } else {
        format!(" Cause: {cause}. What the app did: {action}.")
    });
    if let Some(ms) = entry.gone_ms {
        let span = gone_text(ms, ru);
        text.push_str(&if ru {
            format!(" Интернета не было {span}.")
        } else {
            format!(" The internet was gone for {span}.")
        });
    }
    if core_moved_to_http2 {
        text.push_str(if ru {
            " Ядро само перешло на HTTP/2."
        } else {
            " The core moved itself to HTTP/2."
        });
    }
    // D-21: every end names who ended the connection.
    if let Some(clause) = ended_clause(entry.kind, entry.action, ru) {
        text.push_str(clause);
    }
    text
}

/// English summary for app.log, built from fixed phrases plus the server display names (D-07).
#[cfg(test)]
pub(crate) fn summary_en(
    entry: &DropEntry,
    server_name: Option<&str>,
    landed_name: Option<&str>,
) -> String {
    render(entry, server_name, landed_name, false, false)
}

/// Plain words for the screen and the report, Russian or English. Names are resolved by the
/// caller's lookup, so a deleted server reads as unknown.
pub(crate) fn describe(
    entry: &DropEntry,
    names: &dyn Fn(&str) -> Option<String>,
    ru: bool,
) -> String {
    let server = entry.server_id.as_deref().and_then(names);
    let landed = entry.landed_server_id.as_deref().and_then(names);
    render(entry, server.as_deref(), landed.as_deref(), ru, false)
}

/// D-21: who ended a session the user ended. «Manually» is the owner's word for every one of
/// them; the variant only says which door it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndedBy {
    /// The disconnect button, the tray, or a server switch from the window (it disconnects first).
    Disconnect,
    /// The disconnect leg of a save-and-reconnect with new settings.
    Reconnect,
    /// The app is exiting (tray exit, shutdown, updater).
    AppExit,
}

impl EndedBy {
    /// The fixed English phrase of app.log.
    fn phrase(self) -> &'static str {
        match self {
            EndedBy::Disconnect => "ended manually (disconnect)",
            EndedBy::Reconnect => "ended manually (reconnect with new settings)",
            EndedBy::AppExit => "ended manually (app exit)",
        }
    }
}

/// «Name», HTTP/2: whom a line of app.log is about. The server name is the D-07 exception and passes
/// through `clean_name`; what is not known reads as "unknown".
pub(crate) fn server_and_protocol(
    server_name: Option<&str>,
    protocol: Option<ProtocolInUse>,
) -> String {
    let server = server_name
        .map(clean_name)
        .filter(|name| !name.is_empty())
        .map_or_else(|| "unknown".to_string(), |name| format!("«{name}»"));
    let protocol = protocol.map_or("unknown", |p| protocol_text(p, false));
    format!("{server}, {protocol}")
}

/// Whom a connect is about, for its line in app.log: the name and the protocol of the saved profile
/// at this path. The line is written before the path guard, so a path no profile has is not opened.
pub(crate) fn connect_target(config_path: &str) -> String {
    let manifest = crate::commands::manifest::read_manifest(&crate::ssh::user_data_dir());
    connect_target_in(&manifest.unwrap_or_default().configs, config_path)
}

fn connect_target_in(
    configs: &[crate::commands::manifest::ConfigEntry],
    config_path: &str,
) -> String {
    let key = crate::lifecycle::canonical_path_key(config_path);
    let entry = configs
        .iter()
        .find(|entry| crate::lifecycle::canonical_path_key(&entry.path) == key);
    let protocol = entry
        .and_then(|entry| crate::profile_store::read_text(Path::new(&entry.path)).ok())
        .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
        .and_then(|doc| {
            let facts = crate::session_override::read_session_facts(&doc);
            crate::session_override::protocol_in_use(&facts, false)
        });
    server_and_protocol(entry.map(|entry| entry.name.as_str()), protocol)
}

/// D-07 / D-21: the one short line for a session the user ended while no drop was open. English
/// like every app.log summary. The server name is the D-07 exception and passes through
/// `clean_name` like in `summary_en`; everything else is a fixed phrase or a number. An unknown
/// server, protocol or length reads as "unknown".
pub(crate) fn session_end_line(
    server_name: Option<&str>,
    protocol: Option<ProtocolInUse>,
    session_secs: Option<u64>,
    ended_by: EndedBy,
) -> String {
    let length = session_secs.map_or_else(|| "unknown".to_string(), |s| duration_text(s, false));
    format!(
        "Server: {}, lived {length}, {}.",
        server_and_protocol(server_name, protocol),
        ended_by.phrase()
    )
}

/// D-07 / D-21: write the session-end line to app.log. A user-ended session is not a drop: nothing
/// goes to `drops.log` and no `drop-recorded` event fires, so `get_recent_drops` and the report
/// dialog never list it.
pub(crate) fn log_session_end(
    server_name: Option<&str>,
    protocol: Option<ProtocolInUse>,
    session_secs: Option<u64>,
    ended_by: EndedBy,
) {
    crate::logging::log_app(
        "info",
        &session_end_line(server_name, protocol, session_secs, ended_by),
    );
    // D-21: a recorded end is not an unexpected one.
    crate::session_marker::clear();
}

/// D-21 (CORE-H3-01): the one line for the moment the core moves itself from HTTP/3 to HTTP/2
/// inside the session. English like every app.log summary; the server name passes `clean_name`,
/// everything else is a fixed phrase or a number. An unknown server or length reads as "unknown".
pub(crate) fn core_moved_to_http2_line(
    server_name: Option<&str>,
    lived_secs: Option<u64>,
) -> String {
    let server = server_name.map_or_else(
        || "unknown".to_string(),
        |name| format!("«{}»", clean_name(name)),
    );
    let lived = lived_secs.map_or_else(|| "unknown".to_string(), |s| duration_text(s, false));
    format!(
        "Server: {server}, HTTP/3 lived {lived}; the core moved itself to HTTP/2 after its own recovery. Ended automatically (core recovery)."
    )
}

/// The display name of the server with manifest id `id`, `None` when the manifest is unreadable or
/// no longer lists it.
pub(crate) fn server_name(id: &str) -> Option<String> {
    manifest_names()(id)
}

/// Whitelist the cause a planned restart may carry: exactly the two verbose-mode switches (E-01,
/// T-37.1-17). Anything else is refused before any write.
fn planned_cause(kind: &str) -> Result<DropCause, String> {
    match kind {
        "client-verbose" => Ok(DropCause::ClientVerbose),
        "server-verbose" => Ok(DropCause::ServerVerbose),
        _ => Err(ERR_DROP_KIND_UNKNOWN.to_string()),
    }
}

/// LC-02 / SR-04: the checks of an announcement, before anything is read. The kind is whitelisted
/// and so is the host of the restarted server (`validate_ssh_host`, SAFETY-01); a refused value
/// opens nothing and writes nothing. The error never echoes the value.
pub(crate) fn checked_target(kind: &str, host: Option<&str>) -> Result<DropCause, String> {
    let cause = planned_cause(kind)?;
    if let Some(host) = host {
        crate::ssh::sanitize::validate_ssh_host(host)
            .map_err(|_| ERR_DROP_HOST_INVALID.to_string())?;
    }
    Ok(cause)
}

/// LC-02 / SR-04: does the announced restart cut the app's own session? The client verbose switch
/// restarts the app's core, so it does whenever a session is live. The server verbose switch
/// restarts the endpoint at `host`, so it does only when the live session runs through that server
/// (its profile names the host); an unrelated server, a missing host and no live session hold
/// nothing back. `live_profile` is the live profile's text.
pub(crate) fn planned_target_is_live(
    cause: DropCause,
    host: Option<&str>,
    status: crate::commands::vpn::VpnStatus,
    live_profile: Option<&str>,
) -> bool {
    if !crate::commands::ssh_commands::status_is_live(status) {
        return false;
    }
    match cause {
        DropCause::ClientVerbose => true,
        DropCause::ServerVerbose => match (host, live_profile) {
            (Some(host), Some(text)) => {
                crate::commands::ssh_commands::session_uses_host(text, host)
            }
            _ => false,
        },
        _ => false,
    }
}

/// E-01 (LC-01, LC-03): announce a restart the app is about to cause for the live session whose
/// profile key is `session_key`. The kind is checked first, so a refused kind opens nothing. The
/// window opens with its draft (`draft`, the live session's facts, gets the kind's cause); nothing
/// is written until the restart ends (`planned_entry`).
pub(crate) fn open_planned_window(
    ctx: &mut crate::session_override::SessionContext,
    kind: &str,
    session_key: String,
    mut draft: DropDraft,
    connected: bool,
    now: Instant,
) -> Result<(), String> {
    draft.cause = planned_cause(kind)?;
    crate::session_override::begin_planned_restart(
        ctx,
        crate::session_override::PlannedRestart::new(session_key, draft, connected, now),
    );
    Ok(())
}

pub(crate) fn views_from(
    entries: Vec<DropEntry>,
    names: &dyn Fn(&str) -> Option<String>,
) -> Vec<DropView> {
    entries
        .into_iter()
        .map(|entry| {
            let window = drop_period(&entry.at, entry.gone_ms);
            let text =
                |time: DateTime<FixedOffset>| time.to_rfc3339_opts(SecondsFormat::AutoSi, false);
            DropView {
                window_start: window.map(|(start, _)| text(start)),
                window_end: window.map(|(_, end)| text(end)),
                server_name: entry.server_id.as_deref().and_then(names),
                landed_server_name: entry.landed_server_id.as_deref().and_then(names),
                id: entry.id,
                at: entry.at,
                kind: entry.kind,
                cause: entry.cause,
                action: entry.action,
                protocol: entry.protocol,
                session_secs: entry.session_secs,
                gone_ms: entry.gone_ms,
            }
        })
        .collect()
}

/// D-17 / DD-10 / L-09: the newest `drops_limit` drops and planned restarts plus the newest
/// `near_limit` near-drops from `entries` (newest first), kept in that order. Near-drops count
/// against their own quota only, so a noisy night of them never pushes a real drop or a planned
/// restart out of the list.
pub(crate) fn pick_recent(
    entries: Vec<DropEntry>,
    drops_limit: usize,
    near_limit: usize,
) -> Vec<DropEntry> {
    let (mut drops, mut near) = (0usize, 0usize);
    entries
        .into_iter()
        .filter(|entry| {
            let (count, limit) = if entry.kind == DropKind::NearDrop {
                (&mut near, near_limit)
            } else {
                (&mut drops, drops_limit)
            };
            *count += 1;
            *count <= limit
        })
        .collect()
}

/// The list the drop notice, the report dialog and the server viewer show: the whole journal on
/// disk, then the per-kind quotas (WR-04: no read window sits in front of them).
pub(crate) fn recent_list_at(path: &Path, ids: &[String]) -> Vec<DropEntry> {
    pick_recent(
        all_resolved_at(path, ids),
        RECENT_DROPS_LIMIT,
        NEAR_DROPS_RECENT_LIMIT,
    )
}

/// The newest drops and planned restarts plus the newest near-drops, for the drop notice, the
/// report dialog and the server viewer. Near-drops have their own quota (D-17, DD-10) so they never
/// push real drops out. Names come from the manifest at read time; a deleted server has none.
#[tauri::command]
pub fn get_recent_drops() -> Vec<DropView> {
    views_from(
        recent_list_at(&drops_path(), &manifest_ids()),
        &manifest_names(),
    )
}

/// The window announces a restart the app is about to cause itself (`client-verbose` or
/// `server-verbose`), so the reconnect that follows is journalled as planned and never as a drop.
/// `host` names the restarted server of `server-verbose` (the SSH host of the server panel); the
/// client switch needs none, and a caller that sends none for the server switch holds nothing back.
/// Both are checked first (LC-02, SR-04). The window opens only when the restart cuts the live
/// session: the app's own core, or the server that session runs through. The live session's
/// server and facts go into the draft, and its entry is written when its reconnect lands or fails
/// (LC-03). Otherwise nothing is held back and one fixed line says so.
#[tauri::command]
pub fn note_planned_restart(
    kind: String,
    host: Option<String>,
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::commands::AppState>,
) -> Result<(), String> {
    let cause = checked_target(&kind, host.as_deref())?;
    let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
    let config_path = state
        .config_path
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let live_profile = config_path
        .as_deref()
        .filter(|_| cause == DropCause::ServerVerbose)
        .and_then(|path| crate::profile_store::read_text(Path::new(path)).ok());
    let live = config_path.is_some()
        && planned_target_is_live(cause, host.as_deref(), status, live_profile.as_deref());
    let Some(config_path) = config_path.filter(|_| live) else {
        crate::logging::log_app("INFO", PLANNED_NOT_LIVE);
        return Ok(());
    };
    let connected = status == crate::commands::vpn::VpnStatus::Connected;
    // The draft reads the manifest and the session; it is built before the session lock is taken.
    let Some(draft) = crate::connectivity::drop_draft_for(&app, cause) else {
        return Ok(());
    };
    open_planned_window(
        &mut state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        &kind,
        crate::lifecycle::canonical_path_key(&config_path),
        draft,
        connected,
        Instant::now(),
    )
}

/// R2-02: take back an announcement whose reconnect did not start. The kind is checked first, as
/// for the announcement; the window of that kind closes with nothing written, and one fixed line
/// says so.
#[tauri::command]
pub fn withdraw_planned_restart(
    kind: String,
    state: tauri::State<'_, crate::commands::AppState>,
) -> Result<(), String> {
    let cause = planned_cause(&kind)?;
    let withdrawn = crate::session_override::withdraw_planned_restart(
        &mut state
            .session_context
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        cause,
    );
    if withdrawn {
        crate::logging::log_app("INFO", PLANNED_WITHDRAWN);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    /// The report window shows a cause it does not know as "not determined".
    #[test]
    fn the_window_has_words_for_every_cause() {
        use DropCause::*;
        // One after the other, so that a new cause does not compile without a place here.
        let next = |cause: &DropCause| match cause {
            TunnelLost => Some(InternetLost),
            InternetLost => Some(CoreRecovery),
            CoreRecovery => Some(ServerRestarted),
            ServerRestarted => Some(CoreExited),
            CoreExited => Some(NamesLost),
            NamesLost => Some(ClientVerbose),
            ClientVerbose => Some(ServerVerbose),
            ServerVerbose => None,
        };
        let window = include_str!("../../src/components/connection/IncidentReportDialog.tsx");
        let texts = [
            include_str!("../../src/shared/i18n/locales/ru.json"),
            include_str!("../../src/shared/i18n/locales/en.json"),
        ]
        .map(|file| serde_json::from_str::<serde_json::Value>(file).unwrap());
        for cause in std::iter::successors(Some(TunnelLost), next) {
            let code = serde_json::to_value(cause).unwrap();
            let code = code.as_str().unwrap();
            assert!(
                window.contains(&format!("\"{code}\": \"incident.cause.{code}\"")),
                "{code}"
            );
            for text in &texts {
                assert!(text["incident"]["cause"][code].is_string(), "{code}");
            }
        }
    }

    #[test]
    fn the_gone_time_counts_from_the_first_symptom_not_from_the_declaration() {
        // LC-04: the tunnel stops at T0, the drop is declared at T0+18 s after three failed
        // probes, and the same server takes it back 4 s later: the user had no internet 22 s.
        let declared = Instant::now();
        let t0 = declared - Duration::from_secs(18);
        let draft = DropDraft::open_at(None, None, None, DropCause::TunnelLost, t0, declared);
        let entry = draft.close(
            DropAction::Recovered,
            None,
            declared + Duration::from_secs(4),
        );
        assert_eq!(entry.gone_ms, Some(22_000));
        let at = chrono::DateTime::parse_from_rfc3339(&entry.at).unwrap();
        let ahead = Local::now().signed_duration_since(at).num_seconds();
        assert!(
            (17..=19).contains(&ahead),
            "the entry is dated at the symptom: {ahead}"
        );
    }

    #[test]
    fn a_symptom_after_the_declaration_reads_as_the_declaration() {
        let declared = Instant::now();
        let draft = DropDraft::open_at(
            None,
            None,
            None,
            DropCause::TunnelLost,
            declared + Duration::from_secs(5),
            declared,
        );
        assert_eq!(draft.opened_instant, declared);
    }

    fn temp_dir_for(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tt-{tag}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample(id: &str) -> DropEntry {
        DropEntry {
            id: id.to_string(),
            at: "2026-10-27T10:00:00.123+05:00".to_string(),
            kind: DropKind::Drop,
            server_id: Some("home-1a2b3c4d".to_string()),
            protocol: Some(ProtocolInUse::Http3),
            session_secs: Some(7500),
            cause: DropCause::TunnelLost,
            action: DropAction::Http2Switch,
            landed_server_id: None,
            gone_ms: Some(3200),
        }
    }

    fn no_names(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn an_appended_entry_comes_back_from_recent() {
        let dir = temp_dir_for("drops-roundtrip");
        let path = dir.join("drops.log");
        let mut slot = None;
        append_at(&path, &mut slot, &sample("a")).unwrap();
        let ids = ["home-1a2b3c4d".to_string()];
        assert_eq!(recent_resolved_at(&path, 20, &ids), vec![sample("a")]);
        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    /// LC-06 spy: an id made from a wizard user name or an imported host name never reaches the
    /// file; the stored value is a salted reference that only the manifest ids resolve.
    #[test]
    fn the_journal_stores_a_salted_reference_and_never_the_server_id() {
        let dir = temp_dir_for("drops-ref");
        let path = dir.join("drops.log");
        let mut slot = None;
        let user_id = "trusttunnel_swift-fox-1a2b3c4d";
        let host_id = "de1-example-com-5e6f7a8b";
        let entry = DropEntry {
            server_id: Some(user_id.to_string()),
            landed_server_id: Some(host_id.to_string()),
            action: DropAction::Failover,
            ..sample("a")
        };
        append_at(&path, &mut slot, &entry).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        for leaked in [
            "swift-fox",
            "trusttunnel_",
            "example-com",
            "1a2b3c4d",
            "5e6f7a8b",
        ] {
            assert!(!text.contains(leaked), "{leaked} in {text}");
        }
        let salt = fs::read_to_string(dir.join("drops.salt")).unwrap();
        assert_eq!(
            salt.trim().len(),
            64,
            "a per-install salt next to the journal"
        );
        let stored = recent_at(&path, 1);
        let reference = stored[0].server_id.clone().expect("a reference");
        assert!(
            reference.starts_with('s') && reference.len() == 33,
            "{reference}"
        );

        assert_eq!(
            reference_at(&path, Some(user_id.to_string())),
            Some(reference),
            "a line of another log names the server with the same words"
        );
        assert_eq!(reference_at(&path, Some("../x".to_string())), None);

        let ids = [host_id.to_string(), user_id.to_string()];
        let resolved = recent_resolved_at(&path, 1, &ids);
        assert_eq!(resolved[0].server_id.as_deref(), Some(user_id));
        assert_eq!(resolved[0].landed_server_id.as_deref(), Some(host_id));
        let unknown = recent_resolved_at(&path, 1, &[]);
        assert_eq!(
            unknown[0].server_id, None,
            "an id the manifest lost names nothing"
        );
        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_installs_store_the_same_server_under_different_references() {
        let mut refs = Vec::new();
        for tag in ["drops-salt-a", "drops-salt-b"] {
            let dir = temp_dir_for(tag);
            let path = dir.join("drops.log");
            let mut slot = None;
            append_at(&path, &mut slot, &sample("a")).unwrap();
            append_at(&path, &mut slot, &sample("b")).unwrap();
            let stored = recent_at(&path, 2);
            assert_eq!(
                stored[0].server_id, stored[1].server_id,
                "stable within one install"
            );
            refs.push(stored[0].server_id.clone());
            drop(slot);
            let _ = fs::remove_dir_all(&dir);
        }
        assert_ne!(refs[0], refs[1]);
    }

    #[test]
    fn an_old_line_with_a_plain_id_still_reads_and_names_nothing() {
        let dir = temp_dir_for("drops-legacy");
        let path = dir.join("drops.log");
        let old = serde_json::to_string(&sample("old")).unwrap();
        fs::write(&path, format!("{old}\n")).unwrap();
        let ids = ["home-1a2b3c4d".to_string()];
        let read = recent_resolved_at(&path, 20, &ids);
        assert_eq!(read.len(), 1, "the old line still parses");
        assert_eq!(read[0].server_id, None);
        assert_eq!(read[0].cause, DropCause::TunnelLost);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_longest_manifest_id_is_kept_as_a_reference() {
        let dir = temp_dir_for("drops-long-id");
        let path = dir.join("drops.log");
        let mut slot = None;
        let long = crate::commands::manifest::creation_id(std::path::Path::new(&format!(
            "C:/data/{}.toml",
            "a".repeat(250)
        )));
        let entry = DropEntry {
            server_id: Some(long.clone()),
            ..sample("a")
        };
        append_at(&path, &mut slot, &entry).unwrap();
        let read = recent_resolved_at(&path, 1, std::slice::from_ref(&long));
        assert_eq!(read[0].server_id.as_deref(), Some(long.as_str()));
        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn three_entries_come_back_newest_first() {
        let dir = temp_dir_for("drops-order");
        let path = dir.join("drops.log");
        let mut slot = None;
        for id in ["a", "b", "c"] {
            append_at(&path, &mut slot, &sample(id)).unwrap();
        }
        let ids: Vec<String> = recent_at(&path, 20).into_iter().map(|e| e.id).collect();
        assert_eq!(ids, ["c", "b", "a"]);
        assert_eq!(recent_at(&path, 2).len(), 2, "the limit must cut the list");
        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_journal_is_written_with_full_logs_off() {
        // No `.enable_logs` and no log channel in this test: the journal must not depend on either.
        let dir = temp_dir_for("drops-logs-off");
        let path = dir.join("logs").join("drops.log");
        let mut slot = None;
        record_at(&path, &mut slot, &sample("a"), &no_names).unwrap();
        assert_eq!(recent_at(&path, 20).len(), 1);
        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_deleted_journal_is_created_again_by_the_next_entry() {
        let dir = temp_dir_for("drops-delete");
        let path = dir.join("drops.log");
        let mut slot = None;
        append_at(&path, &mut slot, &sample("first")).unwrap();
        fs::remove_file(&path).unwrap();
        append_at(&path, &mut slot, &sample("second")).unwrap();
        let ids: Vec<String> = recent_at(&path, 20).into_iter().map(|e| e.id).collect();
        assert_eq!(ids, ["second"]);
        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_journal_over_the_cap_rotates_and_the_reader_spans_both_files() {
        let dir = temp_dir_for("drops-rotate");
        let path = dir.join("drops.log");
        let mut slot = None;
        let mut written = 0usize;
        while fs::metadata(&path).map(|m| m.len()).unwrap_or(0) <= DROP_JOURNAL_MAX_BYTES {
            append_at(&path, &mut slot, &sample(&format!("old{written}"))).unwrap();
            written += 1;
            assert!(written < 5000, "the journal never grew past the cap");
        }
        append_at(&path, &mut slot, &sample("new")).unwrap();
        assert!(dir.join("drops.log.1").exists(), "no backup after rotation");
        let current = fs::read_to_string(&path).unwrap();
        assert_eq!(current.lines().count(), 1, "the live file must start over");
        let recent = recent_at(&path, 20);
        assert_eq!(recent.len(), 20);
        assert_eq!(recent[0].id, "new");
        assert!(recent[1].id.starts_with("old"));
        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lines_that_do_not_parse_are_skipped() {
        let dir = temp_dir_for("drops-garbage");
        let path = dir.join("drops.log");
        let good = serde_json::to_string(&sample("a")).unwrap();
        fs::write(&path, format!("not json\n{good}\n{{\"half\":\n")).unwrap();
        assert_eq!(recent_at(&path, 20), vec![sample("a")]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// E-08 spy: what is stored on disk carries fixed codes and numbers only.
    #[test]
    fn a_stored_line_holds_no_path_address_toml_or_server_name() {
        let entry = DropEntry {
            landed_server_id: Some("work-5e6f7a8b".to_string()),
            action: DropAction::Failover,
            ..sample("a")
        };
        let line = serde_json::to_string(&entry).unwrap();
        assert!(
            !line.contains('\\') && !line.contains('/'),
            "path separator: {line}"
        );
        assert!(!line.contains(".toml"), "config file name: {line}");
        assert_eq!(
            crate::logging::mask_ip_addresses_for_report(&line),
            line,
            "an address-like value survived in the stored line"
        );
        let server_name = "Мой сервер";
        assert!(!line.contains(server_name));
        assert!(!line.contains('\n'));
    }

    #[test]
    fn an_unsafe_server_id_is_not_stored() {
        let dir = temp_dir_for("drops-id");
        let path = dir.join("drops.log");
        let mut slot = None;
        let entry = DropEntry {
            server_id: Some(r"C:\Users\x\home.toml".to_string()),
            landed_server_id: Some("203.0.113.4".to_string()),
            ..sample("a")
        };
        append_at(&path, &mut slot, &entry).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("Users") && !text.contains(".toml") && !text.contains("203.0.113.4")
        );
        let stored = recent_at(&path, 1);
        assert_eq!(stored[0].server_id, None);
        assert_eq!(stored[0].landed_server_id, None);
        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_english_summary_uses_fixed_phrases_and_the_server_name() {
        let text = summary_en(&sample("a"), Some("Home"), None);
        assert!(text.contains("«Home»"), "{text}");
        assert!(text.contains("HTTP/3"), "{text}");
        assert!(text.contains("2 h 5 min"), "{text}");
        assert!(text.contains("tunnel"), "{text}");
        assert!(text.contains("HTTP/2"), "{text}");
        assert!(text.contains("3.2 s"), "{text}");
        assert!(
            !text.contains("home-1a2b3c4d"),
            "the id must not be printed: {text}"
        );
    }

    #[test]
    fn a_server_name_in_the_summary_is_sanitised_flattened_and_cut() {
        let nasty = format!("line1\nline2 203.0.113.7 {}", "x".repeat(200));
        let text = summary_en(&sample("a"), Some(&nasty), None);
        assert!(!text.contains('\n') && !text.contains('\r'), "{text:?}");
        assert!(!text.contains("203.0.113.7"), "{text}");
        let inside = text
            .split('«')
            .nth(1)
            .and_then(|s| s.split('»').next())
            .unwrap();
        assert!(
            inside.chars().count() <= 64,
            "{} chars",
            inside.chars().count()
        );
    }

    #[test]
    fn a_record_logs_the_summary_with_the_name_but_the_journal_never_holds_it() {
        let dir = temp_dir_for("drops-record");
        let path = dir.join("drops.log");
        let mut slot = None;
        let mut capture = crate::logging::AppLogCapture::install();
        record_at(&path, &mut slot, &sample("a"), &|id: &str| {
            (id == "home-1a2b3c4d").then(|| "Моя Бухара".to_string())
        })
        .unwrap();
        let lines = capture.lines();
        drop(capture);
        assert!(lines.iter().any(|l| l.contains("Моя Бухара")), "{lines:?}");
        assert!(!fs::read_to_string(&path).unwrap().contains("Бухара"));
        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_closed_draft_keeps_its_facts_and_measures_the_gap() {
        let draft = DropDraft::open(
            Some("home-1a2b3c4d".to_string()),
            Some(ProtocolInUse::Http3),
            Some(90),
            DropCause::InternetLost,
        );
        let later = draft.opened_instant + Duration::from_millis(1500);
        let entry = draft.close(
            DropAction::Failover,
            Some("work-5e6f7a8b".to_string()),
            later,
        );
        assert_eq!(entry.kind, DropKind::Drop);
        assert_eq!(entry.gone_ms, Some(1500));
        assert_eq!(entry.cause, DropCause::InternetLost);
        assert_eq!(entry.protocol, Some(ProtocolInUse::Http3));
        assert_eq!(entry.session_secs, Some(90));
        assert_eq!(entry.server_id.as_deref(), Some("home-1a2b3c4d"));
        assert_eq!(entry.landed_server_id.as_deref(), Some("work-5e6f7a8b"));
        assert_eq!(entry.action, DropAction::Failover);
        assert_eq!(entry.id.len(), 32);
        assert!(entry.at.contains('T') && (entry.at.contains('+') || entry.at.contains('-')));
    }

    #[test]
    fn a_planned_restart_accepts_the_two_verbose_kinds_only() {
        assert_eq!(
            planned_cause("client-verbose"),
            Ok(DropCause::ClientVerbose)
        );
        assert_eq!(
            planned_cause("server-verbose"),
            Ok(DropCause::ServerVerbose)
        );
        for bad in ["rm -rf", "", "CLIENT-VERBOSE", "tunnel-lost"] {
            assert_eq!(
                planned_cause(bad),
                Err("DROP_KIND_UNKNOWN".to_string()),
                "kind {bad:?}"
            );
        }
    }

    fn planned_draft() -> DropDraft {
        DropDraft::open(
            Some("home-1a2b3c4d".to_string()),
            Some(ProtocolInUse::Http3),
            Some(600),
            DropCause::ServerVerbose,
        )
    }

    /// LC-03: the entry says what happened, and only when it happened.
    #[test]
    fn a_planned_entry_says_how_the_restart_ended() {
        for (end, kind, action) in [
            (
                PlannedEnd::Landed,
                DropKind::PlannedRestart,
                DropAction::PlannedReconnect,
            ),
            (PlannedEnd::Failed, DropKind::Drop, DropAction::GaveUp),
            (
                PlannedEnd::UserDisconnected,
                DropKind::PlannedRestart,
                DropAction::UserDisconnected,
            ),
            (
                PlannedEnd::UserConnected,
                DropKind::PlannedRestart,
                DropAction::UserConnected,
            ),
        ] {
            let draft = planned_draft();
            let later = draft.opened_instant + Duration::from_secs(6);
            let entry = planned_entry(draft, end, later);
            assert_eq!((entry.kind, entry.action), (kind, action), "{end:?}");
            assert_eq!(entry.cause, DropCause::ServerVerbose);
            assert_eq!(entry.gone_ms, Some(6000));
        }
        let names = |_: &str| Some("Дом".to_string());
        let failed = planned_entry(planned_draft(), PlannedEnd::Failed, Instant::now());
        let ru = describe(&failed, &names, true);
        assert!(
            ru.contains("обрыв связи") && ru.contains("не нашло рабочий сервер"),
            "{ru}"
        );
        assert!(
            !ru.contains("намеренно"),
            "a failed reconnect is not «on purpose»: {ru}"
        );
    }

    #[test]
    fn describe_reads_in_russian_and_english() {
        let names = |id: &str| match id {
            "home-1a2b3c4d" => Some("Дом".to_string()),
            "work-5e6f7a8b" => Some("Работа".to_string()),
            _ => None,
        };
        let entry = DropEntry {
            action: DropAction::Failover,
            landed_server_id: Some("work-5e6f7a8b".to_string()),
            ..sample("a")
        };
        let ru = describe(&entry, &names, true);
        for part in ["«Дом»", "HTTP/3", "2 ч 5 мин", "«Работа»", "3,2 с"] {
            assert!(ru.contains(part), "{part} missing in {ru}");
        }
        let en = describe(&entry, &names, false);
        for part in ["«Дом»", "HTTP/3", "2 h 5 min", "«Работа»", "3.2 s"] {
            assert!(en.contains(part), "{part} missing in {en}");
        }

        let planned = planned_entry(planned_draft(), PlannedEnd::Landed, Instant::now());
        assert!(describe(&planned, &names, true).contains("плановый перезапуск"));
        assert!(describe(&planned, &names, false).contains("planned restart"));
        assert!(!describe(&planned, &names, false).contains("dropped"));
    }

    #[test]
    fn describe_names_an_unknown_server_in_words() {
        let ru = describe(&sample("a"), &no_names, true);
        assert!(ru.contains("Сервер: неизвестен"), "{ru}");
        assert!(!ru.contains("home-1a2b3c4d"));
    }

    #[test]
    fn views_resolve_names_and_leave_none_for_a_deleted_server() {
        let entry = DropEntry {
            action: DropAction::Failover,
            landed_server_id: Some("work-5e6f7a8b".to_string()),
            ..sample("a")
        };
        let views = views_from(vec![entry], &|id: &str| {
            (id == "home-1a2b3c4d").then(|| "Дом".to_string())
        });
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].server_name.as_deref(), Some("Дом"));
        assert_eq!(views[0].landed_server_name, None);
        assert_eq!(views[0].gone_ms, Some(3200));
        let json = serde_json::to_value(&views[0]).unwrap();
        assert_eq!(json["serverName"], "Дом");
        assert_eq!(json["protocol"], "http3");
        assert_eq!(json["cause"], "tunnel-lost");
    }

    #[test]
    fn a_drop_period_reaches_15_minutes_before_and_after_the_drop_ended() {
        let (start, end) = drop_period("2026-11-03T15:12:28.000+05:00", Some(61_000)).unwrap();
        let at = |text: &str| DateTime::parse_from_rfc3339(text).unwrap();
        assert_eq!(start, at("2026-11-03T14:57:28+05:00"));
        assert_eq!(end, at("2026-11-03T15:28:29+05:00"));
        assert_eq!(start.offset(), at("2026-11-03T15:12:28+05:00").offset());
        // No gone time: the start anchors the end too.
        let (_, end) = drop_period("2026-11-03T15:12:28.000+05:00", None).unwrap();
        assert_eq!(end, at("2026-11-03T15:27:28+05:00"));
    }

    #[test]
    fn a_gone_time_above_24_hours_is_held_to_24_hours_and_a_bad_time_has_no_period() {
        let (_, end) = drop_period("2026-11-03T15:12:28.000+05:00", Some(u64::MAX)).unwrap();
        let expected = DateTime::parse_from_rfc3339("2026-11-04T15:27:28+05:00").unwrap();
        assert_eq!(end, expected);
        assert_eq!(drop_period("not a time", Some(1000)), None);
        assert_eq!(drop_period("", None), None);
    }

    #[test]
    fn views_carry_the_drop_period_for_every_kind_and_null_for_a_bad_time() {
        let near = DropEntry {
            kind: DropKind::NearDrop,
            gone_ms: Some(8_000),
            at: "2026-10-27T10:00:00.000+05:00".to_string(),
            ..sample("n")
        };
        let bad = DropEntry {
            at: "garbage".to_string(),
            ..sample("b")
        };
        let views = views_from(vec![sample("a"), near, bad], &no_names);
        let json = serde_json::to_value(&views).unwrap();
        assert_eq!(json[0]["windowStart"], "2026-10-27T09:45:00.123+05:00");
        assert_eq!(json[0]["windowEnd"], "2026-10-27T10:15:03.323+05:00");
        assert_eq!(json[1]["windowStart"], "2026-10-27T09:45:00+05:00");
        assert_eq!(json[1]["windowEnd"], "2026-10-27T10:15:08+05:00");
        assert!(json[2]["windowStart"].is_null(), "{json}");
        assert!(json[2]["windowEnd"].is_null(), "{json}");
    }
}

#[cfg(test)]
mod planned_window_tests {
    use super::*;
    use crate::session_override::{in_planned_restart, SessionContext};

    fn draft() -> DropDraft {
        DropDraft::open(None, None, None, DropCause::TunnelLost)
    }

    #[test]
    fn an_announced_restart_opens_the_window_and_carries_the_kinds_cause() {
        for (kind, cause) in [
            ("client-verbose", DropCause::ClientVerbose),
            ("server-verbose", DropCause::ServerVerbose),
        ] {
            let mut ctx = SessionContext::default();
            let now = Instant::now();
            open_planned_window(&mut ctx, kind, "c:/cfg/a.toml".into(), draft(), true, now)
                .unwrap();
            assert!(in_planned_restart(&ctx, now), "{kind}");
            let planned = ctx.planned_restart.as_ref().unwrap();
            assert_eq!(planned.draft.cause, cause);
            assert_eq!(planned.session_key, "c:/cfg/a.toml");
        }
    }

    #[test]
    fn a_refused_kind_opens_nothing() {
        for kind in ["", "drop", "CLIENT-VERBOSE", "client-verbose ", "../x"] {
            let mut ctx = SessionContext::default();
            let now = Instant::now();
            let err =
                open_planned_window(&mut ctx, kind, "k".into(), draft(), true, now).unwrap_err();
            assert_eq!(err, ERR_DROP_KIND_UNKNOWN);
            assert!(!in_planned_restart(&ctx, now), "{kind:?}");
        }
    }

    const PROFILE_A: &str =
        "[endpoint]\nhostname = \"a.example.com\"\naddresses = [\"203.0.113.5:443\"]\n";

    /// LC-02 / SR-04: the session runs on server A; the verbose journal of server B is switched.
    #[test]
    fn only_a_restart_that_cuts_the_live_session_holds_its_drops_back() {
        use crate::commands::vpn::VpnStatus;
        let live = Some(PROFILE_A);
        let server = DropCause::ServerVerbose;
        assert!(!planned_target_is_live(
            server,
            Some("b.example.com"),
            VpnStatus::Connected,
            live
        ));
        assert!(planned_target_is_live(
            server,
            Some("a.example.com"),
            VpnStatus::Connected,
            live
        ));
        assert!(planned_target_is_live(
            server,
            Some("203.0.113.5"),
            VpnStatus::Reconnecting,
            live
        ));
        assert!(!planned_target_is_live(
            server,
            None,
            VpnStatus::Connected,
            live
        ));
        assert!(
            !planned_target_is_live(server, Some("a.example.com"), VpnStatus::Disconnected, live),
            "A as the last config with no session holds nothing back"
        );
        let client = DropCause::ClientVerbose;
        assert!(planned_target_is_live(
            client,
            None,
            VpnStatus::Connected,
            None
        ));
        assert!(!planned_target_is_live(
            client,
            None,
            VpnStatus::Disconnected,
            None
        ));
        assert!(!planned_target_is_live(
            client,
            None,
            VpnStatus::Error,
            None
        ));
    }

    #[test]
    fn the_kind_and_the_host_are_whitelisted_before_anything_is_read() {
        assert_eq!(
            checked_target("server-verbose", Some("a.example.com")),
            Ok(DropCause::ServerVerbose)
        );
        assert_eq!(
            checked_target("client-verbose", None),
            Ok(DropCause::ClientVerbose)
        );
        for bad in ["", "a b", "a;rm -rf /", "$(id)", "a\nb", "-oProxyCommand=x"] {
            assert_eq!(
                checked_target("server-verbose", Some(bad)),
                Err(ERR_DROP_HOST_INVALID.to_string()),
                "host {bad:?}"
            );
        }
        assert_eq!(
            checked_target("bogus", Some("a.example.com")),
            Err(ERR_DROP_KIND_UNKNOWN.to_string())
        );
        let source = include_str!("./drop_journal.rs").replace("\r\n", "\n");
        let head = format!("{} {}(", "pub fn", "note_planned_restart");
        let from_head = source.split(head.as_str()).nth(1).expect("the command");
        let body: String = from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())]
            .split_whitespace()
            .collect();
        let checked = body
            .find("checked_target(&kind,host.as_deref())?")
            .expect("checked");
        let first_read = body.find("state.").expect("a state read");
        assert!(
            checked < first_read,
            "the values are checked before anything is read"
        );
        assert!(body.contains("planned_target_is_live("));
    }

    /// LC-03: the announcement writes nothing; the entry waits for the restart to end.
    #[test]
    fn the_command_writes_no_entry_at_the_announcement() {
        let source = include_str!("./drop_journal.rs").replace("\r\n", "\n");
        let head = format!("{} {}(", "pub fn", "note_planned_restart");
        let from_head = source
            .split(head.as_str())
            .nth(1)
            .expect("the command exists");
        let body: String = from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())]
            .split_whitespace()
            .collect();
        assert!(body.contains("open_planned_window("));
        for write in ["record(", "append_at(", "planned_entry("] {
            assert!(!body.contains(write), "the announcement writes: {write}");
        }
    }
}

#[cfg(test)]
mod session_end_tests {
    use super::*;

    #[test]
    fn the_line_names_the_server_the_protocol_the_length_and_who_ended_it() {
        // D-21: the exact wording the owner reads in app.log.
        let line = session_end_line(
            Some("Home"),
            Some(ProtocolInUse::Http3),
            Some(43_500),
            EndedBy::Disconnect,
        );
        assert_eq!(
            line,
            "Server: «Home», HTTP/3, lived 12 h 5 min, ended manually (disconnect)."
        );
        assert!(!line.contains('\n'), "{line:?}");
    }

    #[test]
    fn each_ending_reason_has_its_own_fixed_phrase() {
        let phrase = |by| session_end_line(Some("Home"), Some(ProtocolInUse::Http2), Some(60), by);
        assert!(phrase(EndedBy::Disconnect).ends_with("ended manually (disconnect)."));
        assert!(
            phrase(EndedBy::Reconnect).ends_with("ended manually (reconnect with new settings).")
        );
        assert!(phrase(EndedBy::AppExit).ends_with("ended manually (app exit)."));
    }

    #[test]
    fn an_unknown_protocol_length_or_server_reads_as_unknown() {
        let line = session_end_line(None, None, None, EndedBy::Disconnect);
        assert_eq!(
            line,
            "Server: unknown, unknown, lived unknown, ended manually (disconnect)."
        );
        assert!(!line.contains("HTTP"), "{line}");
    }

    #[test]
    fn the_server_name_is_sanitised_flattened_and_cut_exactly_like_the_drop_summary() {
        let nasty = format!(
            "line1\nline2 C:\\Users\\Alice\\x.toml Bearer abc.def.ghijk 203.0.113.7 {}",
            "x".repeat(200)
        );
        let line = session_end_line(
            Some(&nasty),
            Some(ProtocolInUse::Http2),
            Some(5),
            EndedBy::Disconnect,
        );
        assert!(!line.contains('\n') && !line.contains('\r'), "{line:?}");
        assert!(!line.contains("203.0.113.7"), "{line}");
        let inside = line
            .split('«')
            .nth(1)
            .and_then(|s| s.split('»').next())
            .expect("a quoted name");
        assert!(
            inside.chars().count() <= 64,
            "{} chars",
            inside.chars().count()
        );
        // The same helper as the drop summary, so the two lines can never disagree on a name.
        assert_eq!(inside, clean_name(&nasty));
    }

    /// The line is written before the path guard: a path that is no saved profile is not even opened.
    #[test]
    fn a_connect_names_the_saved_profile_and_its_protocol_and_nothing_else() {
        let dir = crate::ssh::user_data_dir()
            .join(format!("tt-target-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = "[endpoint]\nhostname = \"home.example\"\nupstream_protocol = \"http2\"\n";
        let (saved, stray) = (dir.join("saved.toml"), dir.join("stray.toml"));
        std::fs::write(&saved, text).unwrap();
        std::fs::write(&stray, text).unwrap();
        let saved = saved.to_string_lossy().into_owned();
        let configs = [crate::commands::manifest::ConfigEntry {
            id: "a".to_string(),
            name: "Home".to_string(),
            path: saved.clone(),
            order: 0,
            last_used: true,
            copy: false,
        }];
        assert_eq!(connect_target_in(&configs, &saved), "«Home», HTTP/2");
        assert_eq!(
            connect_target_in(&configs, &stray.to_string_lossy()),
            "unknown, unknown"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logging_the_end_writes_one_app_log_line_and_touches_no_journal() {
        let mut capture = crate::logging::AppLogCapture::install();
        log_session_end(
            Some("Spy server 7f3a"),
            Some(ProtocolInUse::Http3),
            Some(61),
            EndedBy::AppExit,
        );
        let lines = capture.lines();
        drop(capture);
        let mine: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("Spy server 7f3a"))
            .collect();
        assert_eq!(mine.len(), 1, "{lines:?}");
        assert!(mine[0].contains("ended manually (app exit)"));

        let src = include_str!("./drop_journal.rs").replace("\r\n", "\n");
        let head = format!("{} {}(", "pub(crate) fn", "log_session_end");
        let body = src
            .split(head.as_str())
            .nth(1)
            .expect("log_session_end exists");
        let body = &body[..body.find("\n}\n").unwrap_or(body.len())];
        for forbidden in [
            "append_at(",
            "record_at(",
            "record(",
            ".emit(",
            "DROP_JOURNAL",
        ] {
            assert!(
                !body.contains(forbidden),
                "a user-ended session is not a drop: {forbidden}"
            );
        }
    }
}

#[cfg(test)]
mod core_moved_tests {
    use super::*;

    #[test]
    fn the_line_names_how_long_http3_lived_and_who_ended_it() {
        // D-21 (CORE-H3-01): the exact wording the owner reads in app.log.
        assert_eq!(
            core_moved_to_http2_line(Some("Home"), Some(43_200)),
            "Server: «Home», HTTP/3 lived 12 h; the core moved itself to HTTP/2 after its own recovery. Ended automatically (core recovery)."
        );
    }

    #[test]
    fn an_unknown_server_or_length_reads_as_unknown() {
        let line = core_moved_to_http2_line(None, None);
        assert!(
            line.starts_with("Server: unknown, HTTP/3 lived unknown;"),
            "{line}"
        );
        assert!(
            line.ends_with("Ended automatically (core recovery)."),
            "{line}"
        );
    }

    #[test]
    fn the_server_name_passes_clean_name_and_the_line_stays_one_line() {
        let nasty = "a\nb C:\\Users\\Alice\\x.toml 203.0.113.7";
        let line = core_moved_to_http2_line(Some(nasty), Some(1));
        assert!(!line.contains('\n') && !line.contains('\r'), "{line:?}");
        assert!(!line.contains("203.0.113.7"), "{line}");
        assert!(line.contains(&format!("«{}»", clean_name(nasty))), "{line}");
    }
}

#[cfg(test)]
mod ended_clause_tests {
    use super::*;

    fn entry(kind: DropKind, action: DropAction) -> DropEntry {
        DropEntry {
            id: "e1".to_string(),
            at: "2026-10-27T10:00:00.000+05:00".to_string(),
            kind,
            server_id: Some("home-1a2b3c4d".to_string()),
            protocol: Some(ProtocolInUse::Http3),
            session_secs: Some(120),
            cause: DropCause::TunnelLost,
            action,
            landed_server_id: None,
            gone_ms: Some(4000),
        }
    }

    fn texts(entry: &DropEntry) -> (String, String) {
        (
            summary_en(entry, Some("Home"), None),
            describe(entry, &|_: &str| Some("Home".to_string()), true),
        )
    }

    #[test]
    fn the_apps_own_actions_end_a_drop_automatically() {
        // D-21: every end says who ended the connection.
        for action in [
            DropAction::Http2Switch,
            DropAction::Failover,
            DropAction::Recovered,
            DropAction::GaveUp,
        ] {
            let (en, ru) = texts(&entry(DropKind::Drop, action));
            assert!(en.ends_with(" Ended automatically."), "{action:?}: {en}");
            assert!(
                ru.ends_with(" Завершено автоматически."),
                "{action:?}: {ru}"
            );
        }
    }

    #[test]
    fn a_core_recovery_that_moved_to_http2_says_so_inside_its_one_line() {
        // D-21 (owner's log, 2026-11-04): the recovery and the core's move to HTTP/2 are one end,
        // so the move is told inside the drop summary, before who ended it, and nowhere else.
        let mut recovery = entry(DropKind::Drop, DropAction::Recovered);
        recovery.cause = DropCause::CoreRecovery;
        let moved = render(&recovery, Some("Home"), None, false, true);
        assert!(
            moved.ends_with(
                " The internet was gone for 4.0 s. The core moved itself to HTTP/2. Ended automatically."
            ),
            "{moved}"
        );
        assert_eq!(moved.matches("The session lasted").count(), 1, "{moved}");
        // Without the move the summary is unchanged, and the window's text never carries it.
        let plain = summary_en(&recovery, Some("Home"), None);
        assert!(!plain.contains("HTTP/2"), "{plain}");
        assert_eq!(
            moved.replace(" The core moved itself to HTTP/2.", ""),
            plain
        );
        let (_, ru) = texts(&recovery);
        assert!(!ru.contains("HTTP/2"), "{ru}");
    }

    #[test]
    fn a_hand_made_end_says_manually() {
        for action in [DropAction::UserDisconnected, DropAction::UserConnected] {
            for kind in [DropKind::Drop, DropKind::PlannedRestart] {
                let (en, ru) = texts(&entry(kind, action));
                assert!(
                    en.ends_with(" Ended manually."),
                    "{kind:?} {action:?}: {en}"
                );
                assert!(
                    ru.ends_with(" Завершено вручную."),
                    "{kind:?} {action:?}: {ru}"
                );
            }
        }
    }

    #[test]
    fn a_planned_restart_that_reconnected_says_automatically_with_its_reason() {
        let (en, ru) = texts(&entry(
            DropKind::PlannedRestart,
            DropAction::PlannedReconnect,
        ));
        assert!(
            en.ends_with(" Ended automatically (planned restart)."),
            "{en}"
        );
        assert!(
            ru.ends_with(" Завершено автоматически (плановый перезапуск)."),
            "{ru}"
        );
    }

    #[test]
    fn a_near_drop_gets_no_ending_clause_because_nothing_ended() {
        let (en, ru) = texts(&entry(DropKind::NearDrop, DropAction::KeptSession));
        assert!(!en.contains("Ended "), "{en}");
        assert!(!ru.contains("Завершено"), "{ru}");
        assert_eq!(
            ended_clause(DropKind::NearDrop, DropAction::KeptSession, true),
            None
        );
    }
}

#[cfg(test)]
mod user_connected_tests {
    use super::*;

    fn closed_by_hand() -> DropEntry {
        let draft = DropDraft::open(
            Some("home-1a2b3c4d".to_string()),
            Some(ProtocolInUse::Http3),
            Some(120),
            DropCause::TunnelLost,
        );
        let at = draft.opened_instant + std::time::Duration::from_millis(4000);
        draft.close(DropAction::UserConnected, None, at)
    }

    #[test]
    fn the_wire_value_is_kebab_case_and_round_trips() {
        let entry = closed_by_hand();
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"action\":\"user-connected\""), "{json}");
        let back: DropEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(back.action, DropAction::UserConnected);
    }

    #[test]
    fn the_summary_says_the_user_connected_by_hand_in_both_languages() {
        let entry = closed_by_hand();
        let en = summary_en(&entry, Some("Amsterdam"), None);
        assert!(
            en.contains("What the app did: you connected by hand."),
            "{en}"
        );
        assert!(!en.contains("you disconnected"), "{en}");
        let ru = describe(&entry, &|_: &str| Some("Amsterdam".to_string()), true);
        assert!(
            ru.contains("Что сделало приложение: вы подключились сами."),
            "{ru}"
        );
    }
}

#[cfg(test)]
mod near_drop_tests {
    use super::*;
    use std::time::Duration;

    fn near_drop() -> DropEntry {
        let now = Instant::now();
        let t0 = now - Duration::from_secs(40);
        near_drop_entry(
            Some("home-1a2b3c4d".to_string()),
            Some(ProtocolInUse::Http3),
            Some(600),
            t0,
            t0 + Duration::from_secs(31),
            now,
        )
    }

    fn named(_: &str) -> Option<String> {
        Some("Name".to_string())
    }

    #[test]
    fn the_new_kind_and_action_use_kebab_case_and_old_lines_still_parse() {
        let entry = near_drop();
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"kind\":\"near-drop\""), "{json}");
        assert!(json.contains("\"action\":\"kept-session\""), "{json}");
        let back: DropEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(back.kind, DropKind::NearDrop);
        assert_eq!(back.action, DropAction::KeptSession);
        // A line written before the kind existed has neither word and parses as before.
        let old = r#"{"id":"a","at":"2026-10-27T10:00:00.123+05:00","kind":"drop","cause":"tunnel-lost","action":"recovered"}"#;
        let parsed: DropEntry = serde_json::from_str(old).unwrap();
        assert_eq!(parsed.kind, DropKind::Drop);
    }

    #[test]
    fn a_near_drop_entry_keeps_the_tunnel_lost_cause_and_the_run_length() {
        let entry = near_drop();
        assert_eq!(entry.kind, DropKind::NearDrop);
        assert_eq!(entry.action, DropAction::KeptSession);
        assert_eq!(entry.cause, DropCause::TunnelLost);
        assert_eq!(entry.gone_ms, Some(31_000));
        assert_eq!(entry.landed_server_id, None);
        // `at` is the first failed probe, 40 s before `now`.
        let at = chrono::DateTime::parse_from_rfc3339(&entry.at).unwrap();
        let ahead = Local::now().signed_duration_since(at).num_seconds();
        assert!(
            (39..=41).contains(&ahead),
            "dated at the first probe: {ahead}"
        );
    }

    #[test]
    fn a_near_drop_reads_in_its_own_words_in_both_languages() {
        let entry = near_drop();
        let ru = describe(&entry, &named, true);
        assert_eq!(
            ru,
            "Сервер: «Name», почти обрыв: проверки не проходили 31,0 с, соединение сохранилось. Протокол: HTTP/3. Сессия длилась 10 мин."
        );
        let en = describe(&entry, &named, false);
        assert_eq!(
            en,
            "Server: «Name», near-drop: probes failed for 31.0 s, the connection was kept. Protocol: HTTP/3. The session lasted 10 min."
        );
        assert_eq!(summary_en(&entry, Some("Name"), None), en);
        for forbidden in ["обрыв связи", "Причина", "Интернета не было"]
        {
            assert!(!ru.contains(forbidden), "{forbidden} in {ru}");
        }
        for forbidden in [
            "connection dropped",
            "Cause",
            "What the app did",
            "internet was gone",
        ] {
            assert!(!en.contains(forbidden), "{forbidden} in {en}");
        }
    }

    #[test]
    fn a_near_drop_without_a_length_reads_unknown() {
        let mut entry = near_drop();
        entry.gone_ms = None;
        assert!(describe(&entry, &named, true).contains("проверки не проходили неизвестно,"));
        assert!(describe(&entry, &named, false).contains("probes failed for unknown,"));
    }

    #[test]
    fn only_a_drop_raises_the_drop_notice() {
        let entry = near_drop();
        assert!(!raises_drop_notice(&entry));
        let drop = DropEntry {
            kind: DropKind::Drop,
            ..entry.clone()
        };
        assert!(raises_drop_notice(&drop));
        let planned = DropEntry {
            kind: DropKind::PlannedRestart,
            ..entry
        };
        assert!(!raises_drop_notice(&planned));
    }

    #[test]
    fn recording_a_near_drop_writes_the_line_and_logs_the_summary() {
        let dir =
            std::env::temp_dir().join(format!("tt-near-drop-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("drops.log");
        let mut slot = None;
        let entry = near_drop();
        let mut capture = crate::logging::AppLogCapture::install();
        record_at(&path, &mut slot, &entry, &named).unwrap();
        let lines = capture.lines();
        drop(capture);
        drop(slot);
        let stored = recent_at(&path, 5);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].kind, DropKind::NearDrop);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("near-drop: probes failed for 31.0 s")),
            "{lines:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn entry_of(id: &str, kind: DropKind) -> DropEntry {
        DropEntry {
            id: id.to_string(),
            at: "2026-10-27T10:00:00.000+05:00".to_string(),
            kind,
            server_id: None,
            protocol: None,
            session_secs: None,
            cause: DropCause::TunnelLost,
            action: DropAction::Recovered,
            landed_server_id: None,
            gone_ms: Some(1000),
        }
    }

    fn ids(entries: &[DropEntry]) -> Vec<String> {
        entries.iter().map(|e| e.id.clone()).collect()
    }

    #[test]
    fn the_recent_list_keeps_ten_drops_whatever_the_near_drop_count() {
        // Newest first: 30 near-drops, then 10 drops.
        let mut entries: Vec<DropEntry> = (0..30)
            .map(|i| entry_of(&format!("n{i}"), DropKind::NearDrop))
            .collect();
        entries.extend((0..10).map(|i| entry_of(&format!("d{i}"), DropKind::Drop)));
        let picked = pick_recent(entries, 20, 10);
        assert_eq!(picked.len(), 20);
        let near: Vec<_> = picked
            .iter()
            .filter(|e| e.kind == DropKind::NearDrop)
            .collect();
        assert_eq!(near.len(), 10);
        assert_eq!(near[0].id, "n0");
        assert_eq!(near[9].id, "n9");
        let drops: Vec<_> = picked.iter().filter(|e| e.kind == DropKind::Drop).collect();
        assert_eq!(drops.len(), 10);
        // Merged newest first: the order of the input is kept.
        let order = ids(&picked);
        let mut expected: Vec<String> = (0..10).map(|i| format!("n{i}")).collect();
        expected.extend((0..10).map(|i| format!("d{i}")));
        assert_eq!(order, expected);
    }

    #[test]
    fn without_near_drops_the_twenty_newest_drops_are_kept() {
        let entries: Vec<DropEntry> = (0..25)
            .map(|i| entry_of(&format!("d{i}"), DropKind::Drop))
            .collect();
        let picked = pick_recent(entries, 20, 10);
        let expected: Vec<String> = (0..20).map(|i| format!("d{i}")).collect();
        assert_eq!(ids(&picked), expected);
    }

    #[test]
    fn planned_restarts_count_in_the_drop_quota() {
        let mut entries: Vec<DropEntry> = (0..15)
            .map(|i| entry_of(&format!("p{i}"), DropKind::PlannedRestart))
            .collect();
        entries.extend((0..15).map(|i| entry_of(&format!("d{i}"), DropKind::Drop)));
        entries.extend((0..5).map(|i| entry_of(&format!("n{i}"), DropKind::NearDrop)));
        let picked = pick_recent(entries, 20, 10);
        assert_eq!(
            picked
                .iter()
                .filter(|e| e.kind != DropKind::NearDrop)
                .count(),
            20
        );
        assert_eq!(
            picked
                .iter()
                .filter(|e| e.kind == DropKind::NearDrop)
                .count(),
            5
        );
        assert!(picked.iter().any(|e| e.id == "p14"));
        assert!(!picked.iter().any(|e| e.id == "d5"));
    }

    #[test]
    fn thirty_near_drops_after_twenty_drops_leave_all_twenty_drops_in_the_list() {
        let dir = std::env::temp_dir().join(format!(
            "tt-recent-window-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("drops.log");
        let mut slot = None;
        for i in 0..20 {
            append_at(
                &path,
                &mut slot,
                &entry_of(&format!("d{i}"), DropKind::Drop),
            )
            .unwrap();
        }
        for i in 0..30 {
            append_at(
                &path,
                &mut slot,
                &entry_of(&format!("n{i}"), DropKind::NearDrop),
            )
            .unwrap();
        }
        drop(slot);
        // The same steps get_recent_drops takes: the whole journal, then the quotas.
        let picked = recent_list_at(&path, &[]);
        assert_eq!(
            picked.iter().filter(|e| e.kind == DropKind::Drop).count(),
            20,
            "{:?}",
            ids(&picked)
        );
        assert_eq!(
            picked
                .iter()
                .filter(|e| e.kind == DropKind::NearDrop)
                .count(),
            10
        );
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(NEAR_DROPS_RECENT_LIMIT, 10);
    }

    fn no_server_names(_: &str) -> Option<String> {
        None
    }

    fn flood_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tt-{tag}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_old_drop_behind_hundreds_of_near_drops_is_still_listed() {
        let dir = flood_dir("flood-list");
        // Its «not journaled» lines go to a capture of its own: without one they reach whichever
        // test holds the shared log capture at the time and break that test's count.
        let _quiet = crate::logging::AppLogCapture::install();
        let path = dir.join("drops.log");
        let mut slot = None;
        append_at(&path, &mut slot, &entry_of("old-drop", DropKind::Drop)).unwrap();
        // More than any read window: the list must not stop at the newest few hundred lines.
        for i in 0..600 {
            append_at(
                &path,
                &mut slot,
                &entry_of(&format!("n{i}"), DropKind::NearDrop),
            )
            .unwrap();
        }
        drop(slot);
        let listed = ids(&recent_list_at(&path, &[]));
        assert!(listed.contains(&"old-drop".to_string()), "{listed:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A near-drop that started `minutes` after the fixture's base time.
    fn near_at(id: &str, minutes: i64) -> DropEntry {
        let mut entry = entry_of(id, DropKind::NearDrop);
        let base = DateTime::parse_from_rfc3339(&entry.at).unwrap();
        entry.at =
            (base + ChronoDuration::minutes(minutes)).to_rfc3339_opts(SecondsFormat::Millis, true);
        entry
    }

    #[test]
    fn a_journal_takes_only_a_rate_of_near_drops_per_hour_and_keeps_real_drops() {
        let dir = flood_dir("near-cap");
        let path = dir.join("drops.log");
        let mut slot = None;
        let mut capture = crate::logging::AppLogCapture::install();
        record_at(
            &path,
            &mut slot,
            &entry_of("d-first", DropKind::Drop),
            &no_server_names,
        )
        .unwrap();
        // All within one hour: only the rate goes in.
        for i in 0..(NEAR_DROPS_PER_HOUR + 25) {
            record_at(
                &path,
                &mut slot,
                &near_at(&format!("n{i}"), 0),
                &no_server_names,
            )
            .unwrap();
        }
        // A real drop and a planned restart still go in while near-drops are over the rate.
        record_at(
            &path,
            &mut slot,
            &entry_of("d-last", DropKind::Drop),
            &no_server_names,
        )
        .unwrap();
        record_at(
            &path,
            &mut slot,
            &entry_of("p-last", DropKind::PlannedRestart),
            &no_server_names,
        )
        .unwrap();
        let lines = capture.lines();
        drop(capture);
        drop(slot);

        let stored = recent_at(&path, usize::MAX);
        let near = stored
            .iter()
            .filter(|e| e.kind == DropKind::NearDrop)
            .count();
        assert_eq!(near, NEAR_DROPS_PER_HOUR);
        let stored_ids = ids(&stored);
        for kept in ["d-first", "d-last", "p-last"] {
            assert!(stored_ids.contains(&kept.to_string()), "{stored_ids:?}");
        }
        let skipped = lines
            .iter()
            .filter(|l| l.contains(NEAR_DROP_NOT_JOURNALED))
            .count();
        assert_eq!(skipped, 25, "{lines:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_newest_near_drops_are_still_journaled_after_a_long_flap() {
        let dir = flood_dir("near-cap-newest");
        // Its «not journaled» lines go to a capture of its own: without one they reach whichever
        // test holds the shared log capture at the time and break that test's count.
        let _quiet = crate::logging::AppLogCapture::install();
        let path = dir.join("drops.log");
        let mut slot = None;
        // A flap far over the rate in the first hour, then one near-drop two hours later.
        for i in 0..(NEAR_DROPS_PER_HOUR * 10) {
            record_at(
                &path,
                &mut slot,
                &near_at(&format!("old{i}"), 0),
                &no_server_names,
            )
            .unwrap();
        }
        let first = record_at(&path, &mut slot, &near_at("fresh", 120), &no_server_names).unwrap();
        assert!(first, "a near-drop from a later hour is journaled");
        let skipped =
            record_at(&path, &mut slot, &near_at("old-again", 0), &no_server_names).unwrap();
        assert!(!skipped, "an hour already over the rate stays closed");
        drop(slot);
        let stored = ids(&recent_at(&path, usize::MAX));
        assert!(stored.contains(&"fresh".to_string()), "{stored:?}");
        assert_eq!(stored[0], "fresh");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_file_after_rotation_takes_near_drops_again() {
        let dir = flood_dir("near-cap-rotate");
        let path = dir.join("drops.log");
        let mut slot = None;
        for i in 0..NEAR_DROPS_PER_HOUR {
            record_at(
                &path,
                &mut slot,
                &near_at(&format!("n{i}"), 0),
                &no_server_names,
            )
            .unwrap();
        }
        let now = DateTime::parse_from_rfc3339("2026-10-27T10:00:00.000+05:00").unwrap();
        assert_eq!(near_drops_in_window(&path, now), NEAR_DROPS_PER_HOUR);
        drop(slot);
        fs::rename(&path, backup_path(&path)).unwrap();
        let mut slot = None;
        record_at(&path, &mut slot, &near_at("fresh", 0), &no_server_names).unwrap();
        assert_eq!(near_drops_in_window(&path, now), 1);
        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_draft_moves_back_to_an_earlier_symptom_and_never_forward() {
        let now = Instant::now();
        let mut draft = DropDraft::open_at(None, None, None, DropCause::TunnelLost, now, now);
        let before = chrono::DateTime::parse_from_rfc3339(&draft.opened_at).unwrap();

        draft.start_no_later_than(now - Duration::from_secs(25));
        assert_eq!(draft.opened_instant, now - Duration::from_secs(25));
        let moved = chrono::DateTime::parse_from_rfc3339(&draft.opened_at).unwrap();
        assert_eq!((before - moved).num_milliseconds(), 25_000);
        // Same millisecond RFC 3339 shape as an opened draft.
        assert_eq!(
            draft.opened_at.len(),
            before.to_rfc3339_opts(SecondsFormat::Millis, false).len()
        );

        let settled = draft.opened_at.clone();
        draft.start_no_later_than(now);
        assert_eq!(draft.opened_instant, now - Duration::from_secs(25));
        assert_eq!(draft.opened_at, settled);
    }

    #[test]
    fn an_unparsable_opened_at_stays_and_the_instant_still_moves() {
        let now = Instant::now();
        let mut draft = DropDraft::open_at(None, None, None, DropCause::TunnelLost, now, now);
        draft.opened_at = "not a time".to_string();
        draft.start_no_later_than(now - Duration::from_secs(5));
        assert_eq!(draft.opened_at, "not a time");
        assert_eq!(draft.opened_instant, now - Duration::from_secs(5));
    }
}

#[cfg(test)]
mod ends_session_tests {
    use super::*;

    #[test]
    fn only_the_three_closing_actions_end_the_session() {
        for ended in [
            DropAction::GaveUp,
            DropAction::UserDisconnected,
            DropAction::UserConnected,
        ] {
            assert!(ends_session(ended), "{ended:?} closes the session");
        }
        for open in [
            DropAction::Recovered,
            DropAction::Http2Switch,
            DropAction::Failover,
            DropAction::PlannedReconnect,
            DropAction::KeptSession,
        ] {
            assert!(!ends_session(open), "{open:?} leaves a live session");
        }
    }
}
