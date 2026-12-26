//! Getting along with AdGuard for Windows (CONN-DNS-03).
//!
//! AdGuard is an ordinary program on the user's PC, and two things it does reach the tunnel:
//!
//! 1. Its DNS protection answers the PC's name queries itself, before they enter the tunnel. The
//!    core then never sees the names, and when AdGuard holds on to a DNS server that Kill Switch has
//!    closed, no site opens by name although the tunnel works.
//! 2. While it starts, and on every change of its settings, it resets all TCP connections of the PC,
//!    the core's own included.
//!
//! So the app waits for a starting AdGuard before the automatic connect, restarts the core once when
//! names stay silent inside a first connect, and tells the user when AdGuard answers instead of the
//! VPN. It only looks at the process list and at who answers two names: it never changes, stops or
//! configures AdGuard.
//!
//! CONN-DNS-04, why the wait asks for names. AdGuard has to find its own DNS server by name, through
//! the DNS server Windows had when AdGuard came up. The core closes that way (port 53 outside the
//! tunnel), so an AdGuard that comes up just before the tunnel's own DNS stands answers nothing for
//! minutes, and a new core started a second or two later does not free it. Once it has answered names
//! by itself it goes on answering through every later connect. The age of its programs says little
//! about that moment, so it is the fallback and not the rule.
//!
//! D-29: the lines and events here carry flags and numbers, never a path or a name of a site.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{Emitter, Manager};

use crate::commands::{vpn::VpnStatus, AppState};
use crate::lifecycle::is_current_generation;
use crate::logging::log_app;
use crate::name_check::{who_answers, Canary, WhoAnswers};

/// AdGuard's service: the part that filters.
const SERVICE_EXE: &str = "AdguardSvc.exe";
/// AdGuard's window and tray icon: it tells the service to start filtering.
const WINDOW_EXE: &str = "Adguard.exe";
/// Starts with the Windows session, so its age says how long ago the user logged on.
const SHELL_EXE: &str = "explorer.exe";

/// How long both parts of AdGuard must have been running before its start counts as finished without
/// a sure sign of its filter. There is none when its DNS protection is off, when it was up before the
/// first look, or when the router denies the same name.
const SETTLE: Duration = Duration::from_secs(30);
/// AdGuard switches its filters on in steps a few seconds apart. Its start is over once it has
/// answered names for this long without a break.
const CALM: Duration = Duration::from_secs(5);
/// One look at the names waits at most this long for its answers.
const LOOK_LIMIT: Duration = Duration::from_secs(1);
/// The pause between two looks while no core runs. (The window paces the looks before a connect.)
const LOOK_PAUSE: Duration = Duration::from_secs(1);
/// Until this long after the logon a missing part of AdGuard is taken as "not started yet".
const LOGON_FRESH: Duration = Duration::from_secs(120);

/// With AdGuard running, names get this long inside a first connect before the core is restarted.
pub(crate) const NAMES_LIMIT: Duration = Duration::from_secs(10);
/// An AdGuard younger than this can still be looking for its own DNS server: names are asked before
/// an automatic connect, and a core that is started again waits for them. An older one has its start
/// behind it, and waiting would not change what is wrong.
const YOUNG: Duration = Duration::from_secs(180);
/// And at most this long, because no core runs meanwhile.
const REPAIR_WAIT: Duration = Duration::from_secs(20);

/// The gate asks for this many names in every connect, so a core that saw fewer queries in its first
/// minute was not the one that answered them.
const NAMES_ASKED_BY_THE_GATE: u64 = 4;

/// The event the window listens to (mirrored by `ADGUARD_DNS_EVENT` in `shared/ipc/events.ts`).
const ADGUARD_DNS_EVENT: &str = "vpn-adguard-dns";

/// `{ active: true }` while a connect waits for AdGuard (mirrored by `ADGUARD_WAIT_EVENT` there).
const ADGUARD_WAIT_EVENT: &str = "vpn-adguard-wait";

/// `{ active: true }` when the thing its event names has begun, `{ active: false }` when it is over.
#[derive(Clone, Serialize)]
struct AdguardPayload {
    active: bool,
}

/// What the process list says. An age is `None` when the program is not running.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Facts {
    installed: bool,
    service: Option<Duration>,
    window: Option<Duration>,
    logon: Option<Duration>,
}

impl Facts {
    /// Is there an AdGuard on this PC at all?
    fn has_adguard(&self) -> bool {
        self.installed || self.service.is_some()
    }

    fn youngest_part(&self) -> Option<Duration> {
        self.service.into_iter().chain(self.window).min()
    }

    /// Can AdGuard still be looking for its own DNS server?
    fn is_young(&self) -> bool {
        self.youngest_part().is_some_and(|age| age < YOUNG)
    }

    /// Do names have to be asked before an automatic connect? Not when the process list says it all.
    fn must_ask(&self) -> bool {
        self.is_young() || self.may_be_starting()
    }

    /// By the ages alone: may AdGuard still be starting? Right after the logon both its parts are
    /// awaited; later a missing part means that the user does not run it.
    fn may_be_starting(&self) -> bool {
        if !self.has_adguard() {
            return false;
        }
        let just_logged_on = self.logon.is_none_or(|age| age < LOGON_FRESH);
        self.youngest_part().is_some_and(|age| age < SETTLE)
            || (just_logged_on && (self.service.is_none() || self.window.is_none()))
    }
}

/// How long something has been so without a break. A look at a moment when AdGuard changes something
/// starts the count anew.
#[derive(Default)]
struct Calm {
    since: Option<Instant>,
}

impl Calm {
    fn after(&mut self, good: bool, now: Instant) -> Duration {
        if !good {
            self.since = None;
            return Duration::ZERO;
        }
        now.duration_since(*self.since.get_or_insert(now))
    }
}

/// The wait before the automatic connect: the window asks once a second, this remembers in between.
#[derive(Default)]
struct StartWait {
    calm: Calm,
    /// The server Windows asked before did not deny the canary, so a denial comes from this PC.
    denial_is_adguard: bool,
    looks: usize,
    began: Option<Instant>,
    said: Option<(Option<WhoAnswers>, bool)>,
}

impl StartWait {
    const fn new() -> Self {
        Self {
            calm: Calm { since: None },
            denial_is_adguard: false,
            looks: 0,
            began: None,
            said: None,
        }
    }

    /// Is it safe to connect as far as AdGuard is concerned, and is there something new to log? The
    /// caller bounds the wait, so a wrong "not yet" costs seconds and never a connect. `look` is none
    /// when nobody had to be asked.
    fn judge(
        &mut self,
        facts: &Facts,
        look: Option<WhoAnswers>,
        now: Instant,
    ) -> (bool, Option<String>) {
        if !facts.has_adguard() {
            return (true, None);
        }
        let answers = look.unwrap_or_default();
        self.denial_is_adguard |= answers.canary == Canary::Allowed;
        let filters = answers.canary == Canary::Denied;
        let calm = self.calm.after(filters && answers.names, now);
        // Its filter is up and no name is answered: it is still looking for its server, however old
        // its programs are.
        let searching = filters && !answers.names;
        let ready =
            (self.denial_is_adguard && calm >= CALM) || !(searching || facts.may_be_starting());
        let waited = now.duration_since(*self.began.get_or_insert(now));
        let news = self.said != Some((look, ready));
        self.said = Some((look, ready));
        (ready, news.then(|| start_line(facts, look, ready, waited)))
    }
}

static START_WAIT: Mutex<StartWait> = Mutex::new(StartWait::new());

/// Ages in seconds, answers and the verdict: enough to tune the wait from a log, and nothing else.
fn start_line(facts: &Facts, look: Option<WhoAnswers>, ready: bool, waited: Duration) -> String {
    let age = |age: Option<Duration>| match age {
        None => "none".to_string(),
        Some(Duration::MAX) => "old".to_string(),
        Some(age) => age.as_secs().to_string(),
    };
    format!(
        "[adguard] start wait t_ms={} service_s={} window_s={} logon_s={} canary={} names={} ready={} (CONN-DNS-04)",
        waited.as_millis(),
        age(facts.service),
        age(facts.window),
        age(facts.logon),
        look.map_or("unasked", |look| canary_word(look.canary)),
        look.map_or("unasked", |look| if look.names { "1" } else { "0" }),
        u8::from(ready),
    )
}

fn canary_word(canary: Canary) -> &'static str {
    match canary {
        Canary::Silent => "silent",
        Canary::Allowed => "allowed",
        Canary::Denied => "denied",
    }
}

/// The automatic connect at app start asks this until it is true or its own time is up. An AdGuard
/// that is long up, or absent, is told by the process list alone: no name is asked for then.
#[tauri::command]
pub async fn adguard_settled() -> bool {
    let facts = tokio::task::spawn_blocking(read_facts)
        .await
        .unwrap_or_default();
    let look = if facts.must_ask() {
        let turn = {
            let mut wait = START_WAIT.lock().unwrap_or_else(|e| e.into_inner());
            wait.looks += 1;
            wait.looks
        };
        Some(who_answers(LOOK_LIMIT, turn).await)
    } else {
        None
    };
    let (ready, line) =
        START_WAIT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .judge(&facts, look, Instant::now());
    if let Some(line) = line {
        log_app("INFO", &line);
    }
    ready
}

/// Is AdGuard's filtering service running?
pub(crate) async fn is_running() -> bool {
    tokio::task::spawn_blocking(|| read_facts().service.is_some())
        .await
        .unwrap_or(false)
}

/// Looks until names have been answered for `calm` without a break, `limit` is over or the caller no
/// longer `owns` the connect. Returns whether they are answered, and the last look. Who answers does
/// not matter here: AdGuard was already in the way, and one that stays out of names never comes.
async fn wait_for_names<O, L, Fut>(
    limit: Duration,
    pause: Duration,
    calm: Duration,
    owns: O,
    look: L,
) -> (bool, WhoAnswers)
where
    O: Fn() -> bool,
    L: Fn(usize) -> Fut,
    Fut: std::future::Future<Output = WhoAnswers>,
{
    let start = Instant::now();
    let mut answered = Calm::default();
    let mut last = WhoAnswers::default();
    let mut turn = 0;
    while owns() && start.elapsed() < limit {
        last = look(turn).await;
        if answered.after(last.names, Instant::now()) >= calm {
            return (true, last);
        }
        turn += 1;
        tokio::time::sleep(pause).await;
    }
    (false, last)
}

/// Names were silent inside a first connect next to AdGuard, and its core is stopped. Before the next
/// core closes the way to the DNS server again, AdGuard gets the time to find its own server. Without
/// a young AdGuard this returns at once. `owns` ends the wait when the user cancels or connects anew.
///
/// The network is open meanwhile, also with Kill Switch on: a connect that has not succeeded yet
/// leaves the network as it was (Phase 40, D-10). A session that was connected never comes here, nor
/// does the connect that takes over from one (a server change, a save-and-reconnect).
pub(crate) async fn wait_until_names_are_back<O: Fn() -> bool>(app: &tauri::AppHandle, owns: O) {
    let facts = tokio::task::spawn_blocking(read_facts)
        .await
        .unwrap_or_default();
    if !facts.is_young() {
        return;
    }
    let tell = |active: bool| app.emit(ADGUARD_WAIT_EVENT, AdguardPayload { active }).ok();
    let start = Instant::now();
    tell(true);
    let (answered, last) = wait_for_names(REPAIR_WAIT, LOOK_PAUSE, CALM, owns, |turn| {
        who_answers(LOOK_LIMIT, turn)
    })
    .await;
    tell(false);
    log_app(
        "INFO",
        &repair_line(&facts, answered, last, start.elapsed()),
    );
}

fn repair_line(facts: &Facts, answered: bool, last: WhoAnswers, waited: Duration) -> String {
    format!(
        "[adguard] waited for names before the next core ms={} answered={} canary={} youngest_s={} (CONN-DNS-04)",
        waited.as_millis(),
        u8::from(answered),
        canary_word(last.canary),
        facts.youngest_part().map_or(0, |age| age.as_secs()),
    )
}

/// How many queries of this PC the core has counted so far, from its periodic counter line. The last
/// line of a core (`end=1`) says nothing about a live session.
fn queries_seen(line: &str) -> Option<u64> {
    let (_, counters) = line.split_once("[DNSSTAT] ")?;
    let value = |key: &str| {
        counters.split_whitespace().find_map(|pair| {
            let (name, number) = pair.split_once('=')?;
            (name == key).then(|| number.parse::<u64>().ok())?
        })
    };
    if value("end")? != 0 {
        return None;
    }
    Some(value("vpn_q")? + value("sys4_q")? + value("sys6_q")?)
}

/// Follows the counter lines of one core and says when "somebody else answers the names" begins and
/// ends. Only the first line it is fed may begin it: later a quiet minute looks the same. The counters
/// run from the start of the core, so a first line that comes late still tells the whole story.
#[derive(Default)]
pub(crate) struct NamesWatch {
    last: Option<u64>,
    /// The window was really told, so there is something to take back.
    raised: Arc<AtomicBool>,
}

impl NamesWatch {
    fn observe(&mut self, line: &str) -> Option<bool> {
        let seen = queries_seen(line)?;
        let before = self.last.replace(seen);
        match before {
            None => (seen < NAMES_ASKED_BY_THE_GATE).then_some(true),
            Some(before) => (seen.saturating_sub(before) >= NAMES_ASKED_BY_THE_GATE
                && self.raised.swap(false, Ordering::SeqCst))
            .then_some(false),
        }
    }
}

/// Is `generation` the session on screen, and is it Connected?
fn session_is_up(app: &tauri::AppHandle, generation: u64) -> bool {
    app.try_state::<AppState>().is_some_and(|state| {
        let live = state.connection_generation.load(Ordering::SeqCst);
        let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
        is_current_generation(generation, live) && status == VpnStatus::Connected
    })
}

/// Feeds one core log line. When the core saw none of the names the gate asked for and AdGuard runs,
/// the window gets a short hint; it is taken back when the core sees names again. A line that comes
/// while the hint could not be shown (not Connected, the DNS notice is up, the profile leaves the
/// system DNS alone) is not used up: the next one decides.
pub(crate) fn note_core_line(
    app: &tauri::AppHandle,
    watch: &mut NamesWatch,
    line: &str,
    generation: u64,
) {
    if queries_seen(line).is_none()
        || !session_is_up(app, generation)
        || crate::name_check::notice_is_up()
        || !crate::connectivity::session_sets_system_dns(app)
    {
        return;
    }
    let Some(active) = watch.observe(line) else {
        return;
    };
    let raised = Arc::clone(&watch.raised);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if (active && !is_running().await) || !session_is_up(&app, generation) {
            return;
        }
        raised.store(active, Ordering::SeqCst);
        log_app(
            "INFO",
            &format!(
                "[vpn] adguard answers names={} (CONN-DNS-03)",
                u8::from(active)
            ),
        );
        app.emit(ADGUARD_DNS_EVENT, AdguardPayload { active }).ok();
    });
}

/// Sorts the running programs. The youngest AdGuard part of one name decides, so a restart is seen;
/// the oldest shell does, because a folder window opened later may be a process of its own.
fn facts_from(installed: bool, programs: impl Iterator<Item = (String, Duration)>) -> Facts {
    let mut facts = Facts {
        installed,
        ..Facts::default()
    };
    for (name, age) in programs {
        let is = |wanted: &str| name.eq_ignore_ascii_case(wanted);
        if is(SERVICE_EXE) {
            facts.service = Some(facts.service.map_or(age, |known| known.min(age)));
        } else if is(WINDOW_EXE) {
            facts.window = Some(facts.window.map_or(age, |known| known.min(age)));
        } else if is(SHELL_EXE) {
            facts.logon = Some(facts.logon.map_or(age, |known| known.max(age)));
        }
    }
    facts
}

/// A program whose start time cannot be read counts as old, so it never holds a connect back.
#[cfg(all(windows, not(test)))]
fn read_facts() -> Facts {
    let ours = |name: &str| {
        [SERVICE_EXE, WINDOW_EXE, SHELL_EXE]
            .iter()
            .any(|wanted| name.eq_ignore_ascii_case(wanted))
    };
    let programs = running_programs()
        .into_iter()
        .filter(|(name, _)| ours(name))
        .map(|(name, pid)| (name, age_of(pid)));
    facts_from(installed(), programs)
}

/// Unit tests do not read the process list of the machine they run on.
#[cfg(any(not(windows), test))]
fn read_facts() -> Facts {
    Facts::default()
}

#[cfg(all(windows, not(test)))]
fn installed() -> bool {
    ["ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .any(|root| {
            std::path::Path::new(&root)
                .join("AdGuard")
                .join(SERVICE_EXE)
                .exists()
        })
}

#[cfg(all(windows, not(test)))]
fn running_programs() -> Vec<(String, u32)> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut found = Vec::new();
    // SAFETY: the snapshot handle is checked and closed once; `entry` is plain data with its size
    // set, as the call requires, and lives through the walk.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return found;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            found.push((
                String::from_utf16_lossy(&entry.szExeFile[..len]),
                entry.th32ProcessID,
            ));
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    found
}

/// How long ago the program started; `Duration::MAX` when Windows does not say.
#[cfg(all(windows, not(test)))]
fn age_of(pid: u32) -> Duration {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: the handle is checked and closed once; the four times are out values this frame owns.
    let started = unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return Duration::MAX;
        }
        let mut times: [FILETIME; 4] = std::mem::zeroed();
        let [created, exited, kernel, user] = &mut times;
        let ok = GetProcessTimes(process, created, exited, kernel, user) != 0;
        CloseHandle(process);
        if !ok {
            return Duration::MAX;
        }
        (u64::from(times[0].dwHighDateTime) << 32) | u64::from(times[0].dwLowDateTime)
    };
    age_from_filetime(started, std::time::SystemTime::now())
}

/// Windows counts in steps of 100 ns from 1601. A start time in the future (the clock was set back)
/// reads as old: it must not hold a connect back.
#[cfg_attr(any(not(windows), test), allow(dead_code))]
fn age_from_filetime(started: u64, now: std::time::SystemTime) -> Duration {
    const UNIX_EPOCH_IN_FILETIME: u64 = 116_444_736_000_000_000;
    let since_1970 = started.saturating_sub(UNIX_EPOCH_IN_FILETIME);
    let started = std::time::UNIX_EPOCH
        + Duration::from_secs(since_1970 / 10_000_000)
        + Duration::from_nanos(since_1970 % 10_000_000 * 100);
    now.duration_since(started).unwrap_or(Duration::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn secs(n: u64) -> Option<Duration> {
        Some(Duration::from_secs(n))
    }

    fn facts(
        service: Option<Duration>,
        window: Option<Duration>,
        logon: Option<Duration>,
    ) -> Facts {
        Facts {
            installed: true,
            service,
            window,
            logon,
        }
    }

    fn settled(facts: &Facts) -> bool {
        !facts.may_be_starting()
    }

    #[test]
    fn a_pc_without_adguard_never_waits() {
        assert!(settled(&Facts::default()));
        assert!(settled(&Facts {
            logon: secs(1),
            ..Facts::default()
        }));
        let (ready, line) = StartWait::default().judge(&Facts::default(), None, Instant::now());
        assert!(ready && line.is_none(), "and nothing is written about it");
    }

    #[test]
    fn right_after_the_logon_both_parts_are_awaited() {
        assert!(!settled(&facts(None, None, secs(5))));
        assert!(!settled(&facts(secs(40), None, secs(20))), "no window yet");
        assert!(!settled(&facts(None, None, None)), "no shell yet");
        assert!(!settled(&facts(secs(40), secs(12), secs(20))), "just up");
        assert!(settled(&facts(secs(40), secs(30), secs(50))));
    }

    #[test]
    fn long_after_the_logon_a_missing_part_means_the_user_does_not_run_it() {
        assert!(settled(&facts(None, None, secs(121))));
        assert!(settled(&facts(secs(9000), None, secs(121))));
    }

    #[test]
    fn a_restart_of_adguard_is_awaited_at_any_time() {
        assert!(!settled(&facts(secs(2), secs(9000), secs(9000))));
        assert!(!settled(&facts(secs(9000), secs(2), secs(9000))));
    }

    #[test]
    fn an_age_that_cannot_be_read_never_holds_a_connect_back() {
        assert!(settled(&facts(
            Some(Duration::MAX),
            Some(Duration::MAX),
            secs(5)
        )));
    }

    const fn look(canary: Canary, names: bool) -> WhoAnswers {
        WhoAnswers { canary, names }
    }
    const NOBODY: WhoAnswers = look(Canary::Silent, false);
    /// AdGuard is not in the way yet.
    const ROUTER: WhoAnswers = look(Canary::Allowed, true);
    /// AdGuard is up and has not found its own server.
    const DEAF: WhoAnswers = look(Canary::Denied, false);
    const ADGUARD: WhoAnswers = look(Canary::Denied, true);

    /// Plays the looks of an automatic connect, one a second, next to an AdGuard whose parts are
    /// `age` seconds old at the first look. Returns the second in which the connect may go.
    fn connects_at(age: u64, looks: &[WhoAnswers]) -> Option<usize> {
        let start = Instant::now();
        let mut wait = StartWait::default();
        looks.iter().enumerate().position(|(second, look)| {
            let passed = Duration::from_secs(second as u64);
            let part = Some(Duration::from_secs(age) + passed);
            let known = facts(part, part, part);
            let asked = known.must_ask().then_some(*look);
            wait.judge(&known, asked, start + passed).0
        })
    }

    #[test]
    fn programs_older_than_ten_seconds_do_not_mean_that_the_filter_is_up() {
        // the four starts of 2026-12-23: the filter came up 2 to 6 s after the first look
        for comes_up in 2..=6 {
            let mut looks = vec![ROUTER; comes_up];
            looks.resize(20, ADGUARD);
            assert_eq!(connects_at(11, &looks), Some(comes_up + 5), "{comes_up}");
        }
    }

    #[test]
    fn a_filter_without_its_server_is_not_ready_and_a_break_starts_the_count_anew() {
        let mut looks = vec![ROUTER, ADGUARD, ADGUARD, ADGUARD, DEAF, NOBODY];
        looks.resize(18, ADGUARD);
        assert_eq!(connects_at(11, &looks), Some(11));
        assert_eq!(connects_at(0, &[DEAF; 29]), None);
        // Known to be AdGuard's own denial, and old enough in second 19: still no server.
        let mut searching = vec![DEAF; 29];
        searching[0] = ROUTER;
        assert_eq!(connects_at(11, &searching), None);
    }

    #[test]
    fn a_filter_that_is_up_without_a_server_is_waited_for_however_old_its_programs_are() {
        // The network came up long after the logon: AdGuard had nothing to ask before.
        assert_eq!(connects_at(35, &[DEAF, DEAF, ADGUARD]), Some(2));
        assert_eq!(connects_at(35, &[ADGUARD]), Some(0), "one look is enough");
        assert_eq!(connects_at(180, &[DEAF; 3]), Some(0), "long up, not asked");
    }

    #[test]
    fn only_a_young_adguard_is_asked_about_and_paused_for() {
        assert!(facts(secs(179), secs(9000), secs(9000)).is_young());
        assert!(facts(None, secs(9), None).is_young());
        assert!(!facts(secs(180), secs(9000), secs(5)).is_young());
        assert!(!facts(None, None, secs(5)).is_young());
        let source = include_str!("./adguard.rs").replace("\r\n", "\n");
        let pause = &source[source.find("async fn wait_until_names_are_back").unwrap()..];
        let leaves = pause
            .find("if !facts.is_young() {\n        return;")
            .expect("no pause");
        assert!(leaves < pause.find("wait_for_names(").unwrap());
    }

    #[test]
    fn without_a_sign_of_the_filter_the_age_of_the_programs_decides() {
        assert_eq!(
            connects_at(12, &[ROUTER; 30]),
            Some(18),
            "DNS protection off"
        );
        assert_eq!(
            connects_at(30, &[NOBODY; 3]),
            Some(0),
            "silence says nothing about AdGuard"
        );
    }

    #[test]
    fn a_name_that_was_denied_from_the_start_is_no_sign_because_a_router_can_deny_it_too() {
        assert_eq!(connects_at(12, &[ADGUARD; 30]), Some(18));
        let mut slow_network = vec![NOBODY; 3];
        slow_network.resize(30, ADGUARD);
        assert_eq!(
            connects_at(12, &slow_network),
            Some(18),
            "silence proves nothing about the router"
        );
    }

    #[test]
    fn the_wait_writes_a_line_for_each_change_and_only_ages_and_flags() {
        let start = Instant::now();
        let mut wait = StartWait::default();
        let known = facts(secs(34), secs(12), None);
        let mut line = |look, second| {
            wait.judge(&known, Some(look), start + Duration::from_secs(second))
                .1
        };
        assert_eq!(
            line(ROUTER, 0).as_deref(),
            Some("[adguard] start wait t_ms=0 service_s=34 window_s=12 logon_s=none canary=allowed names=1 ready=0 (CONN-DNS-04)")
        );
        assert_eq!(line(ROUTER, 1), None, "nothing new");
        assert!(line(ADGUARD, 2).unwrap().contains("t_ms=2000 "));
        assert_eq!(line(ADGUARD, 4), None);
        assert!(line(ADGUARD, 7)
            .unwrap()
            .contains("canary=denied names=1 ready=1"));
        let unreadable = facts(Some(Duration::MAX), None, secs(9));
        assert!(
            start_line(&unreadable, None, true, Duration::ZERO).contains(
                "service_s=old window_s=none logon_s=9 canary=unasked names=unasked ready=1"
            )
        );
    }

    /// Runs the wait of the repair with short times. Returns its result and the number of looks.
    fn repaired(looks: &[WhoAnswers], owned_for: usize) -> (bool, usize) {
        let taken = std::cell::Cell::new(0);
        let (answered, _) = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(wait_for_names(
                Duration::from_millis(600),
                Duration::from_millis(5),
                Duration::from_millis(60),
                || taken.get() < owned_for,
                |turn| {
                    assert_eq!(turn, taken.get(), "each look asks for another name");
                    taken.set(turn + 1);
                    std::future::ready(looks[turn.min(looks.len() - 1)])
                },
            ));
        (answered, taken.get())
    }

    #[test]
    fn the_next_core_waits_until_names_are_answered_for_a_while() {
        let (answered, looks) = repaired(&[DEAF, NOBODY, DEAF, ADGUARD], usize::MAX);
        assert!(answered && looks > 4, "for a while: {looks} looks");
        assert!(
            repaired(&[ROUTER], usize::MAX).0,
            "an AdGuard that leaves names alone is not waited for"
        );
    }

    #[test]
    fn the_wait_for_the_next_core_is_bounded() {
        let start = Instant::now();
        assert!(!repaired(&[DEAF], usize::MAX).0);
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(REPAIR_WAIT <= Duration::from_secs(20), "no core runs");
        assert!(CALM + LOOK_LIMIT < REPAIR_WAIT);
    }

    #[test]
    fn a_connect_that_is_no_longer_ours_ends_the_wait_at_once() {
        assert_eq!(repaired(&[ADGUARD], 0), (false, 0));
        assert_eq!(repaired(&[NOBODY], 2), (false, 2));
    }

    #[test]
    fn the_repair_line_carries_numbers_only() {
        assert_eq!(
            repair_line(
                &facts(secs(70), secs(45), None),
                true,
                ADGUARD,
                Duration::from_millis(8120)
            ),
            "[adguard] waited for names before the next core ms=8120 answered=1 canary=denied youngest_s=45 (CONN-DNS-04)"
        );
    }

    #[test]
    fn the_programs_are_told_apart_by_their_exact_names() {
        let program = |name: &str, age: u64| (name.to_string(), Duration::from_secs(age));
        let found = facts_from(
            true,
            [
                program("adguardsvc.exe", 50),
                program("AdguardSvc.exe", 7),
                program("Adguard.exe", 40),
                program("AdGuardVpnSvc.exe", 1),
                program("explorer.exe", 90),
                program("explorer.exe", 3),
            ]
            .into_iter(),
        );
        assert_eq!(found, facts(secs(7), secs(40), secs(90)));
        assert_eq!(
            facts_from(false, std::iter::empty()),
            Facts::default(),
            "nothing runs"
        );
    }

    #[test]
    fn a_start_time_becomes_an_age() {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(1_000);
        let at = |secs: u64| 116_444_736_000_000_000 + secs * 10_000_000;
        assert_eq!(age_from_filetime(at(970), now), Duration::from_secs(30));
        assert_eq!(age_from_filetime(at(1_001), now), Duration::MAX, "future");
    }

    fn counters(vpn: u64, sys4: u64, sys6: u64, end: u8) -> String {
        format!("INFO  [1] TUNNEL print_stats: [0] [DNSSTAT] vpn_q={vpn} vpn_a={vpn} sys4_q={sys4} sys4_a=0 sys6_q={sys6} res_q=101 ks=1 end={end}")
    }

    #[test]
    fn the_queries_of_the_pc_are_summed_and_the_cores_own_are_not() {
        assert_eq!(queries_seen(&counters(2, 1, 1, 0)), Some(4));
        assert_eq!(queries_seen(&counters(2, 1, 1, 1)), None, "the last line");
        assert_eq!(queries_seen("[DNSSTAT] sysdns=1"), None);
        assert_eq!(queries_seen("Successfully connected to endpoint"), None);
    }

    #[test]
    fn the_first_minute_decides_and_names_seen_later_take_it_back() {
        let mut watch = NamesWatch::default();
        assert_eq!(watch.observe(&counters(2, 0, 0, 0)), Some(true));
        watch.raised.store(true, Ordering::SeqCst); // the window was told
        assert_eq!(watch.observe(&counters(3, 0, 0, 0)), None, "still silent");
        assert_eq!(watch.observe(&counters(90, 20, 0, 0)), Some(false));
        assert_eq!(watch.observe(&counters(190, 20, 0, 0)), None, "said once");
    }

    #[test]
    fn a_hint_that_was_never_shown_is_never_taken_back() {
        let mut watch = NamesWatch::default();
        assert_eq!(watch.observe(&counters(0, 0, 0, 0)), Some(true));
        assert_eq!(watch.observe(&counters(90, 0, 0, 0)), None);
    }

    #[test]
    fn a_core_that_saw_the_names_never_raises_it_even_in_a_quiet_minute() {
        let mut watch = NamesWatch::default();
        assert_eq!(watch.observe(&counters(4, 0, 0, 0)), None);
        assert_eq!(watch.observe(&counters(4, 0, 0, 0)), None);
    }

    #[test]
    fn the_event_wire_format_is_fixed() {
        assert_eq!(ADGUARD_DNS_EVENT, "vpn-adguard-dns");
        assert_eq!(ADGUARD_WAIT_EVENT, "vpn-adguard-wait");
        assert_eq!(
            serde_json::to_string(&AdguardPayload { active: true }).unwrap(),
            r#"{"active":true}"#
        );
    }

    #[test]
    fn it_only_looks_at_adguard() {
        let source = include_str!("./adguard.rs").replace("\r\n", "\n");
        let production = source.split("#[cfg(test)]\nmod tests").next().unwrap();
        for forbidden in [
            "TerminateProcess",
            "PROCESS_ALL_ACCESS",
            "PROCESS_TERMINATE",
            "ControlService",
            "Command::new",
            "RegKey",
            "std::fs::",
        ] {
            assert!(!production.contains(forbidden), "{forbidden}");
        }
    }
}
