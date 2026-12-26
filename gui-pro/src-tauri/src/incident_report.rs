//! «Отчёт о сбое»: one redacted text that explains a drop (37.1 D-09, D-21, D-22, D-24, E-06, E-08,
//! E-09).
//!
//! Why this is Rust: the webview is not trusted with raw logs, so the text is collected, redacted and
//! assembled here and the window only saves what it gets back (the dialog is 37.1-14).
//!
//! Shape: a collect phase reads the journals and the settings, then one pure assembler
//! (`assemble_report`) builds the text. Every free-text piece (a log line, a journal line, a server
//! name, a drop summary) goes through the same redaction inside the assembler, so a piece that
//! skipped it at collection time still cannot reach the output (E-08, D-29).
//!
//! What is deliberately NOT used: `diagnostics::collect_system_info` and `data_root_report` print the
//! account name, the data-root path and raw adapter output. Settings here are a whitelist of
//! booleans, counts and enums.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use chrono::{
    DateTime, Duration as ChronoDuration, FixedOffset, Local, NaiveDateTime, TimeZone, Utc,
};
use serde::{Deserialize, Serialize};
use toml_edit::DocumentMut;

use crate::drop_journal::{DropEntry, ProtocolInUse};
use crate::session_override::{Http2Reason, ProfileProtocol};
use labels::LabelSeeds;

mod labels;

/// Longest server name the report prints.
const NAME_MAX_CHARS: usize = 64;
/// Longest build label the header prints.
const BUILD_LABEL_MAX_CHARS: usize = 12;
/// Longest drop id the request may carry. Real ids are 32 hex digits.
const DROP_ID_MAX_CHARS: usize = 40;

/// The drop id is not in the journal (any more).
pub(crate) const ERR_REPORT_DROP_UNKNOWN: &str = "REPORT_DROP_UNKNOWN";
/// The request carries a field that is not a plain id.
pub(crate) const ERR_REPORT_BAD_REQUEST: &str = "REPORT_BAD_REQUEST";

/// What the report covers: one drop with 15 minutes around it, or a ready period.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum ReportPeriod {
    #[serde(rename_all = "camelCase")]
    Drop {
        drop_id: String,
    },
    LastHour,
    Last6h,
    Last24h,
}

/// The dialog's request.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReportRequest {
    pub period: ReportPeriod,
    pub include_server_journal: bool,
    pub build_label: Option<String>,
}

/// The finished report and what the dialog needs to save it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReportResult {
    pub text: String,
    /// True when the full logs are off, so the dialog can offer the switch (D-24).
    pub full_logs_off: bool,
    pub file_name: String,
}

/// Settings of the app that matter for connectivity. A whitelist: nothing here is free text.
#[derive(Debug, Clone, Default)]
pub(crate) struct GlobalSettings {
    pub client_verbose: bool,
    /// Names that only the router knows are not found while it is on.
    pub dns_inside: bool,
    pub retention_mb: u32,
    pub retention_days: u32,
    pub failover_enabled: bool,
    pub failover_participants: usize,
}

/// Settings of one involved server. The name is the only typed text.
#[derive(Debug, Clone, Default)]
pub(crate) struct ServerSettings {
    pub name: String,
    /// False when the profile could not be read; the rest is then not printed.
    pub readable: bool,
    /// The live session runs on this server, so the session values below exist.
    pub live: bool,
    pub profile_protocol: Option<ProtocolInUse>,
    pub protocol_in_use: Option<ProtocolInUse>,
    pub http2_reason: Http2Reason,
    pub killswitch_profile: bool,
    pub killswitch_session: Option<bool>,
    pub lan_profile: bool,
    pub lan_session: Option<bool>,
    pub ipv6_routed: bool,
    pub dns_servers: usize,
}

/// Log lines of the period, as read (not redacted yet).
#[derive(Debug, Clone, Default)]
pub(crate) struct LogLines {
    pub lines: Vec<String>,
    /// The time ranges the lines really cover, oldest first (DIAG-03).
    pub shown: Vec<(NaiveDateTime, NaiveDateTime)>,
    /// Every stretch of lines left out, so no cut is silent (DIAG-03, T-37.2-26).
    pub cuts: Vec<LineCut>,
    /// Moments whose own window did not fit: where it starts and how many lines it had.
    pub left_out: Vec<(NaiveDateTime, usize)>,
    /// A period without moments keeps its newest lines; the number says how many.
    pub newest: Option<usize>,
    /// Moments with no line in this log for their own time, because the log starts later: the
    /// older lines were rotated away.
    pub rotated_away: Vec<NaiveDateTime>,
    /// Moments with no line of their own although the log reaches back past them: it was quiet.
    pub quiet: Vec<NaiveDateTime>,
}

/// One drop-journal line in plain words, with its time.
#[derive(Debug, Clone)]
pub(crate) struct DropLine {
    pub at: DateTime<FixedOffset>,
    pub text: String,
}

/// Which server a journal section belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SectionLabel {
    Server(String),
    ChainExit,
}

/// What reading one server's journal gave. Failures carry no text: the line the report prints is
/// fixed, so an error message (a host, a user name) can never reach the file (D-29).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServerOutcome {
    Journal {
        text: String,
        skew_secs: Option<i64>,
        skew_note: bool,
        /// Stretches of a moment window the read cap cut away: the 4 MB cap keeps the newest lines,
        /// so each pair is the lead-in of one window, from the window's start to its first kept
        /// line (LS-01, L-16). PC wall time.
        unread: Vec<(NaiveDateTime, NaiveDateTime)>,
    },
    NoAccess,
    ConnectFailed,
    /// R2-03: connected, but `sudo` or `journalctl` refused the read.
    ReadFailed,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerSection {
    pub label: SectionLabel,
    pub outcome: ServerOutcome,
}

/// The «Server journal» part of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServerJournalPart {
    /// No journal is in the report; the reason is printed (L-17).
    NotRequested(JournalMissing),
    Sections(Vec<ServerSection>),
}

/// Why a report holds no server journal (L-17).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JournalMissing {
    /// The dialog's box was unticked.
    Unticked,
    /// The involved servers have no saved SSH access.
    NoSshAccess,
    /// The period involves no server.
    NoServer,
    /// The log archive is made on this PC alone.
    Archive,
}

/// The reason a report has no server journal, from what the period involves: whether the box was
/// ticked, how many servers it names and how many of them have saved SSH access (L-17). A ticked
/// box with some access reads the journal, so nothing is missing and this is not asked then.
pub(crate) fn journal_missing_reason(
    requested: bool,
    involved: usize,
    with_ssh: usize,
) -> JournalMissing {
    if involved == 0 {
        JournalMissing::NoServer
    } else if with_ssh == 0 {
        JournalMissing::NoSshAccess
    } else {
        debug_assert!(!requested, "a ticked box with access reads the journal");
        JournalMissing::Unticked
    }
}

/// Everything the assembler needs, already collected. Pure data: the assembler reads no file and no
/// clock.
#[derive(Debug, Clone)]
pub(crate) struct ReportInput {
    pub created: DateTime<FixedOffset>,
    pub start: DateTime<FixedOffset>,
    pub end: DateTime<FixedOffset>,
    /// The PC's offset at a local wall time; a function so a period that crosses a clock change
    /// still labels each line right.
    pub offset_at: fn(NaiveDateTime) -> FixedOffset,
    pub version: String,
    pub build_label: Option<String>,
    pub full_logs: bool,
    pub settings: GlobalSettings,
    pub servers: Vec<ServerSettings>,
    pub drops: Vec<DropLine>,
    /// A drop that is not over: the journal gets it only when it ends.
    pub down_since: Option<DateTime<FixedOffset>>,
    pub server_journal: ServerJournalPart,
    /// The drops and near-drops of the period on the log time line. The server journal is cut
    /// around them like the logs (DIAG-03).
    pub moments: Vec<Moment>,
    pub app_log: LogLines,
    pub core_log: LogLines,
    /// The Windows account spellings to mask (SR-02): `DOMAIN\name` and the bare name. Read by the
    /// collector from the process token, so the assembler itself still reads nothing.
    pub account_names: Vec<String>,
    /// The host names and addresses the final pass replaces by labels (D-07, D-08).
    pub labels: LabelSeeds,
}

// ── Period ──────────────────────────────────────────────────────────────────────────────────────

/// A drop id is a hex id (letters a-f, digits, `-`), at most 40 characters (SAFETY-01, T-37.1-36).
fn check_drop_id(id: &str) -> Result<(), String> {
    let plain = !id.is_empty()
        && id.len() <= DROP_ID_MAX_CHARS
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-');
    if plain {
        Ok(())
    } else {
        Err(ERR_REPORT_BAD_REQUEST.to_string())
    }
}

/// Refuse a request field that is not a plain id, before anything is read.
pub(crate) fn validate_request(request: &ReportRequest) -> Result<(), String> {
    match &request.period {
        ReportPeriod::Drop { drop_id } => check_drop_id(drop_id),
        _ => Ok(()),
    }
}

/// The build label for the header: letters and digits only, 12 at most. Anything else is dropped
/// rather than printed.
pub(crate) fn clean_build_label(label: Option<&str>) -> Option<String> {
    let label = label?;
    let plain = !label.is_empty()
        && label.chars().count() <= BUILD_LABEL_MAX_CHARS
        && label.chars().all(|c| c.is_ascii_alphanumeric());
    plain.then(|| label.to_string())
}

/// How long the tunnel was gone in an entry (a near-drop: how long its probes failed), held to
/// 24 hours so a damaged line cannot overflow a sum.
fn gone_time(entry: &DropEntry) -> ChronoDuration {
    entry
        .gone_ms
        .map(|ms| ms.min(crate::drop_journal::GONE_MAX_MS))
        .and_then(|ms| i64::try_from(ms).ok())
        .map_or(ChronoDuration::zero(), ChronoDuration::milliseconds)
}

/// The moment a journal entry marks on the log's time line: from its first symptom (`at`) to the
/// end of the gone time (DET-02: drops and near-drops alike).
fn moment_of(entry: &DropEntry) -> Option<Moment> {
    let at = DateTime::parse_from_rfc3339(&entry.at)
        .ok()?
        .with_timezone(&Local)
        .naive_local();
    Some(Moment {
        start: at,
        end: at + gone_time(entry),
    })
}

/// The moments app.log says that a connection did not come about. A session that never started is no
/// drop, so the journal has no entry for it, and the report used to leave these minutes out.
fn failed_connects(app_log: &str, period: (NaiveDateTime, NaiveDateTime)) -> Vec<Moment> {
    app_log
        .lines()
        .filter(|line| line.contains(crate::sidecar::NOT_CONNECTED_TAG))
        .filter_map(|line| split_log_stamp(line).map(|(stamp, _)| stamp))
        .filter(|stamp| (period.0..=period.1).contains(stamp))
        .map(|stamp| Moment {
            start: stamp,
            end: stamp,
        })
        .collect()
}

/// The span a period covers. `drops` is the journal in any order; it is read only for a drop period.
pub(crate) fn resolve_period(
    period: &ReportPeriod,
    now: DateTime<Local>,
    drops: &[DropEntry],
) -> Result<(DateTime<Local>, DateTime<Local>), String> {
    match period {
        ReportPeriod::LastHour => Ok((now - ChronoDuration::hours(1), now)),
        ReportPeriod::Last6h => Ok((now - ChronoDuration::hours(6), now)),
        ReportPeriod::Last24h => Ok((now - ChronoDuration::hours(24), now)),
        ReportPeriod::Drop { drop_id } => {
            check_drop_id(drop_id)?;
            let unknown = || ERR_REPORT_DROP_UNKNOWN.to_string();
            let entry = drops
                .iter()
                .find(|entry| entry.id == *drop_id)
                .ok_or_else(unknown)?;
            // L-19, LS-10: the drop's period has one source, shared with the server panel.
            let (start, end) =
                crate::drop_journal::drop_period(&entry.at, entry.gone_ms).ok_or_else(unknown)?;
            Ok((start.with_timezone(&Local), end.with_timezone(&Local)))
        }
    }
}

// ── Log reading ─────────────────────────────────────────────────────────────────────────────────

/// `[2026-10-27 10:00:00] rest` → the local time and the text after the closing bracket. The writer
/// (`logging::format_stamp`) stamps local time without an offset.
fn split_log_stamp(line: &str) -> Option<(NaiveDateTime, &str)> {
    let (stamp, after) = line.strip_prefix('[')?.split_once(']')?;
    let time = NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d %H:%M:%S").ok()?;
    Some((time, after))
}

/// `<log>.1` then `<log>`, oldest first, so a period that spans a rotation reads in order.
fn read_log_with_backup(path: &Path) -> String {
    let mut backup = path.as_os_str().to_owned();
    backup.push(".1");
    let mut text = String::new();
    for file in [PathBuf::from(backup), path.to_path_buf()] {
        if let Ok(bytes) = std::fs::read(&file) {
            text.push_str(&String::from_utf8_lossy(&bytes));
            if !text.ends_with('\n') {
                text.push('\n');
            }
        }
    }
    text
}

// ── Moment budget planner ───────────────────────────────────────────────────────────────────────

/// A drop or near-drop on the time line: from its first symptom to the end of the gone time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Moment {
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
}

/// A stretch of log lines the report leaves out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LineCut {
    pub lines: usize,
    pub from: NaiveDateTime,
    pub to: NaiveDateTime,
    /// Set when the cut sits inside the own window of the drop that starts at this time.
    pub inside_moment: Option<NaiveDateTime>,
}

/// What `cut_around_moments` kept of one log and what it left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SectionCut {
    pub lines: Vec<String>,
    pub shown: Vec<(NaiveDateTime, NaiveDateTime)>,
    pub cuts: Vec<LineCut>,
    pub left_out: Vec<(NaiveDateTime, usize)>,
    pub newest: Option<usize>,
    pub empty: Vec<NaiveDateTime>,
}

/// Line budget of the app log section.
pub(crate) const REPORT_BUDGET_APP_LINES: usize = 700;
/// Line budget of the core log section.
pub(crate) const REPORT_BUDGET_CORE_LINES: usize = 500;
/// Line budget of one server journal section.
pub(crate) const REPORT_BUDGET_JOURNAL_LINES: usize = 200;
/// App log minutes before the first symptom and after the end of a moment.
pub(crate) const APP_LEAD: ChronoDuration = ChronoDuration::minutes(5);
pub(crate) const APP_TAIL: ChronoDuration = ChronoDuration::minutes(3);
/// The report's line-budgeted view of the core log (DIAG-03). The kept excerpt it reads from reaches
/// back up to `logging::CORE_RING_MAX_AGE`, 3 minutes (DIAG-01), and stays in logs/core-kept whole.
pub(crate) const CORE_LEAD: ChronoDuration = ChronoDuration::seconds(60);
pub(crate) const CORE_TAIL: ChronoDuration = ChronoDuration::seconds(20);

impl From<SectionCut> for LogLines {
    fn from(cut: SectionCut) -> Self {
        LogLines {
            lines: cut.lines,
            shown: cut.shown,
            cuts: cut.cuts,
            left_out: cut.left_out,
            newest: cut.newest,
            ..LogLines::default()
        }
    }
}

/// How many equal steps a lead and a tail shrink in: step `k` keeps `k / SCALE_STEPS` of each.
const SCALE_STEPS: i32 = 20;

/// The lines of `text` whose stamp is inside `[start, end]`, each with its stamp. An unstamped line
/// (a continuation of a multi-line entry) takes the stamp of the entry it follows and stays with it.
fn period_lines(
    text: &str,
    start: NaiveDateTime,
    end: NaiveDateTime,
) -> Vec<(NaiveDateTime, &str)> {
    let mut kept = Vec::new();
    let mut entry: Option<NaiveDateTime> = None;
    for line in text.lines() {
        if let Some((stamp, _)) = split_log_stamp(line) {
            entry = (stamp >= start && stamp <= end).then_some(stamp);
        }
        if let Some(stamp) = entry {
            kept.push((stamp, line));
        }
    }
    kept
}

/// Finds the lines of a time window. Stamps of a log are not strictly ordered (two threads write
/// within the same second), so the look-up runs on the running maximum from the front and the
/// running minimum from the back, both of which are ordered.
struct StampIndex {
    max_from_front: Vec<NaiveDateTime>,
    min_from_back: Vec<NaiveDateTime>,
}

impl StampIndex {
    fn new(lines: &[(NaiveDateTime, &str)]) -> Self {
        let mut max_from_front: Vec<NaiveDateTime> = Vec::with_capacity(lines.len());
        for (stamp, _) in lines {
            let top = max_from_front
                .last()
                .map_or(*stamp, |top| (*top).max(*stamp));
            max_from_front.push(top);
        }
        let mut min_from_back: Vec<NaiveDateTime> = Vec::with_capacity(lines.len());
        for (stamp, _) in lines.iter().rev() {
            let low = min_from_back
                .last()
                .map_or(*stamp, |low| (*low).min(*stamp));
            min_from_back.push(low);
        }
        min_from_back.reverse();
        StampIndex {
            max_from_front,
            min_from_back,
        }
    }

    /// The line indexes from the first line stamped `from` or later to the last line stamped `to`
    /// or earlier; empty when there is none.
    fn range(&self, from: NaiveDateTime, to: NaiveDateTime) -> Range<usize> {
        let first = self.max_from_front.partition_point(|top| *top < from);
        let end = self.min_from_back.partition_point(|low| *low <= to);
        if first < end {
            first..end
        } else {
            0..0
        }
    }
}

/// Sorts the ranges and joins those that overlap or touch; empty ones go.
fn merge_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.retain(|range| !range.is_empty());
    ranges.sort_by_key(|range| (range.start, range.end));
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// One reserved drop (overlapping moments already merged): its own window and where it sits.
struct Reserved {
    window: (NaiveDateTime, NaiveDateTime),
}

/// The lines a log section shows around the moments of a period, within `budget` lines (DIAG-03,
/// L-15, L-16). The cut is made around the moments and never from the end of the period:
///
/// 1. Each moment's own window `[first symptom, end]`, clipped to the period, is reserved first,
///    newest moment first, overlapping windows merged. The reservation stops at the first window
///    that does not fit the budget left; that one and every older one are left out whole and named
///    in `left_out` with their line count. When the newest window alone is larger than the whole
///    budget, its first and last lines (half the budget each) are kept and the inner cut is
///    recorded with the drop it sits in.
/// 2. The budget left after the reservation goes to the lead before and the tail after each
///    reserved window. Lead and tail shrink together in equal steps (of `SCALE_STEPS`) until all
///    fit; any leftover then goes to the newest moment first. A lead or tail only adds lines
///    around a window, so a reserved window is never cut by it.
/// 3. Every stretch left out, before, between and after the shown ranges, is recorded in `cuts`.
///
/// A log that fits the budget is shown whole. A period without moments keeps its newest lines and
/// says so in `newest`. `empty` lists the moments with no line of their own in this log.
pub(crate) fn cut_around_moments(
    text: &str,
    period: (NaiveDateTime, NaiveDateTime),
    moments: &[Moment],
    lead: ChronoDuration,
    tail: ChronoDuration,
    budget: usize,
) -> SectionCut {
    cut_stamped_lines(
        period_lines(text, period.0, period.1),
        period,
        moments,
        lead,
        tail,
        budget,
    )
}

/// The planner behind `cut_around_moments`, for lines whose stamps the caller already read: a log
/// uses `[stamp]` lines, a server journal its own stamp shape (DIAG-03).
fn cut_stamped_lines(
    lines: Vec<(NaiveDateTime, &str)>,
    period: (NaiveDateTime, NaiveDateTime),
    moments: &[Moment],
    lead: ChronoDuration,
    tail: ChronoDuration,
    budget: usize,
) -> SectionCut {
    let index = StampIndex::new(&lines);
    let mut cut = SectionCut::default();

    // The moments' own windows clipped to the period, then merged where they overlap.
    let mut windows: Vec<(NaiveDateTime, NaiveDateTime)> = Vec::new();
    for moment in moments {
        let start = moment.start.max(period.0);
        let end = moment.end.max(moment.start).min(period.1);
        if start > end {
            continue;
        }
        if index.range(start, end).is_empty() {
            cut.empty.push(moment.start);
        }
        windows.push((start, end));
    }
    cut.empty.sort();
    windows.sort();
    let mut groups: Vec<(NaiveDateTime, NaiveDateTime)> = Vec::new();
    for (start, end) in windows {
        match groups.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => groups.push((start, end)),
        }
    }

    let total = lines.len();
    let mut inner_gap: Option<(Range<usize>, NaiveDateTime)> = None;
    let mut ranges: Vec<Range<usize>> = if total <= budget {
        std::iter::once(0..total).collect()
    } else if groups.is_empty() {
        cut.newest = Some(budget);
        std::iter::once(total - budget..total).collect()
    } else {
        // Step 1: reserve the own windows, newest first.
        let mut reserved: Vec<Reserved> = Vec::new();
        let mut owns: Vec<Range<usize>> = Vec::new();
        let mut used = 0usize;
        let mut stopped = false;
        let mut forced: Option<Vec<Range<usize>>> = None;
        for &(start, end) in groups.iter().rev() {
            let own = index.range(start, end);
            let count = own.len();
            if count == 0 {
                // Nothing of its own to place; its lead and tail may still show lines.
                if !stopped {
                    reserved.push(Reserved {
                        window: (start, end),
                    });
                }
                continue;
            }
            if stopped || count > budget - used {
                if used == 0 && count > budget && !stopped {
                    // The newest drop alone is larger than the whole budget: keep its start and its
                    // end, half the budget each, and name the inner cut.
                    let head = budget / 2;
                    let foot = budget - head;
                    forced = Some(vec![own.start..own.start + head, own.end - foot..own.end]);
                    inner_gap = Some((own.start + head..own.end - foot, start));
                } else {
                    cut.left_out.push((start, count));
                }
                stopped = true;
                continue;
            }
            used += count;
            owns.push(own);
            reserved.push(Reserved {
                window: (start, end),
            });
        }
        cut.left_out.sort();

        if let Some(forced) = forced {
            // The reservation took the whole budget; nothing is left for a lead or a tail.
            forced
        } else {
            // Step 2: lead and tail of every reserved window, shrunk together to fit.
            let scaled = |step: i32| -> (ChronoDuration, ChronoDuration) {
                (lead * step / SCALE_STEPS, tail * step / SCALE_STEPS)
            };
            let ranges_at = |steps: &[i32]| -> Vec<Range<usize>> {
                let mut ranges = owns.clone();
                for (item, step) in reserved.iter().zip(steps) {
                    let (before, after) = scaled(*step);
                    ranges.push(index.range(item.window.0 - before, item.window.1 + after));
                }
                merge_ranges(ranges)
            };
            let size_at =
                |steps: &[i32]| -> usize { ranges_at(steps).iter().map(|range| range.len()).sum() };
            let all = reserved.len();
            let even = (0..=SCALE_STEPS)
                .rev()
                .find(|step| size_at(&vec![*step; all]) <= budget)
                .unwrap_or(0);
            let mut steps = vec![even; all];
            // The newest moment (first in `reserved`) takes any leftover first.
            for which in 0..all {
                for step in (even + 1..=SCALE_STEPS).rev() {
                    let mut trial = steps.clone();
                    trial[which] = step;
                    if size_at(&trial) <= budget {
                        steps = trial;
                        break;
                    }
                }
            }
            ranges_at(&steps)
        }
    };

    ranges.retain(|range| !range.is_empty());

    // Step 3: the lines of the shown ranges, and every stretch between them as a cut.
    for range in &ranges {
        cut.lines.extend(
            lines[range.clone()]
                .iter()
                .map(|(_, line)| line.to_string()),
        );
        cut.shown
            .push((lines[range.start].0, lines[range.end - 1].0));
    }
    if cut.newest.is_none() {
        let mut at = 0;
        for range in ranges.iter().chain(std::iter::once(&(total..total))) {
            if range.start > at {
                let gap = at..range.start;
                let inside_moment = inner_gap
                    .as_ref()
                    .filter(|(inner, _)| *inner == gap)
                    .map(|(_, moment)| *moment);
                cut.cuts.push(LineCut {
                    lines: gap.len(),
                    from: lines[gap.start].0,
                    to: lines[gap.end - 1].0,
                    inside_moment,
                });
            }
            at = at.max(range.end);
        }
    }
    cut
}

/// The time range in a kept excerpt's header line, `[core-kept] <from> .. <to>, kind <kind>`
/// (`logging::excerpt_text`). `None` for any other first line, such as the «no core lines» header
/// or a damaged one.
fn excerpt_range(header: &str) -> Option<(NaiveDateTime, NaiveDateTime)> {
    let range = header.strip_prefix("[core-kept] ")?;
    let (from, rest) = range.split_once(" .. ")?;
    let to = rest.split(',').next()?;
    let parse = |text: &str| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").ok();
    Some((parse(from)?, parse(to)?))
}

/// The lines of one source of core text that lie in `[from, to]` and were not met in an earlier
/// source, grouped into entries (a stamped line with its unstamped continuations). A line is
/// matched against `seen` as a multiset, so a line that really occurs twice inside one log stays
/// twice, while the same event in a kept excerpt and in the rotated log counts once.
fn new_core_entries(
    text: &str,
    from: NaiveDateTime,
    to: NaiveDateTime,
    seen: &mut HashMap<String, usize>,
) -> Vec<(NaiveDateTime, Vec<String>)> {
    let mut entries: Vec<(NaiveDateTime, Vec<String>)> = Vec::new();
    let mut here: HashMap<&str, usize> = HashMap::new();
    let mut keeping = false;
    for line in text.lines() {
        if let Some((stamp, _)) = split_log_stamp(line) {
            keeping = false;
            if stamp < from || stamp > to {
                continue;
            }
            let times = here.entry(line).or_insert(0);
            *times += 1;
            if *times > seen.get(line).copied().unwrap_or(0) {
                keeping = true;
                entries.push((stamp, vec![line.to_string()]));
            }
        } else if keeping {
            if let Some((_, lines)) = entries.last_mut() {
                lines.push(line.to_string());
            }
        }
    }
    // A line a later source repeats stays known: two excerpts and the log can hold the same minute.
    for (line, times) in here {
        let known = seen.entry(line.to_string()).or_insert(0);
        *known = times.max(*known);
    }
    entries
}

/// The core text of `[from, to]`: the kept excerpts of failed cores that overlap it, then
/// `sidecar.log.1` and `sidecar.log`, each line once, in time order (DIAG-01, L-11, Pitfall 6). The
/// core's shutdown rotates its log away, so the failed core's last minutes live in the excerpt; the
/// rotated log repeats them, and the repeats are dropped. An excerpt with a damaged header is
/// skipped. Lines are not redacted here: they take the same pass as every core line.
///
/// The second value is the oldest core line on disk, whatever the period: the stamps of every kept
/// excerpt (also those outside the period) and of the log with its backup (WR-02). `None` when no
/// core line exists at all.
fn read_core_log_for(
    logs: &Path,
    from: NaiveDateTime,
    to: NaiveDateTime,
) -> (String, Option<NaiveDateTime>) {
    let oldest_in = |text: &str| {
        text.lines()
            .filter_map(|line| split_log_stamp(line).map(|(stamp, _)| stamp))
            .min()
    };
    let mut oldest: Option<NaiveDateTime> = None;
    let mut note_oldest = |found: Option<NaiveDateTime>| {
        oldest = match (oldest, found) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    };
    let mut excerpts: Vec<(NaiveDateTime, String)> = Vec::new();
    if let Ok(dir) = std::fs::read_dir(logs.join(crate::logging::CORE_KEPT_DIR)) {
        for entry in dir.flatten() {
            let Ok(bytes) = std::fs::read(entry.path()) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let Some((first, last)) = text.lines().next().and_then(excerpt_range) else {
                continue;
            };
            note_oldest(oldest_in(&text));
            if first <= to && last >= from {
                excerpts.push((first, text));
            }
        }
    }
    excerpts.sort();

    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut entries: Vec<(NaiveDateTime, Vec<String>)> = Vec::new();
    for (_, text) in &excerpts {
        entries.extend(new_core_entries(text, from, to, &mut seen));
    }
    let log = read_log_with_backup(&logs.join("sidecar.log"));
    note_oldest(oldest_in(&log));
    entries.extend(new_core_entries(&log, from, to, &mut seen));
    // Stable: on the same second the excerpt's entry stays ahead of the log's.
    entries.sort_by_key(|(stamp, _)| *stamp);

    let mut text = String::new();
    for (_, lines) in entries {
        for line in lines {
            text.push_str(&line);
            text.push('\n');
        }
    }
    (text, oldest)
}

/// A log of the period, cut around its drops and around the connections that did not come about.
/// Where there is no room for both the drops come first. In a period without a drop the newest lines
/// keep half of the budget, so that a failed connect of the morning does not push the rest of the
/// day out.
fn cut_log(
    text: &str,
    period: (NaiveDateTime, NaiveDateTime),
    drops: &[Moment],
    failed: &[Moment],
    (lead, tail): (ChronoDuration, ChronoDuration),
    budget: usize,
) -> SectionCut {
    let mut moments = [drops, failed].concat();
    if drops.is_empty() && !failed.is_empty() {
        let lines = period_lines(text, period.0, period.1);
        let newest = lines.into_iter().nth_back(budget / 2);
        moments.extend(newest.map(|(start, _)| Moment {
            start,
            end: period.1,
        }));
    }
    let around = |moments: &[Moment]| cut_around_moments(text, period, moments, lead, tail, budget);
    let mut cut = around(&moments);
    let is_whole = cut.left_out.is_empty() && cut.cuts.iter().all(|c| c.inside_moment.is_none());
    if !drops.is_empty() && !is_whole {
        return around(drops);
    }
    // What the report says about lines that are missing is about drops.
    cut.left_out.clear();
    cut.cuts.iter_mut().for_each(|c| c.inside_moment = None);
    cut.empty
        .retain(|start| drops.iter().any(|drop| drop.start == *start));
    cut
}

/// The core log section of a period: `read_core_log_for` cut by `cut_log`. A drop with no line of
/// its own is «rotated away» only when the oldest core line on disk, in or out of the period, is
/// later than its start (or there is no line at all); when the log reaches back past it, the core
/// was only quiet (WR-02).
fn core_section(
    logs: &Path,
    period: (NaiveDateTime, NaiveDateTime),
    drops: &[Moment],
    failed: &[Moment],
) -> LogLines {
    let (text, oldest) = read_core_log_for(logs, period.0, period.1);
    let cut = cut_log(
        &text,
        period,
        drops,
        failed,
        (CORE_LEAD, CORE_TAIL),
        REPORT_BUDGET_CORE_LINES,
    );
    let (rotated_away, quiet): (Vec<NaiveDateTime>, Vec<NaiveDateTime>) = cut
        .empty
        .iter()
        .copied()
        .partition(|start| oldest.is_none_or(|oldest| oldest > *start));
    LogLines {
        rotated_away,
        quiet,
        ..cut.into()
    }
}

// ── Redaction ───────────────────────────────────────────────────────────────────────────────────

/// What follows a time stamp: credentials, then the user's addresses (IPv4 and IPv6), then ids.
fn mask_rest(text: &str) -> String {
    crate::logging::mask_ip_addresses_for_report(&mask_user_paths(text))
}

/// Where an account segment ends: at a path separator or a quote when one is close by (a name may
/// hold spaces: `C:\Users\Alice Smith\AppData`). With none close by, a Windows profile name may
/// still hold spaces (`C:\Users\Bob Roe: access denied`), so its mask runs to the next colon or
/// the end of the line; any other bare name inside prose (`in /home/alice, retrying`) ends at the
/// first white space. Privacy first: the prose after a bare name may go with it.
fn user_segment_end(text: &str, start: usize, windows_marker: bool) -> usize {
    let rest = &text[start..];
    let separated = rest.find(['\\', '/', '"', '\'', '<', '>', '|', '\r', '\n']);
    if let Some(at) = separated {
        if rest[..at].chars().count() <= NAME_MAX_CHARS {
            return start + at;
        }
    }
    if windows_marker {
        return start + rest.find([':', '\r', '\n']).unwrap_or(rest.len());
    }
    start + rest.find(char::is_whitespace).unwrap_or(rest.len())
}

/// Replaces the account segment of a user-profile path (`\Users\<name>`, `/Users/<name>`,
/// `/home/<name>`) with `***`. Report only: app.log keeps its current output (E-08, D-29).
pub(crate) fn mask_user_paths(text: &str) -> String {
    const MARKERS: [&str; 3] = ["\\users\\", "/users/", "/home/"];
    // ASCII lowercasing keeps every byte offset, so positions found here index `text` too.
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let next = MARKERS
            .iter()
            .filter_map(|marker| {
                lower[cursor..]
                    .find(marker)
                    .map(|at| (cursor + at, marker.len(), marker.starts_with('\\')))
            })
            .min_by_key(|(at, _, _)| *at);
        let Some((at, marker_len, windows_marker)) = next else {
            break;
        };
        let mut segment_start = at + marker_len;
        // An escaped path (`C:\\Users\\Alice`) has a doubled separator after the marker.
        while text[segment_start..].starts_with(['\\', '/']) {
            segment_start += 1;
        }
        let segment_end = user_segment_end(text, segment_start, windows_marker);
        out.push_str(&text[cursor..segment_start]);
        if segment_end > segment_start {
            out.push_str("***");
        }
        cursor = segment_end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Redacts log lines as one block, so a multi-line secret (a pasted key) keeps its state, then
/// rewrites each stamp to carry the PC's offset (D-09) and masks the rest of the line. The stamp is
/// formatted here and never passed through the address mask.
fn redact_log_lines(lines: &[String], offset_at: fn(NaiveDateTime) -> FixedOffset) -> Vec<String> {
    crate::logging::sanitize(&lines.join("\n"))
        .lines()
        .map(|line| match split_log_stamp(line) {
            Some((time, after)) => format!(
                "[{} {}]{}",
                time.format("%Y-%m-%d %H:%M:%S"),
                offset_at(time),
                mask_rest(after)
            ),
            None => mask_rest(line),
        })
        .collect()
}

/// The PC's UTC offset at a local wall time. A time that does not exist (the hour skipped by a clock
/// change) takes the offset the PC has now.
pub(crate) fn pc_offset_at(time: NaiveDateTime) -> FixedOffset {
    Local
        .from_local_datetime(&time)
        .earliest()
        .map(|local| *local.offset())
        .unwrap_or_else(|| *Local::now().offset())
}

// ── Assembler ───────────────────────────────────────────────────────────────────────────────────

fn tr(ru: bool, ru_text: &'static str, en_text: &'static str) -> &'static str {
    if ru {
        ru_text
    } else {
        en_text
    }
}

fn on_off(ru: bool, on: bool) -> &'static str {
    match (ru, on) {
        (true, true) => "включено",
        (true, false) => "выключено",
        (false, true) => "on",
        (false, false) => "off",
    }
}

fn fmt_time(time: &DateTime<FixedOffset>) -> String {
    time.format("%Y-%m-%d %H:%M:%S %:z").to_string()
}

fn push_section(out: &mut Vec<String>, title: &str) {
    out.push(String::new());
    out.push(format!("== {title} =="));
}

/// `trusttunnel-report-YYYYMMDD-HHMM.txt`, in the PC's time.
fn report_file_name(created: &DateTime<FixedOffset>) -> String {
    format!("trusttunnel-report-{}.txt", created.format("%Y%m%d-%H%M"))
}

/// The assembled text with what the dialog needs next to it.
pub(crate) fn render_result(input: &ReportInput, ru: bool) -> ReportResult {
    ReportResult {
        text: assemble_report(input, ru),
        full_logs_off: !input.full_logs,
        file_name: report_file_name(&input.created),
    }
}

/// One typed or logged piece of text as a single redacted line: control characters (newlines
/// included) become spaces, then credentials and addresses are masked (T-37.1-34).
fn clean_one_line(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    mask_rest(&crate::logging::sanitize(&flat))
        .trim()
        .to_string()
}

/// A server name as the report prints it: one redacted line of at most 64 characters.
fn report_name(name: &str) -> String {
    clean_one_line(name).chars().take(NAME_MAX_CHARS).collect()
}

/// The leading `YYYY-MM-DD HH:MM:SS +HH:MM` of a server journal line (`server_journal` formats it
/// in the PC's zone), split from the text so the address mask never touches the time.
fn split_journal_stamp(line: &str) -> Option<(&str, &str)> {
    let prefix = line.get(..26)?;
    let bytes = prefix.as_bytes();
    let shaped = prefix.is_ascii()
        && bytes[19] == b' '
        && matches!(bytes[20], b'+' | b'-')
        && bytes[23] == b':'
        && NaiveDateTime::parse_from_str(&prefix[..19], "%Y-%m-%d %H:%M:%S").is_ok();
    shaped.then(|| (prefix, &line[26..]))
}

fn redact_journal_lines(text: &str) -> Vec<String> {
    crate::logging::sanitize(text)
        .lines()
        .map(|line| match split_journal_stamp(line) {
            Some((stamp, rest)) => format!("{stamp}{}", mask_rest(rest)),
            None => mask_rest(line),
        })
        .collect()
}

/// `A` as the report prints a log time: the stamp and the PC's offset at that wall time.
fn fmt_log_time(time: NaiveDateTime, offset_at: fn(NaiveDateTime) -> FixedOffset) -> String {
    format!("{} {}", time.format("%Y-%m-%d %H:%M:%S"), offset_at(time))
}

/// The note of a period without moments: only its newest lines are shown.
fn newest_note(ru: bool, lines: usize) -> String {
    if ru {
        format!("(показаны последние {lines} строк периода)")
    } else {
        format!("(the newest {lines} lines of the period are shown)")
    }
}

/// What a log section tells before its lines: the time ranges it really shows, every cut, every
/// drop left out whole and every drop whose core log was rotated away (DIAG-03, T-37.2-26). Fixed
/// text and times only, so nothing from a log line can reach it.
fn log_notes(log: &LogLines, offset_at: fn(NaiveDateTime) -> FixedOffset, ru: bool) -> Vec<String> {
    let at = |time: NaiveDateTime| fmt_log_time(time, offset_at);
    let mut notes = Vec::new();
    if let Some(lines) = log.newest {
        notes.push(newest_note(ru, lines));
    }
    for (from, to) in &log.shown {
        notes.push(if ru {
            format!("(показано: {} — {})", at(*from), at(*to))
        } else {
            format!("(shown: {} to {})", at(*from), at(*to))
        });
    }
    for cut in &log.cuts {
        let (lines, from, to) = (cut.lines, at(cut.from), at(cut.to));
        notes.push(match (cut.inside_moment, ru) {
            (Some(moment), true) => format!(
                "(внутри сбоя в {} вырезано строк: {lines}, между {from} и {to})",
                at(moment)
            ),
            (Some(moment), false) => format!(
                "({lines} lines cut inside the drop at {} between {from} and {to})",
                at(moment)
            ),
            (None, true) => format!("(вырезано строк: {lines}, между {from} и {to})"),
            (None, false) => format!("({lines} lines cut between {from} and {to})"),
        });
    }
    for (moment, lines) in &log.left_out {
        notes.push(if ru {
            format!(
                "(сбой в {} не показан, не поместилось строк: {lines})",
                at(*moment)
            )
        } else {
            format!(
                "(the drop at {} is not shown: {lines} lines did not fit the report)",
                at(*moment)
            )
        });
    }
    for moment in &log.rotated_away {
        notes.push(if ru {
            format!(
                "(сбой в {}: журнал ядра за это время уже перезаписан)",
                at(*moment)
            )
        } else {
            format!(
                "(the drop at {}: the core log for this time was already rotated away)",
                at(*moment)
            )
        });
    }
    for moment in &log.quiet {
        notes.push(if ru {
            format!(
                "(сбой в {}: ядро не писало строк в журнал за это время)",
                at(*moment)
            )
        } else {
            format!(
                "(the drop at {}: the core wrote no log lines in this window)",
                at(*moment)
            )
        });
    }
    notes
}

/// The lines of a log or journal block, or the empty note when there are none.
fn push_lines_or_empty(out: &mut Vec<String>, lines: Vec<String>, ru: bool) {
    if lines.is_empty() {
        out.push(
            tr(
                ru,
                "(за этот период строк нет)",
                "(no lines in this period)",
            )
            .to_string(),
        );
    } else {
        out.extend(lines);
    }
}

fn protocol_word(protocol: Option<ProtocolInUse>, ru: bool) -> &'static str {
    match protocol {
        Some(protocol) => crate::drop_journal::protocol_text(protocol, ru),
        None => tr(ru, "другой", "other"),
    }
}

fn http2_reason_text(reason: Http2Reason, ru: bool) -> Option<&'static str> {
    match reason {
        Http2Reason::None => None,
        Http2Reason::Fallback => Some(tr(
            ru,
            "сессия переведена на HTTP/2 после неудачи HTTP/3",
            "the session was moved to HTTP/2 after HTTP/3 failed",
        )),
        Http2Reason::CoreRecovery => Some(tr(
            ru,
            "ядро восстановилось само по HTTP/2",
            "the core recovered by itself over HTTP/2",
        )),
    }
}

/// `включено; в этой сессии: выключено`, the session part only while a session runs on the server.
fn profile_and_session(ru: bool, profile: bool, session: Option<bool>) -> String {
    match session {
        Some(session) => format!(
            "{}; {}: {}",
            on_off(ru, profile),
            tr(ru, "в этой сессии", "this session"),
            on_off(ru, session)
        ),
        None => on_off(ru, profile).to_string(),
    }
}

fn server_settings_lines(server: &ServerSettings, ru: bool) -> Vec<String> {
    let mut out = vec![format!(
        "{} «{}»:",
        tr(ru, "Сервер", "Server"),
        report_name(&server.name)
    )];
    if !server.readable {
        out.push(format!(
            "  {}",
            tr(
                ru,
                "Профиль не удалось прочитать.",
                "The profile could not be read."
            )
        ));
        return out;
    }
    out.push(format!(
        "  {}: {}",
        tr(ru, "Протокол в профиле", "Profile protocol"),
        protocol_word(server.profile_protocol, ru)
    ));
    let in_use = if server.live {
        let word = protocol_word(server.protocol_in_use, ru);
        match http2_reason_text(server.http2_reason, ru) {
            Some(reason) => format!("{word} ({reason})"),
            None => word.to_string(),
        }
    } else {
        tr(
            ru,
            "нет активной сессии на этом сервере",
            "no live session on this server",
        )
        .to_string()
    };
    out.push(format!(
        "  {}: {in_use}",
        tr(ru, "Протокол сейчас", "Protocol in use")
    ));
    out.push(format!(
        "  Kill Switch: {}",
        profile_and_session(ru, server.killswitch_profile, server.killswitch_session)
    ));
    out.push(format!(
        "  {}: {}",
        tr(ru, "Локальная сеть", "Local network"),
        profile_and_session(ru, server.lan_profile, server.lan_session)
    ));
    out.push(format!(
        "  {}: {}",
        tr(ru, "IPv6 через туннель", "IPv6 routing"),
        on_off(ru, server.ipv6_routed)
    ));
    out.push(format!(
        "  {}: {}",
        tr(ru, "DNS-серверов в профиле", "DNS servers"),
        server.dns_servers
    ));
    out
}

fn settings_lines(input: &ReportInput, ru: bool) -> Vec<String> {
    let settings = &input.settings;
    let retention = if ru {
        format!(
            "{} МБ, {} дн.",
            settings.retention_mb, settings.retention_days
        )
    } else {
        format!(
            "{} MB, {} days",
            settings.retention_mb, settings.retention_days
        )
    };
    let failover = match (settings.failover_enabled, ru) {
        (true, true) => format!(
            "включено, участвует серверов: {}",
            settings.failover_participants
        ),
        (true, false) => format!("on, {} servers take part", settings.failover_participants),
        (false, _) => on_off(ru, false).to_string(),
    };
    let mut out = vec![
        format!(
            "{}: {}",
            tr(ru, "Полные логи", "Full logs"),
            on_off(ru, input.full_logs)
        ),
        format!(
            "{}: {}",
            tr(ru, "Подробный журнал клиента", "Client verbose log"),
            on_off(ru, settings.client_verbose)
        ),
        format!(
            "{}: {}",
            tr(ru, "Защита от утечек DNS", "DNS leak protection"),
            on_off(ru, settings.dns_inside)
        ),
        format!("{}: {retention}", tr(ru, "Хранение логов", "Log retention")),
        format!(
            "{}: {failover}",
            tr(ru, "Переключение на другой сервер", "Failover")
        ),
    ];
    for server in &input.servers {
        out.extend(server_settings_lines(server, ru));
    }
    out
}

fn drops_lines(
    drops: &[DropLine],
    down_since: Option<DateTime<FixedOffset>>,
    ru: bool,
) -> Vec<String> {
    let down = down_since.map(|since| DropLine {
        at: since,
        text: tr(
            ru,
            "Связь оборвалась и ещё не восстановлена.",
            "The connection broke and is not back yet.",
        )
        .to_string(),
    });
    if drops.is_empty() && down.is_none() {
        return vec![tr(
            ru,
            "Обрывов связи за этот период не записано.",
            "No drops were recorded in this period.",
        )
        .to_string()];
    }
    drops
        .iter()
        .chain(&down)
        .map(|drop| format!("{} {}", fmt_time(&drop.at), clean_one_line(&drop.text)))
        .collect()
}

fn outcome_lines(outcome: &ServerOutcome, input: &ReportInput, ru: bool) -> Vec<String> {
    match outcome {
        ServerOutcome::NoAccess => vec![tr(
            ru,
            "Нет сохранённого SSH-доступа к серверу — журнал сервера не добавлен",
            "There is no saved SSH access to this server - the server journal was not added",
        )
        .to_string()],
        ServerOutcome::ConnectFailed => vec![tr(
            ru,
            "Не удалось подключиться к серверу по SSH — журнал сервера не добавлен",
            "Could not connect to the server over SSH - the server journal was not added",
        )
        .to_string()],
        ServerOutcome::ReadFailed => vec![tr(
            ru,
            "Сервер не дал прочитать журнал (нужен sudo без пароля или journalctl завершился с ошибкой) — журнал сервера не добавлен",
            "The server did not let the app read its journal (passwordless sudo is needed, or journalctl failed) - the server journal was not added",
        )
        .to_string()],
        ServerOutcome::Timeout => vec![tr(
            ru,
            "Сервер не ответил за 30 секунд — журнал сервера не добавлен",
            "The server did not answer within 30 seconds - the server journal was not added",
        )
        .to_string()],
        ServerOutcome::Journal {
            text,
            skew_secs,
            skew_note,
            unread,
        } => {
            let at = |time: NaiveDateTime| fmt_log_time(time, input.offset_at);
            let mut out = Vec::new();
            // L-16: the server read keeps the newest 4 MB of a window and drops its oldest part;
            // name each stretch it lost rather than let the section pass for the whole window.
            for (from, to) in unread {
                out.push(if ru {
                    format!(
                        "(журнал сервера больше 4 МБ: самые старые строки окна не прочитаны, нет строк с {} по {})",
                        at(*from),
                        at(*to)
                    )
                } else {
                    format!(
                        "(the server journal is over 4 MB: the oldest lines of the window were not read, no lines from {} to {})",
                        at(*from),
                        at(*to)
                    )
                });
            }
            if let (true, Some(skew)) = (*skew_note, skew_secs) {
                out.push(if ru {
                    format!(
                        "Часы сервера расходятся с часами ПК на {} с",
                        skew.unsigned_abs()
                    )
                } else {
                    format!(
                        "The server clock differs from the PC clock by {} s",
                        skew.unsigned_abs()
                    )
                });
            }
            out.extend(journal_cut_lines(text, input, *skew_secs, ru));
            out
        }
    }
}

/// The lines of one server's journal, cut around the moments by the same own-window-first rule as
/// the logs, with the range shown and every cut named (DIAG-03).
fn journal_cut_lines(
    text: &str,
    input: &ReportInput,
    skew_secs: Option<i64>,
    ru: bool,
) -> Vec<String> {
    let lines = redact_journal_lines(text);
    let period = (input.start.naive_local(), input.end.naive_local());
    // The stamps are the server clock's; the moments are PC time. The same skew that moved the
    // query moves the stamps back, so the cut shows the stretch of the drop (WR-03). The printed
    // lines keep the server's stamps, and the skew note says so.
    let skew = crate::ssh::server::server_journal::applied_skew(skew_secs)
        .unwrap_or_else(ChronoDuration::zero);
    // A line without a stamp (a continuation) follows the stamp before it; one before the first
    // stamp takes the start of the period.
    let mut stamp = period.0;
    let stamped: Vec<(NaiveDateTime, &str)> = lines
        .iter()
        .map(|line| {
            if let Some(time) = split_journal_stamp(line).and_then(|(prefix, _)| {
                NaiveDateTime::parse_from_str(&prefix[..19], "%Y-%m-%d %H:%M:%S").ok()
            }) {
                stamp = time.checked_sub_signed(skew).unwrap_or(time);
            }
            (stamp, line.as_str())
        })
        .collect();
    let cut = cut_stamped_lines(
        stamped,
        period,
        &input.moments,
        APP_LEAD,
        APP_TAIL,
        REPORT_BUDGET_JOURNAL_LINES,
    );
    let shown = cut.lines.clone();
    let mut out = log_notes(&LogLines::from(cut), input.offset_at, ru);
    push_lines_or_empty(&mut out, shown, ru);
    out
}

fn server_journal_lines(input: &ReportInput, ru: bool) -> Vec<String> {
    match &input.server_journal {
        ServerJournalPart::NotRequested(reason) => vec![match reason {
            JournalMissing::Unticked => tr(
                ru,
                "Журнал сервера не добавлен: галочка снята.",
                "Server journal not added: the box was unticked.",
            ),
            JournalMissing::NoSshAccess => tr(
                ru,
                "Журнал сервера не добавлен: нет сохранённого SSH-доступа.",
                "Server journal not added: no saved SSH access.",
            ),
            JournalMissing::NoServer => tr(
                ru,
                "Журнал сервера не добавлен: в периоде нет сервера.",
                "Server journal not added: no server in this period.",
            ),
            JournalMissing::Archive => tr(
                ru,
                "Журнал сервера в архив не входит. Его можно добавить в «Отчёт о сбое».",
                "The archive holds no server journal. The incident report can include it.",
            ),
        }
        .to_string()],
        ServerJournalPart::Sections(sections) if sections.is_empty() => vec![tr(
            ru,
            "В этом периоде нет сервера, у которого можно взять журнал.",
            "No server took part in this period, so there is no journal to add.",
        )
        .to_string()],
        ServerJournalPart::Sections(sections) => {
            let mut out = Vec::new();
            for section in sections {
                let title = match &section.label {
                    SectionLabel::Server(name) => {
                        format!("{} «{}»", tr(ru, "Сервер", "Server"), report_name(name))
                    }
                    SectionLabel::ChainExit => tr(
                        ru,
                        "Выходной сервер цепочки",
                        "Exit server of the relay chain",
                    )
                    .to_string(),
                };
                out.push(format!("-- {title} --"));
                out.extend(outcome_lines(&section.outcome, input, ru));
            }
            out
        }
    }
}

fn log_section_lines(log: &LogLines, input: &ReportInput, ru: bool) -> Vec<String> {
    if !input.full_logs {
        return vec![tr(ru, "(полные логи выключены)", "(full logs are off)").to_string()];
    }
    let mut out = log_notes(log, input.offset_at, ru);
    push_lines_or_empty(&mut out, redact_log_lines(&log.lines, input.offset_at), ru);
    out
}

/// The one builder of the report text. Header, then Settings, Drops, Server journal, App log and
/// Core log, always in that order. The section titles are fixed per language: the owner's capture
/// check (37.1-18) searches for the period and core log titles.
pub(crate) fn assemble_report(input: &ReportInput, ru: bool) -> String {
    let mut out: Vec<String> = vec![
        tr(
            ru,
            "Отчёт о сбое TrustTunnel",
            "TrustTunnel incident report",
        )
        .to_string(),
        format!(
            "{}: {}",
            tr(ru, "Создан", "Created"),
            fmt_time(&input.created)
        ),
        format!(
            "{}: UTC{}",
            tr(
                ru,
                "Часовой пояс ПК (всё время в отчёте указано по нему)",
                "PC time zone (all times in this report use it)"
            ),
            input.created.offset()
        ),
        format!(
            "{}: {} {} {}",
            tr(ru, "Период", "Period"),
            fmt_time(&input.start),
            tr(ru, "—", "to"),
            fmt_time(&input.end)
        ),
    ];
    out.push(match clean_build_label(input.build_label.as_deref()) {
        Some(label) => format!(
            "{}: {}, {}: {label}",
            tr(ru, "Версия", "Version"),
            input.version,
            tr(ru, "метка сборки", "build label")
        ),
        None => format!("{}: {}", tr(ru, "Версия", "Version"), input.version),
    });
    if !input.full_logs {
        // D-24: say it in plain words, with the switch the owner needs.
        out.push(String::new());
        out.push(
            tr(
                ru,
                "Полные логи выключены, поэтому в отчёт попал только журнал сбоев. \
                 Чтобы в отчёт попадали журналы приложения и ядра, включите «Собирать логи» \
                 и повторите сбой.",
                "Full logs are off, so this report contains only the drop journal. \
                 To get the app and core logs in a report, turn on \"Collect logs\" \
                 and reproduce the problem.",
            )
            .to_string(),
        );
    }

    push_section(&mut out, tr(ru, "Настройки", "Settings"));
    out.extend(settings_lines(input, ru));
    push_section(&mut out, tr(ru, "Сбои", "Drops"));
    out.extend(drops_lines(&input.drops, input.down_since, ru));
    push_section(&mut out, tr(ru, "Журнал сервера", "Server journal"));
    out.extend(server_journal_lines(input, ru));
    push_section(&mut out, tr(ru, "Журнал приложения", "App log"));
    out.extend(log_section_lines(&input.app_log, input, ru));
    push_section(&mut out, tr(ru, "Журнал ядра", "Core log"));
    out.extend(log_section_lines(&input.core_log, input, ru));
    out.push(String::new());
    // SR-02: the account name and the SID reach app.log through the task-scheduler and autostart
    // lines and carry no path marker, so one last pass over the whole text masks them. R2-04: the
    // pass masks the name only where an account appears (`DOMAIN\name`, a path segment, `name@`),
    // so an account named like an ordinary word leaves the fixed text and server names alone.
    // D-07 / L-05: the labels come last, so a server named like its account or host is labelled
    // wherever the masks left it, titles included.
    labels::label_report(
        &mask_account_names(&mask_sids(&out.join("\n")), &input.account_names),
        &input.labels,
        ru,
    )
}

/// The account spellings of this PC's user for the report mask (SR-02): `DOMAIN\name` and the bare
/// name from the process token (as `task_scheduler::current_user_id` reads it), plus `USERNAME`,
/// which names the elevating administrator when it differs.
fn report_account_names() -> Vec<String> {
    let mut names = Vec::new();
    #[cfg(windows)]
    {
        if let Ok(identity) = crate::task_scheduler::current_user_id() {
            if let Some((_, user)) = identity.account.rsplit_once('\\') {
                names.push(user.to_string());
            }
            names.push(identity.account);
        }
    }
    if let Ok(user) = std::env::var("USERNAME") {
        names.push(user);
    }
    names
}

/// The first lowercase form of a character, so a name and the text compare char by char.
fn fold(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Replace each account spelling in `names` with `***`, case-insensitively and only as a whole
/// token (no letter or digit right before or after it), so `bob` stays inside `kebob`. Names of two
/// characters or less, or without a letter, are skipped.
///
/// R2-04: only where an account actually appears. A `DOMAIN\name` spelling is masked wherever it
/// stands. The bare name is masked only right after a `\` or `/` (a path segment, `MACHINE\name`
/// of another machine spelling) or right before an `@` (`name@host`). Anywhere else it is an
/// ordinary word: an account called `User` or `Admin` (the default on many installs) must not erase
/// «session ended by the user», `authenticating user` or a server the user named.
pub(crate) fn mask_account_names(text: &str, names: &[String]) -> String {
    let mut folded: Vec<(Vec<char>, bool)> = names
        .iter()
        .filter(|name| name.chars().count() > 2 && name.chars().any(char::is_alphabetic))
        .map(|name| (name.chars().map(fold).collect(), name.contains('\\')))
        .collect();
    folded.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    folded.dedup();
    if folded.is_empty() {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = chars.iter().copied().map(fold).collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let prev = i.checked_sub(1).map(|p| chars[p]);
        let free_before = prev.is_none_or(|c| !c.is_alphanumeric());
        let after_separator = matches!(prev, Some('\\' | '/'));
        let hit = if free_before {
            folded.iter().find(|(name, qualified)| {
                let next = chars.get(i + name.len()).copied();
                lower.get(i..i + name.len()) == Some(name.as_slice())
                    && next.is_none_or(|c| !c.is_alphanumeric())
                    && (*qualified || after_separator || next == Some('@'))
            })
        } else {
            None
        };
        match hit {
            Some((name, _)) => {
                out.push_str("***");
                i += name.len();
            }
            None => {
                out.push(chars[i]);
                i += 1;
            }
        }
    }
    out
}

/// Replace Windows security identifiers of an account shape (`S-1-<authority>` plus three or more
/// sub-authorities, e.g. `S-1-5-21-<n>-<n>-<n>-<rid>`) with `***` (SR-02). Short well-known ones
/// such as `S-1-5-32-545` name no person and stay.
pub(crate) fn mask_sids(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut copied_from = 0;
    while i + 4 <= bytes.len() {
        let starts = matches!(bytes[i], b'S' | b's')
            && bytes[i + 1..].starts_with(b"-1-")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric());
        if !starts {
            i += 1;
            continue;
        }
        // `S-1-` then the authority, then the sub-authorities, each `-<digits>`.
        let mut j = i + 4;
        let mut groups = 0usize;
        loop {
            let digits = bytes[j..].iter().take_while(|b| b.is_ascii_digit()).count();
            if digits == 0 {
                break;
            }
            j += digits;
            groups += 1;
            if bytes.get(j) == Some(&b'-') && bytes.get(j + 1).is_some_and(u8::is_ascii_digit) {
                j += 1;
            } else {
                break;
            }
        }
        let free_after = bytes.get(j).is_none_or(|b| !b.is_ascii_alphanumeric());
        // `groups` counts the authority too, so an account shape has four or more.
        if groups >= 4 && free_after {
            out.push_str(&text[copied_from..i]);
            out.push_str("***");
            copied_from = j;
            i = j;
        } else {
            i += 1;
        }
    }
    out.push_str(&text[copied_from..]);
    out
}

// ── Server journals ─────────────────────────────────────────────────────────────────────────────

/// The whole SSH part of a report (connect, sudo probe, journal read, chain probe, for every server
/// and every relay-chain exit) ends by this deadline (E-06, LS-09). A bound on the exec alone would
/// let a dead host hold the connect for minutes, and a bound per server added up with their number.
const SERVER_BOUND: std::time::Duration = std::time::Duration::from_secs(30);
/// How many servers the report reads at once.
const PARALLEL_SERVER_READS: usize = 3;

/// An involved server with its profile path (the key of its saved SSH access).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerRef {
    pub name: String,
    pub path: String,
}

/// Whose journal to read: a server of the manifest, or a host named by a relay chain's config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FetchTarget {
    Config { path: String },
    Host { host: String },
}

/// Why a journal could not be read. No text: the report prints a fixed line per kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchError {
    NoAccess,
    ConnectFailed,
    /// R2-03: the server refused the read (`sudo` or `journalctl` exited non-zero).
    ReadFailed,
}

/// R2-03: the failure kind of a window read's error code. Only the refused read has its own line;
/// every other code is a failed connection, as before.
fn fetch_error_of_journal_read(code: &str) -> FetchError {
    if code == crate::ssh::server::server_journal::ERR_JOURNAL_READ_FAILED {
        FetchError::ReadFailed
    } else {
        FetchError::ConnectFailed
    }
}

/// One journal read: the rendered window and, for a relay-chain entry, its exit host.
#[derive(Debug, Clone)]
pub(crate) struct FetchedJournal {
    pub journal: crate::ssh::server::server_journal::RenderedJournal,
    pub exit_host: Option<String>,
    /// The lead-in stretches the 4 MB cap cut from the moment windows (see `ServerOutcome`).
    pub unread: Vec<(NaiveDateTime, NaiveDateTime)>,
}

/// How many moment windows of one server are read at once.
const PARALLEL_WINDOW_READS: usize = 3;

/// The windows the server journal is read in: one `[first symptom - APP_LEAD, end + APP_TAIL]` per
/// moment, clipped to the period and merged where they overlap, so the 4 MB newest-first cut of a
/// read drops the oldest part of a window: the lead-in, unless the drop's own part is itself over
/// the cap (L-16). A period without moments is read whole.
pub(crate) fn journal_windows(
    moments: &[Moment],
    period: (DateTime<Local>, DateTime<Local>),
) -> Vec<(DateTime<Local>, DateTime<Local>)> {
    let (from, to) = (period.0.naive_local(), period.1.naive_local());
    let mut windows: Vec<(NaiveDateTime, NaiveDateTime)> = moments
        .iter()
        .map(|moment| {
            (
                (moment.start - APP_LEAD).max(from),
                (moment.end.max(moment.start) + APP_TAIL).min(to),
            )
        })
        .filter(|(start, end)| start <= end)
        .collect();
    if windows.is_empty() {
        return vec![period];
    }
    windows.sort();
    let mut merged: Vec<(NaiveDateTime, NaiveDateTime)> = Vec::new();
    for (start, end) in windows {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    let local = |time: NaiveDateTime| {
        Local
            .from_local_datetime(&time)
            .earliest()
            .unwrap_or_else(|| Local.from_utc_datetime(&time))
    };
    merged
        .into_iter()
        .map(|(start, end)| (local(start), local(end)))
        .collect()
}

/// The window reads of one server as one journal: texts in window order, the first clock skew
/// that was measured, and for each window the 4 MB cap cut, the stretch of its lead-in that was
/// never read (from the window's start to its first kept line).
pub(crate) fn join_window_reads(
    parts: Vec<(
        (NaiveDateTime, NaiveDateTime),
        crate::ssh::server::server_journal::RenderedJournal,
    )>,
) -> (
    crate::ssh::server::server_journal::RenderedJournal,
    Vec<(NaiveDateTime, NaiveDateTime)>,
) {
    let mut texts: Vec<&str> = Vec::new();
    let mut skew_secs = None;
    let mut skew_note = false;
    let mut truncated = false;
    let mut unread = Vec::new();
    for ((start, end), part) in &parts {
        if !part.text.is_empty() {
            texts.push(&part.text);
        }
        skew_secs = skew_secs.or(part.skew_secs);
        skew_note |= part.skew_note;
        if part.truncated {
            truncated = true;
            let first_kept = part
                .text
                .lines()
                .next()
                .and_then(split_journal_stamp)
                .and_then(|(stamp, _)| {
                    NaiveDateTime::parse_from_str(&stamp[..19], "%Y-%m-%d %H:%M:%S").ok()
                })
                .map_or(*end, |first| first.clamp(*start, *end));
            unread.push((*start, first_kept));
        }
    }
    (
        crate::ssh::server::server_journal::RenderedJournal {
            text: texts.join(
                "
",
            ),
            skew_secs,
            skew_note,
            truncated,
        },
        unread,
    )
}

/// Reads every window of one server, a few at a time, and joins the reads. The first failed window
/// fails the server, as a failed single read did.
pub(crate) async fn read_journal_windows<F, Fut>(
    windows: &[(DateTime<Local>, DateTime<Local>)],
    read: F,
) -> Result<
    (
        crate::ssh::server::server_journal::RenderedJournal,
        Vec<(NaiveDateTime, NaiveDateTime)>,
    ),
    FetchError,
>
where
    F: Fn(DateTime<Utc>, DateTime<Utc>) -> Fut,
    Fut: std::future::Future<
        Output = Result<crate::ssh::server::server_journal::RenderedJournal, String>,
    >,
{
    use futures_util::StreamExt;
    let read = &read;
    let results = futures_util::stream::iter(windows.iter().copied())
        .map(|(since, until)| async move {
            let journal = read(since.with_timezone(&Utc), until.with_timezone(&Utc)).await;
            ((since.naive_local(), until.naive_local()), journal)
        })
        .buffered(PARALLEL_WINDOW_READS)
        .collect::<Vec<_>>()
        .await;
    let mut parts = Vec::with_capacity(results.len());
    for (window, journal) in results {
        parts.push((
            window,
            journal.map_err(|code| fetch_error_of_journal_read(&code))?,
        ));
    }
    Ok(join_window_reads(parts))
}

/// A server of the dialog's default: whether the journal can be asked for at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReportTarget {
    pub config_id: String,
    pub name: String,
    pub has_ssh_access: bool,
}

/// The servers a period involves, without duplicates, in the order they appear (D-22). A drop
/// involves the server it left and the server it landed on; a ready period the servers its drops
/// name, then the live or last-used server. `drops` are the journal entries inside the period,
/// oldest first.
pub(crate) fn targets_for(
    period: &ReportPeriod,
    drops: &[DropEntry],
    live_or_last_used: Option<&str>,
) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut add = |id: Option<&str>| {
        if let Some(id) = id.filter(|id| !ids.iter().any(|known| known == id)) {
            ids.push(id.to_string());
        }
    };
    match period {
        ReportPeriod::Drop { drop_id } => {
            if let Some(entry) = drops.iter().find(|entry| entry.id == *drop_id) {
                add(entry.server_id.as_deref());
                add(entry.landed_server_id.as_deref());
            }
        }
        _ => {
            for entry in drops {
                add(entry.server_id.as_deref());
                add(entry.landed_server_id.as_deref());
            }
            add(live_or_last_used);
        }
    }
    ids
}

/// The dialog's list: each involved server of the manifest with whether its SSH access is saved.
pub(crate) fn target_views(
    ids: &[String],
    configs: &[crate::commands::manifest::ConfigEntry],
    has_access: &dyn Fn(&str) -> bool,
) -> Vec<ReportTarget> {
    ids.iter()
        .filter_map(|id| configs.iter().find(|entry| entry.id == *id))
        .map(|entry| ReportTarget {
            config_id: entry.id.clone(),
            name: entry.name.clone(),
            has_ssh_access: has_access(&entry.path),
        })
        .collect()
}

/// A finished read as the section outcome, plus the exit host a chain entry named. A read that ran
/// out of time is the `Timeout` outcome; no error text is kept (D-29).
fn outcome_of(
    result: Result<Result<FetchedJournal, FetchError>, tokio::time::error::Elapsed>,
) -> (ServerOutcome, Option<String>) {
    match result {
        Err(_) => (ServerOutcome::Timeout, None),
        Ok(Err(FetchError::NoAccess)) => (ServerOutcome::NoAccess, None),
        Ok(Err(FetchError::ConnectFailed)) => (ServerOutcome::ConnectFailed, None),
        Ok(Err(FetchError::ReadFailed)) => (ServerOutcome::ReadFailed, None),
        Ok(Ok(fetched)) => (
            ServerOutcome::Journal {
                text: fetched.journal.text,
                skew_secs: fetched.journal.skew_secs,
                skew_note: fetched.journal.skew_note,
                unread: fetched.unread,
            },
            fetched.exit_host,
        ),
    }
}

/// Reads the journal of every server, three at a time, all under one deadline `bound` from now; a
/// server not reached by then gets the timeout line. The sections keep the order of `servers`. A failure
/// becomes the fixed line of its kind; nothing here can fail the report (E-06). A relay-chain
/// entry's exit host is added when its SSH access is saved, and left out when it is not.
pub(crate) async fn collect_server_sections<F, Fut>(
    servers: &[ServerRef],
    bound: std::time::Duration,
    fetch: F,
) -> Vec<ServerSection>
where
    F: Fn(FetchTarget, bool) -> Fut,
    Fut: std::future::Future<Output = Result<FetchedJournal, FetchError>>,
{
    use futures_util::StreamExt;
    // LS-09: one deadline for the whole journal part, servers read three at a time. A per-server
    // bound in a sequential loop let six unreachable servers hold the dialog for minutes.
    let deadline = tokio::time::Instant::now() + bound;
    let fetch = &fetch;
    let per_server = futures_util::stream::iter(servers.iter().cloned())
        .map(|server: ServerRef| async move {
            let target = FetchTarget::Config {
                path: server.path.clone(),
            };
            let (outcome, exit_host) =
                outcome_of(tokio::time::timeout_at(deadline, fetch(target, true)).await);
            let mut sections = vec![ServerSection {
                label: SectionLabel::Server(server.name.clone()),
                outcome,
            }];
            // The exit is read once and never chased further (`want_exit` is false for it).
            if let Some(host) = exit_host {
                let (outcome, _) = outcome_of(
                    tokio::time::timeout_at(deadline, fetch(FetchTarget::Host { host }, false))
                        .await,
                );
                if outcome != ServerOutcome::NoAccess {
                    sections.push(ServerSection {
                        label: SectionLabel::ChainExit,
                        outcome,
                    });
                }
            }
            sections
        })
        .buffered(PARALLEL_SERVER_READS)
        .collect::<Vec<_>>()
        .await;
    per_server.into_iter().flatten().collect()
}

/// The SSH work for one server: saved access, connect, sudo probe, the journal of every moment
/// window, and for a chain entry its exit host. The credentials are used here only; a failure
/// carries no text (T-37.1-37, D-29). The caller bounds the whole call.
///
/// No app handle for the connect: a server whose key is not pinned is a failed read here, never a
/// question. All servers share one deadline, and a question about the first one would use it up.
///
/// The connection is this read's own: the pool keeps one server at a time, so a drop that moved to
/// another server would have its two journals cut each other, and an open server panel with them.
async fn fetch_over_ssh(
    target: FetchTarget,
    want_exit: bool,
    windows: &[(DateTime<Local>, DateTime<Local>)],
) -> Result<FetchedJournal, FetchError> {
    let params = match &target {
        FetchTarget::Config { path } => crate::commands::ssh_commands::saved_ssh_for_config(path),
        FetchTarget::Host { host } => crate::commands::ssh_commands::find_saved_ssh_for_host(host),
    }
    .ok_or(FetchError::NoAccess)?;
    let handle = params
        .connect()
        .await
        .map_err(|_| FetchError::ConnectFailed)?;
    let sudo = crate::ssh::quiet_sudo(&handle).await;
    let read = read_journal_windows(windows, |since, until| {
        crate::ssh::server::server_journal::fetch_journal_window(&handle, sudo, since, until)
    })
    .await;
    let exit_host = if want_exit && read.is_ok() {
        crate::ssh::server::server_journal::read_chain_exit_host(&handle, sudo).await
    } else {
        None
    };
    crate::ssh::pool::close(&handle).await;
    let (journal, unread) = read?;
    Ok(FetchedJournal {
        journal,
        exit_host,
        unread,
    })
}

// ── Collection ──────────────────────────────────────────────────────────────────────────────────

/// What the live session looks like, read from the app state before anything else is collected.
#[derive(Debug, Clone, Default)]
struct LiveInfo {
    path: Option<String>,
    live: bool,
    facts: Option<crate::session_override::SessionFacts>,
    core_http2: bool,
    down_since: Option<DateTime<FixedOffset>>,
}

impl LiveInfo {
    fn from_state(state: &crate::commands::AppState) -> Self {
        let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
        let path = state
            .config_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // The facts and the recovery mark are read under one lock, so they never mix two cores.
        let (facts, core_http2, down_since) = {
            let ctx = state
                .session_context
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let down_since = ctx
                .drop_draft
                .as_ref()
                .and_then(|draft| DateTime::parse_from_rfc3339(&draft.opened_at).ok());
            (
                ctx.facts.clone(),
                ctx.core_runs_http2_after_recovery,
                down_since,
            )
        };
        Self {
            path,
            live: crate::session_override::is_live_session_status(status),
            facts,
            core_http2,
            down_since,
        }
    }
}

/// The server the live session runs on, else the last-used one.
fn live_or_last_used_id(
    configs: &[crate::commands::manifest::ConfigEntry],
    live_path: Option<&str>,
) -> Option<String> {
    if let Some(path) = live_path {
        let key = crate::lifecycle::canonical_path_key(path);
        if let Some(entry) = configs
            .iter()
            .find(|entry| crate::lifecycle::canonical_path_key(&entry.path) == key)
        {
            return Some(entry.id.clone());
        }
    }
    configs
        .iter()
        .find(|entry| entry.last_used)
        .map(|entry| entry.id.clone())
}

fn profile_protocol_word(protocol: ProfileProtocol) -> Option<ProtocolInUse> {
    match protocol {
        ProfileProtocol::Http2 => Some(ProtocolInUse::Http2),
        ProfileProtocol::Http3 => Some(ProtocolInUse::Http3),
        ProfileProtocol::Auto => Some(ProtocolInUse::Auto),
        ProfileProtocol::Other => None,
    }
}

/// The whitelisted settings of one involved server. Reads the profile; logs nothing (D-29).
fn collect_server_settings(
    entry: &crate::commands::manifest::ConfigEntry,
    live: &LiveInfo,
) -> ServerSettings {
    let mut settings = ServerSettings {
        name: entry.name.clone(),
        ..ServerSettings::default()
    };
    let doc = crate::profile_store::read_text(Path::new(&entry.path))
        .ok()
        .and_then(|text| text.parse::<DocumentMut>().ok());
    let Some(doc) = doc else {
        return settings;
    };
    let facts = crate::session_override::read_session_facts(&doc);
    let same_server = live.path.as_deref().is_some_and(|path| {
        crate::lifecycle::canonical_path_key(path)
            == crate::lifecycle::canonical_path_key(&entry.path)
    });
    let live_facts = live.facts.as_ref().filter(|_| live.live && same_server);
    let view = live_facts.map(|facts| {
        crate::session_override::session_overrides_view(Some(facts), true, true, live.core_http2)
    });
    settings.readable = true;
    settings.live = live_facts.is_some();
    settings.profile_protocol = profile_protocol_word(facts.profile.protocol);
    settings.protocol_in_use = view.as_ref().and_then(|view| view.protocol_in_use);
    settings.http2_reason = view
        .as_ref()
        .map(|view| view.http2_reason)
        .unwrap_or_default();
    settings.killswitch_profile = facts.profile.killswitch;
    settings.killswitch_session = live_facts.map(|facts| facts.killswitch);
    settings.lan_profile = facts.profile.lan_allowed;
    settings.lan_session = live_facts.map(|facts| facts.lan_allowed);
    settings.ipv6_routed = live_facts.map_or(facts.ipv6_routed, |facts| facts.ipv6_routed);
    settings.dns_servers = crate::session_override::dns_upstream_count(&doc);
    settings
}

/// What one profile names that the report must hide: its host names (`hostname`, `custom_sni`), its
/// user name and its DNS upstream strings. Pure, so the shapes are testable without a file.
fn profile_label_seeds(doc: &DocumentMut) -> (Vec<String>, Option<String>, Vec<String>) {
    let endpoint = crate::session_override::endpoint_table(doc);
    let text = |key: &str| {
        endpoint
            .and_then(|table| table.get(key))
            .and_then(|item| item.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let hosts = ["hostname", "custom_sni"]
        .iter()
        .filter_map(|key| text(key))
        .collect();
    (
        hosts,
        text("username"),
        crate::session_override::dns_upstream_strings(doc),
    )
}

/// The file name of a profile without its extension, when it holds the user name or a host of that
/// profile. A plain name such as `client` tells nothing and stays readable.
fn telling_file_stem(path: &str, username: Option<&str>, hosts: &[String]) -> Option<String> {
    // A file name cannot hold every character of a login, so only letters and digits count.
    let plain = |text: &str| -> String {
        text.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let stem = Path::new(path).file_stem()?.to_str()?;
    let name = plain(stem);
    hosts
        .iter()
        .map(String::as_str)
        .chain(username)
        .map(plain)
        .any(|word| word.chars().count() > 2 && name.contains(&word))
        .then(|| stem.to_string())
}

/// The seeds of the final labelling pass (D-07, L-03, L-04, L-05) from the involved profiles, in
/// section order. A profile that cannot be read still takes its server number. `exit_hosts` are the
/// relay-chain exits found while the journals were read.
fn collect_label_seeds(
    involved: &[&crate::commands::manifest::ConfigEntry],
    exit_hosts: &[String],
) -> LabelSeeds {
    let mut seeds = LabelSeeds {
        exit_hosts: exit_hosts.to_vec(),
        ..LabelSeeds::default()
    };
    for entry in involved {
        let doc = crate::profile_store::read_text(Path::new(&entry.path))
            .ok()
            .and_then(|text| text.parse::<DocumentMut>().ok());
        let (mut hosts, username, dns) = doc.as_ref().map(profile_label_seeds).unwrap_or_default();
        // The wizard names the file of a profile after the VPN login, so a path in an older log
        // names it as well. Both spellings: a label never replaces a part of a longer name.
        if let Some(stem) = telling_file_stem(&entry.path, username.as_deref(), &hosts) {
            hosts.push(format!("{stem}.toml"));
            hosts.push(stem);
        }
        // A profile without a title goes by its login, and app.log keeps the name of that day.
        if let Some(login) = username.as_deref() {
            hosts.push(format!("«{}»", crate::drop_journal::clean_name(login)));
        }
        seeds.usernames.extend(username);
        seeds.personal_dns.extend(dns);
        seeds.servers.push((entry.name.clone(), hosts));
    }
    seeds
}

/// The profiles whose hosts and logins the report hides: every saved one, because a log line can
/// name a server the period does not involve. The involved ones come first and keep their numbers.
fn labelled_profiles<'a>(
    involved: &[&'a crate::commands::manifest::ConfigEntry],
    saved: &'a [crate::commands::manifest::ConfigEntry],
) -> Vec<&'a crate::commands::manifest::ConfigEntry> {
    let others = saved
        .iter()
        .filter(|entry| involved.iter().all(|known| known.id != entry.id));
    involved.iter().copied().chain(others).collect()
}

fn collect_global_settings(configs: &[crate::commands::manifest::ConfigEntry]) -> GlobalSettings {
    let settings = crate::app_settings::load_app_settings();
    let retention = crate::app_settings::retention_of(&settings);
    GlobalSettings {
        client_verbose: settings.client_verbose,
        dns_inside: settings.dns_inside,
        retention_mb: retention.max_mb,
        retention_days: retention.keep_days,
        failover_enabled: settings.failover_enabled,
        failover_participants: crate::lifecycle::failover_queue(
            &crate::connectivity::failover_candidates(configs),
            &[],
            &settings.failover_excluded_ids,
            "",
        )
        .len(),
    }
}

/// The drops of the period in plain words, oldest first. Names come from the manifest.
fn collect_drop_lines(
    in_period: &[DropEntry],
    configs: &[crate::commands::manifest::ConfigEntry],
    ru: bool,
) -> Vec<DropLine> {
    let names = |id: &str| {
        configs
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.name.clone())
    };
    in_period
        .iter()
        .filter_map(|entry| {
            let at = DateTime::parse_from_rfc3339(&entry.at).ok()?;
            Some(DropLine {
                at,
                text: crate::drop_journal::describe(entry, &names, ru),
            })
        })
        .collect()
}

/// A period resolved against the journal: its span, the drops inside it and the servers it involves.
struct Involved {
    start: DateTime<Local>,
    end: DateTime<Local>,
    in_period: Vec<DropEntry>,
    ids: Vec<String>,
}

fn involve(
    period: &ReportPeriod,
    now: DateTime<Local>,
    chronological: &[DropEntry],
    configs: &[crate::commands::manifest::ConfigEntry],
    live_path: Option<&str>,
) -> Result<Involved, String> {
    let (start, end) = resolve_period(period, now, chronological)?;
    let in_period: Vec<DropEntry> = chronological
        .iter()
        .filter(|entry| {
            // One that began before the period belongs to it when it was not over yet.
            DateTime::parse_from_rfc3339(&entry.at)
                .is_ok_and(|at| at <= end && at + gone_time(entry) >= start)
        })
        .cloned()
        .collect();
    let live_id = live_or_last_used_id(configs, live_path);
    let ids = targets_for(period, &in_period, live_id.as_deref());
    Ok(Involved {
        start,
        end,
        in_period,
        ids,
    })
}

/// The whole journal on disk, oldest entry first, with its server references resolved to manifest
/// ids (LC-06). No window cuts it (WR-04): a drop that is on disk always resolves its period.
fn read_drop_journal() -> Vec<DropEntry> {
    let mut chronological = crate::drop_journal::all_resolved();
    chronological.reverse();
    chronological
}

/// The local part of a report: the input for the assembler and what the SSH leg needs next.
struct Collected {
    input: ReportInput,
    journal_servers: Vec<ServerRef>,
    start: DateTime<Local>,
    end: DateTime<Local>,
}

/// Reads everything the report needs from the PC: the journals, the settings, the drops.
fn collect_input(
    period: &ReportPeriod,
    ru: bool,
    build_label: Option<String>,
    live: &LiveInfo,
    now: DateTime<Local>,
) -> Result<Collected, String> {
    let manifest =
        crate::commands::manifest::read_manifest(&crate::ssh::user_data_dir()).unwrap_or_default();
    let chronological = read_drop_journal();
    let Involved {
        start,
        end,
        in_period,
        ids,
    } = involve(
        period,
        now,
        &chronological,
        &manifest.configs,
        live.path.as_deref(),
    )?;

    let full_logs = crate::logging::is_logging_enabled();
    let moments: Vec<Moment> = in_period.iter().filter_map(moment_of).collect();
    let (app_log, core_log) = if full_logs {
        let logs = crate::ssh::user_data_dir().join("logs");
        let period = (start.naive_local(), end.naive_local());
        let app_text = read_log_with_backup(&logs.join("app.log"));
        let failed = failed_connects(&app_text, period);
        (
            cut_log(
                &app_text,
                period,
                &moments,
                &failed,
                (APP_LEAD, APP_TAIL),
                REPORT_BUDGET_APP_LINES,
            )
            .into(),
            core_section(&logs, period, &moments, &failed),
        )
    } else {
        (LogLines::default(), LogLines::default())
    };

    // The servers the period involves, as manifest entries (a deleted server has none).
    let involved: Vec<&crate::commands::manifest::ConfigEntry> = ids
        .iter()
        .filter_map(|id| manifest.configs.iter().find(|entry| entry.id == *id))
        .collect();
    let servers = involved
        .iter()
        .map(|entry| collect_server_settings(entry, live))
        .collect();
    let journal_servers = involved
        .iter()
        .map(|entry| ServerRef {
            name: entry.name.clone(),
            path: entry.path.clone(),
        })
        .collect();

    let input = ReportInput {
        created: now.fixed_offset(),
        start: start.fixed_offset(),
        end: end.fixed_offset(),
        offset_at: pc_offset_at,
        version: env!("CARGO_PKG_VERSION").to_string(),
        build_label,
        full_logs,
        settings: collect_global_settings(&manifest.configs),
        servers,
        drops: collect_drop_lines(&in_period, &manifest.configs, ru),
        // A report about an older drop has nothing to do with the one of now.
        down_since: live.down_since.filter(|since| *since <= end),
        server_journal: ServerJournalPart::NotRequested(JournalMissing::Unticked),
        moments,
        app_log,
        core_log,
        account_names: report_account_names(),
        labels: collect_label_seeds(&labelled_profiles(&involved, &manifest.configs), &[]),
    };
    Ok(Collected {
        input,
        journal_servers,
        start,
        end,
    })
}

/// The servers the dialog can take a journal from for this period, with whether each has saved SSH
/// access (D-22: the checkbox is on by default when any has). Reads local files only.
#[tauri::command]
pub fn report_journal_targets(
    state: tauri::State<'_, crate::commands::AppState>,
    period: ReportPeriod,
) -> Result<Vec<ReportTarget>, String> {
    let live = LiveInfo::from_state(&state);
    let manifest =
        crate::commands::manifest::read_manifest(&crate::ssh::user_data_dir()).unwrap_or_default();
    let involved = involve(
        &period,
        Local::now(),
        &read_drop_journal(),
        &manifest.configs,
        live.path.as_deref(),
    )?;
    Ok(target_views(&involved.ids, &manifest.configs, &|path| {
        crate::commands::ssh_commands::saved_ssh_for_config(path).is_some()
    }))
}

/// One redacted text for a drop or a ready period (D-09, D-21). The report is always produced: it
/// reads only local files and the settings whitelist.
#[tauri::command]
pub async fn build_incident_report(
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::commands::AppState>,
    request: ReportRequest,
) -> Result<ReportResult, String> {
    validate_request(&request)?;
    let ru = crate::tray::get_locale(&app) == "ru";
    let live = LiveInfo::from_state(&state);
    let build_label = clean_build_label(request.build_label.as_deref());
    let mut collected = collect_input(&request.period, ru, build_label, &live, Local::now())?;
    let involved = collected.journal_servers.len();
    let with_ssh = collected
        .journal_servers
        .iter()
        .filter(|server| {
            crate::commands::ssh_commands::saved_ssh_for_config(&server.path).is_some()
        })
        .count();
    if request.include_server_journal && involved > 0 {
        // E-06: the servers are read under one 30 s deadline and every failure is a line in the
        // section, so this step cannot fail the report. L-16: each drop is read around itself.
        let windows = journal_windows(&collected.input.moments, (collected.start, collected.end));
        let windows_ref = &windows;
        // The chain exits the reads name are seeds of the labelling pass (L-03).
        let exits = std::sync::Mutex::new(Vec::<String>::new());
        let exits_ref = &exits;
        let sections = collect_server_sections(
            &collected.journal_servers,
            SERVER_BOUND,
            move |target, want_exit| {
                if let FetchTarget::Host { host } = &target {
                    exits_ref
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(host.clone());
                }
                fetch_over_ssh(target, want_exit, windows_ref)
            },
        )
        .await;
        collected.input.labels.exit_hosts = exits.into_inner().unwrap_or_else(|e| e.into_inner());
        collected.input.server_journal = ServerJournalPart::Sections(sections);
    } else {
        collected.input.server_journal = ServerJournalPart::NotRequested(journal_missing_reason(
            request.include_server_journal,
            involved,
            with_ssh,
        ));
    }
    Ok(render_result(&collected.input, ru))
}

/// The report for the last 24 hours without the server journal: the summary page of the log
/// archive. Reading the server journal needs SSH and up to 30 s, and the archive is local only.
pub(crate) fn archive_report(
    state: &crate::commands::AppState,
    ru: bool,
    build_label: Option<&str>,
) -> Result<ReportResult, String> {
    let live = LiveInfo::from_state(state);
    let mut collected = collect_input(
        &ReportPeriod::Last24h,
        ru,
        clean_build_label(build_label),
        &live,
        Local::now(),
    )?;
    collected.input.server_journal = ServerJournalPart::NotRequested(JournalMissing::Archive);
    // The numbers of the other files of the archive, so «сервер-2» is one server everywhere.
    collected.input.labels = ArchiveRedaction::gather(ru).seeds;
    Ok(render_result(&collected.input, ru))
}

/// What the log archive masks and labels, gathered once per archive.
pub(crate) struct ArchiveRedaction {
    account_names: Vec<String>,
    seeds: LabelSeeds,
    ru: bool,
}

impl ArchiveRedaction {
    /// The report's masks and the labels of EVERY saved profile: the archive holds whole logs, so
    /// any server may appear in them, not only the ones a period involves. No exit hosts: those
    /// come from an SSH read the archive does not make.
    pub(crate) fn gather(ru: bool) -> Self {
        let manifest = crate::commands::manifest::read_manifest(&crate::ssh::user_data_dir())
            .unwrap_or_default();
        let all: Vec<&crate::commands::manifest::ConfigEntry> = manifest.configs.iter().collect();
        Self {
            account_names: report_account_names(),
            seeds: collect_label_seeds(&all, &[]),
            ru,
        }
    }

    /// Masks only, no profile labels: for tests of the archive's own wiring.
    #[cfg(test)]
    pub(crate) fn plain(account_names: Vec<String>) -> Self {
        Self {
            account_names,
            seeds: LabelSeeds::default(),
            ru: false,
        }
    }
}

/// Joins the archive's files for the one labelling pass. No mask or label touches it: no digit, no
/// dot, no hex run, and the record separator is not a token character.
const ARCHIVE_PART_BREAK: &str = "\n\u{1e}tt-archive-part\u{1e}\n";

/// The report's full redaction for the files of the log archive (deep review, 2026-11-14): the
/// masks per file (credentials, account paths, addresses, SIDs, account names), then ONE labelling
/// pass over all files together, as the report's last step does (`label_report`: packet dumps
/// removed, servers, personal DNS and visited sites labelled), so a site carries the same label in
/// every file. One text per input, in order.
pub(crate) fn redact_archive_texts(texts: &[String], red: &ArchiveRedaction) -> Vec<String> {
    let masked: Vec<String> = texts
        .iter()
        .map(|text| {
            mask_account_names(
                &mask_sids(&mask_rest(&crate::logging::sanitize(text))),
                &red.account_names,
            )
        })
        .collect();
    let labelled = labels::label_report(&masked.join(ARCHIVE_PART_BREAK), &red.seeds, red.ru);
    let parts: Vec<String> = labelled
        .split(ARCHIVE_PART_BREAK)
        .map(str::to_string)
        .collect();
    if parts.len() == masked.len() {
        return parts;
    }
    // The break did not survive: label each file on its own (labels then differ between files).
    masked
        .iter()
        .map(|text| labels::label_report(text, &red.seeds, red.ru))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deep review 2026-11-14: the archive gets the report's last step too. A packet dump is
    /// removed, a saved server's host is labelled, and a site carries one label across files.
    #[test]
    fn the_archive_redaction_removes_packet_data_and_labels_servers_and_sites_alike() {
        let redaction = ArchiveRedaction {
            account_names: Vec::new(),
            seeds: LabelSeeds {
                servers: vec![("Германия".to_string(), vec!["vpn.example.net".to_string()])],
                ..LabelSeeds::default()
            },
            ru: true,
        };
        let texts = vec![
            "[2026-11-14 10:00:00] tcp routing it as usual (474554202f20485454502f312e310d0a436f6f6b69653a20733d31)\n\
             [2026-11-14 10:00:01] connecting to vpn.example.net:443\n"
                .to_string(),
            "[2026-11-14 10:00:02] opened portal.example.org\n".to_string(),
            "[2026-11-14 10:00:03] again portal.example.org\n".to_string(),
        ];
        let out = redact_archive_texts(&texts, &redaction);
        assert_eq!(out.len(), 3);
        assert!(!out[0].contains("474554202f"), "{}", out[0]);
        assert!(out[0].contains("(данные пакета удалены)"), "{}", out[0]);
        for part in &out {
            assert!(!part.contains("vpn.example.net"), "{part}");
            assert!(!part.contains("portal.example.org"), "{part}");
        }
        let site = |text: &str| {
            text.split_whitespace()
                .find(|word| word.starts_with("сайт-"))
                .map(str::to_string)
        };
        assert!(site(&out[1]).is_some(), "{}", out[1]);
        assert_eq!(
            site(&out[1]),
            site(&out[2]),
            "one label for one site in every file"
        );
    }

    #[test]
    fn the_archive_redaction_keeps_one_text_per_file_even_when_empty() {
        let redaction = ArchiveRedaction::plain(Vec::new());
        assert!(redact_archive_texts(&[], &redaction).is_empty());
        let out = redact_archive_texts(&[String::new(), "x".to_string()], &redaction);
        assert_eq!(out, vec![String::new(), "x".to_string()]);
    }

    fn dt(text: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(text).unwrap()
    }

    fn naive(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    fn plus5(_: NaiveDateTime) -> FixedOffset {
        FixedOffset::east_opt(5 * 3600).unwrap()
    }

    fn logs(lines: &[&str]) -> LogLines {
        LogLines {
            lines: lines.iter().map(|line| line.to_string()).collect(),
            ..LogLines::default()
        }
    }

    fn base_input() -> ReportInput {
        ReportInput {
            created: dt("2026-10-27T11:00:05+05:00"),
            start: dt("2026-10-27T10:00:05+05:00"),
            end: dt("2026-10-27T11:00:05+05:00"),
            offset_at: plus5,
            version: "3.2.0".to_string(),
            build_label: Some("a1b2c3".to_string()),
            full_logs: true,
            settings: GlobalSettings {
                client_verbose: false,
                dns_inside: true,
                retention_mb: 20,
                retention_days: 30,
                failover_enabled: true,
                failover_participants: 3,
            },
            servers: Vec::new(),
            drops: Vec::new(),
            down_since: None,
            server_journal: ServerJournalPart::NotRequested(JournalMissing::Unticked),
            moments: Vec::new(),
            app_log: logs(&["[2026-10-27 10:10:00] [INFO] app line"]),
            core_log: logs(&["[2026-10-27 10:10:01] core line"]),
            account_names: Vec::new(),
            labels: LabelSeeds::default(),
        }
    }

    #[test]
    fn ready_periods_end_now_and_reach_back_by_their_span() {
        let now = Local::now();
        for (period, hours) in [
            (ReportPeriod::LastHour, 1),
            (ReportPeriod::Last6h, 6),
            (ReportPeriod::Last24h, 24),
        ] {
            let (start, end) = resolve_period(&period, now, &[]).unwrap();
            assert_eq!(end, now);
            assert_eq!(start, now - ChronoDuration::hours(hours));
        }
    }

    // ── Core log source (DIAG-01, L-11, Pitfall 6) ──

    fn temp_logs() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tt-report-core-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join(crate::logging::CORE_KEPT_DIR)).unwrap();
        dir
    }

    fn write_excerpt(logs: &Path, name: &str, body: &str) {
        std::fs::write(logs.join(crate::logging::CORE_KEPT_DIR).join(name), body).unwrap();
    }

    const WHOLE_DAY: (&str, &str) = ("2026-10-27 00:00:00", "2026-10-27 23:59:59");

    #[test]
    fn the_core_text_has_the_kept_excerpt_and_the_rotated_log_each_line_once_in_time_order() {
        let logs = temp_logs();
        write_excerpt(
            &logs,
            "20261027-100005-drop.log",
            "[core-kept] 2026-10-27 10:00:00 .. 2026-10-27 10:00:02, kind drop\n\
             [2026-10-27 10:00:00] core a\n\
             [2026-10-27 10:00:01] core b\n\
             [2026-10-27 10:00:02] core c\n",
        );
        std::fs::write(
            logs.join("sidecar.log.1"),
            "[2026-10-27 09:59:59] core early\n\
             [2026-10-27 10:00:01] core b\n\
             continuation of b\n\
             [2026-10-27 10:00:02] core c\n",
        )
        .unwrap();
        std::fs::write(logs.join("sidecar.log"), "[2026-10-27 10:00:03] core d\n").unwrap();
        let (text, _) = read_core_log_for(&logs, naive(WHOLE_DAY.0), naive(WHOLE_DAY.1));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            vec![
                "[2026-10-27 09:59:59] core early",
                "[2026-10-27 10:00:00] core a",
                "[2026-10-27 10:00:01] core b",
                "[2026-10-27 10:00:02] core c",
                "[2026-10-27 10:00:03] core d",
            ]
        );
        let _ = std::fs::remove_dir_all(&logs);
    }

    /// Two drops close together: both excerpts and the log hold the first one.
    #[test]
    fn a_minute_in_two_excerpts_and_in_the_log_is_told_once() {
        let line = |second: u32, text: &str| format!("[2026-10-27 10:00:{second:02}] {text}\n");
        let first = line(1, "first drop") + &line(2, "same text") + &line(2, "same text");
        let second = first.clone() + &line(9, "second drop");
        let log = second.clone() + &line(30, "later");
        let mut seen = HashMap::new();
        let told: Vec<String> = [&first, &second, &log]
            .into_iter()
            .flat_map(|text| {
                new_core_entries(text, naive(WHOLE_DAY.0), naive(WHOLE_DAY.1), &mut seen)
            })
            .flat_map(|(_, lines)| lines)
            .collect();
        assert_eq!(told.join("\n") + "\n", log);
    }

    /// A connection that never came about is no drop, so nothing else points at its minutes.
    #[test]
    fn the_log_around_a_failed_connect_is_in_the_report() {
        let period = (naive(WHOLE_DAY.0), naive(WHOLE_DAY.1));
        let failed = format!(
            "[2026-10-27 13:00:26] [WARN] {}«Home», HTTP/2, reason=core-server-silent-http2",
            crate::sidecar::NOT_CONNECTED_TAG
        );
        let mut lines: Vec<String> = (0..24)
            .flat_map(|hour| {
                (0..60).map(move |minute| {
                    format!("[2026-10-27 {hour:02}:{minute:02}:00] [INFO] line {hour}-{minute}")
                })
            })
            .collect();
        lines.insert(13 * 60 + 1, failed.clone());
        let text = lines.join("\n");
        let moments = failed_connects(&text, period);
        assert_eq!(
            moments,
            [moment("2026-10-27 13:00:26", "2026-10-27 13:00:26")]
        );
        let around = (APP_LEAD, APP_TAIL);
        let cut = cut_log(&text, period, &[], &moments, around, 60);
        assert!(cut.lines.contains(&failed), "{:?}", cut.lines);
        // The day went on after it, and its newest lines are what a report without a drop shows.
        let newest = &lines[lines.len() - 30..];
        assert!(cut.lines.ends_with(newest), "{:?}", cut.lines);
        assert!(cut.lines.len() <= 60);

        // Next to a drop it is one more moment, and a log that is silent about it says nothing.
        let drop = moment("2026-10-27 18:00:30", "2026-10-27 18:00:40");
        let cut = cut_log(&text, period, &[drop], &moments, around, 60);
        assert!(cut.lines.contains(&failed), "{:?}", cut.lines);
        assert!(!cut.lines.contains(&lines[lines.len() - 1]));
        assert_eq!(cut.empty, [drop.start]);
        assert_eq!(cut_log("", period, &[], &moments, around, 60).empty, []);

        // A drop that needs all the room keeps it: who tries by hand after it must not lose it.
        let long = moment("2026-10-27 10:00:00", "2026-10-27 12:00:00");
        let cut = cut_log(&text, period, &[long], &moments, around, 60);
        assert_eq!(stamp_of(&cut.lines[0]), long.start);
        assert_eq!(stamp_of(&cut.lines[59]), long.end);
        assert!(!cut.lines.contains(&failed), "{:?}", cut.lines);

        let earlier = (naive("2026-10-27 00:00:00"), naive("2026-10-27 12:00:00"));
        assert_eq!(failed_connects(&text, earlier), []);
    }

    #[test]
    fn an_excerpt_outside_the_window_or_with_a_broken_header_is_not_read() {
        let logs = temp_logs();
        write_excerpt(
            &logs,
            "20261027-080005-drop.log",
            "[core-kept] 2026-10-27 08:00:00 .. 2026-10-27 08:00:02, kind drop\n\
             [2026-10-27 08:00:01] core too early\n",
        );
        write_excerpt(
            &logs,
            "20261027-100005-near-drop.log",
            "[core-kept] garbled header\n[2026-10-27 10:00:01] core broken\n",
        );
        write_excerpt(&logs, "20261027-100006-drop.log", "");
        write_excerpt(
            &logs,
            "20261027-100007-drop.log",
            "[core-kept] no core lines in the last 180 s, kind drop\n",
        );
        let (text, _) = read_core_log_for(
            &logs,
            naive("2026-10-27 10:00:00"),
            naive("2026-10-27 11:00:00"),
        );
        assert!(text.is_empty(), "{text}");
        let _ = std::fs::remove_dir_all(&logs);
    }

    #[test]
    fn identical_lines_inside_one_log_are_two_events_not_a_duplicate() {
        let logs = temp_logs();
        std::fs::write(
            logs.join("sidecar.log"),
            "[2026-10-27 10:00:00] retry\n[2026-10-27 10:00:00] retry\n",
        )
        .unwrap();
        let (text, _) = read_core_log_for(&logs, naive(WHOLE_DAY.0), naive(WHOLE_DAY.1));
        assert_eq!(text.lines().count(), 2, "{text}");
        let _ = std::fs::remove_dir_all(&logs);
    }

    #[test]
    fn a_moment_with_no_core_line_is_named_as_rotated_away() {
        let logs = temp_logs();
        std::fs::write(
            logs.join("sidecar.log"),
            "[2026-10-27 12:00:00] core only the newest hour\n",
        )
        .unwrap();
        let drop = moment("2026-10-27 10:00:00", "2026-10-27 10:00:05");
        let near = moment("2026-10-27 12:00:00", "2026-10-27 12:00:03");
        let section = core_section(
            &logs,
            (naive("2026-10-27 09:00:00"), naive("2026-10-27 13:00:00")),
            &[drop, near],
            &[],
        );
        assert_eq!(section.rotated_away, vec![drop.start]);
        let mut input = base_input();
        input.core_log = section;
        let ru = assemble_report(&input, true);
        assert!(
            ru.contains(
                "сбой в 2026-10-27 10:00:00 +05:00: журнал ядра за это время уже перезаписан"
            ),
            "{ru}"
        );
        assert!(!ru.contains("12:00:00 +05:00: журнал ядра"), "{ru}");
        let en = assemble_report(&input, false);
        assert!(
            en.contains("the core log for this time was already rotated away"),
            "{en}"
        );
        let _ = std::fs::remove_dir_all(&logs);
    }

    #[test]
    fn a_skewed_server_clock_still_cuts_the_journal_around_the_drop() {
        // The server clock runs 5 minutes ahead: its stamps are PC time + 300 s. 1500 lines over
        // the 200 line budget; the drop is at PC 10:30:00 .. 10:30:10, so its own lines carry the
        // server stamps 10:35:00 .. 10:35:10.
        let first = naive("2026-10-27 10:20:00");
        let text: String = (0..1500)
            .map(|n| {
                let at = first + ChronoDuration::seconds(n);
                format!(
                    "{} +05:00 srv line
",
                    at.format("%Y-%m-%d %H:%M:%S")
                )
            })
            .collect();
        let mut input = base_input();
        input.start = dt("2026-10-27T10:00:00+05:00");
        input.end = dt("2026-10-27T11:00:00+05:00");
        input.moments = vec![moment("2026-10-27 10:30:00", "2026-10-27 10:30:10")];
        let out = journal_cut_lines(&text, &input, Some(300), false);
        let shown: Vec<&String> = out.iter().filter(|l| !l.starts_with('(')).collect();
        assert!(
            shown.len() <= REPORT_BUDGET_JOURNAL_LINES,
            "{}",
            shown.len()
        );
        for second in 0..=10 {
            let own = format!("2026-10-27 10:35:{second:02} +05:00 srv line");
            assert!(shown.iter().any(|l| **l == own), "{own} missing");
        }
        // The stretch the PC-time moment would hit without the conversion is not the drop.
        assert!(!shown
            .iter()
            .any(|l| l.starts_with("2026-10-27 10:30:00 +05:00")));
    }

    #[test]
    fn a_quiet_core_is_not_reported_as_rotated_away() {
        let logs = temp_logs();
        // Lines exist before and after the near-drop, none inside it: the log was only quiet.
        std::fs::write(
            logs.join("sidecar.log"),
            "[2026-10-27 09:59:00] core before\n[2026-10-27 10:05:00] core after\n",
        )
        .unwrap();
        let quiet = moment("2026-10-27 10:00:00", "2026-10-27 10:00:03");
        let section = core_section(
            &logs,
            (naive("2026-10-27 09:00:00"), naive("2026-10-27 13:00:00")),
            &[quiet],
            &[],
        );
        assert!(section.rotated_away.is_empty());
        assert_eq!(section.quiet, vec![quiet.start]);
        let mut input = base_input();
        input.core_log = section;
        let ru = assemble_report(&input, true);
        assert!(
            ru.contains("сбой в 2026-10-27 10:00:00 +05:00: ядро не писало строк в журнал"),
            "{ru}"
        );
        assert!(!ru.contains("уже перезаписан"), "{ru}");
        let en = assemble_report(&input, false);
        assert!(
            en.contains("the core wrote no log lines in this window"),
            "{en}"
        );
        assert!(!en.contains("rotated away"), "{en}");
        let _ = std::fs::remove_dir_all(&logs);
    }

    #[test]
    fn a_core_log_reaching_back_before_the_period_makes_a_quiet_start_quiet_not_rotated_away() {
        let logs = temp_logs();
        // The oldest line is before the period; the period's first minutes hold no line.
        std::fs::write(
            logs.join("sidecar.log"),
            "[2026-10-27 09:30:00] core before the period\n[2026-10-27 10:20:00] core later\n",
        )
        .unwrap();
        let start = moment("2026-10-27 10:00:00", "2026-10-27 10:00:03");
        let section = core_section(
            &logs,
            (naive("2026-10-27 10:00:00"), naive("2026-10-27 13:00:00")),
            &[start],
            &[],
        );
        assert!(
            section.rotated_away.is_empty(),
            "{:?}",
            section.rotated_away
        );
        assert_eq!(section.quiet, vec![start.start]);
        let _ = std::fs::remove_dir_all(&logs);
    }

    #[test]
    fn a_kept_excerpt_answers_for_a_moment_the_rotated_log_lost_and_is_redacted_like_the_log() {
        let logs = temp_logs();
        write_excerpt(
            &logs,
            "20261027-100005-drop.log",
            "[core-kept] 2026-10-27 10:00:00 .. 2026-10-27 10:00:01, kind drop\n\
             [2026-10-27 10:00:00] connection to 203.0.113.7:443 lost\n\
             [2026-10-27 10:00:01] closing the tunnel\n",
        );
        let drop = moment("2026-10-27 10:00:00", "2026-10-27 10:00:05");
        let section = core_section(
            &logs,
            (naive("2026-10-27 09:00:00"), naive("2026-10-27 13:00:00")),
            &[drop],
            &[],
        );
        assert!(section.rotated_away.is_empty());
        let mut input = base_input();
        input.core_log = section;
        let report = assemble_report(&input, false);
        assert!(report.contains("closing the tunnel"), "{report}");
        assert!(report.contains("connection to"), "{report}");
        assert!(!report.contains("203.0.113.7"), "T-37.2-27\n{report}");
        let _ = std::fs::remove_dir_all(&logs);
    }

    // ── Moment budget planner (DIAG-03, DET-02) ──

    /// One line per `step_secs` seconds from `first`, `count` lines, each `[stamp] line-NNNNN`.
    fn spaced_log(first: &str, count: usize, step_secs: i64) -> String {
        let start = naive(first);
        (0..count)
            .map(|n| {
                let at = start + ChronoDuration::seconds(n as i64 * step_secs);
                format!("[{}] line-{n:05}\n", at.format("%Y-%m-%d %H:%M:%S"))
            })
            .collect()
    }

    fn stamp_of(line: &str) -> NaiveDateTime {
        split_log_stamp(line).expect("a stamped line").0
    }

    fn moment(start: &str, end: &str) -> Moment {
        Moment {
            start: naive(start),
            end: naive(end),
        }
    }

    fn lines_between(text: &str, from: NaiveDateTime, to: NaiveDateTime) -> Vec<String> {
        text.lines()
            .filter(|line| (from..=to).contains(&stamp_of(line)))
            .map(str::to_string)
            .collect()
    }

    fn period_of(text: &str) -> (NaiveDateTime, NaiveDateTime) {
        let first = stamp_of(text.lines().next().unwrap());
        (
            first - ChronoDuration::hours(1),
            stamp_of(text.lines().last().unwrap()) + ChronoDuration::hours(1),
        )
    }

    #[test]
    fn a_drop_in_a_six_hour_log_keeps_its_window_and_the_minutes_around_it_not_the_newest_lines() {
        // L-16: the 37.1 report kept the newest lines; the drop at 03:00 sits far from them.
        let text = spaced_log("2026-10-27 00:00:00", 3000, 7);
        let drop = moment("2026-10-27 02:59:30", "2026-10-27 03:00:30");
        let cut = cut_around_moments(
            &text,
            period_of(&text),
            &[drop],
            APP_LEAD,
            APP_TAIL,
            REPORT_BUDGET_APP_LINES,
        );
        let expected = lines_between(&text, drop.start - APP_LEAD, drop.end + APP_TAIL);
        assert!(expected.len() > 50 && expected.len() < REPORT_BUDGET_APP_LINES);
        assert_eq!(cut.lines, expected);
        assert!(!cut.lines.iter().any(|line| line.contains("line-02999")));
        assert_eq!(cut.shown.len(), 1);
        assert_eq!(cut.shown[0].0, stamp_of(&expected[0]));
        assert_eq!(cut.shown[0].1, stamp_of(expected.last().unwrap()));
        // the lines before and after are counted, never silently dropped
        assert_eq!(cut.cuts.len(), 2);
        assert!(cut.cuts.iter().all(|c| c.inside_moment.is_none()));
        assert_eq!(cut.cuts[0].lines + expected.len() + cut.cuts[1].lines, 3000);
        assert!(cut.cuts[0].to < cut.shown[0].0 && cut.cuts[1].from > cut.shown[0].1);
        assert!(cut.left_out.is_empty() && cut.newest.is_none() && cut.empty.is_empty());
    }

    #[test]
    fn two_moments_share_the_budget_left_after_their_own_windows_in_equal_steps() {
        let text = spaced_log("2026-10-27 02:00:00", 7200, 1);
        let early = moment("2026-10-27 02:30:00", "2026-10-27 02:30:59");
        let late = moment("2026-10-27 03:30:00", "2026-10-27 03:30:59");
        let cut = cut_around_moments(
            &text,
            period_of(&text),
            &[early, late],
            APP_LEAD,
            APP_TAIL,
            REPORT_BUDGET_APP_LINES,
        );
        assert!(
            cut.lines.len() <= REPORT_BUDGET_APP_LINES,
            "{}",
            cut.lines.len()
        );
        for m in [early, late] {
            for line in lines_between(&text, m.start, m.end) {
                assert!(cut.lines.contains(&line), "own window line missing: {line}");
            }
        }
        // the full 5 min lead does not fit: both leads shrink to the same step (180 s of 300 s)
        for m in [early, late] {
            let in_lead = |secs: i64| {
                let at = m.start - ChronoDuration::seconds(secs);
                cut.lines.iter().any(|line| stamp_of(line) == at)
            };
            assert!(in_lead(180) && !in_lead(181), "lead of {:?}", m.start);
        }
        assert_eq!(cut.shown.len(), 2);
        assert!(cut.left_out.is_empty());
    }

    #[test]
    fn moments_with_overlapping_windows_are_one_reserved_window() {
        let text = spaced_log("2026-10-27 02:00:00", 7200, 1);
        let a = moment("2026-10-27 02:30:00", "2026-10-27 02:30:59");
        let b = moment("2026-10-27 02:30:30", "2026-10-27 02:31:29");
        let cut = cut_around_moments(
            &text,
            period_of(&text),
            &[a, b],
            APP_LEAD,
            APP_TAIL,
            REPORT_BUDGET_APP_LINES,
        );
        // 90 own lines + the full 300 s lead + the full 180 s tail
        assert_eq!(cut.lines.len(), 90 + 300 + 180);
        assert_eq!(cut.shown.len(), 1);
        assert!(cut.left_out.is_empty());
    }

    #[test]
    fn the_oldest_drop_that_does_not_fit_is_named_and_the_newer_ones_stay_whole() {
        // three drops of 300 own lines each, budget 700: the oldest is left out with its count
        let text = spaced_log("2026-10-27 00:00:00", 14400, 1);
        let m1 = moment("2026-10-27 01:00:00", "2026-10-27 01:04:59");
        let m2 = moment("2026-10-27 02:00:00", "2026-10-27 02:04:59");
        let m3 = moment("2026-10-27 03:00:00", "2026-10-27 03:04:59");
        let cut = cut_around_moments(
            &text,
            period_of(&text),
            &[m1, m2, m3],
            APP_LEAD,
            APP_TAIL,
            REPORT_BUDGET_APP_LINES,
        );
        assert_eq!(cut.left_out, vec![(m1.start, 300)]);
        assert!(cut.lines.len() <= REPORT_BUDGET_APP_LINES);
        for m in [m2, m3] {
            for line in lines_between(&text, m.start, m.end) {
                assert!(cut.lines.contains(&line), "own window line missing: {line}");
            }
        }
        assert!(
            !cut.lines
                .iter()
                .any(|line| (m1.start..=m1.end).contains(&stamp_of(line))),
            "the left-out drop must not be half shown"
        );
    }

    #[test]
    fn twenty_near_drops_keep_all_their_own_windows_and_only_the_margins_shrink() {
        let text = spaced_log("2026-10-27 00:00:00", 7200, 1);
        let moments: Vec<Moment> = (0..20)
            .map(|n| {
                let start = naive("2026-10-27 00:10:00") + ChronoDuration::minutes(5 * n);
                Moment {
                    start,
                    end: start + ChronoDuration::seconds(9),
                }
            })
            .collect();
        let cut = cut_around_moments(
            &text,
            period_of(&text),
            &moments,
            APP_LEAD,
            APP_TAIL,
            REPORT_BUDGET_APP_LINES,
        );
        assert!(
            cut.lines.len() <= REPORT_BUDGET_APP_LINES,
            "{}",
            cut.lines.len()
        );
        assert!(cut.left_out.is_empty());
        for m in &moments {
            let own = lines_between(&text, m.start, m.end);
            assert_eq!(own.len(), 10);
            for line in own {
                assert!(cut.lines.contains(&line), "own window line missing: {line}");
            }
        }
    }

    #[test]
    fn a_drop_larger_than_the_budget_keeps_its_first_and_last_lines_and_names_the_inner_cut() {
        let text = spaced_log("2026-10-27 00:30:00", 5000, 1);
        let big = moment("2026-10-27 01:00:00", "2026-10-27 01:33:19");
        let cut = cut_around_moments(
            &text,
            period_of(&text),
            &[big],
            APP_LEAD,
            APP_TAIL,
            REPORT_BUDGET_APP_LINES,
        );
        assert_eq!(cut.lines.len(), 700);
        assert_eq!(stamp_of(&cut.lines[0]), big.start);
        assert_eq!(
            stamp_of(&cut.lines[349]),
            big.start + ChronoDuration::seconds(349)
        );
        assert_eq!(
            stamp_of(&cut.lines[350]),
            big.start + ChronoDuration::seconds(1650)
        );
        assert_eq!(stamp_of(cut.lines.last().unwrap()), big.end);
        let inner: Vec<&LineCut> = cut
            .cuts
            .iter()
            .filter(|c| c.inside_moment.is_some())
            .collect();
        assert_eq!(inner.len(), 1);
        assert_eq!(inner[0].inside_moment, Some(big.start));
        assert_eq!(inner[0].lines, 1300);
        assert_eq!(inner[0].from, big.start + ChronoDuration::seconds(350));
        assert_eq!(inner[0].to, big.start + ChronoDuration::seconds(1649));
        assert!(cut.left_out.is_empty());
    }

    #[test]
    fn a_period_without_moments_keeps_the_newest_lines_and_says_so() {
        let text = spaced_log("2026-10-27 10:00:00", 1000, 1);
        let cut = cut_around_moments(
            &text,
            period_of(&text),
            &[],
            APP_LEAD,
            APP_TAIL,
            REPORT_BUDGET_APP_LINES,
        );
        assert_eq!(cut.lines.len(), 700);
        assert!(cut.lines[0].ends_with("line-00300"));
        assert!(cut.lines[699].ends_with("line-00999"));
        assert_eq!(cut.newest, Some(700));
        assert_eq!(cut.shown.len(), 1);
    }

    #[test]
    fn a_log_that_fits_the_budget_is_shown_whole_without_a_cut() {
        let text = spaced_log("2026-10-27 10:00:00", 100, 1);
        let cut = cut_around_moments(
            &text,
            period_of(&text),
            &[moment("2026-10-27 10:00:50", "2026-10-27 10:00:55")],
            APP_LEAD,
            APP_TAIL,
            REPORT_BUDGET_APP_LINES,
        );
        assert_eq!(cut.lines.len(), 100);
        assert!(cut.cuts.is_empty() && cut.left_out.is_empty() && cut.newest.is_none());
    }

    #[test]
    fn a_moment_with_no_line_of_its_own_is_reported_empty() {
        let text = spaced_log("2026-10-27 10:00:00", 1000, 1);
        let gone = moment("2026-10-27 11:00:00", "2026-10-27 11:00:30");
        let cut = cut_around_moments(
            &text,
            (naive("2026-10-27 09:00:00"), naive("2026-10-27 12:00:00")),
            &[gone],
            CORE_LEAD,
            CORE_TAIL,
            REPORT_BUDGET_CORE_LINES,
        );
        assert_eq!(cut.empty, vec![gone.start]);
    }

    #[test]
    fn period_lines_keep_the_period_and_the_continuations_of_its_lines() {
        let text = "[2026-10-27 09:50:00] [INFO] too early\n\
                    stray line of the early entry\n\
                    [2026-10-27 10:10:00] [INFO] inside\n\
                    continuation of the inside entry\n\
                    [2026-10-27 11:20:00] [INFO] too late\n\
                    stray line of the late entry\n";
        let lines = period_lines(
            text,
            naive("2026-10-27 10:00:00"),
            naive("2026-10-27 11:00:00"),
        );
        let texts: Vec<&str> = lines.iter().map(|(_, line)| *line).collect();
        assert_eq!(
            texts,
            vec![
                "[2026-10-27 10:10:00] [INFO] inside",
                "continuation of the inside entry",
            ]
        );
    }

    #[test]
    fn the_cut_notes_name_the_range_every_cut_and_every_drop_left_out() {
        let mut input = base_input();
        input.app_log = LogLines {
            lines: vec!["[2026-10-27 10:10:00] [INFO] kept".to_string()],
            shown: vec![(naive("2026-10-27 10:05:00"), naive("2026-10-27 10:12:00"))],
            cuts: vec![
                LineCut {
                    lines: 40,
                    from: naive("2026-10-27 10:00:00"),
                    to: naive("2026-10-27 10:04:59"),
                    inside_moment: None,
                },
                LineCut {
                    lines: 1300,
                    from: naive("2026-10-27 10:06:00"),
                    to: naive("2026-10-27 10:09:00"),
                    inside_moment: Some(naive("2026-10-27 10:05:30")),
                },
            ],
            left_out: vec![(naive("2026-10-27 09:30:00"), 300)],
            ..LogLines::default()
        };
        let ru = assemble_report(&input, true);
        assert!(ru.contains("показано: 2026-10-27 10:05:00 +05:00"), "{ru}");
        assert!(
            ru.contains(
                "вырезано строк: 40, между 2026-10-27 10:00:00 +05:00 и 2026-10-27 10:04:59 +05:00"
            ),
            "{ru}"
        );
        assert!(
            ru.contains("внутри сбоя в 2026-10-27 10:05:30 +05:00 вырезано строк: 1300, между 2026-10-27 10:06:00 +05:00 и 2026-10-27 10:09:00 +05:00"),
            "{ru}"
        );
        assert!(
            ru.contains("сбой в 2026-10-27 09:30:00 +05:00 не показан, не поместилось строк: 300"),
            "{ru}"
        );
        let en = assemble_report(&input, false);
        assert!(
            en.contains("shown: 2026-10-27 10:05:00 +05:00 to 2026-10-27 10:12:00 +05:00"),
            "{en}"
        );
        assert!(
            en.contains(
                "40 lines cut between 2026-10-27 10:00:00 +05:00 and 2026-10-27 10:04:59 +05:00"
            ),
            "{en}"
        );
        assert!(
            en.contains("1300 lines cut inside the drop at 2026-10-27 10:05:30 +05:00 between 2026-10-27 10:06:00 +05:00 and 2026-10-27 10:09:00 +05:00"),
            "{en}"
        );
        assert!(
            en.contains("the drop at 2026-10-27 09:30:00 +05:00 is not shown: 300 lines did not fit the report"),
            "{en}"
        );
        assert!(!en.contains("8000"), "the fixed 8000 text is gone\n{en}");
    }

    #[test]
    fn a_period_without_moments_says_the_newest_lines_are_shown() {
        let mut input = base_input();
        input.core_log.newest = Some(500);
        let ru = assemble_report(&input, true);
        assert!(ru.contains("показаны последние 500 строк периода"), "{ru}");
        let en = assemble_report(&input, false);
        assert!(
            en.contains("the newest 500 lines of the period are shown"),
            "{en}"
        );
    }

    #[test]
    fn a_drop_in_the_middle_of_a_long_log_survives_the_cut_and_the_note_names_it() {
        // L-16: replaces the test that pinned the tail cut. The drop line must be in the report.
        let text = spaced_log("2026-10-27 00:00:00", 3000, 7).replace(
            "[2026-10-27 03:00:01] line-01543",
            "[2026-10-27 03:00:01] tunnel lost at the marker",
        );
        let drop = moment("2026-10-27 02:59:30", "2026-10-27 03:00:30");
        let mut input = base_input();
        input.app_log = cut_around_moments(
            &text,
            period_of(&text),
            &[drop],
            APP_LEAD,
            APP_TAIL,
            REPORT_BUDGET_APP_LINES,
        )
        .into();
        let report = assemble_report(&input, false);
        assert!(report.contains("tunnel lost at the marker"), "{report}");
        assert!(
            !report.contains("line-02999"),
            "the newest line is not kept"
        );
        assert!(report.contains("lines cut between"), "{report}");
    }

    #[test]
    fn report_starts_with_the_header_and_has_the_sections_in_order() {
        let text = assemble_report(&base_input(), false);
        assert!(text.starts_with("TrustTunnel incident report"), "{text}");
        assert!(
            text.contains("Created: 2026-10-27 11:00:05 +05:00"),
            "{text}"
        );
        assert!(text.contains("UTC+05:00"), "{text}");
        assert!(
            text.contains("Period: 2026-10-27 10:00:05 +05:00 to 2026-10-27 11:00:05 +05:00"),
            "{text}"
        );
        assert!(
            text.contains("Version: 3.2.0, build label: a1b2c3"),
            "{text}"
        );
        let mut last = 0;
        for title in [
            "== Settings ==",
            "== Drops ==",
            "== Server journal ==",
            "== App log ==",
            "== Core log ==",
        ] {
            let at = text
                .find(title)
                .unwrap_or_else(|| panic!("{title}\n{text}"));
            assert!(at > last, "{title} is out of order\n{text}");
            last = at;
        }
    }

    #[test]
    fn russian_report_uses_the_fixed_russian_titles() {
        let text = assemble_report(&base_input(), true);
        assert!(text.contains("Период: 2026-10-27 10:00:05 +05:00 — 2026-10-27 11:00:05 +05:00"));
        for title in [
            "== Настройки ==",
            "== Сбои ==",
            "== Журнал сервера ==",
            "== Журнал приложения ==",
            "== Журнал ядра ==",
        ] {
            assert!(text.contains(title), "{title}\n{text}");
        }
    }

    #[test]
    fn log_lines_carry_the_pc_offset_and_are_redacted() {
        let mut input = base_input();
        input.app_log = logs(&[
            "[2026-10-27 10:10:00] [INFO] connected to 203.0.113.7:443",
            "continuation line of the entry",
        ]);
        let text = assemble_report(&input, false);
        assert!(
            text.contains("[2026-10-27 10:10:00 +05:00] [INFO] connected to"),
            "{text}"
        );
        assert!(text.contains("continuation line of the entry"), "{text}");
        assert!(!text.contains("203.0.113.7"), "{text}");
    }

    #[test]
    fn build_label_outside_letters_digits_or_over_12_chars_is_dropped() {
        assert_eq!(
            clean_build_label(Some("a1B2c3")),
            Some("a1B2c3".to_string())
        );
        assert_eq!(
            clean_build_label(Some("abcdefghijkl")),
            Some("abcdefghijkl".to_string())
        );
        assert_eq!(clean_build_label(Some("abcdefghijklm")), None);
        assert_eq!(clean_build_label(Some("ab-12")), None);
        assert_eq!(clean_build_label(Some("a b")), None);
        assert_eq!(clean_build_label(Some("")), None);
        assert_eq!(clean_build_label(None), None);
        let mut input = base_input();
        input.build_label = Some("bad label!".to_string());
        assert!(!assemble_report(&input, false).contains("bad label"));
    }

    #[test]
    fn report_file_name_follows_the_created_time() {
        let result = render_result(&base_input(), false);
        assert_eq!(result.file_name, "trusttunnel-report-20261027-1100.txt");
        assert!(!result.full_logs_off);
    }

    fn drop_entry(id: &str, at: &str, server: &str, landed: Option<&str>) -> DropEntry {
        use crate::drop_journal::{DropAction, DropCause, DropKind};
        DropEntry {
            id: id.to_string(),
            at: at.to_string(),
            kind: DropKind::Drop,
            server_id: Some(server.to_string()),
            protocol: Some(ProtocolInUse::Http3),
            session_secs: Some(65),
            cause: DropCause::TunnelLost,
            action: DropAction::Failover,
            landed_server_id: landed.map(str::to_string),
            gone_ms: Some(2300),
        }
    }

    fn request_for(period: ReportPeriod) -> ReportRequest {
        ReportRequest {
            period,
            include_server_journal: false,
            build_label: None,
        }
    }

    #[test]
    fn drop_period_reaches_15_minutes_before_and_after_the_drop() {
        let journal = [
            drop_entry("aa11", "2026-10-27T09:00:00.000+05:00", "srv-a", None),
            drop_entry(
                "bb22",
                "2026-10-27T10:30:00.000+05:00",
                "srv-a",
                Some("srv-b"),
            ),
        ];
        let period = ReportPeriod::Drop {
            drop_id: "bb22".to_string(),
        };
        let (start, end) = resolve_period(&period, Local::now(), &journal).unwrap();
        assert_eq!(start, dt("2026-10-27T10:15:00+05:00"));
        // LS-10: the end is 15 minutes after the drop ended (its start plus the 2.3 s gone).
        assert_eq!(end, dt("2026-10-27T10:45:02.300+05:00"));
    }

    #[test]
    fn a_long_drop_window_ends_15_minutes_after_the_drop_ended() {
        let mut long = drop_entry("bb22", "2026-10-27T10:30:00.000+05:00", "srv-a", None);
        long.gone_ms = Some(6 * 60 * 1000);
        let period = ReportPeriod::Drop {
            drop_id: "bb22".to_string(),
        };
        let (start, end) =
            resolve_period(&period, Local::now(), std::slice::from_ref(&long)).unwrap();
        assert_eq!(start, dt("2026-10-27T10:15:00+05:00"));
        assert_eq!(end, dt("2026-10-27T10:51:00+05:00"));
        // A drop without a known gone time keeps the start as its anchor.
        long.gone_ms = None;
        let (_, end) = resolve_period(&period, Local::now(), &[long]).unwrap();
        assert_eq!(end, dt("2026-10-27T10:45:00+05:00"));
    }

    #[test]
    fn an_unknown_drop_id_is_refused_with_a_code() {
        let journal = [drop_entry(
            "aa11",
            "2026-10-27T09:00:00.000+05:00",
            "srv-a",
            None,
        )];
        let period = ReportPeriod::Drop {
            drop_id: "cc33".to_string(),
        };
        assert_eq!(
            resolve_period(&period, Local::now(), &journal).unwrap_err(),
            "REPORT_DROP_UNKNOWN"
        );
    }

    #[test]
    fn a_drop_behind_a_flood_of_near_drops_still_resolves_its_period() {
        use crate::drop_journal::{all_resolved_at, append_at, DropKind};
        let dir =
            std::env::temp_dir().join(format!("tt-report-flood-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("drops.log");
        let mut slot = None;
        append_at(
            &path,
            &mut slot,
            &drop_entry("aa11", "2026-10-27T09:00:00.000+05:00", "srv-a", None),
        )
        .unwrap();
        // Well past the 500 newest entries the report once read.
        for i in 0..700 {
            let mut near = drop_entry(
                &format!("n{i}"),
                "2026-10-27T10:00:00.000+05:00",
                "srv-a",
                None,
            );
            near.kind = DropKind::NearDrop;
            append_at(&path, &mut slot, &near).unwrap();
        }
        drop(slot);
        let mut chronological = all_resolved_at(&path, &[]);
        chronological.reverse();
        let period = ReportPeriod::Drop {
            drop_id: "aa11".to_string(),
        };
        let (start, _) = resolve_period(&period, Local::now(), &chronological).unwrap();
        assert_eq!(start, dt("2026-10-27T08:45:00+05:00"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_drop_id_that_is_not_a_plain_id_is_refused_before_any_read() {
        let too_long = "a".repeat(41);
        for bad in [
            "",
            "../x",
            "AA11",
            "aa 11",
            "aa11\n",
            "a:b",
            too_long.as_str(),
        ] {
            let period = ReportPeriod::Drop {
                drop_id: bad.to_string(),
            };
            assert_eq!(
                validate_request(&request_for(period.clone())).unwrap_err(),
                "REPORT_BAD_REQUEST",
                "{bad:?}"
            );
            // Even with an empty journal the answer is the syntax refusal, never "unknown".
            assert_eq!(
                resolve_period(&period, Local::now(), &[]).unwrap_err(),
                "REPORT_BAD_REQUEST",
                "{bad:?}"
            );
        }
        let period = ReportPeriod::Drop {
            drop_id: "0123456789abcdef0123456789abcdef".to_string(),
        };
        assert!(validate_request(&request_for(period)).is_ok());
    }

    #[test]
    fn the_period_shapes_on_the_wire_are_the_documented_kebab_names() {
        let drop: ReportPeriod =
            serde_json::from_str(r#"{"kind":"drop","dropId":"ab12"}"#).unwrap();
        assert_eq!(
            drop,
            ReportPeriod::Drop {
                drop_id: "ab12".to_string()
            }
        );
        for (wire, want) in [
            ("last-hour", ReportPeriod::LastHour),
            ("last6h", ReportPeriod::Last6h),
            ("last24h", ReportPeriod::Last24h),
        ] {
            let parsed: ReportPeriod =
                serde_json::from_str(&format!(r#"{{"kind":"{wire}"}}"#)).unwrap();
            assert_eq!(parsed, want);
        }
    }

    #[test]
    fn full_logs_off_says_only_the_drop_journal_is_included_and_how_to_switch_on() {
        let mut input = base_input();
        input.full_logs = false;
        input.app_log = LogLines::default();
        input.core_log = LogLines::default();
        let en = assemble_report(&input, false);
        assert!(en.contains("only the drop journal"), "{en}");
        assert!(en.contains("Collect logs"), "{en}");
        let ru = assemble_report(&input, true);
        assert!(ru.contains("только журнал сбоев"), "{ru}");
        assert!(ru.contains("«Собирать логи»"), "{ru}");
        assert!(render_result(&input, false).full_logs_off);
        // With the logs on the note is absent.
        assert!(!assemble_report(&base_input(), false).contains("only the drop journal"));
    }

    #[test]
    fn drops_section_lists_the_drops_in_plain_words_with_their_time() {
        let mut input = base_input();
        input.drops = vec![DropLine {
            at: dt("2026-10-27T10:30:00+05:00"),
            text: "Server: «Home», connection dropped.".to_string(),
        }];
        let text = assemble_report(&input, false);
        assert!(
            text.contains("2026-10-27 10:30:00 +05:00 Server: «Home», connection dropped."),
            "{text}"
        );
        assert!(assemble_report(&base_input(), false)
            .contains("No drops were recorded in this period."));
    }

    #[test]
    fn a_connection_that_is_down_right_now_is_said() {
        let mut input = base_input();
        input.down_since = DateTime::parse_from_rfc3339("2026-10-27T10:59:40+05:00").ok();
        let ru = assemble_report(&input, true);
        assert!(
            ru.contains("2026-10-27 10:59:40 +05:00 Связь оборвалась и ещё не восстановлена."),
            "{ru}"
        );
        assert!(!ru.contains("не записано"), "{ru}");
    }

    #[test]
    fn drops_section_prints_a_near_drop_in_its_own_words() {
        use crate::drop_journal::{DropAction, DropCause, DropKind};
        let entry = DropEntry {
            id: "n1".to_string(),
            at: "2026-10-27T10:30:00+05:00".to_string(),
            kind: DropKind::NearDrop,
            server_id: None,
            protocol: Some(ProtocolInUse::Http3),
            session_secs: Some(600),
            cause: DropCause::TunnelLost,
            action: DropAction::KeptSession,
            landed_server_id: None,
            gone_ms: Some(31_000),
        };
        let mut input = base_input();
        input.drops = collect_drop_lines(&[entry], &[], true);
        let ru = assemble_report(&input, true);
        assert!(
            ru.contains("почти обрыв: проверки не проходили 31,0 с, соединение сохранилось."),
            "{ru}"
        );
        assert!(!ru.contains("обрыв связи"), "{ru}");
        let mut input_en = base_input();
        input_en.drops = collect_drop_lines(
            &[DropEntry {
                id: "n2".to_string(),
                at: "2026-10-27T10:30:00+05:00".to_string(),
                kind: DropKind::NearDrop,
                server_id: None,
                protocol: None,
                session_secs: None,
                cause: DropCause::TunnelLost,
                action: DropAction::KeptSession,
                landed_server_id: None,
                gone_ms: Some(31_000),
            }],
            &[],
            false,
        );
        let en = assemble_report(&input_en, false);
        assert!(en.contains("near-drop: probes failed for 31.0 s"), "{en}");
        assert!(!en.contains("connection dropped"), "{en}");
    }

    #[test]
    fn mask_user_paths_hides_the_account_segment_only() {
        assert_eq!(
            mask_user_paths(r"opened C:\Users\Alice\AppData\Roaming\x.toml ok"),
            r"opened C:\Users\***\AppData\Roaming\x.toml ok"
        );
        assert_eq!(mask_user_paths("see /home/alice/x"), "see /home/***/x");
        assert_eq!(
            mask_user_paths("see /Users/Bob/Library"),
            "see /Users/***/Library"
        );
        assert_eq!(
            mask_user_paths("C:/Users/Alice Smith/AppData"),
            "C:/Users/***/AppData"
        );
        assert_eq!(
            mask_user_paths(r"escaped C:\\Users\\Alice\\x"),
            r"escaped C:\\Users\\***\\x"
        );
        assert_eq!(
            mask_user_paths("in /home/alice, retrying"),
            "in /home/*** retrying"
        );
        assert_eq!(mask_user_paths("no path here"), "no path here");
    }

    #[test]
    fn a_two_word_profile_name_without_a_separator_is_masked_whole() {
        // Invented name. No separator follows it, so the mask runs to the colon.
        assert_eq!(
            mask_user_paths(r"C:\Users\Bob Roe: access denied"),
            r"C:\Users\***: access denied"
        );
        // No colon either: the mask runs to the end of the line, the next line stays.
        assert_eq!(
            mask_user_paths("open C:\\Users\\Bob Roe failed\nnext line"),
            "open C:\\Users\\***\nnext line"
        );
        // A separator beyond the name limit does not count as the end of the name.
        let far = format!(r"C:\Users\Bob Roe: {}\x", "a".repeat(NAME_MAX_CHARS + 8));
        let masked = mask_user_paths(&far);
        assert!(masked.starts_with(r"C:\Users\***: "), "{masked}");
        assert!(!masked.contains("Roe"), "{masked}");
    }

    #[test]
    fn server_names_appear_on_one_line_each() {
        let mut input = base_input();
        input.servers = vec![ServerSettings {
            name: "Home\nserver\r\nnumber two".to_string(),
            readable: true,
            ..ServerSettings::default()
        }];
        let text = assemble_report(&input, false);
        assert!(text.contains("Server «Home server  number two»:"), "{text}");
    }

    #[test]
    fn report_spy_never_leaks_secrets_paths_or_addresses() {
        let secret_lines = [
            "password = hunter2",
            "Proxy-Authorization: Basic dXNlcjpwYXNz",
            "token Bearer abc.def.ghijk",
            r"loaded C:\Users\Alice\AppData\Roaming\x.toml",
            "loaded /home/alice/x",
            "peer 203.0.113.7 port 443",
            "peer 2001:db8::7 port 443",
            "link tt://SECRETLINKPAYLOAD end",
            "gateway aa:bb:cc:dd:ee:ff",
        ];
        let stamped: Vec<String> = secret_lines
            .iter()
            .map(|line| format!("[2026-10-27 10:10:00] [INFO] {line}"))
            .collect();
        let mut input = base_input();
        input.app_log.lines = stamped.clone();
        input.core_log.lines = stamped;
        input.drops = vec![DropLine {
            at: dt("2026-10-27T10:30:00+05:00"),
            text: "Server: «203.0.113.7 password=hunter2», dropped. C:\\Users\\Alice\\x"
                .to_string(),
        }];
        input.servers = vec![ServerSettings {
            name: "Home 203.0.113.7\nsecond".to_string(),
            readable: true,
            ..ServerSettings::default()
        }];
        input.server_journal = ServerJournalPart::Sections(vec![ServerSection {
            label: SectionLabel::Server("srv /home/alice/x".to_string()),
            outcome: ServerOutcome::Journal {
                text: secret_lines
                    .iter()
                    .map(|line| format!("2026-10-27 10:10:00 +05:00 {line}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                skew_secs: None,
                skew_note: false,
                unread: Vec::new(),
            },
        }]);
        for ru in [false, true] {
            let text = assemble_report(&input, ru);
            for needle in [
                "hunter2",
                "dXNlcjpwYXNz",
                "abc.def.ghijk",
                "Alice",
                "alice",
                "203.0.113.7",
                "2001:db8::7",
                "SECRETLINKPAYLOAD",
                "aa:bb:cc:dd:ee:ff",
            ] {
                assert!(!text.contains(needle), "{needle} leaked (ru={ru})\n{text}");
            }
            // The redaction must not eat the surrounding report.
            assert!(
                text.contains("[2026-10-27 10:10:00 +05:00] [INFO]"),
                "{text}"
            );
            assert!(text.contains("2026-10-27 10:10:00 +05:00 "), "{text}");
        }
    }

    // ── Server journals (Task 3) ────────────────────────────────────────────────────────────────

    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    type BoxFetch = Pin<Box<dyn Future<Output = Result<FetchedJournal, FetchError>>>>;
    type CallLog = Arc<Mutex<Vec<(FetchTarget, bool)>>>;

    #[derive(Clone)]
    enum Behavior {
        Journal {
            text: &'static str,
            skew: Option<i64>,
            note: bool,
            exit: Option<&'static str>,
        },
        NoAccess,
        Failed,
        Refused,
        Hangs,
    }

    fn config(path: &str) -> FetchTarget {
        FetchTarget::Config {
            path: path.to_string(),
        }
    }

    fn host(name: &str) -> FetchTarget {
        FetchTarget::Host {
            host: name.to_string(),
        }
    }

    fn server(name: &str, path: &str) -> ServerRef {
        ServerRef {
            name: name.to_string(),
            path: path.to_string(),
        }
    }

    fn journal(text: &'static str) -> Behavior {
        Behavior::Journal {
            text,
            skew: None,
            note: false,
            exit: None,
        }
    }

    /// An injected fetcher: answers by target, records every call and whether it asked for the exit.
    fn fetcher(
        table: Vec<(FetchTarget, Behavior)>,
        calls: CallLog,
    ) -> impl Fn(FetchTarget, bool) -> BoxFetch {
        move |target, want_exit| {
            calls.lock().unwrap().push((target.clone(), want_exit));
            let behavior = table
                .iter()
                .find(|(known, _)| *known == target)
                .map(|(_, behavior)| behavior.clone())
                .unwrap_or(Behavior::NoAccess);
            Box::pin(async move {
                match behavior {
                    Behavior::Journal {
                        text,
                        skew,
                        note,
                        exit,
                    } => Ok(FetchedJournal {
                        journal: crate::ssh::server::server_journal::RenderedJournal {
                            text: text.to_string(),
                            skew_secs: skew,
                            skew_note: note,
                            truncated: false,
                        },
                        exit_host: exit.map(str::to_string).filter(|_| want_exit),
                        unread: Vec::new(),
                    }),
                    Behavior::NoAccess => Err(FetchError::NoAccess),
                    Behavior::Failed => Err(FetchError::ConnectFailed),
                    Behavior::Refused => Err(FetchError::ReadFailed),
                    Behavior::Hangs => {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        Err(FetchError::ConnectFailed)
                    }
                }
            })
        }
    }

    async fn run(
        servers: &[ServerRef],
        table: Vec<(FetchTarget, Behavior)>,
    ) -> (Vec<ServerSection>, CallLog) {
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let sections = collect_server_sections(
            servers,
            Duration::from_millis(60),
            fetcher(table, calls.clone()),
        )
        .await;
        (sections, calls)
    }

    fn with_sections(sections: Vec<ServerSection>) -> ReportInput {
        let mut input = base_input();
        input.server_journal = ServerJournalPart::Sections(sections);
        input
    }

    /// The report with the «Server journal» section cut out.
    fn without_server_part(text: &str) -> String {
        let mut skipping = false;
        let mut kept = Vec::new();
        for line in text.lines() {
            if line == "== Server journal ==" || line == "== Журнал сервера ==" {
                skipping = true;
                continue;
            }
            if skipping && line.starts_with("== ") {
                skipping = false;
            }
            if !skipping {
                kept.push(line);
            }
        }
        kept.join("\n")
    }

    #[test]
    fn targets_for_a_drop_are_its_server_and_the_server_it_landed_on() {
        let moved = drop_entry(
            "aa11",
            "2026-10-27T10:30:00.000+05:00",
            "srv-a",
            Some("srv-b"),
        );
        let period = ReportPeriod::Drop {
            drop_id: "aa11".to_string(),
        };
        assert_eq!(
            targets_for(&period, std::slice::from_ref(&moved), Some("srv-d")),
            vec!["srv-a".to_string(), "srv-b".to_string()]
        );
        let stayed = drop_entry("bb22", "2026-10-27T10:31:00.000+05:00", "srv-a", None);
        let period = ReportPeriod::Drop {
            drop_id: "bb22".to_string(),
        };
        assert_eq!(
            targets_for(&period, &[moved, stayed], None),
            vec!["srv-a".to_string()]
        );
        let unknown = ReportPeriod::Drop {
            drop_id: "cc33".to_string(),
        };
        assert!(targets_for(&unknown, &[], Some("srv-d")).is_empty());
    }

    #[test]
    fn targets_for_a_ready_period_are_the_drop_servers_then_the_live_one_without_duplicates() {
        let on_a = drop_entry("aa11", "2026-10-27T10:00:00.000+05:00", "srv-a", None);
        let on_c = drop_entry("bb22", "2026-10-27T10:10:00.000+05:00", "srv-c", None);
        let again_a = drop_entry("cc33", "2026-10-27T10:20:00.000+05:00", "srv-a", None);
        assert_eq!(
            targets_for(
                &ReportPeriod::LastHour,
                &[on_a.clone(), on_c.clone(), again_a],
                Some("srv-d")
            ),
            vec![
                "srv-a".to_string(),
                "srv-c".to_string(),
                "srv-d".to_string()
            ]
        );
        // The live server is one of the drop servers: listed once, at its first place.
        assert_eq!(
            targets_for(&ReportPeriod::Last6h, &[on_a, on_c], Some("srv-a")),
            vec!["srv-a".to_string(), "srv-c".to_string()]
        );
        assert_eq!(
            targets_for(&ReportPeriod::Last24h, &[], Some("srv-d")),
            vec!["srv-d".to_string()]
        );
        assert!(targets_for(&ReportPeriod::Last24h, &[], None).is_empty());
    }

    #[test]
    fn a_drop_that_was_not_over_when_the_period_began_belongs_to_it() {
        let now = DateTime::parse_from_rfc3339("2026-10-27T12:00:00+05:00")
            .unwrap()
            .with_timezone(&Local);
        let drop = |id: &str, gone_ms: u64| DropEntry {
            gone_ms: Some(gone_ms),
            ..drop_entry(id, "2026-10-27T10:59:00+05:00", "srv-a", None)
        };
        let drops = [drop("aa11", 59_000), drop("bb22", 61_000)];
        let involved = involve(&ReportPeriod::LastHour, now, &drops, &[], None).unwrap();
        let ids: Vec<&str> = involved.in_period.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["bb22"]);

        // The logs of the report begin with the period all the same.
        let cut = cut_log(
            "[2026-10-27 10:59:30] before\n[2026-10-27 11:00:01] inside\n",
            (naive("2026-10-27 11:00:00"), naive("2026-10-27 12:00:00")),
            &[Moment {
                start: naive("2026-10-27 10:59:00"),
                end: naive("2026-10-27 11:00:01"),
            }],
            &[],
            (APP_LEAD, APP_TAIL),
            10,
        );
        assert_eq!(cut.lines, ["[2026-10-27 11:00:01] inside"]);
    }

    fn entry(id: &str, name: &str, path: &str) -> crate::commands::manifest::ConfigEntry {
        crate::commands::manifest::ConfigEntry {
            id: id.to_string(),
            name: name.to_string(),
            path: path.to_string(),
            order: 0,
            last_used: false,
            copy: false,
        }
    }

    #[test]
    fn the_dialog_list_names_each_involved_server_and_whether_ssh_access_is_saved() {
        let configs = [
            entry("id-a", "Alpha", "path-a"),
            entry("id-b", "Beta", "path-b"),
        ];
        let ids = [
            "id-b".to_string(),
            "id-gone".to_string(),
            "id-a".to_string(),
        ];
        let views = target_views(&ids, &configs, &|path| path == "path-b");
        assert_eq!(
            views,
            vec![
                ReportTarget {
                    config_id: "id-b".to_string(),
                    name: "Beta".to_string(),
                    has_ssh_access: true,
                },
                ReportTarget {
                    config_id: "id-a".to_string(),
                    name: "Alpha".to_string(),
                    has_ssh_access: false,
                },
            ]
        );
        let wire = serde_json::to_value(&views[0]).unwrap();
        assert_eq!(wire["configId"], "id-b");
        assert_eq!(wire["hasSshAccess"], true);
    }

    // ── SR-02: the Windows account name and SID stay out of the report ─────────────────────────

    #[test]
    fn the_server_host_and_the_personal_dns_are_labelled_in_every_section() {
        let line = "SNI vpn.example.com, VPN.EXAMPLE.COM. and vpn.example.com:443 via https://doh.example.test/dns-query/0123456789abcdef";
        let stamped = format!("[2026-10-27 10:10:00] [INFO] {line}");
        let mut input = base_input();
        input.labels = LabelSeeds {
            servers: vec![("Home".to_string(), vec!["vpn.example.com".to_string()])],
            personal_dns: vec!["https://doh.example.test/dns-query/0123456789abcdef".to_string()],
            ..LabelSeeds::default()
        };
        input.app_log.lines = vec![stamped.clone()];
        input.core_log.lines = vec![stamped];
        input.servers = vec![ServerSettings {
            name: "Home".to_string(),
            readable: true,
            ..ServerSettings::default()
        }];
        input.drops = vec![DropLine {
            at: dt("2026-10-27T10:30:00+05:00"),
            text: "Server «Home» dropped, vpn.example.com did not answer".to_string(),
        }];
        input.server_journal = ServerJournalPart::Sections(vec![ServerSection {
            label: SectionLabel::Server("Home".to_string()),
            outcome: ServerOutcome::Journal {
                text: format!("2026-10-27 10:10:00 +05:00 {line}"),
                skew_secs: None,
                skew_note: false,
                unread: Vec::new(),
            },
        }]);
        for ru in [true, false] {
            let text = assemble_report(&input, ru);
            let lower = text.to_lowercase();
            for needle in ["vpn.example.com", "doh.example.test", "dns-query"] {
                assert!(
                    !lower.contains(needle),
                    "{needle} leaked (ru={ru})
{text}"
                );
            }
            let (server, dns) = if ru {
                ("сервер", "личный DNS")
            } else {
                ("server", "personal DNS")
            };
            // Drops, server journal, app log and core log each carry the labels.
            assert_eq!(text.matches(dns).count(), 3, "{text}");
            assert_eq!(
                text.matches(&format!("{server}, {server} and {server}"))
                    .count(),
                3,
                "{text}"
            );
            assert!(text.contains(&format!("{server} did not answer")), "{text}");
            // The server's display name is not a seed: the title keeps it.
            assert!(text.contains("«Home»"), "{text}");
        }
    }

    /// The longest run of hex digits in a text.
    fn longest_hex_run(text: &str) -> usize {
        let (mut longest, mut run) = (0, 0);
        for byte in text.bytes() {
            if byte.is_ascii_hexdigit() {
                run += 1;
                longest = longest.max(run);
            } else {
                run = 0;
            }
        }
        longest
    }

    #[test]
    fn report_spy_never_leaks_visited_sites_doh_paths_or_payloads() {
        // D-09 / L-06: one line of every real core line shape (RESEARCH Q6) and of the app-log
        // lines that carry hosts, built from reserved names and documentation addresses.
        let hex16 = "0a1b2c3d4e5f60718293a4b5c6d7e8f9";
        let hex517 = format!("{}0a1b2c3d4e", "0a1b2c3d4e5f6071".repeat(64));
        let drop_id = "9f8e7d6c5b4a39281706f5e4d3c2b1a0";
        let stamp = "[2026-10-27 10:10:00] 27.10.2026 10:10:00.123456 DEBUG [4242]";
        let shapes = [
            "TUNNEL pass_through_domain_lookup: [0] [L:30-R:49] Found domain in outgoing data: shop.example.net".to_string(),
            r#"TRUSTTUNNEL_CLIENT_APP operator (): [ROUTE] Final {"action":"tunnel","date":"2026-10-27T10:10:00Z","domain":"SHOP.example.net.","dst":"203.0.113.7:443","proto":"TCP","src":"192.0.2.10:57769"}"#.to_string(),
            "DOMAIN_FILTER match_domain: Matched excluded domain: news.test".to_string(),
            "DOMAIN_FILTER match_domain: Default-route group override matched domain: www.example.com".to_string(),
            "DOMAIN_FILTER match_domain: Explicit user rule matched domain: xn--80ak6aa92e.test".to_string(),
            "DOMAIN_FILTER add_resolved_tag: 203.0.113.7:443#chrome.exe -> shop.example.net".to_string(),
            "DOMAIN_FILTER match_tag: Cache hit: 203.0.113.7:443#chrome.exe -> host.example.com:443".to_string(),
            "DNS forwarder log_packet: [77] Upstream (https://doh.example.test/dns-query/0123456789abcdef) response:".to_string(),
            "ResponseCache get: Cache miss for key 1|1|1|www.example.com".to_string(),
            "VPN_DNS_RESOLVER resolve_queue: [3] name=www.example.com".to_string(),
            "DNS_HANDLER on_dns_request: [3] qname: WWW.EXAMPLE.COM. -> __vpn_dns_resolver__".to_string(),
            "NET_UTILS cache_session: 3 sessions remaining for SNI: vpn.example.com, QUIC: false".to_string(),
            "NET_UTILS pop_session_from_cache: 2 sessions remaining for SNI: VPN.EXAMPLE.COM:443, QUIC: false".to_string(),
            "TCPIP.UDPMNGR udp_cm_complete_connect_request: [id=1] rejecting connection".to_string(),
            format!("TUNNEL listener_handler: [0] Couldn't find domain name for suspect-to-be-exclusion connection, routing it as usual ({hex16})"),
            format!("TUNNEL listener_handler: [0] Couldn't find domain name for suspect-to-be-exclusion connection, routing it as usual ({hex517})"),
        ];
        let mut core: Vec<String> = shapes
            .iter()
            .map(|line| format!("{stamp} {line}"))
            .collect();
        // The multi-line DNS dumps and the fold summary carry no core prefix of their own.
        core.extend(
            [
                ";; www.example.com.\tIN\tA",
                "www.example.com.\t300\tIN\tA\t192.0.2.10",
                ".\t86400\tIN\tSOA\ta.root.example.net. nstld.example.net. 2026102700 1800 900 604800 86400",
                "alias.example.com.\t300\tIN\tCNAME\ttarget.example.com.",
            ]
            .map(str::to_string),
        );
        core.push("[2026-10-27 10:10:04] [fold] repeated x5 from 10:10:00 to 10:10:04: TUNNEL pass_through_domain_lookup: [0] [L:30-R:49] Found domain in outgoing data: shop.example.net".to_string());
        let app: Vec<String> = [
            "[connectivity] Tunnel probe https://news.test/ => OK",
            "[connectivity] probes: dnsfree-1 ok, host-2 failed",
            "ssh_key.generated host=vpn.example.com fingerprint=SHA256:abcdefABCDEF0123456789",
            "[tray] opened https://shop.example.net/page and checked Host.Example.Com:443",
        ]
        .iter()
        .map(|line| format!("[2026-10-27 10:10:00] [INFO] {line}"))
        .collect();
        let mut input = base_input();
        input.labels = LabelSeeds {
            servers: vec![("Home".to_string(), vec!["vpn.example.com".to_string()])],
            personal_dns: vec!["https://doh.example.test/dns-query/0123456789abcdef".to_string()],
            ..LabelSeeds::default()
        };
        input.core_log.lines = core.clone();
        input.app_log.lines = app;
        input.drops = vec![DropLine {
            at: dt("2026-10-27T10:30:00+05:00"),
            text: format!("Drop {drop_id}: server «Home» (vpn.example.com) lost the tunnel"),
        }];
        input.server_journal = ServerJournalPart::Sections(vec![ServerSection {
            label: SectionLabel::Server("Home".to_string()),
            outcome: ServerOutcome::Journal {
                text: format!(
                    "2026-10-27 10:10:00 +05:00 accepted connection to www.example.com:443 via VPN.example.com.\n\
                     2026-10-27 10:10:01 +05:00 payload ({hex16}) from shop.example.net"
                ),
                skew_secs: None,
                skew_note: false,
                unread: Vec::new(),
            },
        }]);
        for ru in [true, false] {
            let text = assemble_report(&input, ru);
            let lower = text.to_lowercase();
            for needle in [
                "example.com",
                "example.net",
                ".test",
                "xn--80ak6aa92e",
                "/dns-query/",
                "0123456789abcdef",
            ] {
                assert!(!lower.contains(needle), "{needle} leaked (ru={ru})\n{text}");
            }
            assert!(
                longest_hex_run(&text) < 40,
                "a long hex run survived (ru={ru})\n{text}"
            );
            let (site, server, dns, removed) = if ru {
                ("сайт-1", "сервер", "личный DNS", "(данные пакета удалены)")
            } else {
                ("site-1", "server", "personal DNS", "(packet data removed)")
            };
            for present in [site, server, dns, removed, drop_id, "dnsfree-1", "host-2"] {
                assert!(
                    text.contains(present),
                    "{present} missing (ru={ru})\n{text}"
                );
            }
            // The app's own names are not sites.
            for kept in ["TCPIP.UDPMNGR", "chrome.exe", "__vpn_dns_resolver__"] {
                assert!(text.contains(kept), "{kept} was labelled (ru={ru})\n{text}");
            }
            // One host, one label: www.example.com is site 1 where it first appears (the server
            // journal) and the same label in the core log, whatever its case, trailing dot or port.
            for shared in [
                format!("{site}:443"),
                format!("key 1|1|1|{site}"),
                format!("name={site}"),
                format!(";; {site}	IN	A"),
                format!("qname: {site} ->"),
            ] {
                assert!(
                    text.contains(&shared),
                    "{shared} missing (ru={ru})
{text}"
                );
            }
        }
        // The report is the only labelled copy: the raw log lines the input came from are intact.
        assert!(core[0].contains("shop.example.net"));
    }

    #[test]
    fn a_profile_names_its_hosts_user_and_dns_upstreams_to_hide() {
        let profile = "dns_upstreams = [\"tls://legacy.example.test\"]\n\
                       [endpoint]\nhostname = \"vpn.example.com\"\ncustom_sni = \"cdn.example.net\"\n\
                       username = \"alice\"\npassword = \"hunter2\"\n\
                       dns_upstreams = [\"https://doh.example.test/dns-query/0123456789abcdef\", \" \"]\n";
        let doc: DocumentMut = profile.parse().unwrap();
        let (hosts, user, dns) = profile_label_seeds(&doc);
        assert_eq!(hosts, ["vpn.example.com", "cdn.example.net"]);
        assert_eq!(user.as_deref(), Some("alice"));
        // The [endpoint] key wins over the legacy root key, like the core reads it.
        assert_eq!(dns, ["https://doh.example.test/dns-query/0123456789abcdef"]);
        let legacy: DocumentMut = "dns_upstreams = [\"tls://legacy.example.test\"]\n[endpoint]\nhostname = \"h.example.com\"\n"
            .parse()
            .unwrap();
        assert_eq!(
            profile_label_seeds(&legacy).2,
            ["tls://legacy.example.test"]
        );
        let bare: DocumentMut = "name = \"x\"\n".parse().unwrap();
        assert_eq!(profile_label_seeds(&bare), (Vec::new(), None, Vec::new()));
    }

    #[test]
    fn only_a_file_name_that_tells_the_login_or_the_host_is_hidden() {
        let hosts = ["vpn.example.com".to_string()];
        let stem = |path: &str, user: &str| telling_file_stem(path, Some(user), &hosts);
        assert_eq!(
            stem("C:\\data\\NL_TrustTunnel_Alice.toml", "alice").as_deref(),
            Some("NL_TrustTunnel_Alice")
        );
        assert_eq!(
            stem("C:\\data\\TrustTunnel_ivan_petrov.toml", "ivan.petrov").as_deref(),
            Some("TrustTunnel_ivan_petrov")
        );
        assert_eq!(
            stem("C:\\data\\vpn.example.com.toml", "alice").as_deref(),
            Some("vpn.example.com")
        );
        assert_eq!(stem("C:\\data\\client.toml", "alice"), None);
        assert_eq!(stem("C:\\data\\client.toml", "cl"), None, "too short");
    }

    /// Spy: the login in the file name of a profile, as an older activity log wrote it.
    #[test]
    fn the_archive_hides_the_login_in_the_file_name_of_a_profile() {
        // A profile is read only below the data folder.
        let dir =
            crate::ssh::user_data_dir().join(format!("tt-stem-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("a folder");
        let path = dir.join("NL_TrustTunnel_swiftfox.toml");
        std::fs::write(
            &path,
            "[endpoint]\nhostname = \"vpn.example.com\"\nusername = \"swiftfox\"\n",
        )
        .expect("a profile");
        let entry = crate::commands::manifest::ConfigEntry {
            id: "a".to_string(),
            name: "Дом".to_string(),
            path: path.to_string_lossy().into_owned(),
            order: 0,
            last_used: false,
            copy: false,
        };
        let redaction = ArchiveRedaction {
            account_names: Vec::new(),
            seeds: collect_label_seeds(&[&entry], &[]),
            ru: true,
        };
        let texts = [
            "[PING-DIAG] NL_TrustTunnel_swiftfox vpn.example.com:443\n",
            "autoconnect.connect_invoked path=C:\\data\\NL_TrustTunnel_swiftfox.toml\n",
        ]
        .map(str::to_string);
        for text in redact_archive_texts(&texts, &redaction) {
            assert!(!text.to_lowercase().contains("swiftfox"), "{text}");
            assert!(text.contains("сервер"), "{text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Spy: a profile without a name of its own is called after its login, and a line about a failed
    /// connect names it in a period that is about another server.
    #[test]
    fn the_report_hides_the_login_of_a_server_the_period_does_not_involve() {
        let dir =
            crate::ssh::user_data_dir().join(format!("tt-other-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("a folder");
        let profile = |id: &str, name: &str, login: &str| {
            let path = dir.join(format!("{id}.toml"));
            let text =
                format!("[endpoint]\nhostname = \"{id}.example.com\"\nusername = \"{login}\"\n");
            std::fs::write(&path, text).expect("a profile");
            entry(id, name, &path.to_string_lossy())
        };
        // The title can be cleared, or given after the line was written.
        let saved = [
            profile("one", "swiftfox", "swiftfox"),
            profile("two", "Дом", "owl"),
            profile("three", "", "badger"),
            profile("four", "Офис", "heron"),
        ];

        let labelled = labelled_profiles(&[&saved[1]], &saved);
        let mut input = base_input();
        input.labels = collect_label_seeds(&labelled, &[]);
        input.app_log.lines = ["swiftfox", "owl", "badger", "heron"]
            .map(|name| {
                format!(
                    "[2026-10-27 10:10:00] [WARN] {}«{name}», HTTP/2, reason=connect-timeout",
                    crate::sidecar::NOT_CONNECTED_TAG
                )
            })
            .to_vec();
        let report = assemble_report(&input, true);

        for login in ["swiftfox", "owl", "badger", "heron"] {
            assert!(!report.contains(login), "{login}: {report}");
        }
        for number in 1..=4 {
            let line = format!("not connected: «сервер-{number}», HTTP/2");
            assert!(report.contains(&line), "{line}: {report}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn report_spy_never_leaks_the_windows_account_or_its_sid() {
        let lines = [
            r"[task_scheduler] «\TrustTunnel\Autostart S-1-5-21-1004336348-1177238915-682003330-1001» registered (highest privileges, logon trigger bound to DESKTOP-AB12\alice / S-1-5-21-1004336348-1177238915-682003330-1001)",
            "[autostart] refused: non-admin writers S-1-5-21-1004336348-1177238915-682003330-1002, S-1-5-32-545",
            r"[app] token desktop-ab12\ALICE",
            r"[diagnostics] account OTHER-PC\Alice",
            "[core] key at /home/alice/.ssh and D:/alice",
            "[core] login alice@desktop-ab12 accepted",
        ];
        let stamped: Vec<String> = lines
            .iter()
            .map(|line| format!("[2026-10-27 10:10:00] [INFO] {line}"))
            .collect();
        let mut input = base_input();
        input.account_names = vec![r"DESKTOP-AB12\alice".to_string(), "alice".to_string()];
        input.app_log.lines = stamped.clone();
        input.core_log.lines = stamped;
        input.servers = vec![ServerSettings {
            name: "alice home".to_string(),
            readable: true,
            ..ServerSettings::default()
        }];
        input.drops = vec![DropLine {
            at: dt("2026-10-27T10:30:00+05:00"),
            text: "Server «alice home» dropped".to_string(),
        }];
        for ru in [false, true] {
            let text = assemble_report(&input, ru);
            let without_server_name = text.replace("alice home", "");
            let lower = without_server_name.to_lowercase();
            for needle in ["alice", "desktop-ab12\\", "1004336348", "682003330"] {
                assert!(!lower.contains(needle), "{needle} leaked (ru={ru})\n{text}");
            }
            assert!(text.contains("bound to *** / ***)"), "{text}");
            assert!(
                text.contains("[task_scheduler]"),
                "the line itself stays: {text}"
            );
            // R2-04: a server named by the user keeps its name (D-07 / D-29 exception).
            assert!(text.contains("Server «alice home» dropped"), "{text}");
        }
    }

    #[test]
    fn account_names_are_masked_as_whole_tokens_where_an_account_appears() {
        let names = vec![
            r"PC\Анна".to_string(),
            "Анна".to_string(),
            "bob".to_string(),
        ];
        assert_eq!(
            mask_account_names(r"user pc\анна, OTHER\АННА, /home/bob/x, bob@pc", &names),
            "user ***, OTHER\\***, /home/***/x, ***@pc"
        );
        assert_eq!(
            mask_account_names(r"bobby, kebob, \bobby, bob@ and bob. stay", &names),
            r"bobby, kebob, \bobby, ***@ and bob. stay"
        );
        assert_eq!(mask_account_names("no names", &[]), "no names");
    }

    // R2-04: an account named like an ordinary word (`User`, `Admin`, the default on many OEM and
    // Russian installs) is masked only where an account appears, never in the report's own text.
    #[test]
    fn a_common_word_account_is_masked_only_in_account_contexts() {
        for (machine_account, bare) in [(r"DESKTOP-1\User", "User"), (r"DESKTOP-1\Admin", "Admin")]
        {
            let names = vec![machine_account.to_string(), bare.to_string()];
            let word = bare.to_lowercase();
            let fixed = format!(
                "Server: «{word} home», session ended by the {word}. authenticating {word}; {bare} said"
            );
            assert_eq!(mask_account_names(&fixed, &names), fixed, "{bare}");
            let account_lines = format!(
                r"bound to {machine_account} / token desktop-1\{word} / C:\Users\{bare}\AppData / {word}@desktop-1"
            );
            assert_eq!(
                mask_account_names(&account_lines, &names),
                r"bound to *** / token *** / C:\Users\***\AppData / ***@desktop-1",
                "{bare}"
            );
        }
    }

    #[test]
    fn the_report_of_an_account_named_user_keeps_its_own_words() {
        let mut input = base_input();
        input.account_names = vec![r"DESKTOP-1\User".to_string(), "User".to_string()];
        input.app_log.lines = vec![
            "[2026-10-27 10:10:00] [INFO] Server: «Home», session ended by the user. Protocol: HTTP/2. Session length: 5 min.".to_string(),
            r"[2026-10-27 10:10:01] [INFO] [task_scheduler] logon trigger bound to DESKTOP-1\User".to_string(),
        ];
        for ru in [false, true] {
            let text = assemble_report(&input, ru);
            assert!(text.contains("session ended by the user."), "{text}");
            assert!(text.contains("logon trigger bound to ***"), "{text}");
            assert!(!text.contains(r"DESKTOP-1\User"), "{text}");
        }
    }

    #[test]
    fn sid_shapes_are_masked_and_short_well_known_ones_too() {
        assert_eq!(
            mask_sids("user S-1-5-21-1-2-3-1001 and s-1-12-1-11-22-33-44 end"),
            "user *** and *** end"
        );
        assert_eq!(mask_sids("plain S-1-5 and S-1-x"), "plain S-1-5 and S-1-x");
    }

    #[test]
    fn the_report_reads_the_account_names_it_masks() {
        let source = include_str!("incident_report.rs").replace("\r\n", "\n");
        let body = source
            .split("fn collect_input(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("collect_input body")
            .split_whitespace()
            .collect::<String>();
        assert!(
            body.contains("account_names:report_account_names()"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn the_whole_journal_part_has_one_deadline_however_many_servers_hang() {
        // LS-09: six unreachable servers used to cost six bounds one after the other.
        let servers: Vec<ServerRef> = (0..6)
            .map(|i| server(&format!("S{i}"), &format!("path-{i}")))
            .collect();
        let table = (0..6)
            .map(|i| (config(&format!("path-{i}")), Behavior::Hangs))
            .collect();
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let bound = Duration::from_millis(400);
        let started = std::time::Instant::now();
        let sections =
            collect_server_sections(&servers, bound, fetcher(table, calls.clone())).await;
        let spent = started.elapsed();
        assert!(
            spent < Duration::from_millis(1200),
            "one deadline for all, not one per server: {spent:?}"
        );
        assert_eq!(sections.len(), 6);
        for (i, section) in sections.iter().enumerate() {
            assert_eq!(section.label, SectionLabel::Server(format!("S{i}")));
            assert_eq!(section.outcome, ServerOutcome::Timeout);
        }
    }

    #[tokio::test]
    async fn at_most_three_servers_are_read_at_once_and_the_order_stays() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let servers: Vec<ServerRef> = (0..6)
            .map(|i| server(&format!("S{i}"), &format!("path-{i}")))
            .collect();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let fetch = {
            let (in_flight, peak) = (in_flight.clone(), peak.clone());
            move |_target: FetchTarget, _want_exit: bool| {
                let (in_flight, peak) = (in_flight.clone(), peak.clone());
                Box::pin(async move {
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    Err(FetchError::ConnectFailed)
                }) as BoxFetch
            }
        };
        let sections = collect_server_sections(&servers, Duration::from_secs(5), fetch).await;
        assert_eq!(peak.load(Ordering::SeqCst), 3, "three at once, never more");
        let labels: Vec<_> = sections.iter().map(|s| s.label.clone()).collect();
        let expected: Vec<_> = (0..6)
            .map(|i| SectionLabel::Server(format!("S{i}")))
            .collect();
        assert_eq!(labels, expected);
    }

    fn local(text: &str) -> DateTime<Local> {
        Local.from_local_datetime(&naive(text)).earliest().unwrap()
    }

    fn naive_windows(
        windows: &[(DateTime<Local>, DateTime<Local>)],
    ) -> Vec<(NaiveDateTime, NaiveDateTime)> {
        windows
            .iter()
            .map(|(from, to)| (from.naive_local(), to.naive_local()))
            .collect()
    }

    #[test]
    fn the_journal_windows_are_one_per_moment_with_lead_and_tail_merged_where_they_overlap() {
        let period = (local("2026-10-27 10:00:00"), local("2026-10-27 12:00:00"));
        let moments = [
            moment("2026-10-27 10:30:00", "2026-10-27 10:31:00"),
            // Its lead (5 min) reaches back into the first one's tail (3 min).
            moment("2026-10-27 10:34:00", "2026-10-27 10:35:00"),
            moment("2026-10-27 11:30:00", "2026-10-27 11:30:00"),
        ];
        assert_eq!(
            naive_windows(&journal_windows(&moments, period)),
            vec![
                (naive("2026-10-27 10:25:00"), naive("2026-10-27 10:38:00")),
                (naive("2026-10-27 11:25:00"), naive("2026-10-27 11:33:00")),
            ]
        );
    }

    #[test]
    fn the_journal_windows_stay_inside_the_period_and_a_period_without_moments_is_read_whole() {
        let period = (local("2026-10-27 10:00:00"), local("2026-10-27 12:00:00"));
        assert_eq!(
            naive_windows(&journal_windows(&[], period)),
            vec![(naive("2026-10-27 10:00:00"), naive("2026-10-27 12:00:00"))]
        );
        let edges = [
            moment("2026-10-27 10:01:00", "2026-10-27 10:02:00"),
            moment("2026-10-27 11:58:00", "2026-10-27 11:59:00"),
        ];
        assert_eq!(
            naive_windows(&journal_windows(&edges, period)),
            vec![
                (naive("2026-10-27 10:00:00"), naive("2026-10-27 10:05:00")),
                (naive("2026-10-27 11:53:00"), naive("2026-10-27 12:00:00")),
            ]
        );
    }

    #[test]
    fn a_missing_journal_reason_comes_from_the_box_the_servers_and_their_saved_access() {
        assert_eq!(
            journal_missing_reason(false, 2, 1),
            JournalMissing::Unticked
        );
        assert_eq!(
            journal_missing_reason(false, 1, 0),
            JournalMissing::NoSshAccess
        );
        assert_eq!(
            journal_missing_reason(false, 0, 0),
            JournalMissing::NoServer
        );
        assert_eq!(journal_missing_reason(true, 0, 0), JournalMissing::NoServer);
    }

    #[test]
    fn a_report_without_a_server_journal_says_why_in_both_languages() {
        for (reason, ru_text, en_text) in [
            (
                JournalMissing::Unticked,
                "Журнал сервера не добавлен: галочка снята.",
                "Server journal not added: the box was unticked.",
            ),
            (
                JournalMissing::NoSshAccess,
                "Журнал сервера не добавлен: нет сохранённого SSH-доступа.",
                "Server journal not added: no saved SSH access.",
            ),
            (
                JournalMissing::NoServer,
                "Журнал сервера не добавлен: в периоде нет сервера.",
                "Server journal not added: no server in this period.",
            ),
        ] {
            let mut input = base_input();
            input.server_journal = ServerJournalPart::NotRequested(reason);
            let ru = assemble_report(&input, true);
            let en = assemble_report(&input, false);
            assert!(ru.contains(ru_text), "{ru}");
            assert!(en.contains(en_text), "{en}");
            assert!(!ru.contains("не запрашивался"), "{ru}");
            assert!(!en.contains("was not requested"), "{en}");
        }
    }

    #[test]
    fn a_window_cut_by_the_read_cap_says_which_lead_in_was_not_read() {
        let section = |unread: Vec<(NaiveDateTime, NaiveDateTime)>| ServerSection {
            label: SectionLabel::Server("Home".to_string()),
            outcome: ServerOutcome::Journal {
                text: "2026-10-27 10:10:00 +05:00 endpoint: newest".to_string(),
                skew_secs: None,
                skew_note: false,
                unread,
            },
        };
        let cut = vec![(naive("2026-10-27 10:05:00"), naive("2026-10-27 10:09:30"))];
        let ru = assemble_report(&with_sections(vec![section(cut.clone())]), true);
        assert!(
            ru.contains("(журнал сервера больше 4 МБ: самые старые строки окна не прочитаны, нет строк с 2026-10-27 10:05:00 +05:00 по 2026-10-27 10:09:30 +05:00)"),
            "L-16: the lead-in cut is named with its range\n{ru}"
        );
        let en = assemble_report(&with_sections(vec![section(cut)]), false);
        assert!(
            en.contains("(the server journal is over 4 MB: the oldest lines of the window were not read, no lines from 2026-10-27 10:05:00 +05:00 to 2026-10-27 10:09:30 +05:00)"),
            "{en}"
        );
        let whole = assemble_report(&with_sections(vec![section(Vec::new())]), true);
        assert!(!whole.contains("4 МБ"), "{whole}");
        assert!(whole.contains("endpoint: newest"));
    }

    fn journal_lines(prefix: &str, from: &str, count: i64) -> String {
        (0..count)
            .map(|i| {
                let at = naive(from) + ChronoDuration::seconds(i);
                format!(
                    "{} +05:00 endpoint: {prefix} {i}",
                    at.format("%Y-%m-%d %H:%M:%S")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_server_journal_over_its_budget_keeps_the_newest_drop_whole_and_names_the_older_one() {
        // DIAG-03: 150 lines in each drop's own window, a budget of 200.
        let text = format!(
            "{}\n{}",
            journal_lines("old", "2026-10-27 10:10:00", 150),
            journal_lines("new", "2026-10-27 10:30:00", 150)
        );
        let mut input = with_sections(vec![ServerSection {
            label: SectionLabel::Server("Home".to_string()),
            outcome: ServerOutcome::Journal {
                text,
                skew_secs: None,
                skew_note: false,
                unread: Vec::new(),
            },
        }]);
        input.moments = vec![
            moment("2026-10-27 10:10:00", "2026-10-27 10:12:29"),
            moment("2026-10-27 10:30:00", "2026-10-27 10:32:29"),
        ];
        let ru = assemble_report(&input, true);
        assert!(ru.contains("endpoint: new 0\n"), "{ru}");
        assert!(ru.contains("endpoint: new 149"), "{ru}");
        assert!(
            !ru.contains("endpoint: old 0"),
            "the older drop is left out\n{ru}"
        );
        assert!(
            ru.contains(
                "(сбой в 2026-10-27 10:10:00 +05:00 не показан, не поместилось строк: 150)"
            ),
            "{ru}"
        );
        assert!(
            ru.contains("(показано: 2026-10-27 10:30:00 +05:00 — 2026-10-27 10:32:29 +05:00)"),
            "{ru}"
        );
        let en = assemble_report(&input, false);
        assert!(
            en.contains("(the drop at 2026-10-27 10:10:00 +05:00 is not shown: 150 lines did not fit the report)"),
            "{en}"
        );
    }

    fn window_read(
        text: &str,
        truncated: bool,
        skew: Option<i64>,
        note: bool,
    ) -> crate::ssh::server::server_journal::RenderedJournal {
        crate::ssh::server::server_journal::RenderedJournal {
            text: text.to_string(),
            skew_secs: skew,
            skew_note: note,
            truncated,
        }
    }

    #[test]
    fn window_reads_join_in_order_and_a_capped_window_reports_its_lead_in() {
        let (joined, unread) = join_window_reads(vec![
            (
                (naive("2026-10-27 10:00:00"), naive("2026-10-27 10:08:00")),
                window_read(
                    "2026-10-27 10:03:00 +05:00 a\n2026-10-27 10:04:00 +05:00 b",
                    true,
                    Some(2),
                    false,
                ),
            ),
            (
                (naive("2026-10-27 10:30:00"), naive("2026-10-27 10:38:00")),
                window_read("2026-10-27 10:31:00 +05:00 c", false, Some(-90), true),
            ),
            (
                (naive("2026-10-27 11:00:00"), naive("2026-10-27 11:08:00")),
                window_read("", true, None, false),
            ),
        ]);
        assert_eq!(
            joined.text,
            "2026-10-27 10:03:00 +05:00 a\n2026-10-27 10:04:00 +05:00 b\n2026-10-27 10:31:00 +05:00 c"
        );
        assert_eq!(joined.skew_secs, Some(2));
        assert!(joined.skew_note, "a skew note on any window stays");
        assert!(joined.truncated);
        assert_eq!(
            unread,
            vec![
                (naive("2026-10-27 10:00:00"), naive("2026-10-27 10:03:00")),
                // Nothing of that window was kept: all of it is unread.
                (naive("2026-10-27 11:00:00"), naive("2026-10-27 11:08:00")),
            ]
        );
        let (whole, none) = join_window_reads(vec![(
            (naive("2026-10-27 10:00:00"), naive("2026-10-27 10:08:00")),
            window_read("2026-10-27 10:03:00 +05:00 a", false, None, false),
        )]);
        assert!(!whole.truncated);
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn every_window_is_read_once_in_order_and_a_few_at_a_time() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let windows: Vec<_> = (0..5)
            .map(|i| {
                (
                    local(&format!("2026-10-27 1{i}:00:00")),
                    local(&format!("2026-10-27 1{i}:08:00")),
                )
            })
            .collect();
        let (in_flight, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let (in_flight, peak) = (&in_flight, &peak);
        let read = |since: DateTime<Utc>, _until: DateTime<Utc>| async move {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            in_flight.fetch_sub(1, Ordering::SeqCst);
            let stamp = since.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S");
            Ok(window_read(
                &format!("{stamp} +05:00 line"),
                false,
                None,
                false,
            ))
        };
        let (joined, unread) = read_journal_windows(&windows, read).await.unwrap();
        let expected: Vec<String> = (0..5)
            .map(|i| format!("2026-10-27 1{i}:00:00 +05:00 line"))
            .collect();
        assert_eq!(joined.text, expected.join("\n"));
        assert!(unread.is_empty());
        assert_eq!(peak.load(Ordering::SeqCst), 3, "three at once, never more");
    }

    #[tokio::test]
    async fn a_failed_window_read_fails_the_server_with_the_kind_of_its_error() {
        let windows = vec![
            (local("2026-10-27 10:00:00"), local("2026-10-27 10:08:00")),
            (local("2026-10-27 11:00:00"), local("2026-10-27 11:08:00")),
        ];
        let refused = |_: DateTime<Utc>, _: DateTime<Utc>| async move {
            Err::<crate::ssh::server::server_journal::RenderedJournal, String>(
                crate::ssh::server::server_journal::ERR_JOURNAL_READ_FAILED.to_string(),
            )
        };
        assert_eq!(
            read_journal_windows(&windows, refused).await.unwrap_err(),
            FetchError::ReadFailed
        );
        let timed_out = |_: DateTime<Utc>, _: DateTime<Utc>| async move {
            Err::<crate::ssh::server::server_journal::RenderedJournal, String>(
                "SSH_JOURNAL_TIMEOUT".to_string(),
            )
        };
        assert_eq!(
            read_journal_windows(&windows, timed_out).await.unwrap_err(),
            FetchError::ConnectFailed
        );
    }

    #[tokio::test]
    async fn a_readable_journal_becomes_a_section_with_the_server_name_and_lines() {
        let line = "2026-10-27 10:10:00 +05:00 endpoint: client connected";
        let (sections, _) = run(
            &[server("Home", "path-a")],
            vec![(config("path-a"), journal(line))],
        )
        .await;
        assert_eq!(
            sections,
            vec![ServerSection {
                label: SectionLabel::Server("Home".to_string()),
                outcome: ServerOutcome::Journal {
                    text: line.to_string(),
                    skew_secs: None,
                    skew_note: false,
                    unread: Vec::new(),
                },
            }]
        );
        let text = assemble_report(&with_sections(sections), false);
        assert!(text.contains("-- Server «Home» --"), "{text}");
        assert!(text.contains(line), "{text}");
    }

    #[tokio::test]
    async fn a_clock_difference_over_a_minute_gets_one_line_in_the_server_section() {
        let (sections, _) = run(
            &[server("Home", "path-a")],
            vec![(
                config("path-a"),
                Behavior::Journal {
                    text: "2026-10-27 10:10:00 +05:00 line",
                    skew: Some(-75),
                    note: true,
                    exit: None,
                },
            )],
        )
        .await;
        let ru = assemble_report(&with_sections(sections.clone()), true);
        assert!(
            ru.contains("Часы сервера расходятся с часами ПК на 75 с"),
            "{ru}"
        );
        let en = assemble_report(&with_sections(sections), false);
        assert!(
            en.contains("The server clock differs from the PC clock by 75 s"),
            "{en}"
        );
        // A small difference earns no line.
        let (quiet, _) = run(
            &[server("Home", "path-a")],
            vec![(
                config("path-a"),
                Behavior::Journal {
                    text: "2026-10-27 10:10:00 +05:00 line",
                    skew: Some(5),
                    note: false,
                    exit: None,
                },
            )],
        )
        .await;
        assert!(!assemble_report(&with_sections(quiet), true).contains("Часы сервера"));
    }

    #[test]
    fn a_refused_journal_read_is_its_own_failure_not_a_failed_connection() {
        // R2-03: the window read's coded error keeps its meaning up to the report line.
        assert_eq!(
            fetch_error_of_journal_read(
                crate::ssh::server::server_journal::ERR_JOURNAL_READ_FAILED
            ),
            FetchError::ReadFailed
        );
        for other in ["SSH_JOURNAL_TIMEOUT", "SSH_CHANNEL_FAILED", ""] {
            assert_eq!(
                fetch_error_of_journal_read(other),
                FetchError::ConnectFailed
            );
        }
    }

    #[tokio::test]
    async fn every_server_failure_gives_one_plain_line_and_leaves_the_rest_of_the_report_alone() {
        let plain_ru = assemble_report(&base_input(), true);
        let plain_en = assemble_report(&base_input(), false);
        for (behavior, ru_line, en_line) in [
            (
                Behavior::NoAccess,
                "Нет сохранённого SSH-доступа к серверу — журнал сервера не добавлен",
                "There is no saved SSH access to this server - the server journal was not added",
            ),
            (
                Behavior::Failed,
                "Не удалось подключиться к серверу по SSH — журнал сервера не добавлен",
                "Could not connect to the server over SSH - the server journal was not added",
            ),
            (
                // R2-03: sudo or journalctl refused the read; never an empty section.
                Behavior::Refused,
                "Сервер не дал прочитать журнал (нужен sudo без пароля или journalctl завершился с ошибкой) — журнал сервера не добавлен",
                "The server did not let the app read its journal (passwordless sudo is needed, or journalctl failed) - the server journal was not added",
            ),
            (
                Behavior::Hangs,
                "Сервер не ответил за 30 секунд — журнал сервера не добавлен",
                "The server did not answer within 30 seconds - the server journal was not added",
            ),
        ] {
            let (sections, _) = run(
                &[server("Home", "path-a")],
                vec![(config("path-a"), behavior)],
            )
            .await;
            assert_eq!(sections.len(), 1);
            let ru = assemble_report(&with_sections(sections.clone()), true);
            let en = assemble_report(&with_sections(sections), false);
            assert!(ru.contains(ru_line), "{ru}");
            assert!(en.contains(en_line), "{en}");
            assert_eq!(without_server_part(&ru), without_server_part(&plain_ru));
            assert_eq!(without_server_part(&en), without_server_part(&plain_en));
        }
    }

    #[tokio::test]
    async fn servers_are_read_one_after_the_other_and_a_failure_does_not_stop_the_rest() {
        let (sections, calls) = run(
            &[server("Down", "path-a"), server("Up", "path-b")],
            vec![
                (config("path-a"), Behavior::Failed),
                (config("path-b"), journal("2026-10-27 10:10:00 +05:00 up")),
            ],
        )
        .await;
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].outcome, ServerOutcome::ConnectFailed);
        assert!(matches!(sections[1].outcome, ServerOutcome::Journal { .. }));
        assert_eq!(
            *calls.lock().unwrap(),
            vec![(config("path-a"), true), (config("path-b"), true)]
        );
    }

    #[tokio::test]
    async fn a_chain_entry_adds_its_exit_server_when_ssh_access_to_the_exit_is_saved() {
        let entry_behavior = Behavior::Journal {
            text: "2026-10-27 10:10:00 +05:00 entry line",
            skew: None,
            note: false,
            exit: Some("exit.example.org"),
        };
        let (sections, calls) = run(
            &[server("Entry", "path-a")],
            vec![
                (config("path-a"), entry_behavior.clone()),
                (
                    host("exit.example.org"),
                    journal("2026-10-27 10:10:00 +05:00 exit line"),
                ),
            ],
        )
        .await;
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[1].label, SectionLabel::ChainExit);
        assert!(matches!(sections[1].outcome, ServerOutcome::Journal { .. }));
        // The exit is asked for once, and never chased further.
        assert_eq!(
            *calls.lock().unwrap(),
            vec![(config("path-a"), true), (host("exit.example.org"), false)]
        );
        let text = assemble_report(&with_sections(sections), false);
        assert!(
            text.contains("-- Exit server of the relay chain --"),
            "{text}"
        );
        assert!(text.contains("exit line"), "{text}");
        assert!(
            !text.contains("exit.example.org"),
            "the exit host is never printed\n{text}"
        );

        // No saved access to the exit adds nothing.
        let (alone, _) = run(
            &[server("Entry", "path-a")],
            vec![(config("path-a"), entry_behavior.clone())],
        )
        .await;
        assert_eq!(alone.len(), 1);

        // An exit that does not answer in time says so.
        let (slow, _) = run(
            &[server("Entry", "path-a")],
            vec![
                (config("path-a"), entry_behavior),
                (host("exit.example.org"), Behavior::Hangs),
            ],
        )
        .await;
        assert_eq!(slow.len(), 2);
        assert_eq!(slow[1].outcome, ServerOutcome::Timeout);
    }

    #[tokio::test]
    async fn server_failures_write_nothing_about_hosts_to_the_app_log() {
        let mut capture = crate::logging::AppLogCapture::install();
        let (sections, _) = run(
            &[server("Home", "path-a")],
            vec![(config("path-a"), Behavior::Failed)],
        )
        .await;
        assert_eq!(sections.len(), 1);
        for line in capture.lines() {
            assert!(
                !line.contains("path-a") && !line.contains("exit.example.org"),
                "{line}"
            );
        }
    }
}
