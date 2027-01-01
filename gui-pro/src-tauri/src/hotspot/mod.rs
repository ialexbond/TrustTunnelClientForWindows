//! Sharing the VPN over the Windows Mobile Hotspot (Phase 41).
//!
//! The user turns on the ordinary hotspot of Windows. While the VPN runs and the setting is on, the
//! worker moves it to the VPN by itself, and gives it the ordinary connection back when the VPN ends,
//! the setting goes off or the app closes (D-36). A hotspot that its user turned off stays off.
//!
//! The worker starts in every build and then waits. A user without a hotspot pays for one idle thread,
//! one look at the name of the record file and, while the VPN runs, a few reads of the adapter list and
//! of one registry value at every connection and after a change of an adapter. The Mobile Hotspot
//! itself is asked for a record and when an adapter forwards.
//!
//! One thread (`hotspot-share`) does everything that touches Windows, one message at a time, so
//! neither the window nor the VPN waits for a call of Windows. The thread talks to the world through
//! `engine::Ports`; the tests give it a fake world.
//!
//! The hotspot stays on while that happens: only the connection sharing behind it gets another source
//! (`sharing.rs`, D-37). A restart takes the Wi-Fi away, and a phone that comes back within seconds is
//! often left without internet. The restart is the way where Windows does not follow.
//!
//! No hotspot may go on with the tunnel of a core that is gone. So whoever stops a core says so first
//! (`core_goes`) and waits a moment: the worker takes the sharing off the tunnel and holds the devices,
//! and gives them the tunnel of the next core. A hotspot that was started through the tunnel is turned
//! off for that time, because Windows would do it by itself within seconds.

mod adapters;
mod codes;
mod control;
mod engine;
pub(crate) mod guard;
#[cfg(test)]
mod guards;
mod lines;
mod live;
mod machine;
mod observer;
mod record;
mod service;
mod sharing;
#[cfg(test)]
mod testkit;
mod verify;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

use engine::Phase;

/// Whether this release offers the sharing at all (D-04). `false` closes the move itself, not only
/// its setting.
pub(crate) const SHARING_OFFERED: bool = true;

/// The event that carries the state to the window.
pub(crate) const SHARING_EVENT: &str = "hotspot-sharing";

/// Whether this PC can share (D-07). Closed words for the window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Support {
    Unknown,
    Supported,
    NoAdapter,
    Policy,
    Unsupported,
}

impl Support {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Support::Unknown => "unknown",
            Support::Supported => "supported",
            Support::NoAdapter => "no_adapter",
            Support::Policy => "policy",
            Support::Unsupported => "unsupported",
        }
    }

    /// What Windows answered right before a move (`TetheringCapability`). `None`: no answer.
    /// A refusal is remembered until the app restarts, so only a number with a known lasting cause
    /// is one. "Unknown cause" (6) and any other number leave the answer to the start itself.
    pub(crate) fn of_capability(answer: Option<i32>) -> Self {
        match answer {
            Some(0) => Support::Supported,
            Some(1) => Support::Policy,
            Some(2) => Support::NoAdapter,
            Some(3 | 4 | 5 | 7) => Support::Unsupported,
            _ => Support::Unknown,
        }
    }
}

/// What the worker is asked to do. Nothing in a message carries data from outside.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Msg {
    /// The user switched the setting: `Shared::is_wanted` says which way.
    Setting,
    /// An event of the VPN: look at the state now instead of at the next tick.
    Wake,
    /// The app is closing: give the hotspot back (D-21).
    Exit,
    /// The core is about to be stopped: the hotspot must not share its tunnel any more.
    Park,
    /// The settings do not know whether this PC can share, or show a refusal that may be over: look
    /// at the adapters again.
    Glance,
    /// An adapter changed: the hotspot may have been turned on or off in Windows.
    Look,
}

/// Why the hotspot was not moved or why sharing ended: the words of the log.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Reason {
    /// The VPN is not connected (or held, or switching).
    Vpn,
    /// Windows already shares another connection.
    Foreign,
    /// Windows did not accept the start.
    Refused,
    /// Windows sees no internet in the tunnel yet.
    Limited,
    /// Wi-Fi of the computer is off.
    Wifi,
    /// Windows did not answer in time, or its state could not be read.
    Timeout,
    /// The restore record could not be written.
    Record,
    /// Windows or the user turned the hotspot off.
    Windows,
    /// The VPN ended: «Отключить», an error or a session that was given up.
    VpnEnded,
    /// The startup sweep gave the hotspot back.
    Restored,
    /// The startup sweep found a hotspot the user had moved and left it.
    Left,
    /// The devices' traffic goes over the cable, past the tunnel.
    Cable,
    /// The tunnel takes a flood and nothing leaves over the uplink.
    Runaway,
    /// The connection the hotspot shared before is gone: the hotspot stays off.
    PriorGone,
    /// The hotspot is off by the app's hand, or by nobody knows whose, and is not turned on again.
    StaysOff,
    /// Windows lists no connection of the VPN: it was never asked to start.
    NoProfile,
    /// Kill Switch runs and the core did not confirm that it holds the devices' packets back.
    Guard,
    /// The computer's own network uses the addresses of the hotspot.
    SubnetOverlap,
    /// The hotspot adapter has other addresses than the guard lets names through for.
    SubnetChanged,
}

impl Reason {
    /// Every reason, for the tests.
    #[cfg(test)]
    const ALL: [Reason; 19] = [
        Reason::Vpn,
        Reason::Foreign,
        Reason::Refused,
        Reason::Limited,
        Reason::Wifi,
        Reason::Timeout,
        Reason::Record,
        Reason::Windows,
        Reason::VpnEnded,
        Reason::Restored,
        Reason::Left,
        Reason::Cable,
        Reason::Runaway,
        Reason::PriorGone,
        Reason::StaysOff,
        Reason::NoProfile,
        Reason::Guard,
        Reason::SubnetOverlap,
        Reason::SubnetChanged,
    ];

    pub(crate) fn word(self) -> &'static str {
        match self {
            Reason::Vpn => "vpn",
            Reason::Foreign => "foreign",
            Reason::Refused => "refused",
            Reason::Limited => "limited",
            Reason::Wifi => "wifi",
            Reason::Timeout => "timeout",
            Reason::Record => "record",
            Reason::Windows => "windows",
            Reason::VpnEnded => "vpn_ended",
            Reason::Restored => "restored",
            Reason::Left => "left",
            Reason::Cable => "cable",
            Reason::Runaway => "runaway",
            Reason::PriorGone => "prior_gone",
            Reason::StaysOff => "stays_off",
            Reason::NoProfile => "noprofile",
            Reason::Guard => "guard",
            Reason::SubnetOverlap => "subnet_overlap",
            Reason::SubnetChanged => "subnet_changed",
        }
    }
}

/// What the desktop says about a hotspot that could not be moved to the VPN or given back. One plate
/// each, without a button (D-36).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Notice {
    /// Its devices reach the internet past the VPN.
    Direct,
    /// Kill Switch holds its devices back: they have no internet.
    Blocked,
    /// Another sharing of Windows or the network of the computer is in the way: turning the hotspot off
    /// and on would not help.
    Hindered,
    /// Windows cannot share the VPN on this computer: the devices go past it.
    Unable,
    /// The app turned it off for a move and could not turn it on again.
    Off,
}

impl Notice {
    /// For the tests: the word their trace has.
    #[cfg(test)]
    pub(crate) fn word(self) -> &'static str {
        match self {
            Notice::Direct => "direct",
            Notice::Blocked => "blocked",
            Notice::Hindered => "hindered",
            Notice::Unable => "unable",
            Notice::Off => "off",
        }
    }
}

/// What the settings say under the switch. Closed words for the window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Trouble {
    /// Windows shares another connection over the hotspot.
    Foreign,
    /// The computer's own network uses the addresses of the hotspot.
    Overlap,
    /// The hotspot was not moved to the VPN for any other reason.
    Failed,
    /// It could not be given back, or Windows does not answer.
    Stuck,
    /// The app turned it off and could not turn it on again.
    Off,
}

impl Trouble {
    /// Every word, for the test that each one has its texts.
    #[cfg(test)]
    const ALL: [Trouble; 5] = [
        Trouble::Foreign,
        Trouble::Overlap,
        Trouble::Failed,
        Trouble::Stuck,
        Trouble::Off,
    ];

    pub(crate) fn word(self) -> &'static str {
        match self {
            Trouble::Foreign => "foreign",
            Trouble::Overlap => "overlap",
            Trouble::Failed => "failed",
            Trouble::Stuck => "stuck",
            Trouble::Off => "off",
        }
    }
}

/// What the worker tells the other threads about itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ViewData {
    pub phase: Phase,
    pub reason: Option<Reason>,
    pub support: Support,
}

impl ViewData {
    pub(crate) const fn off() -> Self {
        Self {
            phase: Phase::Off,
            reason: None,
            support: Support::Unknown,
        }
    }

    /// A reason is worth a word only while the hotspot is without the VPN that it was to have, or off by
    /// the app's hand. The others say how a sharing ended.
    fn trouble(self) -> Option<Trouble> {
        match (self.phase, self.reason) {
            (Phase::Stuck, _) => Some(Trouble::Stuck),
            (Phase::Off, Some(Reason::PriorGone | Reason::StaysOff)) => Some(Trouble::Off),
            (Phase::Waiting, Some(Reason::Foreign)) => Some(Trouble::Foreign),
            (Phase::Waiting, Some(Reason::SubnetOverlap)) => Some(Trouble::Overlap),
            (Phase::Waiting, Some(_)) => Some(Trouble::Failed),
            _ => None,
        }
    }
}

/// The only thing the window gets: closed words (D-22).
#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
pub struct ShareView {
    pub support: &'static str,
    pub trouble: Option<&'static str>,
}

impl ShareView {
    fn of(data: ViewData) -> Self {
        Self {
            support: data.support.word(),
            trouble: data.trouble().map(Trouble::word),
        }
    }
}

/// How long a move may take before the window shows `stuck`: a Windows call that hangs must be
/// visible. Above the sum of the waits of a move (guard 3, a clear state 5, stop 10 + 10, start
/// 15 + 15, flags 5, range 5 = 68 s), so a slow one is never shown as a failed return. The record
/// is on disk.
const START_BUSY_LIMIT: Duration = Duration::from_secs(90);
/// The same for an end. Above the sum of the waits of a restore (read 15, the extra stop 10 + 10,
/// the stop 10 + 10, its flags 3, the prior start 15 + 15, flags 5 = 93 s). The next start finishes
/// what is left.
const END_BUSY_LIMIT: Duration = Duration::from_secs(150);

/// How long a busy phase may last before it reads as `stuck`.
fn busy_limit(phase: Phase) -> Option<Duration> {
    match phase {
        Phase::Starting => Some(START_BUSY_LIMIT),
        Phase::Ending => Some(END_BUSY_LIMIT),
        _ => None,
    }
}

/// A running sharing whose worker has not beaten for this long reads as `stuck`: the worker reads
/// Windows synchronously on every tick, and a read that hangs leaves nobody looking.
const BEAT_STUCK: Duration = Duration::from_secs(60);
/// A window that did not look for this long knows nothing about the silence before.
const LOOK_STALE: Duration = Duration::from_secs(10);

struct Inner {
    data: ViewData,
    /// When the phase became `starting` or `ending`.
    busy_since: Option<Instant>,
    /// The last sign of life of the worker: a tick, a message, a pass of a wait.
    beat: Instant,
    /// The last look of the window.
    last_look: Instant,
}

/// What the app's exit needs to know across threads.
#[derive(Default)]
struct Gate {
    /// The app has begun to close, whether or not there was anything to give back. From then on no
    /// hotspot is moved: nothing would give back what that changed.
    exiting: bool,
    /// When the exit queued its message.
    exit_asked: Option<Instant>,
    /// The worker has handled it.
    exit_done: bool,
}

/// How long after its beginning the app's exit still waits for the restore: two more than a stop may
/// take, so the exit never cuts a stop short, and the wait of the core's stop is a part of it. It
/// returns as soon as the worker is done.
const EXIT_LIMIT: Duration = Duration::from_secs(12);
/// How long the start of the app waits for the sweep of a record left by an earlier run, so it runs
/// before the window can connect. The sweep itself keeps its own limits on its own thread.
const SWEEP_WAIT: Duration = Duration::from_secs(8);

/// How long the stop of a core waits for the hotspot to let go of the tunnel: as long as the stop of
/// the hotspot may take. The runs showed 1.5 s, and once 6.5 s.
pub(crate) const TUNNEL_LIMIT: Duration = engine::STOP_LIMIT;

/// The tunnel, as the two threads see it that must not cross here: the worker that starts and stops
/// the hotspot, and whoever stops the core.
#[derive(Default)]
struct Tunnel {
    /// The hotspot was started through it, and has not been seen off since.
    shared: bool,
    /// So many stops of a core are under way.
    going: u32,
}

/// Tells the window that the state changed.
type Teller = Box<dyn Fn(&Shared) + Send + Sync>;

/// What the worker and the other threads share. The lock is never held while a port is called, so
/// nobody waits for Windows.
pub(crate) struct Shared {
    sender: Mutex<mpsc::Sender<Msg>>,
    view: Mutex<Inner>,
    changed: Condvar,
    gate: Mutex<Gate>,
    gate_changed: Condvar,
    /// The setting: a hotspot of the user is to share the VPN.
    wanted: AtomicBool,
    /// Set by `start`.
    teller: OnceLock<Teller>,
    /// A `Glance` is queued: the window asks every few seconds, one look at a time is enough.
    glance_asked: AtomicBool,
    /// A `Look` is asked: other programs decide how often Windows calls back.
    look_asked: AtomicBool,
    /// The sweep waits for the process that wrote the record.
    owner_wait: AtomicBool,
    tunnel: Mutex<Tunnel>,
    tunnel_changed: Condvar,
}

impl Shared {
    /// The view starts as `ending`: the startup sweep runs first, and no hotspot is moved before it is
    /// done.
    pub(crate) fn new() -> (Arc<Self>, mpsc::Receiver<Msg>) {
        let (sender, receiver) = mpsc::channel();
        let shared = Arc::new(Self {
            sender: Mutex::new(sender),
            view: Mutex::new(Inner {
                data: ViewData {
                    phase: Phase::Ending,
                    ..ViewData::off()
                },
                busy_since: Some(Instant::now()),
                beat: Instant::now(),
                last_look: Instant::now(),
            }),
            changed: Condvar::new(),
            gate: Mutex::new(Gate::default()),
            gate_changed: Condvar::new(),
            wanted: AtomicBool::new(true),
            teller: OnceLock::new(),
            glance_asked: AtomicBool::new(false),
            look_asked: AtomicBool::new(false),
            owner_wait: AtomicBool::new(false),
            tunnel: Mutex::new(Tunnel::default()),
            tunnel_changed: Condvar::new(),
        });
        (shared, receiver)
    }

    fn tunnel(&self) -> MutexGuard<'_, Tunnel> {
        self.tunnel.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The worker is about to start the hotspot through the tunnel. False: the core of that tunnel is
    /// being stopped, so nothing may be started through it.
    pub(crate) fn take_tunnel(&self) -> bool {
        let mut tunnel = self.tunnel();
        if tunnel.going == 0 {
            tunnel.shared = true;
        }
        tunnel.going == 0
    }

    /// The hotspot is off or shares something else: the core may be stopped.
    pub(crate) fn free_tunnel(&self) {
        self.tunnel().shared = false;
        self.tunnel_changed.notify_all();
    }

    /// A core is being stopped now.
    pub(crate) fn core_is_going(&self) -> bool {
        self.tunnel().going > 0
    }

    /// Queues a message. A worker that has ended drops it: there is nobody to ask.
    fn send(&self, msg: Msg) {
        let sender = self.sender.lock().unwrap_or_else(|e| e.into_inner());
        let _ = sender.send(msg);
    }

    /// What the window sees at `now`: a start or an end that lasts too long reads as `stuck`.
    fn data_at(&self, now: Instant) -> ViewData {
        let mut inner = self.view.lock().unwrap_or_else(|e| e.into_inner());
        // A window that did not look for a while (the PC slept, or the section was closed) cannot
        // know how long the worker was silent: the silence is counted from this look, so one late
        // beat is forgiven and a sleep is not taken for a hang.
        if now.saturating_duration_since(inner.last_look) > LOOK_STALE {
            inner.beat = inner.beat.max(now);
        }
        inner.last_look = now;
        let mut data = inner.data;
        if matches!(
            data.phase,
            Phase::On | Phase::Gap | Phase::Held | Phase::Parked
        ) && now.saturating_duration_since(inner.beat) > BEAT_STUCK
        {
            data.phase = Phase::Stuck;
        }
        if let Some(limit) = busy_limit(data.phase) {
            if inner
                .busy_since
                .is_some_and(|since| now.saturating_duration_since(since) > limit)
            {
                data.phase = Phase::Stuck;
            }
        }
        data
    }

    /// The view as the worker left it. Unlike `data_at` it does not count as a look of the window.
    pub(crate) fn peek(&self) -> ViewData {
        self.view.lock().unwrap_or_else(|e| e.into_inner()).data
    }

    pub(crate) fn set_teller(&self, tell: Teller) {
        let _ = self.teller.set(tell);
    }

    /// Hands the state to the teller. Never called with a lock of `Shared` held.
    pub(crate) fn tell(&self) {
        if let Some(tell) = self.teller.get() {
            tell(self);
        }
    }

    /// Queues a `Glance` when the window's answer may be stale: the support is unknown, a refusal is
    /// shown that may be over, because somebody plugged in a Wi-Fi adapter, or a hotspot is said to be
    /// off that its user turned on beside no VPN, where nobody watches it.
    fn ask_for_a_glance(&self) {
        let data = self.peek();
        let stale = data.support != Support::Supported || data.trouble() == Some(Trouble::Off);
        if stale && !self.glance_asked.swap(true, Ordering::SeqCst) {
            self.send(Msg::Glance);
        }
    }

    /// The worker has the queued `Glance` in hand: the next one may be queued.
    pub(crate) fn glance_taken(&self) {
        self.glance_asked.store(false, Ordering::SeqCst);
    }

    /// An adapter changed: asks the worker for a look. One message is queued until the worker
    /// takes it, however often Windows calls back.
    pub(crate) fn ask_look(&self) {
        if !self.look_asked.swap(true, Ordering::AcqRel) {
            self.send(Msg::Look);
        }
    }

    /// The worker is taking the look: what changes from now on asks for the next one.
    pub(crate) fn take_look(&self) {
        self.look_asked.swap(false, Ordering::AcqRel);
    }

    /// The sweep waits for the writer of the record, or no longer does (D-31). Set before the
    /// publish that follows, so the start of the app is not left asleep.
    pub(crate) fn set_owner_wait(&self, waiting: bool) {
        self.owner_wait.store(waiting, Ordering::SeqCst);
    }

    fn waits_for_an_owner(&self) -> bool {
        self.owner_wait.load(Ordering::SeqCst)
    }

    /// The worker is alive: called on every tick, message and pass of a wait.
    pub(crate) fn beat(&self) {
        self.view.lock().unwrap_or_else(|e| e.into_inner()).beat = Instant::now();
    }

    /// The worker's one way to change what the window sees.
    pub(crate) fn publish(&self, data: ViewData) {
        self.publish_at(data, Instant::now());
    }

    /// `publish` at a given time, so a test can place a busy phase in the past. Each busy phase has
    /// a clock of its own: the end that follows a start does not inherit the start's time.
    fn publish_at(&self, data: ViewData, now: Instant) {
        {
            let mut inner = self.view.lock().unwrap_or_else(|e| e.into_inner());
            let same = inner.data.phase == data.phase;
            inner.busy_since = match (busy_limit(data.phase), same) {
                (Some(_), true) => inner.busy_since,
                (Some(_), false) => Some(now),
                (None, _) => None,
            };
            inner.data = data;
        }
        self.changed.notify_all();
        self.tell();
    }

    /// The setting as it was last stored.
    pub(crate) fn is_wanted(&self) -> bool {
        self.wanted.load(Ordering::SeqCst)
    }

    /// The setting was stored: the worker reads it at the message.
    fn want(&self, wanted: bool) {
        self.wanted.store(wanted, Ordering::SeqCst);
        self.send(Msg::Setting);
    }

    fn gate(&self) -> MutexGuard<'_, Gate> {
        self.gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The app is closing: queues the restore, unless there is nothing to give back (the phase is
    /// off, so no sharing and no record). True when it was queued.
    fn begin_exit(&self) -> bool {
        self.gate().exiting = true;
        if self.data_at(Instant::now()).phase == Phase::Off {
            return false;
        }
        {
            let mut gate = self.gate();
            if gate.exit_asked.is_some() {
                return false;
            }
            gate.exit_asked = Some(Instant::now());
        }
        self.send(Msg::Exit);
        true
    }

    /// Waits for the worker to finish what `begin_exit` queued, at most until `limit` after that.
    /// True when it did or when nothing was queued.
    fn finish_exit(&self, limit: Duration) -> bool {
        let gate = self.gate();
        let Some(asked) = gate.exit_asked else {
            return true;
        };
        let left = limit.saturating_sub(asked.elapsed());
        let (gate, _) = self
            .gate_changed
            .wait_timeout_while(gate, left, |gate| !gate.exit_done)
            .unwrap_or_else(|e| e.into_inner());
        gate.exit_done
    }

    /// The app has begun to close.
    pub(crate) fn is_exiting(&self) -> bool {
        self.gate().exiting
    }

    pub(crate) fn mark_exit_done(&self) {
        self.gate().exit_done = true;
        self.gate_changed.notify_all();
    }

    /// Blocks until the view satisfies `wanted`, at most `limit`. A condition variable, not a
    /// sleeping loop, so a test never waits for the clock.
    fn wait_for(&self, limit: Duration, wanted: impl Fn(&ViewData) -> bool) -> bool {
        let guard = self.view.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, limit, |inner| !wanted(&inner.data))
            .unwrap_or_else(|e| e.into_inner());
        wanted(&guard.data)
    }
}

/// Held by whoever stops a core, from before its stop until it is gone. While one is held, no hotspot
/// is started through the tunnel. Empty: there is no worker.
pub(crate) struct CoreGoes(Option<Arc<Shared>>);

impl CoreGoes {
    /// Asks a hotspot that shares the tunnel to go off.
    fn begin(shared: Option<&Arc<Shared>>) -> Self {
        let Some(shared) = shared else {
            return Self(None);
        };
        let in_use = {
            let mut tunnel = shared.tunnel();
            tunnel.going += 1;
            tunnel.shared
        };
        if in_use {
            shared.send(Msg::Park);
        }
        Self(Some(Arc::clone(shared)))
    }

    /// Waits until no hotspot shares the tunnel, at most `limit`, and says whether that was in time.
    /// `None`: none did. One that was too slow is not waited for a second time: its tunnel is gone
    /// after this stop.
    pub(crate) fn wait(&self, limit: Duration) -> Option<bool> {
        let shared = self.0.as_ref()?;
        let tunnel = shared.tunnel();
        if !tunnel.shared {
            return None;
        }
        let (mut tunnel, _) = shared
            .tunnel_changed
            .wait_timeout_while(tunnel, limit, |tunnel| tunnel.shared)
            .unwrap_or_else(|e| e.into_inner());
        Some(!std::mem::take(&mut tunnel.shared))
    }
}

impl Drop for CoreGoes {
    fn drop(&mut self) {
        if let Some(shared) = &self.0 {
            shared.tunnel().going -= 1;
        }
    }
}

/// The first step of every stop of a core. The answer is kept until the core is gone.
pub(crate) fn core_goes() -> CoreGoes {
    CoreGoes::begin(SHARE.get())
}

/// Set by `start`, and only after the worker thread exists. It stays empty only when the thread
/// could not be made, and then nothing is ever moved.
static SHARE: OnceLock<Arc<Shared>> = OnceLock::new();

/// The function behind the window's question: the state, and a glance when what it would answer may be
/// stale. Without a worker nothing is known.
fn state_with(shared: Option<&Shared>) -> ShareView {
    let Some(shared) = shared else {
        return ShareView::of(ViewData::off());
    };
    shared.ask_for_a_glance();
    ShareView::of(shared.data_at(Instant::now()))
}

/// Tells the window a view that differs from the last one it was told, and only then. The words
/// that `data_at` adds with time (a worker that hangs reads as `stuck`) are not told: the window's
/// own question stays the full answer.
fn teller(send: impl Fn(&ShareView) + Send + Sync + 'static) -> Teller {
    let last: Mutex<Option<ShareView>> = Mutex::new(None);
    Box::new(move |shared| {
        let view = ShareView::of(shared.peek());
        // Held while sending, so two changes reach the window in their order. No lock of
        // `Shared` is held here.
        let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
        if last.as_ref() != Some(&view) {
            send(&view);
            *last = Some(view);
        }
    })
}

/// What the settings show beside the switch.
#[tauri::command]
pub fn hotspot_share_state() -> ShareView {
    state_with(SHARE.get().map(|s| &**s))
}

/// The user switched the setting, and it is on disk. A sharing that runs ends with it, and a hotspot
/// that is on is moved.
pub(crate) fn follow_the_setting(wanted: bool) {
    if let Some(shared) = SHARE.get() {
        shared.want(wanted);
    }
}

/// The function behind the exit: queues the restore. Without a worker there is nothing to do.
fn begin_exit_with(shared: Option<&Shared>) -> bool {
    shared.is_some_and(Shared::begin_exit)
}

/// The function behind the end of the exit: waits for what was queued, `limit` after that at most.
fn finish_exit_with(shared: Option<&Shared>, limit: Duration) -> bool {
    shared.is_none_or(|shared| shared.finish_exit(limit))
}

/// The tray exit and RunEvent::Exit, each right after the shutdown signal: the hotspot goes down
/// while the core and the drafts are handled. The second call queues nothing, and neither does
/// anything without a worker or without a sharing.
pub(crate) fn begin_exit_restore() {
    begin_exit_with(SHARE.get().map(|s| &**s));
}

/// RunEvent::Exit, before the log closes: waits for the restore, at most until `EXIT_LIMIT` after
/// the exit began. Whatever is left is finished by the next start, however much later that is.
pub(crate) fn finish_exit_restore() {
    finish_exit_with(SHARE.get().map(|s| &**s), EXIT_LIMIT);
}

/// The uninstaller's step (D-21): gives the hotspot back as the record says, in a process with no
/// app, no window and no open log. True when nothing is left to give back.
pub(crate) fn restore_for_uninstall() -> bool {
    // `home` creates nothing: an uninstall must leave nothing new behind.
    restore_left_over(
        || record::home().is_some(),
        |shared| live::LivePorts::new(None, shared),
    )
}

/// One sweep on the caller's thread when there is a record. No loop follows it, so what the sweep
/// schedules for later never runs, and a record whose writer still runs is left to it at once.
fn restore_left_over<P: engine::Ports>(
    exists: impl Fn() -> bool,
    make_ports: impl FnOnce(Arc<Shared>) -> P,
) -> bool {
    if !exists() {
        return true;
    }
    // Nobody reads the channel: no message is waited for.
    let (shared, _receiver) = Shared::new();
    engine::sweep_once(shared, make_ports);
    !exists()
}

/// Waits for the startup sweep when a record was left by an earlier run, at most `limit`, so the
/// sweep runs before the window can connect. Without a record it does not wait, and a sweep that
/// waits for a living owner is not waited for either. True when it did not have to wait or the
/// sweep was done in time.
fn wait_for_the_sweep(shared: &Shared, record_exists: bool, limit: Duration) -> bool {
    !record_exists
        || shared.wait_for(limit, |data| {
            data.phase != Phase::Ending || shared.waits_for_an_owner()
        })
}

/// The two events that show a server switch coming and going. The payload is never used: a
/// handler remembers a running switch and wakes the worker, which reads the state itself.
fn listen_to_the_vpn(app: &tauri::AppHandle, shared: &Arc<Shared>) {
    use tauri::Listener;
    for event in [VPN_STATUS_EVENT, crate::commands::vpn::VPN_HELD_EVENT] {
        let seen_by = app.clone();
        let wake = Arc::clone(shared);
        app.listen(event, move |_| {
            live::note_switch(&seen_by);
            wake.send(Msg::Wake);
        });
    }
}

const VPN_STATUS_EVENT: &str = "vpn-status";

/// Starts the worker, in every build. Called from `.setup()`.
pub(crate) fn start(app: tauri::AppHandle) {
    if SHARE.get().is_some() {
        return;
    }
    use tauri::Emitter;
    let (shared, receiver) = Shared::new();
    // Before the thread exists, so its first look knows the setting.
    let wanted = crate::app_settings::load_app_settings().hotspot_sharing;
    shared.wanted.store(wanted, Ordering::SeqCst);
    // The sweep's own change is told too.
    let window = app.clone();
    shared.set_teller(teller(move |view| {
        let _ = window.emit(SHARING_EVENT, view.clone());
    }));
    let for_thread = Arc::clone(&shared);
    let for_observer = Arc::clone(&shared);
    let for_ports = app.clone();
    let spawned = std::thread::Builder::new()
        .name("hotspot-share".into())
        .spawn(move || {
            engine::run(for_thread, receiver, move || {
                live::LivePorts::new(Some(for_ports), for_observer)
            })
        });
    if spawned.is_err() {
        return;
    }
    let _ = SHARE.set(Arc::clone(&shared));
    listen_to_the_vpn(&app, &shared);
    // The sweep of a left-over record runs before the window can connect.
    wait_for_the_sweep(&shared, record::home().is_some(), SWEEP_WAIT);
}

#[cfg(test)]
mod tests {
    use super::codes::TsWord;
    use super::engine::VpnFacts;
    use super::*;
    use crate::commands::vpn::VpnStatus;
    use testkit::{connected, Fake};

    #[test]
    fn a_move_to_the_vpn_becomes_one_log_line_per_event() {
        let mut capture = crate::logging::AppLogCapture::install();
        let shared = spawn_worker(|fake| {
            fake.hotspot_on_over_the_cable();
            fake.0.borrow_mut().log = true;
        });
        // The sweep runs first and moves nothing. The VPN is connected: its event comes next.
        wait_for_phase(&shared, Phase::Off);
        shared.send(Msg::Wake);
        wait_for_phase(&shared, Phase::On);
        let view = state_with(Some(&shared));
        assert_eq!((view.support, view.trouble), ("supported", None));

        let tagged: Vec<String> = capture
            .lines()
            .into_iter()
            .filter(|line| line.starts_with("[hotspot-share]"))
            .collect();
        let events: Vec<&str> = tagged
            .iter()
            .map(|line| line.split(' ').nth(3).expect("the event"))
            .collect();
        assert_eq!(
            events,
            ["ev=windows", "ev=start", "ev=call", "ev=call", "ev=on"],
            "{tagged:?}"
        );
        for (at, line) in tagged.iter().enumerate() {
            assert!(line.contains(&format!(" n={} ", at + 1)), "{line}");
        }

        let red = crate::incident_report::ArchiveRedaction::plain(vec![]);
        let archived = crate::incident_report::redact_archive_texts(&tagged, &red);
        assert_eq!(
            archived, tagged,
            "the archive must leave the lines unchanged"
        );
    }

    #[test]
    fn without_a_worker_nothing_is_known() {
        let view = state_with(None);
        assert_eq!((view.support, view.trouble), ("unknown", None));
    }

    #[test]
    fn a_start_or_an_end_that_takes_too_long_is_shown_as_stuck_by_its_own_limit() {
        let (shared, _receiver) = Shared::new();
        let busy = |phase| ViewData {
            phase,
            ..ViewData::off()
        };
        // Each limit is above the sum of the waits of its operation, so an ordinary slow start or
        // return is never shown as a failure.
        let (stop, start, flags) = (
            engine::STOP_LIMIT,
            engine::START_LIMIT,
            engine::FLAGS_SETTLE,
        );
        let waits = engine::GUARD_LIMIT + engine::RANGE_LIMIT;
        assert!(START_BUSY_LIMIT > waits + stop * 2 + start * 2 + flags * 2);
        assert!(END_BUSY_LIMIT > start + stop * 4 + start * 2 + flags);
        for (phase, limit) in [
            (Phase::Starting, START_BUSY_LIMIT),
            (Phase::Ending, END_BUSY_LIMIT),
        ] {
            let began = Instant::now();
            shared.publish_at(busy(phase), began);
            assert_eq!(shared.data_at(began).phase, phase);
            let before = began + limit - Duration::from_secs(1);
            assert_eq!(shared.data_at(before).phase, phase);
            let after = began + limit + Duration::from_secs(1);
            assert_eq!(shared.data_at(after).phase, Phase::Stuck);
        }
        // The end that follows a start has a clock of its own: a start that took 80 s and then
        // returned for 100 s is not stuck.
        let began = Instant::now();
        shared.publish_at(busy(Phase::Off), began);
        shared.publish_at(busy(Phase::Starting), began);
        shared.publish_at(busy(Phase::Ending), began + Duration::from_secs(80));
        assert_eq!(
            shared.data_at(began + Duration::from_secs(180)).phase,
            Phase::Ending
        );
        assert_eq!(
            shared.data_at(began + Duration::from_secs(231)).phase,
            Phase::Stuck
        );
        // A running sharing is judged by the beat of the worker, not by this clock, and a window
        // that did not look for ten minutes cannot say how long the worker was silent.
        shared.publish(busy(Phase::On));
        assert_eq!(
            shared
                .data_at(Instant::now() + Duration::from_secs(600))
                .phase,
            Phase::On
        );
    }

    #[test]
    fn a_worker_that_stops_beating_reads_stuck() {
        let (shared, _receiver) = Shared::new();
        for phase in [Phase::On, Phase::Gap, Phase::Held, Phase::Parked] {
            shared.publish(ViewData {
                phase,
                ..ViewData::off()
            });
            shared.beat();
            let beat = Instant::now();
            let look = |after: u64| shared.data_at(beat + Duration::from_secs(after)).phase;
            // The window looks every few seconds, as it does while the settings are shown.
            for after in (5..=59).step_by(9) {
                assert_eq!(look(after), phase, "{after} s");
            }
            assert_eq!(look(68), Phase::Stuck, "{phase:?}");
            // A beat brings it back.
            shared.beat();
            assert_eq!(shared.data_at(Instant::now()).phase, phase);
        }
    }

    #[test]
    fn a_window_that_did_not_look_for_a_while_forgives_one_late_beat() {
        // A PC that slept: the first look after it counts the silence from itself.
        let (shared, _receiver) = Shared::new();
        shared.publish(ViewData {
            phase: Phase::On,
            ..ViewData::off()
        });
        shared.beat();
        let woke = Instant::now() + Duration::from_secs(3 * 3600);
        let look = |after: u64| shared.data_at(woke + Duration::from_secs(after)).phase;
        // A worker that really hangs is caught from that look on.
        for after in (0..=54).step_by(9) {
            assert_eq!(look(after), Phase::On, "{after} s");
        }
        assert_eq!(look(63), Phase::Stuck);
    }

    #[test]
    fn the_window_gets_two_closed_words() {
        let view = |phase, reason| {
            ShareView::of(ViewData {
                phase,
                reason,
                support: Support::Supported,
            })
        };
        assert_eq!(
            serde_json::to_string(&view(Phase::Stuck, None)).expect("json"),
            r#"{"support":"supported","trouble":"stuck"}"#
        );
        assert_eq!(
            serde_json::to_string(&view(Phase::On, None)).expect("json"),
            r#"{"support":"supported","trouble":null}"#
        );
        // Off, and nobody turns it on again: that is the app's doing. The user's own `off` is not.
        for reason in Reason::ALL {
            let expected = match reason {
                Reason::PriorGone | Reason::StaysOff => Some("off"),
                _ => None,
            };
            assert_eq!(
                view(Phase::Off, Some(reason)).trouble,
                expected,
                "{reason:?}"
            );
            let expected = match reason {
                Reason::Foreign => "foreign",
                Reason::SubnetOverlap => "overlap",
                _ => "failed",
            };
            assert_eq!(
                view(Phase::Waiting, Some(reason)).trouble,
                Some(expected),
                "{reason:?}"
            );
            // One that runs has no trouble, whatever happened before.
            for phase in [
                Phase::Starting,
                Phase::On,
                Phase::Gap,
                Phase::Held,
                Phase::Parked,
            ] {
                assert_eq!(view(phase, Some(reason)).trouble, None);
            }
        }
        assert_eq!(
            view(Phase::Waiting, None).trouble,
            None,
            "the next try comes"
        );
    }

    #[test]
    fn the_worker_starts_in_every_build() {
        let lib = include_str!("../lib.rs").replace("\r\n", "\n");
        assert_eq!(lib.matches("hotspot::start(").count(), 1);
        // A statement of the setup hook itself: no condition stands before it.
        let at = lib
            .find("\n            hotspot::start(app.handle().clone());\n")
            .expect("the start call");
        let setup = lib.find(".setup(|app|").expect("the setup hook");
        let sweep = lib
            .find("dns_guard::sweep_stale_dns_on_startup();")
            .expect("the DNS sweep");
        assert!(setup < at, "inside .setup()");
        assert!(
            sweep < at,
            "after the DNS sweep, before the window can connect"
        );
    }

    /// What a teller told.
    fn listening(shared: &Shared) -> Arc<Mutex<Vec<ShareView>>> {
        let told = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::clone(&told);
        shared.set_teller(teller(move |view| {
            heard.lock().expect("the told views").push(view.clone())
        }));
        told
    }

    #[test]
    fn one_event_per_change_and_none_for_the_same_view() {
        let (shared, _receiver) = Shared::new();
        let told = listening(&shared);
        let count = || told.lock().expect("the told views").len();
        let show = |phase, reason| {
            shared.publish(ViewData {
                phase,
                reason,
                support: Support::Supported,
            })
        };
        show(Phase::Off, None);
        show(Phase::Off, None);
        // The window sees no phases, so an ordinary move is no news for it.
        show(Phase::Waiting, None);
        show(Phase::Starting, None);
        show(Phase::On, None);
        assert_eq!(count(), 1);
        show(Phase::Waiting, Some(Reason::Timeout));
        show(Phase::Waiting, Some(Reason::Wifi));
        assert_eq!(count(), 2, "another reason, the same word");
        show(Phase::On, None);
        assert_eq!(count(), 3);
        let told = told.lock().expect("the told views");
        let words: Vec<_> = told.iter().map(|view| view.trouble).collect();
        assert_eq!(words, [None, Some("failed"), None]);
    }

    #[test]
    fn telling_does_not_count_as_a_look_of_the_window() {
        let (shared, _receiver) = Shared::new();
        let told = listening(&shared);
        shared.publish(ViewData {
            phase: Phase::On,
            ..ViewData::off()
        });
        shared.beat();
        let beat = Instant::now();
        let _ = shared.data_at(beat + Duration::from_secs(5));
        let looked = || {
            let inner = shared.view.lock().expect("the view");
            (inner.last_look, inner.beat)
        };
        let before = looked();
        shared.tell();
        let _ = shared.peek();
        assert_eq!(looked(), before);
        assert_eq!(told.lock().expect("the told views").len(), 1);
    }

    #[test]
    fn the_question_of_the_window_asks_for_one_look_when_its_answer_may_be_old() {
        let known = |phase, reason| (phase, reason, Support::Supported);
        let cases = [
            (known(Phase::Off, None), false),
            (known(Phase::Off, Some(Reason::Windows)), false),
            (known(Phase::On, None), false),
            (known(Phase::Waiting, Some(Reason::Timeout)), false),
            // Its user may have turned it on where nobody watches.
            (known(Phase::Off, Some(Reason::StaysOff)), true),
            (known(Phase::Off, Some(Reason::PriorGone)), true),
            // A Wi-Fi adapter may have been plugged in.
            ((Phase::Off, None, Support::NoAdapter), true),
            ((Phase::Off, None, Support::Unknown), true),
        ];
        for ((phase, reason, support), asks) in cases {
            let (shared, receiver) = Shared::new();
            shared.publish(ViewData {
                phase,
                reason,
                support,
            });
            let glances = || {
                let queued = receiver.try_iter();
                queued.filter(|msg| matches!(msg, Msg::Glance)).count()
            };
            let what = format!("{phase:?} {reason:?} {support:?}");
            for _ in 0..3 {
                let _ = state_with(Some(&shared));
            }
            assert_eq!(glances(), usize::from(asks), "{what}: one is enough");
            shared.glance_taken();
            let _ = state_with(Some(&shared));
            assert_eq!(glances(), usize::from(asks), "{what}: the next one");
        }
    }

    #[test]
    fn the_window_knows_the_event_and_has_a_text_for_every_word() {
        // Both lists must have every variant: these stop compiling when one is added.
        fn listed(trouble: Trouble) -> bool {
            match trouble {
                Trouble::Foreign
                | Trouble::Overlap
                | Trouble::Failed
                | Trouble::Stuck
                | Trouble::Off => Trouble::ALL.contains(&trouble),
            }
        }
        fn refuses(support: Support) -> bool {
            match support {
                Support::Unknown | Support::Supported => false,
                Support::NoAdapter | Support::Policy | Support::Unsupported => true,
            }
        }
        let events = include_str!("../../../src/shared/ipc/events.ts");
        assert!(events.contains(&format!(
            "HOTSPOT_SHARING_EVENT = \"{SHARING_EVENT}\" as const"
        )));
        let window = include_str!("../../../src/components/settings/HotspotSharingRow.tsx");
        let ru: serde_json::Value =
            serde_json::from_str(include_str!("../../../src/shared/i18n/locales/ru.json"))
                .expect("ru.json");
        let en: serde_json::Value =
            serde_json::from_str(include_str!("../../../src/shared/i18n/locales/en.json"))
                .expect("en.json");
        let supports = [
            Support::Unknown,
            Support::Supported,
            Support::NoAdapter,
            Support::Policy,
            Support::Unsupported,
        ];
        let troubles = Trouble::ALL
            .iter()
            .inspect(|trouble| assert!(listed(**trouble)));
        let words = troubles
            .map(|trouble| ("trouble", trouble.word(), true))
            .chain(supports.map(|support| ("support", support.word(), refuses(support))));
        for (group, word, has_text) in words {
            assert!(
                window.contains(&format!("\n  {word}: ")),
                "the window does not know {word}"
            );
            for (language, texts) in [("ru", &ru), ("en", &en)] {
                let text = texts["hotspot"][group][word].as_str();
                assert_eq!(
                    text.is_some_and(|text| !text.is_empty()),
                    has_text,
                    "{group}.{word} in {language}"
                );
            }
        }
    }

    /// A worker thread with a fake world made inside it (the fake is not `Send`). `setup` shapes it.
    fn spawn_worker(setup: impl FnOnce(&Fake) + Send + 'static) -> Arc<Shared> {
        let (shared, receiver) = Shared::new();
        let worker = Arc::clone(&shared);
        std::thread::spawn(move || {
            engine::run(worker, receiver, move || {
                let fake = Fake::new();
                fake.clock_runs();
                setup(&fake);
                fake
            })
        });
        shared
    }

    fn wait_for_phase(shared: &Shared, phase: Phase) {
        assert!(
            shared.wait_for(Duration::from_secs(5), |view| view.phase == phase),
            "the worker did not reach {phase:?}"
        );
    }

    /// A worker that moved the hotspot of its user to the VPN.
    fn spawn_sharing(setup: impl FnOnce(&Fake) + Send + 'static) -> Arc<Shared> {
        let shared = spawn_worker(move |fake| {
            fake.hotspot_on_over_the_cable();
            setup(fake);
        });
        wait_for_phase(&shared, Phase::Off);
        shared.send(Msg::Wake);
        wait_for_phase(&shared, Phase::On);
        shared
    }

    #[test]
    fn a_core_waits_for_the_hotspot_on_its_tunnel_and_for_nothing_else() {
        let long = Duration::from_secs(5);
        // No worker.
        let goes = CoreGoes::begin(None);
        assert_eq!(goes.wait(long), None);
        drop(goes);
        // Nothing is shared: nobody is asked and nobody waits.
        let shared = spawn_worker(Fake::hotspot_on_over_the_cable);
        wait_for_phase(&shared, Phase::Off);
        let goes = CoreGoes::begin(Some(&shared));
        assert_eq!(goes.wait(long), None);
        // A hotspot that is on meanwhile is not moved through that tunnel.
        shared.send(Msg::Wake);
        wait_for_phase(&shared, Phase::Waiting);
        assert!(!shared.wait_for(Duration::from_millis(600), |view| view.phase == Phase::On));
        drop(goes);

        // The hotspot is on the tunnel: it goes off first.
        wait_for_phase(&shared, Phase::On);
        let goes = CoreGoes::begin(Some(&shared));
        assert_eq!(goes.wait(long), Some(true));
        wait_for_phase(&shared, Phase::Parked);
        assert_eq!(goes.wait(long), None);
        // The stop of a second core overlaps the first.
        let second = CoreGoes::begin(Some(&shared));
        drop(goes);
        assert!(shared.core_is_going());
        drop(second);
        assert!(!shared.core_is_going());
    }

    #[test]
    fn a_core_waits_for_a_slow_hotspot_once_and_only_so_long() {
        let hung = Duration::from_millis(1500);
        let patience = Duration::from_millis(200);
        let shared = spawn_sharing(move |fake| fake.slow_stop(hung));
        let began = Instant::now();
        let goes = CoreGoes::begin(Some(&shared));
        assert_eq!(goes.wait(patience), Some(false));
        assert_eq!(goes.wait(Duration::from_secs(30)), None, "not again");
        let spent = began.elapsed();
        assert!(spent >= patience && spent < hung, "{spent:?}");
    }

    /// The VPN as the app drives it: a new status is an event, a flag changes without one.
    struct Driven {
        memory: live::SwitchMemory,
        now: live::SwitchFacts,
    }

    impl Driven {
        fn connected() -> Self {
            Self {
                memory: live::SwitchMemory::new(),
                now: live::SwitchFacts {
                    teardown: false,
                    switch: false,
                    status: VpnStatus::Connected,
                    user_disconnect: false,
                },
            }
        }

        fn becomes(&mut self, status: VpnStatus) {
            self.now.status = status;
            self.memory.sees(self.now);
        }

        /// The window stops the core to connect anew: to another server, or to the same one.
        fn torn_down(switch: bool) -> Self {
            let mut vpn = Self::connected();
            (vpn.now.teardown, vpn.now.switch) = (true, switch);
            vpn.now.user_disconnect = true;
            vpn.becomes(VpnStatus::Disconnecting);
            vpn.becomes(VpnStatus::Disconnected);
            vpn.now.teardown = false;
            vpn
        }

        fn facts(&self) -> VpnFacts {
            VpnFacts {
                status: self.now.status,
                held: false,
                switching: self.memory.sees(self.now),
                user_disconnect: self.now.user_disconnect,
                disconnecting: false,
            }
        }

        /// What the next look of the worker decides about a sharing in this phase.
        fn step(&self, phase: Phase) -> machine::Step {
            machine::decide(phase, &self.facts(), Duration::ZERO)
        }
    }

    #[test]
    fn a_sharing_waits_through_a_switch_and_through_a_reconnect() {
        use machine::Step;
        for switch in [false, true] {
            let mut vpn = Driven::connected();
            vpn.now.teardown = true;
            vpn.now.user_disconnect = true;
            assert_eq!(vpn.step(Phase::On), Step::Stay, "before the first event");

            // The flag is gone, and no event says so.
            let mut vpn = Driven::torn_down(switch);
            assert_eq!(vpn.step(Phase::Parked), Step::Stay);
            assert_eq!(vpn.step(Phase::On), Step::Gap);
            vpn.becomes(VpnStatus::Disconnected);
            assert_eq!(
                vpn.step(Phase::Parked),
                Step::Stay,
                "a late word of the old core"
            );
            vpn.becomes(VpnStatus::Connecting);
            assert_eq!(vpn.step(Phase::Parked), Step::Stay);
            vpn.now.user_disconnect = false;
            vpn.becomes(VpnStatus::Connected);
            assert_eq!(vpn.step(Phase::Parked), Step::Reattach);
            assert_eq!(engine::startable(&vpn.facts()), !switch);
            // The window lowers this one last.
            vpn.now.switch = false;
            assert!(engine::startable(&vpn.facts()));
            // «Отключить» after it is an end at once.
            vpn.now.user_disconnect = true;
            assert_eq!(vpn.step(Phase::On), Step::End);
        }
    }

    #[test]
    fn a_disconnect_while_the_next_server_answers_ends_the_sharing_at_once() {
        for switch in [false, true] {
            for last in [VpnStatus::Disconnected, VpnStatus::Error] {
                let mut vpn = Driven::torn_down(switch);
                vpn.becomes(VpnStatus::Connecting);
                vpn.now.user_disconnect = last == VpnStatus::Disconnected;
                vpn.becomes(VpnStatus::Disconnecting);
                vpn.becomes(last);
                // A server that failed has its way back, until the window gives the switch up.
                let waits = vpn.step(Phase::Parked) == machine::Step::Stay;
                assert_eq!(waits, switch, "{last:?}");
                vpn.now.switch = false;
                assert_eq!(vpn.step(Phase::Parked), machine::Step::End, "{last:?}");
            }
        }
    }

    #[test]
    fn a_teardown_that_was_refused_ends_nothing() {
        // The core did not stop: the VPN stands, and the disconnect flag is still up.
        let mut vpn = Driven::connected();
        vpn.now.teardown = true;
        vpn.now.user_disconnect = true;
        vpn.becomes(VpnStatus::Connected);
        vpn.now.teardown = false;
        assert_eq!(vpn.step(Phase::On), machine::Step::Stay);
    }

    #[test]
    fn the_exit_waits_for_the_restore_and_never_longer_than_its_limit() {
        assert_eq!(EXIT_LIMIT, Duration::from_secs(12));
        assert!(
            EXIT_LIMIT >= engine::STOP_LIMIT + Duration::from_secs(2),
            "the exit must not cut a stop short"
        );
        let slow = Duration::from_millis(100);
        let hung = Duration::from_millis(1500);
        let patience = Duration::from_millis(300);
        for (stop_takes, limit, finished) in [
            (slow, Duration::from_secs(5), true),
            (hung, patience, false),
        ] {
            let on_disk = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mirror = Arc::clone(&on_disk);
            let shared = spawn_sharing(move |fake| {
                fake.slow_stop(stop_takes);
                fake.mirror_record(mirror);
            });
            assert!(on_disk.load(std::sync::atomic::Ordering::SeqCst));

            assert!(
                begin_exit_with(Some(&shared)),
                "a running sharing is queued"
            );
            let began = Instant::now();
            let done = finish_exit_with(Some(&shared), limit);
            let spent = began.elapsed();
            assert_eq!(done, finished, "{stop_takes:?}");
            let record = on_disk.load(std::sync::atomic::Ordering::SeqCst);
            let phase = shared.peek().phase;
            if finished {
                assert!(
                    spent >= stop_takes / 2 && spent < limit,
                    "returned as soon as the restore was done: {spent:?}"
                );
                assert_eq!((phase, record), (Phase::Off, false), "given back");
            } else {
                assert!(
                    spent >= limit && spent < hung,
                    "returned at its limit, not at the end of the call: {spent:?}"
                );
                assert!(record, "the record is still there for the next start");
                assert_ne!(phase, Phase::Off);
            }
        }
    }

    #[test]
    fn the_exit_without_sharing_costs_nothing() {
        let began = Instant::now();
        let long = Duration::from_secs(30);
        // No worker.
        assert!(!begin_exit_with(None));
        assert!(finish_exit_with(None, long));
        // A worker, and no sharing: nothing is queued and nothing is waited for.
        let (shared, receiver) = Shared::new();
        shared.publish(ViewData::off());
        assert!(!begin_exit_with(Some(&shared)));
        assert!(receiver.try_recv().is_err(), "no message was queued");
        assert!(finish_exit_with(Some(&shared), long));
        assert!(began.elapsed() < Duration::from_secs(2));
        // Asking twice queues one message.
        shared.publish(ViewData {
            phase: Phase::On,
            ..ViewData::off()
        });
        assert!(begin_exit_with(Some(&shared)));
        assert!(!begin_exit_with(Some(&shared)));
        assert!(matches!(receiver.try_recv(), Ok(Msg::Exit)));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn a_second_exit_call_queues_nothing() {
        let (shared, receiver) = Shared::new();
        shared.publish(ViewData {
            phase: Phase::On,
            ..ViewData::off()
        });
        // The tray exit asks first, the exit event of the app after it.
        assert!(begin_exit_with(Some(&shared)));
        assert!(!begin_exit_with(Some(&shared)));
        assert!(matches!(receiver.try_recv(), Ok(Msg::Exit)));
        assert!(receiver.try_recv().is_err(), "one message");
        // The wait is still for the first.
        assert!(!finish_exit_with(Some(&shared), Duration::from_millis(20)));
        shared.mark_exit_done();
        assert!(finish_exit_with(Some(&shared), Duration::ZERO));
    }

    #[test]
    fn nothing_is_moved_after_the_exit_began() {
        // The exit finds nothing to give back (phase off) and queues nothing: a hotspot that is seen
        // after it must not be moved, because no restore would ever follow.
        let fake = Fake::new();
        fake.hotspot_on_over_the_cable();
        let (shared, receiver) = Shared::new();
        let mut worker = engine::Engine::new(fake.clone(), Arc::clone(&shared));
        shared.publish(ViewData::off());
        assert!(!begin_exit_with(Some(&shared)));
        assert!(shared.is_exiting());
        assert!(receiver.try_recv().is_err());
        for msg in [Msg::Wake, Msg::Look, Msg::Setting] {
            worker.handle(msg);
            while let Some(wait) = worker.next_wait() {
                fake.advance(wait);
                worker.on_timer();
            }
        }
        assert!(fake.calls().is_empty(), "no record, no Windows call");
        assert_eq!(shared.peek().phase, Phase::Off);
    }

    #[test]
    fn the_exit_restore_wraps_the_teardown() {
        let lib = include_str!("../lib.rs").replace("\r\n", "\n");
        assert_eq!(lib.matches("hotspot::begin_exit_restore(").count(), 1);
        assert_eq!(lib.matches("hotspot::finish_exit_restore(").count(), 1);
        let arm = lib
            .find("if let RunEvent::Exit = event")
            .expect("the exit arm");
        let after = |needle: &str| {
            arm + lib[arm..]
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} is not in the exit arm"))
        };
        let shutdown = after("begin_shutdown(");
        let begin = after("hotspot::begin_exit_restore();");
        let drafts = after("unsaved_exit::save_stashed_draft_on_exit(");
        let dns = after("dns_guard::restore_system_dns();");
        let finish = after("hotspot::finish_exit_restore();");
        let log = after("logging::shutdown_logging();");
        assert!(
            shutdown < begin && begin < drafts,
            "the restore is queued right after the shutdown signal, before the drafts"
        );
        assert!(
            dns < finish && finish < log,
            "the restore is awaited after the DNS restore, before the log closes"
        );
        // The order of the arm itself is untouched.
        assert!(shutdown < drafts && drafts < dns && dns < log);
    }

    /// The exit may take as long as the hotspot needs. A start in that time has to come up.
    #[test]
    fn the_exit_lets_go_of_the_lock_of_the_running_copy_first() {
        let lib = include_str!("../lib.rs").replace("\r\n", "\n");
        let arm = lib
            .split("if let RunEvent::Exit = event {")
            .nth(1)
            .expect("the exit arm");
        let first = arm
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("//"));
        assert_eq!(first, Some("tauri_plugin_single_instance::destroy(app);"));
    }

    #[test]
    fn setup_waits_for_the_sweep_at_most_eight_seconds() {
        use super::record::{Loaded, Record, Stage};
        assert_eq!(SWEEP_WAIT, Duration::from_secs(8));
        let left_over = || {
            Loaded::Ours(Record::new(Stage::Applied, false, None).expect("the SID of the account"))
        };
        // With a record: it returns when the sweep is done, and not at the limit.
        let shared = spawn_worker(move |fake| {
            fake.slow_load(Duration::from_millis(200));
            fake.load_next(left_over());
        });
        let began = Instant::now();
        assert!(wait_for_the_sweep(&shared, true, Duration::from_secs(5)));
        assert!(
            began.elapsed() >= Duration::from_millis(150)
                && began.elapsed() < Duration::from_secs(4),
            "{:?}",
            began.elapsed()
        );
        assert_ne!(shared.peek().phase, Phase::Ending);
        // With a record and a sweep that hangs: it returns at the limit.
        let shared = spawn_worker(move |fake| {
            fake.slow_load(Duration::from_millis(1500));
            fake.load_next(left_over());
        });
        let began = Instant::now();
        assert!(!wait_for_the_sweep(
            &shared,
            true,
            Duration::from_millis(200)
        ));
        assert!(
            began.elapsed() >= Duration::from_millis(200)
                && began.elapsed() < Duration::from_millis(1200),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(shared.peek().phase, Phase::Ending);
        // Without a record it does not wait at all, even for a sweep that has not begun.
        let (idle, _receiver) = Shared::new();
        let began = Instant::now();
        assert!(wait_for_the_sweep(&idle, false, Duration::from_secs(8)));
        assert!(began.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn setup_does_not_wait_for_a_living_owner() {
        use super::record::{Loaded, Record, Stage};
        let shared = spawn_worker(|fake| {
            fake.owner_ends_in(Duration::from_secs(1_000_000));
            let record = Record::new(Stage::Applied, false, None).expect("the SID of the account");
            fake.load_next(Loaded::Ours(record));
        });
        let began = Instant::now();
        assert!(wait_for_the_sweep(&shared, true, Duration::from_secs(5)));
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(shared.peek().phase, Phase::Ending);
    }

    /// A record of an applied sharing on disk, the hotspot still on the tunnel, and no app.
    fn left_for_the_uninstaller() -> (Fake, Arc<AtomicBool>) {
        use super::record::{Loaded, Record, Stage};
        let fake = Fake::new();
        fake.set_vpn(VpnFacts {
            status: VpnStatus::Disconnected,
            ..connected()
        });
        fake.set_live(TsWord::On, Some(true), Some(false));
        let record = Record::new(Stage::Applied, false, None).expect("the SID of the account");
        fake.load_next(Loaded::Ours(record));
        let on_disk = Arc::new(AtomicBool::new(true));
        fake.mirror_record(Arc::clone(&on_disk));
        (fake, on_disk)
    }

    #[test]
    fn without_a_record_the_uninstall_does_nothing() {
        assert!(restore_left_over(
            || false,
            |_| -> Fake { panic!("the ports were made without a record") }
        ));
    }

    #[test]
    fn a_left_over_record_is_given_back_without_the_app() {
        let run = |fake: &Fake, on_disk: &AtomicBool| {
            restore_left_over(|| on_disk.load(Ordering::SeqCst), |_| fake.clone())
        };
        let seen = |fake: &Fake, what: &str| {
            fake.0
                .borrow()
                .trace
                .iter()
                .filter(|(_, step)| step == what)
                .count()
        };

        let (fake, on_disk) = left_for_the_uninstaller();
        assert!(run(&fake, &on_disk));
        assert_eq!(fake.calls(), ["load", "save:restoring", "stop", "clear"]);
        // Nothing is registered: there is no loop and no app.
        assert_eq!(seen(&fake, "watch:on"), 0);
        assert_eq!(seen(&fake, "glance"), 0);
        // The stop and the sweep.
        let lines = fake.lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].ends_with("ev=sweep plan=stop res=ok"), "{lines:?}");

        // The restore fails: the record stays.
        let (fake, on_disk) = left_for_the_uninstaller();
        fake.queue_stop(testkit::Step::nothing_happens(testkit::ok(10)));
        assert!(!run(&fake, &on_disk));
        assert!(fake.0.borrow().stored.is_some());

        // The file is held for a moment: it is read again.
        let (fake, on_disk) = left_for_the_uninstaller();
        fake.0.borrow_mut().unreadable_loads = 2;
        assert!(run(&fake, &on_disk));
        assert_eq!(seen(&fake, "pause"), 2);

        // The owner lives: one look, no wait.
        let (fake, on_disk) = left_for_the_uninstaller();
        fake.owner_ends_in(Duration::from_secs(1_000_000));
        assert!(!run(&fake, &on_disk));
        assert_eq!(fake.calls(), ["load"]);
        assert_eq!(seen(&fake, "owner"), 1);
        assert_eq!(seen(&fake, "pause"), 0);
    }

    #[test]
    fn the_list_of_the_reasons_is_complete() {
        // This stops compiling when a reason is added.
        fn listed(reason: Reason) -> bool {
            match reason {
                Reason::Vpn
                | Reason::Foreign
                | Reason::Refused
                | Reason::Limited
                | Reason::Wifi
                | Reason::Timeout
                | Reason::Record
                | Reason::Windows
                | Reason::VpnEnded
                | Reason::Restored
                | Reason::Left
                | Reason::Cable
                | Reason::Runaway
                | Reason::PriorGone
                | Reason::StaysOff
                | Reason::NoProfile
                | Reason::Guard
                | Reason::SubnetOverlap
                | Reason::SubnetChanged => Reason::ALL.contains(&reason),
            }
        }
        assert!(Reason::ALL.into_iter().all(listed));
        let words: std::collections::HashSet<_> = Reason::ALL.map(Reason::word).into();
        assert_eq!(words.len(), Reason::ALL.len());
    }

    #[test]
    fn the_share_commands_are_registered() {
        let lib = include_str!("../lib.rs");
        for name in [
            "hotspot::hotspot_share_state",
            "app_settings::hotspot_sharing",
            "app_settings::set_hotspot_sharing",
        ] {
            let listed = lib.lines().filter(|line| line.trim() == format!("{name},"));
            assert_eq!(listed.count(), 1, "{name}");
        }
    }
}
