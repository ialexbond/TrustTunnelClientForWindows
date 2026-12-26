//! journald defaults for the endpoint (Phase 37.1, D-12, D-23, E-10).
//!
//! The endpoint's verbose journal is useless when journald drops lines at its default
//! rate limit or forgets them on reboot. Every install and repair therefore applies three
//! settings through one never-failing step: no per-unit rate limit for `trusttunnel`, a
//! size cap on the journal, and a journal kept across reboots.
//!
//! Why drop-ins only (D-23): a shared server's main `/etc/systemd/journald.conf` belongs to
//! its owner. This module writes only its own two files and removes only the journald one
//! on uninstall; the shared `journald.conf.d` directory is never removed. When any other
//! journald file already sets `SystemMaxUse=` or `SystemKeepFree=`, no cap is written. The same
//! holds for `Storage=` (E-15): an owner who chose `volatile` or `none` (a common no-logs setup)
//! keeps that choice, the drop-in carries no storage line and `/var/log/journal` is not created.
//! Known limit: after an uninstall the journal directory an earlier install created stays, so the
//! default `Storage=auto` keeps the system journal on disk.
//!
//! Why runtime probing (E-10, A1/A2): the per-unit `LogRateLimitIntervalSec=` needs
//! systemd 240 or newer. Support is detected on the server (`systemctl show` property,
//! then `systemctl --version`), never by distribution name. An older systemd still gets the
//! storage and cap settings and one plain note.
//!
//! Why the endpoint is not restarted here: the step runs between the configure stage and
//! the service start, so the per-unit limit is in force from that very start. Only
//! `systemd-journald` is restarted, and only when its own file changed.
//!
//! Why `mktemp` inside the drop-in directory: the script runs as root on a server that may
//! have other local users. A fixed name in the shared temp directory plus the shell pid can
//! be pre-created or symlinked by any of them, while only root can create a file in the
//! root-owned drop-in directories and `mktemp` refuses an existing path. Before the atomic
//! `mv` the directory and the temp file are checked to be no symlink and owned by uid 0.

use super::super::*;
use chrono::{DateTime, Local, TimeZone, Utc};
use russh::client;

/// Unit drop-in that lifts the per-unit journald rate limit for `trusttunnel` only.
pub(crate) const JOURNAL_UNIT_DROPIN: &str =
    "/etc/systemd/system/trusttunnel.service.d/20-trusttunnel-journal.conf";

/// journald drop-in with the app's own storage and size settings.
pub(crate) const JOURNALD_DROPIN: &str = "/etc/systemd/journald.conf.d/50-trusttunnel.conf";

/// Hard ceiling of the journal size cap: 500 MB.
pub(crate) const JOURNAL_CAP_MAX_BYTES: u64 = 524_288_000;

/// What the journald step did on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JournalDefaultsOutcome {
    Applied,
    Unchanged,
    AppliedWithoutRateLimit,
    Failed,
    /// A drop-in directory or its temp file was a symlink, not root-owned, or `mktemp` failed, so
    /// that file was not written (LS-04).
    UnsafeTarget,
    /// The final `mv` of a drop-in failed, so that file was not written (LS-04).
    WriteFailed,
}

const JOURNAL_UNIT_DIR: &str = "/etc/systemd/system/trusttunnel.service.d";
const JOURNALD_DIR: &str = "/etc/systemd/journald.conf.d";

/// Write one drop-in: temp file made by `mktemp` inside the root-owned target directory,
/// directory and temp file checked (no symlink, owner uid 0), then `cmp -s` against the target
/// and an atomic `mv` only on a difference. Sets `changed_var` to 1 when the file changed.
/// Every value is a constant of this module; `@SUDO@` is replaced by the caller.
fn put_block(dir: &str, stem: &str, target: &str, printf_args: &str, changed_var: &str) -> String {
    r##"@SUDO@mkdir -p @DIR@ 2>/dev/null || true
if [ -d @DIR@ ] && [ ! -L @DIR@ ] && [ "$(@SUDO@stat -c %u @DIR@ 2>/dev/null)" = 0 ]; then
  TT_TMP=$(@SUDO@mktemp @DIR@/.@STEM@.XXXXXX 2>/dev/null) || TT_TMP=""
  if [ -n "$TT_TMP" ] && [ -f "$TT_TMP" ] && [ ! -L "$TT_TMP" ] && [ "$(@SUDO@stat -c %u "$TT_TMP" 2>/dev/null)" = 0 ]; then
    printf '%s\n' @LINES@ | @SUDO@tee "$TT_TMP" >/dev/null 2>&1 || true
    @SUDO@chmod 644 "$TT_TMP" 2>/dev/null || true
    if @SUDO@cmp -s "$TT_TMP" @TARGET@ 2>/dev/null; then
      @SUDO@rm -f "$TT_TMP" 2>/dev/null || true
    elif @SUDO@mv -f "$TT_TMP" @TARGET@ 2>/dev/null; then
      @CHANGED@=1
    else
      @SUDO@rm -f "$TT_TMP" 2>/dev/null || true
      echo TT_JOURNAL_NOTE=write_failed
    fi
  else
    echo TT_JOURNAL_NOTE=unsafe_target
    [ -n "$TT_TMP" ] && @SUDO@rm -f "$TT_TMP" 2>/dev/null
  fi
else
  echo TT_JOURNAL_NOTE=unsafe_target
fi"##
    .replace("@DIR@", dir)
    .replace("@STEM@", stem)
    .replace("@TARGET@", target)
    .replace("@LINES@", printf_args)
    .replace("@CHANGED@", changed_var)
}

/// Whole script. No heredoc (so no delimiter is needed; a heredoc added later must use an
/// `EOF_<uuid>` delimiter per the project rules), no command that can fail the install: every
/// command ends in `2>/dev/null || true` or sits in an `if`, and the last line is `exit 0`.
const SCRIPT_TEMPLATE: &str = r##"TT_UNIT_CHANGED=0
TT_JOURNALD_CHANGED=0
TT_RL_OK=0
TT_RL=$(@SUDO@systemctl show -p LogRateLimitIntervalUSec --value trusttunnel 2>/dev/null)
if [ -n "$TT_RL" ]; then
  TT_RL_OK=1
else
  TT_VER=$(systemctl --version 2>/dev/null | awk 'NR==1{print $2}')
  case "$TT_VER" in
    ''|*[!0-9]*) ;;
    *) if [ "$TT_VER" -ge 240 ]; then TT_RL_OK=1; fi ;;
  esac
fi
if [ "$TT_RL_OK" = 1 ]; then
@UNIT_PUT@
else
  echo TT_JOURNAL_NOTE=ratelimit_unsupported
fi
if [ "$TT_UNIT_CHANGED" = 1 ]; then
  @SUDO@systemctl daemon-reload 2>/dev/null || true
fi
TT_OWNER_CAP=0
TT_OWNER_STORAGE=0
for TT_F in /etc/systemd/journald.conf /etc/systemd/journald.conf.d/*.conf /run/systemd/journald.conf.d/*.conf /usr/lib/systemd/journald.conf.d/*.conf; do
  [ -f "$TT_F" ] || continue
  [ "$TT_F" = @JOURNALD_DROPIN@ ] && continue
  if grep -Eq '^[[:space:]]*(SystemMaxUse|SystemKeepFree)[[:space:]]*=' "$TT_F" 2>/dev/null; then
    TT_OWNER_CAP=1
  fi
  if grep -Eq '^[[:space:]]*Storage[[:space:]]*=' "$TT_F" 2>/dev/null; then
    TT_OWNER_STORAGE=1
  fi
done
TT_CAP_ARG=""
if [ "$TT_OWNER_CAP" = 0 ]; then
  TT_CAP_MB=@MAX_MB@
  TT_KB=$(df -Pk /var/log 2>/dev/null | awk 'NR==2{print $2}')
  case "$TT_KB" in
    ''|*[!0-9]*) ;;
    *)
      TT_BYTES=$((TT_KB * 1024 / 20))
      if [ "$TT_BYTES" -lt @MAX_BYTES@ ]; then
        TT_CAP_MB=$((TT_BYTES / 1048576))
        if [ "$TT_CAP_MB" -lt 1 ]; then TT_CAP_MB=1; fi
      fi
      ;;
  esac
  TT_CAP_ARG="SystemMaxUse=${TT_CAP_MB}M"
fi
TT_STORAGE_ARG=""
if [ "$TT_OWNER_STORAGE" = 0 ]; then
  TT_STORAGE_ARG="Storage=persistent"
  @SUDO@mkdir -p /var/log/journal 2>/dev/null || true
  if command -v systemd-tmpfiles >/dev/null 2>&1; then
    @SUDO@systemd-tmpfiles --create --prefix /var/log/journal >/dev/null 2>&1 || true
  fi
else
  echo TT_JOURNAL_NOTE=owner_storage
fi
@JOURNALD_PUT@
if [ "$TT_JOURNALD_CHANGED" = 1 ]; then
  @SUDO@systemctl restart systemd-journald 2>/dev/null || true
fi
case "$TT_UNIT_CHANGED$TT_JOURNALD_CHANGED" in
  00) echo TT_JOURNAL_RESULT=unchanged ;;
  *) echo TT_JOURNAL_RESULT=applied ;;
esac
exit 0
"##;

/// Constant-text POSIX sh for the journald defaults. Only the sudo prefix is interpolated.
pub(crate) fn build_journal_defaults_script(sudo: &str) -> String {
    let unit_put = put_block(
        JOURNAL_UNIT_DIR,
        "20-trusttunnel-journal",
        JOURNAL_UNIT_DROPIN,
        "'[Service]' 'LogRateLimitIntervalSec=0' 'LogRateLimitBurst=0'",
        "TT_UNIT_CHANGED",
    );
    // `$TT_STORAGE_ARG` and `$TT_CAP_ARG` are unquoted on purpose: each holds either nothing or
    // one word, so a line appears only when no other journald file already sets it (D-23, E-15).
    let journald_put = put_block(
        JOURNALD_DIR,
        "50-trusttunnel",
        JOURNALD_DROPIN,
        "'[Journal]' $TT_STORAGE_ARG $TT_CAP_ARG",
        "TT_JOURNALD_CHANGED",
    );
    SCRIPT_TEMPLATE
        .replace("@UNIT_PUT@", &unit_put)
        .replace("@JOURNALD_PUT@", &journald_put)
        .replace("@JOURNALD_DROPIN@", JOURNALD_DROPIN)
        .replace("@MAX_BYTES@", &JOURNAL_CAP_MAX_BYTES.to_string())
        .replace(
            "@MAX_MB@",
            &(JOURNAL_CAP_MAX_BYTES / (1024 * 1024)).to_string(),
        )
        .replace("@SUDO@", sudo)
}

/// Constant-text snippet that removes only the app's own journal drop-ins (D-23, D-18): the unit
/// rate-limit one, the verbose journal one ([`LOGLEVEL_UNIT_DROPIN`]), and the journald one with a
/// `systemd-journald` restart only when that file existed. Each goes by its own name. The
/// uninstall script removes `trusttunnel.service.d` afterwards only when it is empty (LS-P1); a
/// drop-in the server owner put there, the shared `journald.conf.d` directory and every other file
/// in it stay.
pub(crate) fn build_journal_defaults_removal(sudo: &str) -> String {
    r##"@SUDO@rm -f @UNIT_DROPIN@ 2>/dev/null || true
@SUDO@rm -f @LOGLEVEL_DROPIN@ 2>/dev/null || true
if [ -f @JOURNALD_DROPIN@ ]; then @SUDO@rm -f @JOURNALD_DROPIN@; @SUDO@systemctl restart systemd-journald 2>/dev/null || true; fi"##
        .replace("@UNIT_DROPIN@", JOURNAL_UNIT_DROPIN)
        .replace("@LOGLEVEL_DROPIN@", LOGLEVEL_UNIT_DROPIN)
        .replace("@JOURNALD_DROPIN@", JOURNALD_DROPIN)
        .replace("@SUDO@", sudo)
}

/// Map the script's marker lines to an outcome. Empty or unmarked output means failure.
/// The unsupported-rate-limit note only matters after a change: an unchanged repair stays quiet.
/// A drop-in that was not written wins over every result line (LS-04): the result says only
/// whether some file changed, so «unchanged» next to a skipped file would claim a setting that
/// is not on the server.
pub(crate) fn parse_journal_markers(output: &str) -> JournalDefaultsOutcome {
    let mut applied = false;
    let mut unchanged = false;
    let mut no_rate_limit = false;
    let mut unsafe_target = false;
    let mut write_failed = false;
    for line in output.lines().map(str::trim) {
        match line {
            "TT_JOURNAL_RESULT=applied" => applied = true,
            "TT_JOURNAL_RESULT=unchanged" => unchanged = true,
            "TT_JOURNAL_NOTE=ratelimit_unsupported" => no_rate_limit = true,
            "TT_JOURNAL_NOTE=unsafe_target" => unsafe_target = true,
            "TT_JOURNAL_NOTE=write_failed" => write_failed = true,
            _ => {}
        }
    }
    if unsafe_target {
        return JournalDefaultsOutcome::UnsafeTarget;
    }
    if write_failed {
        return JournalDefaultsOutcome::WriteFailed;
    }
    match (applied, unchanged, no_rate_limit) {
        (true, _, true) => JournalDefaultsOutcome::AppliedWithoutRateLimit,
        (true, _, false) => JournalDefaultsOutcome::Applied,
        (false, true, _) => JournalDefaultsOutcome::Unchanged,
        (false, false, _) => JournalDefaultsOutcome::Failed,
    }
}

/// The single fixed deploy-log line (level, text) for an outcome. Fixed text only: nothing from
/// the server's output reaches the log (D-29).
pub(crate) fn outcome_log_line(outcome: JournalDefaultsOutcome) -> (&'static str, &'static str) {
    match outcome {
        JournalDefaultsOutcome::Applied => ("info", "Journal settings applied"),
        JournalDefaultsOutcome::Unchanged => ("info", "Journal settings already up to date"),
        JournalDefaultsOutcome::AppliedWithoutRateLimit => (
            "info",
            "Journal settings applied; this server's systemd cannot lift the per-service rate limit",
        ),
        JournalDefaultsOutcome::Failed => (
            "warn",
            "Journal settings could not be applied; the install continues",
        ),
        JournalDefaultsOutcome::UnsafeTarget => (
            "warn",
            "Journal settings could not be applied: the folder is not safe to write; the install continues",
        ),
        JournalDefaultsOutcome::WriteFailed => (
            "warn",
            "Journal settings could not be written; the install continues",
        ),
    }
}

/// The fixed deploy-log line when another journald file already sets `Storage=` (E-15, SR-03).
pub(crate) const OWNER_STORAGE_LOG_LINE: (&str, &str) = (
    "info",
    "Journal storage is left as this server's owner set it",
);

/// True when the script found the owner's own `Storage=` and wrote none (E-15).
pub(crate) fn owner_storage_kept(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.trim() == "TT_JOURNAL_NOTE=owner_storage")
}

/// Apply the journald defaults. Never returns an error: a timeout or SSH error becomes
/// [`JournalDefaultsOutcome::Failed`] and the install continues (E-10). The step is bounded by
/// 60 s and runs quietly, so none of the server's output is echoed to the log.
pub(crate) async fn apply_journal_defaults(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> JournalDefaultsOutcome {
    let script = build_journal_defaults_script(sudo);
    let (outcome, owner_storage) = match tokio::time::timeout(
        std::time::Duration::from_secs(60),
        exec_command_quiet(handle, &script),
    )
    .await
    {
        Ok(Ok((output, _exit_code))) => {
            (parse_journal_markers(&output), owner_storage_kept(&output))
        }
        Ok(Err(_)) | Err(_) => (JournalDefaultsOutcome::Failed, false),
    };
    let (level, text) = outcome_log_line(outcome);
    emit_log(app, level, text);
    if owner_storage {
        let (level, text) = OWNER_STORAGE_LOG_LINE;
        emit_log(app, level, text);
    }
    outcome
}

// ── Journal window read (Phase 37.1, D-11, E-06, E-09) ─────────────────────────

/// Output cap of one window read: 4 MB of journal text.
pub(crate) const JOURNAL_WINDOW_CAP_BYTES: u64 = 4_000_000;

/// The whole window read is bounded by 30 s.
const JOURNAL_FETCH_TIMEOUT_SECS: u64 = 30;

/// Server clock skew above this many seconds is flagged.
const SKEW_NOTE_SECS: i64 = 60;

/// Longest window the panel may ask for.
const JOURNAL_WINDOW_MAX_SECS: i64 = 25 * 3600;

/// Oldest window start the panel may ask for.
const JOURNAL_WINDOW_MAX_AGE_SECS: i64 = 31 * 24 * 3600;

/// Journal text for a window, in the PC's time, with client addresses masked.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RenderedJournal {
    pub text: String,
    /// Server clock minus PC clock, in seconds. `None` when the server printed no time.
    pub skew_secs: Option<i64>,
    /// True when the skew is larger than 60 s, so times may not line up with the client log.
    pub skew_note: bool,
    /// True when the window held more than the 4 MB cap, so only its newest part is shown.
    pub truncated: bool,
}

/// Constant-text command: the server clock first (for the skew), then the endpoint journal of
/// one window, newest entries first and cut at one byte over `cap_bytes`. Only the sudo prefix
/// and numbers formatted here are interpolated; no text from the webview reaches the command.
///
/// Why newest first (LS-01): a verbose journal fills 4 MB in a few hours, so a cut must lose one
/// end of the window. The incident report asks for a moment window (`[first symptom - 5 min,
/// end + 3 min]`, L-16), where the drop sits in the last minutes, so a newest-first cut drops the
/// oldest part of the window, which is the lead-in unless the drop's own part is itself over the
/// cap (then the first symptom can go too); the report names the stretch not read. `-r | head`
/// stops reading once the cap is reached, unlike a `tail`, which would read the whole window
/// within the 30 s bound. The one extra byte tells a cut window from one that fit exactly.
///
/// Why an explicit ` UTC` suffix on both times plus `--utc`: the window must not depend on the
/// server's zone, on sudo keeping a `TZ` variable (its env_reset may drop it) or on a systemd
/// version supporting the `@epoch` form. systemd.time accepts a trailing `UTC`, and `--utc` makes
/// the `short-iso` output carry a zero offset whatever the server's zone is.
///
/// Why the subshell and the marker (R2-03): the status of a pipeline is `head`'s, and the quiet
/// exec drops stderr, so a refused `sudo` (no passwordless rule) or a failing `journalctl` used to
/// read as an empty window. The subshell prints journalctl's own status as the stream's last line,
/// through the same pipe; `checked_journal_output` turns a non-zero one into a coded error. This
/// works in any POSIX `sh`, where `pipefail` and `PIPESTATUS` may not exist.
///
/// Why `sh -c '…'` (R3): the exec runs the line in the SSH user's login shell, which may be fish,
/// csh or nu, where `$?` does not parse. The whole script is one single-quoted argument of `sh`,
/// so the login shell sees only that and the script always runs in POSIX `sh`. Single quotes
/// expand nothing in those shells either. The script holds no single quote of its own: `sudo` is
/// `""`, `"sudo "` or `"sudo -n "`, and the rest is numbers and constants.
pub(crate) fn build_journal_window_command(
    sudo: &str,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    cap_bytes: u64,
) -> String {
    debug_assert!(
        !sudo.contains('\''),
        "the sudo prefix must not hold a single quote"
    );
    format!(
        "sh -c 'date -u +%s; ( {sudo}journalctl -u trusttunnel --no-pager -q --utc -o short-iso -r \
         --since \"{since} UTC\" --until \"{until} UTC\"; echo \"{JOURNAL_EXIT_MARKER}$?\" ) \
         | head -c {over}'",
        since = since.format("%Y-%m-%d %H:%M:%S"),
        until = until.format("%Y-%m-%d %H:%M:%S"),
        over = cap_bytes.saturating_add(1),
    )
}

/// The head of the status line the window command prints after journalctl (R2-03).
const JOURNAL_EXIT_MARKER: &str = "TT_JOURNAL_EXIT=";

/// Stable code of a journal read the server refused or that did not finish (R2-03): `sudo` or
/// `journalctl` exited non-zero, or the stream ended without its status line.
pub(crate) const ERR_JOURNAL_READ_FAILED: &str = "SSH_JOURNAL_READ_FAILED";

/// R2-03: the window command's output with its status line checked and removed. `cap_bytes` is the
/// cap the command was built with. A stream over the cap was cut by `head`, so its status never
/// arrived; the lines are there and the stream is kept as it is (the render drops the partial
/// last line and flags the cut). Otherwise the last line must be the marker: status 0 gives the
/// output without it, any other status, an unreadable one or a missing line is the read-failed
/// code, so a refused read is never shown as a window with no entries.
pub(crate) fn checked_journal_output(raw: &str, cap_bytes: u64) -> Result<String, String> {
    let failed = || ERR_JOURNAL_READ_FAILED.to_string();
    let first_len = raw.find('\n').map_or(raw.len(), |p| p + 1);
    let piped_from = if parse_server_epoch(&raw[..first_len]).is_some() {
        first_len
    } else {
        0
    };
    if (raw.len() - piped_from) as u64 > cap_bytes {
        return Ok(raw.to_string());
    }
    let without_newline = raw.strip_suffix('\n').unwrap_or(raw);
    let last_from = without_newline.rfind('\n').map_or(0, |p| p + 1);
    if last_from < piped_from {
        return Err(failed());
    }
    let status = without_newline[last_from..]
        .strip_prefix(JOURNAL_EXIT_MARKER)
        .ok_or_else(failed)?;
    if !status.is_empty()
        && status.bytes().all(|b| b.is_ascii_digit())
        && status.parse() == Ok(0u16)
    {
        Ok(raw[..last_from].to_string())
    } else {
        Err(failed())
    }
}

/// Check the window the webview asked for and turn the epochs into times. Whitelist-first
/// (SAFETY-01): only a bounded, recent, forward window passes.
pub(crate) fn validate_window(
    since_epoch: i64,
    until_epoch: i64,
    now: DateTime<Utc>,
) -> Result<(DateTime<Utc>, DateTime<Utc>), String> {
    let invalid = || "JOURNAL_WINDOW_INVALID".to_string();
    let since = Utc
        .timestamp_opt(since_epoch, 0)
        .single()
        .ok_or_else(invalid)?;
    let until = Utc
        .timestamp_opt(until_epoch, 0)
        .single()
        .ok_or_else(invalid)?;
    // Both epochs are inside chrono's range here, so the differences cannot overflow.
    if until_epoch <= since_epoch
        || until_epoch - since_epoch > JOURNAL_WINDOW_MAX_SECS
        || now.timestamp() - since_epoch > JOURNAL_WINDOW_MAX_AGE_SECS
    {
        return Err(invalid());
    }
    Ok((since, until))
}

/// The leading ISO time of a `short-iso` line, with `+0000` or `+00:00` as the offset (the
/// spelling depends on the systemd version) and optional fractional seconds.
fn parse_journal_time(token: &str) -> Option<DateTime<Utc>> {
    const FORMATS: [&str; 4] = [
        "%Y-%m-%dT%H:%M:%S%z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M:%S%.f%:z",
    ];
    if !token.starts_with(|c: char| c.is_ascii_digit()) || !token.contains('T') {
        return None;
    }
    FORMATS
        .iter()
        .find_map(|f| DateTime::parse_from_str(token, f).ok())
        .map(|t| t.with_timezone(&Utc))
}

/// The server epoch printed by `date -u +%s`: digits only, so a journal line never passes for it.
fn parse_server_epoch(line: &str) -> Option<i64> {
    let t = line.trim();
    if t.is_empty() || t.len() > 12 || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse().ok()
}

/// One journal line in the PC's zone. The text after the time is sanitised and its client
/// addresses (IPv4 and IPv6) are masked before it leaves Rust (E-08); the time itself is
/// formatted here, so the address masking never touches it.
pub(crate) fn render_line(line: &str) -> String {
    let mask =
        |text: &str| crate::logging::mask_ip_addresses_for_report(&crate::logging::sanitize(text));
    let (token, rest) = match line.split_once(char::is_whitespace) {
        Some((token, rest)) => (token, Some(rest)),
        None => (line, None),
    };
    match parse_journal_time(token) {
        Some(time) => {
            let local = time
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S %:z")
                .to_string();
            match rest {
                Some(rest) => format!("{local} {}", mask(rest)),
                None => local,
            }
        }
        None => mask(line),
    }
}

/// Turn the raw command output into the text shown to the owner (D-11) and measure the server
/// clock against the PC (E-09): the skew is the server's `date -u +%s` minus the midpoint of the
/// PC time before and after the exec, so the exec's own duration does not count as skew.
/// A line journalctl writes about the journal itself, never an entry: `-- No entries --`,
/// `-- Boot <id> --`, `-- Journal begins at … --`.
fn is_journalctl_note(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("-- ") && t.ends_with(" --")
}

pub(crate) fn render_journal_window(
    raw: &str,
    pc_before: DateTime<Utc>,
    pc_after: DateTime<Utc>,
) -> RenderedJournal {
    let first_len = raw.find('\n').map_or(raw.len(), |p| p + 1);
    let server_epoch = parse_server_epoch(&raw[..first_len]);
    let body = if server_epoch.is_some() {
        &raw[first_len..]
    } else {
        raw
    };
    // journalctl's own notes («-- No entries --», «-- Boot … --») are English and not journal lines:
    // `-q` suppresses most of them and this drops any left, so an empty window reads as empty and
    // the viewer says so in the user's language (owner UAT 2026-10-28).
    let newest_first: Vec<&str> = body.lines().filter(|l| !is_journalctl_note(l)).collect();
    let (lines, truncated) =
        chronological_body(&newest_first, body.len(), JOURNAL_WINDOW_CAP_BYTES as usize);
    let midpoint = pc_before.timestamp() + (pc_after.timestamp() - pc_before.timestamp()) / 2;
    let skew_secs = server_epoch.map(|e| e.saturating_sub(midpoint));
    RenderedJournal {
        text: lines
            .iter()
            .map(|l| render_line(l))
            .collect::<Vec<_>>()
            .join("\n"),
        skew_secs,
        skew_note: skew_secs.is_some_and(|s| s.unsigned_abs() > SKEW_NOTE_SECS as u64),
        truncated,
    }
}

/// The journal lines in time order from the newest-first stream `journalctl -r | head -c cap+1`
/// gave, and whether the window was cut (LS-01). More than `cap` bytes means the stream went on:
/// its last line (the oldest one) is then partial and is dropped, so only whole lines remain.
pub(crate) fn chronological_body<'a>(
    newest_first: &[&'a str],
    body_bytes: usize,
    cap: usize,
) -> (Vec<&'a str>, bool) {
    let truncated = body_bytes > cap;
    let keep = if truncated {
        newest_first.len().saturating_sub(1)
    } else {
        newest_first.len()
    };
    let mut lines: Vec<&str> = newest_first[..keep].to_vec();
    lines.reverse();
    (lines, truncated)
}

/// Run a read with a time limit; the timeout becomes the journal timeout code.
async fn bounded_exec<F>(limit: std::time::Duration, fut: F) -> Result<(String, i32), String>
where
    F: std::future::Future<Output = Result<(String, i32), String>>,
{
    match tokio::time::timeout(limit, fut).await {
        Ok(result) => result,
        Err(_) => Err("SSH_JOURNAL_TIMEOUT".to_string()),
    }
}

/// Constant-text read of the server clock alone.
const SERVER_CLOCK_COMMAND: &str = "date -u +%s";

/// The skew the report corrects for: one above 60 s, else none, so the window query and the
/// conversion of the journal's stamps back to PC time (WR-03) always use the same rule.
pub(crate) fn applied_skew(skew_secs: Option<i64>) -> Option<chrono::Duration> {
    skew_secs
        .filter(|s| s.unsigned_abs() > SKEW_NOTE_SECS as u64)
        .map(chrono::Duration::seconds)
}

/// The window as the server's journal stamps it (LS-10). The PC asks for its own period; a server
/// clock `skew_secs` ahead stamps those moments `skew_secs` later, so a skew above 60 s moves both
/// ends by it. Without the move a skew above the 15 minute margin left the section empty. A skew
/// within 60 s, or an unknown one, leaves the window as it is.
pub(crate) fn server_window(
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    skew_secs: Option<i64>,
) -> (DateTime<Utc>, DateTime<Utc>) {
    match applied_skew(skew_secs) {
        Some(shift) => match (
            since.checked_add_signed(shift),
            until.checked_add_signed(shift),
        ) {
            (Some(since), Some(until)) => (since, until),
            _ => (since, until),
        },
        None => (since, until),
    }
}

/// Read the endpoint journal of one window, bounded by 30 s in total and by the output cap.
///
/// The server clock is read first and the window is moved by its skew (LS-10); both reads share
/// one deadline. The window read prints the clock again, and that second reading is the skew the
/// report states (E-09).
///
/// Why the quiet exec: the echoing one writes every output line to app.log, which would copy
/// server text (client addresses among it) into the PC's log (Pitfall 5, D-29).
pub(crate) async fn fetch_journal_window(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<RenderedJournal, String> {
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_secs(JOURNAL_FETCH_TIMEOUT_SECS);
    let timed_out = || "SSH_JOURNAL_TIMEOUT".to_string();
    let probe_before = Utc::now();
    let probe = tokio::time::timeout_at(
        deadline.min(tokio::time::Instant::now() + std::time::Duration::from_secs(5)),
        exec_command_quiet(handle, SERVER_CLOCK_COMMAND),
    )
    .await;
    let probe_after = Utc::now();
    let skew = match probe {
        Ok(Ok((output, _))) => render_journal_window(&output, probe_before, probe_after).skew_secs,
        _ => None,
    };
    let (since, until) = server_window(since, until, skew);
    let command = build_journal_window_command(sudo, since, until, JOURNAL_WINDOW_CAP_BYTES);
    // The PC time is taken right before and after, so the skew excludes the exec's duration.
    let pc_before = Utc::now();
    let (output, _exit) = tokio::time::timeout_at(deadline, exec_command_quiet(handle, &command))
        .await
        .map_err(|_| timed_out())??;
    let pc_after = Utc::now();
    // R2-03: the exit code above is `head`'s; journalctl's own status rides in the stream.
    let output = checked_journal_output(&output, JOURNAL_WINDOW_CAP_BYTES)?;
    Ok(render_journal_window(&output, pc_before, pc_after))
}

/// Tauri-facing read of a window given as two epochs (the incident report and the server
/// panel pass the drop's time range).
pub async fn get_journal_window(
    _app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    since_epoch: i64,
    until_epoch: i64,
) -> Result<RenderedJournal, String> {
    let (since, until) = validate_window(since_epoch, until_epoch, Utc::now())?;
    let sudo = quiet_sudo(handle).await;
    fetch_journal_window(handle, sudo, since, until).await
}

// ── Endpoint verbose journal switch (Phase 37.1, D-18, E-02, E-13) ───────────────

/// What the server panel shows about the endpoint's journal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JournalStatus {
    pub loglevel: String,
    pub verbose: bool,
    /// True when a `tt-chain-client` unit exists, so a restart also drops the relay chain.
    pub chain_entry: bool,
    /// True when the app's own level drop-in is on the server. A verbose level without it was set
    /// by hand in the unit, and the switch cannot turn that off (E-02).
    pub app_owned: bool,
}

/// A level is plain when it is 1 to 10 lowercase letters; anything else is shown as "unknown".
fn is_plain_level(level: &str) -> bool {
    !level.is_empty() && level.len() <= 10 && level.bytes().all(|b| b.is_ascii_lowercase())
}

/// App-owned unit drop-in that runs the endpoint with `-l debug` (D-18). The endpoint has no log
/// level key in `vpn.toml`: its level is the command-line flag `-l` / `--loglvl` (`info`, `debug`,
/// `trace`; default `info`), so the switch overrides `ExecStart` here and never edits the unit.
pub(crate) const LOGLEVEL_UNIT_DROPIN: &str =
    "/etc/systemd/system/trusttunnel.service.d/40-tt-loglevel.conf";

/// The endpoint unit as the install copies it from the upstream `trusttunnel.service.template`.
const ENDPOINT_UNIT_FILE: &str = "/etc/systemd/system/trusttunnel.service";

/// The unit's own `ExecStart` could not be read or holds characters outside the whitelist, so the
/// switch refused and changed nothing.
pub(crate) const ERR_LOGLEVEL_UNIT_UNSUPPORTED: &str = "SSH_LOGLEVEL_UNIT_UNSUPPORTED";

/// The drop-in could not be written or removed, or systemd did not reload it; no restart was run.
pub(crate) const ERR_LOGLEVEL_APPLY_FAILED: &str = "SSH_LOGLEVEL_APPLY_FAILED";
/// The drop-in was written and loaded, but the unit still runs another level: a later drop-in of
/// the owner overrides `ExecStart`. The app's drop-in is removed again and nothing restarts.
pub(crate) const ERR_LOGLEVEL_NOT_EFFECTIVE: &str = "SSH_LOGLEVEL_NOT_EFFECTIVE";
/// systemd printed no start command for the unit: the unit is not loaded, or `sudo` refused the
/// read. Its own code, because the journal-read one names journalctl, which this read never runs.
pub(crate) const ERR_LOGLEVEL_READ_FAILED: &str = "SSH_LOGLEVEL_READ_FAILED";

/// Longest `ExecStart` value the switch copies into its drop-in.
const EXEC_START_MAX_LEN: usize = 512;

/// The level the endpoint runs at, from `systemctl show -p ExecStart --value trusttunnel`: the
/// `-l` / `--loglvl` value in the `argv[]` part (the last one when it repeats). No flag is the
/// default `info`; a level set by hand (`trace` in the unit, ...) is returned as it is (E-02).
/// No `argv[]` (unit not loaded, read refused) or a value that is not a plain level is `unknown`.
pub(crate) fn parse_effective_loglevel(show_output: &str) -> String {
    let Some(argv) = show_output
        .split_once("argv[]=")
        .map(|(_, rest)| rest.split(" ;").next().unwrap_or(rest))
    else {
        return "unknown".to_string();
    };
    match level_in_tokens(argv.split_whitespace()) {
        None => "info".to_string(),
        Some(level) if is_plain_level(level) => level.to_string(),
        Some(_) => "unknown".to_string(),
    }
}

/// The value of the last `-l <x>`, `-l<x>`, `-l=<x>`, `--loglvl <x>` or `--loglvl=<x>` in a
/// command line. A flag with no value after it gives an empty value.
fn level_in_tokens<'a>(tokens: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let mut tokens = tokens.peekable();
    let mut level = None;
    while let Some(token) = tokens.next() {
        if token == "-l" || token == "--loglvl" {
            level = Some(tokens.next().unwrap_or(""));
        } else if let Some(value) = attached_level(token) {
            level = Some(value);
        }
    }
    level
}

/// `--loglvl=<x>`, `-l=<x>` or `-l<x>`: the value of a level flag written as one token.
fn attached_level(token: &str) -> Option<&str> {
    if let Some(value) = token.strip_prefix("--loglvl=") {
        return Some(value);
    }
    if token.starts_with("--") {
        return None;
    }
    let value = token.strip_prefix("-l")?;
    (!value.is_empty()).then(|| value.strip_prefix('=').unwrap_or(value))
}

/// `debug` and `trace` are the levels that fill the journal.
pub(crate) fn is_verbose_level(level: &str) -> bool {
    matches!(level, "debug" | "trace")
}

/// The unit's own `ExecStart`: the value of the last `ExecStart=` line of the unit file, which is
/// the one systemd runs. Read from the file, never from `systemctl show`, which would return the
/// drop-in's override. `None` when there is none or the last one is empty (a reset).
pub(crate) fn base_exec_start(unit_text: &str) -> Option<&str> {
    unit_text
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| key.trim() == "ExecStart")
        .map(|(_, value)| value)
        .next_back()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// SAFETY-01 whitelist for an `ExecStart` copied into the drop-in: letters, digits, space and
/// `-`, `_`, `.`, `/`, `=`. That keeps out shell syntax (quotes, `$`, `;`, backslash line
/// continuations) and systemd syntax (`%` specifiers, `$VAR` expansion, quoting), so splitting on
/// spaces here reads the command exactly as systemd does.
pub(crate) fn is_safe_exec_start(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= EXEC_START_MAX_LEN
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b'.' | b'/' | b'=')
        })
}

/// The command line without any level flag and its value, words joined by one space.
pub(crate) fn strip_loglevel_tokens(exec_start: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut tokens = exec_start.split_whitespace();
    while let Some(token) = tokens.next() {
        if token == "-l" || token == "--loglvl" {
            tokens.next();
        } else if attached_level(token).is_none() {
            kept.push(token);
        }
    }
    kept.join(" ")
}

/// The drop-in's `ExecStart`: the unit's own command without its level flags, plus `-l debug`.
/// The endpoint's parser refuses a repeated flag, so an existing one is dropped, not doubled.
/// Refuses with [`ERR_LOGLEVEL_UNIT_UNSUPPORTED`] when the unit has no usable `ExecStart` or it
/// fails the whitelist; nothing on the server changes then.
pub(crate) fn debug_exec_start(unit_text: &str) -> Result<String, String> {
    let refused = || ERR_LOGLEVEL_UNIT_UNSUPPORTED.to_string();
    let base = base_exec_start(unit_text).ok_or_else(refused)?;
    if !is_safe_exec_start(base) {
        return Err(refused());
    }
    let command = strip_loglevel_tokens(base);
    if command.is_empty() {
        return Err(refused());
    }
    Ok(format!("{command} -l debug"))
}

/// Constant-text read of the unit's current command; the level is parsed from its `argv[]`.
fn build_exec_start_show_command(sudo: &str) -> String {
    format!("{sudo}systemctl show -p ExecStart --value trusttunnel")
}

/// Constant-text check for the app's own level drop-in (E-02: only it can be switched off).
fn build_loglevel_owned_command(sudo: &str) -> String {
    format!("if {sudo}test -f {LOGLEVEL_UNIT_DROPIN}; then echo TT_LL_OWNED=1; fi")
}

/// Constant-text read of the unit file, for its own `ExecStart`.
fn build_unit_read_command(sudo: &str) -> String {
    format!("{sudo}cat {ENDPOINT_UNIT_FILE}")
}

/// Switch-on script. Only the sudo prefix and `exec_start` (already through
/// [`debug_exec_start`], so it holds no quote, `$`, `@` or `%`) are interpolated. The drop-in
/// clears the unit's `ExecStart` and sets the debug one. It is written like the journald drop-ins:
/// `mktemp` inside the root-owned directory, owner and symlink checks, then an atomic `mv`. No
/// heredoc (a heredoc added later must use an `EOF_<uuid>` delimiter). `TT_LOGLEVEL_RESULT=ready`
/// is printed only when the drop-in is in place and systemd reloaded it. A drop-in this run wrote
/// that systemd did not reload is removed again (`rolled_back`): left in place it would switch the
/// journal on silently at the next reboot, after the user was told nothing changed.
pub(crate) fn build_loglevel_on_script(sudo: &str, exec_start: &str) -> String {
    let lines = format!("'[Service]' 'ExecStart=' 'ExecStart={exec_start}'");
    let put = put_block(
        JOURNAL_UNIT_DIR,
        "40-tt-loglevel",
        LOGLEVEL_UNIT_DROPIN,
        &lines,
        "TT_LL_CHANGED",
    );
    r##"TT_LL_CHANGED=0
@PUT@
if @SUDO@test -f @DROPIN@ && @SUDO@systemctl daemon-reload 2>/dev/null; then
  echo TT_LOGLEVEL_RESULT=ready
elif [ "$TT_LL_CHANGED" = 1 ]; then
  @SUDO@rm -f @DROPIN@ 2>/dev/null && echo TT_LOGLEVEL_RESULT=rolled_back
fi
exit 0
"##
    .replace("@PUT@", &put)
    .replace("@DROPIN@", LOGLEVEL_UNIT_DROPIN)
    .replace("@SUDO@", sudo)
}

/// Switch-off script: removes only the app's drop-in (never the directory or another file in it)
/// and reloads systemd. Constant text except the sudo prefix. With no drop-in on disk but a unit
/// systemd still holds from it (an earlier removal whose reload failed), it reloads now and reports
/// `removed`, so a retry finishes the switch instead of staying on for good.
pub(crate) fn build_loglevel_off_script(sudo: &str) -> String {
    r##"if @SUDO@test -e @DROPIN@ || @SUDO@test -L @DROPIN@; then
  if @SUDO@rm -f @DROPIN@ 2>/dev/null && ! @SUDO@test -e @DROPIN@ && ! @SUDO@test -L @DROPIN@; then
    if @SUDO@systemctl daemon-reload 2>/dev/null; then
      echo TT_LOGLEVEL_RESULT=removed
    else
      echo TT_LOGLEVEL_RESULT=reload_failed
    fi
  else
    echo TT_LOGLEVEL_RESULT=remove_failed
  fi
elif [ "$(@SUDO@systemctl show -p NeedDaemonReload --value trusttunnel 2>/dev/null)" = yes ] && @SUDO@systemctl daemon-reload 2>/dev/null; then
  echo TT_LOGLEVEL_RESULT=removed
else
  echo TT_LOGLEVEL_RESULT=absent
fi
exit 0
"##
    .replace("@DROPIN@", LOGLEVEL_UNIT_DROPIN)
    .replace("@SUDO@", sudo)
}

/// Install and repair (D-18): the verbose journal drop-in is removed before the fresh unit is
/// copied, so the panel then shows the journal off. Removed rather than rebuilt from the new
/// unit's `ExecStart`: a rebuild is a second write in the start path that can fail the whitelist
/// or half-apply, and a drop-in left from the old unit could start the endpoint with a command the
/// new unit no longer has. Constant text except the sudo prefix; no reload here, the start chain
/// reloads after its copy. `TT_LOGLEVEL_RESET=1` only when the file existed and is gone.
pub(crate) fn build_loglevel_reset_command(sudo: &str) -> String {
    r##"if @SUDO@test -e @DROPIN@ || @SUDO@test -L @DROPIN@; then
  @SUDO@rm -f @DROPIN@ 2>/dev/null && echo TT_LOGLEVEL_RESET=1
fi
exit 0
"##
    .replace("@DROPIN@", LOGLEVEL_UNIT_DROPIN)
    .replace("@SUDO@", sudo)
}

/// The fixed deploy-log line when a repair switched the verbose journal off (D-29: no server text).
pub(crate) const LOGLEVEL_RESET_LOG_LINE: (&str, &str) = (
    "info",
    "Detailed server journal switched off by the repair; switch it on again in the server's Logs panel if needed",
);

pub(crate) fn loglevel_was_reset(output: &str) -> bool {
    has_marker(output, "TT_LOGLEVEL_RESET=1")
}

/// Remove the verbose journal drop-in before the unit is replaced (D-18) and say so in the deploy
/// log. Never returns an error and is bounded by 15 s: the start chain removes the file again in
/// the same command as the unit copy, so a skipped step still leaves no stale drop-in.
pub(crate) async fn reset_loglevel_for_repair(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> bool {
    let reset = matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            exec_command_quiet(handle, &build_loglevel_reset_command(sudo)),
        )
        .await,
        Ok(Ok((output, _))) if loglevel_was_reset(&output)
    );
    if reset {
        let (level, text) = LOGLEVEL_RESET_LOG_LINE;
        emit_log(app, level, text);
    }
    reset
}

fn has_marker(output: &str, marker: &str) -> bool {
    output.lines().any(|line| line.trim() == marker)
}

/// The switch-on script's outcome. A drop-in that was not written (unsafe directory, failed
/// `mv`) or a reload that did not run is [`ERR_LOGLEVEL_APPLY_FAILED`], so no restart follows.
pub(crate) fn judge_loglevel_on(output: &str) -> Result<(), String> {
    let not_written = has_marker(output, "TT_JOURNAL_NOTE=unsafe_target")
        || has_marker(output, "TT_JOURNAL_NOTE=write_failed");
    if not_written || !has_marker(output, "TT_LOGLEVEL_RESULT=ready") {
        return Err(ERR_LOGLEVEL_APPLY_FAILED.to_string());
    }
    Ok(())
}

/// The switch-off script's outcome: `Ok(true)` when the drop-in was removed and reloaded, so the
/// endpoint must restart; `Ok(false)` when there was none, so nothing changed and no restart is
/// needed. A failed removal or reload is [`ERR_LOGLEVEL_APPLY_FAILED`].
pub(crate) fn judge_loglevel_off(output: &str) -> Result<bool, String> {
    if has_marker(output, "TT_LOGLEVEL_RESULT=removed") {
        Ok(true)
    } else if has_marker(output, "TT_LOGLEVEL_RESULT=absent") {
        Ok(false)
    } else {
        Err(ERR_LOGLEVEL_APPLY_FAILED.to_string())
    }
}

/// `vpn.toml` without the top-level `loglevel` key an earlier build wrote there (the endpoint
/// never read it). toml_edit keeps every other key, table, comment and the order; a comment block
/// above the removed key moves to the item that followed it. `None` when there is no such key or
/// the text is empty or unreadable, so nothing is written back.
pub(crate) fn remove_legacy_loglevel(toml_text: &str) -> Option<String> {
    if toml_text.trim().is_empty() {
        return None;
    }
    let mut doc: toml_edit::DocumentMut = toml_text.parse().ok()?;
    let root = doc.as_table_mut();
    if !root.get("loglevel").is_some_and(toml_edit::Item::is_value) {
        return None;
    }
    let comment = root
        .key("loglevel")
        .and_then(|key| key.leaf_decor().prefix())
        .and_then(|prefix| prefix.as_str())
        .filter(|prefix| prefix.contains('#'))
        .map(str::to_owned);
    let next_value = root
        .iter()
        .skip_while(|(name, _)| *name != "loglevel")
        .skip(1)
        .find(|(_, item)| item.is_value())
        .map(|(name, _)| name.to_owned());
    let first_table = root
        .iter()
        .filter_map(|(name, item)| Some((item.as_table()?.position()?, name.to_owned())))
        .min()
        .map(|(_, name)| name);
    root.remove("loglevel");
    if let Some(comment) = comment {
        let joined = |own: Option<&str>| format!("{comment}{}", own.unwrap_or(""));
        if let Some(mut key) = next_value.as_deref().and_then(|name| root.key_mut(name)) {
            let own = key
                .leaf_decor()
                .prefix()
                .and_then(|p| p.as_str())
                .map(str::to_owned);
            key.leaf_decor_mut().set_prefix(joined(own.as_deref()));
        } else if let Some(table) = first_table
            .as_deref()
            .and_then(|name| root.get_mut(name))
            .and_then(toml_edit::Item::as_table_mut)
        {
            let own = table
                .decor()
                .prefix()
                .and_then(|p| p.as_str())
                .map(str::to_owned);
            table.decor_mut().set_prefix(joined(own.as_deref()));
        } else {
            let own = doc.trailing().as_str().map(str::to_owned);
            doc.set_trailing(joined(own.as_deref()));
        }
    }
    Some(doc.to_string())
}

/// Constant-text check for a relay-chain entry (E-13): a `tt-chain-client` unit exists. Prints a
/// fixed marker only; no unit text reaches the app.
pub(crate) fn build_chain_probe_command(sudo: &str) -> String {
    format!(
        "{sudo}systemctl cat tt-chain-client >/dev/null 2>&1 && echo TT_CHAIN_ENTRY=1 || echo TT_CHAIN_ENTRY=0"
    )
}

pub(crate) fn parse_chain_probe(output: &str) -> bool {
    output.lines().any(|l| l.trim() == "TT_CHAIN_ENTRY=1")
}

/// Poll up to `attempts` times, `pause` apart (no pause after the last one); true at the first
/// positive answer.
async fn wait_until_active<F, Fut>(attempts: u32, pause: std::time::Duration, mut probe: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for attempt in 0..attempts {
        if probe().await {
            return true;
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(pause).await;
        }
    }
    false
}

/// What systemd says about the endpoint process: whether it is active, its main pid and when it
/// last entered the active state (monotonic microseconds). A restart changes the last two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EndpointState {
    pub active: bool,
    pub main_pid: u64,
    pub entered: u64,
}

/// Constant-text read of the three properties as `Name=value` lines.
fn build_endpoint_state_command(sudo: &str) -> String {
    format!(
        "{sudo}systemctl show -p ActiveState -p MainPID -p ActiveEnterTimestampMonotonic trusttunnel"
    )
}

/// The three properties from `systemctl show` output, in any order. `None` when one is missing or
/// not a number, so a garbled answer never passes for a state.
pub(crate) fn parse_endpoint_state(output: &str) -> Option<EndpointState> {
    let (mut active, mut pid, mut entered) = (None, None, None);
    for line in output.lines().map(str::trim) {
        match line.split_once('=') {
            Some(("ActiveState", value)) => active = Some(value == "active"),
            Some(("MainPID", value)) => pid = value.parse::<u64>().ok(),
            Some(("ActiveEnterTimestampMonotonic", value)) => entered = value.parse::<u64>().ok(),
            _ => {}
        }
    }
    Some(EndpointState {
        active: active?,
        main_pid: pid?,
        entered: entered?,
    })
}

/// True only for an active process that is not the one seen before the write: another main pid or
/// another entry into the active state. Without the state before, nothing can be proven.
pub(crate) fn endpoint_restarted(before: Option<&EndpointState>, now: &EndpointState) -> bool {
    let Some(before) = before else {
        return false;
    };
    now.active && (now.main_pid != before.main_pid || now.entered != before.entered)
}

/// One quiet state read, bounded by 3 s.
async fn read_endpoint_state(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> Option<EndpointState> {
    match tokio::time::timeout(
        std::time::Duration::from_secs(3),
        exec_command_quiet(handle, &build_endpoint_state_command(sudo)),
    )
    .await
    {
        Ok(Ok((output, 0))) => parse_endpoint_state(&output),
        _ => None,
    }
}

/// LS-03: the endpoint is back only when its restart was queued (its own exit code) and a fresh
/// process is active. The old process answering `active` before the queued restart stops it never
/// counts. Polls up to `attempts` times, `pause` apart.
async fn confirm_restart<F, Fut>(
    restart_queued: bool,
    before: Option<EndpointState>,
    attempts: u32,
    pause: std::time::Duration,
    mut probe: F,
) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<EndpointState>>,
{
    if !restart_queued {
        return false;
    }
    wait_until_active(attempts, pause, || {
        let next = probe();
        async move {
            next.await
                .is_some_and(|now| endpoint_restarted(before.as_ref(), &now))
        }
    })
    .await
}

/// R2-08: a restart systemd refused to queue (a broken unit, `sudo` refused for `systemctl`) is the
/// restart-failed code, as in the raw writer. The new level is on disk, the old process still runs
/// the old one and no restart is coming, so it must not read as a restart that is only slow.
fn restart_queued_or_refused(queued: bool) -> Result<(), String> {
    if queued {
        Ok(())
    } else {
        Err(super::server_config::ERR_VPN_TOML_RESTART_FAILED.to_string())
    }
}

/// The level the endpoint runs at now, read from systemd with the quiet exec, bounded by 10 s.
///
/// A failed or timed-out read, or an answer without the unit's command, is an error and never a
/// level: the panel then keeps the level it last knew instead of drawing the switch off over a
/// server that may run verbose (FE-01).
async fn read_effective_loglevel(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> Result<String, String> {
    let (output, code) = bounded_exec(
        std::time::Duration::from_secs(10),
        exec_command_quiet(handle, &build_exec_start_show_command(sudo)),
    )
    .await?;
    effective_level_of(&output, code)
}

/// `Err` for a command that never reported an exit status (`exec_command_quiet` answers -1 then):
/// the connection was cut while it ran. That is no answer from the server, so it must not read like
/// one; the panel tries such a read once more on a new connection.
fn cut_off(code: i32) -> Result<(), String> {
    if code < 0 {
        return Err("SSH_EXEC_FAILED|no exit status".to_string());
    }
    Ok(())
}

/// The level from one `systemctl show` answer, or [`ERR_LOGLEVEL_READ_FAILED`] when the command
/// failed or printed no `argv[]` (the unit is not loaded, or `sudo` refused the read).
pub(crate) fn effective_level_of(output: &str, code: i32) -> Result<String, String> {
    cut_off(code)?;
    if code != 0 || !output.contains("argv[]=") {
        return Err(ERR_LOGLEVEL_READ_FAILED.to_string());
    }
    Ok(parse_effective_loglevel(output))
}

/// Whether the app's own level drop-in is on the server; a failed read is an error, so a switch
/// is never offered for a level the app did not set.
async fn read_loglevel_owned(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> Result<bool, String> {
    let (output, code) = bounded_exec(
        std::time::Duration::from_secs(10),
        exec_command_quiet(handle, &build_loglevel_owned_command(sudo)),
    )
    .await?;
    cut_off(code)?;
    Ok(has_marker(&output, "TT_LL_OWNED=1"))
}

/// One quiet exec of the switch, bounded by `secs`; a timeout becomes `timeout_code`, so the
/// panel says what did not happen instead of a journal-read timeout.
async fn switch_exec(
    handle: &client::Handle<SshHandler>,
    command: &str,
    secs: u64,
    timeout_code: &str,
) -> Result<(String, i32), String> {
    tokio::time::timeout(
        std::time::Duration::from_secs(secs),
        exec_command_quiet(handle, command),
    )
    .await
    .map_err(|_| timeout_code.to_string())?
}

/// Remove the `loglevel` key an earlier build wrote into `vpn.toml` (the endpoint never read it).
/// An unreadable file is left alone; a failed write is returned.
///
/// R2-CAM-WR-06: nothing is written unless the server answered that no site change is
/// unfinished (a restore of its saved copy would undo the write). The key is never read by the
/// endpoint, so skipping is harmless and the level switch itself goes on.
async fn clear_legacy_loglevel(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
) -> Result<(), String> {
    let sudo = quiet_sudo(handle).await;
    if !matches!(
        super::server_config::site_change_pending(handle, sudo).await,
        Ok(Some(false))
    ) {
        return Ok(());
    }
    let Ok(config) = super::server_config::get_server_config(app, handle).await else {
        return Ok(());
    };
    match remove_legacy_loglevel(&config) {
        Some(cleaned) => {
            super::server_config::write_vpn_toml_file(app, handle, &cleaned, "loglevel").await
        }
        None => Ok(()),
    }
}

/// Read the endpoint's journal level and whether the server is a relay-chain entry.
///
/// E-02: the level is the one the endpoint runs at, read from the unit's current `ExecStart`
/// (`-l` / `--loglvl`) every time, never from a local flag or `vpn.toml`, so a level set by hand
/// in the unit shows as it is and the panel never claims a level the endpoint does not run.
pub async fn read_journal_status(
    _app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
) -> Result<JournalStatus, String> {
    let sudo = quiet_sudo(handle).await;
    let loglevel = read_effective_loglevel(handle, sudo).await?;
    let app_owned = read_loglevel_owned(handle, sudo).await?;
    let chain_entry = matches!(
        exec_command_quiet(handle, &build_chain_probe_command(sudo)).await,
        Ok((output, _)) if parse_chain_probe(&output)
    );
    Ok(JournalStatus {
        verbose: is_verbose_level(&loglevel),
        loglevel,
        chain_entry,
        app_owned,
    })
}

/// Switch the endpoint's verbose journal by hand (D-18) and report whether the endpoint came
/// back. The level is the endpoint's `-l` flag, read only at start, so a change restarts it.
///
/// On: when the endpoint already runs verbose (`debug`, or `trace` set by hand) nothing changes.
/// Otherwise the app-owned drop-in [`LOGLEVEL_UNIT_DROPIN`] gets the unit's own `ExecStart` plus
/// `-l debug`; a unit whose `ExecStart` cannot be read or fails the whitelist is refused before
/// anything is written. Off: only that drop-in is removed; without it nothing changes, so a level
/// the owner set in the unit stays (E-02). Either way systemd reloads before the restart.
/// Unchanged returns `Ok(true)` without a restart.
///
/// The `loglevel` key an earlier build wrote into `vpn.toml` is removed in the same operation
/// (the endpoint never read it); `vpn.toml` gets no level key any more.
pub async fn set_endpoint_loglevel(
    app: &tauri::AppHandle,
    handle: &client::Handle<SshHandler>,
    params: &SshParams,
    verbose: bool,
) -> Result<bool, String> {
    let sudo = quiet_sudo(handle).await;
    clear_legacy_loglevel(app, handle).await?;
    let script = if verbose {
        if is_verbose_level(&read_effective_loglevel(handle, sudo).await?) {
            return Ok(true);
        }
        let (unit, code) = switch_exec(
            handle,
            &build_unit_read_command(sudo),
            10,
            ERR_LOGLEVEL_UNIT_UNSUPPORTED,
        )
        .await?;
        if code != 0 {
            return Err(ERR_LOGLEVEL_UNIT_UNSUPPORTED.to_string());
        }
        build_loglevel_on_script(sudo, &debug_exec_start(&unit)?)
    } else {
        build_loglevel_off_script(sudo)
    };
    // LS-03: the state before the change is what a restarted process must differ from.
    let before = read_endpoint_state(handle, sudo).await;
    let (output, _) = switch_exec(handle, &script, 30, ERR_LOGLEVEL_APPLY_FAILED).await?;
    if verbose {
        judge_loglevel_on(&output)?;
        // The drop-in is loaded; a later drop-in of the owner can still override `ExecStart`. Then
        // the endpoint would restart at its old level while the panel says it is on, so the app's
        // drop-in is taken back and nothing restarts.
        if !is_verbose_level(&read_effective_loglevel(handle, sudo).await?) {
            let _ = switch_exec(
                handle,
                &build_loglevel_off_script(sudo),
                30,
                ERR_LOGLEVEL_APPLY_FAILED,
            )
            .await;
            return Err(ERR_LOGLEVEL_NOT_EFFECTIVE.to_string());
        }
    } else if !judge_loglevel_off(&output)? {
        return Ok(true);
    }
    restart_queued_or_refused(super::server_config::restart_endpoint(app, handle, sudo).await)?;
    let Ok(fresh) = restart::connection_after_restart(app, handle, params).await else {
        return Ok(false);
    };
    let handle = fresh.as_ref().unwrap_or(handle);
    // Up to 20 polls one second apart, with a hard bound over the whole wait. No timer or job is
    // left on the server.
    let back = tokio::time::timeout(
        std::time::Duration::from_secs(25),
        confirm_restart(true, before, 20, std::time::Duration::from_secs(1), || {
            read_endpoint_state(handle, sudo)
        }),
    )
    .await
    .unwrap_or(false);
    Ok(back)
}

// ── Relay-chain exit host (Phase 37.1, E-13) ──────────────────────────────────

/// Where the relay-chain entry's own client config lives (mode 0600, so it needs sudo).
const CHAIN_CLIENT_CONFIG: &str = "/opt/tt-chain/client.toml";

/// Constant-text command that prints only the first `addresses` value of the chain client's
/// config. The file also holds the chain user's password, so it is never printed: `sed -n` with a
/// capture and the `p` flag emits the captured address of a matching line and nothing else.
pub(crate) fn build_chain_exit_probe(sudo: &str) -> String {
    r##"@SUDO@sed -n 's/^[[:space:]]*addresses[[:space:]]*=[[:space:]]*\[[[:space:]]*"\([^"]*\)".*/\1/p' @CONFIG@ | head -n 1"##
        .replace("@CONFIG@", CHAIN_CLIENT_CONFIG)
        .replace("@SUDO@", sudo)
}

/// A port suffix is 1 to 5 digits.
fn is_port(text: &str) -> bool {
    !text.is_empty() && text.len() <= 5 && text.bytes().all(|b| b.is_ascii_digit())
}

/// The exit host from the probe output: the first line that passes the SSH host whitelist, without
/// its port. Anything else (a sudo warning before it, a shell fragment) is skipped, never used.
pub(crate) fn parse_chain_exit_host(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .find_map(exit_host_of_line)
}

fn exit_host_of_line(first: &str) -> Option<String> {
    let host = if let Some(rest) = first.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        if !after.is_empty() && !after.strip_prefix(':').is_some_and(is_port) {
            return None;
        }
        inside
    } else if first.matches(':').count() == 1 {
        let (name, port) = first.split_once(':')?;
        if !is_port(port) {
            return None;
        }
        name
    } else {
        first
    };
    super::super::sanitize::validate_ssh_host(host).ok()?;
    Some(host.to_string())
}

/// Read the relay-chain exit host (E-13) with the quiet exec, bounded by 10 s. `None` when the
/// file is missing, unreadable or holds nothing that passes the host whitelist. Used by the
/// incident report (37.1-12) and the server panel.
pub(crate) async fn read_chain_exit_host(
    handle: &client::Handle<SshHandler>,
    sudo: &str,
) -> Option<String> {
    let (output, _) = bounded_exec(
        std::time::Duration::from_secs(10),
        exec_command_quiet(handle, &build_chain_exit_probe(sudo)),
    )
    .await
    .ok()?;
    parse_chain_exit_host(&output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script() -> String {
        build_journal_defaults_script("sudo ")
    }

    #[test]
    fn script_names_both_app_owned_dropins() {
        let s = script();
        assert!(s.contains("/etc/systemd/system/trusttunnel.service.d/20-trusttunnel-journal.conf"));
        assert!(s.contains("/etc/systemd/journald.conf.d/50-trusttunnel.conf"));
        assert_eq!(
            JOURNAL_UNIT_DROPIN,
            "/etc/systemd/system/trusttunnel.service.d/20-trusttunnel-journal.conf"
        );
        assert_eq!(
            JOURNALD_DROPIN,
            "/etc/systemd/journald.conf.d/50-trusttunnel.conf"
        );
    }

    #[test]
    fn script_never_writes_the_main_journald_file() {
        // D-23: every line naming the main file (not the `.conf.d/` directory) may only read it.
        let s = script();
        assert!(
            s.contains("/etc/systemd/journald.conf"),
            "the cap scan reads the main file"
        );
        for line in s
            .lines()
            .filter(|l| l.contains("/etc/systemd/journald.conf"))
        {
            let bare = line.replace("/etc/systemd/journald.conf.d", "");
            if !bare.contains("/etc/systemd/journald.conf") {
                continue;
            }
            for write_token in [
                ">", "tee", "sed -i", "mv ", "cp ", "rm ", "chmod", "truncate", "install ",
            ] {
                assert!(
                    !line.contains(write_token),
                    "line touching the main journald file must only read it ({write_token}): {line}"
                );
            }
        }
    }

    #[test]
    fn rate_limit_is_lifted_only_in_the_supported_branch() {
        let s = script();
        assert!(
            s.contains("LogRateLimitIntervalUSec"),
            "support is probed through the property"
        );
        let supported = s.find("\"$TT_RL_OK\" = 1").expect("supported branch");
        let interval = s.find("LogRateLimitIntervalSec=0").expect("interval line");
        let burst = s.find("LogRateLimitBurst=0").expect("burst line");
        let note = s
            .find("TT_JOURNAL_NOTE=ratelimit_unsupported")
            .expect("unsupported note");
        assert!(supported < interval && supported < burst);
        assert!(
            interval < note && burst < note,
            "the note belongs to the else branch"
        );
    }

    #[test]
    fn probe_falls_back_to_the_systemd_version_number() {
        let s = script();
        assert!(s.contains("systemctl --version"));
        assert!(s.contains("-ge 240"));
    }

    #[test]
    fn script_sets_persistent_storage_and_prepares_the_journal_directory() {
        let s = script();
        assert!(s.contains("Storage=persistent"));
        assert!(s.contains("mkdir -p /var/log/journal"));
        assert!(s.contains("systemd-tmpfiles --create --prefix /var/log/journal"));
    }

    /// The text of the `if` block that starts at `opener`, up to its matching `fi` line.
    fn block_after<'a>(s: &'a str, opener: &str) -> &'a str {
        let start = s.find(opener).expect("block opener");
        let end = s[start..].find("\nfi\n").expect("block end") + start;
        &s[start..end]
    }

    #[test]
    fn an_owner_storage_setting_is_left_as_it_is() {
        let s = script();
        // E-15 / SR-03: the same scan that finds an owner cap finds an owner `Storage=`.
        assert!(
            s.contains("grep -Eq '^[[:space:]]*Storage[[:space:]]*=' \"$TT_F\""),
            "{s}"
        );
        let own = block_after(&s, "if [ \"$TT_OWNER_STORAGE\" = 0 ]; then");
        assert!(
            own.contains("TT_STORAGE_ARG=\"Storage=persistent\""),
            "{own}"
        );
        assert!(own.contains("mkdir -p /var/log/journal"), "{own}");
        assert!(own.contains("systemd-tmpfiles --create"), "{own}");
        assert!(own.contains("echo TT_JOURNAL_NOTE=owner_storage"), "{own}");
        // Outside that block nothing sets the storage or makes the journal directory.
        let outside = s.replace(own, "");
        assert!(!outside.contains("Storage=persistent"), "{outside}");
        assert!(!outside.contains("mkdir -p /var/log/journal"), "{outside}");
        assert!(
            s.contains("'[Journal]' $TT_STORAGE_ARG $TT_CAP_ARG"),
            "the drop-in carries the storage line only when the script set it"
        );
        let note = s.find("TT_JOURNAL_NOTE=owner_storage").unwrap();
        let else_at = own.find("else").map(|p| p + s.find(own).unwrap()).unwrap();
        assert!(else_at < note, "the note belongs to the owner branch");
    }

    #[test]
    fn the_owner_storage_note_gives_one_fixed_info_line() {
        assert!(owner_storage_kept(
            "TT_JOURNAL_NOTE=owner_storage\r\nTT_JOURNAL_RESULT=applied\n"
        ));
        assert!(!owner_storage_kept("TT_JOURNAL_RESULT=applied\n"));
        assert_eq!(
            parse_journal_markers("TT_JOURNAL_NOTE=owner_storage\nTT_JOURNAL_RESULT=unchanged\n"),
            JournalDefaultsOutcome::Unchanged,
            "the owner's storage choice is not a failure"
        );
        assert_eq!(
            OWNER_STORAGE_LOG_LINE,
            (
                "info",
                "Journal storage is left as this server's owner set it"
            )
        );
    }

    #[test]
    fn cap_is_min_of_500mb_and_five_percent_and_respects_owner_settings() {
        let s = script();
        assert!(s.contains(&JOURNAL_CAP_MAX_BYTES.to_string()));
        assert!(s.contains("df -Pk /var/log"));
        assert!(s.contains("/ 20"), "5 percent of the filesystem");
        assert!(s.contains("SystemMaxUse="));
        assert!(s.contains("SystemKeepFree"));
        for scanned in [
            "/etc/systemd/journald.conf.d/*.conf",
            "/run/systemd/journald.conf.d/*.conf",
            "/usr/lib/systemd/journald.conf.d/*.conf",
        ] {
            assert!(s.contains(scanned), "owner scan must cover {scanned}");
        }
        // Our own file is skipped by the scan, so a re-run does not mistake its own cap for the owner's.
        assert!(s.contains("\"$TT_F\" = /etc/systemd/journald.conf.d/50-trusttunnel.conf"));
    }

    #[test]
    fn writes_are_idempotent_and_restart_only_on_change() {
        let s = script();
        assert!(s.contains("cmp -s"));
        assert!(s.contains("TT_JOURNAL_RESULT=applied"));
        assert!(s.contains("TT_JOURNAL_RESULT=unchanged"));
        let restart = s
            .find("systemctl restart systemd-journald")
            .expect("journald restart");
        let guard = s
            .rfind("\"$TT_JOURNALD_CHANGED\" = 1")
            .expect("restart guard");
        assert!(guard < restart, "restart sits inside the changed guard");
        let reload = s.find("systemctl daemon-reload").expect("daemon-reload");
        let unit_guard = s.rfind("\"$TT_UNIT_CHANGED\" = 1").expect("reload guard");
        assert!(
            unit_guard < reload,
            "daemon-reload sits inside the changed guard"
        );
    }

    #[test]
    fn temp_files_are_created_by_mktemp_inside_the_root_owned_dropin_directory() {
        // T-37.1-48: no predictable name, no shared temp directory.
        let s = script();
        assert!(s.contains("mktemp /etc/systemd/journald.conf.d/."));
        assert!(s.contains("mktemp /etc/systemd/system/trusttunnel.service.d/."));
        assert!(!s.contains("/tmp/"), "no shared temp directory");
        assert!(!s.contains("$$"), "no shell pid in a name");
        assert!(s.contains("[ ! -L"), "symlink check");
        assert!(s.contains("stat -c %u"), "owner check");
        assert!(s.contains("TT_JOURNAL_NOTE=unsafe_target"));
        // Temp names end in the random part, never in `.conf`, so systemd never reads a leftover.
        assert!(!s.contains(".conf.XXXXXX"));
        assert!(s.contains(".XXXXXX"));
        // The checks come before the atomic rename of every file.
        let first_mv = s.find("mv -f").expect("atomic rename");
        assert!(s[..first_mv].contains("[ ! -L"));
        assert!(s[..first_mv].contains("stat -c %u"));
        assert!(
            s.contains("rm -f \"$TT_TMP\""),
            "unchanged and rejected temp files are removed"
        );
    }

    #[test]
    fn script_never_touches_the_endpoint_unit_and_uses_no_heredoc() {
        let s = script();
        for forbidden in [
            "restart trusttunnel",
            "stop trusttunnel",
            "start trusttunnel",
            "systemctl enable",
            "systemctl stop",
            "systemctl start",
            "<<",
        ] {
            assert!(
                !s.contains(forbidden),
                "script must not contain {forbidden}"
            );
        }
    }

    #[test]
    fn script_ends_with_exit_zero_and_has_no_open_placeholders() {
        let s = script();
        assert_eq!(s.trim_end().lines().last(), Some("exit 0"));
        assert!(!s.contains('@'), "no unreplaced placeholder");
    }

    #[test]
    fn only_the_sudo_prefix_is_interpolated() {
        let marked = build_journal_defaults_script("SUDOX ");
        for needle in [
            "SUDOX mkdir -p",
            "SUDOX mktemp",
            "SUDOX tee",
            "SUDOX mv -f",
            "SUDOX systemctl restart systemd-journald",
        ] {
            assert!(marked.contains(needle), "missing {needle}");
        }
        let root = build_journal_defaults_script("");
        assert!(!root.contains("sudo"), "no sudo for a root session");
        assert_eq!(marked.replace("SUDOX ", ""), root);
    }

    #[test]
    fn script_parses_as_posix_sh_when_a_shell_is_available() {
        // Syntax only (`sh -n`): the script is never executed here. Skipped where no `sh` exists.
        use std::io::Write;
        use std::process::{Command, Stdio};
        for sudo in ["", "sudo "] {
            let Ok(mut child) = Command::new("sh")
                .arg("-n")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
            else {
                return;
            };
            child
                .stdin
                .take()
                .expect("stdin")
                .write_all(build_journal_defaults_script(sudo).as_bytes())
                .expect("write script");
            let out = child.wait_with_output().expect("sh -n result");
            assert!(
                out.status.success(),
                "sh -n rejected the script (sudo={sudo:?}): {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn removal_deletes_only_the_app_journald_file_and_restarts_journald_only_when_it_existed() {
        // D-23: the shared journald.conf.d directory and every other file in it stay.
        let r = build_journal_defaults_removal("sudo ");
        assert!(r.contains("sudo rm -f /etc/systemd/journald.conf.d/50-trusttunnel.conf"));
        assert!(!r.contains("rm -rf"), "no recursive removal: {r}");
        assert!(
            !r.contains("rmdir"),
            "the shared directory is never removed: {r}"
        );
        let guard = r
            .find("if [ -f /etc/systemd/journald.conf.d/50-trusttunnel.conf ]")
            .expect("existence guard");
        let rm = r
            .find("rm -f /etc/systemd/journald.conf.d/50-trusttunnel.conf")
            .expect("rm");
        let restart = r
            .find("systemctl restart systemd-journald")
            .expect("restart");
        let fi = r.rfind("fi").expect("fi");
        assert!(
            guard < rm && rm < restart && restart < fi,
            "restart sits inside the guard: {r}"
        );
        // LS-P1: the unit drop-in is removed by name, never the directory it sits in.
        assert!(r.contains(
            "sudo rm -f /etc/systemd/system/trusttunnel.service.d/20-trusttunnel-journal.conf"
        ));
        // D-18: the verbose journal drop-in goes too, by its own name.
        assert!(
            r.contains("sudo rm -f /etc/systemd/system/trusttunnel.service.d/40-tt-loglevel.conf")
        );
        assert!(!r.contains("rm -rf /etc/systemd/system/trusttunnel.service.d"));
        assert!(
            !r.contains("trusttunnel.service.d/*"),
            "never a glob over the owner's files"
        );
    }

    #[test]
    fn removal_interpolates_only_the_sudo_prefix() {
        let marked = build_journal_defaults_removal("SUDOX ");
        assert!(marked.contains("SUDOX rm -f"));
        assert!(marked.contains("SUDOX systemctl restart systemd-journald"));
        let root = build_journal_defaults_removal("");
        assert!(!root.contains("sudo") && !root.contains('@'));
        assert_eq!(marked.replace("SUDOX ", ""), root);
    }

    #[test]
    fn markers_map_to_the_four_outcomes() {
        assert_eq!(
            parse_journal_markers("TT_JOURNAL_RESULT=applied\n"),
            JournalDefaultsOutcome::Applied
        );
        assert_eq!(
            parse_journal_markers("TT_JOURNAL_RESULT=unchanged\n"),
            JournalDefaultsOutcome::Unchanged
        );
        assert_eq!(
            parse_journal_markers(
                "TT_JOURNAL_NOTE=ratelimit_unsupported\nTT_JOURNAL_RESULT=applied\n"
            ),
            JournalDefaultsOutcome::AppliedWithoutRateLimit
        );
        assert_eq!(
            parse_journal_markers(
                "TT_JOURNAL_NOTE=ratelimit_unsupported\nTT_JOURNAL_RESULT=unchanged\n"
            ),
            JournalDefaultsOutcome::Unchanged,
            "an unchanged repair stays quiet about the old systemd"
        );
        assert_eq!(parse_journal_markers(""), JournalDefaultsOutcome::Failed);
        assert_eq!(
            parse_journal_markers("sudo: a password is required\n"),
            JournalDefaultsOutcome::Failed
        );
    }

    #[test]
    fn markers_tolerate_carriage_returns_and_other_noise() {
        assert_eq!(
            parse_journal_markers(
                "warning\r\nTT_JOURNAL_NOTE=unsafe_target\r\nTT_JOURNAL_RESULT=unchanged\r\n"
            ),
            JournalDefaultsOutcome::UnsafeTarget
        );
    }

    #[test]
    fn a_setting_that_was_not_written_is_never_reported_as_up_to_date() {
        for (output, expected) in [
            (
                "TT_JOURNAL_NOTE=unsafe_target\nTT_JOURNAL_RESULT=unchanged\n",
                JournalDefaultsOutcome::UnsafeTarget,
            ),
            (
                "TT_JOURNAL_NOTE=unsafe_target\nTT_JOURNAL_RESULT=applied\n",
                JournalDefaultsOutcome::UnsafeTarget,
            ),
            (
                "TT_JOURNAL_NOTE=write_failed\nTT_JOURNAL_RESULT=unchanged\n",
                JournalDefaultsOutcome::WriteFailed,
            ),
            (
                "TT_JOURNAL_NOTE=write_failed\nTT_JOURNAL_RESULT=applied\n",
                JournalDefaultsOutcome::WriteFailed,
            ),
        ] {
            assert_eq!(parse_journal_markers(output), expected, "{output:?}");
        }
        assert_eq!(
            outcome_log_line(JournalDefaultsOutcome::UnsafeTarget),
            (
                "warn",
                "Journal settings could not be applied: the folder is not safe to write; the install continues"
            )
        );
        assert_eq!(
            outcome_log_line(JournalDefaultsOutcome::WriteFailed),
            (
                "warn",
                "Journal settings could not be written; the install continues"
            )
        );
    }

    #[test]
    fn every_outcome_has_one_plain_log_line_and_only_failure_warns() {
        for outcome in [
            JournalDefaultsOutcome::Applied,
            JournalDefaultsOutcome::Unchanged,
            JournalDefaultsOutcome::AppliedWithoutRateLimit,
            JournalDefaultsOutcome::Failed,
            JournalDefaultsOutcome::UnsafeTarget,
            JournalDefaultsOutcome::WriteFailed,
        ] {
            let (level, text) = outcome_log_line(outcome);
            assert!(!text.is_empty() && !text.contains('\n'), "{outcome:?}");
            let expected = if matches!(
                outcome,
                JournalDefaultsOutcome::Failed
                    | JournalDefaultsOutcome::UnsafeTarget
                    | JournalDefaultsOutcome::WriteFailed
            ) {
                "warn"
            } else {
                "info"
            };
            assert_eq!(level, expected, "{outcome:?}");
        }
        assert_eq!(
            outcome_log_line(JournalDefaultsOutcome::Failed).1,
            "Journal settings could not be applied; the install continues"
        );
        assert_eq!(
            outcome_log_line(JournalDefaultsOutcome::Applied).1,
            "Journal settings applied"
        );
    }

    // ── journal window ─────────────────────────────────────────────────────

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s)
            .single()
            .expect("valid time")
    }

    fn local_text(t: DateTime<Utc>) -> String {
        t.with_timezone(&Local)
            .format("%Y-%m-%d %H:%M:%S %:z")
            .to_string()
    }

    #[test]
    fn window_command_prints_the_server_clock_then_reads_the_window_with_an_explicit_utc_suffix() {
        let cmd = build_journal_window_command(
            "sudo ",
            utc(2026, 10, 27, 9, 45, 0),
            utc(2026, 10, 27, 10, 15, 0),
            4_000_000,
        );
        assert_eq!(
            cmd,
            "sh -c 'date -u +%s; ( sudo journalctl -u trusttunnel --no-pager -q --utc -o short-iso -r \
             --since \"2026-10-27 09:45:00 UTC\" --until \"2026-10-27 10:15:00 UTC\"; \
             echo \"TT_JOURNAL_EXIT=$?\" ) | head -c 4000001'"
        );
        assert!(cmd.starts_with("sh -c 'date -u +%s"));
    }

    // ── LS-10: the window is read on the server's own clock ──────────────────────

    #[test]
    fn a_skewed_server_clock_moves_the_window_by_the_skew() {
        let since = utc(2026, 10, 27, 9, 45, 0);
        let until = utc(2026, 10, 27, 10, 15, 0);
        // The server runs 20 minutes ahead: its journal stamps the PC's 09:45 as 10:05.
        assert_eq!(
            server_window(since, until, Some(1200)),
            (utc(2026, 10, 27, 10, 5, 0), utc(2026, 10, 27, 10, 35, 0))
        );
        assert_eq!(
            server_window(since, until, Some(-300)),
            (utc(2026, 10, 27, 9, 40, 0), utc(2026, 10, 27, 10, 10, 0))
        );
    }

    #[test]
    fn a_small_or_unknown_skew_leaves_the_window_as_it_is() {
        let since = utc(2026, 10, 27, 9, 45, 0);
        let until = utc(2026, 10, 27, 10, 15, 0);
        for skew in [None, Some(0), Some(60), Some(-60)] {
            assert_eq!(
                server_window(since, until, skew),
                (since, until),
                "{skew:?}"
            );
        }
    }

    #[test]
    fn the_server_clock_is_measured_before_the_window_is_read() {
        let source = include_str!("server_journal.rs").replace("\r\n", "\n");
        let body = source
            .split("pub(crate) async fn fetch_journal_window(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("fetch_journal_window body")
            .split_whitespace()
            .collect::<String>();
        let probe = body.find("SERVER_CLOCK_COMMAND").expect("clock probe");
        let shift = body.find("server_window(").expect("window shift");
        let read = body
            .find("build_journal_window_command(")
            .expect("window read");
        assert!(probe < shift && shift < read, "{body}");
        assert!(
            body.contains("timeout_at("),
            "one deadline for both reads: {body}"
        );
    }

    // ── LS-01: the newest part of the window is kept and a cut is said ───────────

    #[test]
    fn the_window_is_read_newest_first_with_one_byte_over_the_cap() {
        let cmd = build_journal_window_command(
            "",
            utc(2026, 10, 27, 9, 45, 0),
            utc(2026, 10, 27, 10, 15, 0),
            JOURNAL_WINDOW_CAP_BYTES,
        );
        assert!(cmd.contains(" -r "), "newest entries first: {cmd}");
        assert!(cmd.ends_with("| head -c 4000001'"), "{cmd}");
        assert!(!cmd.contains("tail"), "no full read of the window: {cmd}");
    }

    // ── R2-03: a refused read is an error, never an empty window ──────────────────

    #[test]
    fn the_window_command_carries_journalctls_own_status_through_the_pipe() {
        let cmd = build_journal_window_command(
            "sudo -n ",
            utc(2026, 10, 27, 9, 45, 0),
            utc(2026, 10, 27, 10, 15, 0),
            JOURNAL_WINDOW_CAP_BYTES,
        );
        assert!(
            cmd.starts_with("sh -c 'date -u +%s; ( sudo -n journalctl -u trusttunnel "),
            "{cmd}"
        );
        assert!(
            cmd.contains("; echo \"TT_JOURNAL_EXIT=$?\" ) | head -c 4000001'"),
            "{cmd}"
        );
    }

    // R3: `$?` and the pipe are POSIX. The remote login shell may be fish, csh or nu, where `$?`
    // does not parse, and the whole window read then failed as "read failed". The login shell
    // must see nothing but `sh -c` and one single-quoted constant argument.
    #[test]
    fn the_login_shell_sees_only_sh_dash_c_and_one_single_quoted_script() {
        for sudo in ["", "sudo ", "sudo -n "] {
            let cmd = build_journal_window_command(
                sudo,
                utc(2026, 10, 27, 9, 45, 0),
                utc(2026, 10, 27, 10, 15, 0),
                JOURNAL_WINDOW_CAP_BYTES,
            );
            assert!(cmd.starts_with("sh -c '"), "{cmd}");
            assert!(cmd.ends_with('\''), "{cmd}");
            assert_eq!(
                cmd.matches('\'').count(),
                2,
                "the script holds no single quote of its own: {cmd}"
            );
            // Everything outside the quotes is `sh -c `; nothing the login shell would parse.
            let first = cmd.find('\'').expect("opening quote");
            let last = cmd.rfind('\'').expect("closing quote");
            assert_eq!(
                format!("{}{}", &cmd[..first], &cmd[last + 1..]),
                "sh -c ",
                "{cmd}"
            );
            // Inside single quotes no shell expands `$?` or `!`, and the script has no backslash.
            assert!(!cmd.contains('\\') && !cmd.contains('!'), "{cmd}");
        }
    }

    #[test]
    fn a_zero_status_strips_the_marker_and_keeps_the_lines() {
        let raw = "1761559200\n2025-10-27T10:00:01+0000 h u[1]: x\nTT_JOURNAL_EXIT=0\n";
        assert_eq!(
            checked_journal_output(raw, JOURNAL_WINDOW_CAP_BYTES).as_deref(),
            Ok("1761559200\n2025-10-27T10:00:01+0000 h u[1]: x\n")
        );
        let before = utc(2025, 10, 27, 10, 0, 0);
        let out = render_journal_window(
            &checked_journal_output(raw, JOURNAL_WINDOW_CAP_BYTES).unwrap(),
            before,
            before,
        );
        assert!(!out.text.contains("TT_JOURNAL_EXIT"), "{}", out.text);
        assert!(!out.truncated);
    }

    #[test]
    fn an_empty_window_with_a_zero_status_is_a_real_empty_window() {
        assert_eq!(
            checked_journal_output("1761559200\nTT_JOURNAL_EXIT=0\n", JOURNAL_WINDOW_CAP_BYTES)
                .as_deref(),
            Ok("1761559200\n")
        );
    }

    #[test]
    fn a_refused_sudo_or_journalctl_is_the_read_failed_code() {
        // `sudo -n` without a password rule prints its reason on stderr (dropped by the quiet
        // exec) and exits 1: stdout holds the clock line and the marker only.
        for raw in [
            "1761559200\nTT_JOURNAL_EXIT=1\n",
            "1761559200\nTT_JOURNAL_EXIT=1",
            "1761559200\n2025-10-27T10:00:01+0000 h u[1]: x\nTT_JOURNAL_EXIT=124\n",
            "1761559200\nTT_JOURNAL_EXIT=\n",
            "1761559200\nTT_JOURNAL_EXIT=x\n",
            "1761559200\nTT_JOURNAL_EXIT=+0\n",
        ] {
            assert_eq!(
                checked_journal_output(raw, JOURNAL_WINDOW_CAP_BYTES),
                Err(ERR_JOURNAL_READ_FAILED.to_string()),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn a_stream_that_ended_without_its_status_is_the_read_failed_code() {
        for raw in [
            "1761559200\n",
            "",
            "1761559200\n2025-10-27T10:00:01+0000 h u[1]: x\n",
        ] {
            assert_eq!(
                checked_journal_output(raw, JOURNAL_WINDOW_CAP_BYTES),
                Err(ERR_JOURNAL_READ_FAILED.to_string()),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn a_journal_line_that_looks_like_the_marker_is_not_a_status() {
        // Journal lines start with their time, so only the command's own echo is a status line.
        let raw = "1761559200\n2025-10-27T10:00:01+0000 h u[1]: TT_JOURNAL_EXIT=0\n";
        assert_eq!(
            checked_journal_output(raw, JOURNAL_WINDOW_CAP_BYTES),
            Err(ERR_JOURNAL_READ_FAILED.to_string())
        );
    }

    #[test]
    fn a_cut_stream_has_no_status_and_is_kept_as_a_cut_window() {
        // `head` stopped at cap + 1 bytes, so the marker never arrived; the lines are there.
        let cap = 40u64;
        let piped = "2025-10-27T10:00:02+0000 h u[1]: y\n2025-10-27T10:00:01+0000 h";
        let raw = format!("1761559200\n{}", &piped[..cap as usize + 1]);
        assert_eq!(
            checked_journal_output(&raw, cap).as_deref(),
            Ok(raw.as_str())
        );
        // A cut that fell inside the marker itself is a cut too, never a status.
        let fits = "2025-10-27T10:00:01+0000 h u[1]: x\n";
        let marker_cut = format!("1761559200\n{fits}TT_JOURNAL_EXIT=");
        let cap = (fits.len() + "TT_JOURNAL_EXIT=".len() - 1) as u64;
        assert_eq!(
            checked_journal_output(&marker_cut, cap).as_deref(),
            Ok(marker_cut.as_str())
        );
    }

    #[test]
    fn a_window_within_the_cap_is_whole_and_in_time_order() {
        let (lines, cut) = chronological_body(&["c", "b", "a"], 6, 6);
        assert_eq!(lines, vec!["a", "b", "c"]);
        assert!(!cut);
    }

    #[test]
    fn a_moment_window_over_the_cap_loses_only_its_lead_in_and_says_so() {
        // L-16: the window is read around a drop, so the newest lines (the drop) are the ones
        // to keep. `head -c cap+1` gave 7 bytes of a newest-first stream: "new\nmi" — the oldest line
        // ("mid...") is cut and goes, the newest stays.
        let (lines, cut) = chronological_body(&["new", "mi"], 7, 6);
        assert_eq!(lines, vec!["new"]);
        assert!(cut);
    }

    #[test]
    fn render_puts_newest_first_output_in_time_order_and_flags_no_cut() {
        let before = utc(2025, 10, 27, 10, 0, 0);
        let raw = "1761559200\n2025-10-27T10:00:02+0000 h u[1]: second\n\
                   2025-10-27T10:00:01+0000 h u[1]: first\n";
        let out = render_journal_window(raw, before, before);
        assert_eq!(
            out.text,
            format!(
                "{} h u[1]: first\n{} h u[1]: second",
                local_text(utc(2025, 10, 27, 10, 0, 1)),
                local_text(utc(2025, 10, 27, 10, 0, 2))
            )
        );
        assert!(!out.truncated);
    }

    #[test]
    fn render_flags_a_cut_window() {
        let before = utc(2025, 10, 27, 10, 0, 0);
        let line = "2025-10-27T10:00:01+0000 h u[1]: x\n";
        let mut raw = String::from("1761559200\n");
        while raw.len() < JOURNAL_WINDOW_CAP_BYTES as usize + 64 {
            raw.push_str(line);
        }
        raw.truncate(JOURNAL_WINDOW_CAP_BYTES as usize + 1 + "1761559200\n".len());
        let out = render_journal_window(&raw, before, before);
        assert!(out.truncated);
        assert!(
            out.text.lines().all(|l| l.ends_with("h u[1]: x")),
            "the partial line is dropped"
        );
    }

    #[test]
    fn window_command_has_no_epoch_form_no_tz_prefix_and_no_open_placeholder() {
        let cmd = build_journal_window_command(
            "",
            utc(2026, 10, 27, 9, 45, 0),
            utc(2026, 10, 27, 10, 15, 0),
            JOURNAL_WINDOW_CAP_BYTES,
        );
        assert!(!cmd.contains('@'), "no @epoch form: {cmd}");
        assert!(!cmd.contains("TZ="), "no TZ prefix: {cmd}");
        assert!(!cmd.contains("sudo"), "no sudo for a root session: {cmd}");
        assert!(cmd.contains("; ( journalctl -u trusttunnel"));
        assert!(cmd.contains("head -c 4000001"));
    }

    #[test]
    fn window_command_is_valid_posix_sh_when_a_shell_is_available() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        if Command::new("sh").arg("-c").arg("exit 0").output().is_err() {
            return;
        }
        let cmd = build_journal_window_command(
            "sudo ",
            utc(2026, 10, 27, 9, 45, 0),
            utc(2026, 10, 27, 10, 15, 0),
            JOURNAL_WINDOW_CAP_BYTES,
        );
        // R3: the whole line, and the script inside its single quotes, which `sh -c` parses itself.
        let inner = cmd
            .strip_prefix("sh -c '")
            .and_then(|rest| rest.strip_suffix('\''))
            .expect("sh -c with one quoted script");
        for text in [cmd.as_str(), inner] {
            let mut child = Command::new("sh")
                .arg("-n")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("sh");
            child
                .stdin
                .take()
                .expect("stdin")
                .write_all(text.as_bytes())
                .expect("write command");
            let out = child.wait_with_output().expect("sh -n result");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn render_converts_both_offset_spellings_to_the_pc_zone_and_masks_addresses() {
        let t = utc(2025, 10, 27, 10, 0, 1);
        let before = utc(2025, 10, 27, 10, 0, 0);
        let after = utc(2025, 10, 27, 10, 0, 2);
        for stamp in ["2025-10-27T10:00:01+0000", "2025-10-27T10:00:01+00:00"] {
            let raw =
                format!("1761559201\n{stamp} host trusttunnel[1]: client 203.0.113.7 connected\n");
            let out = render_journal_window(&raw, before, after);
            assert_eq!(
                out.text,
                format!(
                    "{} host trusttunnel[1]: client *** connected",
                    local_text(t)
                ),
                "stamp {stamp}"
            );
        }
    }

    #[test]
    fn render_converts_a_non_zero_server_offset_too() {
        let before = utc(2025, 10, 27, 10, 0, 0);
        let raw = "1761559200\n2025-10-27T12:00:01+0200 h u[1]: x\n";
        let out = render_journal_window(raw, before, before);
        assert_eq!(
            out.text,
            format!("{} h u[1]: x", local_text(utc(2025, 10, 27, 10, 0, 1)))
        );
    }

    #[test]
    fn render_masks_ipv6_client_addresses_too() {
        let before = utc(2025, 10, 27, 10, 0, 0);
        let raw = "1761559200\n2025-10-27T10:00:01+0000 h u[1]: client 2001:db8::7 gone\n";
        let out = render_journal_window(raw, before, before);
        assert!(out.text.ends_with("client *** gone"), "{}", out.text);
        assert!(!out.text.contains("2001"), "{}", out.text);
    }

    #[test]
    fn render_keeps_lines_without_a_leading_time_and_masks_them() {
        let before = utc(2025, 10, 27, 10, 0, 0);
        // Newest first on the wire, so the text comes back in the opposite order.
        let raw = "1761559200\nstray 198.51.100.4 line\n-- No entries --\n";
        let out = render_journal_window(raw, before, before);
        assert_eq!(out.text, "stray *** line");
    }

    #[test]
    fn an_empty_window_drops_journalctls_english_notes() {
        let before = utc(2025, 10, 27, 10, 0, 0);
        let raw = "1761559200\n-- No entries --\n";
        assert_eq!(render_journal_window(raw, before, before).text, "");
        let raw = "1761559200\n-- Boot 0123abcd --\n-- Journal begins at Mon 2025-10-27 --\n";
        assert_eq!(render_journal_window(raw, before, before).text, "");
    }

    #[test]
    fn skew_is_server_time_minus_the_pc_midpoint() {
        let before = utc(2025, 10, 27, 10, 0, 0);
        let after = utc(2025, 10, 27, 10, 0, 4);
        let mid = before.timestamp() + 2;
        let ahead = render_journal_window(&format!("{}\n", mid + 90), before, after);
        assert_eq!(ahead.skew_secs, Some(90));
        assert!(ahead.skew_note);
        let behind = render_journal_window(&format!("{}\n", mid - 61), before, after);
        assert_eq!(behind.skew_secs, Some(-61));
        assert!(behind.skew_note);
    }

    #[test]
    fn skew_note_is_set_only_above_sixty_seconds() {
        let before = utc(2025, 10, 27, 10, 0, 0);
        let after = utc(2025, 10, 27, 10, 0, 4);
        let mid = before.timestamp() + 2;
        for (offset, note) in [(0, false), (60, false), (-60, false), (61, true)] {
            let out = render_journal_window(&format!("{}\n", mid + offset), before, after);
            assert_eq!(out.skew_secs, Some(offset));
            assert_eq!(out.skew_note, note, "offset {offset}");
        }
    }

    #[test]
    fn render_without_the_epoch_line_has_no_skew_and_keeps_the_masked_lines() {
        let before = utc(2025, 10, 27, 10, 0, 0);
        let raw = "2025-10-27T10:00:01+0000 h u[1]: peer 203.0.113.9\n";
        let out = render_journal_window(raw, before, before);
        assert_eq!(out.skew_secs, None);
        assert!(!out.skew_note);
        assert_eq!(
            out.text,
            format!(
                "{} h u[1]: peer ***",
                local_text(utc(2025, 10, 27, 10, 0, 1))
            )
        );
    }

    #[test]
    fn rendered_journal_serializes_in_camel_case() {
        let v = serde_json::to_value(RenderedJournal {
            text: "t".into(),
            skew_secs: Some(3),
            skew_note: false,
            truncated: true,
        })
        .expect("serialize");
        assert_eq!(v["skewSecs"], 3);
        assert_eq!(v["skewNote"], false);
        assert_eq!(v["text"], "t");
    }

    #[test]
    fn window_validation_accepts_a_recent_bounded_window() {
        let now = utc(2026, 10, 27, 12, 0, 0);
        let since = now.timestamp() - 3600;
        let until = now.timestamp() - 1800;
        let (s, u) = validate_window(since, until, now).expect("valid window");
        assert_eq!((s.timestamp(), u.timestamp()), (since, until));
    }

    #[test]
    fn window_validation_rejects_empty_reversed_long_old_and_out_of_range_windows() {
        let now = utc(2026, 10, 27, 12, 0, 0);
        let t = now.timestamp();
        let bad = |since: i64, until: i64| validate_window(since, until, now);
        let invalid = Err("JOURNAL_WINDOW_INVALID".to_string());
        assert_eq!(bad(t - 100, t - 100), invalid, "until equal to since");
        assert_eq!(bad(t - 100, t - 200), invalid, "until before since");
        assert_eq!(
            bad(t - 100_000, t - 100_000 + 25 * 3600 + 1),
            invalid,
            "over 25 h"
        );
        assert!(
            bad(t - 100_000, t - 100_000 + 25 * 3600).is_ok(),
            "exactly 25 h"
        );
        let old = t - 31 * 24 * 3600;
        assert_eq!(bad(old - 1, old + 60), invalid, "start older than 31 days");
        assert!(bad(old, old + 60).is_ok(), "start exactly 31 days ago");
        assert_eq!(
            bad(i64::MAX - 10, i64::MAX),
            invalid,
            "unrepresentable time"
        );
        assert_eq!(bad(i64::MIN, i64::MIN + 5), invalid, "unrepresentable time");
    }

    #[tokio::test]
    async fn a_slow_exec_maps_to_the_journal_timeout_code() {
        let slow = async {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            Ok((String::new(), 0))
        };
        let res = bounded_exec(std::time::Duration::from_millis(20), slow).await;
        assert_eq!(res, Err("SSH_JOURNAL_TIMEOUT".to_string()));
    }

    #[tokio::test]
    async fn a_fast_exec_passes_its_output_and_its_error_through() {
        let ok = bounded_exec(std::time::Duration::from_secs(5), async {
            Ok(("out".to_string(), 0))
        })
        .await;
        assert_eq!(ok, Ok(("out".to_string(), 0)));
        let err = bounded_exec(std::time::Duration::from_secs(5), async {
            Err::<(String, i32), String>("SSH_CHANNEL_FAILED|x".to_string())
        })
        .await;
        assert_eq!(err, Err("SSH_CHANNEL_FAILED|x".to_string()));
    }

    #[test]
    fn this_module_uses_only_the_quiet_exec_for_journal_reads() {
        // Pitfall 5 / D-29: the echoing exec writes every output line to app.log, so a journal
        // read through it would copy server text into the PC's log.
        let source = include_str!("server_journal.rs").replace("\r\n", "\n");
        let needle = concat!("exec_command", "(");
        let offending: Vec<&str> = source
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .filter(|l| l.contains(needle))
            .collect();
        assert!(offending.is_empty(), "echoing exec used: {offending:?}");
    }

    // ── endpoint verbose journal switch ────────────────────────────────────

    const SHOW_DEBUG: &str = "{ path=/opt/trusttunnel/trusttunnel_endpoint ; argv[]=/opt/trusttunnel/trusttunnel_endpoint vpn.toml hosts.toml -l debug ; ignore_errors=no ; start_time=[n/a] ; stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }\n";

    const UNIT: &str = "[Unit]\nDescription=TrustTunnel endpoint\nAfter=network.target\n\n[Service]\nWorkingDirectory=/opt/trusttunnel\nExecStart=/opt/trusttunnel/trusttunnel_endpoint vpn.toml hosts.toml\nRestart=always\n\n[Install]\nWantedBy=multi-user.target\n";

    #[test]
    fn the_effective_level_is_the_l_flag_in_the_argv_part() {
        assert_eq!(parse_effective_loglevel(SHOW_DEBUG), "debug");
        assert_eq!(
            parse_effective_loglevel(&SHOW_DEBUG.replace(" -l debug", "")),
            "info",
            "no flag is the endpoint's default"
        );
        for (flag, level) in [
            ("--loglvl trace", "trace"),
            ("--loglvl=trace", "trace"),
            ("-l=debug", "debug"),
            ("-ltrace", "trace"),
            ("-l info", "info"),
        ] {
            let show = SHOW_DEBUG.replace("-l debug", flag);
            assert_eq!(parse_effective_loglevel(&show), level, "{flag}");
        }
        assert_eq!(
            parse_effective_loglevel(&SHOW_DEBUG.replace("-l debug", "-l info -l trace")),
            "trace",
            "the last flag wins"
        );
    }

    #[test]
    fn the_path_part_and_a_sudo_warning_do_not_count() {
        let show = "sudo: unable to resolve host vps-1\n{ path=/opt/x/-ltrace ; argv[]=/opt/x/-ltrace vpn.toml hosts.toml ; ignore_errors=no }\n";
        assert_eq!(parse_effective_loglevel(show), "info");
    }

    #[test]
    fn a_hand_set_level_in_the_unit_is_shown_as_it_is() {
        // E-02: a level the owner put in the unit is reported, not replaced by the switch state.
        for level in ["trace", "warn", "error", "info", "debug"] {
            let show = SHOW_DEBUG.replace("-l debug", &format!("-l {level}"));
            assert_eq!(parse_effective_loglevel(&show), level);
        }
    }

    #[test]
    fn a_missing_argv_or_a_malformed_level_is_unknown() {
        for bad in [
            "",
            "\n",
            "Failed to get properties: Access denied\n",
            "{ path=/opt/x ; ignore_errors=no }\n",
        ] {
            assert_eq!(parse_effective_loglevel(bad), "unknown", "{bad:?}");
        }
        for flag in ["-l Debug", "-l", "-l abcdefghijk", "--loglvl=", "-l de-bug"] {
            let show = SHOW_DEBUG.replace("-l debug", flag);
            assert_eq!(parse_effective_loglevel(&show), "unknown", "{flag}");
        }
    }

    #[test]
    fn only_debug_and_trace_are_verbose() {
        assert!(is_verbose_level("debug"));
        assert!(is_verbose_level("trace"));
        for level in ["info", "warn", "error", "unknown", ""] {
            assert!(!is_verbose_level(level), "{level}");
        }
    }

    #[test]
    fn the_base_exec_start_is_the_last_exec_start_line_of_the_unit_file() {
        assert_eq!(
            base_exec_start(UNIT),
            Some("/opt/trusttunnel/trusttunnel_endpoint vpn.toml hosts.toml")
        );
        let twice = UNIT.replace(
            "Restart=always",
            "ExecStart=\nExecStart=/opt/trusttunnel/trusttunnel_endpoint -l trace vpn.toml hosts.toml\nRestart=always",
        );
        assert_eq!(
            base_exec_start(&twice),
            Some("/opt/trusttunnel/trusttunnel_endpoint -l trace vpn.toml hosts.toml")
        );
        assert_eq!(
            base_exec_start("[Service]\n  ExecStart = /opt/a vpn.toml \r\n"),
            Some("/opt/a vpn.toml")
        );
        assert_eq!(base_exec_start("[Service]\n#ExecStart=/opt/a\n"), None);
        assert_eq!(
            base_exec_start("[Service]\nExecStart=/opt/a\nExecStart=\n"),
            None
        );
        assert_eq!(base_exec_start(""), None);
    }

    #[test]
    fn the_exec_start_whitelist_admits_only_path_and_argument_characters() {
        for good in [
            "/opt/trusttunnel/trusttunnel_endpoint vpn.toml hosts.toml",
            "-/opt/tt/endpoint --loglvl=trace vpn.toml",
            "/usr/local/bin/tt_end-point.v2 a=b",
        ] {
            assert!(is_safe_exec_start(good), "{good}");
        }
        for bad in [
            "",
            "/opt/tt/endpoint vpn.toml; reboot",
            "/opt/tt/endpoint $CONFIG",
            "/opt/tt/endpoint %i",
            "/opt/tt/endpoint 'vpn.toml'",
            "/opt/tt/endpoint \"vpn.toml\"",
            "/opt/tt/endpoint vpn.toml \\",
            "/opt/tt/endpoint\tvpn.toml",
            "@/opt/tt/endpoint x",
            "+/opt/tt/endpoint",
            "/opt/tt/endpoint `id`",
            "/opt/tt/endpoint vpn.toml\nExecStartPre=/bin/sh",
            "/opt/tt/endpoint vpn.töml",
        ] {
            assert!(!is_safe_exec_start(bad), "{bad:?}");
        }
        assert!(!is_safe_exec_start(&format!("/opt/{}", "a".repeat(600))));
    }

    #[test]
    fn every_spelling_of_the_level_flag_is_dropped_with_its_value() {
        assert_eq!(
            strip_loglevel_tokens("/opt/tt/e vpn.toml -l trace hosts.toml"),
            "/opt/tt/e vpn.toml hosts.toml"
        );
        assert_eq!(
            strip_loglevel_tokens(
                "/opt/tt/e --loglvl debug  vpn.toml --loglvl=info -ltrace -l=warn hosts.toml"
            ),
            "/opt/tt/e vpn.toml hosts.toml"
        );
        assert_eq!(
            strip_loglevel_tokens("/opt/tt/e vpn.toml -l"),
            "/opt/tt/e vpn.toml"
        );
        assert_eq!(
            strip_loglevel_tokens("/opt/tt/e --logfile /var/log/tt.log vpn.toml"),
            "/opt/tt/e --logfile /var/log/tt.log vpn.toml",
            "other flags stay"
        );
    }

    #[test]
    fn the_debug_exec_start_is_the_units_own_command_plus_l_debug() {
        assert_eq!(
            debug_exec_start(UNIT),
            Ok("/opt/trusttunnel/trusttunnel_endpoint vpn.toml hosts.toml -l debug".to_string())
        );
        let traced = UNIT.replace("hosts.toml\n", "hosts.toml --loglvl=trace\n");
        assert_eq!(
            debug_exec_start(&traced),
            Ok("/opt/trusttunnel/trusttunnel_endpoint vpn.toml hosts.toml -l debug".to_string()),
            "never two level flags"
        );
    }

    #[test]
    fn an_unreadable_or_unsafe_unit_is_refused_with_the_code() {
        let refused = Err(ERR_LOGLEVEL_UNIT_UNSUPPORTED.to_string());
        assert_eq!(debug_exec_start(""), refused);
        assert_eq!(debug_exec_start("[Service]\nRestart=always\n"), refused);
        assert_eq!(debug_exec_start("[Service]\nExecStart=-l debug\n"), refused);
        assert_eq!(
            debug_exec_start(&UNIT.replace("hosts.toml\n", "hosts.toml $EXTRA\n")),
            refused
        );
        assert_eq!(
            debug_exec_start(&UNIT.replace("hosts.toml\n", "hosts.toml \\\n  --x\n")),
            refused
        );
    }

    #[test]
    fn the_on_script_writes_only_the_drop_in_through_mktemp_and_reloads() {
        let s = build_loglevel_on_script(
            "sudo ",
            "/opt/trusttunnel/trusttunnel_endpoint vpn.toml hosts.toml -l debug",
        );
        assert!(
            s.contains(
                "printf '%s\\n' '[Service]' 'ExecStart=' 'ExecStart=/opt/trusttunnel/trusttunnel_endpoint vpn.toml hosts.toml -l debug'"
            ),
            "{s}"
        );
        assert!(s.contains(
            "sudo mktemp /etc/systemd/system/trusttunnel.service.d/.40-tt-loglevel.XXXXXX"
        ));
        assert!(s.contains("[ ! -L /etc/systemd/system/trusttunnel.service.d ]"));
        assert!(s.contains("[ ! -L \"$TT_TMP\" ]"));
        assert!(s.contains("stat -c %u \"$TT_TMP\""));
        assert!(s.contains(
            "sudo mv -f \"$TT_TMP\" /etc/systemd/system/trusttunnel.service.d/40-tt-loglevel.conf"
        ));
        let reload = s.find("sudo systemctl daemon-reload").expect("reload");
        assert!(s.find("mv -f").expect("mv") < reload);
        assert!(s.contains("echo TT_LOGLEVEL_RESULT=ready"));
        assert!(s.trim_end().ends_with("exit 0"));
        assert!(!s.contains('@'), "no open placeholder: {s}");
        assert!(!s.contains("<<"), "no heredoc");
        assert!(!s.contains("/opt/trusttunnel/vpn.toml"));
        assert!(
            !s.contains("systemctl restart"),
            "the restart is the caller's"
        );
        assert!(
            !s.contains("/etc/systemd/system/trusttunnel.service "),
            "the unit itself is never written"
        );
    }

    #[test]
    fn the_on_script_interpolates_only_the_sudo_prefix_and_the_validated_command() {
        let cmd = "/opt/trusttunnel/trusttunnel_endpoint vpn.toml hosts.toml -l debug";
        let marked = build_loglevel_on_script("SUDOX ", cmd);
        let root = build_loglevel_on_script("", cmd);
        assert!(!root.contains("sudo"));
        assert_eq!(marked.replace("SUDOX ", ""), root);
        let other = build_loglevel_on_script("", "/opt/other -l debug");
        assert_eq!(root.replace(cmd, "/opt/other -l debug"), other);
    }

    #[test]
    fn the_off_script_removes_only_the_drop_in_and_reloads() {
        let s = build_loglevel_off_script("sudo ");
        assert!(
            s.contains("sudo rm -f /etc/systemd/system/trusttunnel.service.d/40-tt-loglevel.conf")
        );
        assert_eq!(s.matches("rm -").count(), 1, "one removal only: {s}");
        assert!(!s.contains("rmdir") && !s.contains("rm -r"));
        assert!(!s.contains('*'), "no glob: {s}");
        let rm = s.find("sudo rm -f").expect("rm");
        let reload = s.find("sudo systemctl daemon-reload").expect("reload");
        assert!(rm < reload);
        for marker in ["removed", "reload_failed", "remove_failed", "absent"] {
            assert!(
                s.contains(&format!("echo TT_LOGLEVEL_RESULT={marker}")),
                "{marker}"
            );
        }
        assert!(s.trim_end().ends_with("exit 0"));
        assert!(!s.contains('@'));
        assert!(!s.contains("vpn.toml"));
        let root = build_loglevel_off_script("");
        assert!(!root.contains("sudo"));
        assert_eq!(s.replace("sudo ", ""), root);
    }

    fn run_sh(script: &str) -> Option<String> {
        use std::process::Command;
        Command::new("sh").arg("-c").arg("true").output().ok()?;
        let out = Command::new("sh").arg("-c").arg(script).output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    }

    #[test]
    fn the_off_script_runs_against_a_copy_of_the_directory_when_a_shell_is_available() {
        if run_sh("true").is_none() {
            return;
        }
        let root = std::env::temp_dir().join(format!("tt-ll-{}", uuid::Uuid::new_v4().simple()));
        let unit_dir = root.join("trusttunnel.service.d");
        std::fs::create_dir_all(&unit_dir).unwrap();
        std::fs::write(unit_dir.join("90-owner.conf"), "[Service]\n").unwrap();
        let posix = unit_dir.to_string_lossy().replace('\\', "/");
        // systemd is not available here: only the file steps run.
        let off = build_loglevel_off_script("")
            .replace("/etc/systemd/system/trusttunnel.service.d", &posix)
            .replace("systemctl daemon-reload", "true");
        std::fs::write(unit_dir.join("40-tt-loglevel.conf"), "[Service]\n").unwrap();
        let out = run_sh(&off).unwrap();
        assert_eq!(judge_loglevel_off(&out), Ok(true), "{out}");
        let left: Vec<String> = std::fs::read_dir(&unit_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(left, vec!["90-owner.conf".to_string()]);
        let out = run_sh(&off).unwrap();
        assert_eq!(judge_loglevel_off(&out), Ok(false), "{out}");
        let _ = std::fs::remove_dir_all(&root);
        // Both scripts parse as POSIX sh.
        let on = build_loglevel_on_script("sudo ", "/opt/tt/e vpn.toml -l debug");
        for script in [on, build_loglevel_off_script("sudo ")] {
            let out = std::process::Command::new("sh")
                .arg("-n")
                .arg("-c")
                .arg(&script)
                .output()
                .unwrap();
            assert!(out.status.success(), "{script}");
        }
    }

    #[test]
    fn the_on_outcome_needs_the_ready_marker_and_no_skipped_write() {
        assert_eq!(judge_loglevel_on("TT_LOGLEVEL_RESULT=ready\n"), Ok(()));
        assert_eq!(
            judge_loglevel_on("noise\r\nTT_LOGLEVEL_RESULT=ready\r\n"),
            Ok(())
        );
        let failed = Err(ERR_LOGLEVEL_APPLY_FAILED.to_string());
        assert_eq!(judge_loglevel_on(""), failed);
        assert_eq!(
            judge_loglevel_on("TT_JOURNAL_NOTE=unsafe_target\nTT_LOGLEVEL_RESULT=ready\n"),
            failed,
            "an old drop-in left in place is not the new one"
        );
        assert_eq!(
            judge_loglevel_on("TT_JOURNAL_NOTE=write_failed\nTT_LOGLEVEL_RESULT=ready\n"),
            failed
        );
        assert_eq!(judge_loglevel_on("echo TT_LOGLEVEL_RESULT=ready\n"), failed);
    }

    #[test]
    fn the_off_outcome_restarts_only_after_a_removal_and_reload() {
        assert_eq!(judge_loglevel_off("TT_LOGLEVEL_RESULT=removed\n"), Ok(true));
        assert_eq!(
            judge_loglevel_off("TT_LOGLEVEL_RESULT=absent\r\n"),
            Ok(false)
        );
        let failed = Err(ERR_LOGLEVEL_APPLY_FAILED.to_string());
        for bad in [
            "",
            "TT_LOGLEVEL_RESULT=reload_failed\n",
            "TT_LOGLEVEL_RESULT=remove_failed\n",
        ] {
            assert_eq!(judge_loglevel_off(bad), failed, "{bad:?}");
        }
    }

    #[test]
    fn the_legacy_vpn_toml_key_is_removed_and_everything_else_kept() {
        let text = "# header comment\nlisten_address = \"0.0.0.0:443\" # keep me\nloglevel = \"debug\" # why\nipv6_available = true\n\n[forward_protocol]\ndirect = true\n";
        assert_eq!(
            remove_legacy_loglevel(text).as_deref(),
            Some("# header comment\nlisten_address = \"0.0.0.0:443\" # keep me\nipv6_available = true\n\n[forward_protocol]\ndirect = true\n")
        );
        // The broken build appended the key after the last root value.
        let appended =
            "listen_address = \"x\"\nloglevel = \"debug\"\n\n[forward_protocol]\ndirect = true\n";
        assert_eq!(
            remove_legacy_loglevel(appended).as_deref(),
            Some("listen_address = \"x\"\n\n[forward_protocol]\ndirect = true\n")
        );
    }

    #[test]
    fn a_comment_above_the_removed_key_stays_in_the_file() {
        let first = "# header\n\nloglevel = \"debug\"\n\n[endpoint]\nhost = \"203.0.113.4\"\n";
        let out = remove_legacy_loglevel(first).expect("removed");
        assert!(out.starts_with("# header\n"), "{out}");
        assert!(!out.contains("loglevel"));
        assert!(out.contains("[endpoint]\nhost = \"203.0.113.4\""));
        let before_value = "a = 1\n# note\nloglevel = \"debug\"\nb = 2\n";
        assert_eq!(
            remove_legacy_loglevel(before_value).as_deref(),
            Some("a = 1\n# note\nb = 2\n")
        );
        let only = "# note\nloglevel = \"debug\"\n";
        let out = remove_legacy_loglevel(only).expect("removed");
        assert!(out.contains("# note") && !out.contains("loglevel"), "{out}");
        assert!(out.parse::<toml_edit::DocumentMut>().is_ok());
    }

    #[test]
    fn a_file_without_the_key_or_an_unreadable_one_is_never_rewritten() {
        assert_eq!(remove_legacy_loglevel("listen_address = \"x\"\n"), None);
        assert_eq!(
            remove_legacy_loglevel("[other]\nloglevel = \"debug\"\n"),
            None,
            "only the top-level key is the old switch's"
        );
        assert_eq!(remove_legacy_loglevel(""), None);
        assert_eq!(remove_legacy_loglevel("  \n\n"), None);
        assert_eq!(remove_legacy_loglevel("not toml [\n"), None);
    }

    #[test]
    fn removing_the_legacy_key_keeps_the_reverse_proxy_table_intact() {
        // 39-04 (D-19): the cleanup rewrites vpn.toml, so it must never touch a site table,
        // whether the table sits before or after `[icmp]`.
        let table = "[reverse_proxy]\nserver_address = \"127.0.0.1:8080\"\npath_mask = \"/\"\nh3_backward_compatibility = true\n";
        let after_icmp = format!(
            "listen_address = \"x\"\nloglevel = \"debug\"\n\n[icmp]\ninterface_name = \"eth0\"\n\n{table}"
        );
        let before_icmp = format!(
            "listen_address = \"x\"\nloglevel = \"debug\"\n\n{table}\n[icmp]\ninterface_name = \"eth0\"\n"
        );
        for text in [after_icmp, before_icmp] {
            let out = remove_legacy_loglevel(&text).expect("removed");
            assert!(!out.contains("loglevel"), "{out}");
            assert!(out.contains(table), "table kept byte for byte: {out}");
            assert!(out.contains("[icmp]\ninterface_name = \"eth0\""), "{out}");
            let kept: toml_edit::DocumentMut = out.parse().expect("still valid toml");
            let rp = kept["reverse_proxy"].as_table().expect("table");
            assert_eq!(rp["server_address"].as_str(), Some("127.0.0.1:8080"));
            assert_eq!(rp["path_mask"].as_str(), Some("/"));
            assert_eq!(rp["h3_backward_compatibility"].as_bool(), Some(true));
        }
    }

    #[test]
    fn the_switch_never_writes_a_level_into_vpn_toml() {
        let source = include_str!("server_journal.rs").replace("\r\n", "\n");
        let production = source
            .split("#[cfg(test)]")
            .next()
            .expect("production part");
        assert!(!production.contains(concat!("doc[\"", "loglevel\"]")));
        assert!(!production.contains(concat!("toml_edit::", "value(")));
    }

    #[test]
    fn the_status_reads_the_effective_level_from_systemd_not_vpn_toml() {
        let source = include_str!("server_journal.rs").replace("\r\n", "\n");
        let body = source
            .split("pub async fn read_journal_status(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("read_journal_status body");
        assert!(body.contains("read_effective_loglevel("), "{body}");
        assert!(!body.contains("get_server_config("), "{body}");
        assert_eq!(
            build_exec_start_show_command("sudo -n "),
            "sudo -n systemctl show -p ExecStart --value trusttunnel"
        );
        assert_eq!(
            build_unit_read_command(""),
            "cat /etc/systemd/system/trusttunnel.service"
        );
    }

    #[test]
    fn the_repair_reset_removes_only_the_drop_in_and_reports_it_only_when_it_existed() {
        let c = build_loglevel_reset_command("sudo ");
        assert!(c.contains(
            "sudo rm -f /etc/systemd/system/trusttunnel.service.d/40-tt-loglevel.conf 2>/dev/null && echo TT_LOGLEVEL_RESET=1"
        ), "{c}");
        let guard = c
            .find("if sudo test -e /etc/systemd/system/trusttunnel.service.d/40-tt-loglevel.conf")
            .expect("existence guard");
        assert!(guard < c.find("rm -f").expect("rm"));
        assert_eq!(c.matches("rm -").count(), 1);
        assert!(!c.contains('*') && !c.contains("rmdir") && !c.contains('@'));
        assert!(
            !c.contains("systemctl"),
            "the start chain reloads after the new unit is copied"
        );
        assert!(c.trim_end().ends_with("exit 0"));
        assert_eq!(c.replace("sudo ", ""), build_loglevel_reset_command(""));
        assert!(loglevel_was_reset("TT_LOGLEVEL_RESET=1\n"));
        assert!(loglevel_was_reset("noise\r\nTT_LOGLEVEL_RESET=1\r\n"));
        assert!(!loglevel_was_reset(""));
        assert!(!loglevel_was_reset("echo TT_LOGLEVEL_RESET=1\n"));
        let (level, text) = LOGLEVEL_RESET_LOG_LINE;
        assert_eq!(level, "info");
        assert!(
            text.contains("switched off") && !text.contains('/'),
            "{text}"
        );
    }

    #[test]
    fn the_status_json_keeps_the_shape_the_panel_parses() {
        let json = serde_json::to_value(JournalStatus {
            loglevel: "debug".to_string(),
            verbose: true,
            chain_entry: false,
            app_owned: true,
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "loglevel": "debug",
                "verbose": true,
                "chainEntry": false,
                "appOwned": true
            })
        );
    }

    // -- Review 2026-10-28: a failed read is never «off», a half switch never stays --

    #[test]
    fn a_failed_or_empty_level_read_is_an_error_never_a_level() {
        let shown = "{ path=/opt/tt/e ; argv[]=/opt/tt/e vpn.toml -l debug ; ignore_errors=no }";
        assert_eq!(effective_level_of(shown, 0), Ok("debug".to_string()));
        let failed = Err(ERR_LOGLEVEL_READ_FAILED.to_string());
        assert_eq!(effective_level_of(shown, 1), failed, "a non-zero exit");
        // The connection was cut before the command ended: not «no service or no sudo».
        assert_eq!(
            effective_level_of(shown, -1),
            Err("SSH_EXEC_FAILED|no exit status".to_string())
        );
        assert_eq!(effective_level_of("", 0), failed, "no unit loaded");
        assert_eq!(
            effective_level_of("sudo: a password is required\n", 0),
            failed
        );
    }

    #[test]
    fn the_owned_check_is_constant_text_with_a_fixed_marker() {
        let cmd = build_loglevel_owned_command("sudo ");
        assert_eq!(
            cmd,
            "if sudo test -f /etc/systemd/system/trusttunnel.service.d/40-tt-loglevel.conf; then echo TT_LL_OWNED=1; fi"
        );
        assert!(!build_loglevel_owned_command("").contains("sudo"));
    }

    #[test]
    fn the_on_script_takes_back_a_drop_in_systemd_did_not_reload() {
        let s = build_loglevel_on_script("sudo ", "/opt/tt/e vpn.toml -l debug");
        let ready = s.find("echo TT_LOGLEVEL_RESULT=ready").expect("ready");
        let back = s
            .find("elif [ \"$TT_LL_CHANGED\" = 1 ]; then")
            .expect("the rollback branch");
        let rm = s
            .find("sudo rm -f /etc/systemd/system/trusttunnel.service.d/40-tt-loglevel.conf")
            .expect("the rollback removes only the app's drop-in");
        assert!(ready < back && back < rm, "{s}");
        assert!(s.contains("echo TT_LOGLEVEL_RESULT=rolled_back"));
        assert_eq!(
            judge_loglevel_on("TT_LOGLEVEL_RESULT=rolled_back\n"),
            Err(ERR_LOGLEVEL_APPLY_FAILED.to_string()),
            "a taken-back drop-in is a failed switch: no restart"
        );
    }

    #[test]
    fn the_off_script_finishes_an_earlier_removal_whose_reload_failed() {
        let s = build_loglevel_off_script("sudo ");
        let absent = s.rfind("echo TT_LOGLEVEL_RESULT=absent").expect("absent");
        let pending = s
            .find("sudo systemctl show -p NeedDaemonReload --value trusttunnel")
            .expect("the pending reload is checked");
        assert!(pending < absent, "{s}");
        let tail = &s[pending..];
        let reload = tail.find("sudo systemctl daemon-reload").expect("reload");
        let removed = tail
            .find("echo TT_LOGLEVEL_RESULT=removed")
            .expect("removed");
        assert!(reload < removed, "{s}");
    }

    #[test]
    fn switching_on_checks_the_level_took_effect_before_any_restart() {
        let source = include_str!("./server_journal.rs").replace("\r\n", "\n");
        let start = source
            .find("pub async fn set_endpoint_loglevel(")
            .expect("the switch");
        let body = &source[start..start + source[start..].find("\n}\n").expect("end")];
        let judged = body.find("judge_loglevel_on(&output)?;").expect("judge");
        let check = body[judged..]
            .find("read_effective_loglevel(handle, sudo).await?")
            .map(|at| judged + at)
            .expect("the level is read again after the drop-in loads");
        let refused = body
            .find("ERR_LOGLEVEL_NOT_EFFECTIVE")
            .expect("a level that did not take is refused");
        let restart = body.find("restart_endpoint(").expect("restart");
        assert!(judged < check && check < refused && refused < restart);
        assert!(
            body[check..refused].contains("build_loglevel_off_script(sudo)"),
            "the app's drop-in is taken back"
        );
    }

    #[test]
    fn chain_probe_checks_for_the_unit_quietly_and_prints_a_fixed_marker() {
        let cmd = build_chain_probe_command("sudo ");
        assert!(cmd.contains("sudo systemctl cat tt-chain-client >/dev/null 2>&1"));
        assert!(cmd.contains("TT_CHAIN_ENTRY=1") && cmd.contains("TT_CHAIN_ENTRY=0"));
        assert!(!cmd.contains('@'), "no open placeholder: {cmd}");
        assert!(!build_chain_probe_command("").contains("sudo"));
    }

    #[test]
    fn chain_probe_output_is_read_by_its_marker_only() {
        assert!(parse_chain_probe("TT_CHAIN_ENTRY=1\n"));
        assert!(parse_chain_probe("noise\r\nTT_CHAIN_ENTRY=1\r\n"));
        assert!(!parse_chain_probe("TT_CHAIN_ENTRY=0\n"));
        assert!(!parse_chain_probe(""));
        assert!(!parse_chain_probe(
            "Unit tt-chain-client.service could not be found.\n"
        ));
    }

    #[tokio::test]
    async fn the_wait_returns_true_at_the_first_active_answer() {
        let calls = std::cell::Cell::new(0u32);
        let up = wait_until_active(20, std::time::Duration::from_millis(1), || {
            calls.set(calls.get() + 1);
            let n = calls.get();
            async move { n >= 3 }
        })
        .await;
        assert!(up);
        assert_eq!(calls.get(), 3, "stops polling at the first active");
    }

    #[tokio::test]
    async fn the_wait_gives_up_after_twenty_polls() {
        let calls = std::cell::Cell::new(0u32);
        let up = wait_until_active(20, std::time::Duration::from_millis(1), || {
            calls.set(calls.get() + 1);
            async { false }
        })
        .await;
        assert!(!up);
        assert_eq!(calls.get(), 20);
    }

    // ── LS-03: a restart counts only by its own result plus a fresh active state ──

    fn state(active: bool, pid: u64, entered: u64) -> EndpointState {
        EndpointState {
            active,
            main_pid: pid,
            entered,
        }
    }

    #[test]
    fn the_endpoint_state_is_read_from_the_systemctl_show_lines() {
        assert_eq!(
            parse_endpoint_state(
                "ActiveState=active\nMainPID=812\nActiveEnterTimestampMonotonic=99120\n"
            ),
            Some(state(true, 812, 99120))
        );
        assert_eq!(
            parse_endpoint_state(
                "MainPID=0\r\nActiveEnterTimestampMonotonic=0\r\nActiveState=activating\r\n"
            ),
            Some(state(false, 0, 0))
        );
        assert_eq!(
            parse_endpoint_state(
                "sudo: unable to resolve host vps-1: Name or service not known\n\
                 ActiveState=active\nMainPID=812\nActiveEnterTimestampMonotonic=99120\n"
            ),
            Some(state(true, 812, 99120)),
            "a warning line before the answer is skipped"
        );
        for bad in [
            "",
            "ActiveState=active\n",
            "ActiveState=active\nMainPID=x\nActiveEnterTimestampMonotonic=1\n",
        ] {
            assert_eq!(parse_endpoint_state(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn only_a_new_active_process_counts_as_restarted() {
        let before = state(true, 812, 99120);
        assert!(
            !endpoint_restarted(Some(&before), &before),
            "the old process still answering active is no restart"
        );
        assert!(endpoint_restarted(
            Some(&before),
            &state(true, 900, 120_000)
        ));
        assert!(!endpoint_restarted(Some(&before), &state(false, 0, 99120)));
        assert!(
            !endpoint_restarted(None, &state(true, 900, 120_000)),
            "without the state before the write a restart cannot be proven"
        );
    }

    #[tokio::test]
    async fn a_restart_that_was_not_queued_is_reported_without_polling() {
        let calls = std::cell::Cell::new(0u32);
        let before = state(true, 812, 99120);
        let back = confirm_restart(
            false,
            Some(before),
            20,
            std::time::Duration::from_millis(1),
            || {
                calls.set(calls.get() + 1);
                async { Some(state(true, 812, 99120)) }
            },
        )
        .await;
        assert!(!back);
        assert_eq!(calls.get(), 0);
    }

    #[tokio::test]
    async fn the_old_process_answering_active_never_counts_as_back() {
        let before = state(true, 812, 99120);
        let back = confirm_restart(
            true,
            Some(before),
            5,
            std::time::Duration::from_millis(1),
            || async { Some(state(true, 812, 99120)) },
        )
        .await;
        assert!(!back);
    }

    #[tokio::test]
    async fn a_fresh_active_process_counts_as_back() {
        let calls = std::cell::Cell::new(0u32);
        let before = state(true, 812, 99120);
        let back = confirm_restart(
            true,
            Some(before),
            20,
            std::time::Duration::from_millis(1),
            || {
                calls.set(calls.get() + 1);
                let n = calls.get();
                async move {
                    match n {
                        1 => Some(state(true, 812, 99120)),
                        2 => Some(state(false, 0, 99120)),
                        _ => Some(state(true, 913, 130_000)),
                    }
                }
            },
        )
        .await;
        assert!(back);
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn a_restart_systemd_refused_to_queue_is_the_restart_failed_code() {
        // R2-08: the new level is on disk but the old process keeps running the old one and no
        // restart is coming, so it must not read as a slow restart.
        assert_eq!(
            restart_queued_or_refused(false),
            Err(super::super::server_config::ERR_VPN_TOML_RESTART_FAILED.to_string())
        );
        assert_eq!(restart_queued_or_refused(true), Ok(()));
        let source = include_str!("server_journal.rs").replace("\r\n", "\n");
        let body = source
            .split("pub async fn set_endpoint_loglevel(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("set_endpoint_loglevel body")
            .split_whitespace()
            .collect::<String>();
        assert!(
            body.contains("restart_queued_or_refused(super::server_config::restart_endpoint("),
            "{body}"
        );
    }

    #[test]
    fn the_level_switch_checks_the_restart_it_runs() {
        let source = include_str!("server_journal.rs").replace("\r\n", "\n");
        let body = source
            .split("pub async fn set_endpoint_loglevel(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("set_endpoint_loglevel body")
            .split_whitespace()
            .collect::<String>();
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} missing: {body}"))
        };
        // The old key goes first, then the state before the change, the change, its judgement,
        // and only then the restart and its check.
        assert!(at("clear_legacy_loglevel(") < at("read_endpoint_state("));
        assert!(at("read_endpoint_state(") < at("switch_exec(handle,&script"));
        assert!(at("judge_loglevel_on(") < at("restart_endpoint("));
        assert!(at("judge_loglevel_off(") < at("restart_endpoint("));
        at("build_loglevel_on_script(sudo,&debug_exec_start(&unit)?)");
        assert!(at("restart_endpoint(") < at("confirm_restart("));
        assert!(!body.contains("write_vpn_toml_via_heredoc("));
        assert!(
            !body.contains("write_vpn_toml_file("),
            "vpn.toml is written only by the old-key cleanup"
        );
    }

    #[test]
    fn the_legacy_loglevel_cleanup_skips_its_write_under_an_unfinished_site_change() {
        let source = include_str!("server_journal.rs").replace("\r\n", "\n");
        let body = source
            .split("async fn clear_legacy_loglevel(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("clear_legacy_loglevel body")
            .split_whitespace()
            .collect::<String>();
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle} missing: {body}"))
        };
        // The key it removes is never read by the endpoint, so skipping is harmless; failing
        // the level switch over it would not be.
        assert!(at("site_change_pending(") < at("write_vpn_toml_file("));
        assert!(at("quiet_sudo(handle)") < at("site_change_pending("));
        assert!(body.contains("Ok(Some(false))"), "{body}");
        assert!(
            !body.contains("refuse_while_site_change_pending("),
            "{body}"
        );
    }

    // ── relay-chain exit host ──────────────────────────────────────────────

    #[test]
    fn exit_probe_prints_only_the_addresses_value_never_the_file() {
        let cmd = build_chain_exit_probe("sudo ");
        assert!(cmd.starts_with("sudo sed -n "), "{cmd}");
        assert!(cmd.contains("/opt/tt-chain/client.toml"));
        assert!(cmd.contains("addresses"));
        assert!(
            cmd.contains("\\1/p"),
            "prints the capture group only: {cmd}"
        );
        assert!(cmd.ends_with("| head -n 1"), "{cmd}");
        for forbidden in ["cat ", "password", "username", "less", "more "] {
            assert!(!cmd.contains(forbidden), "{forbidden}: {cmd}");
        }
        assert!(!cmd.contains('@'), "no open placeholder: {cmd}");
        assert!(!build_chain_exit_probe("").contains("sudo"));
    }

    #[test]
    fn exit_probe_is_valid_posix_sh_when_a_shell_is_available() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let cmd = build_chain_exit_probe("");
        let Ok(mut child) = Command::new("sh")
            .arg("-n")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return;
        };
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(cmd.as_bytes())
            .expect("write command");
        let out = child.wait_with_output().expect("sh -n result");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn exit_host_is_the_first_line_without_its_port() {
        assert_eq!(
            parse_chain_exit_host("203.0.113.9:443\n"),
            Some("203.0.113.9".to_string())
        );
        assert_eq!(
            parse_chain_exit_host("exit.example.com:443\r\n"),
            Some("exit.example.com".to_string())
        );
        assert_eq!(
            parse_chain_exit_host("[2001:db8::9]:443\n"),
            Some("2001:db8::9".to_string())
        );
        assert_eq!(
            parse_chain_exit_host("203.0.113.9\n"),
            Some("203.0.113.9".to_string())
        );
        assert_eq!(
            parse_chain_exit_host("203.0.113.9:443\n198.51.100.1:443\n"),
            Some("203.0.113.9".to_string()),
            "first value only"
        );
    }

    #[test]
    fn a_sudo_warning_before_the_exit_host_does_not_hide_it() {
        assert_eq!(
            parse_chain_exit_host(
                "sudo: unable to resolve host vps-1: Name or service not known\n203.0.113.9:443\n"
            ),
            Some("203.0.113.9".to_string())
        );
    }

    #[test]
    fn a_value_failing_the_ssh_host_whitelist_is_dropped() {
        for bad in [
            "",
            "\n",
            "bad;host:443\n",
            "$(id):443\n",
            "a b:443\n",
            "sudo: a password is required\n",
            "[::1:443\n",
        ] {
            assert_eq!(parse_chain_exit_host(bad), None, "{bad:?}");
        }
    }
}
