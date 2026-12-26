//! «Сохранить логи в архив» in «Настройки»: one ZIP with everything a diagnosis needs, safe to
//! send. It holds a contents page (`README.txt`), the incident report for the last 24 hours as a
//! summary, every log of the logs folder with its one backup, the drop journal, a fresh system
//! snapshot and the kept core excerpts.
//!
//! Every text goes through the report's full redaction (`incident_report::redact_archive_texts`):
//! addresses, account names, profile paths, SIDs and credentials become `***`, packet dumps are
//! removed, and servers, personal DNS and visited sites get the report's labels, one label per site
//! across all files (E-08, D-29). Nothing about the archive reaches a log except counts. A linked
//! logs folder, file or excerpt folder is never followed (`logging::is_link`).

use std::io::{Seek, Write};
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Local, NaiveDateTime};
use zip::write::SimpleFileOptions;

/// The files of the logs folder that go into the archive. A whitelist: anything else there (the
/// session marker, a file another tool left) stays out.
const ARCHIVE_FILES: [&str; 9] = [
    "app.log",
    "app.log.1",
    "sidecar.log",
    "sidecar.log.1",
    "activity.log",
    "activity.log.1",
    "drops.log",
    "drops.log.1",
    "system.txt",
];

/// One masked text and its path inside the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArchivePart {
    pub path: String,
    pub text: String,
}

/// The facts the contents page states about the app.
#[derive(Debug, Clone)]
pub(crate) struct ArchiveHeader {
    pub created: DateTime<Local>,
    pub version: String,
    pub build_label: Option<String>,
    pub full_logs: bool,
    pub client_verbose: bool,
    pub retention_mb: u32,
    pub retention_days: u32,
}

/// The time of a log line, or of an entry of the drop journal (`"at"`).
fn stamp_of(line: &str) -> Option<NaiveDateTime> {
    crate::logging::parse_first_line_time(line).or_else(|| {
        let entry: serde_json::Value = serde_json::from_str(line).ok()?;
        let at = DateTime::parse_from_rfc3339(entry.get("at")?.as_str()?).ok()?;
        Some(at.with_timezone(&Local).naive_local())
    })
}

/// The first and the last stamped line of a log.
fn span_of(text: &str) -> Option<(NaiveDateTime, NaiveDateTime)> {
    let first = text.lines().find_map(stamp_of)?;
    let last = text.lines().rev().find_map(stamp_of)?;
    Some((first, last))
}

/// Read the whitelisted files of `dir` and the kept core excerpts, redacted together. Returns the
/// parts and the names of the whitelisted files that were not there (or were links), so the
/// contents page can say so.
pub(crate) fn collect_logs(
    dir: &Path,
    redaction: &crate::incident_report::ArchiveRedaction,
) -> (Vec<ArchivePart>, Vec<String>) {
    let mut paths = Vec::new();
    let mut raw = Vec::new();
    let mut missing = Vec::new();
    let dir_linked = crate::logging::is_link(dir);
    for name in ARCHIVE_FILES {
        let path = dir.join(name);
        let read = if dir_linked || crate::logging::is_link(&path) {
            None
        } else {
            crate::logging::read_no_follow(&path).ok()
        };
        match read {
            Some(bytes) => {
                paths.push(format!("logs/{name}"));
                raw.push(String::from_utf8_lossy(&bytes).into_owned());
            }
            None => missing.push(name.to_string()),
        }
    }
    for path in crate::logging::kept_excerpts(dir) {
        let (Some(name), Ok(bytes)) = (
            path.file_name().and_then(|name| name.to_str()),
            crate::logging::read_no_follow(&path),
        ) else {
            continue;
        };
        paths.push(format!("logs/{}/{name}", crate::logging::CORE_KEPT_DIR));
        raw.push(String::from_utf8_lossy(&bytes).into_owned());
    }
    let texts = crate::incident_report::redact_archive_texts(&raw, redaction);
    let parts = paths
        .into_iter()
        .zip(texts)
        .map(|(path, text)| ArchivePart { path, text })
        .collect();
    (parts, missing)
}

/// `README.txt`: what the archive is, the app's state when it was made, and one line per file
/// with its size and the time span of its lines.
pub(crate) fn contents_text(
    header: &ArchiveHeader,
    parts: &[ArchivePart],
    missing: &[String],
    report_note: Option<&str>,
) -> String {
    let on = |value: bool| if value { "on" } else { "off" };
    let mut out = vec![
        "TrustTunnel Client Pro log archive".to_string(),
        format!("Created: {}", header.created.format("%Y-%m-%d %H:%M:%S %:z")),
        format!(
            "Version: {}{}",
            header.version,
            header
                .build_label
                .as_deref()
                .map(|label| format!("-{label}"))
                .unwrap_or_default()
        ),
        format!(
            "Full logs: {}. Client verbose log: {}. Log size limit: {} MB, kept {} days.",
            on(header.full_logs),
            on(header.client_verbose),
            header.retention_mb,
            header.retention_days
        ),
        "Log times are the PC's local time (offset above). Addresses, account names, profile paths \
         and credentials are masked as ***; packet data is removed; servers, personal DNS and \
         visited sites carry labels. The names you gave to servers and the names of programs stay \
         readable. activity.log and drops.log name a server by a code of its own (s and 32 hex \
         digits), not by the label. The numbers of the visited sites are the same in all logs, but \
         report.txt counts them anew."
            .to_string(),
        String::new(),
        "Files:".to_string(),
    ];
    if let Some(note) = report_note {
        out.push(format!("report.txt  not written: {note}"));
    }
    for part in parts {
        // The report has sections, each with its own times.
        let span = (part.path != "report.txt")
            .then_some(&part.text)
            .and_then(|text| span_of(text))
            .map(|(first, last)| {
                format!(
                    ", {} .. {}",
                    first.format("%Y-%m-%d %H:%M:%S"),
                    last.format("%Y-%m-%d %H:%M:%S")
                )
            })
            .unwrap_or_default();
        let role = match part.path.as_str() {
            "report.txt" => "  incident report, last 24 hours, no server journal",
            "logs/app.log" => "  app log",
            "logs/sidecar.log" => "  core log",
            "logs/activity.log" => "  interface actions",
            "logs/drops.log" => "  drop journal (JSON lines)",
            "logs/system.txt" => "  system snapshot taken for this archive",
            path if path.starts_with("logs/core-kept/") => "  core lines kept around a drop",
            _ => "",
        };
        out.push(format!(
            "{}  {} bytes{span}{role}",
            part.path,
            part.text.len()
        ));
    }
    if !missing.is_empty() {
        out.push(format!("Not present: {}", missing.join(", ")));
    }
    out.push(String::new());
    out.join("\r\n")
}

/// Write the parts into a ZIP, `README.txt` first.
pub(crate) fn write_archive<W: Write + Seek>(
    writer: W,
    readme: &str,
    parts: &[ArchivePart],
) -> zip::result::ZipResult<W> {
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut zip = zip::ZipWriter::new(writer);
    zip.start_file("README.txt", options)?;
    zip.write_all(readme.as_bytes())?;
    for part in parts {
        zip.start_file(part.path.as_str(), options)?;
        zip.write_all(part.text.as_bytes())?;
    }
    zip.finish()
}

/// Build the archive and write it to `destination` (picked in the save dialog). The destination
/// goes through the same allow-list as every other «Сохранить как»; a name without `.zip` is
/// refused so the archive never lands under a misleading extension.
#[tauri::command]
pub async fn save_log_archive(
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::commands::AppState>,
    destination: String,
    build_label: Option<String>,
) -> Result<(), String> {
    if !destination.to_ascii_lowercase().ends_with(".zip") {
        return Err("LOG_ARCHIVE_NOT_ZIP".to_string());
    }
    let ru = crate::tray::get_locale(&app) == "ru";
    // App lines queued before the click are in the files (core lines still queued may not be),
    // and the system snapshot is current.
    let _ = crate::logging::flush_app_log(Duration::from_millis(500));
    crate::diagnostics::write_system_snapshot();
    let report = crate::incident_report::archive_report(&state, ru, build_label.as_deref());
    let retention = crate::app_settings::log_retention();
    let header = ArchiveHeader {
        created: Local::now(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        build_label: crate::incident_report::clean_build_label(build_label.as_deref()),
        full_logs: crate::logging::is_logging_enabled(),
        client_verbose: crate::app_settings::get_client_verbose(),
        retention_mb: retention.max_mb,
        retention_days: retention.keep_days,
    };

    let written = tauri::async_runtime::spawn_blocking(move || {
        let redaction = crate::incident_report::ArchiveRedaction::gather(ru);
        let (logs, missing) = collect_logs(&crate::logging::logs_dir(), &redaction);
        let mut parts = Vec::with_capacity(logs.len() + 1);
        let report_note = match report {
            Ok(result) => {
                parts.push(ArchivePart {
                    path: "report.txt".to_string(),
                    text: result.text,
                });
                None
            }
            // A code only: the report's refusal names no path and no address.
            Err(code) => Some(code),
        };
        parts.extend(logs);
        let readme = contents_text(&header, &parts, &missing, report_note.as_deref());

        let canonical = crate::commands::config::validate_save_destination(&destination)?;
        let file = crate::commands::config::open_export_destination(&canonical)?;
        file.set_len(0)
            .map_err(|_| "LOG_ARCHIVE_WRITE_FAILED".to_string())?;
        match write_archive(file, &readme, &parts).and_then(|file| Ok(file.sync_all()?)) {
            Ok(()) => Ok(parts.len()),
            Err(_) => {
                let _ = std::fs::remove_file(&canonical);
                Err("LOG_ARCHIVE_WRITE_FAILED".to_string())
            }
        }
    })
    .await
    .map_err(|_| "LOG_ARCHIVE_WRITE_FAILED".to_string())?;

    match written {
        Ok(files) => {
            crate::logging::log_app("INFO", &format!("Log archive saved, {files} files"));
            Ok(())
        }
        Err(code) => {
            crate::logging::log_app("WARN", "Log archive not saved");
            Err(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::io::Read;

    fn temp_logs() -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tt-archive-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join(crate::logging::CORE_KEPT_DIR)).unwrap();
        dir
    }

    fn header() -> ArchiveHeader {
        ArchiveHeader {
            created: Local::now(),
            version: "3.2.0".to_string(),
            build_label: Some("m8ty5f".to_string()),
            full_logs: true,
            client_verbose: true,
            retention_mb: 5,
            retention_days: 30,
        }
    }

    /// The whitelisted logs and the kept excerpts go in; the session marker and strangers stay out.
    #[test]
    fn collects_the_whitelisted_logs_and_the_kept_excerpts() {
        let dir = temp_logs();
        std::fs::write(dir.join("app.log"), "[2026-11-14 10:00:00] [INFO] a\n").unwrap();
        std::fs::write(dir.join("sidecar.log"), "[2026-11-14 10:00:01] core\n").unwrap();
        std::fs::write(dir.join("drops.log"), "{\"id\":\"x\"}\n").unwrap();
        std::fs::write(dir.join("session.marker"), "1").unwrap();
        std::fs::write(dir.join("notes.txt"), "private").unwrap();
        let kept = dir.join(crate::logging::CORE_KEPT_DIR);
        std::fs::write(
            kept.join("20261114-100000-000-drop.log"),
            "[2026-11-14 10:00:00] x\n",
        )
        .unwrap();
        std::fs::write(kept.join("other.bin"), "x").unwrap();

        let (parts, missing) = collect_logs(
            &dir,
            &crate::incident_report::ArchiveRedaction::plain(vec![]),
        );
        let paths: Vec<_> = parts.iter().map(|part| part.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "logs/app.log",
                "logs/sidecar.log",
                "logs/drops.log",
                "logs/core-kept/20261114-100000-000-drop.log",
            ]
        );
        assert!(missing.contains(&"app.log.1".to_string()));
        assert!(missing.contains(&"system.txt".to_string()));
        assert!(!paths
            .iter()
            .any(|path| path.contains("marker") || path.contains("notes")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Addresses, profile paths and account names are masked in every file, as in the report.
    #[test]
    fn masks_addresses_paths_and_account_names() {
        let dir = temp_logs();
        std::fs::write(
            dir.join("sidecar.log"),
            "[2026-11-14 10:00:00] Using endpoint: [2001:db8::7]:443 via 203.0.113.9\n\
             [2026-11-14 10:00:01] config C:\\Users\\Alice\\AppData\\x.toml by PC\\alice\n",
        )
        .unwrap();
        let redaction = crate::incident_report::ArchiveRedaction::plain(vec![
            "PC\\alice".to_string(),
            "alice".to_string(),
        ]);
        let (parts, _) = collect_logs(&dir, &redaction);
        let text = &parts[0].text;
        for secret in ["2001:db8::7", "203.0.113.9", "Alice", "alice"] {
            assert!(!text.contains(secret), "{secret} left in {text}");
        }
        // The stamps and the shape a diagnosis reads stay.
        assert!(
            text.contains("[2026-11-14 10:00:00] Using endpoint: [***]"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The contents page names each file with its time span and says what was not there.
    #[test]
    fn the_contents_page_lists_files_spans_and_absences() {
        let parts = vec![
            ArchivePart {
                path: "report.txt".to_string(),
                text: "report".to_string(),
            },
            ArchivePart {
                path: "logs/app.log".to_string(),
                text: "[2026-11-14 10:00:00] a\n[2026-11-14 10:05:00] b\n".to_string(),
            },
        ];
        let text = contents_text(&header(), &parts, &["sidecar.log.1".to_string()], None);
        assert!(text.contains("Version: 3.2.0-m8ty5f"), "{text}");
        assert!(
            text.contains("Full logs: on. Client verbose log: on."),
            "{text}"
        );
        assert!(
            text.contains(
                "logs/app.log  48 bytes, 2026-11-14 10:00:00 .. 2026-11-14 10:05:00  app log"
            ),
            "{text}"
        );
        assert!(
            text.contains("report.txt  6 bytes  incident report"),
            "{text}"
        );
        assert!(text.contains("Not present: sidecar.log.1"), "{text}");
    }

    /// activity.log and the drop journal write their times in other ways than app.log.
    #[test]
    fn every_log_has_a_span_and_the_report_has_none() {
        let at = |hour: u32| {
            Local
                .with_ymd_and_hms(2026, 11, 14, hour, 0, 0)
                .earliest()
                .unwrap()
        };
        let activity = |hour| {
            format!(
                "[{}] [USER] tab.switch\n",
                at(hour).format("%Y-%m-%dT%H:%M:%S%.3f%z")
            )
        };
        let drop = |hour| format!("{{\"id\":\"x\",\"at\":\"{}\"}}\n", at(hour).to_rfc3339());
        let part = |path: &str, text: String| ArchivePart {
            path: path.to_string(),
            text,
        };
        let parts = [
            part("report.txt", "[2026-11-14 10:00:00] a\n".to_string()),
            part("logs/activity.log", activity(10) + &activity(11)),
            part("logs/drops.log", drop(10) + &drop(11)),
        ];
        let text = contents_text(&header(), &parts, &[], None);
        let span = "bytes, 2026-11-14 10:00:00 .. 2026-11-14 11:00:00";
        assert_eq!(text.matches(span).count(), 2, "{text}");
        assert!(text.contains("report.txt  24 bytes  incident"), "{text}");
    }

    /// A report that could not be built is a line on the contents page, not a failed archive.
    #[test]
    fn a_missing_report_is_named_on_the_contents_page() {
        let text = contents_text(&header(), &[], &[], Some("CONFIG_NOT_FOUND"));
        assert!(
            text.contains("report.txt  not written: CONFIG_NOT_FOUND"),
            "{text}"
        );
    }

    /// The ZIP opens, holds README.txt first and every part byte for byte.
    #[test]
    fn the_archive_holds_the_readme_and_every_part() {
        let parts = vec![
            ArchivePart {
                path: "report.txt".to_string(),
                text: "отчёт".to_string(),
            },
            ArchivePart {
                path: "logs/app.log".to_string(),
                text: "[2026-11-14 10:00:00] a\n".to_string(),
            },
        ];
        let bytes = write_archive(std::io::Cursor::new(Vec::new()), "readme", &parts)
            .unwrap()
            .into_inner();
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        assert_eq!(zip.by_index(0).unwrap().name().unwrap(), "README.txt");
        for part in &parts {
            let mut text = String::new();
            zip.by_name(&part.path)
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            assert_eq!(text, part.text);
        }
        assert_eq!(zip.len(), 3);
    }
}
