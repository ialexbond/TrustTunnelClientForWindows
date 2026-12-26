//! The only file that starts or stops the Windows Mobile Hotspot (D-32): one start and one stop,
//! nothing else. Only the move of a hotspot that is on and the restore of a record reach the two, and
//! only through `live.rs`. It also asks whether Windows can share. A source guard (`guards.rs`) keeps
//! every other file away from the two members and keeps this file to a short list of reads.
//!
//! The hotspot is started through the tunnel's own connection profile, found by its adapter id at
//! every call (no profile or manager is kept). Windows may refuse that profile; its exact answer
//! goes to the log as a number or a closed word, never as text.
//!
//! Every wait is bounded, and by the same limit the engine uses for its own wait for the result
//! (`START_LIMIT`, `STOP_LIMIT`). The blocking `get` of an operation is never used: a hung Windows
//! call would hang the worker with it. After a timeout the operation is asked to cancel once, and
//! what really happened is read from the hotspot state by the engine.
//!
//! The thread joins the multithreaded COM apartment: the class is agile, and polling needs no
//! message pump there.

use std::marker::PhantomData;
use std::time::{Duration, Instant};

use windows::Networking::Connectivity::{ConnectionProfile, NetworkInformation};
use windows::Networking::NetworkOperators::NetworkOperatorTetheringManager;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use super::adapters::AdapterIds;
use super::codes::{ErrCode, TsWord};
use super::engine::{OpOutcome, START_LIMIT, STOP_LIMIT};

/// At most this many connection profiles are looked at. Windows lists every network it remembers, and a
/// laptop that travels knows many.
const MAX_PROFILES: u32 = 1024;
/// How often the status of a running operation is read.
const POLL_EVERY: Duration = Duration::from_millis(50);

/// `AsyncStatus` as the number Windows gives: started 0, completed 1, canceled 2, error 3.
const COMPLETED: i32 = 1;
const CANCELED: i32 = 2;
const FAILED: i32 = 3;

/// How the wait for an asynchronous operation ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Done {
    Completed,
    Canceled,
    Failed,
    /// The status could not be read.
    Unreadable(ErrCode),
    /// The limit passed first; the operation was asked to cancel.
    TimedOut,
}

/// Polls `status` every `POLL_EVERY` until the operation has an end, at most `limit` counted from
/// now. After the limit it asks `cancel` once and gives up. The clock and the pause are arguments,
/// so a test runs it on a clock of its own.
pub(super) fn wait_done(
    mut status: impl FnMut() -> Result<i32, ErrCode>,
    cancel: impl FnOnce(),
    limit: Duration,
    now: impl Fn() -> Instant,
    mut pause: impl FnMut(Duration),
) -> Done {
    let deadline = now() + limit;
    loop {
        match status() {
            Ok(COMPLETED) => return Done::Completed,
            Ok(CANCELED) => return Done::Canceled,
            Ok(FAILED) => return Done::Failed,
            // Started, or a number this build does not know: still running, within the limit.
            Ok(_) => {}
            Err(code) => return Done::Unreadable(code),
        }
        if now() >= deadline {
            cancel();
            return Done::TimedOut;
        }
        pause(POLL_EVERY);
    }
}

/// What Windows answered, as an outcome: the status number (0 is success), or the code of a call
/// that failed outright. `results` is read only when the operation has an end that has a result.
pub(super) fn answer(
    done: Done,
    results: impl FnOnce() -> Result<i32, ErrCode>,
    ms: u32,
) -> OpOutcome {
    let call_failed = |code| OpOutcome {
        timed_out: false,
        status: None,
        code: Some(code),
        ms,
    };
    match done {
        Done::TimedOut => OpOutcome {
            timed_out: true,
            status: None,
            code: None,
            ms,
        },
        Done::Unreadable(code) => call_failed(code),
        Done::Completed | Done::Canceled | Done::Failed => match results() {
            Ok(status) => OpOutcome {
                timed_out: false,
                status: Some(status),
                code: None,
                ms,
            },
            Err(code) => call_failed(code),
        },
    }
}

/// An operation that was not started: no profile, so no Windows call was made.
const fn refused(ms: u32) -> OpOutcome {
    OpOutcome {
        timed_out: false,
        status: None,
        code: None,
        ms,
    }
}

fn code_of(error: &windows::core::Error) -> ErrCode {
    ErrCode::from_hresult(error.code().0)
}

/// A call that failed outright, as an outcome.
fn failed(error: &windows::core::Error, began: Instant) -> OpOutcome {
    answer(
        Done::Unreadable(code_of(error)),
        || unreachable!("an unreadable status has no result"),
        millis_since(began),
    )
}

fn millis_since(began: Instant) -> u32 {
    u32::try_from(began.elapsed().as_millis()).unwrap_or(u32::MAX)
}

/// The adapter a profile belongs to, as the number the adapter list carries.
fn adapter_of(profile: &ConnectionProfile) -> Option<u128> {
    profile
        .NetworkAdapter()
        .and_then(|adapter| adapter.NetworkAdapterId())
        .ok()
        .map(|id| id.to_u128())
}

/// The connection profile of the adapter `wanted`. A zero id never matches. Windows also lists the
/// networks it only remembers, so of several the one that is connected best is taken.
fn profile_of(wanted: u128) -> Option<ConnectionProfile> {
    if wanted == 0 {
        return None;
    }
    let list = NetworkInformation::GetConnectionProfiles().ok()?;
    let size = list.Size().ok()?.min(MAX_PROFILES);
    let own = (0..size)
        .filter_map(|at| list.GetAt(at).ok())
        .filter(|profile| adapter_of(profile) == Some(wanted));
    best(own.map(|profile| (level_of(&profile), profile)))
}

/// How well a profile is connected now, as the number of `NetworkConnectivityLevel`: 0 is not at all.
fn level_of(profile: &ConnectionProfile) -> i32 {
    profile
        .GetNetworkConnectivityLevel()
        .map_or(0, |level| level.0)
}

/// The first one of those with the highest level.
fn best<T>(all: impl Iterator<Item = (i32, T)>) -> Option<T> {
    all.reduce(|best, next| if next.0 > best.0 { next } else { best })
        .map(|(_, found)| found)
}

/// The connection Windows would share now. "None" is an answer, not a failure.
fn internet_profile() -> Option<ConnectionProfile> {
    NetworkInformation::GetInternetConnectionProfile().ok()
}

/// The profiles that may give a manager, in the order they are tried: the one Windows would share,
/// the tunnel's, the uplink's. The list of Windows is read only for the last two, and only when the first
/// gave none: the state is asked every second.
fn candidates(ids: &AdapterIds) -> impl Iterator<Item = ConnectionProfile> {
    let others = [ids.tunnel_guid, ids.uplink_guid];
    internet_profile()
        .into_iter()
        .chain(others.into_iter().flatten().filter_map(profile_of))
}

/// The hotspot state and the number of devices, from the first profile that answers. `Na` when
/// there is no profile at all, `Err` when there were profiles and none answered. The caller makes
/// sure the hotspot service runs first: a call can start it.
pub(super) fn state(ids: &AdapterIds) -> (TsWord, Option<u32>) {
    let mut word = TsWord::Na;
    for profile in candidates(ids) {
        let Ok(manager) = NetworkOperatorTetheringManager::CreateFromConnectionProfile(&profile)
        else {
            word = TsWord::Err;
            continue;
        };
        match manager.TetheringOperationalState() {
            Ok(state) => return (TsWord::from_state(state.0), manager.ClientCount().ok()),
            Err(_) => word = TsWord::Err,
        }
    }
    (word, None)
}

/// Windows' own word whether it can share through the connection of `adapter`, as the number of
/// `TetheringCapability`. `None`: Windows lists no such connection; inside: it gave no answer.
pub(super) fn capability(adapter: u128) -> Option<Option<i32>> {
    let profile = profile_of(adapter)?;
    let answer =
        NetworkOperatorTetheringManager::GetTetheringCapabilityFromConnectionProfile(&profile);
    Some(answer.ok().map(|capability| capability.0))
}

/// Runs one started operation to its end within `limit`. `start` is the result of the call that
/// began it; the three closures read its status, cancel it and read its result.
fn run<Op>(
    began: Instant,
    limit: Duration,
    start: windows::core::Result<Op>,
    status: impl Fn(&Op) -> windows::core::Result<i32>,
    cancel: impl FnOnce(&Op),
    results: impl FnOnce(&Op) -> windows::core::Result<i32>,
) -> OpOutcome {
    let operation = match start {
        Ok(operation) => operation,
        Err(error) => return failed(&error, began),
    };
    let done = wait_done(
        || status(&operation).map_err(|error| code_of(&error)),
        || cancel(&operation),
        limit,
        Instant::now,
        std::thread::sleep,
    );
    answer(
        done,
        || results(&operation).map_err(|error| code_of(&error)),
        millis_since(began),
    )
}

/// Starts the hotspot through the connection profile of the adapter `adapter`, found now. A missing
/// profile is refused without any Windows start.
pub(super) fn start_through(adapter: u128) -> OpOutcome {
    let began = Instant::now();
    let Some(profile) = profile_of(adapter) else {
        return refused(millis_since(began));
    };
    let manager = match NetworkOperatorTetheringManager::CreateFromConnectionProfile(&profile) {
        Ok(manager) => manager,
        Err(error) => return failed(&error, began),
    };
    run(
        began,
        START_LIMIT,
        manager.StartTetheringAsync(),
        |operation| operation.Status().map(|status| status.0),
        |operation| {
            let _ = operation.Cancel();
        },
        |operation| {
            operation
                .GetResults()
                .and_then(|result| result.Status())
                .map(|status| status.0)
        },
    )
}

/// Stops the hotspot through the first profile that gives a manager.
pub(super) fn stop(ids: &AdapterIds) -> OpOutcome {
    let began = Instant::now();
    for profile in candidates(ids) {
        let Ok(manager) = NetworkOperatorTetheringManager::CreateFromConnectionProfile(&profile)
        else {
            continue;
        };
        return run(
            began,
            STOP_LIMIT,
            manager.StopTetheringAsync(),
            |operation| operation.Status().map(|status| status.0),
            |operation| {
                let _ = operation.Cancel();
            },
            |operation| {
                operation
                    .GetResults()
                    .and_then(|result| result.Status())
                    .map(|status| status.0)
            },
        );
    }
    refused(millis_since(began))
}

/// This thread's membership of the multithreaded COM apartment, for its whole life.
pub(super) struct Apartment {
    /// `CoUninitialize` must run on the thread that ran `CoInitializeEx`.
    _not_send: PhantomData<*const ()>,
}

impl Apartment {
    pub(super) fn join() -> Result<Self, ErrCode> {
        // SAFETY: a plain apartment init on the current thread with no reserved argument; the
        // matching `CoUninitialize` runs in `drop` on the same thread.
        let joined = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok();
        match joined {
            Ok(()) => Ok(Self {
                _not_send: PhantomData,
            }),
            Err(error) => Err(code_of(&error)),
        }
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances the successful `CoInitializeEx` of `join`.
        unsafe { CoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    /// A clock of its own: `pause` moves it, nothing sleeps.
    struct Clock {
        base: Instant,
        elapsed: Cell<Duration>,
    }

    impl Clock {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                elapsed: Cell::new(Duration::ZERO),
            }
        }

        fn now(&self) -> Instant {
            self.base + self.elapsed.get()
        }

        fn pause(&self, by: Duration) {
            self.elapsed.set(self.elapsed.get() + by);
        }
    }

    #[test]
    fn of_several_networks_of_one_adapter_the_connected_one_is_taken() {
        // Remembered ones read 0, the home network without internet 1, one with internet 3.
        let best_of = |levels: &[i32]| best(levels.iter().copied().zip(0..));
        assert_eq!(best_of(&[]), None);
        assert_eq!(best_of(&[0]), Some(0), "the only one, whatever it reads");
        assert_eq!(best_of(&[0, 0, 3, 0]), Some(2));
        assert_eq!(best_of(&[0, 1, 0]), Some(1));
        assert_eq!(best_of(&[1, 3, 3]), Some(1), "the first of equals");
    }

    fn code(hresult: u32) -> ErrCode {
        ErrCode::from_hresult(hresult as i32)
    }

    /// Waits on a script of statuses; returns how it ended, how often cancel was asked and how long
    /// the fake clock ran.
    fn wait(script: &[Result<i32, ErrCode>], limit: Duration) -> (Done, u32, Duration) {
        let clock = Clock::new();
        let reads = Cell::new(0usize);
        let cancels = Cell::new(0u32);
        let done = wait_done(
            || {
                let at = reads.get().min(script.len() - 1);
                reads.set(reads.get() + 1);
                script[at]
            },
            || cancels.set(cancels.get() + 1),
            limit,
            || clock.now(),
            |by| clock.pause(by),
        );
        (done, cancels.get(), clock.elapsed.get())
    }

    #[test]
    fn the_wait_ends_on_every_answer() {
        let limit = Duration::from_secs(15);
        // Completed, canceled and failed end the wait at the first read that shows them, after the
        // time the script took, and cancel is never asked.
        for (script, want, polls) in [
            (vec![Ok(1)], Done::Completed, 0),
            (vec![Ok(0), Ok(0), Ok(1)], Done::Completed, 2),
            (vec![Ok(0), Ok(2)], Done::Canceled, 1),
            (vec![Ok(0), Ok(0), Ok(0), Ok(3)], Done::Failed, 3),
        ] {
            let (done, cancels, spent) = wait(&script, limit);
            assert_eq!(done, want);
            assert_eq!(cancels, 0, "cancel only on a timeout");
            assert_eq!(spent, POLL_EVERY * polls);
        }
        // A status that cannot be read ends the wait with its code.
        let (done, cancels, _) = wait(&[Ok(0), Err(code(0x8000_4005))], limit);
        assert_eq!(done, Done::Unreadable(code(0x8000_4005)));
        assert_eq!(cancels, 0);
        // An operation that never completes ends at the limit, and cancel is asked exactly once.
        let (done, cancels, spent) = wait(&[Ok(0)], limit);
        assert_eq!(done, Done::TimedOut);
        assert_eq!(cancels, 1);
        assert!(
            spent >= limit && spent < limit + POLL_EVERY,
            "the wait ended at the limit, not before and not long after: {spent:?}"
        );
        // A number this build does not know is not an end either.
        let (done, cancels, _) = wait(&[Ok(7)], Duration::from_secs(1));
        assert_eq!((done, cancels), (Done::TimedOut, 1));
        // A limit of nothing still reads the status once.
        let (done, _, _) = wait(&[Ok(1)], Duration::ZERO);
        assert_eq!(done, Done::Completed);
    }

    #[test]
    fn a_windows_answer_becomes_a_closed_word() {
        let never = || -> Result<i32, ErrCode> { panic!("no result to read") };
        // Status 0 is ok; any other number is refused with that number.
        for (status, word) in [
            (0, "ok"),
            (3, "refused"),
            (6, "refused"),
            (8, "refused"),
            (9, "refused"),
            (-1, "refused"),
        ] {
            let out = answer(Done::Completed, || Ok(status), 12);
            assert_eq!(out.word(), word, "status {status}");
            assert_eq!(out.status, Some(status));
            assert_eq!(out.code, None);
            assert_eq!(out.ms, 12);
        }
        // A call that failed outright is `err` with its code, on every kind of end.
        for done in [Done::Completed, Done::Canceled, Done::Failed] {
            let out = answer(done, || Err(code(0x8007_0005)), 3);
            assert_eq!(out.word(), "err");
            assert_eq!(out.status, None);
            assert_eq!(out.code, Some(code(0x8007_0005)));
        }
        let out = answer(Done::Unreadable(code(0x8000_4005)), never, 4);
        assert_eq!((out.word(), out.code), ("err", Some(code(0x8000_4005))));
        // A timeout has no result to read and says so.
        let out = answer(Done::TimedOut, never, 15_000);
        assert_eq!(out.word(), "timeout");
        assert_eq!((out.status, out.code, out.ms), (None, None, 15_000));
        // No profile: refused, with no status and no code.
        assert_eq!(refused(7).word(), "refused");
    }

    #[test]
    fn the_waits_of_one_operation_agree_with_the_engine() {
        // The call and the engine wait the same time for the same operation.
        assert_eq!(START_LIMIT, Duration::from_secs(15));
        assert_eq!(STOP_LIMIT, Duration::from_secs(10));
        let order = RefCell::new(Vec::new());
        let clock = Clock::new();
        let done = wait_done(
            || {
                order.borrow_mut().push("status");
                Ok(1)
            },
            || order.borrow_mut().push("cancel"),
            START_LIMIT,
            || clock.now(),
            |_| order.borrow_mut().push("pause"),
        );
        assert_eq!(done, Done::Completed);
        assert_eq!(*order.borrow(), ["status"]);
    }
}
