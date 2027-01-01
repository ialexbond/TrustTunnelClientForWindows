//! Replaces the server program: by another official release, or by the app's own build and back.
//!
//! The new program is prepared in a folder of its own next to the old one and checked there: its
//! SHA-256, and that it starts on this server and reports the version that was asked for. Until
//! then nothing has changed. [`build_change`] then puts it in place, watches the service for a
//! few seconds and puts the old program back when the new one does not hold. That script does
//! not need the app any more: a session that breaks is normal here, because it may itself run
//! through the VPN of this very server. The script leaves its answer in a file, and the app
//! comes back for it.
//!
//! Users, certificates and what somebody has set by hand stay as they are. A server set up by an
//! older app gets the HTTP/2 windows of today with the change, and after a success the hook that
//! loads a renewed certificate (`run_update`).
//!
//! The steps go to the window as `update-protocol-step` events. Their seven keys are a contract
//! with `useUpdateProgress.ts`. An event carries a step, a number and a code, never a path or a
//! secret (D-29).

use super::root_script::{has, is_complete, value, wrap};
use super::server_camouflage::as_root;
use crate::ssh::endpoint_release::{
    official_arch, official_archive_url, own_program_gz, pinned_digest, ServerVersion, OWN_ARCH,
    OWN_SHA256, OWN_VERSION,
};
use crate::ssh::sanitize::validate_version;
use crate::ssh::{
    exec_command_watched, exec_with_stdin_watched, quiet_sudo, restart, SshParams, ENDPOINT_BINARY,
    ENDPOINT_DIR,
};
use futures_util::future::BoxFuture;
use russh::client;
use serde::Serialize;
use std::time::Duration;
use tauri::Emitter;
use tokio::time::Instant;

/// Next to the program: the change is a rename inside one file system, and only root can write
/// here.
const STAGE: &str = "/opt/trusttunnel/.tt-update";

/// The session broke before anything was changed.
const INTERRUPTED: &str = "UPDATE_INTERRUPTED";
/// The change began, and its answer never came.
const UNKNOWN: &str = "UPDATE_CONNECTION_LOST";
/// Another replacement is still at work.
const BUSY: &str = "UPDATE_BUSY";

/// What the scripts answer with when they refuse or take something back.
const CODES: [&str; 9] = [
    BUSY,
    "UPDATE_DOWNLOAD_FAILED",
    "UPDATE_HASH_MISMATCH",
    "UPDATE_NO_BUILD",
    "UPDATE_NO_ROOM",
    "UPDATE_CANNOT_RUN",
    "UPDATE_ROLLED_BACK",
    "UPDATE_SERVER_DOWN",
    UNKNOWN,
];

/// The seven steps of the window's progress bar: key, status, percent.
type Step<'a> = &'a (dyn Fn(&str, &str, u32) + Sync);

#[derive(Clone, Serialize)]
struct UpdateStep {
    step: String,
    status: String,
    percent: u32,
    message: String,
}

fn emit_update_step(app: &tauri::AppHandle, step: &str, status: &str, percent: u32, code: &str) {
    app.emit(
        "update-protocol-step",
        UpdateStep {
            step: step.into(),
            status: status.into(),
            percent,
            message: code.into(),
        },
    )
    .ok();
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Program {
    /// An official release. The server fetches it from GitHub itself.
    Official {
        version: String,
        arch: &'static str,
        sha256: String,
    },
    /// The build that travels inside the app.
    Own,
}

// ── Scripts ─────────────────────────────────────────────────────────────────────────────

fn script(body: &str) -> String {
    format!(
        "S={STAGE}\nB={ENDPOINT_BINARY}\nfail() {{ rm -rf \"$S\"; echo \"$1\"; exit 0; }}\n{body}"
    )
}

/// One script at a time works in the stage, whichever window or computer sent it: the files of a
/// running change are its way back. The lock is on the folder of the program and ends together
/// with the script that holds it.
fn alone(body: &str) -> String {
    script(&format!(
        "exec 9<{ENDPOINT_DIR}\nif command -v flock >/dev/null 2>&1 && ! flock -n 9; then echo {BUSY}; exit 0; fi\n{body}"
    ))
}

const EMPTY_STAGE: &str = r#"rm -rf "$S"
mkdir -p "$S" && chmod 700 "$S" || fail UPDATE_NO_ROOM
"#;

/// The prepared program is the one that was asked for, and it starts here: a server too old for
/// it, or a file for another processor, is found out before the old program is touched.
fn check_prepared(version: &str, sha256: Option<&str>) -> String {
    let same = sha256
        .map(|sha256| {
            format!(
                "[ \"$(sha256sum \"$S/new\" 2>/dev/null | cut -d' ' -f1)\" = '{sha256}' ] || fail UPDATE_HASH_MISMATCH\n"
            )
        })
        .unwrap_or_default();
    format!(
        r#"{same}chmod 755 "$S/new" || fail UPDATE_NO_ROOM
V=$("$S/new" --version 2>/dev/null | head -n 1)
case " $V " in *" {version} "*|*" v{version} "*) ;; *) fail UPDATE_CANNOT_RUN ;; esac
echo READY"#
    )
}

/// The server fetches the archive. Every try ends within 90 seconds and prints a line, so the
/// window knows that somebody is still there.
fn build_fetch(version: &str, arch: &str, sha256: &str) -> String {
    let url = official_archive_url(version, arch);
    let check = check_prepared(version, None);
    alone(&format!(
        r#"{EMPTY_STAGE}A="$S/archive.tar.gz"
i=0
while :; do
  i=$((i+1))
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --connect-timeout 15 --max-time 90 -o "$A" '{url}' >/dev/null 2>&1 && break
  else
    timeout 90 wget -q -T 20 -t 1 -O "$A" '{url}' >/dev/null 2>&1 && break
  fi
  echo .
  [ "$i" -lt 3 ] || fail UPDATE_DOWNLOAD_FAILED
  sleep $((i*2))
done
[ "$(sha256sum "$A" 2>/dev/null | cut -d' ' -f1)" = '{sha256}' ] || fail UPDATE_HASH_MISMATCH
mkdir "$S/x" && tar -xzf "$A" -C "$S/x" >/dev/null 2>&1 || fail UPDATE_NO_ROOM
N=$(find "$S/x" -type f -name trusttunnel_endpoint | head -n 1)
[ -n "$N" ] && mv "$N" "$S/new" || fail UPDATE_NO_BUILD
rm -rf "$A" "$S/x"
{check}"#
    ))
}

fn build_empty_stage() -> String {
    alone(&format!("{EMPTY_STAGE}echo READY"))
}

/// Takes the app's own build from the session.
fn build_receive(sudo: &str) -> String {
    format!("{sudo}sh -c 'cat > {STAGE}/new.gz'")
}

fn build_unpack(version: &str, sha256: &str) -> String {
    let check = check_prepared(version, Some(sha256));
    alone(&format!(
        r#"gzip -dc "$S/new.gz" 2>/dev/null > "$S/new" || fail UPDATE_NO_ROOM
rm -f "$S/new.gz"
{check}"#
    ))
}

/// Put the prepared program in place, or put the old one back.
///
/// A program "holds" when the service has had the same process for five looks in a row: a server
/// that ends itself a moment after the start is active for that moment too. A service that did
/// not run before the change is not called broken when it does not run after the way back, and
/// one that somebody stopped stays stopped.
fn build_change() -> String {
    alone(
        r#"trap '' HUP PIPE
: > "$S/began"
end() { echo "$1" > "$S/result.tmp"; mv -f "$S/result.tmp" "$S/result"; echo "$1"; exit 0; }
up() { systemctl is-active --quiet trusttunnel; }
pid() { systemctl show trusttunnel -p MainPID --value 2>/dev/null; }
again() { systemctl reset-failed trusttunnel; systemctl restart trusttunnel; } >/dev/null 2>&1
holds() {
  i=0; same=0; last=
  while [ "$i" -lt 20 ]; do
    i=$((i+1)); echo .; sleep 1
    now=$(pid)
    if up && [ "$now" = "$last" ]; then same=$((same+1)); else same=0; fi
    last=$now
    [ "$same" -ge 5 ] && return 0
  done
  return 1
}
echo STEP=backup
ran=0; up && ran=1
was=$(systemctl is-active trusttunnel 2>/dev/null)
old=0
if [ -f "$B" ]; then
  cp -p "$B" "$S/old" && chown --reference="$B" "$S/new" || end UPDATE_NO_ROOM
  old=1
fi
echo STEP=swap
mv -f "$S/new" "$B" || end UPDATE_NO_ROOM
[ "$was" = inactive ] && end UPDATED
echo STEP=restart
again
echo STEP=verify
holds && end UPDATED
[ "$old" = 1 ] && mv -f "$S/old" "$B" || end UPDATE_SERVER_DOWN
again
holds && end UPDATE_ROLLED_BACK
[ "$ran" = 1 ] || end UPDATE_ROLLED_BACK
end UPDATE_SERVER_DOWN"#,
    )
}

/// The answer of a change whose session broke. While the change is still running this waits: systemd
/// alone gives a program that does not stop a minute and a half.
fn build_answer() -> String {
    script(&format!(
        r#"[ -e "$S/began" ] || {{ echo NOT_BEGUN; exit 0; }}
i=0
while [ ! -s "$S/result" ] && [ "$i" -lt 120 ]; do i=$((i+1)); echo .; sleep 1; done
cat "$S/result" 2>/dev/null || echo {UNKNOWN}"#
    ))
}

fn build_sweep() -> String {
    alone("rm -rf \"$S\"")
}

fn refusal(out: &str) -> Option<&'static str> {
    CODES.into_iter().find(|code| has(out, code))
}

fn prepared(out: &str) -> Result<(), String> {
    if has(out, "READY") {
        Ok(())
    } else {
        Err(refusal(out).unwrap_or(INTERRUPTED).into())
    }
}

// ── The order ───────────────────────────────────────────────────────────────────────────

/// The server as the replacement sees it.
trait UpdateIo: Send + Sync {
    /// Runs one root script; `seen` gets every line as it comes. An answer that was cut off is
    /// an error, never a short answer.
    fn run<'a>(
        &'a self,
        script: String,
        seen: &'a (dyn Fn(&str) + Sync),
    ) -> BoxFuture<'a, Result<String, String>>;
    /// Sends the app's own build; `sent` gets the bytes on their way and how many there are.
    fn send<'a>(
        &'a self,
        sent: &'a (dyn Fn(usize, usize) + Sync),
    ) -> BoxFuture<'a, Result<(), String>>;
    /// A new session in the place of a broken one. The next script says whether it worked.
    fn reconnect(&self, attempt: usize) -> BoxFuture<'_, ()>;
    /// How long a change may be silent.
    fn silence(&self) -> Duration {
        SILENCE
    }
}

/// How often the app comes back for the answer of a change.
const RETURNS: usize = 6;

/// A change is heard every second while it watches the new program. After this long without a word
/// the connection counts as cut: one through the VPN of this very server ends without a goodbye.
/// SSH itself needs two minutes to find out, and by then the window has given up.
const SILENCE: Duration = Duration::from_secs(10);
/// The first line may take this many times longer: some servers need half a minute to open a
/// session.
const FIRST_LINE: u32 = 4;

/// The longest a new session may take, the wait for a server that is starting included. A login
/// that is cut off halfway would otherwise keep the change waiting for five minutes.
const DIAL: Duration = Duration::from_secs(50);

async fn replace(io: &dyn UpdateIo, program: &Program, step: Step<'_>) -> Result<(), String> {
    let result = match prepare(io, program, step).await {
        Ok(()) => change(io, step).await,
        refused => refused,
    };
    io.run(build_sweep(), &|_| {}).await.ok();
    result
}

async fn prepare(io: &dyn UpdateIo, program: &Program, step: Step<'_>) -> Result<(), String> {
    step("download_tarball", "running", 5);
    let still_there = |_: &str| step("download_tarball", "running", 10);
    let out = match program {
        Program::Official {
            version,
            arch,
            sha256,
        } => {
            io.run(build_fetch(version, arch, sha256), &still_there)
                .await?
        }
        Program::Own => {
            prepared(&io.run(build_empty_stage(), &|_| {}).await?)?;
            io.send(&|sent, whole| {
                let share = u32::try_from(15 * sent.min(whole) / whole.max(1)).unwrap_or(0);
                step("download_tarball", "running", 5 + share);
            })
            .await?;
            io.run(build_unpack(OWN_VERSION, OWN_SHA256), &|_| {
                step("extract", "running", 20);
            })
            .await?
        }
    };
    prepared(&out)?;
    step("extract", "completed", 25);
    Ok(())
}

/// [`UpdateIo::run`] for as long as the script is heard.
async fn run_while_heard(
    io: &dyn UpdateIo,
    script: String,
    seen: &(dyn Fn(&str) + Sync),
) -> Result<String, String> {
    let limit = std::sync::Mutex::new(Instant::now() + io.silence() * FIRST_LINE);
    let current = || *limit.lock().unwrap_or_else(|e| e.into_inner());
    let hear = |line: &str| {
        *limit.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now() + io.silence();
        seen(line);
    };
    let mut answer = io.run(script, &hear);
    loop {
        // The first line brings the limit nearer, so nobody sleeps until the old one.
        match tokio::time::timeout(io.silence() / 10, &mut answer).await {
            Ok(answer) => return answer,
            Err(_) if Instant::now() >= current() => return Err(INTERRUPTED.into()),
            Err(_) => {}
        }
    }
}

async fn change(io: &dyn UpdateIo, step: Step<'_>) -> Result<(), String> {
    let seen = |line: &str| match line.trim() {
        "STEP=backup" => step("backup", "running", 30),
        "STEP=swap" => step("swap", "running", 55),
        "STEP=restart" => step("restart", "running", 70),
        "STEP=verify" => step("verify", "running", 80),
        // The window hears that the server is still at it.
        "." => step("verify", "running", 90),
        _ => {}
    };
    let mut next = build_change();
    for attempt in 0..=RETURNS {
        match run_while_heard(io, next, &seen).await {
            Ok(out) if has(&out, "NOT_BEGUN") => next = build_change(),
            Ok(out) if has(&out, "UPDATED") => return Ok(()),
            Ok(out) => return Err(refusal(&out).unwrap_or(UNKNOWN).into()),
            Err(_) => {
                step("verify", "running", 90);
                io.reconnect(attempt).await;
                next = build_answer();
            }
        }
    }
    Err(UNKNOWN.into())
}

// ── Over SSH ────────────────────────────────────────────────────────────────────────────

type Dial<H> = Box<dyn Fn() -> BoxFuture<'static, Option<client::Handle<H>>> + Send + Sync>;

struct Session<H: client::Handler> {
    /// Opens another session in the place of a broken one.
    dial: Dial<H>,
    sudo: &'static str,
    handle: tokio::sync::Mutex<Option<client::Handle<H>>>,
}

impl<H: client::Handler> UpdateIo for Session<H> {
    fn run<'a>(
        &'a self,
        script: String,
        seen: &'a (dyn Fn(&str) + Sync),
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let slot = self.handle.lock().await;
            let handle = slot.as_ref().ok_or(INTERRUPTED)?;
            let command = as_root(self.sudo, &wrap(&script));
            match exec_command_watched(handle, &command, seen).await {
                Ok((out, _)) if is_complete(&out) => Ok(out),
                // A server that lets this user do nothing as root answers with nothing.
                Ok((out, code)) if code > 0 && out.trim().is_empty() && !self.sudo.is_empty() => {
                    Err("UPDATE_NO_ROOT".into())
                }
                _ => Err(INTERRUPTED.into()),
            }
        })
    }

    fn send<'a>(
        &'a self,
        sent: &'a (dyn Fn(usize, usize) + Sync),
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            // Packing is work for a second: not on a thread that other sessions wait for.
            let bytes = tokio::task::spawn_blocking(own_program_gz)
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or("UPDATE_HASH_MISMATCH")?;
            let seen = |on_the_way| sent(on_the_way, bytes.len());
            let slot = self.handle.lock().await;
            let handle = slot.as_ref().ok_or(INTERRUPTED)?;
            match exec_with_stdin_watched(handle, &build_receive(self.sudo), &bytes, &seen).await {
                Ok((_, 0)) => Ok(()),
                Ok((_, code)) if code > 0 => Err("UPDATE_NO_ROOM".into()),
                _ => Err(INTERRUPTED.into()),
            }
        })
    }

    fn reconnect(&self, attempt: usize) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut slot = self.handle.lock().await;
            *slot = None;
            // The VPN of this server may be the way to it, and it starts together with it.
            let wait = 3 + 2 * u64::try_from(attempt).unwrap_or(0);
            tokio::time::sleep(Duration::from_secs(wait)).await;
            *slot = tokio::time::timeout(DIAL, (self.dial)())
                .await
                .ok()
                .flatten();
        })
    }
}

/// Which program is meant, for the processor the server reported.
async fn choose(version: &str, uname: &str) -> Result<Program, String> {
    let arch = official_arch(uname).ok_or("UPDATE_NO_BUILD")?;
    if ServerVersion::parse(version)
        .ok_or("UPDATE_NO_BUILD")?
        .is_own()
    {
        return if version == OWN_VERSION && arch == OWN_ARCH {
            Ok(Program::Own)
        } else {
            Err("UPDATE_NO_BUILD".into())
        };
    }
    let sha256 = match pinned_digest(version, arch) {
        Some(digest) => digest.to_string(),
        None => crate::commands::updater::official_archive_digest(version, arch).await?,
    };
    Ok(Program::Official {
        version: version.to_string(),
        arch,
        sha256,
    })
}

async fn run_update(
    app: &tauri::AppHandle,
    params: SshParams,
    version: &str,
    seen: Step<'_>,
) -> Result<(), String> {
    let handle = params.connect_with_app(app.clone()).await?;
    let again = app.clone();
    let session = Session {
        dial: Box::new(move || {
            let (params, app) = (params.clone(), again.clone());
            Box::pin(async move { params.connect_with_app(app).await.ok() })
        }),
        sudo: quiet_sudo(&handle).await,
        handle: tokio::sync::Mutex::new(Some(handle)),
    };
    let look = session
        .run("echo \"ARCH=$(uname -m)\"".into(), &|_| {})
        .await?;
    let program = choose(version, value(&look, "ARCH").unwrap_or_default()).await?;
    let step = |key: &str, status: &str, percent: u32| {
        // The panel has a connection of its own, and the restart may cut that one too. The line of
        // the restart itself can be lost with the session, so every sign of life after it counts.
        if matches!(key, "restart" | "verify") {
            restart::note_restart();
        }
        seen(key, status, percent);
    };
    // Before the change, so that its one restart applies them. Every program reads these settings,
    // and when the change fails they wait for the next start.
    session
        .run(crate::ssh::deploy::speed_refresh(), &|_| {})
        .await
        .ok();
    let result = replace(&session, &program, &step).await;
    if result.is_ok() {
        // A server set up by an older app gets this repair on the way.
        session
            .run(crate::ssh::deploy::renewal_repair(), &|_| {})
            .await
            .ok();
    }
    if let Some(handle) = session.handle.lock().await.take() {
        handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await
            .ok();
    }
    result
}

/// A window that gave up waiting leaves its run behind. The next one starts only after that one
/// has ended, so a late answer never speaks for another run.
static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Far more than the slowest line needs: a server that only keeps the app waiting must not hold
/// the run for good.
const LONGEST_RUN: Duration = Duration::from_secs(30 * 60);

async fn update_alone(
    app: &tauri::AppHandle,
    params: SshParams,
    version: &str,
    seen: Step<'_>,
) -> Result<(), String> {
    match RUNNING.try_lock() {
        Ok(_alone) => tokio::time::timeout(LONGEST_RUN, run_update(app, params, version, seen))
            .await
            .unwrap_or_else(|_| Err(UNKNOWN.into())),
        Err(_) => Err(BUSY.into()),
    }
}

/// The app's own build, as a step of another change of the panel. The window of the update hears
/// nothing of it.
pub(super) async fn put_own_program(
    app: &tauri::AppHandle,
    params: SshParams,
) -> Result<(), String> {
    update_alone(app, params, OWN_VERSION, &|_, _, _| {}).await
}

/// Replace the server program by `target_version`. There is no cancel: until the change nothing
/// has happened, and after it the server finishes by itself within a minute.
pub async fn update_sidecar(
    app: &tauri::AppHandle,
    params: SshParams,
    target_version: String,
) -> Result<(), String> {
    validate_version(&target_version)?;
    let version = target_version.trim_start_matches('v');
    let seen = |key: &str, status: &str, percent: u32| {
        emit_update_step(app, key, status, percent, "");
    };
    let result = update_alone(app, params, version, &seen).await;
    match &result {
        Ok(()) => emit_update_step(app, "complete", "completed", 100, ""),
        Err(code) => emit_update_step(app, "complete", "failed", 100, code),
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::server::root_script::END_TOKEN;
    use crate::ssh::server::script_harness::{HarnessRun, ScriptHarness};
    use std::sync::Mutex;

    const NEW: &str = "/opt/trusttunnel/.tt-update/new";

    fn answers(run: &HarnessRun) -> Vec<&str> {
        run.stdout.lines().map(str::trim).collect()
    }

    /// A server with a running program and a prepared one. A start works only while the file in
    /// place contains the word "runs".
    fn server(old: &str, new: &str) -> Option<ScriptHarness> {
        let h = ScriptHarness::new()?;
        h.write(ENDPOINT_BINARY, old);
        h.write(NEW, new);
        h.set_unit("trusttunnel", true, true);
        h.start_needs("trusttunnel", ENDPOINT_BINARY, "runs");
        Some(h)
    }

    #[test]
    fn a_program_that_holds_stays() {
        let Some(h) = server("old, runs", "new, runs") else {
            return;
        };
        let run = h.run(&build_change());
        let mut heard = answers(&run);
        assert!(heard.iter().filter(|line| **line == ".").count() >= 5);
        heard.retain(|line| *line != ".");
        assert_eq!(
            heard,
            [
                "STEP=backup",
                "STEP=swap",
                "STEP=restart",
                "STEP=verify",
                "UPDATED"
            ],
            "{run:?}"
        );
        assert_eq!(h.read(ENDPOINT_BINARY), "new, runs");
        // The answer waits for an app whose session broke, and the sweep leaves nothing.
        assert_eq!(answers(&h.run(&build_answer())), ["UPDATED"]);
        h.run(&build_sweep());
        assert!(!h.exists(STAGE));
        assert_eq!(h.read(ENDPOINT_BINARY), "new, runs");
    }

    #[test]
    fn a_program_that_does_not_start_makes_room_for_the_old_one() {
        let Some(h) = server("old, runs", "new, broken") else {
            return;
        };
        let run = h.run(&build_change());
        assert_eq!(answers(&run).last(), Some(&"UPDATE_ROLLED_BACK"), "{run:?}");
        assert_eq!(h.read(ENDPOINT_BINARY), "old, runs");
        assert!(h.unit_active("trusttunnel"));
        assert_eq!(answers(&h.run(&build_answer())), ["UPDATE_ROLLED_BACK"]);
    }

    #[test]
    fn a_program_that_keeps_ending_itself_does_not_hold() {
        let Some(h) = server("old, runs", "new, runs") else {
            return;
        };
        // Another process at every look: active each time, and still not a running server.
        h.crash_loop("trusttunnel");
        let run = h.run(&build_change());
        assert_eq!(answers(&run).last(), Some(&"UPDATE_SERVER_DOWN"), "{run:?}");
        assert_eq!(h.read(ENDPOINT_BINARY), "old, runs");
    }

    #[test]
    fn a_service_that_did_not_run_before_is_not_called_broken() {
        let Some(h) = server("old, broken", "new, broken") else {
            return;
        };
        h.set_unit("trusttunnel", false, true);
        h.unit_failed("trusttunnel");
        let run = h.run(&build_change());
        assert_eq!(answers(&run).last(), Some(&"UPDATE_ROLLED_BACK"), "{run:?}");
    }

    #[test]
    fn a_server_somebody_stopped_stays_stopped() {
        let Some(h) = server("old, runs", "new, runs") else {
            return;
        };
        h.set_unit("trusttunnel", false, true);
        let run = h.run(&build_change());
        assert_eq!(
            answers(&run),
            ["STEP=backup", "STEP=swap", "UPDATED"],
            "{run:?}"
        );
        assert_eq!(h.read(ENDPOINT_BINARY), "new, runs");
        assert!(!h.unit_active("trusttunnel") && !run.called("systemctl restart"));
    }

    #[test]
    fn a_running_change_keeps_its_files() {
        let Some(h) = server("old, runs", "new, runs") else {
            return;
        };
        // Somebody else holds the lock.
        h.fail("flock", "-n 9");
        for script in [
            build_empty_stage(),
            build_unpack("1.3.1-mod.2", "abc"),
            build_change(),
            build_sweep(),
        ] {
            let run = h.run(&script);
            assert_eq!(answers(&run), [BUSY], "{run:?}");
            assert_eq!(h.read(NEW), "new, runs");
            assert_eq!(h.read(ENDPOINT_BINARY), "old, runs");
        }
        // The harness runs no script with an address in it.
        let fetch = build_fetch("1.3.1", "x86_64", "abc");
        assert!(fetch.find("flock -n 9").unwrap() < fetch.find("mkdir -p").unwrap());
        // The app that comes back for its answer needs no lock.
        assert_eq!(answers(&h.run(&build_answer())), ["NOT_BEGUN"]);
    }

    #[test]
    fn nothing_is_touched_when_the_old_program_cannot_be_kept() {
        let Some(h) = server("old, runs", "new, runs") else {
            return;
        };
        h.fail("cp", "trusttunnel_endpoint");
        let run = h.run(&build_change());
        assert_eq!(answers(&run), ["STEP=backup", "UPDATE_NO_ROOM"], "{run:?}");
        assert_eq!(h.read(ENDPOINT_BINARY), "old, runs");
        assert!(!run.called("systemctl restart"));
    }

    #[test]
    fn the_answer_of_a_change_that_never_began_says_so() {
        let Some(h) = server("old, runs", "new, runs") else {
            return;
        };
        assert_eq!(answers(&h.run(&build_answer())), ["NOT_BEGUN"]);
        // Begun, and no answer for two minutes.
        h.write("/opt/trusttunnel/.tt-update/began", "");
        let run = h.run(&build_answer());
        assert_eq!(answers(&run).last(), Some(&UNKNOWN), "{run:?}");
        assert_eq!(
            answers(&run).iter().filter(|line| **line == ".").count(),
            120
        );
    }

    /// The compressed text of a small program that prints `version`.
    fn packed(version: &str) -> (Vec<u8>, String) {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        let program = format!("#!/bin/sh\necho 'trusttunnel_endpoint {version}'\n");
        let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        packed.write_all(program.as_bytes()).unwrap();
        (
            packed.finish().unwrap(),
            format!("{:x}", Sha256::digest(program.as_bytes())),
        )
    }

    #[test]
    fn only_the_asked_program_is_ready() {
        let Some(h) = ScriptHarness::new() else {
            return;
        };
        let (gz, sha256) = packed("1.3.1-mod.2");
        let prepare = |version: &str, sha256: &str| {
            h.run(&build_empty_stage());
            std::fs::write(h.root().join("opt/trusttunnel/.tt-update/new.gz"), &gz).unwrap();
            h.run(&build_unpack(version, sha256))
        };
        let run = prepare("1.3.1-mod.2", &sha256);
        assert_eq!(answers(&run), ["READY"], "{run:?}");
        assert!(h.exists(NEW) && !h.exists("/opt/trusttunnel/.tt-update/new.gz"));

        // Another file, and a program that is not the asked version: nothing is left over.
        let run = prepare("1.3.1-mod.2", &sha256.replace(|_| true, "0"));
        assert_eq!(answers(&run), ["UPDATE_HASH_MISMATCH"], "{run:?}");
        assert!(!h.exists(STAGE));
        let run = prepare("1.3.1-mod.3", &sha256);
        assert_eq!(answers(&run), ["UPDATE_CANNOT_RUN"], "{run:?}");
        assert!(!h.exists(STAGE));
    }

    #[test]
    fn the_server_fetches_a_pinned_file_from_the_release_only() {
        let text = build_fetch("1.3.1", "x86_64", "abc123");
        assert_eq!(
            text.matches("https://").count(),
            text.matches("https://github.com/TrustTunnel/TrustTunnel/releases/download/v1.3.1/")
                .count()
        );
        let check = text
            .find("= 'abc123' ] || fail UPDATE_HASH_MISMATCH")
            .unwrap();
        assert!(check < text.find("tar -xzf").unwrap());
        assert!(text.contains("--max-time 90") && text.contains("timeout 90 wget"));
    }

    #[test]
    fn the_scripts_name_nothing_but_the_program() {
        let own = build_unpack("1.3.1-mod.2", "abc");
        let fetch = build_fetch("1.3.1", "x86_64", "abc");
        for text in [
            build_empty_stage(),
            own,
            fetch,
            build_change(),
            build_answer(),
            build_sweep(),
            build_receive("sudo "),
        ] {
            for path in ["/etc/", "/tmp", "/root", ".toml", "certs", "letsencrypt"] {
                assert!(!text.contains(path), "{path} in {text}");
            }
        }
    }

    // ── The order ───────────────────────────────────────────────────────────────────────

    /// A server that answers from a list. `None` is a session that broke.
    #[derive(Default)]
    struct Told {
        answers: Mutex<Vec<Option<&'static str>>>,
        asked: Mutex<Vec<&'static str>>,
    }

    impl Told {
        fn new(answers: &[Option<&'static str>]) -> Self {
            Self {
                answers: Mutex::new(answers.iter().rev().copied().collect()),
                ..Self::default()
            }
        }

        fn asked(&self) -> Vec<&'static str> {
            self.asked.lock().unwrap().clone()
        }
    }

    impl UpdateIo for Told {
        fn run<'a>(
            &'a self,
            script: String,
            seen: &'a (dyn Fn(&str) + Sync),
        ) -> BoxFuture<'a, Result<String, String>> {
            Box::pin(async move {
                let name = if script == build_change() {
                    "change"
                } else if script == build_answer() {
                    "answer"
                } else if script == build_sweep() {
                    self.asked.lock().unwrap().push("sweep");
                    return Ok(END_TOKEN.into());
                } else if script.contains("curl") {
                    "fetch"
                } else if script.contains("gzip") {
                    "unpack"
                } else {
                    "stage"
                };
                self.asked.lock().unwrap().push(name);
                let answer = self.answers.lock().unwrap().pop().flatten();
                let answer = answer.ok_or(INTERRUPTED)?;
                for line in answer.lines() {
                    match line {
                        "PAUSE" => tokio::time::sleep(self.silence() * 2 / 3).await,
                        "CUT" => std::future::pending().await,
                        _ => seen(line),
                    }
                }
                Ok(format!("{answer}\n{END_TOKEN}\n"))
            })
        }

        fn send<'a>(
            &'a self,
            sent: &'a (dyn Fn(usize, usize) + Sync),
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                self.asked.lock().unwrap().push("send");
                sent(1, 2);
                sent(2, 2);
                Ok(())
            })
        }

        fn reconnect(&self, _: usize) -> BoxFuture<'_, ()> {
            self.asked.lock().unwrap().push("reconnect");
            Box::pin(async {})
        }

        fn silence(&self) -> Duration {
            Duration::from_millis(300)
        }
    }

    fn official() -> Program {
        Program::Official {
            version: "1.3.1".into(),
            arch: "x86_64",
            sha256: "abc".into(),
        }
    }

    async fn run(io: &Told, program: &Program) -> (Result<(), String>, Vec<(String, u32)>) {
        let steps = Mutex::new(Vec::new());
        let step = |key: &str, _: &str, percent: u32| {
            steps.lock().unwrap().push((key.to_string(), percent));
        };
        let result = replace(io, program, &step).await;
        (result, steps.into_inner().unwrap())
    }

    const GOOD: &str = "STEP=backup\nSTEP=swap\nSTEP=restart\nSTEP=verify\nUPDATED";

    #[tokio::test]
    async fn an_official_release_is_fetched_by_the_server() {
        let io = Told::new(&[Some("READY"), Some(GOOD)]);
        let (result, steps) = run(&io, &official()).await;
        assert_eq!(result, Ok(()));
        assert_eq!(io.asked(), ["fetch", "change", "sweep"]);
        // The bar only grows.
        assert!(
            steps.windows(2).all(|two| two[0].1 <= two[1].1),
            "{steps:?}"
        );
        assert_eq!(steps.last().unwrap(), &("verify".to_string(), 80));
    }

    #[tokio::test]
    async fn our_build_is_sent_from_the_app() {
        let io = Told::new(&[Some("READY"), Some("READY"), Some(GOOD)]);
        let (result, steps) = run(&io, &Program::Own).await;
        assert_eq!(result, Ok(()));
        assert_eq!(io.asked(), ["stage", "send", "unpack", "change", "sweep"]);
        assert!(steps.contains(&("download_tarball".to_string(), 20)));
        assert!(
            steps.windows(2).all(|two| two[0].1 <= two[1].1),
            "{steps:?}"
        );
    }

    #[tokio::test]
    async fn a_refused_program_changes_nothing() {
        for code in [
            "UPDATE_HASH_MISMATCH",
            "UPDATE_CANNOT_RUN",
            "UPDATE_NO_ROOM",
        ] {
            let io = Told::new(&[Some(code)]);
            assert_eq!(run(&io, &official()).await.0, Err(code.into()));
            assert_eq!(io.asked(), ["fetch", "sweep"]);
        }
        let io = Told::new(&[None]);
        assert_eq!(run(&io, &official()).await.0, Err(INTERRUPTED.into()));
    }

    #[tokio::test]
    async fn a_broken_session_is_not_a_failed_change() {
        // The session breaks twice while the server changes its program.
        let io = Told::new(&[Some("READY"), None, None, Some(".\n.\nUPDATED")]);
        assert_eq!(run(&io, &official()).await.0, Ok(()));
        assert_eq!(
            io.asked(),
            [
                "fetch",
                "change",
                "reconnect",
                "answer",
                "reconnect",
                "answer",
                "sweep"
            ]
        );
        // It broke before the script began: the change runs now.
        let io = Told::new(&[Some("READY"), None, Some("NOT_BEGUN"), Some(GOOD)]);
        assert_eq!(run(&io, &official()).await.0, Ok(()));
        assert_eq!(
            io.asked(),
            ["fetch", "change", "reconnect", "answer", "change", "sweep"]
        );
        // The way back was taken while nobody looked.
        let io = Told::new(&[Some("READY"), None, Some("UPDATE_ROLLED_BACK")]);
        assert_eq!(
            run(&io, &official()).await.0,
            Err("UPDATE_ROLLED_BACK".into())
        );
    }

    /// The way to the server is its own VPN: the restart cuts it, and nobody says so.
    #[tokio::test]
    async fn a_connection_that_falls_silent_is_given_up() {
        let cut = "STEP=backup\nSTEP=swap\nSTEP=restart\nCUT";
        let io = Told::new(&[Some("READY"), Some(cut), Some(".\nCUT"), Some(".\nUPDATED")]);
        let since = Instant::now();
        let (result, steps) = run(&io, &official()).await;
        assert_eq!(result, Ok(()));
        // Two cuts, each after a first line: neither waits as long as a session that opens.
        assert!(since.elapsed() < io.silence() * 2 * (FIRST_LINE - 1));
        assert_eq!(
            io.asked(),
            [
                "fetch",
                "change",
                "reconnect",
                "answer",
                "reconnect",
                "answer",
                "sweep"
            ]
        );
        assert!(
            steps.windows(2).all(|two| two[0].1 <= two[1].1),
            "{steps:?}"
        );
        // A server that is slow to open the session, and a slow change that is heard now and then,
        // are left alone.
        let slow = "PAUSE\nPAUSE\nSTEP=verify\nPAUSE\n.\nPAUSE\n.\nPAUSE\nUPDATED";
        let io = Told::new(&[Some("READY"), Some(slow)]);
        assert_eq!(run(&io, &official()).await.0, Ok(()));
        assert_eq!(io.asked(), ["fetch", "change", "sweep"]);
    }

    #[tokio::test]
    async fn a_server_that_stays_away_is_called_neither_changed_nor_unchanged() {
        let io = Told::new(&[Some("READY")]);
        assert_eq!(run(&io, &official()).await.0, Err(UNKNOWN.into()));
        // Somebody else is at work on this server.
        let io = Told::new(&[Some("READY"), Some(BUSY)]);
        assert_eq!(run(&io, &official()).await.0, Err(BUSY.into()));
    }

    #[tokio::test]
    async fn the_version_and_the_processor_name_the_program() {
        assert_eq!(choose(OWN_VERSION, "x86_64").await, Ok(Program::Own));
        // Our build for another processor, another build of ours, an unknown processor.
        for (version, uname) in [
            (OWN_VERSION, "aarch64"),
            ("1.3.1-mod.1", "x86_64"),
            ("1.3.1", "riscv64"),
            ("latest", "x86_64"),
        ] {
            assert_eq!(
                choose(version, uname).await,
                Err("UPDATE_NO_BUILD".into()),
                "{version} {uname}"
            );
        }
        // The pinned release needs no question to GitHub.
        let Ok(Program::Official { arch, sha256, .. }) = choose("1.3.1", "aarch64").await else {
            panic!("the pinned release");
        };
        assert_eq!(arch, "aarch64");
        assert_eq!(Some(sha256.as_str()), pinned_digest("1.3.1", "aarch64"));
    }

    // ── A real server ───────────────────────────────────────────────────────────────────

    /// The lab server is made anew for every run, so its key is not known beforehand.
    struct AnyServer;

    impl client::Handler for AnyServer {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            _: &russh::keys::PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    async fn dial(user: &'static str) -> Option<client::Handle<AnyServer>> {
        let config = std::sync::Arc::new(client::Config::default());
        let mut handle = client::connect(config, ("127.0.0.1", 2243), AnyServer)
            .await
            .ok()?;
        let answer = handle.authenticate_password(user, "labpass").await.ok()?;
        matches!(answer, client::AuthResult::Success).then_some(handle)
    }

    async fn session(user: &'static str) -> Session<AnyServer> {
        let handle = dial(user).await.unwrap();
        Session {
            dial: Box::new(move || Box::pin(dial(user))),
            sudo: quiet_sudo(&handle).await,
            handle: tokio::sync::Mutex::new(Some(handle)),
        }
    }

    use super::super::server_lab::inside;

    /// The version in place, whether it carries a request for a user, and the settings.
    fn state() -> (String, String, String) {
        (
            inside("systemctl is-active trusttunnel; /opt/trusttunnel/trusttunnel_endpoint --version; ls -A /opt/trusttunnel | grep '^\\.'"),
            // Again after a lost answer: the site is on the internet.
            inside("curl -s -p -m 20 --retry 2 --retry-all-errors -o /dev/null -w '%{http_code}' --proxy https://main.test:443 --proxy-user lab:lab-pass --proxy-cacert /opt/trusttunnel/certs/cert.pem http://example.com/"),
            inside("cd /opt/trusttunnel && sha256sum *.toml certs/* && stat -c '%a %U %n' *"),
        )
    }

    async fn hop(io: &Session<AnyServer>, version: &str, step: Step<'_>) -> Result<(), String> {
        let started = std::time::Instant::now();
        let program = choose(version, "x86_64").await?;
        let result = replace(io, &program, step).await;
        println!("{version}: {result:?} in {:.0?}", started.elapsed());
        result
    }

    /// The wizard's own commands on a bare server, then every way between the versions.
    /// `scripts/server-lab/up.sh server` starts it: a container with systemd, SSH on
    /// 127.0.0.1:2243 and two users: root, and `op` with sudo.
    #[tokio::test]
    #[ignore = "needs the lab server"]
    async fn lab_install_update_and_back() {
        use crate::ssh::deploy::{
            build_configure_commands, build_install_command, build_installed_probe,
            build_program_check,
        };
        let quiet: Step<'_> = &|_, _, _| {};
        let root = session("root").await;
        let shell = |command: String| {
            let root = &root;
            async move {
                let slot = root.handle.lock().await;
                crate::ssh::exec_command_quiet(slot.as_ref().unwrap(), &command)
                    .await
                    .unwrap()
            }
        };
        let (out, code) = shell(build_install_command("")).await;
        assert_eq!(code, 0, "{out}");
        let programs = &crate::ssh::endpoint_release::OFFICIAL_PROGRAMS;
        let (same, _) = shell(build_program_check("", programs)).await;
        assert_eq!(same.trim(), "SAME_PROGRAM");
        let settings: crate::ssh::EndpointSettings = serde_json::from_value(serde_json::json!({
            "listenAddress": "[::]:443", "vpnUsername": "lab", "vpnPassword": "lab-pass",
            "certType": "selfsigned", "domain": "main.test"
        }))
        .unwrap();
        let (out, code) = shell(build_configure_commands(&settings, "", false, false)).await;
        assert_eq!(code, 0, "{out}");
        inside("cd /opt/trusttunnel && cp trusttunnel.service.template /etc/systemd/system/trusttunnel.service && systemctl daemon-reload && systemctl enable --now trusttunnel; sleep 2");
        let first = state();
        println!("{first:?}");
        assert_eq!(
            (first.0.as_str(), first.1.as_str()),
            ("active\n1.3.1", "200")
        );
        let settings = first.2;

        let sudoer = session("op").await;
        assert_eq!((root.sudo, sudoer.sudo), ("", "sudo "));
        for (io, version) in [
            (&root, "1.1.0"),
            (&root, "1.3.1"),
            (&root, OWN_VERSION),
            (&sudoer, "1.3.1"),
            (&sudoer, OWN_VERSION),
            (&sudoer, "1.1.0"),
        ] {
            assert_eq!(hop(io, version, quiet).await, Ok(()), "{version}");
            let expected = (format!("active\n{version}"), "200".into(), settings.clone());
            assert_eq!(state(), expected, "{version}");
        }

        // Every session ends while the server changes its program.
        let broken = Mutex::new(0);
        let result = hop(&sudoer, OWN_VERSION, &|key, _, _| {
            if key == "restart" {
                *broken.lock().unwrap() += 1;
                inside("pkill -f 'sshd: (root|op)'");
            }
        })
        .await;
        assert_eq!((result, *broken.lock().unwrap()), (Ok(()), 1));
        assert_eq!(state().0, format!("active\n{OWN_VERSION}"));

        // Programs that report the asked version and are no server: one ends at once, one after
        // a few seconds.
        for ends in ["exit 1", "sleep 3; exit 1"] {
            let program =
                format!("#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 9.9.9; exit; }}\n{ends}\n");
            inside(&format!("mkdir -p {STAGE} && printf '%s' '{program}' > {STAGE}/new && chmod 755 {STAGE}/new"));
            let result = change(&sudoer, quiet).await;
            println!("{ends}: {result:?}");
            assert_eq!(result, Err("UPDATE_ROLLED_BACK".into()), "{ends}");
            sudoer.run(build_sweep(), &|_| {}).await.unwrap();
            let expected = (
                format!("active\n{OWN_VERSION}"),
                "200".into(),
                settings.clone(),
            );
            assert_eq!(state(), expected, "{ends}");
        }

        // A reinstall leaves our build where it is.
        let probe = inside(&build_installed_probe(""));
        assert!(
            crate::ssh::endpoint_release::stays_on_reinstall(&probe),
            "{probe}"
        );
    }

    // ── What the window relies on ───────────────────────────────────────────────────────

    fn code_of_this_file() -> &'static str {
        let source = include_str!("server_update.rs");
        &source[..source.find("#[cfg(test)]").unwrap()]
    }

    #[test]
    fn the_window_knows_every_step() {
        for key in [
            "download_tarball",
            "extract",
            "backup",
            "swap",
            "restart",
            "verify",
            "complete",
        ] {
            assert!(code_of_this_file().contains(&format!("\"{key}\"")), "{key}");
        }
    }

    #[test]
    fn a_step_carries_no_path_and_nothing_is_logged() {
        // D-29: the window gets keys, numbers and codes, and the activity log gets nothing.
        for line in code_of_this_file().lines() {
            if line.contains("emit_update_step(") {
                for word in ["STAGE", "ENDPOINT_BINARY", "format!", "password"] {
                    assert!(!line.contains(word), "{line}");
                }
            }
            assert!(!line.contains("emit_log("), "{line}");
            assert!(!line.contains("exec_command("), "{line}");
        }
    }
}
