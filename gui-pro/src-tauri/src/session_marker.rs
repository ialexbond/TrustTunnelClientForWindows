//! D-21: sessions that ended with no record at all (the app was killed, the PC lost power) are
//! found at the next start.
//!
//! At every Connected edge the app writes `logs/session.marker` (server name, protocol, connect
//! time, last_seen). Every end the app records removes it, so a marker that is still there at the
//! next start means the session vanished. The startup read turns it into one `app.log` line and
//! deletes the file. The fact goes to `app.log` only (research Open Question 4): a journal entry
//! would need a new cause and would raise the drop notice at startup.
//!
//! 37.1 D-24: the marker lives in the logs folder and exists only while full logs are on; with
//! logs off nothing is written and nothing is read. D-29: the file holds no path, address,
//! credential or user text; the server name passes `clean_name`, the protocol is one of a fixed
//! list of words and the times are RFC 3339 stamps.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Local, SecondsFormat};

use crate::drop_journal::ProtocolInUse;

/// The marker's file name inside the logs folder.
pub(crate) const MARKER_FILE: &str = "session.marker";

/// How often `last_seen` is refreshed while connected. The lifetime in the startup line is exact
/// to about this much.
pub(crate) const SESSION_MARKER_REFRESH: Duration = Duration::from_secs(60);

/// True from the Connected edge that wrote the marker until the next recorded end.
static MARKER_LIVE: AtomicBool = AtomicBool::new(false);
/// True while the refresh task runs; at most one exists.
static REFRESH_TASK_RUNNING: AtomicBool = AtomicBool::new(false);
/// Serialises writes, refreshes and the delete so a late refresh cannot bring a cleared marker
/// back.
static MARKER_LOCK: Mutex<()> = Mutex::new(());

/// A marker is a handful of short lines; anything larger was not written by this module.
const MARKER_MAX_BYTES: u64 = 1024;

/// What the marker holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Marker {
    /// Display name after `clean_name`; empty when the server is unknown.
    pub server: String,
    /// One of `KNOWN_PROTOCOLS`.
    pub protocol: String,
    pub connected_at: DateTime<Local>,
    pub last_seen: DateTime<Local>,
}

/// The protocol words a marker may carry: the closed list `protocol_text` produces plus
/// «unknown». A file that holds any other word was not written by this module.
const KNOWN_PROTOCOLS: [&str; 4] = ["HTTP/2", "HTTP/3", "automatic choice", "unknown"];

pub(crate) fn marker_text(m: &Marker) -> String {
    format!(
        "server={}\nprotocol={}\nconnected_at={}\nlast_seen={}\n",
        m.server,
        m.protocol,
        m.connected_at.to_rfc3339_opts(SecondsFormat::Secs, false),
        m.last_seen.to_rfc3339_opts(SecondsFormat::Secs, false),
    )
}

/// Fixed keys only. A missing key, an unknown protocol word or a bad time makes the whole file
/// unparsable (T-37.2-43); the server text is cleaned again because a file can be edited.
pub(crate) fn parse_marker(text: &str) -> Option<Marker> {
    let (mut server, mut protocol, mut connected_at, mut last_seen) = (None, None, None, None);
    for line in text.lines() {
        let (key, value) = line.split_once('=')?;
        match key {
            "server" => server = Some(crate::drop_journal::clean_name(value)),
            "protocol" => protocol = Some(value.to_string()),
            "connected_at" => {
                connected_at = DateTime::parse_from_rfc3339(value)
                    .ok()
                    .map(|t| t.with_timezone(&Local));
            }
            "last_seen" => {
                last_seen = DateTime::parse_from_rfc3339(value)
                    .ok()
                    .map(|t| t.with_timezone(&Local));
            }
            _ => return None,
        }
    }
    let protocol = protocol.filter(|p| KNOWN_PROTOCOLS.contains(&p.as_str()))?;
    Some(Marker {
        server: server?,
        protocol,
        connected_at: connected_at?,
        last_seen: last_seen?,
    })
}

/// The one app.log line for a session that vanished. English like every app.log summary.
pub(crate) fn previous_session_line(m: &Marker) -> String {
    let server = if m.server.is_empty() {
        "unknown".to_string()
    } else {
        format!("«{}»", m.server)
    };
    // A clock that stepped back between the two stamps must not underflow.
    let lived = (m.last_seen - m.connected_at).num_seconds().max(0) as u64;
    format!(
        "Previous session has no regular end (an installer closed the app, or the app or the PC stopped): server {server}, {}, lived at least {}",
        m.protocol,
        crate::drop_journal::duration_text(lived, false)
    )
}

/// Writes the marker for a Connected edge at `now`. Written beside the final name and renamed
/// over it, so a reader never sees half a file.
pub(crate) fn note_connected_in(
    dir: &Path,
    server_name: Option<&str>,
    protocol: Option<ProtocolInUse>,
    now: DateTime<Local>,
) -> io::Result<()> {
    let marker = Marker {
        server: server_name
            .map(crate::drop_journal::clean_name)
            .unwrap_or_default(),
        protocol: protocol
            .map(|p| crate::drop_journal::protocol_text(p, false))
            .unwrap_or("unknown")
            .to_string(),
        connected_at: now,
        last_seen: now,
    };
    write_marker(dir, &marker)
}

fn write_marker(dir: &Path, marker: &Marker) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let target = dir.join(MARKER_FILE);
    let staging = dir.join(format!("{MARKER_FILE}.tmp"));
    fs::write(&staging, marker_text(marker))?;
    fs::rename(&staging, &target)
}

/// `note_connected_in` behind the full-logs switch: with logs off nothing is written.
pub(crate) fn note_connected_if(
    enabled: bool,
    dir: &Path,
    server_name: Option<&str>,
    protocol: Option<ProtocolInUse>,
    now: DateTime<Local>,
) -> bool {
    enabled && note_connected_in(dir, server_name, protocol, now).is_ok()
}

/// Removes the marker; a missing file is fine and so is any other failure (a marker that stays
/// costs one false line at the next start, never a broken disconnect).
pub(crate) fn clear_in(dir: &Path) {
    let _ = fs::remove_file(dir.join(MARKER_FILE));
}

/// Startup read: logs the unexpected-end line for a marker that is still there and deletes it; an
/// unparsable marker is deleted without a line. The file goes first, so a crash between the two
/// steps cannot report the same session twice.
pub(crate) fn report_previous_session_in(dir: &Path, log: &dyn Fn(&str)) {
    let path = dir.join(MARKER_FILE);
    let Ok(meta) = fs::metadata(&path) else {
        return;
    };
    let marker = if meta.len() > MARKER_MAX_BYTES {
        None
    } else {
        fs::read_to_string(&path)
            .ok()
            .and_then(|text| parse_marker(&text))
    };
    let _ = fs::remove_file(&path);
    if let Some(marker) = marker {
        log(&previous_session_line(&marker));
    }
}

/// `report_previous_session_in` behind the full-logs switch: with logs off nothing is read.
pub(crate) fn report_previous_session_if(enabled: bool, dir: &Path, log: &dyn Fn(&str)) {
    if enabled {
        report_previous_session_in(dir, log);
    }
}

/// Is a refresh due, given when `last_seen` was written? A clock that stepped back counts as due.
pub(crate) fn refresh_due(last_write: DateTime<Local>, now: DateTime<Local>) -> bool {
    (now - last_write)
        .to_std()
        .map_or(true, |passed| passed >= SESSION_MARKER_REFRESH)
}

/// Rewrites `last_seen` of the marker in `dir` when a refresh is due; the connect time stays. The
/// stamp already in the file is the time of the last write, so no state is kept in memory.
pub(crate) fn refresh_in(dir: &Path, now: DateTime<Local>) -> bool {
    let path = dir.join(MARKER_FILE);
    let marker = match fs::metadata(&path) {
        Ok(meta) if meta.len() <= MARKER_MAX_BYTES => fs::read_to_string(&path)
            .ok()
            .and_then(|text| parse_marker(&text)),
        _ => None,
    };
    let Some(mut marker) = marker else {
        return false;
    };
    if !refresh_due(marker.last_seen, now) {
        return false;
    }
    marker.last_seen = now;
    write_marker(dir, &marker).is_ok()
}

/// Every recorded end: stop refreshing and delete the marker. Idempotent. A run that never wrote
/// a marker (logs off, no Connected edge yet) touches nothing.
pub(crate) fn clear() {
    let _guard = MARKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if MARKER_LIVE.swap(false, Ordering::SeqCst) {
        clear_in(&crate::logging::logs_dir());
    }
}

/// One refresh tick. A marker cleared in the meantime stays cleared; logs turned off mid-session
/// remove the marker instead of writing it again.
fn refresh() {
    let _guard = MARKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !MARKER_LIVE.load(Ordering::SeqCst) {
        return;
    }
    let dir = crate::logging::logs_dir();
    if !crate::logging::is_logging_enabled() {
        MARKER_LIVE.store(false, Ordering::SeqCst);
        clear_in(&dir);
        return;
    }
    refresh_in(&dir, Local::now());
}

/// Starts the one task that keeps `last_seen` fresh. It ends when the marker is cleared, so no
/// other module has to call `refresh`.
fn start_refresh_task() {
    if REFRESH_TASK_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    tauri::async_runtime::spawn(async {
        loop {
            tokio::time::sleep(SESSION_MARKER_REFRESH).await;
            if MARKER_LIVE.load(Ordering::SeqCst) {
                refresh();
                continue;
            }
            // Cleared: step down, then take the place back if a new Connected edge came in
            // between the check and the step down (its own start saw a running task).
            REFRESH_TASK_RUNNING.store(false, Ordering::SeqCst);
            if MARKER_LIVE.load(Ordering::SeqCst)
                && !REFRESH_TASK_RUNNING.swap(true, Ordering::SeqCst)
            {
                continue;
            }
            break;
        }
    });
}

/// The Connected edge: record the live session and keep it fresh until an end is recorded.
pub(crate) fn note_connected(server_name: Option<&str>, protocol: Option<ProtocolInUse>) {
    let written = {
        let _guard = MARKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let written = note_connected_if(
            crate::logging::is_logging_enabled(),
            &crate::logging::logs_dir(),
            server_name,
            protocol,
            Local::now(),
        );
        if written {
            MARKER_LIVE.store(true, Ordering::SeqCst);
        }
        written
    };
    if written {
        start_refresh_task();
    }
}

/// Startup: say so when the previous run ended with a session still live.
pub(crate) fn report_previous_session() {
    report_previous_session_if(
        crate::logging::is_logging_enabled(),
        &crate::logging::logs_dir(),
        &|line| crate::logging::log_app("info", line),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::cell::RefCell;
    use std::path::PathBuf;

    fn temp_dir_for(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tt-marker-{tag}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn at(secs: i64) -> DateTime<Local> {
        Local.timestamp_opt(1_800_000_000 + secs, 0).unwrap()
    }

    fn marker(lived_secs: i64) -> Marker {
        Marker {
            server: "Home".to_string(),
            protocol: "HTTP/3".to_string(),
            connected_at: at(0),
            last_seen: at(lived_secs),
        }
    }

    #[test]
    fn a_marker_round_trips_through_its_text() {
        let m = marker(3600);
        assert_eq!(parse_marker(&marker_text(&m)), Some(m));
    }

    #[test]
    fn the_unexpected_end_line_names_server_protocol_and_lifetime() {
        assert_eq!(
            previous_session_line(&marker(12 * 3600 + 5 * 60)),
            "Previous session has no regular end (an installer closed the app, or the app or the PC stopped): server «Home», HTTP/3, lived at least 12 h 5 min"
        );
    }

    #[test]
    fn an_unknown_server_reads_as_unknown_and_a_clock_step_back_reads_as_zero() {
        let mut m = marker(0);
        m.server = String::new();
        m.last_seen = at(-30);
        assert_eq!(
            previous_session_line(&m),
            "Previous session has no regular end (an installer closed the app, or the app or the PC stopped): server unknown, HTTP/3, lived at least 0 s"
        );
    }

    #[test]
    fn a_marker_with_a_foreign_protocol_word_or_a_bad_time_is_refused() {
        let good = marker_text(&marker(60));
        let foreign = good.replace("HTTP/3", "evil\nnote");
        assert_eq!(parse_marker(&foreign), None);
        assert_eq!(parse_marker("server=Home\nprotocol=HTTP/3\n"), None);
        assert_eq!(parse_marker(""), None);
        assert_eq!(parse_marker("garbage"), None);
    }

    #[test]
    fn the_server_name_passes_clean_name_on_write() {
        let dir = temp_dir_for("clean");
        note_connected_in(
            &dir,
            Some("Home\nnote password=hunter2"),
            Some(ProtocolInUse::Http2),
            at(0),
        )
        .unwrap();
        let text = fs::read_to_string(dir.join(MARKER_FILE)).unwrap();
        assert_eq!(
            text.lines().count(),
            4,
            "one line per key, no injected line"
        );
        assert!(!text.contains("hunter2"), "secrets are redacted: {text}");
        assert!(text.contains("protocol=HTTP/2"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_marker_left_behind_is_reported_once_and_deleted() {
        let dir = temp_dir_for("report");
        fs::write(dir.join(MARKER_FILE), marker_text(&marker(125 * 60))).unwrap();
        let lines = RefCell::new(Vec::<String>::new());
        report_previous_session_in(&dir, &|l| lines.borrow_mut().push(l.to_string()));
        assert_eq!(
            *lines.borrow(),
            vec![
                "Previous session has no regular end (an installer closed the app, or the app or the PC stopped): server «Home», HTTP/3, lived at least 2 h 5 min"
                    .to_string()
            ]
        );
        assert!(!dir.join(MARKER_FILE).exists(), "read once, then deleted");
        report_previous_session_in(&dir, &|l| lines.borrow_mut().push(l.to_string()));
        assert_eq!(lines.borrow().len(), 1, "nothing left to report");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unparsable_or_oversized_marker_is_deleted_without_a_line() {
        for body in ["not a marker".to_string(), "x".repeat(5000)] {
            let dir = temp_dir_for("bad");
            fs::write(dir.join(MARKER_FILE), body).unwrap();
            let lines = RefCell::new(Vec::<String>::new());
            report_previous_session_in(&dir, &|l| lines.borrow_mut().push(l.to_string()));
            assert!(lines.borrow().is_empty());
            assert!(!dir.join(MARKER_FILE).exists());
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn no_marker_means_no_line() {
        let dir = temp_dir_for("none");
        let lines = RefCell::new(Vec::<String>::new());
        report_previous_session_in(&dir, &|l| lines.borrow_mut().push(l.to_string()));
        assert!(lines.borrow().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_logs_off_nothing_is_written_and_nothing_is_read() {
        let dir = temp_dir_for("off");
        assert!(!note_connected_if(
            false,
            &dir,
            Some("Home"),
            Some(ProtocolInUse::Http3),
            at(0)
        ));
        assert!(!dir.join(MARKER_FILE).exists());

        fs::write(dir.join(MARKER_FILE), marker_text(&marker(600))).unwrap();
        let lines = RefCell::new(Vec::<String>::new());
        report_previous_session_if(false, &dir, &|l| lines.borrow_mut().push(l.to_string()));
        assert!(lines.borrow().is_empty());
        assert!(dir.join(MARKER_FILE).exists(), "left untouched");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_logs_on_the_connect_writes_a_marker_the_next_start_reads() {
        let dir = temp_dir_for("on");
        assert!(note_connected_if(
            true,
            &dir,
            Some("Home"),
            Some(ProtocolInUse::Http3),
            at(0)
        ));
        let m = parse_marker(&fs::read_to_string(dir.join(MARKER_FILE)).unwrap()).unwrap();
        assert_eq!(m.server, "Home");
        assert_eq!(m.protocol, "HTTP/3");
        assert_eq!(m.connected_at, m.last_seen);
        clear_in(&dir);
        assert!(!dir.join(MARKER_FILE).exists());
        clear_in(&dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refresh_is_due_after_sixty_seconds_and_not_before() {
        assert_eq!(SESSION_MARKER_REFRESH, Duration::from_secs(60));
        assert!(!refresh_due(at(0), at(59)));
        assert!(refresh_due(at(0), at(60)));
        assert!(refresh_due(at(0), at(3600)));
        assert!(refresh_due(at(100), at(40)), "a clock stepped back is due");
    }

    #[test]
    fn a_refresh_moves_last_seen_only_when_due_and_keeps_the_connect_time() {
        let dir = temp_dir_for("refresh");
        assert!(!refresh_in(&dir, at(120)), "no marker, nothing to refresh");
        note_connected_in(&dir, Some("Home"), Some(ProtocolInUse::Http3), at(0)).unwrap();
        assert!(!refresh_in(&dir, at(30)), "not due yet");
        assert!(refresh_in(&dir, at(75)));
        let m = parse_marker(&fs::read_to_string(dir.join(MARKER_FILE)).unwrap()).unwrap();
        assert_eq!(m.connected_at, at(0));
        assert_eq!(m.last_seen, at(75));
        assert!(
            !refresh_in(&dir, at(100)),
            "due again only a minute after the last write"
        );
        assert!(refresh_in(&dir, at(135)));
        let _ = fs::remove_dir_all(&dir);
    }

    fn body_of<'a>(source: &'a str, head: &str, end: &str) -> &'a str {
        let from = source.split(head).nth(1).expect("the function exists");
        &from[..from.find(end).unwrap_or(from.len())]
    }

    #[test]
    fn every_recorded_end_removes_the_marker() {
        let journal = include_str!("./drop_journal.rs").replace(
            "
", "
",
        );
        let end = body_of(
            &journal,
            "pub(crate) fn log_session_end(",
            "
}
",
        );
        assert!(
            end.contains("session_marker::clear()"),
            "the session-end line"
        );
        let record = body_of(
            &journal,
            "pub(crate) fn record_noting_http2(",
            "
}
",
        );
        let ends = record
            .find("ends_session(")
            .expect("a drop that ends the session");
        let clear = record
            .find("session_marker::clear()")
            .expect("clears the marker");
        assert!(
            ends < clear,
            "only after the action is known to end the session"
        );
        assert!(
            record.contains("DropKind::Drop"),
            "a planned restart or near-drop ends nothing"
        );

        let vpn = include_str!("./commands/vpn.rs").replace(
            "
", "
",
        );
        let on_exit = body_of(
            &vpn,
            "pub fn end_session_on_exit(",
            "
    }
",
        );
        let by_user = on_exit
            .find("end_session_by_user(")
            .expect("the exit path ends the session");
        let cleared = on_exit
            .find("session_marker::clear()")
            .expect("the exit path clears the marker");
        assert!(by_user < cleared, "after the session end is recorded");
        let user_end = body_of(
            &vpn,
            "pub fn end_session_by_user(",
            "
    }
",
        );
        assert!(
            user_end.contains("session_marker::clear()"),
            "a user disconnect inside a planned restart records no session-end line"
        );
    }

    #[test]
    fn the_connected_edge_writes_the_marker_after_it_stamps_the_session_start() {
        let source = include_str!("./sidecar.rs").replace("\r\n", "\n");
        let head = format!("{} {}(", "fn", "emit_connected");
        let from_head = source
            .split(head.as_str())
            .nth(1)
            .expect("emit_connected exists");
        let body = &from_head[..from_head.find("\n}\n").unwrap_or(from_head.len())];
        let stamp = body
            .find("note_session_connected(")
            .expect("the session start is stamped");
        let marker = body
            .find("session_marker::note_connected(")
            .expect("the Connected edge writes the marker (D-21)");
        assert!(stamp < marker, "the marker follows the stamp");
    }

    #[test]
    fn startup_reports_the_previous_session_after_the_log_opens_and_before_the_sweeps() {
        let source = include_str!("./lib.rs").replace("\r\n", "\n");
        let open = source
            .find("logging::init_logging();")
            .expect("the log is opened");
        let report = source
            .find("session_marker::report_previous_session(")
            .expect("the previous session is reported (D-21)");
        let sweep = source
            .find("dns_guard::sweep_stale_dns_on_startup();")
            .expect("the stale sweep runs");
        assert!(open < report, "the line needs an open log");
        assert!(
            report < sweep,
            "it describes the previous run, before the sweeps"
        );
    }
}
