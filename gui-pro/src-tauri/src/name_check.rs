//! G-38-12: the name-resolution half of the delay-green gate.
//!
//! The gate's traffic probe uses pinned addresses, so it passes while the profile DNS is dead and
//! sites do not open. Before «Подключено» the gate also asks Windows to resolve a few well-known
//! names, straight from the wire (no resolver cache), and counts any DNS answer, NXDOMAIN included:
//! an answer proves the resolver path through the tunnel works.
//!
//! This check only DELAYS green inside the existing readiness budget. When no name is answered the
//! gate still emits Connected and a stable notice stays on screen until a later lookup succeeds. The
//! gate itself never disconnects, reconnects or fails over (T-38-72). Nothing here writes a host
//! name, an address or a DNS server to a log or the UI (D-29): the notice is the fixed code
//! `dns-unanswered`.
//!
//! CONN-DNS-03: silent names are also repaired. Inside the gate the Windows DNS client is told about
//! the tunnel's DNS once more; names still silent some time after green (`RECONNECT_AFTER`, sooner next
//! to AdGuard) get one automatic reconnect to the same server per session (owner, 2026-12-20). Next to
//! AdGuard the gate's caller also restarts the core once inside a first connect (owner, 2026-12-21).
//!
//! CONN-DNS-04: `who_answers` tells whether a filter such as AdGuard already answers the names of this
//! PC, so that a connect can wait for one that is still starting.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{Emitter, Manager};

use crate::commands::{vpn::VpnStatus, AppState};
use crate::lifecycle::is_current_generation;
use crate::logging::log_app;

/// Fixed list of well-known names. Resolved concurrently, one round at a time.
const NAME_PROBES: [&str; 4] = [
    "www.microsoft.com",
    "www.google.com",
    "cloudflare.com",
    "wikipedia.org",
];

/// A name that a filter denies by itself, so that a browser learns of the filter and leaves its names
/// to it. AdGuard says NXDOMAIN without asking its server. An ordinary DNS server gives an address,
/// but some routers deny the name too.
const CANARY: &str = "use-application-dns.net"; // pii-gate-allow: the public canary name of browsers, nobody's server.

/// The gate never gives the name check less than this, even when the traffic probe used the whole
/// budget: the honest fallback emit still lands inside `TRAFFIC_READINESS_WATCHDOG_MARGIN` (5 s).
const NAME_CHECK_MIN: Duration = Duration::from_secs(3);

/// Pause between two rounds while no name was answered.
const ROUND_PAUSE: Duration = Duration::from_millis(500);

/// How often the notice watcher asks again while the notice is on screen.
const NOTICE_RECHECK: Duration = Duration::from_secs(10);

/// What one round of the watcher may wait for an answer.
const NOTICE_ROUND_BUDGET: Duration = Duration::from_secs(5);

/// The event the window listens to (mirrored by `DNS_NOTICE_EVENT` in `shared/ipc/events.ts`).
pub(crate) const DNS_NOTICE_EVENT: &str = "vpn-dns-notice";

/// The activity log code of the notice (D-29: a code, never a host or an address).
const DNS_NOTICE_CODE: &str = "dns-unanswered";

// Windows DNS status codes (winerror.h) that mean a DNS server ANSWERED.
const STATUS_SUCCESS: u32 = 0;
/// NXDOMAIN
const DNS_ERROR_RCODE_NAME_ERROR: u32 = 9003;
/// A DNS server said no: it was reached, so the way to it works.
const DNS_ERROR_RCODE_REFUSED: u32 = 9005;
/// The name exists but has no record of the asked type (NODATA)
const DNS_INFO_NO_RECORDS: u32 = 9501;
const DNS_ERROR_RECORD_DOES_NOT_EXIST: u32 = 9701;
/// Used by the test stub: the status of a query that got no answer
#[cfg(any(not(windows), test))]
const ERROR_TIMEOUT: u32 = 1460;

/// CONN-DNS-03: silent this long at the gate, names get one repair step (the Windows DNS client is
/// told again) and the check goes on inside the same budget.
const REPAIR_AFTER: Duration = Duration::from_secs(5);

/// CONN-DNS-03: the gate never waits longer than this for the repair step.
const REPAIR_LIMIT: Duration = Duration::from_secs(1);

/// CONN-DNS-03: names still silent this long after green mean one automatic reconnect to the same
/// server (owner, 2026-12-20).
const RECONNECT_AFTER: Duration = Duration::from_secs(30);

/// With AdGuard running the wait is shorter: it does not start to answer by itself.
const RECONNECT_AFTER_ADGUARD: Duration = Duration::from_secs(10);

/// CONN-DNS-04: when the core was already restarted for the names in this connect and AdGuard is still
/// silent, a second restart at once only interrupts it. It was seen to answer again by itself within a
/// minute and a half of its start, so the reconnect is the last resort.
const RECONNECT_AFTER_RESTART: Duration = Duration::from_secs(60);

/// No session: a generation counter never reaches this value.
const NO_GENERATION: u64 = u64::MAX;

/// The session that already had its automatic reconnect. The supervisor keeps the generation, so the
/// session that comes back is the same one and cannot get a second turn; a connect by the user is a
/// new generation and can.
static RECONNECTED: AtomicU64 = AtomicU64::new(NO_GENERATION);

/// The session whose automatic reconnect has no result line yet.
static RESULT_DUE: AtomicU64 = AtomicU64::new(NO_GENERATION);

/// `{ active: true }` raises the notice, `{ active: false }` clears it.
#[derive(Clone, Default, Serialize)]
pub(crate) struct DnsNoticePayload {
    pub active: bool,
    /// AdGuard runs, so the window names it as the likely cause (CONN-DNS-03).
    pub adguard: bool,
    /// Not only names: nothing at all has come back through the VPN yet.
    pub no_answer: bool,
}

impl DnsNoticePayload {
    fn silent_names(adguard: bool) -> Self {
        Self {
            active: true,
            adguard,
            no_answer: false,
        }
    }

    fn no_answer() -> Self {
        Self {
            active: true,
            adguard: false,
            no_answer: true,
        }
    }
}

/// Is the notice on screen? The AdGuard hint would only repeat it.
static NOTICE_UP: AtomicBool = AtomicBool::new(false);

pub(crate) fn notice_is_up() -> bool {
    NOTICE_UP.load(Ordering::SeqCst)
}

/// Does this Windows DNS status mean the resolver path answered? Success and NXDOMAIN (and NODATA)
/// are answers; a timeout, SERVFAIL or REFUSED is not.
pub(crate) fn status_means_answered(status: u32) -> bool {
    matches!(
        status,
        STATUS_SUCCESS
            | DNS_ERROR_RCODE_NAME_ERROR
            | DNS_INFO_NO_RECORDS
            | DNS_ERROR_RECORD_DOES_NOT_EXIST
    )
}

/// How long the name check may take: what the traffic probe left of the budget, but never less than
/// `NAME_CHECK_MIN`.
pub(crate) fn name_check_budget(probe_budget: Duration, spent: Duration) -> Duration {
    probe_budget.saturating_sub(spent).max(NAME_CHECK_MIN)
}

/// Should the watcher of a raised notice keep asking? Only while it belongs to the live session and
/// that session still shows Connected.
pub(crate) fn notice_watch_continues(
    disconnecting: bool,
    user_disconnect_requested: bool,
    captured_generation: u64,
    live_generation: u64,
    status: VpnStatus,
) -> bool {
    !disconnecting
        && !user_disconnect_requested
        && is_current_generation(captured_generation, live_generation)
        && status == VpnStatus::Connected
}

/// The seam: one blocking lookup of a name, returning a Windows DNS status.
pub(crate) type Lookup = Arc<dyn Fn(&str) -> u32 + Send + Sync>;

/// The Windows lookup that cannot be answered from the resolver cache (`DnsQuery_W` with
/// `DNS_QUERY_BYPASS_CACHE | DNS_QUERY_WIRE_ONLY`, type A).
#[cfg(all(windows, not(test)))]
fn os_lookup(name: &str) -> u32 {
    use windows_sys::Win32::NetworkManagement::Dns::{
        DnsFree, DnsFreeRecordList, DnsQuery_W, DNS_QUERY_BYPASS_CACHE, DNS_QUERY_WIRE_ONLY,
        DNS_RECORDA, DNS_TYPE_A,
    };
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut records: *mut DNS_RECORDA = std::ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated and outlives the call; `records` is a valid out pointer;
    // the record list is freed with the matching free type.
    let status = unsafe {
        DnsQuery_W(
            wide.as_ptr(),
            DNS_TYPE_A,
            DNS_QUERY_BYPASS_CACHE | DNS_QUERY_WIRE_ONLY,
            std::ptr::null_mut(),
            &mut records,
            std::ptr::null_mut(),
        )
    };
    if !records.is_null() {
        // SAFETY: `records` came from a successful `DnsQuery_W`.
        unsafe { DnsFree(records as *const core::ffi::c_void, DnsFreeRecordList) };
    }
    status
}

/// Unit tests never send a real DNS query from the development machine: they go through the seam.
#[cfg(any(not(windows), test))]
fn os_lookup(_name: &str) -> u32 {
    ERROR_TIMEOUT
}

/// The answer to the name that a filter denies by itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum Canary {
    /// None in time, or one that tells nothing about a filter.
    #[default]
    Silent,
    Allowed,
    Denied,
}

/// Who answers the names of this PC at this moment.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct WhoAnswers {
    pub canary: Canary,
    /// An ordinary name is answered, so whoever answers reaches a DNS server.
    pub names: bool,
}

/// Asks for the denied name and for one ordinary name at once and waits at most `limit` for both.
/// `turn` picks the ordinary name, so that a filter cannot answer look after look from its memory.
pub(crate) async fn who_answers(limit: Duration, turn: usize) -> WhoAnswers {
    who_answers_with(limit, turn, &(Arc::new(os_lookup) as Lookup)).await
}

async fn who_answers_with(limit: Duration, turn: usize, lookup: &Lookup) -> WhoAnswers {
    let ask = |name: &'static str| {
        let lookup = Arc::clone(lookup);
        tokio::time::timeout(limit, tokio::task::spawn_blocking(move || lookup(name)))
    };
    let (canary, ordinary) = tokio::join!(ask(CANARY), ask(NAME_PROBES[turn % NAME_PROBES.len()]));
    WhoAnswers {
        canary: match canary {
            Ok(Ok(DNS_ERROR_RCODE_NAME_ERROR)) => Canary::Denied,
            Ok(Ok(status)) if status_means_answered(status) => Canary::Allowed,
            _ => Canary::Silent,
        },
        names: matches!(ordinary, Ok(Ok(status)) if status_means_answered(status)),
    }
}

/// One round: all names at once; true the moment one is answered, false when all returned without
/// an answer or `budget` ran out first.
async fn one_round(budget: Duration, lookup: &Lookup) -> bool {
    use futures_util::stream::{FuturesUnordered, StreamExt};
    let mut pending: FuturesUnordered<_> = NAME_PROBES
        .iter()
        .map(|name| {
            let lookup = Arc::clone(lookup);
            tokio::task::spawn_blocking(move || lookup(name))
        })
        .collect();
    let wait = async {
        while let Some(joined) = pending.next().await {
            if matches!(joined, Ok(status) if status_means_answered(status)) {
                return true;
            }
        }
        false
    };
    tokio::time::timeout(budget, wait).await.unwrap_or(false)
}

/// True when any name is answered within `budget`. Rounds run one after another, so a dead resolver
/// never piles up blocked threads: at most one round of lookups is in flight.
pub(crate) async fn any_name_answered_with(budget: Duration, lookup: Lookup) -> bool {
    let start = Instant::now();
    while start.elapsed() < budget {
        let remaining = budget.saturating_sub(start.elapsed());
        if one_round(remaining, &lookup).await {
            return true;
        }
        if start.elapsed() + ROUND_PAUSE >= budget {
            break;
        }
        tokio::time::sleep(ROUND_PAUSE).await;
    }
    false
}

/// The gate's check with the repair step in the middle: names get `REPAIR_AFTER` (half of a short
/// budget), then `repair` runs once for at most `REPAIR_LIMIT`, then the rest of the budget. The
/// second value says whether the repair ran. A budget at its floor is spent on asking alone: there
/// is no room for a repair that leaves time to see its effect.
async fn any_name_answered_repairing<F, Fut>(
    budget: Duration,
    lookup: Lookup,
    repair: F,
) -> (bool, bool)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    if budget <= NAME_CHECK_MIN {
        return (any_name_answered_with(budget, lookup).await, false);
    }
    let start = Instant::now();
    if any_name_answered_with(REPAIR_AFTER.min(budget / 2), Arc::clone(&lookup)).await {
        return (true, false);
    }
    let _ = tokio::time::timeout(REPAIR_LIMIT.min(budget / 4), repair()).await;
    let rest = budget.saturating_sub(start.elapsed());
    (any_name_answered_with(rest, lookup).await, true)
}

/// What the gate learned about names.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct NamesAtGate {
    pub answered: bool,
    /// A DNS server said no: Windows does reach one, so a new core or a reconnect cannot help.
    pub refused: bool,
    /// AdGuard ran while names were silent. Not asked when they answered.
    pub adguard: bool,
}

/// The production entry of the gate: the Windows lookup behind the seam, with one repair step
/// (CONN-DNS-03). The log line says whether the repair is what brought the names back. A session
/// that leaves the system DNS alone is only asked, never repaired.
pub(crate) async fn names_at_the_gate(budget: Duration, sets_system_dns: bool) -> NamesAtGate {
    if !sets_system_dns {
        return NamesAtGate {
            answered: any_name_answered_with(budget, Arc::new(os_lookup)).await,
            ..NamesAtGate::default()
        };
    }
    let start = Instant::now();
    let (names, repaired) = names_in_slices(
        budget,
        crate::adguard::NAMES_LIMIT,
        Arc::new(os_lookup),
        crate::dns_client::tell_again_and_flush,
        crate::adguard::is_running,
    )
    .await;
    if repaired {
        log_app("INFO", &repair_line(2, names.answered, start.elapsed()));
    }
    names
}

/// Asks for names one slice of the budget at a time. After a silent slice `adguard` is asked, and
/// when it runs the check ends there: AdGuard does not start to answer by itself. Asking each time
/// also catches an AdGuard that starts in the middle of the connect. The repair step belongs to the
/// first slice; the second value says whether it ran.
async fn names_in_slices<R, RFut, A, AFut>(
    budget: Duration,
    slice: Duration,
    lookup: Lookup,
    repair: R,
    adguard: A,
) -> (NamesAtGate, bool)
where
    R: FnOnce() -> RFut,
    RFut: std::future::Future<Output = ()>,
    A: Fn() -> AFut,
    AFut: std::future::Future<Output = bool>,
{
    let start = Instant::now();
    let refused = Arc::new(AtomicBool::new(false));
    let lookup = watched(
        lookup,
        Arc::clone(&refused),
        Arc::new(AtomicU32::new(STATUS_SUCCESS)),
    );
    let (mut answered, repaired) =
        any_name_answered_repairing(budget.min(slice), Arc::clone(&lookup), repair).await;
    let mut runs = false;
    while !answered {
        runs = adguard().await;
        let left = budget.saturating_sub(start.elapsed());
        if runs || left <= ROUND_PAUSE {
            break;
        }
        answered = any_name_answered_with(left.min(slice), Arc::clone(&lookup)).await;
    }
    let names = NamesAtGate {
        answered,
        refused: refused.load(Ordering::SeqCst),
        adguard: runs && !answered,
    };
    (names, repaired)
}

/// Numbers only: which step, whether names answered after it, how long the check took.
fn repair_line(step: u8, answered: bool, took: Duration) -> String {
    format!(
        "[vpn] dns-repair step={step} answered={} ms={} (CONN-DNS-03)",
        u8::from(answered),
        took.as_millis()
    )
}

/// How long a raised notice waits before the automatic reconnect. `core_restarted`: the connect of
/// this session already restarted its core because names were silent next to AdGuard.
fn reconnect_after(adguard: bool, core_restarted: bool) -> Duration {
    match (adguard, core_restarted) {
        (false, _) => RECONNECT_AFTER,
        (true, false) => RECONNECT_AFTER_ADGUARD,
        (true, true) => RECONNECT_AFTER_RESTART,
    }
}

/// May this session have its automatic reconnect? Once per session.
fn take_reconnect_turn(last: &AtomicU64, generation: u64) -> bool {
    last.swap(generation, Ordering::SeqCst) != generation
}

/// The result line of the automatic reconnect, or nothing when this gate is not the one it waits
/// for. The mark is taken by the first gate after the reconnect even when that gate could not ask:
/// a later, unrelated reconnect must not be credited with the result.
fn reconnect_result_line(
    due: &AtomicU64,
    generation: u64,
    names_answered: Option<bool>,
    took: Duration,
) -> Option<String> {
    due.compare_exchange(
        generation,
        NO_GENERATION,
        Ordering::SeqCst,
        Ordering::SeqCst,
    )
    .ok()?;
    Some(match names_answered {
        Some(answered) => repair_line(3, answered, took),
        None => "[vpn] dns-repair step=3 answered=na (CONN-DNS-03)".to_string(),
    })
}

/// The gate of the session that came back after the automatic reconnect: say once whether it helped.
pub(crate) fn note_names_after_reconnect(
    generation: u64,
    names_answered: Option<bool>,
    took: Duration,
) {
    if let Some(line) = reconnect_result_line(&RESULT_DUE, generation, names_answered, took) {
        log_app("INFO", &line);
    }
}

/// Wraps a lookup and remembers two things about its answers: did any server refuse (then Windows
/// does reach one, and a reconnect cannot help), and the last status, for the log.
fn watched(lookup: Lookup, refused: Arc<AtomicBool>, last: Arc<AtomicU32>) -> Lookup {
    Arc::new(move |name| {
        let status = lookup(name);
        if status == DNS_ERROR_RCODE_REFUSED {
            refused.store(true, Ordering::SeqCst);
        }
        last.store(status, Ordering::SeqCst);
        status
    })
}

fn emit_notice(app: &tauri::AppHandle, notice: DnsNoticePayload) {
    NOTICE_UP.store(notice.active, Ordering::SeqCst);
    app.emit(DNS_NOTICE_EVENT, notice).ok();
}

fn clear_notice(app: &tauri::AppHandle) {
    emit_notice(app, DnsNoticePayload::default());
}

/// Is the session that a notice belongs to still the live one, and still Connected?
fn notice_session_lives(app: &tauri::AppHandle, captured_generation: u64) -> bool {
    app.try_state::<AppState>().is_some_and(|state| {
        let durable = state.user_disconnect_requested.load(Ordering::SeqCst);
        let live = state.connection_generation.load(Ordering::SeqCst);
        let status = *state.vpn_status.lock().unwrap_or_else(|e| e.into_inner());
        notice_watch_continues(false, durable, captured_generation, live, status)
    })
}

/// The gate went green at its cap: the server took the connection, but nothing has come back through
/// the VPN. The notice says so, and this watcher asks again until something does. Whether the session
/// is lost stays the monitor's decision.
pub(crate) fn raise_no_answer_notice(app: &tauri::AppHandle, captured_generation: u64) {
    log_app(
        "WARN",
        "[vpn] notice raised: nothing has come back through the VPN yet",
    );
    emit_notice(app, DnsNoticePayload::no_answer());
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(NOTICE_RECHECK).await;
            if !notice_session_lives(&app, captured_generation) {
                clear_notice(&app);
                return;
            }
            if !crate::connectivity::probe_gate_once(NOTICE_ROUND_BUDGET).await {
                continue;
            }
            log_app(
                "INFO",
                "[vpn] notice cleared: an answer came through the VPN",
            );
            // Now names are the next question, which the gate had no time for.
            if any_name_answered_with(NOTICE_ROUND_BUDGET, Arc::new(os_lookup)).await {
                clear_notice(&app);
            } else if notice_session_lives(&app, captured_generation) {
                let adguard = crate::adguard::is_running().await;
                raise_notice(&app, captured_generation, adguard, false);
            }
            return;
        }
    });
}

/// Raise the notice and watch it: while the session this gate belongs to is live and Connected, ask
/// again every `NOTICE_RECHECK`; the first answered lookup clears the notice. CONN-DNS-03 (owner,
/// 2026-12-20, replaces «never touches the session» of T-38-72): names still silent after
/// `reconnect_after` get one automatic reconnect to the same server, once per session.
pub(crate) fn raise_notice(
    app: &tauri::AppHandle,
    captured_generation: u64,
    adguard: bool,
    core_restarted: bool,
) {
    log_app(
        "WARN",
        &format!(
            "[vpn] dns-notice raised: {DNS_NOTICE_CODE} adguard={} (G-38-12)",
            u8::from(adguard)
        ),
    );
    emit_notice(app, DnsNoticePayload::silent_names(adguard));
    let reconnect_after = reconnect_after(adguard, core_restarted);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let raised = Instant::now();
        let refused = Arc::new(AtomicBool::new(false));
        let last_status = Arc::new(AtomicU32::new(STATUS_SUCCESS));
        let lookup = watched(
            Arc::new(os_lookup),
            Arc::clone(&refused),
            Arc::clone(&last_status),
        );
        loop {
            tokio::time::sleep(NOTICE_RECHECK).await;
            if !notice_session_lives(&app, captured_generation) {
                // The session ended: the window drops the notice with the status; say so once.
                clear_notice(&app);
                return;
            }
            if any_name_answered_with(NOTICE_ROUND_BUDGET, Arc::clone(&lookup)).await {
                log_app(
                    "INFO",
                    "[vpn] dns-notice cleared: a name lookup was answered (G-38-12)",
                );
                clear_notice(&app);
                return;
            }
            if raised.elapsed() >= reconnect_after
                && !refused.load(Ordering::SeqCst)
                && take_reconnect_turn(&RECONNECTED, captured_generation)
                && crate::connectivity::reconnect_for_dead_names(&app, captured_generation)
            {
                log_app(
                    "INFO",
                    &format!(
                        "[vpn] dns-repair last lookup status={} (CONN-DNS-03)",
                        last_status.load(Ordering::SeqCst)
                    ),
                );
                // The session that comes back runs the gate again and raises its own notice if
                // names are still silent; it has no second turn.
                RESULT_DUE.store(captured_generation, Ordering::SeqCst);
                clear_notice(&app);
                return;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn run<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(future)
    }

    /// A lookup that answers every name with `status` and counts its calls.
    fn fixed(status: u32, calls: Arc<AtomicUsize>) -> Lookup {
        Arc::new(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            status
        })
    }

    #[test]
    fn success_and_nxdomain_are_answers_timeouts_and_failures_are_not() {
        assert!(status_means_answered(0), "success");
        assert!(status_means_answered(9003), "NXDOMAIN");
        assert!(
            status_means_answered(9501),
            "name exists, no record of this type"
        );
        assert!(status_means_answered(9701), "record does not exist");
        assert!(!status_means_answered(1460), "ERROR_TIMEOUT");
        assert!(!status_means_answered(9002), "SERVFAIL");
        assert!(!status_means_answered(9005), "REFUSED");
        assert!(
            !status_means_answered(11001),
            "host not found by the socket layer"
        );
    }

    #[test]
    fn the_name_check_always_gets_its_floor_and_never_more_than_the_budget_left() {
        let budget = Duration::from_secs(45);
        assert_eq!(
            name_check_budget(budget, Duration::from_secs(1)),
            Duration::from_secs(44)
        );
        assert_eq!(name_check_budget(budget, budget), NAME_CHECK_MIN);
        assert_eq!(
            name_check_budget(Duration::ZERO, Duration::from_secs(9)),
            NAME_CHECK_MIN
        );
        // the floor stays inside the margin the watchdog keeps before its deadline
        assert!(NAME_CHECK_MIN < Duration::from_secs(5));
    }

    #[test]
    fn a_name_answered_with_success_ends_the_check_at_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let answered = run(any_name_answered_with(
            Duration::from_secs(5),
            fixed(0, calls.clone()),
        ));
        assert!(answered);
        assert!(calls.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn nxdomain_counts_as_answered() {
        let calls = Arc::new(AtomicUsize::new(0));
        assert!(run(any_name_answered_with(
            Duration::from_secs(5),
            fixed(9003, calls)
        )));
    }

    #[test]
    fn one_answered_name_among_timeouts_is_enough() {
        let lookup: Lookup = Arc::new(|name| if name == "cloudflare.com" { 0 } else { 1460 });
        assert!(run(any_name_answered_with(Duration::from_secs(5), lookup)));
    }

    #[test]
    fn no_answer_within_the_budget_is_false_and_the_wait_stays_inside_it() {
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let answered = run(any_name_answered_with(
            Duration::from_millis(700),
            fixed(1460, calls.clone()),
        ));
        assert!(!answered);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "a dead resolver must not hold the gate past its budget"
        );
        // one round asks every name once; a second round may follow after the pause
        assert!(calls.load(Ordering::SeqCst) >= NAME_PROBES.len());
    }

    #[test]
    fn a_lookup_that_never_returns_does_not_overrun_the_budget() {
        let lookup: Lookup = Arc::new(|_| {
            std::thread::sleep(Duration::from_millis(1500));
            1460
        });
        // Measured inside the runtime: dropping it waits for the blocked thread to finish
        let waited = run(async {
            let started = Instant::now();
            let answered = any_name_answered_with(Duration::from_millis(300), lookup).await;
            (answered, started.elapsed())
        });
        assert!(!waited.0);
        assert!(waited.1 < Duration::from_millis(1400));
    }

    #[test]
    fn the_unit_tests_never_reach_the_real_resolver() {
        // `os_lookup` is a stub in test builds: no DNS query leaves the machine
        assert_eq!(os_lookup("www.example.test"), ERROR_TIMEOUT);
    }

    #[test]
    fn the_notice_watcher_stops_when_its_session_is_gone() {
        use VpnStatus::*;
        assert!(notice_watch_continues(false, false, 7, 7, Connected));
        assert!(
            !notice_watch_continues(true, false, 7, 7, Connected),
            "disconnect in flight"
        );
        assert!(
            !notice_watch_continues(false, true, 7, 7, Connected),
            "user disconnected"
        );
        assert!(
            !notice_watch_continues(false, false, 7, 8, Connected),
            "newer session"
        );
        for status in [
            Connecting,
            Disconnecting,
            Reconnecting,
            Recovering,
            Disconnected,
            Error,
        ] {
            assert!(!notice_watch_continues(false, false, 7, 7, status));
        }
    }

    #[test]
    fn healthy_names_are_never_repaired() {
        let repairs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&repairs);
        let (answered, repaired) = run(any_name_answered_repairing(
            Duration::from_secs(4),
            fixed(STATUS_SUCCESS, Arc::new(AtomicUsize::new(0))),
            || async move {
                counter.fetch_add(1, Ordering::SeqCst);
            },
        ));
        assert!(answered && !repaired);
        assert_eq!(repairs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn names_that_come_back_after_the_repair_count_as_answered() {
        let told = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&told);
        let lookup: Lookup = Arc::new(move |_| {
            if seen.load(Ordering::SeqCst) {
                STATUS_SUCCESS
            } else {
                ERROR_TIMEOUT
            }
        });
        let outcome = run(any_name_answered_repairing(
            Duration::from_millis(3200),
            lookup,
            || async move { told.store(true, Ordering::SeqCst) },
        ));
        assert_eq!(outcome, (true, true));
    }

    #[test]
    fn a_repair_that_hangs_costs_its_limit_and_names_are_still_asked_after_it() {
        let repairs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&repairs);
        let asked = Arc::new(AtomicUsize::new(0));
        let asked_before_repair = Arc::new(AtomicUsize::new(0));
        let (seen, mark) = (Arc::clone(&asked), Arc::clone(&asked_before_repair));
        let start = Instant::now();
        let outcome = run(any_name_answered_repairing(
            Duration::from_millis(3200),
            fixed(ERROR_TIMEOUT, Arc::clone(&asked)),
            || async move {
                counter.fetch_add(1, Ordering::SeqCst);
                mark.store(seen.load(Ordering::SeqCst), Ordering::SeqCst);
                std::future::pending::<()>().await;
            },
        ));
        assert_eq!(outcome, (false, true));
        assert_eq!(repairs.load(Ordering::SeqCst), 1, "one repair");
        assert!(
            asked.load(Ordering::SeqCst) > asked_before_repair.load(Ordering::SeqCst),
            "names are asked again after the repair"
        );
        assert!(
            start.elapsed() < Duration::from_millis(3900),
            "the budget holds: {:?}",
            start.elapsed()
        );
    }

    fn slices(lookup: Lookup, adguard_from: usize) -> (NamesAtGate, bool, usize) {
        let asked = AtomicUsize::new(0);
        let (names, repaired) = run(names_in_slices(
            Duration::from_secs(4),
            Duration::from_secs(1),
            lookup,
            || async {},
            || {
                let turn = asked.fetch_add(1, Ordering::SeqCst);
                async move { turn >= adguard_from }
            },
        ));
        (names, repaired, asked.load(Ordering::SeqCst))
    }

    #[test]
    fn silent_names_next_to_adguard_end_the_check_after_one_slice() {
        let start = Instant::now();
        let (names, _, asked) = slices(fixed(ERROR_TIMEOUT, Arc::default()), 0);
        assert!(!names.answered && names.adguard && !names.refused);
        assert_eq!(asked, 1);
        assert!(start.elapsed() < Duration::from_secs(3), "not the budget");
    }

    #[test]
    fn an_adguard_that_starts_in_the_middle_of_the_check_is_noticed() {
        let (names, _, asked) = slices(fixed(ERROR_TIMEOUT, Arc::default()), 1);
        assert!(!names.answered && names.adguard);
        assert_eq!(asked, 2);
    }

    #[test]
    fn without_adguard_silent_names_get_the_whole_budget() {
        let start = Instant::now();
        let (names, _, _) = slices(fixed(ERROR_TIMEOUT, Arc::default()), usize::MAX);
        assert_eq!(names, NamesAtGate::default());
        assert!(start.elapsed() >= Duration::from_secs(3));
    }

    #[test]
    fn a_refusal_is_told_apart_and_answered_names_ask_nobody_about_adguard() {
        let (names, _, _) = slices(fixed(DNS_ERROR_RCODE_REFUSED, Arc::default()), 0);
        assert!(!names.answered && names.refused);
        let (names, _, asked) = slices(fixed(STATUS_SUCCESS, Arc::default()), 0);
        assert!(names.answered && !names.adguard);
        assert_eq!(asked, 0);
    }

    #[test]
    fn a_budget_at_its_floor_is_spent_on_asking_alone() {
        let repairs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&repairs);
        let outcome = run(any_name_answered_repairing(
            Duration::from_millis(300),
            fixed(ERROR_TIMEOUT, Arc::new(AtomicUsize::new(0))),
            || async move {
                counter.fetch_add(1, Ordering::SeqCst);
            },
        ));
        assert_eq!(outcome, (false, false));
        assert_eq!(repairs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_reconnect_result_is_said_once_by_the_first_gate_only() {
        let took = Duration::from_millis(900);
        let due = AtomicU64::new(7);
        assert_eq!(reconnect_result_line(&due, 8, Some(true), took), None);
        assert_eq!(
            reconnect_result_line(&due, 7, None, took).as_deref(),
            Some("[vpn] dns-repair step=3 answered=na (CONN-DNS-03)")
        );
        assert_eq!(
            reconnect_result_line(&due, 7, Some(true), took),
            None,
            "a later reconnect of the same session is not credited"
        );
    }

    #[test]
    fn a_refusal_is_remembered_and_a_timeout_is_not_one() {
        let refused = Arc::new(AtomicBool::new(false));
        let last = Arc::new(AtomicU32::new(0));
        let calls = || Arc::new(AtomicUsize::new(0));
        let silent = watched(
            fixed(ERROR_TIMEOUT, calls()),
            Arc::clone(&refused),
            Arc::clone(&last),
        );
        assert_eq!(silent("a"), ERROR_TIMEOUT);
        assert!(!refused.load(Ordering::SeqCst));
        assert_eq!(last.load(Ordering::SeqCst), ERROR_TIMEOUT);
        let refusing = watched(
            fixed(DNS_ERROR_RCODE_REFUSED, calls()),
            Arc::clone(&refused),
            last,
        );
        refusing("a");
        assert!(refused.load(Ordering::SeqCst));
    }

    #[test]
    fn a_core_already_restarted_for_the_names_leaves_adguard_time_before_the_reconnect() {
        assert!(reconnect_after(true, false) < reconnect_after(false, false));
        assert!(reconnect_after(true, true) >= Duration::from_secs(60));
        assert_eq!(
            reconnect_after(false, true),
            reconnect_after(false, false),
            "without AdGuard nothing changes"
        );
    }

    /// A PC whose resolver gives `denied` for the name a filter denies and `ordinary` for all others.
    fn resolver(denied: u32, ordinary: u32) -> Lookup {
        Arc::new(move |name| if name == CANARY { denied } else { ordinary })
    }

    fn looked(denied: u32, ordinary: u32) -> (Canary, bool) {
        let limit = Duration::from_millis(500);
        let seen = run(who_answers_with(limit, 0, &resolver(denied, ordinary)));
        (seen.canary, seen.names)
    }

    #[test]
    fn a_look_tells_a_denied_name_from_an_ordinary_answer_and_from_none() {
        const NXDOMAIN: u32 = DNS_ERROR_RCODE_NAME_ERROR;
        let adguard = looked(NXDOMAIN, STATUS_SUCCESS);
        assert_eq!(adguard, (Canary::Denied, true));
        let router = looked(STATUS_SUCCESS, STATUS_SUCCESS);
        assert_eq!(router, (Canary::Allowed, true));
        let deaf_adguard = looked(NXDOMAIN, ERROR_TIMEOUT);
        assert_eq!(deaf_adguard, (Canary::Denied, false));
        let nobody = looked(ERROR_TIMEOUT, ERROR_TIMEOUT);
        assert_eq!(nobody, (Canary::Silent, false));
        let refusing_server = looked(DNS_ERROR_RCODE_REFUSED, STATUS_SUCCESS);
        assert_eq!(refusing_server, (Canary::Silent, true));
        assert!(looked(NXDOMAIN, NXDOMAIN).1, "NXDOMAIN is an answer");
    }

    #[test]
    fn each_look_asks_for_another_ordinary_name() {
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let list = Arc::clone(&asked);
        let lookup: Lookup = Arc::new(move |name| {
            if name != CANARY {
                list.lock().unwrap().push(name.to_string());
            }
            STATUS_SUCCESS
        });
        for turn in 0..=NAME_PROBES.len() {
            run(who_answers_with(Duration::from_millis(500), turn, &lookup));
        }
        let asked = asked.lock().unwrap();
        assert_eq!(asked[..NAME_PROBES.len()], NAME_PROBES);
        assert_eq!(asked.last().unwrap(), NAME_PROBES[0], "and starts over");
    }

    #[test]
    fn a_look_never_takes_longer_than_its_limit() {
        let start = Instant::now();
        let slow: Lookup = Arc::new(|_| {
            std::thread::sleep(Duration::from_millis(900));
            STATUS_SUCCESS
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let seen = runtime.block_on(who_answers_with(Duration::from_millis(100), 0, &slow));
        assert_eq!(seen, WhoAnswers::default());
        assert!(start.elapsed() < Duration::from_millis(800));
        runtime.shutdown_background();
    }

    #[test]
    fn a_session_gets_one_automatic_reconnect_and_a_new_session_gets_its_own() {
        let last = AtomicU64::new(NO_GENERATION);
        assert!(take_reconnect_turn(&last, 7));
        assert!(!take_reconnect_turn(&last, 7), "the same session, again");
        assert!(take_reconnect_turn(&last, 8), "the user connected anew");
    }

    #[test]
    fn the_reconnect_comes_after_the_wait_and_after_the_one_turn_check() {
        let source = include_str!("./name_check.rs").replace("\r\n", "\n");
        let production = source.split("#[cfg(test)]\nmod tests").next().unwrap();
        let watcher = &production[production.find("pub(crate) fn raise_notice(").unwrap()..];
        let gone = watcher
            .find("if !notice_session_lives(")
            .expect("the session check");
        let wait = watcher
            .find("raised.elapsed() >= reconnect_after")
            .expect("the wait");
        assert!(watcher.contains("reconnect_after(adguard, core_restarted)"));
        assert!(
            RECONNECT_AFTER_ADGUARD >= NOTICE_RECHECK,
            "asked again before it"
        );
        let turn = watcher.find("take_reconnect_turn(").expect("one turn");
        let reconnect = watcher
            .find("crate::connectivity::reconnect_for_dead_names(")
            .expect("the reconnect");
        assert!(gone < wait && wait < turn && turn < reconnect);
        assert_eq!(
            production.matches("reconnect_for_dead_names(").count(),
            1,
            "one place may reconnect"
        );
    }

    #[test]
    fn the_repair_line_carries_numbers_only() {
        assert_eq!(
            repair_line(2, true, Duration::from_millis(6120)),
            "[vpn] dns-repair step=2 answered=1 ms=6120 (CONN-DNS-03)"
        );
        assert_eq!(
            repair_line(3, false, Duration::from_millis(45000)),
            "[vpn] dns-repair step=3 answered=0 ms=45000 (CONN-DNS-03)"
        );
    }

    #[test]
    fn the_notice_event_wire_format_is_fixed() {
        for (notice, wire) in [
            (
                DnsNoticePayload::silent_names(false),
                r#"{"active":true,"adguard":false,"no_answer":false}"#,
            ),
            (
                DnsNoticePayload::silent_names(true),
                r#"{"active":true,"adguard":true,"no_answer":false}"#,
            ),
            (
                DnsNoticePayload::no_answer(),
                r#"{"active":true,"adguard":false,"no_answer":true}"#,
            ),
            (
                DnsNoticePayload::default(),
                r#"{"active":false,"adguard":false,"no_answer":false}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&notice).unwrap(), wire);
        }
        assert_eq!(DNS_NOTICE_EVENT, "vpn-dns-notice");
    }

    #[test]
    fn the_notice_of_a_silent_tunnel_never_touches_the_session_and_ends_in_the_question_about_names(
    ) {
        let source = include_str!("./name_check.rs").replace("\r\n", "\n");
        let from = source
            .find("pub(crate) fn raise_no_answer_notice(")
            .expect("the watcher");
        let watcher = &source[from..];
        let watcher = &watcher[..watcher.find("\n}\n").expect("its end")];
        for forbidden in ["reconnect", "disconnect", "kill_sidecar", "set_vpn_status"] {
            assert!(!watcher.contains(forbidden), "{forbidden}");
        }
        let lives = watcher.find("notice_session_lives(").expect("the session");
        let answer = watcher.find("probe_gate_once(").expect("the question");
        let names = watcher.find("any_name_answered_with(").expect("the names");
        let raised = watcher.find("raise_notice(").expect("the DNS notice");
        assert!(lives < answer && answer < names && names < raised);
    }

    #[test]
    fn no_host_address_or_server_reaches_a_log_line_or_the_event() {
        let source = include_str!("./name_check.rs").replace("\r\n", "\n");
        let production = source.split("#[cfg(test)]\nmod tests").next().unwrap();
        for (i, _) in production.match_indices("log_app(") {
            let call = &production[i..i + production[i..].find(");").unwrap_or(0) + 2];
            assert!(
                !call.contains("NAME_PROBES") && !call.contains("{name"),
                "a log line must not carry a probed name: {call}"
            );
        }
    }
}
