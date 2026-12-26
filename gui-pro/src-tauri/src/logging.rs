use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local, NaiveDateTime};
use tokio::sync::mpsc;

use crate::ssh::user_data_dir;

/// Today's per-file cap and the default of the `log_max_mb` setting (D-13).
pub(crate) const MAX_LOG_SIZE: u64 = 5 * 1024 * 1024; // 5 MB

// ─── Async Channel Architecture ───

/// L-14: `at` is the time the line was created, taken in `log_app` / `log_sidecar`. The writer
/// prints that stamp and never reads the clock itself: it can lag behind a core flood or block on
/// a rotation copy, and a stamp taken at write time then shifted and reordered events by seconds.
enum LogEntry {
    App {
        at: DateTime<Local>,
        level: String,
        message: String,
    },
    Sidecar {
        at: DateTime<Local>,
        line: String,
    },
    /// LC-05: write out everything sent before this, then answer. The exit path waits for the
    /// answer, bounded, so its last lines are on disk before the process ends.
    Flush(std::sync::mpsc::Sender<()>),
    /// DIAG-01: a control message the pump turned into an entry, placed after the core lines that
    /// were queued before it. The writer handles it; no caller sends it on a lane.
    Control(LogControl),
}

/// Which kind of drop an excerpt belongs to. The kind is part of the file name, and the retention
/// pass evicts near-drop excerpts before drop excerpts.
// `Drop` is asked for by the drop path (37.2-14), `NearDrop` by the near-drop writer (37.2-18).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExcerptKind {
    Drop,
    NearDrop,
}

impl ExcerptKind {
    fn suffix(&self) -> &'static str {
        match self {
            ExcerptKind::Drop => "drop",
            ExcerptKind::NearDrop => "near-drop",
        }
    }
}

/// DIAG-01: messages for the writer that are not log lines. They travel on their own small lane so
/// they never wait behind a core flood.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LogControl {
    /// Write the ring lines from `since` to a kept excerpt file. `core_ahead` is the number of core
    /// lines that were queued when the request was made; the writer writes those first.
    Snapshot {
        kind: ExcerptKind,
        since: DateTime<Local>,
        core_ahead: usize,
    },
}

/// App lane size. It also carries `Flush`, so an exit flush never waits behind core lines.
pub(crate) const APP_LANE_CAPACITY: usize = 1024;
/// Core lane size. The core's teardown alone writes about 37,000 lines; this keeps the burst the
/// writer can absorb in a short stall, and anything beyond it is counted in `LOST_CORE_LINES`.
pub(crate) const CORE_LANE_CAPACITY: usize = 8192;
/// L-13: at most this many core lines are written before the writer looks at the app lane again.
const CORE_LINES_PER_TURN: usize = 256;
/// The same bound for app lines (one write batch, as before the lanes were split).
const APP_LINES_PER_TURN: usize = 64;

/// L-13: app lines and core lines travel in separate lanes into the one writer task, so a core
/// flood (a 37k-line teardown) can neither push out nor starve the app's own decisive lines.
/// D-24: with full logs off neither lane, the writer nor a counter exists; `log_app` and
/// `log_sidecar` return at once.
///
/// The Mutex only protects an Option<Sender> (nanosecond lock).
/// No file I/O happens under this lock -- massive improvement over the old
/// Mutex<Option<LogState>> which held the lock during write_all+flush.
static APP_TX: Mutex<Option<mpsc::Sender<LogEntry>>> = Mutex::new(None);
static CORE_TX: Mutex<Option<mpsc::Sender<LogEntry>>> = Mutex::new(None);
static CONTROL_TX: Mutex<Option<mpsc::Sender<LogControl>>> = Mutex::new(None);

/// Control lane size: a drop asks for one excerpt, a near-drop for another; 16 never fills.
pub(crate) const CONTROL_LANE_CAPACITY: usize = 16;
/// DIAG-01: the ring keeps the core lines of this long ...
pub(crate) const CORE_RING_MAX_AGE: Duration = Duration::from_secs(180);
/// ... and never more than this many bytes of text.
pub(crate) const CORE_RING_MAX_BYTES: usize = 3 * 1024 * 1024;
/// Folder of the kept excerpts inside the logs folder.
pub(crate) const CORE_KEPT_DIR: &str = "core-kept";

/// DIAG-01: lines a lane refused (full or closed while logging is on). Plain atomics outside every
/// channel: the writer swaps them to zero and writes the count itself, straight into the file, so
/// the note that lines were lost cannot be lost the same way.
static LOST_APP_LINES: AtomicU64 = AtomicU64::new(0);
static LOST_CORE_LINES: AtomicU64 = AtomicU64::new(0);

/// Queue one entry on a lane. A refused entry is counted in `lost`; with no sender (logging off)
/// nothing happens at all.
fn send_on_lane(lane: &Mutex<Option<mpsc::Sender<LogEntry>>>, lost: &AtomicU64, entry: LogEntry) {
    let guard = lane.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref tx) = *guard {
        if tx.try_send(entry).is_err() {
            lost.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// L-12 / DIAG-01: the writer's own memory of the core's last minutes. It holds only text that
/// already passed `sanitize`, so an excerpt is never less redacted than sidecar.log, and it exists
/// only inside the writer (no second writer): with full logs off there is no writer, so no ring
/// (D-24).
pub(crate) struct CoreRing {
    lines: VecDeque<(DateTime<Local>, String)>,
    bytes: usize,
}

impl CoreRing {
    pub(crate) fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            bytes: 0,
        }
    }

    // Only the tests read the total.
    #[allow(dead_code)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.bytes
    }

    /// Drop the lines older than `CORE_RING_MAX_AGE` before `now`, oldest first.
    pub(crate) fn trim(&mut self, now: DateTime<Local>) {
        let max_age = chrono::Duration::from_std(CORE_RING_MAX_AGE)
            .unwrap_or_else(|_| chrono::Duration::seconds(180));
        let oldest_kept = now - max_age;
        while self.lines.front().is_some_and(|(at, _)| *at < oldest_kept) {
            self.pop_oldest();
        }
    }

    fn pop_oldest(&mut self) {
        if let Some((_, line)) = self.lines.pop_front() {
            self.bytes -= line.len();
        }
    }

    /// Add one sanitised line. Old lines go first, then the oldest ones until the byte total fits;
    /// a single line larger than the whole cap is not kept.
    pub(crate) fn push(&mut self, at: DateTime<Local>, line: String, now: DateTime<Local>) {
        self.trim(now);
        if line.len() > CORE_RING_MAX_BYTES {
            return;
        }
        while self.bytes + line.len() > CORE_RING_MAX_BYTES {
            self.pop_oldest();
        }
        self.bytes += line.len();
        self.lines.push_back((at, line));
    }

    /// The lines stamped at or after `since`, in the order they were written.
    pub(crate) fn slice_since(&self, since: DateTime<Local>) -> Vec<(DateTime<Local>, &str)> {
        self.lines
            .iter()
            .filter(|(at, _)| *at >= since)
            .map(|(at, line)| (*at, line.as_str()))
            .collect()
    }
}

/// The file name of an excerpt: the time it was taken (to the millisecond, so two excerpts of one
/// kind in one second do not share a name, IN-04) and its kind.
pub(crate) fn excerpt_file_name(at: DateTime<Local>, kind: ExcerptKind) -> String {
    format!("{}-{}.log", at.format("%Y%m%d-%H%M%S-%3f"), kind.suffix())
}

/// The path for an excerpt taken at `now`. A name that is already taken moves on by one
/// millisecond, so a second excerpt of the same kind in the same millisecond never overwrites the
/// first (IN-04). The bound only stops a pathological loop; past it the last name is reused.
fn free_excerpt_path(kept_dir: &Path, now: DateTime<Local>, kind: ExcerptKind) -> PathBuf {
    let mut at = now;
    let mut path = kept_dir.join(excerpt_file_name(at, kind));
    for _ in 0..1000 {
        if !path.exists() {
            break;
        }
        at += chrono::Duration::milliseconds(1);
        path = kept_dir.join(excerpt_file_name(at, kind));
    }
    path
}

/// Queue a snapshot request. The number of core lines waiting right now travels with it, so the
/// writer writes exactly those first and the excerpt holds the lines that came before the request.
/// Never blocks: a full or closed control lane refuses it and the refusal is counted like a lost
/// core line.
fn queue_snapshot_request(
    core_tx: &mpsc::Sender<LogEntry>,
    control_tx: &mpsc::Sender<LogControl>,
    kind: ExcerptKind,
    since: DateTime<Local>,
) -> bool {
    let core_ahead = core_tx.max_capacity().saturating_sub(core_tx.capacity());
    let sent = control_tx.try_send(LogControl::Snapshot {
        kind,
        since,
        core_ahead,
    });
    if sent.is_err() {
        LOST_CORE_LINES.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    true
}

/// DIAG-01: ask the writer to keep the core lines from `since` on in `logs/core-kept`. The caller
/// asks before the core gets Ctrl+C, so the teardown cannot rotate the lines away. Returns false
/// when nothing was queued.
///
/// D-24: with full logs off there is no writer, no ring and no lane, so this returns false at once
/// and writes nothing. L-12: the excerpt is cut from text that already passed `sanitize`.
// Called by the drop path (connectivity, 37.2-14) and the near-drop writer (37.2-18).
pub(crate) fn request_core_snapshot(kind: ExcerptKind, since: DateTime<Local>) -> bool {
    let core = CORE_TX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .cloned();
    let control = CONTROL_TX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .cloned();
    match (core, control) {
        (Some(core), Some(control)) => queue_snapshot_request(&core, &control, kind, since),
        _ => false,
    }
}

/// L-11: the largest excerpt file for a log size choice: two mebibytes, or half the chosen log
/// size when that is smaller. The settings promise a size per file and an age; excerpts obey both.
pub(crate) fn excerpt_cap_bytes(max_mb: u32) -> usize {
    const MIB: usize = 1024 * 1024;
    (2 * MIB).min(max_mb as usize * MIB / 2)
}

/// The time and kind an excerpt file name carries, `None` for any other name. Both forms parse:
/// `YYYYMMDD-HHMMSS-<kind>` (written before IN-04) and `YYYYMMDD-HHMMSS-mmm-<kind>`.
pub(crate) fn parse_excerpt_name(name: &str) -> Option<(NaiveDateTime, ExcerptKind)> {
    let stem = name.strip_suffix(".log")?;
    let stamp = stem.get(..15)?;
    let mut rest = stem.get(15..)?;
    let mut millis = 0i64;
    if let Some(after) = rest.strip_prefix('-') {
        if let Some((digits, tail)) = after.split_at_checked(3) {
            if digits.bytes().all(|b| b.is_ascii_digit()) && tail.starts_with('-') {
                millis = digits.parse().ok()?;
                rest = tail;
            }
        }
    }
    let kind = match rest {
        "-drop" => ExcerptKind::Drop,
        "-near-drop" => ExcerptKind::NearDrop,
        _ => return None,
    };
    let at = NaiveDateTime::parse_from_str(stamp, "%Y%m%d-%H%M%S").ok()?
        + chrono::Duration::milliseconds(millis);
    Some((at, kind))
}

/// L-11 / LOG-09: the names of the excerpts to delete. First every excerpt whose file-name stamp is
/// older than `keep_days`; then, while the rest is larger than `max_mb` in total, the oldest
/// near-drop excerpts, and after them the oldest drop excerpts. A name that is not an excerpt name
/// is neither counted nor deleted.
pub(crate) fn core_kept_deletions(
    files: &[(String, u64)],
    keep_days: u32,
    max_mb: u32,
    now: NaiveDateTime,
) -> Vec<String> {
    let max_age = chrono::Duration::days(i64::from(keep_days));
    let mut gone = Vec::new();
    // (time, size, name) of the excerpts that stay after the age pass.
    let mut near: Vec<(NaiveDateTime, u64, &str)> = Vec::new();
    let mut drops: Vec<(NaiveDateTime, u64, &str)> = Vec::new();
    for (name, size) in files {
        let Some((at, kind)) = parse_excerpt_name(name) else {
            continue;
        };
        if now - at > max_age {
            gone.push(name.clone());
            continue;
        }
        match kind {
            ExcerptKind::NearDrop => near.push((at, *size, name)),
            ExcerptKind::Drop => drops.push((at, *size, name)),
        }
    }
    near.sort();
    drops.sort();
    let budget = u64::from(max_mb) * 1024 * 1024;
    let mut total: u64 = near
        .iter()
        .chain(drops.iter())
        .map(|(_, size, _)| size)
        .sum();
    for (_, size, name) in near.iter().chain(drops.iter()) {
        if total <= budget {
            break;
        }
        total -= size;
        gone.push((*name).to_string());
    }
    gone
}

/// L-11: apply `core_kept_deletions` to the files in `dir`. A missing folder or a file that cannot
/// be removed is skipped; the next pass tries again.
fn apply_core_kept_retention(
    dir: &Path,
    retention: crate::app_settings::LogRetention,
    now: NaiveDateTime,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let files: Vec<(String, u64)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            meta.is_file()
                .then(|| (entry.file_name().to_string_lossy().to_string(), meta.len()))
        })
        .collect();
    for name in core_kept_deletions(&files, retention.keep_days, retention.max_mb, now) {
        let _ = fs::remove_file(dir.join(name));
    }
}

/// Room kept for the header line inside an excerpt's size cap.
pub(crate) const EXCERPT_HEADER_RESERVE: usize = 128;

/// The text of one excerpt file: a header with the time range the file really holds (the first
/// and last stamp of the lines written, which shows when the ring did not reach back to `since`),
/// then the lines in the sidecar.log layout. The oldest lines are left out first when the text
/// would pass `cap_bytes`.
pub(crate) fn excerpt_text(
    lines: &[(DateTime<Local>, &str)],
    kind: ExcerptKind,
    cap_bytes: usize,
) -> String {
    let budget = cap_bytes.saturating_sub(EXCERPT_HEADER_RESERVE);
    let mut used = 0usize;
    let mut first_kept = lines.len();
    for (index, (at, line)) in lines.iter().enumerate().rev() {
        used += format_stamp(at).len() + line.len() + 4;
        if used > budget {
            break;
        }
        first_kept = index;
    }
    let kept = &lines[first_kept..];
    let (Some(first), Some(last)) = (kept.first(), kept.last()) else {
        return format!(
            "[core-kept] no core lines in the last {} s, kind {}\n",
            CORE_RING_MAX_AGE.as_secs(),
            kind.suffix()
        );
    };
    let mut text = format!(
        "[core-kept] {} .. {}, kind {}\n",
        format_stamp(&first.0),
        format_stamp(&last.0),
        kind.suffix()
    );
    for (at, line) in kept {
        text.push_str(&format!("[{}] {}\n", format_stamp(at), line));
    }
    text
}

/// Write the excerpt for one snapshot request into `kept_dir`. A write error is ignored with one
/// fixed phrase (it must not stop the writer, and a path or an error text must not reach stderr).
fn write_core_excerpt(
    kept_dir: &Path,
    ring: &mut CoreRing,
    kind: ExcerptKind,
    since: DateTime<Local>,
    now: DateTime<Local>,
    cap_bytes: usize,
) {
    ring.trim(now);
    let text = excerpt_text(&ring.slice_since(since), kind, cap_bytes);
    let written = fs::create_dir_all(kept_dir)
        .and_then(|()| fs::write(free_excerpt_path(kept_dir, now, kind), text));
    if written.is_err() {
        eprintln!("[logging] a core excerpt could not be written");
    }
}

/// Sensitive keys whose values must never appear in logs.
///
/// C-01 (Phase 18): `secret` and `trusttunnel` were added so the MTProto (telemt)
/// proxy secret line — `trusttunnel = "<32-hex>"` under `[access.users]`, or a bare
/// `secret = "…"` — is redacted as belt-and-suspenders even if a telemt.toml body
/// ever reaches the log echo channel (exec_command → emit_log → sanitize). The
/// primary defence is that the uninstall paths now read ONLY the port (grep), never
/// the whole file; this redactor is the second line.
const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "certificate",
    "username",
    "client_random",
    // TrustTunnel 1.3: the per-client authentication key that replaces a bare prefix.
    "client_random_auth_key",
    "host",
    "secret",
    "trusttunnel",
];

/// Replace values of sensitive keys with `***`.
///
/// FIX-OO-5: earlier revision scanned for `{key}: ` ANYWHERE in the text and
/// replaced the "value" with `***`. That caught prose like
/// `Failed to verify certificate: <wincrypt error>` — redacting the real
/// diagnostic and making cert-verify failures undebuggable. Now we only
/// redact when the key appears as a real assignment at the start of a line
/// (optionally indented): `  certificate = "<PEM>"` or
/// `password: hunter2`. Free-form prose containing the key word is left
/// alone. IPv4 masking and quoted-value handling unchanged.
pub fn sanitize(text: &str) -> String {
    // D-10: pasted SSH key data must never reach any log channel. A pasted private
    // key (`-----BEGIN OPENSSH PRIVATE KEY-----` / `-----BEGIN RSA PRIVATE KEY-----`
    // …) is a MULTI-LINE block whose base64 body lines are NOT `key = value`
    // assignments, so the assignment redactor below would let them through. We run a
    // stateful key-block pass FIRST that replaces every line inside a PEM/OpenSSH
    // key block with `***`, keeping the BEGIN/END marker lines (non-secret) so the
    // log still records that a key was present. This EXTENDS the existing D-29
    // password redaction; the assignment + IPv4 passes still run afterwards.
    let mut in_key_block = false;
    let mut redacted = text
        .lines()
        .map(|line| {
            let trimmed = line.trim();
            let is_begin = trimmed.starts_with("-----BEGIN ") && trimmed.contains("KEY-----");
            let is_end = trimmed.starts_with("-----END ") && trimmed.contains("KEY-----");
            if is_begin {
                in_key_block = true;
                return line.to_string(); // keep the non-secret marker line
            }
            if is_end {
                in_key_block = false;
                return line.to_string();
            }
            if in_key_block {
                // A body line of the key block — redact the secret material entirely.
                return "***".to_string();
            }
            // Outside any key block: the existing assignment redaction (D-29).
            redact_assignment_line(line)
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.ends_with('\n') {
        redacted.push('\n');
    }
    // Mask bare IPv4 addresses in freetext (e.g. "Connected to 203.0.113.4:443").
    let links_redacted = redact_connection_links(&redacted);
    mask_ipv4_addresses(&redact_inline_secrets(&redact_auth_credentials(
        &links_redacted,
    )))
}

/// Redact HTTP credentials anywhere in a line, whatever their length.
///
/// `redact_assignment_line` only sees a sensitive key at the START of a line. The core copies
/// request headers into its debug dump (core/src/utils.cpp:197, http3_upstream.cpp:1005), so with
/// the client verbose mode on a line such as `... Proxy-Authorization: Basic <base64>` would put
/// the VPN password (base64 of `user:pass`) into sidecar.log. This is the E-05 precondition of
/// that mode.
///
/// Two passes:
/// 1. `authorization` / `proxy-authorization` followed by `:` or `=` (a quoted name is fine): the
///    whole value, up to the end of the line or the closing quote, becomes `***`.
/// 2. The words `Basic` and `Bearer` followed by spaces or tabs and a token: the token becomes `***`
///    even when it is a single character. There is deliberately no length threshold: an earlier
///    8-character minimum let a short base64 token after `Basic` survive mid-line. The accepted
///    cost is that prose such as "Basic auth failed" loses its next word.
fn redact_auth_credentials(text: &str) -> String {
    redact_scheme_tokens(&redact_named_values(text, "authorization", true, false))
}

/// Credential names redacted anywhere in a line with either separator (LS-06).
const INLINE_SECRET_NAMES: &[&str] = &[
    "username",
    "secret",
    "client_random",
    "client_random_auth_key",
];

/// Credential names that are also prose words in diagnostics (`Failed to verify certificate:
/// <error>`, the unit name `trusttunnel: ...`): mid-line they are redacted after `=`, or after `:`
/// only in a quoted (JSON) shape, so a diagnostic stays readable (FIX-OO-5).
const INLINE_ASSIGNMENT_NAMES: &[&str] = &["certificate", "trusttunnel"];

/// Redact the value of `password` wherever it appears in a line, as a bare `password=x`, a JSON
/// fragment `"password":"x"` (escaped `\"password\":\"x\"` too) or the userinfo of a URL
/// (`scheme://user:pass@host`). LS-06: the other `SENSITIVE_KEYS` except `host` get the same
/// mid-line pass; `host` stays line-start only, because a host name is no credential and a
/// mid-line rule would eat every `host=` diagnostic.
///
/// The line-start rule of `redact_assignment_line` is not enough for core text: a debug dump puts
/// configuration fragments in the middle of a line. An unquoted value takes the rest of the line,
/// like the line-start rule, because a VPN password may contain `;`, `,` and `&`.
fn redact_inline_secrets(text: &str) -> String {
    let mut out = redact_named_values(text, "password", false, false);
    for name in INLINE_SECRET_NAMES {
        out = redact_named_values(&out, name, true, false);
    }
    for name in INLINE_ASSIGNMENT_NAMES {
        out = redact_named_values(&out, name, true, true);
    }
    redact_url_userinfo(&out)
}

/// Replace the value after `<name>` + (`:` | `=`) with `***`.
///
/// The name is matched case-insensitively. With `word_start` it must not follow an ASCII letter,
/// so `proxy-authorization` matches (the `-` is not a letter) while `preauthorization` does not.
/// A name may be followed by a closing quote (JSON), also an escaped one (`\"`, JSON that was
/// formatted into a string again). With `assignment_only` a `:` counts only when the name or the
/// value is quoted. An empty value is left alone.
fn redact_named_values(text: &str, name: &str, word_start: bool, assignment_only: bool) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let is_quote = |b: Option<&u8>| matches!(b, Some(b'"' | b'\''));
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut search_from = 0;
    while let Some(pos) = lower[search_from..].find(name).map(|p| search_from + p) {
        let name_end = pos + name.len();
        search_from = name_end;
        if word_start && pos > 0 && bytes[pos - 1].is_ascii_alphabetic() {
            continue;
        }
        let mut i = name_end;
        let mut quoted = false;
        if bytes.get(i) == Some(&b'\\') && is_quote(bytes.get(i + 1)) {
            i += 2;
            quoted = true;
        } else if is_quote(bytes.get(i)) {
            i += 1;
            quoted = true;
        }
        while matches!(bytes.get(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        let sep = bytes.get(i).copied();
        if !matches!(sep, Some(b':' | b'=')) {
            continue;
        }
        i += 1;
        while matches!(bytes.get(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        let value_quoted =
            is_quote(bytes.get(i)) || (bytes.get(i) == Some(&b'\\') && is_quote(bytes.get(i + 1)));
        if assignment_only && sep == Some(b':') && !quoted && !value_quoted {
            continue;
        }
        let (value_start, value_end) = match bytes.get(i) {
            // `\"x\"`: the value ends at the next escaped quote of the same kind.
            Some(b'\\') if is_quote(bytes.get(i + 1)) => {
                let quote = bytes[i + 1];
                let start = i + 2;
                let closing = [b'\\', quote];
                let end = bytes[start..]
                    .windows(2)
                    .position(|pair| pair == closing)
                    .map(|p| start + p)
                    .unwrap_or_else(|| {
                        text[start..]
                            .find(['\r', '\n'])
                            .map_or(text.len(), |p| start + p)
                    });
                (start, end)
            }
            Some(&quote @ (b'"' | b'\'')) => {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && bytes[end] != quote && bytes[end] != b'\n' {
                    // A backslash escapes the next byte, so `\"` does not close the value.
                    end += if bytes[end] == b'\\' { 2 } else { 1 };
                }
                (start, end.min(bytes.len()))
            }
            _ => {
                let end = text[i..]
                    .find(['\r', '\n'])
                    .map(|p| i + p)
                    .unwrap_or(text.len());
                (i, end)
            }
        };
        if value_end <= value_start || value_start < cursor {
            continue;
        }
        out.push_str(&text[cursor..value_start]);
        out.push_str("***");
        cursor = value_end;
        search_from = value_end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Token characters of a Basic credential (base64 and its URL-safe form) and of a Bearer token
/// (JWT dots, opaque tokens).
fn is_credential_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'.' | b'~' | b'-')
}

/// Replace the token after the words `Basic` / `Bearer` (any run of spaces and tabs between) with `***`.
fn redact_scheme_tokens(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut search_from = 0;
    while search_from < text.len() {
        let next = ["basic", "bearer"]
            .iter()
            .filter_map(|word| {
                lower[search_from..]
                    .find(word)
                    .map(|p| (search_from + p, word.len()))
            })
            .min_by_key(|(p, _)| *p);
        let Some((pos, word_len)) = next else { break };
        let word_end = pos + word_len;
        search_from = word_end;
        if pos > 0 && (bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_') {
            continue;
        }
        // LS-06: any run of spaces and tabs separates the scheme from its token.
        let gap = bytes[word_end..]
            .iter()
            .take_while(|b| matches!(b, b' ' | b'\t'))
            .count();
        if gap == 0 {
            continue;
        }
        let token_start = word_end + gap;
        let token_len = bytes[token_start..]
            .iter()
            .take_while(|b| is_credential_token_byte(**b))
            .count();
        if token_len == 0 {
            continue;
        }
        out.push_str(&text[cursor..token_start]);
        out.push_str("***");
        cursor = token_start + token_len;
        search_from = cursor;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Replace the userinfo of `scheme://user:pass@host` with `***`, keeping `@host`.
///
/// The authority ends at whitespace, `/`, `?`, `#` or a quote, so an `@` later in a path or query
/// (`https://example.org/a@b`) is not mistaken for userinfo.
///
/// LS-06: a VPN password may itself hold `/`, `?` or `#` (`socks5://user:p/ss@host:1080`), which
/// ends that authority before its `@`. So when the authority has a `:` but no `@`, the userinfo is
/// taken up to the last `@` before the next whitespace or quote. Privacy first: a URL with a port
/// and an `@` in its path (`https://h:8443/a@b`) loses its host and path to the mask too.
fn redact_url_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(p) = text[cursor..].find("://") {
        let start = cursor + p + 3;
        let authority_len = text[start..]
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | '<' | '>')
            })
            .unwrap_or(text.len() - start);
        let mut authority = &text[start..start + authority_len];
        if !authority.contains('@') && authority.contains(':') {
            let span_len = text[start..]
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
                .unwrap_or(text.len() - start);
            authority = &text[start..start + span_len];
        }
        match authority.rfind('@') {
            Some(at) if at > 0 => {
                out.push_str(&text[cursor..start]);
                out.push_str("***");
                cursor = start + at;
            }
            _ => {
                out.push_str(&text[cursor..start]);
                cursor = start;
            }
        }
    }
    out.push_str(&text[cursor..]);
    out
}

/// Connection URLs encode credentials rather than spelling out `password =`.
/// Redact their whole payload even when embedded in prose or an error snippet.
fn redact_connection_links(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let next = ["tt://", "trusttunnel://"]
            .iter()
            .filter_map(|scheme| {
                lower[cursor..]
                    .find(scheme)
                    .map(|pos| (cursor + pos, scheme.len()))
            })
            .min_by_key(|(pos, _)| *pos);
        let Some((start, scheme_len)) = next else {
            out.push_str(&text[cursor..]);
            break;
        };
        out.push_str(&text[cursor..start + scheme_len]);
        out.push_str("***");
        let payload_start = start + scheme_len;
        cursor = text[payload_start..]
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace() || matches!(ch, '\'' | '"' | '<' | '>'))
            .map(|(offset, _)| payload_start + offset)
            .unwrap_or(text.len());
    }
    out
}

/// Redact a single line if it looks like `<indent><sensitive_key><sep><value>`.
fn redact_assignment_line(line: &str) -> String {
    let indent_len = line.len() - line.trim_start().len();
    let (indent, trimmed) = line.split_at(indent_len);
    let lower = trimmed.to_lowercase();
    for key in SENSITIVE_KEYS {
        if !lower.starts_with(&key.to_lowercase()) {
            continue;
        }
        let after_key = &trimmed[key.len()..];
        let after_ws = after_key.trim_start();
        let sep = after_ws.chars().next().unwrap_or(' ');
        if sep != '=' && sep != ':' {
            continue;
        }
        // Looks like a real assignment — redact whatever follows.
        return format!("{indent}{key} {sep} ***");
    }
    line.to_string()
}

/// Replace all bare IPv4 addresses (e.g. `203.0.113.4`) with `***`.
/// A "bare" address is one not immediately preceded or followed by a digit or dot,
/// so CIDR suffixes and decimal-heavy version strings are left untouched only when
/// they don't form a valid quad. Each octet must be 1–3 decimal digits.
///
/// The scan is byte-wise (an address is pure ASCII), but everything between matches is
/// copied as a whole `&str` slice: a match starts and ends on an ASCII digit, so the slice
/// bounds are always UTF-8 boundaries and Cyrillic or emoji text stays byte-identical.
fn mask_ipv4_addresses(text: &str) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut copied_from = 0usize;

    while i < len {
        // A potential IP can only start with a digit that is NOT preceded by a digit, nor by a
        // dot that follows a digit (the inside of a version string `203.0.113.4.5`). A dot after
        // something else (`...203.0.113.5`, an ellipsis) does not hide the address (SR-05).
        let starts_here = i == 0
            || (!bytes[i - 1].is_ascii_digit()
                && !(bytes[i - 1] == b'.' && i >= 2 && bytes[i - 2].is_ascii_digit()));
        if bytes[i].is_ascii_digit() && starts_here {
            if let Some((ip_len, true)) = try_parse_ipv4(bytes, i) {
                out.push_str(&text[copied_from..i]);
                out.push_str("***");
                i += ip_len;
                copied_from = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[copied_from..]);

    out
}

/// Replace IPv6 addresses (and MAC-like colon groups) with `***`.
///
/// A candidate is a maximal run of hex digits and colons, optionally followed by a dotted IPv4
/// tail (`::ffff:203.0.113.4`) and a `%zone` id. It must not touch an ASCII letter, digit or
/// underscore on either side, which keeps Rust paths (`crate::tray`) and identifiers whole.
/// It is masked when it has at least three colons (full and partial forms, MAC addresses), or
/// has `::` together with a decimal digit (`::1`, `fe80::1`). Two-colon text such as the time
/// `10:00:00` is never masked, and `a::b` has no digit, so it stays. pii-gate-allow: not an address, text the masker must leave alone.
///
/// The scan is byte-wise; every match starts and ends on an ASCII byte, so the text between
/// matches is copied as whole `&str` slices and Cyrillic or emoji text stays byte-identical.
fn mask_ipv6_addresses(text: &str) -> String {
    fn is_run_byte(b: u8) -> bool {
        b.is_ascii_hexdigit() || b == b':'
    }
    fn is_word_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut copied_from = 0usize;

    while i < len {
        if !is_run_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        let mut run_end = start;
        while run_end < len && is_run_byte(bytes[run_end]) {
            run_end += 1;
        }
        // Whatever the verdict, the whole run is consumed so a rejected run is never re-entered
        // at a later byte (which would see a hex digit as its "preceding" byte).
        i = run_end;
        let mut start = start;
        if start > 0 && is_word_byte(bytes[start - 1]) {
            // LS-05: `addr:2001:db8::1`, `from:fe80::1` — the colon of a `word:` prefix starts
            // the run, and the address begins right after it. A `word::` run (a Rust path) and a
            // run glued to a word without a colon stay rejected.
            if bytes[start] == b':' && start + 1 < run_end && bytes[start + 1] != b':' {
                start += 1;
            } else {
                continue;
            }
        }

        let mut end = run_end;
        let mut groups_end = run_end;
        let mut dotted_tail = false;
        if bytes.get(end) == Some(&b'.') {
            // Dotted IPv4 tail: the last group of the run is its first octet.
            if let Some(last_colon) = text[start..run_end].rfind(':').map(|p| start + p) {
                if let Some((ip_len, true)) = try_parse_ipv4(bytes, last_colon + 1) {
                    groups_end = last_colon;
                    end = last_colon + 1 + ip_len;
                    dotted_tail = true;
                }
            }
        }
        if !dotted_tail && end - start > 1 && bytes[end - 1] == b':' && bytes[end - 2] != b':' {
            // A colon that ends the sentence ("from 2001:db8::1: refused") is not part of it.
            end -= 1;
            groups_end = end;
        }
        let candidate = &text[start..groups_end];
        // The colon in front of a dotted tail belongs to the address but not to `candidate`.
        let colons = candidate.matches(':').count() + usize::from(dotted_tail);
        let has_double = candidate.contains("::");
        let has_digit = candidate.bytes().any(|b| b.is_ascii_digit());
        let accepted = colons >= 3 || (has_double && has_digit);
        if !accepted || candidate.split(':').any(|group| group.len() > 4) {
            continue;
        }
        if bytes.get(end) == Some(&b'%') {
            let zone = bytes[end + 1..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric())
                .count();
            if zone > 0 {
                end += 1 + zone;
            }
        }
        if end < len && is_word_byte(bytes[end]) {
            continue;
        }

        out.push_str(&text[copied_from..start]);
        out.push_str("***");
        copied_from = end;
        i = end;
    }
    out.push_str(&text[copied_from..]);
    out
}

/// Replace IPv4 and IPv6 addresses (and MAC-like colon groups) with `***`.
///
/// For the incident report and the server journal only (E-08: client addresses in text that
/// leaves the machine are masked). `sanitize`, and so app.log, deliberately keeps its current
/// IPv4-only output so existing log readers see no change.
///
/// IPv6 runs first so a mapped address (`::ffff:203.0.113.4`) is masked as one piece instead of
/// leaving its `::ffff:` prefix behind.
// Production callers: `incident_report::mask_rest` (the report), `drop_journal` (the drop journal
// lines) and `ssh::server::server_journal` (the server journal text).
pub fn mask_ip_addresses_for_report(text: &str) -> String {
    mask_ipv4_addresses(&mask_ipv6_addresses(&mask_mac_addresses(text)))
}

/// Replace MAC addresses in dash form (`00-15-5D-01-02-03`, the Windows spelling) and in dotted
/// form (`0015.5d01.0203`) with `***` (LS-05). The colon form is masked by the IPv6 pass.
///
/// A match must not touch a letter, digit or underscore on either side, nor continue with another
/// `-`/`.` group, so a UUID, a date or a longer hex chain stays whole.
fn mask_mac_addresses(text: &str) -> String {
    fn is_word_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }
    /// Length of a MAC starting at `pos`: six hex pairs joined by `-`, or three hex quads joined
    /// by `.`; `None` when neither shape is there.
    fn mac_len(bytes: &[u8], pos: usize) -> Option<usize> {
        let shaped = |groups: usize, width: usize, sep: u8| -> Option<usize> {
            let len = groups * width + (groups - 1);
            let span = bytes.get(pos..pos + len)?;
            let ok = span.iter().enumerate().all(|(k, &b)| {
                if (k + 1) % (width + 1) == 0 {
                    b == sep
                } else {
                    b.is_ascii_hexdigit()
                }
            });
            if !ok {
                return None;
            }
            let after = bytes.get(pos + len).copied();
            let after_next = bytes.get(pos + len + 1).copied();
            let continues = match after {
                Some(b) if is_word_byte(b) => true,
                Some(b) if b == sep => after_next.is_some_and(is_word_byte),
                _ => false,
            };
            (!continues).then_some(len)
        };
        shaped(6, 2, b'-').or_else(|| shaped(3, 4, b'.'))
    }

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut copied_from = 0usize;
    while i < bytes.len() {
        let free_before = i == 0
            || !(is_word_byte(bytes[i - 1])
                || (matches!(bytes[i - 1], b'-' | b'.') && i >= 2 && is_word_byte(bytes[i - 2])));
        if bytes[i].is_ascii_hexdigit() && free_before {
            if let Some(len) = mac_len(bytes, i) {
                out.push_str(&text[copied_from..i]);
                out.push_str("***");
                i += len;
                copied_from = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[copied_from..]);
    out
}

/// Try to parse an IPv4 address starting at `pos` in `bytes`.
/// Returns `Some((length, true))` if a valid quad was found,
/// `Some((length, false))` if it looked like a quad but was invalid,
/// or `None` if it doesn't start with an octet pattern.
fn try_parse_ipv4(bytes: &[u8], pos: usize) -> Option<(usize, bool)> {
    let len = bytes.len();
    let mut i = pos;
    let mut octets: [u16; 4] = [0; 4];

    for (oct_idx, octet) in octets.iter_mut().enumerate() {
        // Read up to 3 digits
        let start = i;
        let mut val: u16 = 0;
        let mut digit_count = 0usize;
        while i < len && bytes[i].is_ascii_digit() && digit_count < 3 {
            val = val * 10 + (bytes[i] - b'0') as u16;
            i += 1;
            digit_count += 1;
        }
        if digit_count == 0 {
            return None; // no digits at all
        }
        *octet = val;

        if oct_idx < 3 {
            // Must be followed by a dot
            if i >= len || bytes[i] != b'.' {
                return None;
            }
            i += 1; // consume dot
        }
        let _ = start;
    }

    // The character after the 4th octet must NOT be a digit, nor a dot followed by a digit
    // (to avoid matching inside longer number sequences like version strings). A dot followed
    // by anything else ends a sentence (`Connected to 203.0.113.5.`): LS-05 / SR-05.
    if i < len
        && (bytes[i].is_ascii_digit()
            || (bytes[i] == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)))
    {
        return None;
    }

    let ip_len = i - pos;
    let valid = octets.iter().all(|&o| o <= 255);
    Some((ip_len, valid))
}

pub(crate) fn logs_dir() -> PathBuf {
    user_data_dir().join("logs")
}

/// Initialize logging if enabled (flag file exists).
pub fn init_logging() {
    if !is_logging_enabled() {
        return;
    }
    let dir = logs_dir();
    if fs::create_dir_all(&dir).is_err() {
        eprintln!(
            "[logging] Failed to create logs directory: {}",
            dir.display()
        );
        return;
    }
    let (app_tx, app_rx) = mpsc::channel::<LogEntry>(APP_LANE_CAPACITY);
    let (core_tx, core_rx) = mpsc::channel::<LogEntry>(CORE_LANE_CAPACITY);
    *APP_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(app_tx);
    let (control_tx, control_rx) = mpsc::channel::<LogControl>(CONTROL_LANE_CAPACITY);
    *CORE_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(core_tx);
    *CONTROL_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(control_tx);
    tauri::async_runtime::spawn(log_writer_task(app_rx, core_rx, control_rx));
    eprintln!("[logging] Async file logging initialized");
}

/// Shut down logging: drop both senders to close the lanes; the writer task drains what is left
/// and exits.
pub fn shutdown_logging() {
    drop(APP_TX.lock().unwrap_or_else(|e| e.into_inner()).take());
    drop(CORE_TX.lock().unwrap_or_else(|e| e.into_inner()).take());
    drop(CONTROL_TX.lock().unwrap_or_else(|e| e.into_inner()).take());
}

/// Re-initialize logging after enable/disable toggle.
pub fn reinit_logging() {
    shutdown_logging();
    init_logging();
}

/// Basename of the "file logging is on" flag file. Named once so the reader below and the
/// `set_logging_enabled` writer cannot resolve two different paths — which, since the reader
/// decides whether the writer's effect is ever observed, would present as "the toggle does
/// nothing" with no error anywhere.
const ENABLE_LOGS_MARKER: &str = ".enable_logs";

/// Path of the file-logging flag file, in the app's data root.
///
/// Resolved through the shared helper rather than re-derived here. The flag is written by one
/// site and read by another, and the reader decides whether the writer's effect is ever
/// observed — so two independent lookups present as "the toggle does nothing", reported through
/// the very log channel this flag controls.
fn enable_logs_marker_path() -> PathBuf {
    crate::ssh::user_data_dir().join(ENABLE_LOGS_MARKER)
}

/// Check if logging is enabled via flag file.
pub fn is_logging_enabled() -> bool {
    enable_logs_marker_path().exists()
}

/// Basename of the marker that records «the full-logs default was decided on this install».
pub(crate) const LOGS_DEFAULT_MARKER: &str = "logs_default_decided";

/// Entries of the data root that only an install which has been used leaves behind: the server
/// list, the settings file, the logs flag and folder, the one-time tray hint and the adoption
/// marker. The spellings match their owners (`commands/manifest.rs`, `app_settings.rs`,
/// `ENABLE_LOGS_MARKER`, `lib.rs` `tray_hint_marker`, `data_adoption.rs` `ADOPTION_MARKER`).
const EARLIER_USE_TRACES: [&str; 6] = [
    "configs.json",
    "app_settings.json",
    ENABLE_LOGS_MARKER,
    "logs",
    "tray_hint_shown",
    ".adopted-legacy-data",
];

/// What the first launch does about the full-logs default (D-24, E-11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogDefault {
    /// A new install: switch full logs on and record that the default was decided.
    EnableAndMark,
    /// An install that was used before: keep its logs choice, record the decision.
    MarkOnly,
    /// Nothing to do now (decided before, or the answer must wait).
    Skip,
}

/// Decides whether this launch switches full logs on by default.
///
/// Turned off and never turned on look the same on disk (no `.enable_logs`), so the only safe
/// meaning of «new» is a root with no trace of earlier use at all. A pending migration offer
/// (`adoption_withheld`) postpones the decision: the offer may bring over the user's own
/// `.enable_logs`, and deciding first would race it.
pub(crate) fn decide_log_default(root: &Path, adoption_withheld: bool) -> LogDefault {
    if adoption_withheld || root.join(LOGS_DEFAULT_MARKER).exists() {
        return LogDefault::Skip;
    }
    if EARLIER_USE_TRACES
        .iter()
        .any(|name| root.join(name).exists())
    {
        LogDefault::MarkOnly
    } else {
        LogDefault::EnableAndMark
    }
}

/// Carries out `decide_log_default`. A marker that cannot be written costs only a fixed phrase on
/// stderr: nothing here may stop the start, and the next launch simply decides again.
pub(crate) fn apply_log_default(root: &Path, adoption_withheld: bool) {
    let decision = decide_log_default(root, adoption_withheld);
    if decision == LogDefault::Skip {
        return;
    }
    if decision == LogDefault::EnableAndMark
        && fs::write(root.join(ENABLE_LOGS_MARKER), "1").is_err()
    {
        eprintln!("[logging] the default log setting could not be saved");
        return;
    }
    if fs::write(root.join(LOGS_DEFAULT_MARKER), "1").is_err() {
        eprintln!("[logging] the default log decision could not be saved");
    }
}

/// What the retention rule says about one log file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetentionAction {
    Keep,
    Rotate,
}

/// The retention rule for one log file (D-13): rotate when it is larger than the cap, or when its
/// first line is older than half the age limit (LS-08, see `half_of_days`). A first line without
/// a readable time never rotates by age, so a file that does not start with the writer's
/// timestamp is only ever cut by size.
pub(crate) fn retention_action(
    len: u64,
    first_line_time: Option<NaiveDateTime>,
    now: NaiveDateTime,
    cap_bytes: u64,
    keep_days: u32,
) -> RetentionAction {
    if len > cap_bytes {
        return RetentionAction::Rotate;
    }
    let too_old = first_line_time.is_some_and(|first| now - first > half_of_days(keep_days));
    if too_old {
        RetentionAction::Rotate
    } else {
        RetentionAction::Keep
    }
}

/// Half the chosen days: the live file rotates by age at this point and its backup is deleted
/// when its newest line passes it (LS-08). A backup then holds lines from at most half the days
/// before the rotation plus half the days after it, so no line on disk is older than the chosen
/// days; between rotations the two files hold at least half of them.
fn half_of_days(keep_days: u32) -> chrono::Duration {
    chrono::Duration::hours(i64::from(keep_days) * 12)
}

/// Is a `.log.1` backup without a readable time past half the age limit by its modified time? A
/// modification time in the future is not. A timed backup goes by its newest line instead.
pub(crate) fn backup_expired(mtime: SystemTime, now: SystemTime, keep_days: u32) -> bool {
    now.duration_since(mtime)
        .is_ok_and(|age| age > std::time::Duration::from_secs(u64::from(keep_days) * 43_200))
}

/// The time of the newest stamped line of a log file, read from its last 64 KiB only. `None` when
/// none of those lines starts with the writer's timestamp.
pub(crate) fn read_newest_line_time(path: &Path) -> Option<NaiveDateTime> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 64 * 1024;
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut tail = Vec::with_capacity(TAIL as usize);
    file.take(TAIL).read_to_end(&mut tail).ok()?;
    String::from_utf8_lossy(&tail)
        .lines()
        .rev()
        .find_map(parse_first_line_time)
}

/// The time at the start of a line the writer produced, in the PC's local time: app.log and
/// sidecar.log stamp `[2026-10-27 10:00:00] ...`, activity.log stamps
/// `[2026-10-27T10:00:00.000+0300] ...` (LS-P4), which is turned into local time here.
pub(crate) fn parse_first_line_time(line: &str) -> Option<NaiveDateTime> {
    let (stamp, _) = line.strip_prefix('[')?.split_once(']')?;
    NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d %H:%M:%S")
        .ok()
        .or_else(|| {
            chrono::DateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S%.3f%z")
                .ok()
                .map(|time| time.with_timezone(&Local).naive_local())
        })
}

/// The first line of a log file, read from its first 64 bytes only (a timestamp is 21).
fn read_first_line(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut head = Vec::with_capacity(64);
    File::open(path)
        .ok()?
        .take(64)
        .read_to_end(&mut head)
        .ok()?;
    let text = String::from_utf8_lossy(&head);
    Some(text.lines().next().unwrap_or("").to_string())
}

/// Applies the retention rule to one log file: deletes an expired `.log.1` backup, then rotates the
/// file itself (copy to the backup, truncate) when the rule says so. Returns true when it rotated,
/// so the caller opens the file again.
pub(crate) fn apply_retention_at(
    path: &Path,
    cap_bytes: u64,
    keep_days: u32,
    now: NaiveDateTime,
    now_sys: SystemTime,
) -> bool {
    let backup = path.with_extension("log.1");
    if let Ok(modified) = fs::metadata(&backup).and_then(|meta| meta.modified()) {
        // LS-08: the copy's modified time is the rotation time, not the age of its lines.
        let expired = match read_newest_line_time(&backup) {
            Some(newest) => now - newest > half_of_days(keep_days),
            None => backup_expired(modified, now_sys, keep_days),
        };
        if expired {
            let _ = fs::remove_file(&backup);
        }
    }
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let first_line_time = read_first_line(path).and_then(|line| parse_first_line_time(&line));
    if retention_action(meta.len(), first_line_time, now, cap_bytes, keep_days)
        == RetentionAction::Rotate
    {
        return rotate_into_backup(path, &backup);
    }
    false
}

/// Copy `path` over `backup`, then empty `path`. LS-07: the log is emptied only after the copy
/// succeeded; a backup that cannot be written (a locked `.1`, a full disk, no access) leaves the
/// log as it is and returns false, so the lines the report needs are never lost to a rotation.
/// True only when both steps succeeded, so the caller opens the file again.
pub(crate) fn rotate_into_backup(path: &Path, backup: &Path) -> bool {
    if fs::copy(path, backup).is_err() {
        return false;
    }
    fs::write(path, "").is_ok()
}

/// Rotates `path` by the user's size and age choice. Returns true if rotation happened.
fn rotate_if_needed(path: &Path, retention: crate::app_settings::LogRetention) -> bool {
    apply_retention_at(
        path,
        u64::from(retention.max_mb) * 1024 * 1024,
        retention.keep_days,
        Local::now().naive_local(),
        SystemTime::now(),
    )
}

/// The text of a line's time. The format is what `incident_report` and the retention check parse.
fn format_stamp(at: &DateTime<Local>) -> String {
    at.format("%Y-%m-%d %H:%M:%S").to_string()
}

fn open_log_file(path: &Path) -> Option<File> {
    OpenOptions::new().create(true).append(true).open(path).ok()
}

/// Keep `slot` pointing at a live file at `path`: open it when the slot is empty, and open it
/// again when the file or its folder was deleted behind the held handle.
///
/// D-15: without this, writes after a manual delete went into the unlinked file until the next
/// restart and the user saw an empty or missing log. One `metadata` call per batch is cheap next
/// to the write and flush it guards. The old handle is dropped BEFORE the file is created again:
/// on Windows a file deleted while a handle is open can stay delete-pending under its name until
/// that handle closes, so creating first could fail or reattach to the doomed file. Any metadata
/// error counts as "gone" (a delete-pending file reports an access error, not NotFound), and a
/// failed reopen leaves the slot empty so the next call tries again.
///
/// Shared by app.log, sidecar.log, activity.log and the drop journal.
pub(crate) fn ensure_log_file_open(path: &Path, slot: &mut Option<File>) {
    if slot.is_some() && fs::metadata(path).is_ok() {
        return;
    }
    *slot = None;
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    *slot = open_log_file(path);
}

/// Writes one entry. The ring gets every core line as the sanitised text that goes to sidecar.log
/// (L-12), also while that file is closed.
fn process_entry_with_ring(
    entry: &LogEntry,
    app_file: &mut Option<File>,
    sidecar_file: &mut Option<File>,
    ring: &mut CoreRing,
) {
    match entry {
        LogEntry::App { at, level, message } => {
            if let Some(ref mut f) = app_file {
                let sanitized = sanitize(message);
                let line = format!(
                    "[{}] [{}] {}\n",
                    format_stamp(at),
                    level.to_uppercase(),
                    sanitized
                );
                let _ = f.write_all(line.as_bytes());
            }
        }
        LogEntry::Sidecar { at, line } => {
            let sanitized = sanitize(line);
            if let Some(ref mut f) = sidecar_file {
                let entry = format!("[{}] {}\n", format_stamp(at), sanitized);
                let _ = f.write_all(entry.as_bytes());
            }
            ring.push(*at, sanitized, Local::now());
        }
        LogEntry::Flush(ack) => {
            for file in [app_file, sidecar_file].into_iter().flatten() {
                let _ = file.flush();
            }
            let _ = ack.send(());
        }
        // Handled by the writer loop, which owns the ring and the folder.
        LogEntry::Control(_) => {}
    }
}

/// Writes one entry without a ring (the line-format tests do not need one).
#[cfg(test)]
fn process_entry(entry: &LogEntry, app_file: &mut Option<File>, sidecar_file: &mut Option<File>) {
    process_entry_with_ring(entry, app_file, sidecar_file, &mut CoreRing::new());
}

/// LC-05: wait, at most `limit`, until the writer has written and flushed every line sent before
/// this call. True when it answered or when file logging is off (nothing is pending). The exit
/// path calls it so the drop summary and the session-end line it just logged reach `app.log`
/// before the process ends; the bound keeps a stuck writer from delaying the exit.
pub fn flush_app_log(limit: std::time::Duration) -> bool {
    // The app lane, so the flush never waits behind core lines (L-13).
    let tx = APP_TX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .cloned();
    let Some(tx) = tx else {
        return true;
    };
    let (ack, answered) = std::sync::mpsc::channel();
    if tx.try_send(LogEntry::Flush(ack)).is_err() {
        return false;
    }
    answered.recv_timeout(limit).is_ok()
}

/// DIAG-01: write the counts of refused lines into the file each line belonged to, with a stamp of
/// its own, and reset the counters. It writes through the open file, never through a lane, so the
/// note cannot be refused. A count stays in its counter while its file is not open, so it is
/// written once the file comes back.
fn write_lost_line_counts(app_file: &mut Option<File>, sidecar_file: &mut Option<File>) {
    if let Some(f) = app_file {
        let lost = LOST_APP_LINES.swap(0, Ordering::Relaxed);
        if lost > 0 {
            let message = sanitize(&format!(
                "[logging] {lost} app lines were lost (writer queue full)"
            ));
            let line = format!("[{}] [WARN] {message}\n", format_stamp(&Local::now()));
            let _ = f.write_all(line.as_bytes());
        }
    }
    if let Some(f) = sidecar_file {
        let lost = LOST_CORE_LINES.swap(0, Ordering::Relaxed);
        if lost > 0 {
            let message = sanitize(&format!(
                "[logging] {lost} core lines were lost (writer queue full)"
            ));
            let line = format!("[{}] {message}\n", format_stamp(&Local::now()));
            let _ = f.write_all(line.as_bytes());
        }
    }
}

/// Move the core lines that were queued before `request` into `batch`.
fn drain_core_ahead(
    core_rx: &mut mpsc::Receiver<LogEntry>,
    request: &LogControl,
    batch: &mut Vec<LogEntry>,
) {
    let LogControl::Snapshot { core_ahead, .. } = request;
    while batch.len() < *core_ahead {
        match core_rx.try_recv() {
            Ok(entry) => batch.push(entry),
            Err(_) => break,
        }
    }
}

/// DIAG-01: the control lane is looked at before both others. A snapshot request pulls the core
/// lines that were queued when it was made into its own batch, ahead of the request, so the writer
/// writes them (and rings them) before it cuts the excerpt.
///
/// L-13: take entries from both lanes, the app lane first, and hand them to `on_batch` in turns.
/// A turn is up to `APP_LINES_PER_TURN` app entries or up to `CORE_LINES_PER_TURN` core entries,
/// then the app lane is looked at again, so a core flood delays an app line by one core turn at
/// most. Returns when both lanes are closed and empty.
async fn pump_lanes<F: FnMut(Vec<LogEntry>)>(
    app_rx: &mut mpsc::Receiver<LogEntry>,
    core_rx: &mut mpsc::Receiver<LogEntry>,
    control_rx: &mut mpsc::Receiver<LogControl>,
    mut on_batch: F,
) {
    loop {
        let mut batch = Vec::new();
        tokio::select! {
            biased;
            Some(request) = control_rx.recv() => {
                drain_core_ahead(core_rx, &request, &mut batch);
                batch.push(LogEntry::Control(request));
            }
            Some(first) = app_rx.recv() => {
                batch.push(first);
                while batch.len() < APP_LINES_PER_TURN {
                    match app_rx.try_recv() {
                        Ok(entry) => batch.push(entry),
                        Err(_) => break,
                    }
                }
            }
            Some(first) = core_rx.recv() => {
                batch.push(first);
                while batch.len() < CORE_LINES_PER_TURN {
                    match core_rx.try_recv() {
                        Ok(entry) => batch.push(entry),
                        Err(_) => break,
                    }
                }
            }
            else => break,
        }
        on_batch(batch);
    }

    // Both lanes closed -- whatever is still queued goes out in one last batch.
    let mut rest = Vec::new();
    while let Ok(entry) = app_rx.try_recv() {
        rest.push(entry);
    }
    while let Ok(entry) = core_rx.try_recv() {
        rest.push(entry);
    }
    while let Ok(request) = control_rx.try_recv() {
        rest.push(LogEntry::Control(request));
    }
    if !rest.is_empty() {
        on_batch(rest);
    }
}

/// Background writer task: receives log entries from both lanes, batches writes, flushes per batch.
async fn log_writer_task(
    app_rx: mpsc::Receiver<LogEntry>,
    core_rx: mpsc::Receiver<LogEntry>,
    control_rx: mpsc::Receiver<LogControl>,
) {
    run_writer(logs_dir(), app_rx, core_rx, control_rx).await;
}

/// The writer loop over the log files in `dir` (a parameter so a test can use a temporary folder).
async fn run_writer(
    dir: PathBuf,
    mut app_rx: mpsc::Receiver<LogEntry>,
    mut core_rx: mpsc::Receiver<LogEntry>,
    mut control_rx: mpsc::Receiver<LogControl>,
) {
    let app_path = dir.join("app.log");
    let sidecar_path = dir.join("sidecar.log");

    // D-13: size and age come from the settings file, read here and again at every check below.
    let retention = crate::app_settings::log_retention();
    let kept_dir = dir.join(CORE_KEPT_DIR);
    rotate_if_needed(&app_path, retention);
    rotate_if_needed(&sidecar_path, retention);
    apply_core_kept_retention(&kept_dir, retention, Local::now().naive_local());

    let mut app_file = open_log_file(&app_path);
    let mut sidecar_file = open_log_file(&sidecar_path);
    let mut write_count: usize = 0;
    let mut ring = CoreRing::new();

    pump_lanes(&mut app_rx, &mut core_rx, &mut control_rx, |batch| {
        // D-15: a log file the user deleted by hand comes back with the next line.
        ensure_log_file_open(&app_path, &mut app_file);
        ensure_log_file_open(&sidecar_path, &mut sidecar_file);

        for entry in &batch {
            match entry {
                LogEntry::Control(LogControl::Snapshot { kind, since, .. }) => {
                    write_core_excerpt(
                        &kept_dir,
                        &mut ring,
                        *kind,
                        *since,
                        Local::now(),
                        excerpt_cap_bytes(crate::app_settings::log_retention().max_mb),
                    );
                }
                _ => process_entry_with_ring(entry, &mut app_file, &mut sidecar_file, &mut ring),
            }
        }
        write_lost_line_counts(&mut app_file, &mut sidecar_file);

        // Flush after batch (ONE flush, not per-line)
        if let Some(ref mut f) = app_file {
            let _ = f.flush();
        }
        if let Some(ref mut f) = sidecar_file {
            let _ = f.flush();
        }

        write_count += batch.len();

        // Check rotation every ~1000 writes
        if write_count >= 1000 {
            let retention = crate::app_settings::log_retention();
            if rotate_if_needed(&app_path, retention) {
                app_file = open_log_file(&app_path);
            }
            if rotate_if_needed(&sidecar_path, retention) {
                sidecar_file = open_log_file(&sidecar_path);
            }
            apply_core_kept_retention(&kept_dir, retention, Local::now().naive_local());
            write_count = 0;
        }
    })
    .await;

    // Final flush
    if let Some(ref mut f) = app_file {
        let _ = f.flush();
    }
    if let Some(ref mut f) = sidecar_file {
        let _ = f.flush();
    }
}

/// Write an application event to app.log (non-blocking). A refused line is counted, not silent.
pub fn log_app(level: &str, message: &str) {
    send_on_lane(
        &APP_TX,
        &LOST_APP_LINES,
        LogEntry::App {
            at: Local::now(),
            level: level.to_string(),
            message: message.to_string(),
        },
    );
}

/// Test seam: routes `log_app` and `log_sidecar` into a channel the test can read, so a D-29 spy
/// can assert on what a code path actually logged. Dropping it switches logging off again. Other
/// tests running at the same time may add lines; a spy only asserts that its own secrets are
/// absent. Only one capture lives at a time (a second `install` waits for the first to drop), so
/// two tests can never take the senders from each other and lose the lines they assert on. A test
/// that runs the writer installs one too: the writer takes the counts of the lost lines.
///
/// `install` puts both lanes on one channel, so `lines()` keeps the arrival order. `install_lanes`
/// gives each lane its own small channel to test a full lane; its `lines()` reads the app lane
/// first, then the core lane.
#[cfg(test)]
pub(crate) struct AppLogCapture {
    app_rx: mpsc::Receiver<LogEntry>,
    core_rx: Option<mpsc::Receiver<LogEntry>>,
    _exclusive: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
static CAPTURE_EXCLUSIVE: Mutex<()> = Mutex::new(());

#[cfg(test)]
impl AppLogCapture {
    pub(crate) fn install() -> Self {
        let exclusive = CAPTURE_EXCLUSIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = mpsc::channel::<LogEntry>(APP_LANE_CAPACITY);
        *APP_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx.clone());
        *CORE_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        Self {
            app_rx: rx,
            core_rx: None,
            _exclusive: exclusive,
        }
    }

    pub(crate) fn install_lanes(app_capacity: usize, core_capacity: usize) -> Self {
        let exclusive = CAPTURE_EXCLUSIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (app_tx, app_rx) = mpsc::channel::<LogEntry>(app_capacity);
        let (core_tx, core_rx) = mpsc::channel::<LogEntry>(core_capacity);
        *APP_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(app_tx);
        *CORE_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(core_tx);
        Self {
            app_rx,
            core_rx: Some(core_rx),
            _exclusive: exclusive,
        }
    }

    /// Every message captured so far, application and sidecar lines alike.
    pub(crate) fn lines(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        let mut take = |entry: LogEntry| match entry {
            LogEntry::App { message, .. } => out.push(message),
            LogEntry::Sidecar { line, .. } => out.push(line),
            LogEntry::Flush(_) | LogEntry::Control(_) => {}
        };
        while let Ok(entry) = self.app_rx.try_recv() {
            take(entry);
        }
        if let Some(core_rx) = self.core_rx.as_mut() {
            while let Ok(entry) = core_rx.try_recv() {
                take(entry);
            }
        }
        out
    }
}

#[cfg(test)]
impl Drop for AppLogCapture {
    fn drop(&mut self) {
        *APP_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *CORE_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *CONTROL_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Write a sidecar output line to sidecar.log (non-blocking). A refused line is counted in
/// `LOST_CORE_LINES`, never dropped without a mark.
pub fn log_sidecar(line: &str) {
    send_on_lane(
        &CORE_TX,
        &LOST_CORE_LINES,
        LogEntry::Sidecar {
            at: Local::now(),
            line: line.to_string(),
        },
    );
}

/// Like `log_sidecar`, but the line is stamped with `at` instead of the time it is queued. A fold
/// writes a lone suppressed repeat up to 35 s after it was received; stamping it with its own
/// receipt time keeps it in order and inside a drop window (IN-05, L-14).
pub fn log_sidecar_at(line: &str, at: DateTime<Local>) {
    send_on_lane(
        &CORE_TX,
        &LOST_CORE_LINES,
        LogEntry::Sidecar {
            at,
            line: line.to_string(),
        },
    );
}

/// Install a global panic hook that routes Rust panics through `log_app`
/// (after `init_logging()`) and the default panic handler (always).
///
/// Audit M-627-01 (ln-627 observability) — without this hook, a Rust
/// panic on a Tauri command thread silently kills the worker, the
/// frontend sees a one-shot IPC error with no stderr trail, and there
/// is no on-disk record of where the panic originated.
///
/// Design notes:
/// - Install BEFORE `tauri::Builder::default()` so panics during early
///   init are also captured.
/// - Run the previous (default) hook first so stderr / Windows debugger
///   integration keep working — we only ADD a file log line.
/// - Sanitize the payload before persisting (same SENSITIVE_KEYS +
///   IPv4 mask used everywhere else) so a panic that includes
///   `password = "..."` in the message never lands in app.log.
/// - If `init_logging()` has not run yet (panic during very early
///   startup), `log_app` is a no-op — the default hook still prints
///   to stderr, and Windows event log keeps the trail.
/// - Hook must never panic. Use `unwrap_or_else(|e| e.into_inner())`
///   pattern that already protects every other lock in this module.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Format: "PANIC at {location} | thread={name}: {message}"
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let thread = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_string();
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(|s| s.as_str()))
            .unwrap_or("<non-string payload>");
        let line = format!("PANIC at {location} | thread={thread}: {message}");
        let sanitized = sanitize(&line);
        log_app("error", &sanitized);
        // Run the previous (default) hook so stderr + Windows debugger
        // integration stay intact.
        previous(info);
    }));
}

// ─── Tauri Commands ───

#[tauri::command]
pub fn set_logging_enabled(enabled: bool) -> Result<(), String> {
    let flag_path = enable_logs_marker_path();
    if enabled {
        fs::write(&flag_path, "1").map_err(|e| e.to_string())?;
    } else {
        let _ = fs::remove_file(&flag_path);
    }
    reinit_logging();
    Ok(())
}

#[tauri::command]
pub fn get_logging_enabled() -> bool {
    is_logging_enabled()
}

#[tauri::command]
pub fn open_logs_folder() -> Result<(), String> {
    let dir = logs_dir();
    if !dir.exists() {
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    {
        let canonical = fs::canonicalize(&dir).map_err(|e| e.to_string())?;
        std::process::Command::new("explorer")
            .arg(canonical.to_string_lossy().to_string())
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The logs the «Очистить логи» action empties. The drop journal (`drops.log`) is not one of
/// them: it is the drop history the app shows, not a diagnostic log. `session.marker` and
/// `system.txt` are state, not logs.
const CLEARABLE_LOGS: [&str; 3] = ["app.log", "sidecar.log", "activity.log"];

/// Empty the logs in `dir`, delete their one backup each and the kept core excerpts. Returns how
/// many files could not be cleared.
///
/// The live files are truncated in place, never deleted: the writers keep their handles open in
/// append mode, and an append handle writes at the current end of file, so the next line lands at
/// the start of the emptied file. A delete would leave the file delete-pending under its name
/// while those handles are open (see `ensure_log_file_open`).
pub(crate) fn clear_logs_in(dir: &Path) -> usize {
    // Deep review 2026-11-14: the elevated app must not follow a link a medium-integrity process
    // planted in its data folder (a junction on `core-kept` would turn «Очистить логи» into a
    // delete in a protected folder). A linked logs folder or excerpt folder is left alone.
    if is_link(dir) {
        return 1;
    }
    let mut failed = 0;
    for name in CLEARABLE_LOGS {
        let path = dir.join(name);
        if is_link(&path) {
            failed += 1;
            continue;
        }
        if path.exists()
            && open_no_follow(&path, OpenOptions::new().write(true))
                .and_then(|f| f.set_len(0))
                .is_err()
        {
            failed += 1;
        }
        let backup = dir.join(format!("{name}.1"));
        // A linked backup is left alone and counted as not cleared.
        if is_link(&backup) || (backup.exists() && fs::remove_file(&backup).is_err()) {
            failed += 1;
        }
    }
    for path in kept_excerpts(dir) {
        if fs::remove_file(&path).is_err() {
            failed += 1;
        }
    }
    failed
}

/// The kept core excerpts of the logs folder `dir`: regular files whose names the excerpt writer
/// makes (`parse_excerpt_name`), never a link, and nothing at all when `core-kept` itself is a
/// link. Shared by «Очистить логи» and the log archive.
pub(crate) fn kept_excerpts(dir: &Path) -> Vec<PathBuf> {
    let kept_dir = dir.join(CORE_KEPT_DIR);
    if is_link(dir) || is_link(&kept_dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&kept_dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        // `DirEntry::file_type` does not follow a link, so a link is never a file here.
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| parse_excerpt_name(name).is_some())
        })
        .map(|entry| entry.path())
        .collect();
    found.sort();
    found
}

/// True when `path` is a symbolic link, a junction or any other reparse point. A missing path is
/// not a link.
pub(crate) fn is_link(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// Phase 40 security audit: open `path` without following a link planted between an `is_link`
/// check and the open. On Windows the open itself takes the reparse point instead of its target
/// (`FILE_FLAG_OPEN_REPARSE_POINT`), and a handle that turns out to be a reparse point is refused,
/// so the elevated app never truncates or reads the file a link points to.
pub(crate) fn open_no_follow(path: &Path, options: &mut OpenOptions) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        let file = options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(std::io::Error::other("refused a link"));
        }
        Ok(file)
    }
    #[cfg(not(windows))]
    {
        if is_link(path) {
            return Err(std::io::Error::other("refused a link"));
        }
        options.open(path)
    }
}

/// `std::fs::read` through `open_no_follow`.
pub(crate) fn read_no_follow(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    open_no_follow(path, OpenOptions::new().read(true))?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// «Очистить логи» in «Настройки»: start a test from empty logs. App lines queued before the click
/// are written first (the app lane), so they are cleared with the rest; core lines still queued on
/// the core lane can land after the clear. The in-memory core ring (the last 180 s) is kept: a drop
/// excerpt cut right after a clear can still hold a few lines from before it.
#[tauri::command]
pub fn clear_log_files() -> Result<(), String> {
    let _ = flush_app_log(Duration::from_millis(500));
    let failed = clear_logs_in(&logs_dir());
    if failed > 0 {
        log_app(
            "WARN",
            &format!("Log files cleared, {failed} could not be cleared"),
        );
        return Err("LOGS_CLEAR_PARTIAL".to_string());
    }
    log_app("INFO", "Log files cleared");
    Ok(())
}

// ─── Tests ───

#[cfg(test)]
mod clear_logs_tests {
    use super::*;

    fn temp_logs() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tt-clear-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(dir.join(CORE_KEPT_DIR)).unwrap();
        dir
    }

    /// The logs and their backups go; the drop history and the app's state files stay.
    #[test]
    fn clears_the_logs_and_keeps_history_and_state() {
        let dir = temp_logs();
        for name in CLEARABLE_LOGS {
            fs::write(dir.join(name), "[2026-11-14 10:00:00] old line\n").unwrap();
            fs::write(dir.join(format!("{name}.1")), "older\n").unwrap();
        }
        fs::write(
            dir.join(CORE_KEPT_DIR).join("20261114-100000-000-drop.log"),
            "kept\n",
        )
        .unwrap();
        // Not a name the excerpt writer makes: someone else's file, left alone.
        fs::write(dir.join(CORE_KEPT_DIR).join("notes.txt"), "mine").unwrap();
        fs::write(dir.join("drops.log"), "{\"id\":\"a\"}\n").unwrap();
        fs::write(dir.join("session.marker"), "1").unwrap();
        fs::write(dir.join("system.txt"), "os").unwrap();

        assert_eq!(clear_logs_in(&dir), 0);

        for name in CLEARABLE_LOGS {
            assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), "", "{name}");
            assert!(!dir.join(format!("{name}.1")).exists(), "{name}.1");
        }
        let left: Vec<_> = fs::read_dir(dir.join(CORE_KEPT_DIR))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["notes.txt"]);
        assert_eq!(
            fs::read_to_string(dir.join("drops.log")).unwrap(),
            "{\"id\":\"a\"}\n"
        );
        assert_eq!(fs::read_to_string(dir.join("session.marker")).unwrap(), "1");
        assert_eq!(fs::read_to_string(dir.join("system.txt")).unwrap(), "os");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The writer's handle stays open across a clear; its next line starts the emptied file, with
    /// no gap of zero bytes where the old text was.
    #[test]
    fn an_open_writer_continues_at_the_start_of_the_emptied_file() {
        let dir = temp_logs();
        let path = dir.join("app.log");
        let mut writer = open_log_file(&path).unwrap();
        writer.write_all(b"before the clear\n").unwrap();
        writer.flush().unwrap();

        assert_eq!(clear_logs_in(&dir), 0);
        writer.write_all(b"after\n").unwrap();
        writer.flush().unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "after\n");
        drop(writer);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Deep review 2026-11-14: a junction planted on `core-kept` is never followed, so the
    /// elevated app cannot be made to delete or read files in the folder it points to.
    #[cfg(windows)]
    #[test]
    fn a_junction_on_core_kept_is_not_followed() {
        let dir = std::env::temp_dir().join(format!("tt-clear-{}", uuid::Uuid::new_v4().simple()));
        let victim =
            std::env::temp_dir().join(format!("tt-victim-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&victim).unwrap();
        let precious = victim.join("20261114-100000-000-drop.log");
        fs::write(&precious, "not yours").unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(dir.join(CORE_KEPT_DIR))
            .arg(&victim)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J failed");
        assert!(is_link(&dir.join(CORE_KEPT_DIR)));
        assert!(kept_excerpts(&dir).is_empty());
        clear_logs_in(&dir);
        assert_eq!(fs::read_to_string(&precious).unwrap(), "not yours");
        let _ = fs::remove_dir(dir.join(CORE_KEPT_DIR));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&victim);
    }

    /// Phase 40 security audit: the open itself refuses a link, so a link planted after the
    /// `is_link` check is neither truncated through nor read through; a plain file opens as usual.
    #[cfg(windows)]
    #[test]
    fn open_no_follow_refuses_links_and_opens_plain_files() {
        let dir =
            std::env::temp_dir().join(format!("tt-nofollow-{}", uuid::Uuid::new_v4().simple()));
        let victim =
            std::env::temp_dir().join(format!("tt-victim-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&victim).unwrap();
        let plain = dir.join("app.log");
        fs::write(&plain, "line").unwrap();
        assert_eq!(read_no_follow(&plain).unwrap(), b"line");
        assert!(open_no_follow(&plain, OpenOptions::new().write(true)).is_ok());

        let junction = dir.join("folder-link");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&victim)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J failed");
        assert!(read_no_follow(&junction).is_err());
        assert!(open_no_follow(&junction, OpenOptions::new().write(true)).is_err());

        // A file symlink needs the symlink privilege or developer mode; where it can be made, the
        // open refuses it and the target keeps its content.
        let precious = victim.join("precious.txt");
        fs::write(&precious, "not yours").unwrap();
        let file_link = dir.join("sidecar.log");
        let linked = std::process::Command::new("cmd")
            .args(["/C", "mklink"])
            .arg(&file_link)
            .arg(&precious)
            .output()
            .unwrap();
        if linked.status.success() {
            assert!(read_no_follow(&file_link).is_err());
            assert!(open_no_follow(&file_link, OpenOptions::new().write(true)).is_err());
            clear_logs_in(&dir);
            assert_eq!(fs::read_to_string(&precious).unwrap(), "not yours");
            let _ = fs::remove_file(&file_link);
        }
        let _ = fs::remove_dir(&junction);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&victim);
    }

    /// Nothing to clear is not a failure.
    #[test]
    fn an_empty_folder_clears_without_failures() {
        let dir = std::env::temp_dir().join(format!("tt-clear-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(clear_logs_in(&dir), 0);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod exit_flush_tests {
    use super::*;

    /// LC-05: a flush request is answered only after the lines sent before it are on disk.
    #[test]
    fn a_flush_writes_the_earlier_lines_and_answers() {
        let dir = std::env::temp_dir().join(format!("tt-flush-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let app_path = dir.join("app.log");
        let mut app_file = open_log_file(&app_path);
        let mut sidecar_file = None;
        process_entry(
            &LogEntry::App {
                at: Local::now(),
                level: "info".into(),
                message: "Server: «x», session ended by the user.".into(),
            },
            &mut app_file,
            &mut sidecar_file,
        );
        let (ack, answered) = std::sync::mpsc::channel();
        process_entry(&LogEntry::Flush(ack), &mut app_file, &mut sidecar_file);
        assert!(answered.try_recv().is_ok(), "the flush is answered");
        let text = fs::read_to_string(&app_path).unwrap();
        assert!(text.contains("session ended by the user"), "{text}");
        drop(app_file);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_writer_that_never_answers_delays_the_exit_by_the_bound_only() {
        let _capture = AppLogCapture::install();
        let started = std::time::Instant::now();
        assert!(!flush_app_log(std::time::Duration::from_millis(150)));
        assert!(started.elapsed() < std::time::Duration::from_millis(1000));
    }
}

/// L-13 / DIAG-01: app and core lines travel in separate lanes and every refused line is counted.
#[cfg(test)]
mod lane_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tt-{tag}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn app_entry(message: &str) -> LogEntry {
        LogEntry::App {
            at: Local::now(),
            level: "info".into(),
            message: message.into(),
        }
    }

    fn core_entry(line: &str) -> LogEntry {
        LogEntry::Sidecar {
            at: Local::now(),
            line: line.into(),
        }
    }

    #[test]
    fn a_full_core_lane_counts_the_refused_lines_and_still_delivers_app_lines() {
        let mut capture = AppLogCapture::install_lanes(8, 2);
        let lost_core = LOST_CORE_LINES.load(Ordering::Relaxed);
        for n in 0..5 {
            log_sidecar(&format!("core {n}"));
        }
        log_app("info", "decisive app line");
        // Other tests may log into this capture at the same time, so "at least" (never fewer).
        assert!(LOST_CORE_LINES.load(Ordering::Relaxed) - lost_core >= 3);
        let lines = capture.lines();
        assert!(
            lines.contains(&"decisive app line".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn a_full_app_lane_counts_the_refused_app_lines() {
        let _capture = AppLogCapture::install_lanes(1, 8);
        let lost_app = LOST_APP_LINES.load(Ordering::Relaxed);
        log_app("info", "one");
        log_app("info", "two");
        log_app("info", "three");
        assert!(LOST_APP_LINES.load(Ordering::Relaxed) - lost_app >= 2);
    }

    #[test]
    fn with_logging_off_no_line_is_counted() {
        let _capture = AppLogCapture::install();
        *APP_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *CORE_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let lost_app = LOST_APP_LINES.load(Ordering::Relaxed);
        let lost_core = LOST_CORE_LINES.load(Ordering::Relaxed);
        log_app("info", "x");
        log_sidecar("y");
        assert_eq!(LOST_APP_LINES.load(Ordering::Relaxed), lost_app);
        assert_eq!(LOST_CORE_LINES.load(Ordering::Relaxed), lost_core);
    }

    #[test]
    fn the_lost_counts_are_written_into_their_own_files_and_reset() {
        let _capture = AppLogCapture::install();
        let dir = temp_dir("lost");
        let mut app_file = open_log_file(&dir.join("app.log"));
        let mut sidecar_file = open_log_file(&dir.join("sidecar.log"));
        LOST_CORE_LINES.store(3, Ordering::Relaxed);
        LOST_APP_LINES.store(2, Ordering::Relaxed);
        write_lost_line_counts(&mut app_file, &mut sidecar_file);
        assert_eq!(LOST_CORE_LINES.load(Ordering::Relaxed), 0);
        assert_eq!(LOST_APP_LINES.load(Ordering::Relaxed), 0);
        drop(app_file);
        drop(sidecar_file);
        let app = fs::read_to_string(dir.join("app.log")).unwrap();
        let core = fs::read_to_string(dir.join("sidecar.log")).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(app.contains("] [WARN] [logging] 2 app lines were lost (writer queue full)\n"));
        assert!(core.contains("] [logging] 3 core lines were lost (writer queue full)\n"));
        assert!(!core.contains("app lines"), "{core}");
    }

    #[test]
    fn nothing_is_written_when_nothing_was_lost() {
        let _capture = AppLogCapture::install();
        let dir = temp_dir("not-lost");
        let mut app_file = open_log_file(&dir.join("app.log"));
        let mut sidecar_file = open_log_file(&dir.join("sidecar.log"));
        LOST_CORE_LINES.store(0, Ordering::Relaxed);
        LOST_APP_LINES.store(0, Ordering::Relaxed);
        write_lost_line_counts(&mut app_file, &mut sidecar_file);
        drop(app_file);
        drop(sidecar_file);
        let text = fs::read_to_string(dir.join("app.log")).unwrap()
            + &fs::read_to_string(dir.join("sidecar.log")).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(text, "");
    }

    #[tokio::test]
    async fn an_app_line_waits_for_at_most_one_core_turn() {
        let (app_tx, mut app_rx) = mpsc::channel::<LogEntry>(8);
        let (core_tx, mut core_rx) = mpsc::channel::<LogEntry>(10_001);
        let (control_tx, mut control_rx) = mpsc::channel::<LogControl>(4);
        drop(control_tx);
        for n in 0..10_000 {
            core_tx.try_send(core_entry(&format!("c{n}"))).unwrap();
        }
        drop(core_tx);
        // The app line arrives while the writer is busy with the first core turn.
        let mut late_sender = Some(app_tx);
        let mut order: Vec<&'static str> = Vec::new();
        pump_lanes(&mut app_rx, &mut core_rx, &mut control_rx, |batch| {
            for entry in &batch {
                order.push(match entry {
                    LogEntry::App { .. } => "app",
                    _ => "core",
                });
            }
            if let Some(tx) = late_sender.take() {
                tx.try_send(app_entry("late")).unwrap();
            }
        })
        .await;
        let app_at = order
            .iter()
            .position(|k| *k == "app")
            .expect("app line written");
        assert!(
            app_at < CORE_LINES_PER_TURN + 1,
            "app line came after {app_at} core lines"
        );
        assert_eq!(order.iter().filter(|k| **k == "core").count(), 10_000);
    }

    #[tokio::test]
    async fn the_writer_answers_a_flush_after_the_earlier_app_lines_and_notes_lost_lines() {
        let _capture = AppLogCapture::install();
        let dir = temp_dir("writer");
        let (app_tx, app_rx) = mpsc::channel::<LogEntry>(16);
        let (core_tx, core_rx) = mpsc::channel::<LogEntry>(16);
        let (control_tx, control_rx) = mpsc::channel::<LogControl>(4);
        app_tx.try_send(app_entry("first")).unwrap();
        app_tx.try_send(app_entry("second")).unwrap();
        let (ack, answered) = std::sync::mpsc::channel();
        app_tx.try_send(LogEntry::Flush(ack)).unwrap();
        core_tx.try_send(core_entry("core line")).unwrap();
        drop(app_tx);
        drop(core_tx);
        drop(control_tx);
        LOST_CORE_LINES.store(4, Ordering::Relaxed);
        run_writer(dir.clone(), app_rx, core_rx, control_rx).await;
        assert!(answered.try_recv().is_ok(), "the flush is answered");
        let app = fs::read_to_string(dir.join("app.log")).unwrap();
        let core = fs::read_to_string(dir.join("sidecar.log")).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(
            app.find("first").unwrap() < app.find("second").unwrap(),
            "{app}"
        );
        assert!(core.contains("core line"), "{core}");
        assert!(
            core.contains("[logging] 4 core lines were lost (writer queue full)"),
            "{core}"
        );
        assert_eq!(LOST_CORE_LINES.load(Ordering::Relaxed), 0);
    }
}

/// DIAG-01 / L-12 / L-11: the core ring, the snapshot request and the kept excerpts.
#[cfg(test)]
mod core_kept_tests {
    use super::*;
    use chrono::{Duration as ChronoDuration, TimeZone};
    use std::sync::atomic::Ordering;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tt-{tag}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn at(h: u32, m: u32, s: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 3, h, m, s).unwrap()
    }

    fn core_at(time: DateTime<Local>, line: &str) -> LogEntry {
        LogEntry::Sidecar {
            at: time,
            line: line.into(),
        }
    }

    #[test]
    fn the_ring_keeps_only_the_last_three_minutes() {
        let mut ring = CoreRing::new();
        ring.push(at(15, 0, 0), "old".into(), at(15, 0, 0));
        ring.push(at(15, 2, 0), "mid".into(), at(15, 2, 0));
        ring.push(at(15, 3, 30), "new".into(), at(15, 3, 30));
        let kept: Vec<&str> = ring
            .slice_since(at(14, 0, 0))
            .into_iter()
            .map(|(_, line)| line)
            .collect();
        assert_eq!(kept, vec!["mid", "new"]);
    }

    #[test]
    fn the_ring_never_holds_more_than_its_byte_cap() {
        let mut ring = CoreRing::new();
        let line = "x".repeat(1000);
        let now = at(15, 0, 0);
        for n in 0..5000 {
            ring.push(now + ChronoDuration::milliseconds(n), line.clone(), now);
            assert!(ring.total_bytes() <= CORE_RING_MAX_BYTES);
        }
        assert!(ring.total_bytes() > CORE_RING_MAX_BYTES - 2000);
        // The newest line is the one that is kept.
        let all = ring.slice_since(at(0, 0, 0));
        assert_eq!(
            all.last().unwrap().0,
            now + ChronoDuration::milliseconds(4999)
        );
    }

    #[test]
    fn a_slice_returns_the_lines_from_since_on_in_order() {
        let mut ring = CoreRing::new();
        let now = at(15, 0, 10);
        for (s, text) in [(0, "a"), (5, "b"), (10, "c")] {
            ring.push(at(15, 0, s), text.into(), now);
        }
        let kept: Vec<&str> = ring
            .slice_since(at(15, 0, 5))
            .into_iter()
            .map(|(_, line)| line)
            .collect();
        assert_eq!(kept, vec!["b", "c"]);
    }

    #[test]
    fn excerpt_names_carry_the_time_and_the_kind() {
        assert_eq!(
            excerpt_file_name(at(15, 13, 17), ExcerptKind::Drop),
            "20261103-151317-000-drop.log"
        );
        assert_eq!(
            excerpt_file_name(at(15, 13, 17), ExcerptKind::NearDrop),
            "20261103-151317-000-near-drop.log"
        );
    }

    fn read_excerpt(dir: &Path) -> (String, String) {
        let kept = dir.join(CORE_KEPT_DIR);
        let mut files: Vec<_> = fs::read_dir(&kept)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(files.len(), 1, "{files:?}");
        let name = files.pop().unwrap();
        let text = fs::read_to_string(kept.join(&name)).unwrap();
        (name, text)
    }

    #[tokio::test]
    async fn a_snapshot_writes_the_lines_queued_before_it_already_redacted() {
        let _capture = AppLogCapture::install();
        let dir = temp_dir("kept-basic");
        let (app_tx, app_rx) = mpsc::channel::<LogEntry>(16);
        let (core_tx, core_rx) = mpsc::channel::<LogEntry>(16);
        let (control_tx, control_rx) = mpsc::channel::<LogControl>(4);
        let now = Local::now();
        let t = |secs: i64| now - ChronoDuration::seconds(secs);
        core_tx.try_send(core_at(t(30), "first connect")).unwrap();
        core_tx
            .try_send(core_at(t(20), "peer 203.0.113.77 reset"))
            .unwrap();
        core_tx.try_send(core_at(t(10), "third")).unwrap();
        assert!(queue_snapshot_request(
            &core_tx,
            &control_tx,
            ExcerptKind::Drop,
            t(60)
        ));
        core_tx.try_send(core_at(t(5), "after one")).unwrap();
        core_tx.try_send(core_at(t(4), "after two")).unwrap();
        drop((app_tx, core_tx, control_tx));
        run_writer(dir.clone(), app_rx, core_rx, control_rx).await;

        let (name, text) = read_excerpt(&dir);
        let _ = fs::remove_dir_all(&dir);
        assert!(name.ends_with("-drop.log"), "{name}");
        let mut lines = text.lines();
        let header = lines.next().unwrap();
        assert!(header.starts_with("[core-kept] "), "{header}");
        assert!(header.contains(&format_stamp(&t(30))), "{header}");
        assert!(header.contains(&format_stamp(&t(10))), "{header}");
        assert!(header.ends_with(", kind drop"), "{header}");
        let body: Vec<&str> = lines.collect();
        assert_eq!(body.len(), 3, "{text}");
        assert!(!text.contains("203.0.113.77"), "{text}");
        assert!(!text.contains("after one"), "{text}");
    }

    #[tokio::test]
    async fn a_snapshot_from_before_the_ring_starts_at_the_oldest_ring_line() {
        let _capture = AppLogCapture::install();
        let dir = temp_dir("kept-old-since");
        let (app_tx, app_rx) = mpsc::channel::<LogEntry>(16);
        let (core_tx, core_rx) = mpsc::channel::<LogEntry>(16);
        let (control_tx, control_rx) = mpsc::channel::<LogControl>(4);
        let now = Local::now();
        let oldest = now - ChronoDuration::seconds(100);
        core_tx.try_send(core_at(oldest, "oldest")).unwrap();
        core_tx
            .try_send(core_at(now - ChronoDuration::seconds(1), "newest"))
            .unwrap();
        let since = now - ChronoDuration::seconds(180 + 30);
        assert!(queue_snapshot_request(
            &core_tx,
            &control_tx,
            ExcerptKind::NearDrop,
            since
        ));
        drop((app_tx, core_tx, control_tx));
        run_writer(dir.clone(), app_rx, core_rx, control_rx).await;

        let (name, text) = read_excerpt(&dir);
        let _ = fs::remove_dir_all(&dir);
        assert!(name.ends_with("-near-drop.log"), "{name}");
        let header = text.lines().next().unwrap();
        assert!(header.contains(&format_stamp(&oldest)), "{header}");
        assert!(!header.contains(&format_stamp(&since)), "{header}");
        assert_eq!(text.lines().count(), 3, "{text}");
    }

    #[test]
    fn a_core_line_sent_with_a_stamp_keeps_that_stamp_on_the_lane() {
        // IN-05: the fold writes a lone repeat later and passes its own receipt time.
        let mut capture = AppLogCapture::install_lanes(4, 4);
        let received = at(15, 13, 17);
        log_sidecar_at("a lone repeat", received);
        log_sidecar("a line now");
        let core = capture.core_rx.as_mut().expect("core lane");
        match core.try_recv().expect("the stamped line") {
            LogEntry::Sidecar { at, line } => {
                assert_eq!(at, received);
                assert_eq!(line, "a lone repeat");
            }
            _ => panic!("expected a sidecar entry"),
        }
        match core.try_recv().expect("the unstamped line") {
            LogEntry::Sidecar { at, .. } => assert!(at > received),
            _ => panic!("expected a sidecar entry"),
        }
    }

    #[test]
    fn a_request_with_logging_never_started_is_refused() {
        let _capture = AppLogCapture::install();
        *APP_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *CORE_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
        assert!(!request_core_snapshot(ExcerptKind::Drop, Local::now()));
        assert!(!request_core_snapshot(ExcerptKind::NearDrop, Local::now()));
    }

    #[test]
    fn a_full_control_lane_refuses_the_request_and_counts_it_lost() {
        let _capture = AppLogCapture::install();
        let (control_tx, _control_rx) = mpsc::channel::<LogControl>(1);
        *CONTROL_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(control_tx);
        let lost = LOST_CORE_LINES.load(Ordering::Relaxed);
        assert!(request_core_snapshot(ExcerptKind::Drop, Local::now()));
        assert!(!request_core_snapshot(ExcerptKind::Drop, Local::now()));
        assert!(LOST_CORE_LINES.load(Ordering::Relaxed) - lost >= 1);
    }

    fn kept_names(entries: &[(&str, u64)]) -> Vec<(String, u64)> {
        entries
            .iter()
            .map(|(name, size)| ((*name).to_string(), *size))
            .collect()
    }

    fn day(y: i32, m: u32, d: u32, h: u32) -> NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, 0, 0)
            .unwrap()
    }

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn excerpt_names_parse_in_the_old_and_the_millisecond_form() {
        let second = day(2026, 11, 3, 15).date().and_hms_opt(15, 13, 17).unwrap();
        assert_eq!(
            parse_excerpt_name("20261103-151317-drop.log"),
            Some((second, ExcerptKind::Drop))
        );
        assert_eq!(
            parse_excerpt_name("20261103-151317-near-drop.log"),
            Some((second, ExcerptKind::NearDrop))
        );
        assert_eq!(
            parse_excerpt_name("20261103-151317-042-drop.log"),
            Some((second + ChronoDuration::milliseconds(42), ExcerptKind::Drop))
        );
        assert_eq!(
            parse_excerpt_name("20261103-151317-999-near-drop.log"),
            Some((
                second + ChronoDuration::milliseconds(999),
                ExcerptKind::NearDrop
            ))
        );
        assert_eq!(parse_excerpt_name("20261103-151317-12x-drop.log"), None);
        assert_eq!(parse_excerpt_name("20261103-151317-042-other.log"), None);
        // What the writer produces always parses back to the same instant and kind.
        let stamp = at(15, 13, 17) + ChronoDuration::milliseconds(321);
        let name = excerpt_file_name(stamp, ExcerptKind::NearDrop);
        assert_eq!(
            parse_excerpt_name(&name),
            Some((stamp.naive_local(), ExcerptKind::NearDrop))
        );
    }

    #[test]
    fn retention_orders_new_and_old_names_by_their_real_time() {
        // Over budget, the older near-drop goes first even when one name has milliseconds.
        let files = kept_names(&[
            ("20261102-100000-near-drop.log", 2 * MIB),
            ("20261102-100000-500-near-drop.log", 2 * MIB),
            ("20261103-090000-drop.log", 2 * MIB),
        ]);
        let gone = core_kept_deletions(&files, 90, 4, day(2026, 11, 3, 12));
        assert_eq!(gone, vec!["20261102-100000-near-drop.log".to_string()]);
    }

    #[test]
    fn two_excerpts_of_one_kind_in_one_second_both_survive() {
        let dir = temp_dir("kept-same-second");
        let kept = dir.join(CORE_KEPT_DIR);
        let mut ring = CoreRing::new();
        let now = at(15, 13, 17) + ChronoDuration::milliseconds(250);
        ring.push(now, "line".into(), now);
        // Same instant twice (the same millisecond) and one more a moment later, same second.
        write_core_excerpt(&kept, &mut ring, ExcerptKind::Drop, now, now, 4096);
        write_core_excerpt(&kept, &mut ring, ExcerptKind::Drop, now, now, 4096);
        let later = now + ChronoDuration::milliseconds(400);
        write_core_excerpt(&kept, &mut ring, ExcerptKind::Drop, now, later, 4096);
        let mut names: Vec<String> = fs::read_dir(&kept)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        let _ = fs::remove_dir_all(&dir);
        names.sort();
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(
            names.iter().all(|n| parse_excerpt_name(n).is_some()),
            "{names:?}"
        );
    }

    #[test]
    fn an_excerpt_older_than_the_keep_days_is_deleted_and_a_younger_one_kept() {
        let files = kept_names(&[
            ("20261024-120000-drop.log", 1000),
            ("20261102-120000-drop.log", 1000),
        ]);
        let gone = core_kept_deletions(&files, 7, 50, day(2026, 11, 3, 12));
        assert_eq!(gone, vec!["20261024-120000-drop.log".to_string()]);
    }

    #[test]
    fn over_the_size_budget_near_drops_go_first_then_the_oldest_drops() {
        let files = kept_names(&[
            ("20261031-100000-drop.log", 2 * MIB),
            ("20261101-100000-near-drop.log", 2 * MIB),
            ("20261102-100000-near-drop.log", 2 * MIB),
            ("20261103-090000-drop.log", 2 * MIB),
        ]);
        let gone = core_kept_deletions(&files, 90, 5, day(2026, 11, 3, 12));
        assert_eq!(
            gone,
            vec![
                "20261101-100000-near-drop.log".to_string(),
                "20261102-100000-near-drop.log".to_string(),
            ]
        );
        // With only drop excerpts left over budget, the oldest drop goes.
        let only_drops = kept_names(&[
            ("20261031-100000-drop.log", 3 * MIB),
            ("20261103-090000-drop.log", 3 * MIB),
        ]);
        let gone = core_kept_deletions(&only_drops, 90, 5, day(2026, 11, 3, 12));
        assert_eq!(gone, vec!["20261031-100000-drop.log".to_string()]);
    }

    #[test]
    fn a_file_that_is_not_an_excerpt_is_never_deleted() {
        let files = kept_names(&[
            ("notes.txt", 900 * MIB),
            ("garbage-drop.log", 900 * MIB),
            ("20261103-090000-other.log", 900 * MIB),
            ("20200101-000000-drop.log", 10),
        ]);
        let gone = core_kept_deletions(&files, 7, 5, day(2026, 11, 3, 12));
        assert_eq!(gone, vec!["20200101-000000-drop.log".to_string()]);
    }

    #[test]
    fn an_excerpt_is_at_most_half_the_log_size_and_two_mebibytes() {
        assert_eq!(excerpt_cap_bytes(5), 2 * 1024 * 1024);
        assert_eq!(excerpt_cap_bytes(2), 1024 * 1024);
        assert_eq!(excerpt_cap_bytes(50), 2 * 1024 * 1024);
    }

    #[test]
    fn a_capped_excerpt_loses_its_oldest_lines_and_its_header_follows() {
        let lines: Vec<(DateTime<Local>, &str)> = (0..10)
            .map(|n| (at(15, 0, n), "0123456789012345678901234567890123456789"))
            .collect();
        let one = format_stamp(&lines[0].0).len() + 40 + 4;
        let text = excerpt_text(
            &lines,
            ExcerptKind::Drop,
            one * 3 + EXCERPT_HEADER_RESERVE + 10,
        );
        let header = text.lines().next().unwrap();
        assert_eq!(text.lines().count(), 4, "{text}");
        assert!(header.contains(&format_stamp(&at(15, 0, 7))), "{header}");
        assert!(header.contains(&format_stamp(&at(15, 0, 9))), "{header}");
    }

    #[tokio::test]
    async fn a_big_snapshot_is_cut_to_the_excerpt_cap() {
        let _capture = AppLogCapture::install();
        let dir = temp_dir("kept-cap");
        let (app_tx, app_rx) = mpsc::channel::<LogEntry>(16);
        let (core_tx, core_rx) = mpsc::channel::<LogEntry>(4096);
        let (control_tx, control_rx) = mpsc::channel::<LogControl>(4);
        let now = Local::now();
        let line = "x".repeat(1000);
        for n in 0..2800 {
            core_tx
                .try_send(core_at(
                    now - chrono::Duration::seconds(100) + chrono::Duration::milliseconds(n),
                    &line,
                ))
                .unwrap();
        }
        assert!(queue_snapshot_request(
            &core_tx,
            &control_tx,
            ExcerptKind::Drop,
            now - chrono::Duration::seconds(170)
        ));
        drop((app_tx, core_tx, control_tx));
        run_writer(dir.clone(), app_rx, core_rx, control_rx).await;
        let (_, text) = read_excerpt(&dir);
        let _ = fs::remove_dir_all(&dir);
        let cap = excerpt_cap_bytes(crate::app_settings::log_retention().max_mb);
        assert!(text.len() <= cap, "{} > {cap}", text.len());
        assert!(text.len() > cap / 2, "{}", text.len());
    }

    #[tokio::test]
    async fn the_writer_deletes_a_stale_excerpt_at_start() {
        let _capture = AppLogCapture::install();
        let dir = temp_dir("kept-start");
        let kept = dir.join(CORE_KEPT_DIR);
        fs::create_dir_all(&kept).unwrap();
        let stale = kept.join("20200101-000000-drop.log");
        fs::write(&stale, "[core-kept] old\n").unwrap();
        let (app_tx, app_rx) = mpsc::channel::<LogEntry>(16);
        let (core_tx, core_rx) = mpsc::channel::<LogEntry>(16);
        let (control_tx, control_rx) = mpsc::channel::<LogControl>(4);
        drop((app_tx, core_tx, control_tx));
        run_writer(dir.clone(), app_rx, core_rx, control_rx).await;
        let still_there = stale.exists();
        let _ = fs::remove_dir_all(&dir);
        assert!(!still_there);
    }

    #[tokio::test]
    async fn the_writer_deletes_a_stale_excerpt_at_the_rotation_check() {
        let _capture = AppLogCapture::install();
        let dir = temp_dir("kept-periodic");
        let (app_tx, app_rx) = mpsc::channel::<LogEntry>(16);
        let (core_tx, core_rx) = mpsc::channel::<LogEntry>(2048);
        let (control_tx, control_rx) = mpsc::channel::<LogControl>(4);
        let writer = tokio::spawn(run_writer(dir.clone(), app_rx, core_rx, control_rx));
        // The flush is answered once the writer has finished its start-up pass.
        let (ack, answered) = std::sync::mpsc::channel();
        app_tx.try_send(LogEntry::Flush(ack)).unwrap();
        tokio::task::spawn_blocking(move || answered.recv_timeout(Duration::from_secs(10)))
            .await
            .unwrap()
            .unwrap();
        let kept = dir.join(CORE_KEPT_DIR);
        fs::create_dir_all(&kept).unwrap();
        let stale = kept.join("20200101-000000-near-drop.log");
        fs::write(&stale, "[core-kept] old\n").unwrap();
        for _ in 0..1000 {
            core_tx.try_send(core_at(Local::now(), "line")).unwrap();
        }
        drop((app_tx, core_tx, control_tx));
        writer.await.unwrap();
        let still_there = stale.exists();
        let _ = fs::remove_dir_all(&dir);
        assert!(!still_there);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_redacts_assignments_on_separate_lines() {
        // FIX-OO-5: sanitizer is now line-based. Multiple secrets on separate
        // lines all get redacted; multiple on the same line are collapsed
        // into one `***` because that line reads as a single assignment.
        let input = "password = \"secret1\"\npassword = \"secret2\"";
        let result = sanitize(input);
        assert!(!result.contains("secret1"));
        assert!(!result.contains("secret2"));
        assert_eq!(result.matches("***").count(), 2);
    }

    #[test]
    fn sanitize_handles_toml_colon_equals_patterns() {
        assert!(!sanitize(r#"password = "mysecret""#).contains("mysecret"));
        assert!(!sanitize("username: admin").contains("admin"));
        assert!(!sanitize("certificate=abc123").contains("abc123"));
    }

    #[test]
    fn sanitize_handles_empty_and_no_match() {
        assert_eq!(sanitize(""), "");
        let safe = "this is a safe log line with no secrets";
        assert_eq!(sanitize(safe), safe);
    }

    #[test]
    fn sanitize_redacts_encoded_connection_credentials_in_all_link_schemes() {
        let fake_secret = "ZmFrZS11c2VyOmZha2UtcGFzc3dvcmQ=";
        for scheme in ["tt://", "trusttunnel://", "TT://", "TrustTunnel://"] {
            let input = format!("Export returned \"{scheme}{fake_secret}\"; keep this diagnostic");
            let output = sanitize(&input);
            assert!(!output.contains(fake_secret));
            assert!(output.contains(&format!("{scheme}***")));
            assert!(output.contains("keep this diagnostic"));
        }
        let multiple = format!("tt://{fake_secret}\ntrusttunnel://{fake_secret}");
        let output = sanitize(&multiple);
        assert!(!output.contains(fake_secret));
        assert_eq!(output.matches("***").count(), 2);
    }

    #[test]
    fn sanitize_all_sensitive_keys() {
        for key in SENSITIVE_KEYS {
            let input = format!(r#"{key} = "sensitive_value""#);
            let result = sanitize(&input);
            assert!(
                !result.contains("sensitive_value"),
                "Key '{key}' not sanitized"
            );
            assert!(
                result.contains("***"),
                "Key '{key}' missing *** replacement"
            );
        }
    }

    #[test]
    fn sanitize_case_insensitive() {
        assert!(!sanitize(r#"PASSWORD = "hunter2""#).contains("hunter2"));
        assert!(!sanitize(r#"Password = "hunter2""#).contains("hunter2"));
    }

    #[test]
    fn sanitize_redacts_telemt_proxy_secret_line() {
        // C-01: if a telemt.toml body ever reaches the log echo channel, the
        // `[access.users] trusttunnel = "<hex>"` secret line must be redacted. Also
        // a generic `secret = …` assignment.
        let hex = "0123456789abcdef0123456789abcdef";
        let input = format!("[access.users]\ntrusttunnel = \"{hex}\"");
        let result = sanitize(&input);
        assert!(
            !result.contains(hex),
            "telemt proxy secret leaked through sanitize: {result}"
        );
        assert!(
            !sanitize(r#"secret = "deadbeef""#).contains("deadbeef"),
            "bare secret= not redacted"
        );
        // The section header itself is harmless prose and must survive.
        assert!(result.contains("[access.users]"));
    }

    #[test]
    fn sanitize_preserves_error_prose_with_certificate_word() {
        // FIX-OO-5 regression guard: free-form prose containing the key word
        // (but NOT as an assignment) must survive so cert-verify failures
        // stay debuggable.
        let input = "ERROR [5792] Failed to verify certificate: WCRYPT_E_TRUST_STATUS";
        let result = sanitize(input);
        assert!(
            result.contains("WCRYPT_E_TRUST_STATUS"),
            "real cert-verify error must survive sanitization — got: {result}"
        );
    }

    #[test]
    fn sanitize_redacts_assignments_with_leading_indent() {
        let input = r#"    password = "secret""#;
        let result = sanitize(input);
        assert!(!result.contains("secret"));
        assert!(result.starts_with("    password"));
    }

    #[test]
    fn sanitize_masks_bare_ipv4_in_freetext() {
        let input = "Connected to 203.0.113.4:443";
        let result = sanitize(input);
        assert!(!result.contains("203.0.113.4"), "bare IP not masked");
        assert!(result.contains("***"), "masked placeholder missing");
    }

    #[test]
    fn sanitize_masks_multiple_ips() {
        let input = "peer 10.0.0.1 via gateway 192.168.1.1";
        let result = sanitize(input);
        assert!(!result.contains("10.0.0.1"), "first IP not masked");
        assert!(!result.contains("192.168.1.1"), "second IP not masked");
    }

    #[test]
    fn sanitize_does_not_mask_non_ip_numbers() {
        let input = "version 1.2.3 and build 10.0";
        let result = sanitize(input);
        // These do not form valid IPv4 quads (only 3 / 2 octets)
        assert_eq!(result, input, "non-IP numbers should not be modified");
    }

    // ─── FIX-02: masking keeps non-ASCII text byte-identical ──

    #[test]
    fn sanitize_masks_ipv4_between_cyrillic_words() {
        assert_eq!(
            sanitize("Сервер 203.0.113.4 недоступен"),
            "Сервер *** недоступен"
        );
    }

    #[test]
    fn sanitize_masks_ipv4_glued_to_cyrillic() {
        assert_eq!(sanitize("адрес203.0.113.4порт"), "адрес***порт");
    }

    #[test]
    fn sanitize_masks_ipv4_around_four_byte_emoji() {
        assert_eq!(sanitize("🚀 10.0.0.1 ✅"), "🚀 *** ✅");
    }

    #[test]
    fn sanitize_masks_ipv4_but_keeps_the_port() {
        assert_eq!(sanitize("203.0.113.4:443"), "***:443");
    }

    #[test]
    fn sanitize_keeps_cyrillic_version_text() {
        assert_eq!(sanitize("версия 1.2.3"), "версия 1.2.3");
    }

    #[test]
    fn sanitize_returns_empty_and_address_free_lines_unchanged() {
        assert_eq!(sanitize(""), "");
        let line = "Подключение установлено: ключ принят, порт 443 открыт";
        assert_eq!(sanitize(line), line);
    }

    #[test]
    fn sanitize_activity_style_line_differs_only_where_the_ip_was() {
        let input = "net.connect Не удалось подключиться к 203.0.113.7 по таймауту (попытка 3)";
        let expected = "net.connect Не удалось подключиться к *** по таймауту (попытка 3)";
        assert_eq!(sanitize(input), expected);
    }

    // ─── D-10: pasted SSH key data redaction (extends the D-29 spies) ──

    #[test]
    fn sanitize_redacts_pasted_openssh_private_key_block() {
        // D-10 spy: a pasted OpenSSH private key dropped into a log message (e.g. an
        // error that echoes the user's pasted key) must NEVER reach the sink. The
        // base64 body lines are NOT key=value assignments, so the prior line-based
        // redactor would have leaked them — this proves the PEM-block redaction.
        let secret_body = "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAASECRETKEYMATERIAL";
        let input = format!(
            "Failed to load key:\n-----BEGIN OPENSSH PRIVATE KEY-----\n{secret_body}\nAAAAtrailerline==\n-----END OPENSSH PRIVATE KEY-----\nretrying"
        );
        let result = sanitize(&input);
        assert!(
            !result.contains(secret_body),
            "pasted OpenSSH key body must be redacted — got: {result}"
        );
        assert!(
            !result.contains("AAAAtrailerline"),
            "every key body line must be redacted — got: {result}"
        );
        // The non-secret prose around the block survives so the log stays useful.
        assert!(result.contains("Failed to load key"));
        assert!(result.contains("retrying"));
        // A redaction marker is present where the key body was.
        assert!(result.contains("***"));
    }

    #[test]
    fn sanitize_redacts_pasted_rsa_pem_private_key_block() {
        // The classic `-----BEGIN RSA PRIVATE KEY-----` PEM shape too.
        let secret_body = "MIIEpAIBAAKCAQEAvSECRETrsaKEYbytes0123456789abcdef";
        let input = format!(
            "-----BEGIN RSA PRIVATE KEY-----\n{secret_body}\n-----END RSA PRIVATE KEY-----"
        );
        let result = sanitize(&input);
        assert!(
            !result.contains(secret_body),
            "pasted RSA PEM key body must be redacted — got: {result}"
        );
    }

    #[test]
    fn sanitize_still_redacts_password_assignment_alongside_key() {
        // The existing password redaction must remain intact (no regression) even when
        // a key block is present in the same message (D-29 + D-10 together).
        let input = "password = \"hunter2\"\n-----BEGIN OPENSSH PRIVATE KEY-----\nSECRETkeyBODYline\n-----END OPENSSH PRIVATE KEY-----";
        let result = sanitize(input);
        assert!(
            !result.contains("hunter2"),
            "password must still be redacted"
        );
        assert!(
            !result.contains("SECRETkeyBODYline"),
            "key body must be redacted"
        );
    }

    #[test]
    fn sanitize_masks_password_with_semicolon_and_comma() {
        // D-09 (MR3-04 companion): ssh::sanitize::validate_vpn_password permits `;`
        // and `,` in a VPN password, so a real password can contain them. Unlike the
        // FE `sanitizeLogMessage` bug (D-07, a bare-token stop-character class), this
        // Rust path redacts by replacing the WHOLE remainder of the line after the
        // key+separator (`redact_assignment_line`), so it was never bounded by a
        // per-character stop set — this is a regression guard, not a fix.
        let result = sanitize("password = Ab;cd,ef!");
        assert!(
            !result.contains("Ab"),
            "password value must be fully redacted: {result}"
        );
        assert!(
            !result.contains(";cd"),
            "no fragment after ';' may survive: {result}"
        );
        assert!(
            !result.contains(",ef!"),
            "no fragment after ',' may survive: {result}"
        );

        // `vpn_password:` (prefixed key) does not match SENSITIVE_KEYS' exact-prefix
        // `starts_with("password")` check — that is a SEPARATE key-matching concern
        // from D-07/D-09 (which is about the VALUE's stop-character set), and no
        // production log line uses this shape (real writes are `password = "..."`,
        // see routing_rules.rs/config.rs tests). This assertion only pins that an
        // unrelated line on a following line is never swallowed by the redactor.
        let multiline = sanitize("vpn_password: Ab;cd,ef!\nnext line kept");
        assert!(
            multiline.contains("next line kept"),
            "unrelated lines must survive: {multiline}"
        );
    }

    #[test]
    fn sanitize_preserves_prose_without_key_block() {
        // Regression guard: a normal log line that merely mentions "key" (no PEM
        // markers) is untouched — only real PEM/OpenSSH key blocks are redacted.
        let input = "Generated SSH key fingerprint OK; reconnecting";
        let result = sanitize(input);
        assert_eq!(result, input, "non-key-block prose must survive");
    }

    // ─── SEC-LOG-01 (E-05, D-10): Basic/Bearer credentials in debug core lines ──

    #[test]
    fn sanitize_redacts_basic_and_bearer_header_at_line_start() {
        let basic = sanitize("VPNCORE http: [3] Proxy-Authorization: Basic dXNlcjpwYXNz");
        assert!(basic.contains("***"), "no redaction marker: {basic}");
        assert!(
            !basic.contains("dXNlcjpwYXNz"),
            "base64 credential leaked: {basic}"
        );
        assert!(
            !basic.contains("user:pass"),
            "decoded credential leaked: {basic}"
        );
        assert!(basic.contains("VPNCORE http: [3] Proxy-Authorization"));

        let bearer = sanitize("debug: header authorization: Bearer abc.def.ghi-jkl rest");
        assert!(
            !bearer.contains("abc.def.ghi-jkl"),
            "bearer token leaked: {bearer}"
        );
        assert!(
            !bearer.contains("rest"),
            "header value tail leaked: {bearer}"
        );
        assert!(bearer.contains("debug: header authorization"));
    }

    #[test]
    fn sanitize_redacts_basic_and_bearer_mid_line_and_any_case() {
        let mid = sanitize("x proxy-authorization=Basic Zm9vOmJhcmJheg== y");
        assert!(
            !mid.contains("Zm9vOmJhcmJheg=="),
            "mid-line credential leaked: {mid}"
        );
        for line in [
            "send BASIC dXNlcjpwYXNz now",
            "send bearer dXNlcjpwYXNz now",
            "SEND PROXY-AUTHORIZATION: Basic dXNlcjpwYXNz",
            "send Bearer dXNlcjpwYXNz now",
        ] {
            let out = sanitize(line);
            assert!(
                !out.contains("dXNlcjpwYXNz"),
                "case variant leaked: {line} -> {out}"
            );
        }
    }

    #[test]
    fn sanitize_redacts_basic_and_bearer_token_of_any_length() {
        assert_eq!(sanitize("x Basic YQ== y"), "x Basic *** y");
        assert_eq!(sanitize("Bearer abc"), "Bearer ***");
        assert_eq!(sanitize("Basic auth failed"), "Basic *** failed");
    }

    #[test]
    fn sanitize_keeps_basic_and_bearer_without_a_token() {
        assert_eq!(sanitize("scheme is Basic"), "scheme is Basic");
        assert_eq!(sanitize("Basic, then Bearer."), "Basic, then Bearer.");
        assert_eq!(sanitize("Bearer !oops"), "Bearer !oops");
        assert_eq!(sanitize("uses BasicAuth here"), "uses BasicAuth here");
        assert_eq!(sanitize("it is unbearable today"), "it is unbearable today");
        assert_eq!(sanitize("xBasic Zm9v"), "xBasic Zm9v");
    }

    #[test]
    fn sanitize_redacts_quoted_authorization_header_up_to_the_closing_quote() {
        let out = sanitize(r#"headers {"proxy-authorization": "Basic dXNlcjpwYXNz", "host": "h"}"#);
        assert!(
            !out.contains("dXNlcjpwYXNz"),
            "quoted credential leaked: {out}"
        );
        assert!(
            out.contains(r#""***", "host""#),
            "closing quote and tail must stay: {out}"
        );
    }

    #[test]
    fn sanitize_redacts_password_in_any_position() {
        let mid = sanitize("core cfg: user=bob password=hunter2 mode=fast");
        assert!(!mid.contains("hunter2"), "mid-line password leaked: {mid}");
        let json = sanitize(r#"body {"username":"bob","password":"hunter2","x":1}"#);
        assert!(!json.contains("hunter2"), "JSON password leaked: {json}");
        assert!(
            json.contains(r#""x":1"#),
            "tail after a quoted value must stay: {json}"
        );
        let url = sanitize("connect https://bob:hunter2@vpn.example/path now");
        assert!(!url.contains("hunter2"), "URL password leaked: {url}");
        assert!(!url.contains("bob"), "URL user leaked: {url}");
        assert!(
            url.contains("@vpn.example/path now"),
            "host and path must stay: {url}"
        );
        assert_eq!(
            sanitize("see https://example.org/a@b"),
            "see https://example.org/a@b"
        );
    }

    // ─── LS-06: the next spellings of a credential in a verbose core line ──

    #[test]
    fn an_escaped_json_password_is_redacted() {
        let out = sanitize(r#"cfg "{\"password\":\"hunter2\",\"x\":1}""#);
        assert!(!out.contains("hunter2"), "{out}");
        assert!(out.contains(r#"\"x\":1"#), "the tail stays: {out}");
        let single = sanitize(r#"cfg {\'password\': \'hunter2\'}"#);
        assert!(!single.contains("hunter2"), "{single}");
    }

    #[test]
    fn a_basic_or_bearer_token_after_tabs_or_several_spaces_is_redacted() {
        assert_eq!(sanitize("x Basic\tdXNlcjpwYXNz y"), "x Basic\t*** y");
        assert_eq!(sanitize("x Basic  dXNlcjpwYXNz y"), "x Basic  *** y");
        assert_eq!(sanitize("x Bearer \t abc.def y"), "x Bearer \t *** y");
    }

    #[test]
    fn mid_line_credential_names_are_redacted() {
        let out = sanitize("username=alice host=vpn.example.com secret=abcd");
        for leaked in ["alice", "abcd"] {
            assert!(!out.contains(leaked), "{leaked} leaked: {out}");
        }
        for (line, leaked) in [
            ("dump client_random=0011aabb next", "0011aabb"),
            ("dump client_random_auth_key=k3y5ecret next", "k3y5ecret"),
            ("client_random_auth_key = \"k3y5ecret\"", "k3y5ecret"),
            ("dump certificate=MIIBszCCAVmgAwIBAgIU end", "MIIBszCC"),
            (r#"dump {"certificate":"MIIBszCC"}"#, "MIIBszCC"),
            ("users trusttunnel = \"9f8e7d6c\"", "9f8e7d6c"),
            ("auth failed for username: bob", "bob"),
            (r#"{"secret": "s3cr3t"}"#, "s3cr3t"),
        ] {
            let out = sanitize(line);
            assert!(!out.contains(leaked), "{leaked} leaked: {out}");
        }
        // FIX-OO-5: a diagnostic after the word `certificate` stays readable, and so does a
        // journal line that names the unit.
        for line in [
            "Failed to verify certificate: unable to get local issuer certificate",
            "vps trusttunnel[812]: client connected",
            "unit trusttunnel: listening on port 443",
        ] {
            assert_eq!(sanitize(line), line);
        }
    }

    #[test]
    fn url_userinfo_with_a_slash_question_mark_or_hash_in_the_password_is_redacted() {
        for (line, leaked) in [
            ("proxy socks5://user:p/ss@host:1080 up", "p/ss"),
            ("proxy http://user:a?b@host:8080/x up", "a?b"),
            ("proxy http://user:a#b@host up", "a#b"),
        ] {
            let out = sanitize(line);
            assert!(!out.contains(leaked), "{leaked} leaked: {out}");
            assert!(!out.contains("user:"), "user leaked: {out}");
            assert!(out.contains("@host"), "the host stays: {out}");
        }
        assert_eq!(
            sanitize("see https://example.org/a@b"),
            "see https://example.org/a@b"
        );
    }

    /// Runs one line through the real writer step into a file and returns the file text.
    fn write_through_process_entry(entry: LogEntry) -> String {
        let dir = std::env::temp_dir().join(format!("tt-logspy-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let app_path = dir.join("app.log");
        let sidecar_path = dir.join("sidecar.log");
        let mut app_file = open_log_file(&app_path);
        let mut sidecar_file = open_log_file(&sidecar_path);
        process_entry(&entry, &mut app_file, &mut sidecar_file);
        drop(app_file);
        drop(sidecar_file);
        let text =
            fs::read_to_string(app_path).unwrap() + &fs::read_to_string(sidecar_path).unwrap();
        let _ = fs::remove_dir_all(&dir);
        text
    }

    // ─── L-14: the time of a line is the time it was created ──

    fn local_at(h: u32, m: u32, s: u32) -> chrono::DateTime<Local> {
        use chrono::TimeZone;
        Local
            .with_ymd_and_hms(2026, 11, 3, h, m, s)
            .single()
            .unwrap()
    }

    #[test]
    fn an_app_line_is_written_with_the_stamp_it_was_created_with() {
        let text = write_through_process_entry(LogEntry::App {
            at: local_at(10, 0, 0),
            level: "info".into(),
            message: "x".into(),
        });
        assert_eq!(text, "[2026-11-03 10:00:00] [INFO] x\n");
    }

    #[test]
    fn a_core_line_is_written_with_the_stamp_it_was_created_with() {
        let text = write_through_process_entry(LogEntry::Sidecar {
            at: local_at(10, 0, 7),
            line: "VPNCORE tick".into(),
        });
        assert_eq!(text, "[2026-11-03 10:00:07] VPNCORE tick\n");
    }

    #[test]
    fn lines_processed_late_keep_their_own_stamps_in_creation_order() {
        let dir = temp_dir_for("stamps");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.log");
        let mut app_file = open_log_file(&path);
        let mut sidecar_file = None;
        for (at, message) in [
            (local_at(10, 0, 0), "first"),
            (local_at(10, 0, 2), "second"),
        ] {
            process_entry(
                &LogEntry::App {
                    at,
                    level: "info".into(),
                    message: message.into(),
                },
                &mut app_file,
                &mut sidecar_file,
            );
        }
        drop(app_file);
        let text = fs::read_to_string(&path).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            text,
            "[2026-11-03 10:00:00] [INFO] first\n[2026-11-03 10:00:02] [INFO] second\n"
        );
    }

    #[test]
    fn the_stamp_keeps_the_format_the_log_readers_parse() {
        let stamp = format_stamp(&local_at(9, 5, 3));
        assert_eq!(stamp, "2026-11-03 09:05:03");
        // The same pattern incident_report::split_log_stamp and parse_first_line_time use.
        assert!(NaiveDateTime::parse_from_str(&stamp, "%Y-%m-%d %H:%M:%S").is_ok());
    }

    #[test]
    fn the_capture_still_returns_app_and_core_texts() {
        let mut capture = AppLogCapture::install();
        log_app("info", "app text");
        log_sidecar("core text");
        let lines = capture.lines();
        assert!(lines.contains(&"app text".to_string()), "{lines:?}");
        assert!(lines.contains(&"core text".to_string()), "{lines:?}");
    }

    // ─── D-15: a deleted log file comes back on the next line ──

    fn temp_dir_for(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("tt-{tag}-{}", uuid::Uuid::new_v4().simple()))
    }

    fn append_line(slot: &mut Option<File>, line: &str) {
        let file = slot.as_mut().expect("log file handle");
        file.write_all(format!("{line}\n").as_bytes()).unwrap();
        file.flush().unwrap();
    }

    #[test]
    fn log_file_reopen_creates_file_and_parent_directory() {
        let dir = temp_dir_for("ensure-create");
        let path = dir.join("logs").join("app.log");
        let mut slot = None;
        ensure_log_file_open(&path, &mut slot);
        assert!(slot.is_some(), "slot not filled");
        assert!(path.exists(), "file not created");
        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_file_reopen_recreates_a_deleted_file() {
        let dir = temp_dir_for("ensure-delete");
        let path = dir.join("app.log");
        let mut slot = None;
        ensure_log_file_open(&path, &mut slot);
        append_line(&mut slot, "first");
        fs::remove_file(&path).unwrap();
        ensure_log_file_open(&path, &mut slot);
        append_line(&mut slot, "second");
        drop(slot);
        assert_eq!(fs::read_to_string(&path).unwrap(), "second\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_file_reopen_keeps_the_handle_while_the_file_exists() {
        let dir = temp_dir_for("ensure-keep");
        let path = dir.join("app.log");
        let mut slot = None;
        ensure_log_file_open(&path, &mut slot);
        append_line(&mut slot, "before");
        ensure_log_file_open(&path, &mut slot);
        append_line(&mut slot, "after");
        drop(slot);
        assert_eq!(fs::read_to_string(&path).unwrap(), "before\nafter\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_file_reopen_recreates_a_deleted_parent_directory() {
        let dir = temp_dir_for("ensure-parent");
        let path = dir.join("logs").join("sidecar.log");
        let mut slot = None;
        ensure_log_file_open(&path, &mut slot);
        append_line(&mut slot, "first");
        drop(slot.take());
        fs::remove_dir_all(&dir).unwrap();
        ensure_log_file_open(&path, &mut slot);
        append_line(&mut slot, "second");
        drop(slot);
        assert_eq!(fs::read_to_string(&path).unwrap(), "second\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_spy_never_writes_proxy_credentials() {
        let basic = write_through_process_entry(LogEntry::Sidecar {
            at: Local::now(),
            line: "VPNCORE http: [3] Proxy-Authorization: Basic dXNlcjpwYXNz".to_string(),
        });
        assert!(basic.contains("***"), "line missing or unredacted: {basic}");
        assert!(
            !basic.contains("dXNlcjpwYXNz"),
            "credential reached sidecar.log: {basic}"
        );
        assert!(
            !basic.contains("user:pass"),
            "decoded credential reached sidecar.log: {basic}"
        );

        let bearer = write_through_process_entry(LogEntry::App {
            at: Local::now(),
            level: "debug".to_string(),
            message: "token sent: Bearer abc.def.ghi-jkl done".to_string(),
        });
        assert!(
            !bearer.contains("abc.def.ghi-jkl"),
            "token reached app.log: {bearer}"
        );

        for line in [
            "core cfg: user=bob password=hunter2 mode=fast",
            r#"body {"password":"hunter2"}"#,
            "connect https://bob:hunter2@vpn.example/ now",
        ] {
            let written = write_through_process_entry(LogEntry::Sidecar {
                at: Local::now(),
                line: line.to_string(),
            });
            assert!(
                !written.contains("hunter2"),
                "password reached sidecar.log: {line} -> {written}"
            );
        }
    }

    // ─── E-08: report-only masker for IPv4 and IPv6 ──

    #[test]
    fn report_mask_replaces_ipv6_addresses() {
        assert_eq!(
            mask_ip_addresses_for_report("client 2001:db8::1 connected"),
            "client *** connected"
        );
        assert_eq!(
            mask_ip_addresses_for_report("scope fe80::1%12 up"),
            "scope *** up"
        );
        assert_eq!(
            mask_ip_addresses_for_report("peer [2001:db8:c0c:1::1]:443"),
            "peer [***]:443"
        );
        assert_eq!(
            mask_ip_addresses_for_report("loopback ::1 ok"),
            "loopback *** ok"
        );
        assert_eq!(
            mask_ip_addresses_for_report("full 2001:0db8:0000:0000:0000:0000:0000:0001."),
            "full ***."
        );
        assert_eq!(
            mask_ip_addresses_for_report("mapped ::ffff:203.0.113.7 end"),
            "mapped *** end"
        );
    }

    #[test]
    fn report_mask_keeps_a_colon_that_ends_a_sentence() {
        assert_eq!(
            mask_ip_addresses_for_report("from 2001:db8::1: refused"),
            "from ***: refused"
        );
    }

    #[test]
    fn report_mask_replaces_mac_like_colon_groups() {
        assert_eq!(
            mask_ip_addresses_for_report("adapter 00:15:5d:f2:3a:61 up"),
            "adapter *** up"
        );
    }

    #[test]
    fn report_mask_keeps_times_dates_and_rust_paths() {
        for line in [
            "10:00:00.123 INFO started",
            "27.10.2026 10:00:00",
            "crate::tray::get_locale failed",
            "std::string",
            "a::b", // pii-gate-allow: not an address, text the masker must leave alone.
            "tray::get_locale",
        ] {
            assert_eq!(mask_ip_addresses_for_report(line), line);
        }
    }

    #[test]
    fn report_mask_still_masks_ipv4_and_keeps_cyrillic_intact() {
        assert_eq!(mask_ip_addresses_for_report("203.0.113.4:443"), "***:443");
        assert_eq!(
            mask_ip_addresses_for_report("Сервер 2001:db8::1 и 10.0.0.1 недоступны"),
            "Сервер *** и *** недоступны"
        );
        assert_eq!(
            mask_ip_addresses_for_report("адрес 2001:db8::1, порт"),
            "адрес ***, порт"
        );
    }

    // ─── LS-05 / SR-05: the address masks have no boundary holes ──

    #[test]
    fn an_ipv4_address_at_the_end_of_a_sentence_is_masked() {
        assert_eq!(sanitize("Connected to 203.0.113.5."), "Connected to ***.");
        assert_eq!(
            sanitize("client 203.0.113.5. Next line"),
            "client ***. Next line"
        );
        assert_eq!(sanitize("waiting...203.0.113.5"), "waiting...***");
        assert_eq!(sanitize("(203.0.113.5.)"), "(***.)");
        assert_eq!(
            mask_ip_addresses_for_report("Connected to 203.0.113.5."),
            "Connected to ***."
        );
        assert_eq!(
            mask_ip_addresses_for_report("mapped ::ffff:203.0.113.4."),
            "mapped ***."
        );
    }

    #[test]
    fn version_strings_with_more_than_four_numbers_stay() {
        for line in [
            "version 203.0.113.4.5",
            "203.0.113.4.5",
            "build 10.0.0.1.2 ready",
            "kernel 5.15.0.1.10-generic",
        ] {
            assert_eq!(sanitize(line), line);
            assert_eq!(mask_ip_addresses_for_report(line), line);
        }
    }

    #[test]
    fn an_ipv6_address_glued_to_a_word_and_a_colon_is_masked() {
        assert_eq!(mask_ip_addresses_for_report("addr:2001:db8::1"), "addr:***");
        assert_eq!(mask_ip_addresses_for_report("from:fe80::1"), "from:***");
        assert_eq!(
            mask_ip_addresses_for_report("peer=client:2001:db8:1:2:3:4:5:6 gone"),
            "peer=client:*** gone"
        );
        // Rust paths and times after a word stay.
        for line in [
            "tray::get_locale",
            "crate::tray",
            "at:10:00:00",
            "key:value",
        ] {
            assert_eq!(mask_ip_addresses_for_report(line), line);
        }
    }

    #[test]
    fn a_mac_address_in_dash_or_dotted_form_is_masked() {
        assert_eq!(
            mask_ip_addresses_for_report("adapter 00-15-5D-01-02-03 up"),
            "adapter *** up"
        );
        assert_eq!(
            mask_ip_addresses_for_report("mac=00-15-5d-01-02-03,"),
            "mac=***,"
        );
        assert_eq!(
            mask_ip_addresses_for_report("switch port 0015.5d01.0203."),
            "switch port ***."
        );
        for line in [
            "id 123e4567-e89b-12d3-a456-426614174000",
            "on 2026-10-27 at noon",
            "aa-bb-cc-dd-ee five pairs",
            "00-11-22-33-44-55-66 seven pairs",
            "x00-15-5D-01-02-03",
        ] {
            assert_eq!(mask_ip_addresses_for_report(line), line);
        }
    }

    #[test]
    fn sanitize_leaves_ipv6_alone_for_app_log() {
        let line = "client 2001:db8::1 connected";
        assert_eq!(sanitize(line), line);
    }

    // ─── D-13: log size and age ──

    fn day(offset_days: i64) -> NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 10, 27)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            - chrono::Duration::days(offset_days)
    }

    const MB: u64 = 1024 * 1024;

    #[test]
    fn retention_rotates_a_file_over_the_cap() {
        assert_eq!(
            retention_action(6 * MB, Some(day(0)), day(0), 5 * MB, 30),
            RetentionAction::Rotate
        );
        assert_eq!(
            retention_action(5 * MB, Some(day(0)), day(0), 5 * MB, 30),
            RetentionAction::Keep,
            "exactly the cap is still within it"
        );
    }

    #[test]
    fn retention_rotates_a_file_whose_first_line_is_older_than_the_limit() {
        // LS-08: the live file rotates at half the chosen days, so its backup, which lives
        // another half, never holds a line older than the chosen days.
        assert_eq!(
            retention_action(MB, Some(day(16)), day(0), 5 * MB, 30),
            RetentionAction::Rotate
        );
        assert_eq!(
            retention_action(MB, Some(day(2)), day(0), 5 * MB, 30),
            RetentionAction::Keep
        );
        assert_eq!(
            retention_action(MB, Some(day(15)), day(0), 5 * MB, 30),
            RetentionAction::Keep,
            "exactly half the limit is still within it"
        );
    }

    #[test]
    fn retention_never_rotates_by_age_when_the_first_line_has_no_time() {
        assert_eq!(
            retention_action(MB, None, day(0), 5 * MB, 7),
            RetentionAction::Keep
        );
    }

    #[test]
    fn a_backup_is_expired_only_past_the_limit() {
        let now = SystemTime::now();
        let ago = |days: u64| now - std::time::Duration::from_secs(days * 86_400);
        assert!(backup_expired(ago(16), now, 30));
        assert!(!backup_expired(ago(10), now, 30));
        assert!(!backup_expired(
            now + std::time::Duration::from_secs(60),
            now,
            30
        ));
    }

    #[test]
    fn the_first_line_time_is_read_from_the_writer_timestamp() {
        assert_eq!(
            parse_first_line_time("[2026-09-26 08:30:05] [INFO] started"),
            Some(
                chrono::NaiveDate::from_ymd_opt(2026, 9, 26)
                    .unwrap()
                    .and_hms_opt(8, 30, 5)
                    .unwrap()
            )
        );
        assert_eq!(parse_first_line_time("started without a time"), None);
        assert_eq!(parse_first_line_time("[not a time] x"), None);
        assert_eq!(parse_first_line_time(""), None);
    }

    #[test]
    fn an_old_file_is_rotated_into_its_backup_and_starts_over() {
        let dir = temp_dir_for("retention-age");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.log");
        fs::write(&path, "[2026-08-01 10:00:00] [INFO] old\n").unwrap();
        assert!(apply_retention_at(
            &path,
            5 * MB,
            30,
            day(0),
            SystemTime::now()
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "");
        assert!(fs::read_to_string(dir.join("app.log.1"))
            .unwrap()
            .contains("old"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_backup_copy_never_truncates_the_log() {
        // LS-07: `app.log.1` cannot be written (here: a folder of that name, as a stand-in for a
        // locked file or a full disk), so the live log must keep every line.
        let dir = temp_dir_for("retention-copy-fail");
        fs::create_dir_all(dir.join("app.log.1")).unwrap();
        let path = dir.join("app.log");
        fs::write(&path, "[2026-08-01 10:00:00] [INFO] old\n").unwrap();
        assert!(
            !apply_retention_at(&path, 5 * MB, 30, day(0), SystemTime::now()),
            "no rotation is reported when the backup was not written"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[2026-08-01 10:00:00] [INFO] old\n"
        );
        assert!(!rotate_into_backup(&path, &dir.join("app.log.1")));
        assert!(!fs::read_to_string(&path).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_activity_log_rotates_through_the_checked_copy() {
        let source = include_str!("commands/activity_log.rs").replace("\r\n", "\n");
        let production = source.split("#[cfg(test)]").next().unwrap_or_default();
        let flat = production.split_whitespace().collect::<String>();
        assert!(
            !flat.contains("let_=fs::copy("),
            "an unchecked copy is back"
        );
        assert!(
            !flat.contains("fs::write(path,\"\")"),
            "a truncate outside the helper"
        );
    }

    #[test]
    fn a_fresh_or_untimed_file_is_left_alone() {
        let dir = temp_dir_for("retention-keep");
        fs::create_dir_all(&dir).unwrap();
        let fresh = dir.join("app.log");
        fs::write(&fresh, "[2026-10-26 10:00:00] [INFO] new\n").unwrap();
        let untimed = dir.join("sidecar.log");
        fs::write(&untimed, "no timestamp here\n").unwrap();
        assert!(!apply_retention_at(
            &fresh,
            5 * MB,
            30,
            day(0),
            SystemTime::now()
        ));
        assert!(!apply_retention_at(
            &untimed,
            5 * MB,
            7,
            day(0),
            SystemTime::now()
        ));
        assert!(!apply_retention_at(
            &dir.join("missing.log"),
            5 * MB,
            7,
            day(0),
            SystemTime::now()
        ));
        assert!(fs::read_to_string(&fresh).unwrap().contains("new"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_expired_backup_is_deleted_and_a_recent_one_stays() {
        let dir = temp_dir_for("retention-backup");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.log");
        fs::write(&path, "[2026-10-26 10:00:00] [INFO] new\n").unwrap();
        let backup = dir.join("app.log.1");
        fs::write(&backup, "older\n").unwrap();
        let now = SystemTime::now();
        let set_age = |days: u64| {
            let file = fs::OpenOptions::new().write(true).open(&backup).unwrap();
            file.set_modified(now - std::time::Duration::from_secs(days * 86_400))
                .unwrap();
        };
        set_age(10);
        apply_retention_at(&path, 5 * MB, 30, day(0), now);
        assert!(backup.exists(), "a 10-day-old backup is within 30 days");
        set_age(16);
        apply_retention_at(&path, 5 * MB, 30, day(0), now);
        assert!(
            !backup.exists(),
            "an untimed backup goes by its age at half the limit"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_backup_is_aged_by_its_newest_line_not_by_the_copy_time() {
        // LS-08: the copy just happened (fresh modified time), but the newest line is 16 days
        // old, so with «30 дней» its oldest lines would pass 30 days while it waits.
        let dir = temp_dir_for("retention-backup-lines");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.log");
        fs::write(&path, "[2026-10-26 10:00:00] [INFO] new\n").unwrap();
        let backup = dir.join("app.log.1");
        let stamp = |t: NaiveDateTime| t.format("%Y-%m-%d %H:%M:%S").to_string();
        fs::write(
            &backup,
            format!(
                "[{}] [INFO] oldest\n[{}] [INFO] newest\nunstamped tail\n",
                stamp(day(30)),
                stamp(day(16))
            ),
        )
        .unwrap();
        apply_retention_at(&path, 5 * MB, 30, day(0), SystemTime::now());
        assert!(!backup.exists(), "the newest line is past half the limit");
        fs::write(
            &backup,
            format!(
                "[{}] [INFO] oldest\n[{}] [INFO] newest\n",
                stamp(day(20)),
                stamp(day(10))
            ),
        )
        .unwrap();
        let file = fs::OpenOptions::new().write(true).open(&backup).unwrap();
        file.set_modified(SystemTime::now() - std::time::Duration::from_secs(40 * 86_400))
            .unwrap();
        drop(file);
        apply_retention_at(&path, 5 * MB, 30, day(0), SystemTime::now());
        assert!(
            backup.exists(),
            "an old modified time does not expire a backup whose newest line is recent"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_newest_line_time_is_read_from_the_end_of_the_file() {
        let dir = temp_dir_for("retention-last-line");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.log.1");
        let mut text = String::from("[2026-10-01 10:00:00] [INFO] first\n");
        text.push_str(&"x".repeat(200_000));
        text.push_str("\n[2026-10-20 08:30:05] [INFO] last\ncontinued\n");
        fs::write(&path, text).unwrap();
        assert_eq!(
            read_newest_line_time(&path),
            Some(
                chrono::NaiveDate::from_ymd_opt(2026, 10, 20)
                    .unwrap()
                    .and_hms_opt(8, 30, 5)
                    .unwrap()
            )
        );
        fs::write(&path, "no stamps at all\n").unwrap();
        assert_eq!(read_newest_line_time(&path), None);
        let _ = fs::remove_dir_all(&dir);
    }

    // ─── D-24 / E-11: full logs on by default for a new install only ──

    /// Every trace of earlier use that makes an install «not new». `logs` is a folder.
    const EXPECTED_TRACES: [&str; 6] = [
        "configs.json",
        "app_settings.json",
        ".enable_logs",
        "logs",
        "tray_hint_shown",
        ".adopted-legacy-data",
    ];

    fn plant(root: &Path, name: &str) {
        let path = root.join(name);
        if name == "logs" {
            fs::create_dir_all(path).unwrap();
        } else {
            fs::write(path, "x").unwrap();
        }
    }

    #[test]
    fn an_empty_root_is_a_new_install_and_turns_full_logs_on() {
        let root = temp_dir_for("logdefault-new");
        fs::create_dir_all(&root).unwrap();
        assert_eq!(decide_log_default(&root, false), LogDefault::EnableAndMark);
        apply_log_default(&root, false);
        assert!(
            root.join(".enable_logs").exists(),
            "full logs not switched on"
        );
        assert!(
            root.join(LOGS_DEFAULT_MARKER).exists(),
            "decision not recorded"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn any_trace_of_earlier_use_only_records_the_decision() {
        for trace in EXPECTED_TRACES {
            let root = temp_dir_for("logdefault-old");
            fs::create_dir_all(&root).unwrap();
            plant(&root, trace);
            assert_eq!(
                decide_log_default(&root, false),
                LogDefault::MarkOnly,
                "trace {trace}"
            );
            apply_log_default(&root, false);
            assert!(root.join(LOGS_DEFAULT_MARKER).exists(), "trace {trace}");
            assert_eq!(
                root.join(".enable_logs").exists(),
                trace == ".enable_logs",
                "the logs flag must stay as it was, trace {trace}"
            );
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn a_decided_install_is_left_alone_even_after_logs_were_turned_off() {
        let root = temp_dir_for("logdefault-decided");
        fs::create_dir_all(&root).unwrap();
        apply_log_default(&root, false);
        fs::remove_file(root.join(".enable_logs")).unwrap();
        assert_eq!(decide_log_default(&root, false), LogDefault::Skip);
        apply_log_default(&root, false);
        assert!(
            !root.join(".enable_logs").exists(),
            "a user who turned logs off was switched on again"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_pending_migration_offer_postpones_the_decision() {
        let root = temp_dir_for("logdefault-withheld");
        fs::create_dir_all(&root).unwrap();
        assert_eq!(decide_log_default(&root, true), LogDefault::Skip);
        apply_log_default(&root, true);
        assert!(!root.join(".enable_logs").exists());
        assert!(!root.join(LOGS_DEFAULT_MARKER).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_marker_that_cannot_be_written_is_not_a_panic() {
        let root = temp_dir_for("logdefault-missing-root");
        // The folder does not exist, so both writes fail.
        apply_log_default(&root, false);
        assert!(!root.exists());
    }
}
