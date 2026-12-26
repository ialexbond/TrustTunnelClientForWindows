use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use chrono::Local;

use crate::app_settings::LogRetention;
use crate::logging::sanitize;
use crate::ssh::user_data_dir;

/// Lines between two looks at the size and the age of the file.
const LINES_PER_CHECK: u32 = 50;

/// The activity log's state. `initialized` is set once by `init_activity_log`; `file` may be empty
/// after a failed open or reopen, and the next line then tries again (LS-12).
#[derive(Default)]
struct ActivityLog {
    initialized: bool,
    file: Option<File>,
    /// Lines written since the last look at the size and the age.
    lines: u32,
}

static ACTIVITY_LOG: Mutex<ActivityLog> = Mutex::new(ActivityLog {
    initialized: false,
    file: None,
    lines: 0,
});

fn activity_log_path() -> PathBuf {
    user_data_dir().join("logs").join("activity.log")
}

/// Rotate activity.log if it exceeds the size or the age the user chose for the logs.
/// Returns `true` when rotation happened so the caller can re-open the file.
///
/// LS-P4: the same rule as app.log and sidecar.log. The age is read from the first line's own
/// time: the file's modified time is the last write, which is always recent while the app is
/// used, so an age rule on it never fired and only the size bounded the file. The rule also
/// deletes a backup whose newest line is past the limit, and empties the log only after its
/// backup was written (LS-07, LS-08).
fn rotate_if_needed(path: &Path, retention: LogRetention) -> bool {
    crate::logging::apply_retention_at(
        path,
        u64::from(retention.max_mb) * 1024 * 1024,
        retention.keep_days,
        Local::now().naive_local(),
        SystemTime::now(),
    )
}

/// Initialize activity log at application startup.
/// Creates the logs directory, rotates if needed, and opens the file for appending.
pub fn init_activity_log() {
    let logs_dir = user_data_dir().join("logs");
    if fs::create_dir_all(&logs_dir).is_err() {
        eprintln!(
            "[activity_log] Failed to create logs directory: {}",
            logs_dir.display()
        );
        return;
    }

    let path = activity_log_path();
    rotate_if_needed(&path, crate::app_settings::log_retention()); // not yet open: no re-open

    let mut guard = ACTIVITY_LOG.lock().unwrap_or_else(|e| e.into_inner());
    // The log counts as initialized once its folder exists, even if this first open fails: the
    // next line then tries to open it again (LS-12).
    guard.initialized = true;
    match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => {
            guard.file = Some(file);
        }
        Err(e) => {
            eprintln!("[activity_log] Failed to open activity log: {e}");
        }
    }
}

/// Write a structured entry to the activity log.
///
/// Format (with details):    `[2024-01-01T15:00:00.000+03:00] [TAG] message (details)\n`
/// Format (without details): `[2024-01-01T15:00:00.000+03:00] [TAG] message\n`
///
/// FIX-LL: timestamps are in LOCAL TIME with a numeric offset instead of the
/// old Z (UTC). Users open activity.log to correlate with things they just
/// did on their PC clock — UTC forced them to do timezone math every time.
/// The `%z` offset keeps entries unambiguous across timezones.
///
/// Log injection is prevented by replacing embedded newlines in message/details.
/// IP addresses and sensitive values are masked via `sanitize()` per D-13.
#[tauri::command]
pub fn write_activity_log(
    tag: String,
    message: String,
    details: Option<String>,
) -> Result<(), String> {
    let ts = Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%z");

    // L-03: strip characters that break the structured log format from tag
    let safe_tag = tag.replace(['[', ']', '\n', '\r'], "");

    // Prevent log injection: replace embedded newlines inside message and details
    let safe_message = message.replace('\n', "\\n").replace('\r', "\\r");
    let safe_details = details.map(|d| d.replace('\n', "\\n").replace('\r', "\\r"));

    let raw_line = if let Some(d) = safe_details {
        format!("[{ts}] [{safe_tag}] {safe_message} ({d})\n")
    } else {
        format!("[{ts}] [{safe_tag}] {safe_message}\n")
    };

    // Sanitize to mask IP addresses and other sensitive values (D-13)
    let sanitized = sanitize(&raw_line);

    let path = activity_log_path();
    let mut guard = ACTIVITY_LOG.lock().unwrap_or_else(|e| e.into_inner());
    write_activity_log_to(&path, &mut guard, &sanitized)
}

/// Path-parameterised leg of `write_activity_log`, so tests need no data root.
fn write_activity_log_to(path: &Path, state: &mut ActivityLog, line: &str) -> Result<(), String> {
    if !state.initialized {
        // Log not initialized — silently succeed (non-critical path)
        return Ok(());
    }
    let slot = &mut state.file;
    // D-15: a file deleted by hand is created again before the line is written. LS-12: an empty
    // slot after a failed reopen is opened again here too, so one failure does not silence the
    // log for the rest of the session.
    crate::logging::ensure_log_file_open(path, slot);

    // Rotation: if the file exceeds limits, truncate and re-open to avoid stale handle
    state.lines += 1;
    if state.lines >= LINES_PER_CHECK {
        state.lines = 0;
        if rotate_if_needed(path, crate::app_settings::log_retention()) {
            if let Ok(file) = OpenOptions::new().create(true).append(true).open(path) {
                *slot = Some(file);
            }
        }
    }

    if let Some(ref mut file) = *slot {
        file.write_all(line.as_bytes())
            .and_then(|_| file.flush())
            .map_err(|e| format!("activity_log write error: {e}"))
    } else {
        // The open failed again; the next line tries again (non-critical path).
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir_for(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("tt-{tag}-{}", uuid::Uuid::new_v4().simple()))
    }

    #[test]
    fn activity_log_is_recreated_after_the_file_was_deleted() {
        let dir = temp_dir_for("activity-delete");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("activity.log");
        let mut state = ActivityLog {
            initialized: true,
            file: OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .ok(),
            ..ActivityLog::default()
        };
        write_activity_log_to(&path, &mut state, "first\n").unwrap();
        fs::remove_file(&path).unwrap();
        write_activity_log_to(&path, &mut state, "second\n").unwrap();
        drop(state);
        assert_eq!(fs::read_to_string(&path).unwrap(), "second\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_activity_log_written_all_week_still_rotates_by_the_age_of_its_first_line() {
        // LS-P4: the file is written every day, so its modified time is always fresh; the age
        // rule must read the first line's own time.
        let dir = temp_dir_for("activity-age");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("activity.log");
        let old = (Local::now() - chrono::Duration::days(8)).format("%Y-%m-%dT%H:%M:%S%.3f%z");
        fs::write(&path, format!("[{old}] [INFO] first\n[now] [INFO] today\n")).unwrap();
        let week = LogRetention {
            max_mb: 5,
            keep_days: 7,
        };
        assert!(
            rotate_if_needed(&path, week),
            "an 8-day-old first line rotates"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "");
        assert!(fs::read_to_string(path.with_extension("log.1"))
            .unwrap()
            .contains("first"));
        let fresh = Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%z");
        fs::write(&path, format!("[{fresh}] [INFO] new\n")).unwrap();
        assert!(!rotate_if_needed(&path, week), "a fresh first line stays");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_age_is_looked_at_while_the_app_runs_but_not_on_every_line() {
        let dir = temp_dir_for("activity-lines");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("activity.log");
        // Older than every age the user can choose.
        let old = (Local::now() - chrono::Duration::days(400)).format("%Y-%m-%dT%H:%M:%S%.3f%z");
        fs::write(&path, format!("[{old}] [INFO] first\n")).unwrap();
        let mut state = ActivityLog {
            initialized: true,
            ..ActivityLog::default()
        };
        for _ in 1..LINES_PER_CHECK {
            write_activity_log_to(&path, &mut state, "line\n").unwrap();
        }
        assert!(fs::read_to_string(&path).unwrap().contains("first"));
        write_activity_log_to(&path, &mut state, "newest\n").unwrap();
        drop(state);
        assert_eq!(fs::read_to_string(&path).unwrap(), "newest\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn activity_log_stays_silent_before_it_was_initialized() {
        let dir = temp_dir_for("activity-uninit");
        let path = dir.join("activity.log");
        let mut state = ActivityLog::default();
        write_activity_log_to(&path, &mut state, "line\n").unwrap();
        assert!(!path.exists(), "an uninitialized log must not create files");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_reopen_is_retried_by_the_next_line() {
        // LS-12: a reopen that failed once (a scanner held the new file, the folder was not back
        // yet) leaves no file handle; the next line must try again instead of going silent.
        let dir = temp_dir_for("activity-retry");
        let path = dir.join("activity.log");
        let mut state = ActivityLog {
            initialized: true,
            ..ActivityLog::default()
        };
        write_activity_log_to(&path, &mut state, "after the failed reopen\n").unwrap();
        drop(state);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "after the failed reopen\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Return the absolute path to the activity log file.
#[tauri::command]
pub fn export_activity_log() -> Result<String, String> {
    Ok(activity_log_path().to_string_lossy().to_string())
}
