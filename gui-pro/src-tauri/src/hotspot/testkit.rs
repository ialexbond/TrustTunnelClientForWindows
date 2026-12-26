//! A fake Windows for the tests of the engine: a world with a clock of its own. Nothing here sleeps,
//! and a Windows operation without a record on disk is a failure of the test.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use super::adapters::{AdapterIds, Octets, Readings};
use super::codes::TsWord;
use super::engine::{End, Fwd, Glance, Live, OpOutcome, Phase, Pointed, Ports, Source, VpnFacts};
use super::guard::{CoreWatch, GuardFacts, GuardWord};
use super::machine::{decide, Step as Decision};
use super::record::{Loaded, Record, Stage};
use super::verify::Sums;
use super::{Notice, Support};
use crate::commands::vpn::VpnStatus;
use crate::sidecar::KILL_SWITCH_BLOCK_MARKER;

/// The connection the hotspot shared before.
pub(crate) const CABLE: u128 = 0x00ab_cdef_0123_4567_89ab_cdef_0123_4567;
const TUNNEL: u128 = 0x00fe_dcba_9876_5432_10fe_dcba_9876_5432;
/// Another connection of the same computer.
pub(crate) const RADIO: u128 = 0x0011_2233_4455_6677_8899_aabb_ccdd_eeff;
const NEVER: Duration = Duration::from_secs(1_000_000);

/// A PC with Wi-Fi and no policy against the sharing.
pub(crate) fn plain_glance() -> Glance {
    Glance {
        wifi: true,
        policy: false,
        hotspot_forwards: false,
    }
}

/// The core's answers to the signal, as whole lines of its log.
pub(crate) const ARMED: &str =
    "22.12.2026 10:11:12.123456 INFO  [123] SHARE_GUARD apply: Share guard armed";
pub(crate) const RELEASED: &str =
    "22.12.2026 10:11:12.123456 INFO  [123] SHARE_GUARD apply: Share guard released";
pub(crate) const FAILED: &str =
    "22.12.2026 10:11:12.123456 WARN  [123] SHARE_GUARD note: Share guard failed: code=5";
/// How long the fake core takes to answer; the real one looks at the signal this often.
const CORE_DELAY: Duration = Duration::from_millis(250);

pub(crate) fn connected() -> VpnFacts {
    VpnFacts {
        status: VpnStatus::Connected,
        held: false,
        switching: false,
        user_disconnect: false,
        disconnecting: false,
    }
}

pub(crate) fn ok(ms: u32) -> OpOutcome {
    OpOutcome {
        timed_out: false,
        status: Some(0),
        code: None,
        ms,
    }
}

/// A call that ran out of time after `ms`.
pub(crate) fn timed_out(ms: u32) -> OpOutcome {
    OpOutcome {
        timed_out: true,
        status: None,
        code: None,
        ms,
    }
}

/// A start that never began: no profile, so no Windows call was made.
pub(crate) fn not_started() -> OpOutcome {
    OpOutcome {
        timed_out: false,
        status: None,
        code: None,
        ms: 1,
    }
}

pub(crate) fn status(code: i32) -> OpOutcome {
    OpOutcome {
        timed_out: false,
        status: Some(code),
        code: None,
        ms: 5,
    }
}

/// How one Windows operation goes: what it answers, and what the world looks like afterwards.
pub(crate) struct Step {
    pub outcome: OpOutcome,
    /// The state follows this long after the call returned; `None`: it never follows.
    pub after: Option<Duration>,
    /// The hotspot state that follows, instead of the usual one for the operation.
    pub then: Option<TsWord>,
    /// The forwarding flags follow this long after the state did: they belong to another Windows
    /// service, and until they arrive the world keeps the flags it had.
    pub flags_lag: Duration,
}

impl Step {
    pub(crate) fn at_once(outcome: OpOutcome) -> Self {
        Self {
            outcome,
            after: Some(Duration::ZERO),
            then: None,
            flags_lag: Duration::ZERO,
        }
    }

    /// The answer comes, the state never changes.
    pub(crate) fn nothing_happens(outcome: OpOutcome) -> Self {
        Self {
            outcome,
            after: None,
            then: None,
            flags_lag: Duration::ZERO,
        }
    }

    pub(crate) fn later(outcome: OpOutcome, after: Duration) -> Self {
        Self {
            outcome,
            after: Some(after),
            then: None,
            flags_lag: Duration::ZERO,
        }
    }

    pub(crate) fn becomes(outcome: OpOutcome, then: TsWord) -> Self {
        Self {
            outcome,
            after: Some(Duration::ZERO),
            then: Some(then),
            flags_lag: Duration::ZERO,
        }
    }

    /// The flags of the new state arrive `lag` after the state itself.
    pub(crate) fn flags_follow(mut self, lag: Duration) -> Self {
        self.flags_lag = lag;
        self
    }
}

/// A test's way to change the world at the start of a Windows operation.
pub(crate) type Hook = Box<dyn FnMut(&mut World, &str)>;
/// The same at every pause of a wait.
pub(crate) type PauseHook = Box<dyn FnMut(&mut World)>;

pub(crate) struct World {
    pub vpn: VpnFacts,
    pub live: Live,
    /// The calls that matter: saves, clears, loads and the Windows operations.
    pub calls: Vec<String>,
    /// Every call and every read with the fake time, for the tests of the waits.
    pub trace: Vec<(Duration, String)>,
    pub lines: Vec<String>,
    /// Lines also go to the app log, as in the real world.
    pub log: bool,
    /// What is on disk.
    pub stored: Option<Record>,
    pub to_load: Option<Loaded>,
    /// So many loads find a file that cannot be read.
    pub unreadable_loads: u32,
    /// A save of one of these stages fails.
    pub fail_save: Vec<Stage>,
    pub clear_ok: bool,
    pub elapsed: Duration,
    /// The clock also runs by itself, so many times as fast as the real one: the last look at it.
    pub runs: Option<(Instant, u32)>,
    /// What arrives when: the state, the flags, or both.
    pub due: Vec<(Duration, Option<TsWord>, Option<Fwd>)>,
    pub starts: VecDeque<Step>,
    pub stops: VecDeque<Step>,
    pub priors: VecDeque<Step>,
    /// Windows can give a hotspot that stays on another source. Without it every move is a restart.
    pub follows: bool,
    pub points: VecDeque<Step>,
    /// Another sharing of Windows runs, not the one of this hotspot.
    pub other_sharing: bool,
    /// What the next calls that hold the devices, or let them go on, answer. One that is no success
    /// changes nothing.
    pub passes: VecDeque<OpOutcome>,
    /// Every call but `load` panics: the world of a sweep that has nothing to read.
    pub only_load: bool,
    /// A stop or a load that really takes this long, for the tests that wait for a thread.
    pub real_stop_delay: Duration,
    pub real_load_delay: Duration,
    /// Mirrors whether a record is on disk, for a test that watches from another thread.
    pub on_disk: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// What the counters of the three adapters add up to now; `grow` adds to it.
    pub totals: Sums,
    /// The tunnel adapter has no counters (the VPN is gone).
    pub tunnel_gone: bool,
    /// The profile of the earlier connection is missing until this time on the fake clock; `None`:
    /// it is always there.
    pub prior_profile_after: Option<Duration>,
    /// Windows lists the connection of the tunnel from this time on.
    pub tunnel_profile_after: Duration,
    /// What the adapter list says about the earlier connection: `Some(true)` it is there,
    /// `Some(false)` it is gone, `None` the list cannot be read.
    pub prior_adapter: Option<bool>,
    /// The connection of the last start that was no start through the tunnel.
    pub started_over: Option<u128>,
    /// An adapter that Windows lists no connection for.
    pub unlisted: Option<u128>,
    /// Runs at the start of every Windows operation, with its name.
    pub on_call: Option<Hook>,
    /// The running core, read by the real parser. One core without a Kill Switch block at first.
    pub core: CoreWatch,
    pub core_pid: u32,
    /// The signal that asks for the guard.
    pub signal: bool,
    /// The event cannot be set or cleared.
    pub signal_refused: bool,
    /// What the core writes about a signal it sees, and how long after.
    pub answer: Option<(Duration, &'static str)>,
    /// Lines the core will write when the clock gets there.
    pub core_due: Vec<(Duration, &'static str)>,
    /// What happened between the signal and the core, in order.
    pub guard_log: Vec<&'static str>,
    /// An armed core never says that it let go.
    pub keeps_armed: bool,
    /// Runs at every pause, to change the world in the middle of a wait.
    pub on_pause: Option<PauseHook>,
    /// The VPN changes while Windows is asked about the hotspot.
    pub vpn_after_live: Option<VpnFacts>,
    /// What a glance shows, and how often it was taken. Counted apart from `calls` and `trace`. The
    /// hotspot adapter also forwards while the hotspot is on, unless the flag is late.
    pub glance: Option<Glance>,
    pub glances: usize,
    pub flag_late: bool,
    /// What Windows answers when it is asked before a move, and how often it was asked.
    pub capability: Support,
    pub capability_asked: usize,
    /// The owner of the record runs until this time on the fake clock; `None`: he is gone.
    pub owner_dies_at: Option<Duration>,
    /// Answers about the owner that come before the clock is looked at.
    pub owner_answers: VecDeque<bool>,
    base: Instant,
}

/// The shared handle the engine owns while the test keeps a clone.
#[derive(Clone)]
pub(crate) struct Fake(pub Rc<RefCell<World>>);

fn off_live() -> Live {
    Live {
        ts: TsWord::Off,
        devices: None,
        fwd: Fwd {
            tunnel: Some(false),
            uplink: Some(false),
            hotspot: None,
        },
        ids: AdapterIds {
            tunnel: Some(7),
            uplink: Some(3),
            hotspot: None,
            tunnel_guid: Some(TUNNEL),
            uplink_guid: Some(CABLE),
            hotspot_guid: None,
        },
        overlap: false,
        hs_in_range: Some(true),
    }
}

impl Fake {
    /// A connected VPN, a hotspot that is off and an uplink that shares nothing.
    pub(crate) fn new() -> Self {
        let mut core = CoreWatch::new();
        core.started(1);
        Self(Rc::new(RefCell::new(World {
            vpn: connected(),
            live: off_live(),
            calls: Vec::new(),
            trace: Vec::new(),
            lines: Vec::new(),
            log: false,
            stored: None,
            to_load: None,
            unreadable_loads: 0,
            fail_save: Vec::new(),
            clear_ok: true,
            elapsed: Duration::ZERO,
            runs: None,
            due: Vec::new(),
            starts: VecDeque::new(),
            stops: VecDeque::new(),
            priors: VecDeque::new(),
            follows: false,
            points: VecDeque::new(),
            other_sharing: false,
            passes: VecDeque::new(),
            only_load: false,
            real_stop_delay: Duration::ZERO,
            real_load_delay: Duration::ZERO,
            on_disk: None,
            totals: Sums::default(),
            tunnel_gone: false,
            prior_profile_after: None,
            tunnel_profile_after: Duration::ZERO,
            prior_adapter: Some(true),
            started_over: None,
            unlisted: None,
            on_call: None,
            core,
            core_pid: 1,
            signal: false,
            signal_refused: false,
            answer: None,
            core_due: Vec::new(),
            guard_log: Vec::new(),
            keeps_armed: false,
            on_pause: None,
            vpn_after_live: None,
            glance: Some(plain_glance()),
            glances: 0,
            flag_late: false,
            capability: Support::Supported,
            capability_asked: 0,
            owner_dies_at: None,
            owner_answers: VecDeque::new(),
            base: Instant::now(),
        })))
    }

    /// The hotspot is on and shares the cable.
    pub(crate) fn hotspot_on_over_the_cable(&self) {
        let mut world = self.0.borrow_mut();
        world.live.ts = TsWord::On;
        world.live.fwd = Fwd {
            tunnel: Some(false),
            uplink: Some(true),
            hotspot: world.its_own_flag(),
        };
    }

    /// Windows gives a hotspot that stays on another source when it is asked.
    pub(crate) fn follows_in_place(&self) {
        self.0.borrow_mut().follows = true;
    }

    pub(crate) fn queue_point(&self, step: Step) {
        self.0.borrow_mut().points.push_back(step);
    }

    pub(crate) fn queue_pass(&self, outcome: OpOutcome) {
        self.0.borrow_mut().passes.push_back(outcome);
    }

    /// The flags as the last reading would show them.
    pub(crate) fn fwd(&self) -> Fwd {
        self.0.borrow().live.fwd
    }

    pub(crate) fn stored(&self) -> Option<Record> {
        self.0.borrow().stored.clone()
    }

    /// Windows lets the devices of a hotspot go on, or holds them, without a call of the app.
    pub(crate) fn set_hotspot_flag(&self, on: bool) {
        self.0.borrow_mut().live.fwd.hotspot = Some(on);
    }

    pub(crate) fn set_vpn(&self, vpn: VpnFacts) {
        self.0.borrow_mut().vpn = vpn;
    }

    pub(crate) fn set_live(&self, ts: TsWord, tunnel: Option<bool>, uplink: Option<bool>) {
        let mut world = self.0.borrow_mut();
        world.live.ts = ts;
        world.live.fwd.tunnel = tunnel;
        world.live.fwd.uplink = uplink;
    }

    /// Windows or the user turns the hotspot off, without a call of the app.
    pub(crate) fn turn_hotspot_off_outside(&self) {
        let mut world = self.0.borrow_mut();
        world.live.ts = TsWord::Off;
        world.live.fwd.tunnel = Some(false);
        world.live.fwd.uplink = Some(false);
        if let Some(glance) = &mut world.glance {
            glance.hotspot_forwards = false;
        }
    }

    /// The user switches the hotspot off in Windows, which needs `takes` for that.
    pub(crate) fn user_switches_off(&self, takes: Duration) {
        let mut world = self.0.borrow_mut();
        world.live.ts = TsWord::Trans;
        world.goes_off_in(takes);
    }

    /// The counters grow by `by`, as they do between two ticks.
    pub(crate) fn grow(&self, by: Sums) {
        self.0.borrow_mut().totals.add(by);
    }

    pub(crate) fn slow_stop(&self, takes: Duration) {
        self.0.borrow_mut().real_stop_delay = takes;
    }

    pub(crate) fn slow_load(&self, takes: Duration) {
        self.0.borrow_mut().real_load_delay = takes;
    }

    /// The flag follows the record file: set while one is stored.
    pub(crate) fn mirror_record(&self, flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.0.borrow_mut().on_disk = Some(flag);
    }

    /// The profile of the earlier connection is away for `d` from now, its adapter is there.
    pub(crate) fn prior_profile_back_in(&self, d: Duration) {
        let mut world = self.0.borrow_mut();
        world.prior_profile_after = Some(world.elapsed + d);
    }

    /// Windows does not list the connection of the tunnel for `d` from now.
    pub(crate) fn tunnel_profile_in(&self, d: Duration) {
        let mut world = self.0.borrow_mut();
        world.tunnel_profile_after = world.elapsed + d;
    }

    /// The adapter of the earlier connection is not in the list any more.
    pub(crate) fn prior_adapter_gone(&self) {
        self.offline();
        self.0.borrow_mut().prior_adapter = Some(false);
    }

    /// The cable is unplugged, or its router is off: this computer has no connection.
    pub(crate) fn offline(&self) {
        let mut world = self.0.borrow_mut();
        world.prior_profile_after = Some(NEVER);
        world.live.ids.uplink = None;
        world.live.ids.uplink_guid = None;
    }

    /// The cable works again.
    pub(crate) fn online(&self) {
        let mut world = self.0.borrow_mut();
        world.prior_adapter = Some(true);
        world.prior_profile_after = None;
        world.live.ids.uplink = Some(3);
        world.live.ids.uplink_guid = Some(CABLE);
    }

    /// The computer left its cable and goes on over another connection.
    pub(crate) fn on_the_radio(&self) {
        self.offline();
        let mut world = self.0.borrow_mut();
        world.live.ids.uplink = Some(4);
        world.live.ids.uplink_guid = Some(RADIO);
    }

    pub(crate) fn tunnel_gone(&self, gone: bool) {
        self.0.borrow_mut().tunnel_gone = gone;
    }

    /// For a worker on a thread of its own: its waits are real, so the clock has to run too.
    pub(crate) fn clock_runs(&self) {
        self.0.borrow_mut().runs = Some((Instant::now(), 20));
    }

    /// Time passes without a call: a tick that came late.
    pub(crate) fn advance(&self, by: Duration) {
        self.0.borrow_mut().elapsed += by;
    }

    pub(crate) fn queue_start(&self, step: Step) {
        self.0.borrow_mut().starts.push_back(step);
    }

    pub(crate) fn queue_stop(&self, step: Step) {
        self.0.borrow_mut().stops.push_back(step);
    }

    pub(crate) fn queue_prior(&self, step: Step) {
        self.0.borrow_mut().priors.push_back(step);
    }

    /// The owner of the record runs for `d` from now.
    pub(crate) fn owner_ends_in(&self, d: Duration) {
        let mut world = self.0.borrow_mut();
        world.owner_dies_at = Some(world.elapsed + d);
    }

    pub(crate) fn load_next(&self, loaded: Loaded) {
        self.0.borrow_mut().to_load = Some(loaded);
    }

    pub(crate) fn calls(&self) -> Vec<String> {
        self.0.borrow().calls.clone()
    }

    pub(crate) fn count(&self, call: &str) -> usize {
        self.0.borrow().calls.iter().filter(|c| *c == call).count()
    }

    pub(crate) fn stored_stage(&self) -> Option<Stage> {
        self.0.borrow().stored.as_ref().map(Record::stage)
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        self.0.borrow().lines.clone()
    }

    /// The running core installed its Kill Switch block and arms the guard when asked.
    pub(crate) fn kill_switch_on(&self) {
        let mut world = self.0.borrow_mut();
        let pid = world.core_pid;
        world.core.line(KILL_SWITCH_BLOCK_MARKER, pid);
        world.answer = Some((CORE_DELAY, ARMED));
    }

    pub(crate) fn core_answers(&self, after: Duration, line: &'static str) {
        self.0.borrow_mut().answer = Some((after, line));
    }

    pub(crate) fn core_silent(&self) {
        self.0.borrow_mut().answer = None;
    }

    /// The running core writes a line now.
    pub(crate) fn core_says(&self, line: &str) {
        let mut world = self.0.borrow_mut();
        let pid = world.core_pid;
        world.core.line(line, pid);
    }

    pub(crate) fn core_ends(&self) {
        self.0.borrow_mut().core_ends();
    }

    /// The tunnel adapter is not in the list any more; the others are. A hotspot of its user stays on
    /// without it, and its flag is gone too.
    pub(crate) fn tunnel_adapter_gone(&self) {
        let mut world = self.0.borrow_mut();
        world.live.ids.tunnel = None;
        world.live.ids.tunnel_guid = None;
        if world.follows {
            world.live.fwd.tunnel = None;
        }
    }

    /// Another core takes over, as after a reconnect. It has an adapter of its own and arms itself
    /// from a set signal.
    pub(crate) fn new_core(&self, block: bool) {
        let mut world = self.0.borrow_mut();
        world.live.ids.tunnel = Some(7);
        world.live.ids.tunnel_guid = Some(TUNNEL);
        if world.follows {
            world.live.fwd.tunnel = Some(false);
        }
        world.core_pid += 1;
        let pid = world.core_pid;
        world.core.started(pid);
        world.core_due.clear();
        if block {
            world.core.line(KILL_SWITCH_BLOCK_MARKER, pid);
        }
        if world.signal {
            world.schedule_answer();
        }
    }

    pub(crate) fn signal(&self) -> bool {
        self.0.borrow().signal
    }

    pub(crate) fn hotspot(&self) -> TsWord {
        self.0.borrow().live.ts
    }
}

impl World {
    /// The flag of the adapter of a hotspot that was just turned on. Worlds that know no change of the
    /// source leave it out.
    fn its_own_flag(&self) -> Option<bool> {
        self.follows.then_some(true)
    }

    /// The hotspot is on its way off, and is off after `takes`.
    pub(crate) fn goes_off_in(&mut self, takes: Duration) {
        let nothing = Fwd {
            tunnel: Some(false),
            uplink: Some(false),
            hotspot: None,
        };
        let at = self.elapsed + takes;
        self.due.push((at, Some(TsWord::Off), Some(nothing)));
    }

    fn mirror(&self, on_disk: bool) {
        if let Some(flag) = &self.on_disk {
            flag.store(on_disk, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn note(&mut self, what: &str) {
        let at = self.elapsed;
        self.trace.push((at, what.to_string()));
        // The app's own VPN state is no read of Windows.
        assert!(
            !self.only_load || matches!(what, "load" | "vpn" | "watch:on" | "watch:off"),
            "{what} was called in a world that may only load"
        );
    }

    pub(crate) fn core_ends(&mut self) {
        let pid = self.core_pid;
        self.core.ended(pid);
        self.core_due.clear();
    }

    fn schedule_answer(&mut self) {
        if let Some((after, line)) = self.answer {
            self.core_due.push((self.elapsed + after, line));
        }
    }

    fn core_writes(&mut self) {
        let now = self.elapsed;
        let mut at = 0;
        while at < self.core_due.len() {
            if self.core_due[at].0 <= now {
                let (_, line) = self.core_due.remove(at);
                let pid = self.core_pid;
                self.core.line(line, pid);
                self.guard_log.push(line);
            } else {
                at += 1;
            }
        }
    }

    fn call(&mut self, what: &str) {
        self.note(what);
        self.calls.push(what.to_string());
    }

    /// A Windows operation: the record must be on disk, the hook runs, the clock moves by the time
    /// the call took and the new state is scheduled.
    fn operate(&mut self, what: &str, which: u8) -> OpOutcome {
        self.call(what);
        assert!(
            self.stored.is_some(),
            "{what}: Windows was touched without a record on disk"
        );
        if let Some(mut hook) = self.on_call.take() {
            hook(self, what);
            self.on_call = Some(hook);
        }
        let its_own = self.its_own_flag();
        let tunnel_flag = self.live.ids.tunnel.map(|_| false);
        let queue = match which {
            0 => &mut self.stops,
            1 => &mut self.starts,
            2 => &mut self.priors,
            _ => &mut self.points,
        };
        let step = queue.pop_front().unwrap_or_else(|| Step::at_once(ok(10)));
        self.elapsed += Duration::from_millis(u64::from(step.outcome.ms));
        if let Some(after) = step.after {
            let (ts, fwd) = match which {
                0 => (
                    TsWord::Off,
                    Fwd {
                        tunnel: Some(false),
                        uplink: Some(false),
                        hotspot: None,
                    },
                ),
                1 | 3 => (
                    TsWord::On,
                    Fwd {
                        tunnel: Some(true),
                        uplink: Some(false),
                        hotspot: its_own,
                    },
                ),
                2 => (
                    TsWord::On,
                    Fwd {
                        tunnel: Some(false),
                        uplink: Some(true),
                        hotspot: its_own,
                    },
                ),
                _ => (
                    TsWord::On,
                    Fwd {
                        tunnel: tunnel_flag,
                        uplink: Some(true),
                        hotspot: its_own,
                    },
                ),
            };
            let at = self.elapsed + after;
            let ts = step.then.unwrap_or(ts);
            if step.flags_lag.is_zero() {
                self.due.push((at, Some(ts), Some(fwd)));
            } else {
                self.due.push((at, Some(ts), None));
                self.due.push((at + step.flags_lag, None, Some(fwd)));
            }
        }
        step.outcome
    }

    fn arrive(&mut self) {
        let now = self.elapsed;
        let mut at = 0;
        while at < self.due.len() {
            if self.due[at].0 <= now {
                let (_, ts, fwd) = self.due.remove(at);
                if let Some(ts) = ts {
                    self.live.ts = ts;
                }
                if let Some(fwd) = fwd {
                    self.live.fwd = fwd;
                }
            } else {
                at += 1;
            }
        }
    }
}

impl Ports for Fake {
    fn vpn(&mut self) -> VpnFacts {
        let mut world = self.0.borrow_mut();
        world.note("vpn");
        world.vpn
    }

    fn start_tunnel(&mut self) -> OpOutcome {
        let mut world = self.0.borrow_mut();
        world.core_writes();
        let facts = world.core.facts();
        assert!(facts.core, "start:tunnel without a core");
        assert!(
            !facts.block || facts.word == GuardWord::Armed,
            "start:tunnel with a Kill Switch block and no armed guard: {facts:?}"
        );
        // Without its adapter or its connection Windows is not asked.
        if world.live.ids.tunnel.is_none() || world.elapsed < world.tunnel_profile_after {
            world.note("start:tunnel?");
            return not_started();
        }
        world.operate("start:tunnel", 1)
    }

    fn line(&mut self, text: &str) {
        let mut world = self.0.borrow_mut();
        world.note("line");
        world.lines.push(text.to_string());
        if world.log {
            super::live::write_line(text);
        }
    }

    fn live(&mut self) -> Live {
        let mut world = self.0.borrow_mut();
        world.note("live");
        world.arrive();
        if let Some(vpn) = world.vpn_after_live.take() {
            world.vpn = vpn;
        }
        world.live
    }

    fn stop(&mut self) -> OpOutcome {
        let takes = self.0.borrow().real_stop_delay;
        std::thread::sleep(takes);
        self.0.borrow_mut().operate("stop", 0)
    }

    fn start_prior(&mut self, adapter: u128) -> OpOutcome {
        let mut world = self.0.borrow_mut();
        assert!(
            adapter == CABLE || world.live.ids.uplink_guid == Some(adapter),
            "the ordinary connection is the one recorded or the one of now"
        );
        let runs = decide(Phase::Waiting, &world.vpn, Duration::ZERO) != Decision::End;
        assert!(
            !world.signal || runs,
            "start:prior behind a guard and without a VPN: the ordinary connection would be filtered"
        );
        // No profile now: Windows was not asked, so this is no call that changes anything.
        let away = adapter == CABLE
            && world
                .prior_profile_after
                .is_some_and(|back| world.elapsed < back);
        if away || world.unlisted == Some(adapter) {
            world.note("start:prior?");
            return not_started();
        }
        world.started_over = Some(adapter);
        world.operate("start:prior", 2)
    }

    fn can_point(&mut self) -> bool {
        self.0.borrow().follows
    }

    /// Like the real one: without its adapters, or without a sharing of this hotspot, Windows is not asked.
    fn point(&mut self, at: Source) -> Option<Pointed> {
        let mut world = self.0.borrow_mut();
        if !world.follows {
            return None;
        }
        world.core_writes();
        world.arrive();
        let (what, which, there) = match at {
            Source::Tunnel => {
                let facts = world.core.facts();
                assert!(facts.core, "point:tunnel without a core");
                assert!(
                    !facts.block || facts.word == GuardWord::Armed,
                    "point:tunnel with a Kill Switch block and no armed guard: {facts:?}"
                );
                ("point:tunnel", 3, world.live.ids.tunnel.is_some())
            }
            Source::Ordinary(adapter) => {
                assert!(
                    adapter == CABLE || world.live.ids.uplink_guid == Some(adapter),
                    "the ordinary connection is the one recorded or the one of now"
                );
                let there = adapter != CABLE || world.prior_adapter == Some(true);
                ("point:ordinary", 4, there)
            }
        };
        let end_of = |fwd: &Fwd| match (fwd.tunnel, fwd.uplink) {
            (Some(true), _) => End::Tunnel,
            (_, Some(true)) => End::Uplink,
            _ => End::Other,
        };
        // A state that cannot be read says nothing about the sharing.
        let before = if matches!(world.live.ts, TsWord::Off | TsWord::Trans) {
            (End::None, End::None)
        } else if world.other_sharing {
            (End::Uplink, End::Other)
        } else {
            (end_of(&world.live.fwd), End::Hotspot)
        };
        if !there || before.1 != End::Hotspot {
            world.note(&format!("{what}?"));
            return Some(Pointed {
                outcome: not_started(),
                before,
                after: before,
            });
        }
        let outcome = world.operate(what, which);
        Some(Pointed {
            outcome,
            before,
            after: before,
        })
    }

    fn pass(&mut self, on: bool) -> OpOutcome {
        let mut world = self.0.borrow_mut();
        world.arrive();
        world.call(if on { "pass:on" } else { "pass:off" });
        assert!(
            world.stored.is_some(),
            "the devices were held without a record on disk"
        );
        let outcome = world.passes.pop_front().unwrap_or_else(|| ok(1));
        if world.live.ts == TsWord::Off {
            return not_started();
        }
        if outcome.word() == "ok" {
            world.live.fwd.hotspot = Some(on);
        }
        outcome
    }

    fn adapter_exists(&mut self, guid: u128) -> Option<bool> {
        let mut world = self.0.borrow_mut();
        world.note("adapters");
        assert_eq!(guid, CABLE, "the adapter asked about is the recorded one");
        world.prior_adapter
    }

    fn octets(&mut self, _ids: &AdapterIds) -> Readings {
        let mut world = self.0.borrow_mut();
        world.note("octets");
        let totals = world.totals;
        let counters = |index: u32, input: u64, output: u64| {
            Some(Octets {
                index,
                input,
                output,
            })
        };
        Readings {
            hotspot: counters(9, totals.hs_in, totals.hs_out),
            tunnel: if world.tunnel_gone {
                None
            } else {
                counters(7, totals.tun_in, totals.tun_out)
            },
            uplink: counters(3, totals.up_in, totals.up_out),
        }
    }

    fn load(&mut self) -> Loaded {
        let takes = self.0.borrow().real_load_delay;
        std::thread::sleep(takes);
        let mut world = self.0.borrow_mut();
        world.call("load");
        if world.unreadable_loads > 0 {
            world.unreadable_loads -= 1;
            return Loaded::Unreadable;
        }
        let loaded = world.to_load.take().unwrap_or(Loaded::None);
        if let Loaded::Ours(record) = &loaded {
            world.stored = Some(record.clone());
            world.mirror(true);
        }
        loaded
    }

    fn save(&mut self, record: &Record) -> bool {
        let mut world = self.0.borrow_mut();
        let name = match record.stage() {
            Stage::Intended => "save:intended",
            Stage::Applied => "save:applied",
            Stage::Restoring => "save:restoring",
        };
        world.call(name);
        if world.fail_save.contains(&record.stage()) {
            return false;
        }
        world.stored = Some(record.clone());
        world.mirror(true);
        true
    }

    fn clear(&mut self) -> bool {
        let mut world = self.0.borrow_mut();
        world.call("clear");
        if world.clear_ok {
            world.stored = None;
            world.mirror(false);
        }
        world.clear_ok
    }

    fn pause(&mut self, wait: Duration) {
        let mut world = self.0.borrow_mut();
        world.note("pause");
        world.elapsed += wait;
        if let Some(mut hook) = world.on_pause.take() {
            hook(&mut world);
            world.on_pause = Some(hook);
        }
    }

    fn now(&self) -> Instant {
        let mut world = self.0.borrow_mut();
        if let Some((looked, times)) = world.runs {
            let now = Instant::now();
            world.elapsed += (now - looked) * times;
            world.runs = Some((now, times));
        }
        world.base + world.elapsed
    }

    fn guard(&mut self) -> GuardFacts {
        let mut world = self.0.borrow_mut();
        world.core_writes();
        world.core.facts()
    }

    fn glance(&mut self) -> Option<Glance> {
        let mut world = self.0.borrow_mut();
        world.glances += 1;
        world.arrive();
        let forwards = world.live.ts == TsWord::On && !world.flag_late;
        world.glance.map(|glance| Glance {
            hotspot_forwards: glance.hotspot_forwards || forwards,
            ..glance
        })
    }

    fn capability(&mut self) -> Option<Support> {
        let mut world = self.0.borrow_mut();
        assert!(!world.only_load, "Windows was asked in an idle world");
        world.capability_asked += 1;
        (world.elapsed >= world.tunnel_profile_after).then_some(world.capability)
    }

    fn owner_alive(&mut self, _pid: u32, _started: u64) -> bool {
        let mut world = self.0.borrow_mut();
        world.note("owner");
        let clock = world.owner_dies_at.is_some_and(|at| world.elapsed < at);
        world.owner_answers.pop_front().unwrap_or(clock)
    }

    fn watch(&mut self, on: bool) {
        self.0
            .borrow_mut()
            .note(if on { "watch:on" } else { "watch:off" });
    }

    fn notice(&mut self, notice: Notice) {
        self.0
            .borrow_mut()
            .note(&format!("notice:{}", notice.word()));
    }

    fn notice_gone(&mut self) {
        self.0.borrow_mut().note("notice:gone");
    }

    fn set_guard(&mut self, wanted: bool) -> bool {
        let mut world = self.0.borrow_mut();
        if world.signal_refused {
            return false;
        }
        world.core_writes();
        let changed = world.signal != wanted;
        world.signal = wanted;
        if wanted {
            world.core.reset_word();
        }
        if !changed {
            return true;
        }
        world.core_due.clear();
        world.guard_log.push(if wanted { "set" } else { "cleared" });
        if wanted {
            world.schedule_answer();
        } else if world.core.facts().word == GuardWord::Armed && !world.keeps_armed {
            let at = world.elapsed + CORE_DELAY;
            world.core_due.push((at, RELEASED));
        }
        true
    }
}
